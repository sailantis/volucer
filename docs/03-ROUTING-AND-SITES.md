# Routing and Sites

Routes select backends for requests. Sites let one Volucer process serve applications with
separate document roots and host, address, or protocol constraints.

## Routes

A route selects a backend based on request properties. For example, an API can use a worker
while PHP scripts go to `php-cgi`.

```toml
[server]
http = "127.0.0.1:8080"
default_backend = "app"

[[server.routes]]
path_prefix = "/api"        # a segment prefix: /api, /api/x — not /apix
backend = "app"

[[server.routes]]
path_suffix = ".php"        # every PHP entry point, wherever it lives
backend = "cgi"

[[server.routes]]
host = "admin.example.com"  # a bare name, or `*.example.com`; no port, case-insensitive
path_prefix = "/"
backend = "fpm"
```

| Key | What it matches |
|---|---|
| `path_prefix` | Matches paths that start with this value, **on a segment boundary**. |
| `path_suffix` | Matches paths that end with this value. |
| `host` | Matches the request's `Host` header. |
| `policy` | Selects `"all"`, `"backend"`, or `"static"` behavior. Defaults to `"all"`. |
| `backend` | Selects the backend for matching requests. Required unless `policy = "static"`. |
| `directory_listing` | Overrides the site's `static_files.directory_listing` for this subtree (refused beside `redirect` or `policy = "backend"`). See [Directory listing](04-STATIC-FILES.md#directory-listing). |

`path_prefix` matches on a **segment boundary**, not as a substring: `path_prefix = "/private"`
matches `/private`, `/private/a` and `/private?a=1`, but not `/privatex`. A trailing slash on
the prefix is equivalent, and `strip_prefix` uses the same boundary rule.

### How the path is matched

Routes match the **canonical request path**: percent-decoded once, `/` and `\` treated as
separators, empty and `.` segments dropped, `..` resolved (clamped at the root), and trailing dots
and spaces trimmed. So `/%75ploads/shell.php`, `/uploads%2fshell.php`, `//uploads/shell.php`, and
`/public/../uploads/shell.php` all select the route written for `/uploads` — and the route's
`policy`, `rate_limit`, `redirect` and `strip_prefix` see that same path. A pattern must be written
decoded: `%`, `?`, `#`, `\`, `.` or `..` segments, empty segments and segments ending in a dot or
space are refused by `volucer check`.

Matching stays **case-sensitive**, as nginx's `location` is. On Windows and macOS, where the
filesystem ignores case, a *script file* the OS resolves under a spelling another route owns — for
example `/Uploads/shell.php` when a `/uploads` route is `policy = "static"` — is refused with `404`
rather than executed; a path that names no file and falls to the front controller is still
application input.

The [static layer](04-STATIC-FILES.md) resolves files from the **raw** path, still without
percent-decoding. An encoded spelling under a `policy = "static"` route therefore misses the file
and answers `404`, never the backend.

`[server]` is the default, unnamed site. Its `default_backend` handles requests without a
selected backend, including requests unmatched by a `policy = "static"` route. Routes may
select other backends. If only one backend is configured, Volucer infers it; with multiple
backends, set `default_backend`. `volucer check` reports the inferred value or lists the
available backends. Use a backend name, not a backend kind.

### Which route wins

The most specific matching route wins:

1. More matching constraints take precedence.
2. With the same number of constraints, an exact `host` beats a `*.` wildcard.
3. If still tied, the first declared route wins.

### `path_suffix`

Suffix matching is case-insensitive, like script resolution: `/upload.PHP` matches
`path_suffix = ".php"`. Values must start with `.` or `/`; Volucer rejects `"php"` because it
could match unrelated paths such as `/notphp`.

### Several PHP entry points

Volucer resolves `.php` files to scripts. A `path_suffix = ".php"` route sends all PHP entry
points to one backend, useful for applications with multiple front controllers:

```toml
[[server.routes]]
path_prefix = "/api"                # a framework API on the persistent worker pool
backend = "app"

