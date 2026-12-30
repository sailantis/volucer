# The HTTP cache

Volucer can hold cacheable responses in memory and answer the next request from them,
without reaching a worker, a FastCGI process, an HTTP origin or the filesystem. It also
supports exact purge and class-based ban, so a changed page can be retired the moment it
changes rather than when its lifetime happens to expire.

The cache is **off by default**. An upgrade changes nothing until a deployment writes
`enabled = true`, and no request pays for a cache that is not configured.

This chapter is the policy: what may be cached, for how long, and what to do when it is
wrong. The reference for every key is [`[server.cache]`](01-CONFIGURATION.md#servercache).

## Where it sits, and what it is not

The cache is not a replacement for the static-file layer. Static files already have
ETags, revalidation, range support, precompressed variants and streaming. Caching a
static representation is an optional acceleration for bounded, frequently served files,
and it stays opt-in because a cache hit can outlive the deploy that replaced the file.

Cache policy is **independent of the route table**, deliberately. A route answers "which
layer or backend serves this request"; a cache rule answers "may this response be stored,
and for how long". The two overlap on paths constantly, and the overlap is the design
rather than a compromise:

- a cache rule may match a path no route mentions, because the default backend serves it;
- a route may name a backend whose responses a rule caches, without the rule ever spelling
  the backend;
- a backend can be changed without touching cache policy, and a TTL can be changed without
  touching routing.

The consequence is that an operator can review caching without reading the route table,
and add routes without re-deciding lifetimes.

## The safe defaults, and why each one is conservative

| Condition | Result | Why |
|---|---|---|
| No `enabled = true` | Nothing is cached | An upgrade must not change which responses a deployment stores. |
| Any `Cookie` header | Bypass | A response to a request with a cookie may be that client's. A name list fails open. |
| Any `Authorization` header | Bypass | Same reasoning, and there is no safe allow-list in this release. |
| `Range` header | Bypass | A range is a fragment; a cache that stored one under the full URL would serve the wrong bytes. |
| `Set-Cookie` in the response | Not stored | Storing it would hand one client's session to every subsequent client. |
| `Cache-Control: private` / `no-store` | Not stored, or revalidated | The application's own statement outranks any rule. |
| No origin lifetime and no rule `ttl` | Not stored | Heuristic freshness from `Last-Modified` is never applied. |
| Status outside the rule's `status_codes` | Not stored | 4xx/5xx origin errors are not cacheable, except the negative-cache opt-in — which is read from the *response*, so a status-only overlay and `negative_ttl` both take effect. |
| Status listed in `[server.cache.bypass] status_codes` | Not stored, whatever a rule says | The deny-list is a response condition and is consulted after the response exists, beside the rule's own set. |
| Response larger than `max_object_bytes` | Streamed, never committed | One large download must not evict a shard's worth of pages. |
| Static file with `allow_static = false` | Filesystem path, unchanged | A stale asset after a deploy is invisible until it matters. |

A bypass is **hard**: it is consulted before any rule, and a site's conditions are added
to the deployment's rather than replacing them. A site can make caching stricter and
cannot make it looser, so there is no spelling for "cache this even though the server
bypassed it".

## Choosing a lifetime

The rule of thumb is that a short lifetime plus good invalidation beats a very short
lifetime alone. One to five seconds is technically possible and usually a poor trade: it
puts the full origin load back while making invalidation races more likely.

| Kind of content | Starting point | Notes |
|---|---|---|
| Fully personalised (dashboard, cart, account) | bypass | These should never reach the cache at all; a cookie is already enough. |
| Semi-dynamic (product pages, articles) | `ttl = "15s"` | The common case. |
| Public pages with reliable tag invalidation | `"30s"` to `"120s"` | Longer is safe when purge is immediate and tested. |
| Nearly static HTML | `"1m"` to `"5m"` | Only with an invalidation story or versioned URLs. |
| Hashed assets | `"30d"` to a year | The filename is the version, so the lifetime is a formality. |
| Ordinary assets | `"7d"` to `"30d"` | Purge or a generation change is the fallback for an unversioned file. |
| `404` / `410` | `negative_ttl = "60s"` | Short and explicit, because the page may appear later. |

The starting point for a semi-dynamic page is:

```toml
[[server.cache.rules]]
name = "html"
paths = ["/*"]
ttl = "15s"
stale_while_revalidate = "45s"
stale_if_error = "120s"
require_public = true
```

`stale_while_revalidate` is what makes a short TTL comfortable: one request refreshes
the entry while everybody else is served the copy that is a few seconds old. It is not
an extension of the lifetime — an entry past its lifetime *plus* the stale window is not
served at all.

## Ordering, and why it is load-bearing

Rules are scanned in declaration order, and **the first one whose selectors all match
wins** — the same convention the route table uses, applied to a different question. So a
specific rule must be written above a general one.

One shape is special enough to state on its own. A rule that names **only**
`status_codes` cannot be decided from a request, so it is an *overlay*: it decides the
lifetime of the statuses it names and leaves every other request to the rule that
matched. `negative-caching` is the canonical one:

```toml
[[server.cache.rules]]
name = "negative-caching"
status_codes = [404, 410]
ttl = "60s"
```

Without that treatment, such a rule placed first would claim every request and make every
later rule unreachable, and placed last it would never apply. It is now correct wherever
it is written, which is the point: a configuration whose meaning depends on a line's
position is one an operator can get wrong without noticing.

Two overlaps are still real and are reported rather than corrected:

- a rule whose selectors are a subset of an earlier rule's can never match anything new;
- a rule serving `.png` under `/assets/*` is *partly* unreachable when an earlier rule
  already claims `/assets/*`, and still applies elsewhere.

`volucer check` prints every rule with its effective TTL and reports the rules nothing can
reach, so the mistake is visible before traffic finds it.

## The static-file overlap, which needs one key

`[server.static_files]` emits `Cache-Control: public, max-age=3600` by default. With
`respect_origin_headers = true`, which is the cache's default, a rule that serves `.html`
with `ttl = "15s"` would therefore be cached for an hour — the origin directive wins.

A rule that must decide the lifetime of a file states what it means:

```toml
[[server.cache.rules]]
name = "html"
paths = ["/*"]
extensions = ["html", "htm"]
ttl = "15s"
respect_origin_headers = false
```

That key exists per rule rather than globally for exactly this reason: a deployment may
well trust its dynamic origin's lifetimes and not its file layer's.

Static caching also needs `allow_static = true` on the policy, which is off by default.
With it off, a rule still governs dynamic responses and the static layer keeps its
existing behaviour entirely — same `stat`, same ETag, same ranges, same precompressed
variants.

## Pools: sizing a working set without sizing every site

`[server.cache]` **is** the default pool. `[server.cache.pools.<name>]` adds more with the
same storage keys, and a site names one:

```toml
[server.cache]
enabled = true
max_bytes = "256MiB"
max_object_bytes = "2MiB"

[server.cache.pools.assets]
max_bytes = "4GiB"
max_object_bytes = "64MiB"
eviction = "ttl-first"

[sites.shop.cache]
pool = "assets"
default_ttl = "15s"
```

A pool states storage and nothing else — a driver, a bound, an eviction policy and a
collapse wait. A site states policy and nothing else. A site that needs its own bound
gets its own pool, which is one table rather than a second inheritance path.

The shard budget is divided across pools, so ten pools do not multiply the lock count. A
`scope = "shared"` pool has a larger budget — 64 shards rather than 16 — because its shard locks are
one set for the whole deployment rather than one set per worker; the count is capped at
`max_bytes / max_object_bytes`, so an object the pool's object bound allows still fits a shard's share.
`eviction = "lru"` (the default) drops the least recently used entry in a shard;
`"ttl-first"` drops the soonest to expire, which suits a pool holding many short-lived
objects with different lifetimes.

A pool no site names is reported by `volucer check` as memory nothing will fill, rather
than allocated silently.

## One cache for every worker: `scope = "shared"`

Under `embedded_prefork` the default is one pool **per worker process**: a cold URL is filled once per
worker, `max_bytes` is a bound per worker, and a control-plane purge is fanned out to every worker by
the sidecar. `scope = "shared"` makes the pool **one** for the deployment:

```toml
[server.cache]
enabled = true
scope = "shared"
max_bytes = "256MiB"

[backends.app]
kind = "embedded_prefork"
module = "/path/to/volucer_php.so"
processes = 4
request_timeout = "30s"
```

The supervisor creates one `memfd` region per shared pool **before** it forks, and publishes its
descriptor in the environment (`VOLUCER_SHARED_CACHE_<hex pool name>` = `<fd>:<len>`); the manager
and every worker map the same pages. What follows from one set of pages:

- **A fill anywhere is a hit everywhere.** A URL requested once is in the cache for every worker,
  not once per worker. Measured on a 4-worker prefork deployment with a fixture origin, the
  cross-worker hit ratio for a fresh set of 300 URLs went from **25%** (per-worker pools — only the
  connections the kernel routed back to the worker that filled them hit) to **100%**.
- **`max_bytes` bounds the deployment**, not each worker. Four workers with `max_bytes = "256MiB"`
  hold 256 MiB in total, not 4 × 256 MiB.
- **A purge, ban, clear or stale mark reaches every worker at once**, because the invalidation
  counter and the purge records are also in the region. A fill that was already at the origin when
  a purge landed still refuses its answer, in any worker.
- **`Vary` is shared too**, so every worker builds the same variant key for a URL.

What it costs, and what it cannot do:

- **A hit takes a shard's process-shared lock, and a hot key is one lock for every worker.**
  Each shard holds a process-shared, robust `pthread_mutex_t`; a hit takes it, copies the entry's
  bytes out (unless this worker already holds the decoded entry — below), stamps recency and
  releases it before decoding. A shared pool is spread over up to 64 shards rather than 16, and
  each worker keeps a bounded memo of decoded entries, so a repeated hit pays the lock and a bucket
  probe rather than a copy and a decode. Measured with `wrk` on a separate client VM against a
  10-worker prefork deployment, warm cache, 3 interleaved rounds, 15% cache-bypass mix, the four
  benchmark routes at c=64–384 are **93–106%** of the per-worker arm (382k vs 393k req/s on `/echo`
  at c=384); a pure-hit run with no bypass is **96–101%**. p99 latency is within about 5–12% of the
  per-worker arm, and resident memory is the same.
- **A hit copies the body** out of the mapping into the response, where a per-worker memory pool
  hands back the same `Arc`'s bytes. That is what makes a hit safe to serve after the shard lock is
  released and the entry could be evicted by another worker. A worker that hits the same entry again
  serves the decoded `Arc` from its own memo, keyed by the block's region-wide sequence number and
  bounded to a small fraction of the pool's bytes, so the copy and the decode are paid once per
  (worker, entry) pair rather than once per hit.
- **Request collapse stays per worker.** It is a guard over an in-flight fill; two workers can fill
  the same cold key at once, and every request after that is a hit.
- **It needs Linux and a local epoch.** The region is a `memfd` mapping with robust process-shared
  mutexes inside it, and a `redis` epoch would be a second, contradictory invalidation counter beside
  the one in the region. Both drivers work: with `driver = "disk"` the region holds the **index**
  (metadata, the `Vary` table, purge records and the shard locks) and the bodies stay one
  `xx/yy/<name>.cache` file per variant under the pool's `path`. The supervisor takes the directory's
  exclusive lock for the deployment's lifetime, scans the directory and replays the invalidation
  journal into a fresh index before it forks, and compacts the journal afterwards; the index is
  rebuilt from the files at every start rather than persisted. A hit copies only the small record and
  file name from the index, then maps the file read-only and serves a zero-copy slice of the page
  cache; a removal unlinks the file after the shard lock is released. A worker killed mid-removal can
  leave a file the index no longer names; the next start does not admit it (and removes corrupt or
  expired ones), so leaks are bounded and reconciled by a restart. `volucer check` prints the scope
  and driver for each pool.
- **A worker killed while holding a shard's lock does not take the cache down.** The next worker to
  lock that shard gets `EOWNERDEAD`, makes the mutex consistent, and repairs the shard: the entry
  index is rebuilt from the blocks that are still intact and the arena's free list is rebuilt from
  the block chain. A worker killed mid-insert loses at most that half-written entry.

The status listener's cache document reports `"scope": "shared"` for such a pool, and its purge and
ban routes act on the one region, so a control-plane purge issued through the `embedded_prefork`
sidecar reaches every worker.

### Invalidation under `embedded_prefork`

The status listener lives in the prefork **sidecar**, which owns no request-path cache of its own, so
its cache routes reach the workers over a private control socket the supervisor creates before it
forks:

- With `scope = "shared"` the sidecar maps the same region the workers map and acts on it directly.
- With `scope = "worker"` the sidecar fans **every** cache route out to every worker — `GET /cache`
  merges the workers' reports, and `POST /cache/purge`, `/cache/ban` and `/cache/clear` broadcast to
  all of them, summing the entries removed and reporting the highest generation. A worker that is
  dead or unreachable is skipped; if a mutation reaches no worker at all the route answers `502`.
- `[server.cache.purge] on_roll` is applied by the supervisor after a **completed** generation swap:
  a shared pool is cleared or marked stale directly, and a worker-scope pool is invalidated through
  the same fan-out, so a worker's `worker-<index>` disk directory does not keep serving entries
  stored before the roll.

`GET /cache` and the mutation routes exist only when `[status]` is configured (the sidecar is what
serves them) and the deployment's `[status] allow` grants them (`cache.read`, `cache.purge`,
`cache.ban`).

