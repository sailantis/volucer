# Deploying

This guide is the deployment story end to end: how to ship a new version of your application
without dropping a request, and what to do when the roll cannot finish in one pass.

It is deliberately narrower than [Operations](./11-OPERATIONS.md), which covers every setting a
deployment touches — TLS, reverse proxying, `systemd`, containers, logs. This document is about
one operation, done repeatedly, under load.

One backend needs a different story, because its code does not live in a process volucer starts:
[Deploying an attached pool](#deploying-an-attached-pool).

## The three verbs, again

A deployment that conflates these three either does not deploy or drops requests. They are
different operations and they are triggered differently:

| Verb                 | Signal               | What it does                                              | Drops a request? |
| -------------------- | -------------------- | --------------------------------------------------------- | ---------------- |
| Reload configuration | `SIGHUP`             | Re-reads the file and applies the reloadable settings      | No               |
| Roll application code| `SIGUSR2`            | Replaces the worker processes, keeping every address       | No               |
| Stop                 | `SIGTERM` / `SIGINT` | Stops accepting, finishes in-flight requests, then exits    | No, up to the drain deadline |
| Hand over (`attach`) | `SIGUSR2` to the *supervisor* | Stops accepting, drains the children it forked, exits | No |

On Windows these arrive as SCM control codes instead — `roll` is user-defined code 128, `reload` is
`PARAMCHANGE`, `stop` is `STOP`. The commands are the same three, spelled
`volucer service control <name> roll|reload|stop`, and a Windows console deployment rolls with
`volucer workers restart`. See [Running as a Windows service](11-OPERATIONS.md#running-as-a-windows-service).

The last row is a different process and is not volucer's to send — it is what a predecessor master
does once a successor has taken the relay, and the SDK's `Supervisor` does it on its own when it
notices. See [Deploying an attached pool](#deploying-an-attached-pool).

The distinction that matters most, and the one people get wrong:

> **`SIGHUP` does not deploy application code.**

A persistent worker — `worker` and `spawn_cgi` alike — loads your code once, when the process
boots. Reloading configuration swaps tables inside the server and leaves every PHP process
exactly as it was, which is the entire point of a persistent worker. A `SIGHUP` after `git pull`
deploys nothing.

## What a roll replaces, and what it does not

A roll replaces the **processes**. It does not change the server's own configuration:

| A roll changes                          | A roll leaves alone                                  |
| --------------------------------------- | ---------------------------------------------------- |
| The PHP processes behind each slot      | Their count, their command, their environment        |
| The code each process has loaded        | The listeners, the sites, the routes                 |
| Which processes serve, and when         | Every request already being served                   |

If the deploy changes `command`, `workers` or `env`, that is a **restart**, not a roll. See
[Operations](./11-OPERATIONS.md#what-a-reload-changes) for the full restart-only list.

## The roll, step by step

### 1. Get the new code onto disk

Nothing about a roll fetches or builds anything. `git pull`, a compiled image layer, a
`rsync` — however your code arrives, it has to be on disk *before* the sweep runs, at the
path the configured `command` already points at.

An atomic swap is worth the effort here: a worker booting in the middle of a half-written
directory loads half an application. Write the new release to a fresh directory and move a
symlink, rather than rewriting files in place.

### 2. Grant the route, if you want to use it

The signal needs nothing. The route does — a route that does not exist until the file grants
it is the same protection `[status]` uses for every other route:

```toml
[status]
listen = "127.0.0.1:2114"\nallow = ["workers.restart"]
```

`workers.restart` is the only grant the sweep needs: the command posts to
`/workers/restart` and reads the report the sweep answers with, so granting `workers.list`
as well is not required. Add it only if you also want `GET /workers` for a person or a
dashboard.

Reload the configuration (`SIGHUP`) if you have just added the grant. Windows has no `SIGHUP`,
so restart the server there — the grant is read at startup on both platforms. A server that
does not grant it answers `404`, which is deliberate: the route does not exist rather than
existing and refusing, so an ungranted route is not a probe a stranger can discover.

### 3. Roll

```sh
volucer workers restart --config /etc/volucer/volucer.toml
```

or, for a supervisor that can send a signal:

```sh
kill -USR2 "$(pidof volucer)"
```

Both are the same sweep. The command calls the route, and the route and the signal share one
implementation, so they cannot disagree about what an idle slot is.

**The cache is not invalidated by a roll unless you ask.** A completed roll can forget what the deploy
made stale, through `[server.cache.purge] on_roll = "stale"` (or `"clear"`), or for one deploy with
`volucer workers restart --purge-cache`. `stale` is usually what you want: it keeps the warm cache and
asks the origin for one refresh per URL, where `clear` hands the origin a cold-cache spike right after
the deploy. A roll that leaves a slot behind never invalidates — `202` and `"cache": {"policy": "none"}`
in the report — so a script that sweeps again is not paying for the invalidation twice. See [The HTTP
cache](15-HTTP-CACHE.md#a-deploy-invalidates-what-it-made-stale).

### 4. Sweep again if the roll did not complete

**This is the part a deploy script has to handle, and it is the honest trade of "never drop a
request".**

The sweep replaces only slots that are **not serving a request**. On a deployment under
continuous load there may be no idle slot at the moment the sweep runs, and then it replaces
nothing and says so:

```console
$ volucer workers restart --config /etc/volucer/volucer.toml
app: 0 slot(s) replaced; 2 busy and left for the next sweep
$ echo $?
1
```

Nothing is broken and no request was lost — both busy slots finished serving. The roll simply
has not happened yet, so **sweep again**.

`--json` prints the same report as data, and the exit status is the machine-readable signal:

| Exit | Meaning                                                             |
| ---- | ------------------------------------------------------------------- |
| `0`  | Every slot that can be rolled was rolled                             |
| `1`  | Accepted, but incomplete: at least one slot still runs old code      |

**Exit `1` has two causes, and they need different responses.** The summary names it:

```console
# busy: an unfinished roll, and another sweep finishes it
app: 0 slot(s) replaced; 2 busy and left for the next sweep

# failed: the application does not start, and sweeping again will not fix it
app: 0 slot(s) replaced; 1 FAILED to restart
```

The same distinction is in the JSON, which a script should read rather than matching prose:

```console
# busy
{"backends":[{"backend":"app","failed":[],"replaced":[],"skipped_busy":[0,1],"unmanaged":null}],"complete":false}

# failed
{"backends":[{"backend":"app","failed":[0],"replaced":[],"skipped_busy":[],"unmanaged":null}],"complete":false}
```

So a loop has to look at **which** cause, and it has to be bounded. Read the `failed` list from
the JSON rather than matching the summary's prose, so a wording change cannot silently turn a
failure into a retry — and if `failed` is non-empty, stop rather than sweep again, because the
new code does not start:

```sh
# Sweep while slots are merely busy; stop on success, on a failure, or after the bound.
attempt=0
while [ "$attempt" -lt 30 ]; do
  attempt=$((attempt + 1))

  if report=$(volucer workers restart --config /etc/volucer/volucer.toml --json); then
    exit 0                                   # complete: nothing left to roll
  fi

  # A non-empty `failed` list means a replacement could not boot. Sweeping again cannot fix an
  # application that does not start, so this is a hard stop rather than a retry.
  case "$report" in
    *'"failed":[]'*) sleep 1 ;;               # only busy slots: an unfinished roll
    *)
      echo "the roll failed, the new code does not boot: $report" >&2
      exit 1
      ;;
  esac
done
echo "the roll did not complete in $attempt sweeps; the slots never went idle" >&2
exit 1
```

The `case` matches the serialized report rather than parsing it, which is coarse but exact
enough: `RespawnReport` serializes `failed` as `[]` or a list of indices, so `"failed":[]` is
present only when no replacement failed. If your pipeline would rather parse, `jq` works on the
same field — the JSON shape is the one shown above.

A slot whose replacement failed is left **empty**, which is why a request to it answers `502`
rather than the previous code's response: the roll did not silently keep the old version running.
That is deliberate — a deploy that cannot start should be visible, not absorbed.

The bound matters for the busy case too: a deployment whose workers never go idle will never
complete a roll, and the fix there is `max_requests` or a shorter `request_timeout` rather
than a longer loop.

### What each backend kind does

| Backend              | A sweep…                                                                      |
| -------------------- | ----------------------------------------------------------------------------- |
| `worker`             | replaces each idle slot's process, in place                                    |
| `spawn_cgi`          | boots a successor on a versioned address, swaps, then drains the old master   |
| `attach` (supervised) | starts a successor master, re-dials each idle slot onto it, stops the predecessor |
| `attach` (no `command`) | re-dials nothing — the master is somebody else's; reported as *unmanaged*   |
| `external` (php-fpm) | runs the backend's `reload` command, or does nothing (reload php-fpm yourself) |
| `upstream`           | restarts the origin **if** volucer supervises it; in-flight requests are lost  |

`external` with no `reload`, and an **unsupervised** `attach`, are reported as *unmanaged* with the
reason rather than counted as success. A `spawn_cgi` slot hands over to a successor on its own new
address, which is why the sweep runs without a listener ever closing — see
[rolling application code](11-OPERATIONS.md#rolling-application-code).

An `upstream` origin is the one kind that cannot be rolled without losing requests: it serves
many at once and has no idle state, so the restart is announced and the origin's readiness gate
is waited out before the sweep reports success. An `upstream` backend with no `command` is
proxy-only — volucer did not start that origin — so it is reported as unmanaged and its deploy
is the origin's own.

## Deploying an attached pool

`attach` is the one backend whose code lives outside every process volucer owns: the workers are
`fork()`ed by a supervisor, and a child inherits the master's heap — the loaded classes and the
OPcache segment. That sharing is why the backend exists, and it decides the deployment:

> **The master's heap is the code version.** Replacing children deploys nothing.

So `attach` is deployed by **hand-over**: two masters, briefly, rather than one being restarted.
With `command` set, volucer does it for you:

```sh
# 1. the new code on disk, atomically — a fresh directory and a symlink move
# 2. roll: start the successor, re-dial the slots, stop the predecessor
volucer workers restart --config /etc/volucer/volucer.toml
```

```console
$ volucer workers restart --config /etc/volucer/volucer.toml
app: 16 slot(s) replaced
```

What that command did, in order:

1. **Started the successor master.** It boots the application and then publishes the relay by
   `rename()`ing a temporary name onto the configured path. `rename(2)` over a socket path is
   atomic, so there is no instant at which the path is missing, and the predecessor's listeners
   stay reachable through the connections they already hold — **no request is dropped and no dial
   fails.**
2. **Re-dialled every idle slot.** Each re-dial reaches the successor, which forks a child from
   its own heap: new code, same protocol.
3. **Compared `boot_id`.** Every worker reports which master boot it inherited, so the sweep can
   tell "a new master answered" from "the same one did". Only the first is `replaced`.
4. **Stopped the predecessor**, once nothing answered from it any more. It stops accepting, drains
   the children it forked, and exits without touching the relay — the path is the successor's now.

The same thing by signal, for a supervisor that can send one:

```sh
kill -USR2 "$(pidof volucer)"     # identical to `workers restart`
```

### When it does not finish in one pass

Two outcomes are reported rather than hidden, and they need different responses.

**`stale` — the re-dials reached the master they were already on.** The slots were closed and
re-dialled, so the sweep did work; the code did not change, because the master did not. That
happens when the relay answered from the predecessor: its `boot_id` is unchanged for every slot.

```console
$ volucer workers restart --config /etc/volucer/volucer.toml
app: 0 slot(s) replaced; 16 still on the previous master — the relay answered from the same master
     as before, so the children were replaced but the code was not; restart the supervisor to start
     a new master, then sweep again
$ echo $?
1
```

Nothing is broken. Volucer keeps the predecessor alive in this case, deliberately: stopping it
while slots still answered from it would cut off the very connections that had not migrated. The
next sweep finishes the hand-over.

A `stale` result also appears whenever the workers report `boot_id = 0`, which is an SDK older
than the field. The reason says so, because there is nothing else to conclude: a re-dial cannot
prove a master changed if no worker will say which master it came from.

**`busy` — a slot was serving a request.** A sweep waits for it rather than giving up, because a
rolling restart under real traffic finds every slot busy almost every time it looks. Measured on an
eight-slot pool behind sixteen connections, a sweep that gave up on the first miss made no progress in
thirty of forty passes; waiting is what makes the roll converge. The bound is thirty seconds, which is
the same order as `request_timeout`: a slot that has not freed by then holds a request the pool has
already given up on. One that is still busy after that is reported and swept again.

**A failure to start the successor — no slot is touched at all.** The third outcome, and the one to
know about because it looks like success: if the successor master never becomes ready, the sweep never
reaches a slot, so it has nothing to replace and nothing to skip. Every count in the report is zero.

```console
$ volucer workers restart --config /etc/volucer/volucer.toml
app: 0 slot(s) replaced — could not start a successor master (the command exited at once), so
     nothing was rolled; the deployment is exactly as it was
$ echo $?
1
```

Exit status `1`, and the pool is untouched and still serving the previous code — which is the safe
outcome. The advice is deliberately *not* "sweep again": no number of retries makes a master that
cannot boot into one that can, and a deploy script looping on the exit status would spin for ever. Fix
whatever the master needs — the command, its environment, its boot time against `ready_timeout`, or
the relay it has to bind — and then sweep. `ready_timeout` is the usual culprit on a slow first boot
under a cold OPcache.

The one behaviour worth knowing: **every sweep deploys, even on a settled pool.** `workers restart`
means "put the code that is on disk now in front of the same addresses", and the code can change
between two invocations, so a second sweep starts a third master rather than reporting that there is
nothing to do. A sweep that finds everything already on the newest master and says so would be a deploy
that silently did not happen.

### Without `command`

If your master is `systemd`'s — or a container entrypoint's — volucer cannot start a successor,
so the sweep reports the pool as unmanaged and exits non-zero:

```console
$ volucer workers restart --config /etc/volucer/volucer.toml
app: nothing replaced — volucer did not start the master behind unix:/run/app/workers.sock
     (this backend uses `attach` with no `command`), so restarting it — and therefore deploying —
     is its own supervisor's job
```

**On Windows this is the only arm there is.** `command` does not make a hand-over possible there:
the relay cannot be a path, so the two masters would have to share one `host:port`, and on Windows
the successor binds that port successfully — `SO_REUSEADDR` permits it — while every new
connection still goes to the predecessor. Volucer reports the failure and leaves the pool serving.
Leave `command` unset on Windows and deploy by restarting the master yourself.

The deploy is then yours, and the order matters:

1. New code on disk.
2. Start the successor master (its SDK publishes the relay by `rename`, so it can run beside the
   old one).
3. `volucer workers restart` — it will report `stale` for every slot until the relay leads to the
   new master, and `replaced` once it does.
4. `SIGUSR2` the old master to drain.

Doing 2 last is the one ordering that does not work: the sweep would re-dial onto the same master
and correctly report that nothing shipped.

### Why the relay must be a path, and must not move

The hand-over depends on `rename()` over a **unix socket path**. `relay` is startup-only — it is in
the restart-only list above — but that does not matter here, because the whole mechanism is
same-path-at-all-times: the successor publishes *the* path, and volucer never has to be told a new
address. A `host:port` relay can still be swept, but the two masters then have to agree on a port,
which is only possible if the predecessor stops listening first — so a `unix:` relay is the form
that supports a gap-free hand-over.

That also makes the hand-over **Unix only**, and the reason on Windows is sharper than "no
`AF_UNIX`". There is no `rename()` to publish an address with, so the two masters have to share one
`host:port` — and on Windows `SO_REUSEADDR` lets the successor **bind** that port successfully while
every new connection still goes to the predecessor. Measured: of twenty connections dialled after a
second listener bound the same port, the first listener accepted all twenty and the second none. So
the successor boots, holds a socket nothing reaches, and its `boot_id` never appears on the relay.

Volucer does not paper over this. A sweep reports the failure rather than looping until
`ready_timeout` expires with a confusing message:

```console
$ volucer workers restart --config /etc/volucer/volucer.toml
app: 0 slot(s) replaced — could not start a successor master (... did not start listening on
     127.0.0.1:9000 within 15s), so nothing was rolled; the deployment is exactly as it was
$ echo $?
1
```

The pool is untouched and the deployment is exactly as it was, which is the safe outcome — but on
Windows there is no setting that makes it succeed. Leave `command` unset there: a Windows `attach`
pool deploys the way `worker` does, by replacing processes. See
[the relay](02-BACKENDS.md#the-relay) for the address forms each platform accepts.

### What to watch

| Symptom | Cause |
| --- | --- |
| `stale` on every slot | the relay still leads to the predecessor; the master has not been restarted |
| `stale` with a `boot_id` reason | the workers' SDK predates `boot_id`; upgrade `sailantis/volucer-php-sdk` |
| The hand-over never retires the predecessor | slots are busy, so nothing was re-dialled; sweep again |
| Two masters left after a sweep reported complete | A sweep that did not settle (a `stale` or busy slot) keeps both deliberately; the next sweep finishes it |
| Every sweep starts another master | Expected: a sweep *is* a deployment, so it always brings new code. Use `workers.list` to see which master is serving |
| A `502` right after a hand-over | the successor could not boot — check its own output, which volucer passes through |

## Under Kubernetes

Kubernetes has no signals, so use the route. `preStop` gives the endpoint removal time to
propagate before the listener closes, so a request routed to a leaving pod is not refused:

```yaml
lifecycle:
  preStop:
    exec:
      # The pod is being removed from the endpoint list; this window is for the
      # load balancer to notice, before the listener closes.
      command: ["sh", "-c", "sleep 5"]
terminationGracePeriodSeconds: 40
```

`terminationGracePeriodSeconds` must exceed `[server] shutdown_timeout` **plus** the `preStop`
sleep, or the `SIGKILL` arrives mid-drain and produces exactly the truncation the drain exists to
avoid. The same relationship holds for `systemd`'s `TimeoutStopSec` and Docker's
`stop_grace_period`, where the drain has no separate `preStop` stage.

For the roll itself, run the same command the other platforms run, from an init container or a
CI step with cluster access:

```sh
kubectl exec deploy/app -- volucer workers restart --config /etc/volucer/volucer.toml
```

Because a sweep may be incomplete, wrap the loop above in `kubectl exec` rather than writing a
second one — the failure and busy cases are the same, and only the transport differs:

```sh
attempt=0
while [ "$attempt" -lt 30 ]; do
  attempt=$((attempt + 1))

  if report=$(kubectl exec deploy/app -- volucer workers restart --config /etc/volucer/volucer.toml --json); then
    exit 0
  fi

  case "$report" in
    *'"failed":[]'*) sleep 1 ;;
    *)
      echo "the roll failed, the new code does not boot: $report" >&2
      exit 1
      ;;
  esac
done
echo "the roll did not complete in $attempt sweeps" >&2
exit 1
```

A rollout that recreates pods does not need this — a new pod boots new code by definition. This
matters for the case the sweep exists for: **new code, same process**, which is what makes a
persistent worker fast in the first place.

## Under Docker

A container runs one volucer process, so the roll is `docker exec` against a running container:

```sh
docker exec app volucer workers restart --config /etc/volucer/volucer.toml
```

The container has to have the binary on `PATH` and the configuration readable at that path. The
published images satisfy both: the binary is `/usr/local/bin/volucer`, and the image's own
`CMD` already runs `serve --config /etc/volucer/volucer.toml`, so the mount an operator writes
is the same path this command reads:

```sh
docker run -v ./volucer.toml:/etc/volucer/volucer.toml:ro … volucer
```

If a deploy replaces the container instead, the roll is unnecessary: stop the old container
with a grace period longer than `shutdown_timeout`, and let it drain.

## Ordering, for a deploy that changes both

When a release changes the application *and* the configuration, the order matters:

1. Write the new code.
2. Reload configuration (`SIGHUP`) if the configuration changed in a reloadable way.
3. Roll the workers (`SIGUSR2`), sweeping until complete.
4. Restart only if the configuration changed something in the restart-only list.

Doing 3 before 2 is usually wrong: new code that expects a new site or route is served by a
server that has not read it yet.

For an `attach` backend with `command`, step 3 *is* the hand-over — start a successor master,
re-dial onto it, stop the predecessor — so there is nothing extra to do. Without `command` the
sweep reports the pool as unmanaged and step 3 is your supervisor's to perform; see
[Deploying an attached pool](#deploying-an-attached-pool).

For an `upstream` backend the same step takes the cheapest mechanism the file allows — a
`reload` command, a blue/green cut-over, or a restart. See
[Rolling one](02-BACKENDS.md#rolling-one-reload-cut-over-or-restart).

For an `external` backend step 3 is *not* the whole deploy, and the difference is worth reading
before choosing a pair: Volucer starts neither `php-fpm`, so a roll can run a side's `reload` or cut
over, but it cannot restart a pool. See
[Deploying an external pair](#deploying-an-external-pair).

## Deploying an `upstream` with a reload

**Start here.** If the origin can hand over in place, one `reload` command gives you a roll
that loses no request, with one address and one process. No pair, no second port.

```toml
[backends.app]
kind    = "upstream"
origin  = "http://127.0.0.1:3000"
command = 'gunicorn myapp.wsgi --bind {address}'
reload  = "kill -HUP {pid}"      # `{pid}` is the process volucer started
reload_timeout = "30s"
```

Then a deploy is:

```bash
# 1. Put the new code where the origin will pick it up.
# 2. Roll. The reload runs; the origin's own hand-over decides when the old generation may go.
volucer workers restart app
```

`volucer workers restart` needs `workers.restart` in `[status] allow`; `SIGHUP` to the server
works without a grant but rolls **every** backend, which is rarely what a deploy wants.

The right command for each runtime, because the flag is not portable:

| Runtime | `reload` |
|---|---|
| `gunicorn` | `kill -HUP {pid}` — the master re-forks, old workers drain |
| `puma` | `kill -USR2 {pid}` (or `SIGUSR1` for a phased restart) |
| `uvicorn` / `granian` | no hand-over; use a blue/green pair instead |
| Node under a cluster manager | your manager's own verb |
| Anything managed by systemd | `systemctl reload <unit>` — but then volucer does not own the process, so leave `command` out and let the deployment reload it |

**A reload that exits non-zero is a failed roll**, reported as such — it does not fall through to
a restart. That matters: falling through would kill the origin the command had just declined to
hand over, and report success for the operation that failed.

**When the reload is not enough, add the pair.** A reload cannot be undone: once the new
generation is live and misbehaving, the previous one is gone. A pair keeps both running, so
`volucer upstream switch` is a rollback. The two compose — declare the pair *and* a per-side
`reload`, and automated rolls hand over in place while a manual cut-over remains available.

## Deploying a blue/green `upstream`

Two addresses for one backend, so the code moves and the listener does not. The container image
starts neither side; Volucer does, from each side's `command`.

```toml
[backends.app]
kind    = "upstream"
active  = "blue"
ready_timeout = "20s"            # both sides inherit it

[backends.app.blue]
origin  = "http://127.0.0.1:3000"
command = 'node server.js --port {port} --tag blue'

[backends.app.green]
origin  = "http://127.0.0.1:3001"
command = 'node server.js --port {port} --tag green'
```

**Both sides are started at `serve`**, so a deploy is a switch and nothing else:

```bash
# 1. Put the new code where BOTH sides will boot from. Neither is restarted yet.
# 2. Roll: the inactive side is restarted with the new code, then traffic moves to it.
volucer workers restart app

# Or, when the sides boot their code fresh on every start and you want the cut-over alone:
volucer upstream switch app
```

Step 2 is safe to run under traffic: the successor is started and probed before the flip, and a
successor that will not start leaves the active side serving (the roll reports `failed`, the
site does not notice). `volucer check` prints both substituted command lines, so a successor
that cannot boot is visible before a deploy rather than during one.

**A roll restarts the inactive side; a switch does not.** `volucer workers restart` exists to
put new code live, so it stops the inactive side and starts it again from the file before
flipping. `volucer upstream switch` is the manual lever and flips to the successor as it is —
which is what a rollback wants. Use the roll after changing code, and the switch to change your
mind about which side is serving.

The two are exclusive in one direction: a deployment that also gives a side a `reload` command
gets the reload on every roll, because that rung is cheaper than any cut-over. A pair plus
`reload` is a good combination — automated rolls hand over in place, and `upstream switch`
remains available for an immediate manual cut-over.

**The side you retired is stopped.** A request already in flight to it is cut short: the
process is killed after the flip, so a response that has not started fails and a body already
streaming is truncated. Volucer cannot see inside the origin to wait for its requests, so it
does not pretend to drain — the flip guarantees only that nothing *new* reaches the old side.
If a single lost request is unacceptable, give the side a `reload` command instead and let the
origin's own hand-over do the draining:

```toml
[backends.app.blue]
origin = "http://127.0.0.1:3000"
command = 'node server.js --port {port} --tag blue'
reload = "kill -HUP {pid}"
reload_timeout = "30s"
```

A pair plus a `reload` command means a roll runs the reload, not the cut-over. The two are one
key apart, so pick one per deployment rather than expecting both — though a pair plus `reload`
is worth considering on purpose: automated rolls then hand over in place, while
`volucer upstream switch` stays available for an immediate manual cut-over.

**`active` is startup-only, and a restart comes back on the side the *file* names.** That is
deliberate — a reloadable `active` would let an unrelated `SIGHUP` (a certificate renewal, a
`logrotate`) flip traffic back mid-deploy — but it leaves one question a bare-metal deployment
has to answer: **if you switch to green and then restart, you are back on blue.** Two shapes
work, and the first is the one to reach for.

**Let the service definition decide.** `active` takes an environment expansion, and the
loader resolves `${VAR:-default}` before parsing, so the answer lives in one place and survives
every restart:

```toml
[backends.app]
active = "${UPSTREAM_SIDE:-blue}"
```

```ini
# /etc/systemd/system/volucer.service.d/side.conf — written by the deploy, then:
#   systemctl daemon-reload
[Service]
Environment=UPSTREAM_SIDE=green
```

A deploy is then: new code to the inactive side, `volucer workers restart app`, and write that
drop-in. The switch moved traffic; the drop-in makes it survive a restart. Nothing is stored
twice, and `volucer check` prints which side it resolved (`blue/green: pair, green active at
startup`), so a deploy script can verify it took. `-o backends.app.active=green` does the same
thing when the value belongs on the command line instead.

**Or accept that a restart is a rollback.** Volucer keeps no runtime state on disk and will not
rewrite your configuration file, so there is no third option in which the process remembers the
side you switched to. If a restart comes back on the previous release and that is unacceptable,
the environment shape above is the fix rather than a state file: one instance's state file
cannot answer for a second instance, while a unit definition answers for every process it
starts.

## Deploying an `external` pair

Two `php-fpm` pools on two sockets. Volucer starts neither, so the deployment runs both and the
split is what makes two things possible that a single socket cannot do: **a PHP major-version
upgrade**, and **a rollback**.

```toml
[backends.fpm]
kind   = "external"
active = "blue"
max_connections = 64            # one budget for both sides

[backends.fpm.blue]
socket = "unix:/run/php/php8.3-fpm-blue.sock"
reload = "systemctl reload php8.3-fpm@blue"

[backends.fpm.green]
socket = "unix:/run/php/php8.3-fpm-green.sock"
reload = "systemctl reload php8.3-fpm@green"
```

Under systemd that is two units on two sockets, which is a drop-in each rather than one file:

```ini
# /etc/systemd/system/php8.3-fpm@blue.service.d/pool.conf
[Service]
ExecStart=
ExecStart=/usr/sbin/php-fpm8.3 --nodaemonize --fpm-config /etc/php/8.3/fpm/blue.conf
```

The pools must not share a socket, and Volucer refuses a pair that does: a switch between one address
and itself reports success and moves nothing.

### Upgrading the interpreter

A `systemctl reload` hands over to a new master of the **same binary**, so it cannot change a PHP
major version. Two pools can, because they are two binaries:

```bash
# 1. Install php8.4 and give it its own socket, on the side that is NOT serving.
systemctl enable --now php8.4-fpm@green

# 2. Point the green side at it in volucer.toml, then cut over.
volucer external switch fpm

# 3. If the new version misbehaves, switch back. Both pools are still running.
volucer external switch fpm

# 4. Once it has held, move blue to php8.4 too and delete the old pool.
```

Step 3 is the whole point of the pair: `systemctl reload` has already replaced the generation that
worked, while a cut-over has not touched either pool.

### Deploying code, rather than an interpreter

**A switch does not deploy.** Volucer starts neither server, so a roll's cut-over puts traffic on
whatever the other pool is already running. In order:

```bash
systemctl restart php8.3-fpm@green   # 1. the new code, on the idle pool
volucer external switch fpm          # 2. put traffic on it
```

**Use `switch` here, not `workers restart`.** A roll runs the *active* side's `reload` and does not
cut over — which is the right thing for a reload (the active generation hands over in place) and the
wrong thing for this sequence, because the pool you just restarted is the *inactive* one. With a
`reload` on the active side too, a roll reloads that side and moves nothing.

`volucer workers restart` is still the right verb when you want a reload without a switch, and it
reports honestly in the case that matters: on a pair with no `reload` at all, a roll can only cut
over, so it marks the backend `stale` rather than `replaced` — `POST /workers/restart` answers `202`
and `volucer workers restart` exits non-zero with the reason, rather than reporting a deploy it
could not make.

The failure mode to know: a rollout that switches without restarting anything. The switch succeeds,
the site serves, and it serves the previous release — which is why the log line says so in those
words.

### What is safe under traffic

The successor is **probed** before the flip — a TCP or unix connect, which is the one thing Volucer
can check about a process it did not start. A pool that is not listening is a `409` and the active
side keeps serving, so a deploy that lost a step fails without an outage.

The flip itself stops nothing. Unlike an `upstream` pair, whose retired side is a process Volucer
kills, both pools here keep running: a request already in one finishes there and a streamed body is
not truncated.

## What to watch

| Symptom                              | Cause                                                                         |
| ------------------------------------ | ----------------------------------------------------------------------------- |
| The roll never completes             | Every slot stays busy. Bound it with `max_requests`.                           |
| A `502` during a roll                | The application failed to boot: the slot was replaced and the replacement died. |
| A `503` during a roll                | Every slot is busy and `max_wait` expired. Capacity, not a broken deploy.      |
| A truncated response at deploy time  | The supervisor's grace period is shorter than the drain.                      |
| New code not live after `SIGHUP`     | Expected — `SIGHUP` does not deploy code.                                     |
| New code not live after a roll       | On `attach`, every slot reported `stale`: the master was not restarted.      |
| The whole pool restarts after a quiet period | Every worker read a socket deadline as a close at once. See below. |


The two error codes are worth telling apart, and the distinction is deliberate rather than
incidental: a pool that could not take the request at all is `503` because nothing was attempted
and a retry may work, while a backend that was reached and failed is `502`. A deploy that
produces a burst of `503`s is a capacity question; one that produces `502`s is looking at the
application.

The sweep logs one line per backend with what it replaced, skipped and failed, so a deploy log
answers "did this roll?" without a second command.

### A quiet minute, and why a whole pool can go at once

The row about a quiet period is worth reading before it happens, because the failure is
unmistakable once seen and silent until then.

PHP caps how long a single stream read may block (`default_socket_timeout`, **60 s** by default),
and a read that has hit that cap returns the *same value* as a peer closing the connection: an
empty string. A worker that does not consult `stream_get_meta_data()['timed_out']` or `feof()`
cannot tell them apart, and the SDK's loop read an empty string as *"the server is finished with
me"* — which is the correct reading of a close and the wrong reading of an idle deadline. So every
worker in a pool ends itself about one deadline after its last request, and the server replaces all
of them at the first request after the gap. One deployment is fine under load and loses its whole
pool every time it goes quiet.

Two independent defences, and a deployment wants both:

1. **The worker ignores its own read deadline** (`sailantis/volucer-php-sdk`, fixed after `v0.2.0`).
   This is the real fix. A deadline belongs on a *request*, which the protocol already bounds with
   `request_timeout`; it must not be able to end an idle process.
2. **The server pings idle slots** so no read ever goes long enough to hit a deadline:

   ```toml
   [backends.app]
   idle_ping = "20s"   # under any deadline you cannot change
   ```

   `idle_ping` is opt-in and capability-gated: nothing is sent until a worker advertises
   `answers_ping` in its handshake, because an older worker treats an unknown frame as a protocol
   error and exits rather than ignoring it. A misconfigured keepalive therefore costs nothing — it
   logs `idle_ping is set but no worker advertised answers_ping` once and stays quiet. It is not
   a substitute for (1), because it cannot protect a pool with an un-upgraded worker *and* a
   deadline shorter than the interval.

If you cannot upgrade the SDK, `php -d default_socket_timeout=-1` on a worker's command line keeps
the deadline out of its inherited connection — but treat that as a mitigation, not a fix, since
anything the worker itself boots can put a deadline back.