[[server.routes]]
path_suffix = ".php"                # each real script on the CGI pool
backend = "cgi"
```

A `worker` receives `script_filename` but dispatches by `REQUEST_URI`; its bootstrap can
inspect the resolved path in `$_SERVER`. This suits one application per site, not independent
scripts with separate bootstraps. Use `spawn_cgi` for those.

### The `stat` a route can skip

When `path_suffix` identifies a script route, Volucer skips its filesystem `stat`; the
backend checks whether the script exists. Other routes keep the check. For example,
`path_prefix` could match `config.json`, which `php-cgi` may return because it does not verify
that the target is PHP. `volucer check` identifies routes that skip `stat`.

### `policy`

| Value | Behaviour |
|---|---|
| `"all"` | Try static files, then use the route's backend (default). |
| `"backend"` | Use only the route's backend; matching files are dispatched like any other path. |
| `"static"` | Serve files only. Return 404 when no file matches, without consulting a backend. |

Volucer rejects `policy = "static"` when the route has no backend and the site has no
`default_backend`. Requests outside the route, including a missing `/assets/missing.png`,
would otherwise have no backend.

### Cache policy is not a route property

A route decides **which layer or backend serves a request**. It never carries a TTL, a
bypass list or a cache key — nothing about caching is written on a route.

Cache policy lives in `[server.cache]` instead, and the overlap on paths is expected
rather than a sign that one table should own the other:

- a cache rule may match a path no route mentions, because the default backend serves it;
- a route may name a backend whose responses a rule caches, without the rule naming the
  backend;
- a backend can change without touching a TTL, and a TTL can change without touching
  routing.

That split is what lets an operator review caching without reading the route table. See
[The HTTP cache](15-HTTP-CACHE.md).

## Sites

Sites let one process serve multiple hosts with separate document roots and settings.

```toml
[server]
http             = "127.0.0.1:8080"
document_root    = "/srv/default/public"   # the fallback site
front_controller = "index.php"
default_backend  = "app"                   # the unnamed site's routing

[backends.app]
kind    = "worker"
command = "php worker.php"

[backends.cgi]
kind    = "spawn_cgi"
binary  = 'C:\php-8.3.31\php-cgi.exe'

[sites.example_com]
hosts            = ["example.com", "www.example.com", "*.shop.example.com"]
document_root    = "/srv/example/public"

[sites.corp]
hosts            = ["corp.internal", "*.corp.internal"]
document_root    = "/srv/corp"
front_controller = false                   # files-only: no front controller
serve_only       = "backend"               # no static layer
static_files     = { precompressed = true }

  routes = [
      { path_suffix = ".php", backend = "cgi" },
  ]
```

Volucer selects a site and resolves the script before matching routes. Routes can choose a
backend but cannot change the document root; each site can have its own root.

For files, a route can set `root`, replacing the site's `document_root` under its
`path_prefix`. For example, `/downloads/x` resolves as `<root>/x`. Scripts still use the
site's root; a route root serves only `GET`, `HEAD`, and `OPTIONS`. See
[Routes](01-CONFIGURATION.md#root).

```toml
[[server.routes]]
path_prefix = "/downloads"
root = "/srv/files"          # an absolute, existing directory
policy = "static"            # a mount serves files and has no backend
```

### How a host is matched

- `hosts` accepts exact names (case-insensitive; ports are ignored) or `*.` wildcards.
- `*.example.com` matches `a.example.com` and `a.b.example.com`, but not `example.com`.
  The wildcard matches subdomains only.
- Selection prefers an exact name, then the longest matching wildcard, then `[server]`.
  Unclaimed hosts use the default site.

### Binding a site to addresses and protocols

Clients can choose the `Host` header. `addresses` and `protocols` add constraints based on
the connection itself:

```toml
[server]
http          = "0.0.0.0:8080"       # one socket, several addresses
document_root = "/srv/public"
front_controller = "index.php"

[sites.internal]
hosts     = ["internal.corp"]        # the name, for convenience
addresses = ["192.168.9.123"]        # ...but only on this address
document_root = "/srv/internal"