## Purge and ban

Invalidation is local to this process: **two Volucer processes do not share it**, so a deployment behind a load
balancer must reach every process or use a short lifetime.

- **Purge** removes every known variant of one canonical URL.
- **Ban** invalidates by selector: a tag, or a URL prefix.
- **Clear** empties the HTTP cache namespace, and never touches `volucer-kv`.

Tag ingestion is what gives an application a way to say "this page depends on product 7", so a change can invalidate
it without knowing every URL that mentioned it:

```toml
[server.cache.purge]
enable_tags = true
```

With it on, a backend's `Surrogate-Key` / `Cache-Tag` is read, validated and stored, and then **stripped before the
client sees it** — it is control metadata for this server, not something a public client should receive. The strip
covers **every** response, including the ones a cache never holds: a request carrying `Cookie` or `Authorization` is
bypassed before any fill exists, and those were the responses the header used to reach.

**The routes, the grants, the race with an in-flight fill and the CLI are below**, under [Purge and ban](#purge-and-ban-1);
this section is the configuration side.

Changing a cache configuration makes its old entries unreachable rather than wrong,
because the generation number and the rule's name are both part of the cache key: a rule
narrowed from `/*` to `/blog/*` cannot keep serving the pages it used to hold. What a
reload does **not** do is free the bytes — `max_ttl` is what eventually does — and a changed
*scalar* still applies to entries the old policy would have stored. Purge, or wait out
`max_ttl`.

## A browser lifetime

A rule's `browser_ttl` writes `Cache-Control: public, max-age=<seconds>` (plus `, immutable` when
`immutable = true`) on answers served from this cache, replacing the origin's directive; `Age`
still tells the browser how much of the lifetime is spent. A browser copy cannot be purged, so
`browser_ttl` above `max_ttl` is refused at check/startup, as is `immutable` without `browser_ttl`
and either key on a status-only rule. Misses and uncached responses keep the origin's own headers.

