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

The shard budget is divided across pools, so ten pools do not multiply the lock count.
`eviction = "lru"` (the default) drops the least recently used entry in a shard;
`"ttl-first"` drops the soonest to expire, which suits a pool holding many short-lived
objects with different lifetimes.

A pool no site names is reported by `volucer check` as memory nothing will fill, rather
than allocated silently.

## Purge and ban

Invalidation is local to this process, and that is worth stating prominently: **two
Volucer processes do not share cache invalidation.** A deployment behind a load balancer
must reach every process, and until shared storage exists the honest option is a short
lifetime instead.

- **Purge** removes every known variant of one canonical URL.
- **Ban** invalidates by selector: a tag, or a URL prefix.
- **Clear** empties the HTTP cache namespace, and never touches `volucer-kv`.

**None of the three is reachable yet.** The store implements the two primitives a purge
needs — `purge_primary`, which removes every variant of one URL, and `clear` — and a reload
moves the policy with a new generation number, which makes an old entry unreachable rather
than wrong. What is missing is the control plane that turns an HTTP request or a CLI
command into one of those calls. Until it lands, `max_ttl` and a restart are the only ways
to retire an entry, and a deployment that has tested neither should not use a long TTL.

A hard purge removes the entry immediately. With `soft_purge = true` the entry is marked
stale instead, so the next request is served the old copy once while one request
revalidates — which is what a large site wants after a template change. A purge operation
may state its mode per call.

Tag ingestion is what gives an application a way to say "this page depends on product 7",
so a change can invalidate it without knowing every URL that mentioned it:

```toml
[server.cache.purge]
enable_tags = true
```

With it on, a backend's `Surrogate-Key` / `Cache-Tag` is read, validated and stored, and
then **stripped before the client sees it** — it is control metadata for this server, not
something a public client should receive.

Changing a cache configuration makes its old entries unreachable rather than wrong,
because the generation number and the rule's name are both part of the cache key: a rule
narrowed from `/*` to `/blog/*` cannot keep serving the pages it used to hold. What a
reload does **not** do is free the bytes — `max_ttl` is what eventually does — and a changed
*scalar* still applies to entries the old policy would have stored. Purge, or wait out
`max_ttl`.

## What it does not do

- It does not cache `POST` or any other method that changes state.
- It does not make an unwilling origin cacheable. There is no `force_public`.
- It does not apply heuristic freshness. An origin that states nothing is cached only
  when a rule states a lifetime, and its response was `public`.
- It does not offer a browser TTL or `immutable` yet. Those change what a browser keeps,
  which purge cannot reach, so they are a separate decision.
- It does not support regular-expression path rules. A path pattern is a literal prefix
  or an exact path, so what a rule can match is bounded by what a reader can see.
- It does not share entries across processes. That needs atomic fill publication and
  distributed invalidation, and it is a later phase.
- **It does not yet collapse concurrent requests for one key.** Two identical requests
  that both miss will both reach the backend, and the second fill replaces the first. The
  store supports the wait (`lock_wait` is validated and planned) but nothing consults it
  yet, so a slow origin under a burst is asked once per request rather than once. This is
  the next phase, and it is the one place where the shipped behaviour is deliberately
  weaker than the configuration suggests.
- **It does not serve a stale entry.** `stale-while-revalidate` and `stale-if-error` are
  parsed, stored and printed by `check`, and the freshness arithmetic answers for them,
  but the request path treats a stale entry as a miss and asks the origin. A stale copy is
  therefore never served and never refreshed in the background; the entry is left in place
  so a later phase can use it.
- **It does not purge or ban.** `[server.cache.purge]` is parsed and planned, and
  `Store::purge_primary` and `Store::clear` exist, but no HTTP route or CLI command
  reaches them. Until then the only way to retire an entry is `max_ttl` or a restart.
- **It does not cache an unknown-length response.** A relayed response and an origin's
  chunked answer are passed through untouched, because reading one to see how big it is
  would turn a stream into an out-of-memory. `Content-Length` on the response is what
  admits an entry.
- **It does not cache a gRPC reply.** Its encoding is negotiated inside the protocol and
  its status travels in trailers a stored entry has nowhere to put.

A deployment that needs one of these today has one honest option: a short lifetime. The
next two phases are request collapse with the stale windows, then purge and ban.

## Where it sits, precisely

Three producers answer a request — the static layer, an origin, and a worker or CGI
process — and the cache is one adapter in front of all three rather than three
implementations beside them:

1. the site and the route are resolved, and a route redirect answers before the cache is
   consulted;
2. the cache decides from the request alone — method, path, host, headers — and looks the
   entry up, which reaches neither the filesystem nor a backend on a hit;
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
      origin headers:  respected (s-maxage/max-age wins up to max ttl)
      static files:    cached (allow_static is on)
      key:             host, scheme, raw query
      bypass on:       any cookie; Authorization, Range; status 400, 401, 403, 500, 502, 503, 504
      bypass paths:    /admin/*, /checkout/*, /login
      rules, first match wins:
        static-assets-long: paths /static/*, /assets/*; extensions .css, .js, .png, ttl 30d, default statuses
        html-semi-dynamic: paths /*; extensions .html, .htm, ttl 15s, default statuses
        negative-caching: by response status, ttl 1m, statuses 404, 410
```

It prints the resolved values rather than the tables as written, because a rule that
states no lifetime inherits one and a site that states no rules uses the deployment's —
and those are exactly the answers an operator cannot get from the file alone.