[sites.admin]
hosts     = ["admin.example.com"]
addresses = ["192.168.9.0/24"]
protocols = ["https"]                # and only over TLS
document_root = "/srv/admin"
```

| Key | What it does |
|---|---|
| `addresses` | Allowed local destination addresses; any address if omitted. |
| `protocols` | Allowed front-end protocols (`"http"`, `"https"`, `"fastcgi"`); all if omitted. |

`addresses` matches the local destination address on which the connection was accepted, not
the client address. A client cannot change it with the `Host` header.

Values can be addresses or CIDR ranges, using the same parsing rules as
`[server.proxy].trusted_subnets`:

- `192.168.9.123` matches one address.
- `192.168.9.0/24` matches the range.
- `::1` and `fd00::/8` are IPv6 examples. IPv4-mapped IPv6 addresses are not treated as IPv4:
  `::ffff:192.168.9.123` does not match `192.168.9.123`. Bind to `0.0.0.0` or configure the
  mapped range explicitly.

`protocols` matches the front-end protocol, not `X-Forwarded-Proto`. `https` means the
request arrived through a TLS listener; it does not match the cleartext side of
`[server.tls] plain = true`. For FastCGI, the proxy's `HTTPS` setting determines the protocol.

### Which site wins

Site selection first filters by connection constraints, then matches the host:

1. Sites with `protocols` or `addresses` must allow the request's protocol and local
   destination address.
2. Among eligible sites, an exact host wins, followed by the longest matching wildcard.
   If only an ineligible site matches, selection falls through to a less specific eligible
   host, then an address-only site, then `[server]`.
3. An address-only site (with `addresses` but no `hosts`) is a fallback. If several match,
   the narrowest range wins.

```toml
[sites.internal]
addresses     = ["192.168.9.123"]    # no `hosts` at all
document_root = "/srv/internal"
```

An address-only site handles all requests received on its address, including unconfigured
`Host` values. Clients cannot choose the connection's local address.

Two address-only sites cannot claim the same address, avoiding declaration-order selection.

### A note on `check`

`volucer check` displays each site's `hosts`, `addresses`, and `protocols`, plus the effective
HSTS response header, including inherited values.

### What a site inherits

Every site setting except `hosts` and `document_root` inherits its `[server]` value.

`basic_auth` and `path_access` are each inherited or replaced as a whole table, and `false` turns
one off; see [Access Control](16-ACCESS-CONTROL.md).

`static_files`, `compression`, `acme`, `hsts`, and `error_pages` inherit per key. For example,
a site can set `precompressed` while inheriting the server's `cache_control`.

`error_pages` is an overlay: a site can override selected codes and inherit the rest. The
merge precedes wildcard expansion, so a server's specific `"404"` takes precedence over a
site's broader `"4xx"` entry.

[`headers`](01-CONFIGURATION.md#serverheaders) is an overlay too, header by header.

[`well_known`](04-STATIC-FILES.md#well-known) is a single switch a site can set either way.

```toml
[server.error_pages]
"404" = "pages/404.html"

[sites.shop.error_pages]
"404" = "shop/404.html"
```

A site's `routes` replaces `[server.routes]`; route lists are not merged.

`default_backend` inherits from `[server]` unless overridden. It handles requests not
assigned a backend by a `policy = "static"` route.

`redirect_to_https` is also inherited. A site on an internal address can disable a server-level
redirect to allow cleartext. See
[TLS and ACME](05-TLS-AND-ACME.md).

### `front_controller = false`

`front_controller = false` makes a site serve only real `.php` files, without a front
controller. For the default site, use `--front-controller ''`; an empty TOML string is
refused by validation rather than treated as an absent key. Individual sites can set
`front_controller = false`.

### `serve_only`

Controls whether the site serves static files, backend responses, or both:

| Value | Behaviour |
|---|---|
| unset | Serve static files first, then dispatch to a backend. |
| `"backend"` | Skip static-file handling and use a backend. |
| `"static"` | Serve files only; return 404 if no file matches, without consulting a backend. |

`static_files = false` is equivalent to `serve_only = "backend"`.

### A note on the command-line flags

`--document-root` and `--front-controller` apply to the default site and are rejected when
`[sites]` is configured.

### Checking it

`volucer check` displays sites, effective settings, and routes that skip filesystem `stat`.