## What it does not do

- It does not cache `POST` or any other method that changes state.
- It does not make an unwilling origin cacheable. There is no `force_public`.
- It does not apply heuristic freshness. An origin that states nothing is cached only
  when a rule states a lifetime, and its response was `public`.
- It does not support regular-expression path rules. A path pattern is a literal prefix
  or an exact path, so what a rule can match is bounded by what a reader can see.
- It does not share **entries** across separate Volucer processes (a load-balanced fleet). A shared
  epoch shares the invalidation counter, so a purge reaches every instance, but each process keeps its
  own bytes (in its heap or in its own disk directory). Under `embedded_prefork` the `scope = "shared"`
  pool *does* share them among the forked workers of one deployment, through one shared-memory region;
  sharing them across separate machines needs a distributed store, and that is a later phase.
- **It does not serve a stale entry** outside the windows below: past `stale_if_error` an
  entry is dead, and the origin's failure is the client's.
- **It does not cache an unknown-length response.** A relayed response and an origin's
  chunked answer are passed through untouched, because reading one to see how big it is
  would turn a stream into an out-of-memory. `Content-Length` on the response is what
  admits an entry.
- **It does not cache a gRPC reply.** Its encoding is negotiated inside the protocol and
  its status travels in trailers a stored entry has nowhere to put.

A deployment that needs one of these today has one honest option: a short lifetime. The
shared-storage phase is what removes the last two.

## Where it sits, precisely

Three producers answer a request — the static layer, an origin, and a worker or CGI
process — and the cache is one adapter in front of all three rather than three
implementations beside them:

1. the site and the route are resolved, and a route redirect answers before the cache is
   consulted;
2. the cache decides from the request alone — method, path, host, headers — and looks the
   entry up, which reaches neither a backend nor the filesystem on a memory hit (a disk
   pool reads its own mapped file, which the operating system keeps in the page cache);
3. the producer answers, and its response is offered to the cache on the way out;
4. the stored bytes are what the client would have received, so a hit replays the origin's
   header list verbatim except for the two headers a cache owns.

The two it owns are worth stating because a cache that got either wrong would be a server
pretending to be the origin:

- **`Age` is derived per response**, from the stored `Date` and the entry's own age. It is
  never stored, because a constant ages in the wrong direction. It includes time the
  response spent in an upstream cache, which is what RFC 9111 §4.2.3 requires and what a
  downstream cache keys its own freshness off.
- **`Content-Length` is recomputed** from the bytes actually sent, and never stored. A
  stored length and a stored body can disagree after a compression decision, and only one
  of the pair can be right.

Everything else — `Content-Type`, an application's own `X-*`, `Location` on a `301` — is
stored and replayed verbatim. `Date` is stored, and stamped at fill time when the origin
sent none, because a cache with no baseline cannot compute an age at all.

`Strict-Transport-Security`, the request id and this server's trace headers are added
**after** the cache, per response, and are never stored — an HSTS policy must not be
replayed on a cleartext answer, and a stored request id would be one request's id handed to
every subsequent client. A hit and the miss that filled it therefore produce the same final
header set, which is a test rather than an intention.

**`HEAD` is answered from a `GET` entry and never creates one.** RFC 9110 §9.3.2 makes a
`HEAD` response the `GET` response's header section, so reading the entry is exactly right;
filling one would store an empty body beside a `Content-Length` describing bytes that were
never sent, and the next `GET` would receive a truncated page. The one remaining piece is
the body itself: HTTP/1.1 suppresses it in the protocol layer, and **HTTP/2 and HTTP/3 do
not**, so the front-end drops it once for every producer, at the point every response
passes through. Without that, a `HEAD` over `h2` wrote the whole body as `DATA` frames —
bytes the request existed to avoid, and a protocol error to an `h3` client. That drop is
asserted on the frames rather than on a client's view, because every client library
suppresses a `HEAD` body itself and would hide the bug.

## Checking a configuration

`volucer check` answers the questions the file cannot:

```text
  cache:
    enabled: 1 pool(s), 16 shard(s) in total
    pool default: 256 MiB, 2 MiB max object, 16 shard(s), eviction lru
      sites:           <default>
    <default>:
      pool:            default
      default ttl:     0s (a response whose origin states no lifetime)
      negative ttl:    1m
      max ttl:         365d
      stale:           30s while revalidating, 1m if the origin fails
      collapse wait:   2s (a request waits this long for another's fill, then asks the origin itself)
      origin headers:  respected (s-maxage/max-age wins up to max ttl)
      static files:    cached (allow_static is on)
      diagnostic:      off (no response says whether it was cached)
      tags:            Surrogate-Key / Cache-Tag are read and stripped before the client (purge.enable_tags = true)
      purge routes:    cache.read, cache.purge, cache.ban
      purge mode:      hard — the entry is removed, so the next request is a miss
      key:             host, scheme, raw query
      bypass on:       any cookie; Authorization, Range; status 400, 401, 403, 500, 502, 503, 504
      bypass paths:    /admin/*, /checkout/*, /login
      rules, first match wins:
        static-assets-long: paths /static/*, /assets/*; extensions .css, .js, .png, ttl 30d, default statuses
        html-semi-dynamic: paths /*; extensions .html, .htm, ttl 15s (inherited), default statuses
        negative-caching: by response status, ttl 1m, statuses 404, 410
```

It prints the resolved values rather than the tables as written, because a rule that
states no lifetime inherits one and a site that states no rules uses the deployment's —
and those are exactly the answers an operator cannot get from the file alone. That is why
an inherited lifetime is printed as **the number plus the word**, not as the word: the
number is what the operator came for, and `(inherited)` alone would send them to another
line to find it.


## Concurrent requests, stale copies, and a failing origin

Three behaviours that belong together, because all three answer the same question: what
happens when the entry cannot simply be served.

**Request collapse.** A miss makes one request the *owner* of the fill. Every other
request for the same representation waits for it, for at most the pool's `lock_wait`, and
then re-checks the cache: sixteen concurrent requests for a cold page produce one origin
request and sixteen answers. A wait that expires is an ordinary origin request — the
collapse is an optimisation, and an optimisation that can fail has to fail **open**, or the
cache would convert one slow page into an outage. `lock_wait = "0s"` switches the waiting
off and leaves the ownership on.

**Only the first wait may wait, and that bound is what makes the whole thing safe.** An
owner is allowed to store nothing — a `no-store` answer, a `private` one, a body whose
length it cannot state — so a waiter that re-looks after joining one can find the store
still cold. It then asks the origin itself, which is the same fail-open direction the
`lock_wait` expiry takes. Waiting a second time would be waiting for a fill that has
already finished.

**`stale-while-revalidate`.** An entry past its freshness lifetime but inside this window
is served **immediately**, while exactly one request refreshes it. That request is a real
request that was going to reach the origin anyway: it fetches normally and is answered
with the fresh copy. So `ttl = "15s"` with `stale_while_revalidate = "45s"` means no client
ever waits on a cold fill after the first one, and a page that changes every twenty seconds
is still served from memory.

There is no synthetic request and no background task. The refresh is a normal request
whose answer replaces the entry, which is why rate limits, the access list, the access log
and request ids keep describing requests somebody actually made. The cost is that the
owner pays the origin's latency; the benefit is that nobody else does.

**`stale-if-error`.** A stale entry inside this window is served *instead of* an origin
failure — a `500`, `502`, `503` or `504`, or a connection that could not be made at all.
RFC 5861 §4 names exactly these, and the window is re-checked when the failure arrives, so
an entry that has aged out is not rescued by a break that happened later.

The two windows are separate numbers and separate metrics (`result="stale"` versus
`result="stale-if-error"`), because they describe opposite situations: the first is a busy
site working as designed, the second is an outage someone should be paged for.

```toml
[server.cache]
enabled = true
lock_wait = "1s"
stale_while_revalidate = "30s"
stale_if_error = "60s"

[[server.cache.rules]]
name = "html"
paths = ["/*"]
ttl = "15s"
stale_while_revalidate = "45s"
stale_if_error = "120s"
```

**The diagnostic header.** `diagnostic = true` writes `X-Volucer-Cache` on every response:

| Value      | Meaning                                                             |
|------------|---------------------------------------------------------------------|
| `HIT`      | a fresh entry answered                                              |
| `REFRESH`  | the entry was stale, this request refreshed it from the origin      |
| `STALE`    | the entry was stale, another request was already refreshing it      |
| `ERROR`    | the entry was stale and was served because the origin failed         |
| `MISS`     | nothing usable was cached; a producer answered                      |
| `UNCACHED` | this site has no cache, or a bypass table refused the request        |

**Every response gets one**, including the ones a cache cannot hold: a redirect, a relayed
body of unknown length, a `5xx`, a gRPC reply, an error page. That is by construction rather
than by care — the header is settled once, at the single point every response passes
through, from what the request recorded on its way there. A producer that had to remember
to write it would be a list that is incomplete, and the response that was forgotten would
carry no header at all, which reads as a request the cache never saw.

`MISS` therefore covers more than "the origin answered": it also means "a producer answered
and this cache could not hold the result". The distinction is in the metrics — an insert
that was refused is `refused_total` — not in a word that is visible to the public internet.

**The same settlement counts the outcome, once.** Each request records exactly one of
`hit`, `miss`, `stale`, `stale-if-error`, `revalidated` or `bypass`, whatever path it took,
so the series sum to the traffic and a hit ratio is `hit / (hit + miss + ...)`. Two
consequences worth knowing:

- a request that was past every window, reached the origin and was then answered from a
  stale copy under `stale-if-error` is `stale-if-error`, not `revalidated`: the label
  describes what the client received;
- a request that waited for another's fill and was answered from the result is a `hit`, and
  one that waited, found the store still cold — an owner is allowed to store nothing — and
  then asked the origin itself is a `miss`. Neither ever counts twice.

It is **off by default** and server-only. A cache that announced itself on every public
response would tell the internet how a deployment is built; the header is worth having
exactly while an operator is investigating, where it saves the difference between "the
cache is not working" and "this rule does not match". The value is a closed set and never
names a key, a pool, a tag or a backend.

## Purge and ban

A TTL is a promise that an entry will *eventually* be replaced. An invalidation is a statement that it must be replaced
**now**, and the two are not the same feature: a deployment whose pages are correct for 30 seconds still needs a way to
make them correct immediately after an edit. That is what the control plane is for.

It lives on the **private status listener**, never the public one, and a route exists only when the deployment granted
it:

```toml
[status]
listen = "127.0.0.1:2114"
allow = ["cache.read", "cache.purge", "cache.ban"]

[server.cache.purge]
enable_tags = true      # accept Surrogate-Key / Cache-Tag from the origin
soft_purge = false      # what a purge does when the request states no mode
```

| Grant         | Routes                                                         |
|---------------|----------------------------------------------------------------|
| `cache.read`  | `GET /cache` — pool names, bounds, occupancy, invalidation generation |
| `cache.purge` | `POST /cache/purge` — one URL, every variant of it              |
| `cache.ban`   | `POST /cache/ban`, `POST /cache/clear`                          |

**An ungranted route answers 404, not 403.** A route the file did not open does not exist, and a 403 would tell a
caller one does. That is the same rule the worker routes follow, and the same reason: an endpoint an attacker can
enumerate is an endpoint worth probing.

**A mutating grant beside a wildcard `[status] listen` is refused, not warned about.** `listen = "0.0.0.0:2114"` with
`cache.ban` granted is an unauthenticated purge endpoint on every interface, which is a remote "empty this cache"
button; the refusal names the address so the fix is obvious. The wildcard check recognises **`::` and the IPv4-mapped
form `::ffff:0.0.0.0`** as well as `0.0.0.0`, because the mapped spelling parses to an IPv6 address whose own
"unspecified" test is false while Linux — with the default `bindv6only=0` — treats it as the IPv4 wildcard. A refusal
that misses one spelling of the address it refuses is not a refusal.

### Purging one URL

```bash
curl -X POST http://127.0.0.1:2114/cache/purge -d '{"url": "https://example.test/products/7?currency=EUR"}'
# {"completion":"synchronous","generation":4,"matched":1,"operation":"purge"}
```

`matched` is how many entries were removed — every variant of the URL, across every pool, because a URL does not name a
pool. `generation` is the invalidation counter, and it is the number that matters for the reason below.

**The URL is compared against what the key actually stored**, so a selector that omits the scheme or the host matches
any, and a selector that states one the key policy leaves out also matches. That is the safe direction: purging a
different host's copy is a miss at the origin, while refusing to purge because an operator copied a URL from a browser
against default settings would be a purge that silently did nothing.

`"mode": "soft"` (or `soft_purge = true` in the file) **marks instead of removing**: the entry's lifetime becomes zero
and the next request is answered from the copy while one request refreshes it. Use it when a thundering herd at the
origin is worse than serving one stale page.

### Banning by selector

```bash
curl -X POST http://127.0.0.1:2114/cache/ban -d '{"kind": "tag", "value": "product:7"}'
curl -X POST http://127.0.0.1:2114/cache/ban -d '{"kind": "url-prefix", "value": "/products/"}'
curl -X POST http://127.0.0.1:2114/cache/ban -d '{"kind": "tag", "values": ["product:7", "category:shoes"]}'
```

A **tag** comes from the origin's `Surrogate-Key` or `Cache-Tag`, read only when `enable_tags = true`. Both headers are
this server's control metadata, so they are stripped before the response reaches a client — an invalidation handle in a
public response is a handle anybody can use.

**That strip applies to every response this server writes, not only to the stored copy**, and the distinction was a
real bug: a request carrying `Cookie` or `Authorization` is bypassed before any fill exists, so a strip inside the fill
covered the cache's own answers and left the header on every logged-in user's response. It is now applied where every
response is settled — the same place the diagnostic word is — which is the only point a bypassed request, a `304` and
an error page all pass through.

A **URL prefix** is a literal prefix, not a pattern, and it is matched against the request path — what an operator reads
in an access log. No selector can be written that makes a ban cost more than the string comparison it is.

**A prefix that matches every path is `clear`, and it is confirmed like one.** `""` is a prefix of every string and
`"/"` is a prefix of every path this server can serve, so either one empties every pool — through a route whose example
bodies all look harmless. It is refused without `{"confirm": true}`, matching the rail below, because the capability is
real and only the accident needed preventing.

`POST /cache/clear` empties every pool and **must be confirmed** with `{"confirm": true}`. An accidental clear is the
most expensive mistake on this surface, and a default that empties a warm cache on a typo would turn one request into a
thundering herd.

### Why a purge cannot be undone by a fill already in flight

The race that makes an invalidation trustworthy. A request that missed reads the store, goes to the origin, and stores
what it gets. A purge that lands while that request is at the origin would be undone by its answer — the operator who
purged a page and then saw the old one would have to purge twice, with nothing anywhere saying so.

So the store keeps a monotonic **invalidation generation**. A fill reads it *before* it reaches a producer, and refuses
to store an answer whose reading has moved:

- the refusal is `refused_total{reason="invalidated"}`, which is the number that says a deployment is purging more than
  its TTLs suggest it needs to;
- it costs a request or two at the origin and cannot be wrong, which is why a purge invalidates every concurrent fill
  rather than only the ones it named.

**The comparison happens twice, and the second one is what makes the guarantee true.** An invalidation advances the
generation and only *then* walks the shards, taking each shard's lock in turn — so a check made before taking any lock
has a window in which a fill passes it, the purge advances the generation and finishes with that shard, and the fill
then takes the lock and publishes the answer the purge was raised against. `POST /cache/clear` would answer
`"synchronous"` over a cache holding one entry. The fill therefore re-checks under the shard's write guard. Because the
advance strictly precedes every shard walk, either the fill sees the new generation and refuses, or it wrote first and
the purge is still going to arrive and remove what it wrote — both directions correct, with no extra lock and one
relaxed load.

That the check can be tested at all is a property of the code rather than of the test: the window is two adjacent
statements, so `crates/volucer-cache` exposes a `cfg(test)` barrier that parks an insertion exactly there. Racing two
threads would pass most of the time against code with the second check removed; the barrier fails every time.

### This is one process, unless the epoch is shared

By default two Volucer processes do not share invalidation. A purge reaches the pools of the process that
answered `POST`, and nothing else — no gossip, no notification. A deployment running several instances behind a
load balancer must purge each of them, or use short TTLs.

**`[server.cache.epoch] driver = "redis"` changes that, for the counter only.** The invalidation epoch becomes
one key in Redis, so a purge in one instance is seen by every other one. Entries themselves never leave the
process — a memory hit still reads memory and never touches the network, and a disk hit reads only its own
mapped file — and the per-URL purge records stay local.

| | `driver = "local"` (default) | `driver = "redis"` |
|---|---|---|
| Entries | this process | this process — **still local** |
| A purge reaches | this process | every instance, within `refresh` |
| A hit touches | memory, or this pool's mapped file | same, plus one counter refresh per `refresh` |
| Costs | nothing | a Redis, and the `redis` feature |

Two things follow from the entry staying local, and both are deliberate:

- **The window is `refresh`, not zero.** A purge in another instance is noticed when this process next
  reads the counter, so a `"1s"` value means up to a second of a peer serving what was just invalidated.
  `"0s"` is refused rather than accepted: it would put a round trip on every hit, which is the one cost the
  design exists to avoid. A deployment that needs the window to be zero needs a fan-out to every instance, the
  way Varnish's Broadcaster does it.
- **A fleet-wide purge over-invalidates.** This process has no record of a peer's purge, so it cannot know
  whether an epoch it has not seen named a particular entry — and it revalidates rather than risk serving what
  was purged. The price is one revalidation per entry per purge. Varnish avoids it by keeping a ban list in
  every node and comparing positions; one shared counter cannot.

### The disk driver

`driver = "disk"` stores each variant in one file under the pool's `path` and keeps the parsed metadata
and a read-only mapping in memory. A hit slices the body out of the mapping and hands it to the response
as `Bytes`; nothing is decoded or copied on the hit path. The file holds a small checksummed header (the
cache key, status, header pairs, `Vary`, tags, timing and the policy fingerprint) followed by the raw body.

- **One file per variant**, named by a stable hash of the variant key under two hex directory levels. A new
  revision is written to a temporary name and renamed into place; an existing mapped file is never rewritten
  or truncated in place.
- **One process per directory.** The directory's `.lock` is taken exclusively for the life of the process.
  A second Volucer process pointed at the same directory fails startup naming it; two processes would keep
  separate indexes and delete each other's files.
- **Background loading.** The process opens and locks the directory, replays its invalidation journal, and
  scans files on a dedicated thread while the listener starts. Requests before a file is loaded are ordinary
  misses. A file already admitted is never overwritten by the scan, and a fill that lands during the scan
  wins over the older persisted copy.
- **Accounting is in file bytes.** `max_bytes` bounds the sum of stored file lengths, and `eviction` evicts
  by LRU or soonest expiry within each shard as for memory pools.
- **Restart correctness.** The policy fingerprint is compared against each file; a configuration change
  discards mismatched files instead of serving them under the new policy. Hard purge, ban and clear, soft
  purge and `on_roll = "stale"` append a record to `.journal`, which is replayed on the next start, and the
  invalidation counter resumes from the journal's highest epoch rather than from zero. Entry age is carried
  across the restart by persisting the original store time.
- **Permissions.** The directory is `0700` and files are `0600` on Unix, matching the file KV driver and
  ACME cache.
- **Static files** still need `allow_static = true` exactly as for a memory pool. A disk hit costs the same
  as a memory hit in a measured A/B: on a 12-core server with a separate `wrk` client at `c=128`, a
  4,976-byte file went from 237.7k rps uncached to 257.5k with a memory pool and 261.6k with a disk pool,
  a 100,000-byte file from 54.3k to 74.2k and 73.6k, and a 1 MiB file from 6.3k to 6.7k for both. With the
  client pinned to the same host at `c=128`, server CPU per request fell from 21.1 µs to 16.9 µs (memory)
  and 17.3 µs (disk) for 4,976 bytes, from 24.9 µs to 19.1 µs for 20,000 bytes, and from 132.7 µs to 32.2 µs
  and 32.5 µs for 100,000 bytes. The disk hit path therefore needs no static-specific optimisation; caching
  static files is still opt-in because of the deploy-staleness trade, not because of a performance cost.

The directory is exclusively Volucer's: do not edit, truncate or replace files inside it while the process
is running. External mutation is outside the guarantees a mapped file can give.

### A deploy invalidates what it made stale

A roll (`SIGUSR2`, `workers restart`, or a `[reload]` watcher set to `roll`) can invalidate the cache it just
made stale, through `[server.cache.purge] on_roll`:

| `on_roll` | What a completed roll does | What it costs |
|---|---|---|
| `none` (default) | nothing | a page stored before the deploy is served until `max_ttl` |
| `stale` | marks every entry for revalidation | one origin request per URL, and the old copy is served meanwhile |
| `clear` | empties every pool | a cold cache: every hot URL is a miss at the origin at once |

**`stale` is what most sites want.** `clear` is the most correct answer — nothing stale can ever be served —
but it hands the origin exactly the traffic spike a deploy is already a bad time for. `stale` keeps the bytes
and asks for one refresh each, which is the same trade a soft purge makes.

**A partial sweep never invalidates.** It has not deployed everything, and the sweep that finishes the roll
would invalidate a second time — so the cost would be paid twice for one deploy. `workers restart` answers
`202` in that case, and the `cache` field of its report says `{"policy": "none"}`.

`volucer workers restart --purge-cache[=stale|clear]` asks for the same thing on one deploy without editing
the file. It can only ever **strengthen** what the file says: `--purge-cache` beside `on_roll = "none"` turns
revalidation on, `--purge-cache=clear` beside `"stale"` empties, but neither can talk a file's `"clear"` down.

**What is still missing.** The refresh is not detached: the owner waits for the origin. A deployment where even one client must never wait needs a response the origin has already
produced, which is a short `ttl` and a long `stale_while_revalidate` rather than a
background task. A true detached refresh, with every rule below suppressed for a request
nobody made, is a later phase.

## Operating it

Three things an operator needs that the configuration file cannot state: what the control
routes answer, what a reload does and does not change, and what a request on a deployment
that never enabled the cache costs.

### What it is worth, measured

Two figures, and they answer different questions.

**A request on a deployment that never enabled the cache costs nothing**, and that is asserted
rather than claimed: `crates/volucer-http/tests/cache_disabled_cost.rs` fails the build if such a
request allocates at all, and an unoptimised build measures the path at 42 ns. Every existing
deployment gets this code on upgrade, so this is the figure that decides whether the feature is
safe to ship at all.

**A hit is cheaper than a miss**, asserted by `a_hit_is_measurably_cheaper_than_a_miss_and_neither_is_slow`
in `crates/volucer-http/tests/frontend/cache.rs`. It requires a hit to be at most two-thirds of a
miss; on a loopback fixture a hit measures about 9% of one, so the bound has room to catch the
regression it exists for — a hit that started copying a body or taking a write lock — without
failing on a busy machine.

**Origin offload is measured, and it is large.** It depends on what an origin does per request, so
it is a rig question rather than a unit one, and it lives in `volucer-competition`'s hop harness as
two arms: `attach-cache` and `upstream-cache`, each the arm it is a variant of with `[server.cache]`
in front of it, so the comparison isolates one variable. Run them with `CACHE_ON=1`:

```bash
CACHE_ON=1 CLIENT_SSH=root@192.168.9.139 CLIENT_TARGET_HOST=192.168.9.138 \
ROUNDS=3 CONC=384 DUR=10s WORKERS=48 \
  bash benchmarks/languages/hop/run-hop.sh
```

Both arms point at `/text`, which re-renders a constant through the framework's router and
dispatcher with no database and no I/O. That is the **cheapest** origin the harness has, so the
saving these arms report is a floor: a real page that reads a database gains more.

**Measured**, one 12-core host, `wrk` on the same host (so the client's own contention is charged
to the server), 12 forked workers, three rounds with the arm order rotated:

| c | `attach` | `attach-cache` | ratio | CPU/req | total cores |
|---|---:|---:|---:|---:|---:|
| 96 | 23,008 | 73,394 | **3.19×** | 254 µs → 47 µs | 5.84 → 3.42 |
| 192 | 23,607 | 79,940 | **3.39×** | 253 µs → 51 µs | 5.97 → 4.09 |
| 384 | 23,741 | 79,525 | **3.35×** | 253 µs → 58 µs | 6.01 → 4.62 |

Three things that table says, and the third is the one worth acting on:

- **Throughput rises about a third even though the page is the cheapest the harness has.** A
  constant re-rendered through a router and a dispatcher per request costs 254 µs of CPU; answered
  from memory it costs 47 µs.
- **The cache costs less CPU per request, not more**, which is the opposite of the usual worry
  about adding a layer. The saving is the origin it does not call: `attach-cache` reports
  **`interp` 0.00 cores every round**, because nothing forked.
- **The saving narrows as concurrency rises** — 5.45× less CPU at `c=96` against 4.36× at `c=384` —
  because what is left is the front-end's own per-connection work, and the cache does not remove
  that.

`WORKERS` must suit the host. These numbers are at **12**, one per core; the same grid at
`WORKERS=48` on the same 12 cores falls to 12,972 rps for `attach` at `c=192`, because 48 forked
children on 12 cores is oversubscription competing with itself. The published hop table's `50` is
for its own host, and copying it here would have measured the scheduler.

**A shared epoch is measured separately**, because it is a correctness property rather than a
cost. `scripts/verify-shared-epoch.sh` starts two real `volucer serve` processes against one
Redis, warms both independently, purges on one, and asserts that the other stops serving the
entry — plus a control arm with `epoch = "local"` that must keep its copy, so a build that
broadcast every purge regardless of the setting could not pass. It needs a binary built with
`--features redis`:

```bash
VOLUCER=~/volucer/target/release/volucer bash scripts/verify-shared-epoch.sh
```

**That script is why this section is worth reading.** Building it found two bugs no unit test
could: `serve` dialled the shared epoch under an executor with no Tokio reactor, which panics at
startup on every `epoch = "shared"` deployment, and `POST /cache/purge` never published its
generation at all — so a purge reached exactly the instance that answered it, and said so with a
`200`.

**Running the two cache arms found a third.** `attach-cache` stamped its config and started
volucer but never started the PHP supervisor, so the relay it named did not exist and the arm
reported "never answered 200" instead of a number — for as long as nobody ran it. The two arms
now share one `start_attach_supervisor`, which is the structural fix: two copies of a start-up
sequence is how the omission happened.

### Reading the control surface

`GET /cache`, granted by `cache.read`, answers one object per pool:

```json
{"pools":[{"name":"default","driver":"memory","entries":2841,"bytes":9437184,
  "max_bytes":268435456,"max_object_bytes":2097152,"tracked_urls":2841,"shards":16,
  "filling":0,"invalidation":7,"full":false,
  "evictions":{"expired":412,"lru":0,"ttl":0},
  "refused":{"too_large":3,"eviction_budget":0,"invalidated":0}}]}
```

Read the numbers in pairs, because singly they mislead:

- **`bytes` against `max_bytes`** is whether the pool is full. `full` is the same answer precomputed, so a scraper
  and a human cannot disagree about it.
- **`evictions` beside that** says whether full is a *problem*. A pool at its bound with `lru` climbing is too small;
  one at its bound with no evictions is warm, which is the state every pool is meant to reach and stay in.
- **`refused`** is the responses this pool fetched and then did not keep. `too_large` means one response exceeded
  `max_object_bytes` — the single most common "why does this page never cache"; `eviction_budget` means making room
  for it would have evicted more than 64 entries; `invalidated` means a purge landed while the fill was at the origin,
  which is the counter a deploy script should expect to be non-zero.
- **`filling`** is requests currently waiting on each other. A build-up here is the one reading that explains a slow
  deployment no hit ratio accounts for.
- **`tracked_urls`** is the size of the internal `Vary` index, which is bounded by `entries` — so a number larger than
  `entries` would be a leak, and this is the field that makes that checkable from outside.

**No URL, key, tag or body appears anywhere in the answer.** An operator needs to know that a pool is full rather than
which page filled it, and this listener is unauthenticated by default.

### What a reload changes

`SIGHUP` re-reads the file and applies what it can. For the cache that is deliberately a split, and the split is the
one worth knowing:

| Changed | Effect |
|---|---|
| `[server.cache]` rules, `bypass`, `key`, and the policy scalars | **Applied.** A new generation number makes every entry stored under the old policy unreachable rather than wrong — see [Purge and ban](#purge-and-ban). Nothing is freed; `max_ttl` is what eventually reclaims the bytes. |
| `[status] allow` — any of `cache.read` / `cache.purge` / `cache.ban` | **Applied, on the next request.** A route added answers immediately; one removed becomes a 404 immediately. |
| `[server.cache.purge] soft_purge` | **Applied, on the next purge.** A request that states no `mode` uses the reloaded value. |
| `[server.cache.purge] enable_tags` | **Applied, on the next response that is stored.** |
| `[server.cache] enabled`, `driver`, `scope`, `max_bytes`, `max_object_bytes`, `[server.cache.pools]` | **Not applied — restart.** The stores are allocated once and own bytes; replacing one would empty it, which is a stampede nobody asked for. **There is no `shards` key**: the count is divided evenly across the pools rather than configured (64 for a `scope = "shared"` pool, 16 for a worker pool), so it is not a setting a file can get wrong. A `scope = "shared"` pool's region is laid out from its policy when the supervisor creates it, so changing a shared pool's bound on reload starts a fresh region for the new generation rather than resizing the old one. |

The last row is the one that can look like a bug, so it is detected rather than trusted: a reload that enables caching
where the process allocated no store, or that moves a site onto a pool the plan did not contain, **logs an error naming
the pools** and every affected site is served uncached until a restart. Without that line the symptom would be a cache
that reports zero for everything and looks like it is working.

### What it costs a deployment that does not use it

Every existing deployment gets this code on upgrade, so the disabled path is measured rather than assumed:
`crates/volucer-http/tests/cache_disabled_cost.rs` asserts that a request on a deployment with no `[server.cache]`
**allocates nothing at all** — not "little", zero — and that the two questions it does ask cost tens of nanoseconds
against a request measured in hundreds of microseconds. A refusal (a `POST`, a bypassed path) is asserted the same way,
because a deployment that *does* cache still refuses most of its traffic and a refusal that allocated would charge
exactly the requests the feature exists to avoid.

The test fails on a single 38-byte allocation, which is the point: a per-request allocation here would be a heap
round-trip taken on behalf of a feature nobody asked for, and it would be invisible in a benchmark.

