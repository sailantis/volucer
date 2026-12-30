# Access control

Volucer can ask for a password in front of a site or some of its paths, ask an external
authentication service about them, and restrict a site or some of its paths to address ranges. To
refuse an address everything, before anything else is looked at, see
[`[server.access]`](01-CONFIGURATION.md#serveraccess).

## Basic authentication

```toml
[server.basic_auth]
realm = "Staging"
users = { alice = "$2y$12$..." }
```

Every request to the site now needs a user name and password. Without one, or with a wrong one, the
answer is `401` with a `WWW-Authenticate` header, which makes a browser show its password prompt.

The `[status]` listener uses the same table as `[status.basic_auth]` for its own routes (`/metrics`,
the worker-control routes); see [`[status]`](01-CONFIGURATION.md#status).

| Key | Default | Meaning |
|---|---|---|
| `realm` | `"Restricted"` | The name the browser shows in the prompt. Printable ASCII without `"` or `\`. |
| `users` | empty | User name to password hash. |
| `users_file` | none | A file of `name:hash` lines, merged with `users`. |
| `paths` | every path | The paths that need a password. |
| `except` | none | Paths inside those that do not. |
| `max_attempts` | `{ rate = 10, interval = "1m" }` | How often one client may try a password. |

Basic authentication sends the password with every request, readable by anybody on the way. Use it
over HTTPS. `volucer check` warns when a protected site also answers over plain HTTP; set
`redirect_to_https = true`, so that the browser is moved before it is asked.

### Passwords

```sh
volucer hash-password            # asks twice, writes a bcrypt hash
volucer hash-password --argon2id # for argon2id
echo "$PASSWORD" | volucer hash-password
```

bcrypt (`$2a$`, `$2b$`, `$2y$`) and argon2id are accepted. Everything else is refused at startup,
including the `apr1` and `SHA1` formats an old `htpasswd` writes; use `htpasswd -B`. bcrypt reads
only 72 bytes of a password.

`users_file` is relative to the configuration file. It is read when the configuration is loaded, so
an edit takes effect on the next [reload](11-OPERATIONS.md). A file that cannot be read, or holds a
line that is not understood, stops a start; on a reload the running configuration stays in place.
Keep the file outside every document root.

A hash needs no escaping in the configuration file: it contains neither `${` nor `$$`, the two
forms of a dollar sign that [expansion](01-CONFIGURATION.md#environment-variables-in-the-file)
touches.

### Protecting some paths

```toml
[server.basic_auth]
users  = { alice = "$2y$12$..." }
paths  = ["/admin", "/internal"]
except = ["/admin/health"]
```

A path covers itself and everything below it: `/admin` covers `/admin/users`, not `/administrator`.
Entries start with `/` and contain no `%`, `?`, `#` or `..`, and `paths` entries are ASCII.

The two lists match differently, on purpose:

- **`paths` matches generously.** A file system and an application may both read one path spelled in
  several ways, so `/Admin`, `/%61dmin`, `//admin`, `/x/../admin`, `/admin./` and `/index.php/admin`
  all need the password when `/admin` is protected.
- **`except` matches strictly.** It opens a path only when the request spells it exactly, with
  nothing to decode or resolve.

`paths` protects URLs, not files. If a route or a front controller reaches the same content under
another URL, protect that URL too, or protect the whole site.

### Sites

A site inherits `[server.basic_auth]`. Its own table replaces it as a whole, and `false` turns it
off:

```toml
[sites.blog]
hosts = ["blog.example.com"]
basic_auth = false

[sites.intranet.basic_auth]
users_file = "secrets/intranet"
```

### When it is asked

After the [access list](01-CONFIGURATION.md#serveraccess), the rate limits and the redirect to
HTTPS; before route redirects, the [HTTP cache](15-HTTP-CACHE.md), static files, WebSocket upgrades
and every backend. It applies to HTTP/1.1, HTTP/2, HTTP/3 and requests arriving over FastCGI from a
web server in front.

A gRPC call without valid credentials is answered `UNAUTHENTICATED` (16).

### Guessing

A password that has been verified once is remembered, as a digest, until the next reload, so a
browser pays for hashing once. Every password that is not yet known costs one attempt from the
client's allowance; with the allowance spent, the answer is `429`. The client is the address
[`[server.proxy]`](01-CONFIGURATION.md#serverproxy) resolves. On a unix socket there is no address,
and attempts are not counted.

At most half the processor's cores hash at once.

### What the application sees

`REMOTE_USER` is the user name and `AUTH_TYPE` is `Basic`. A worker receives the name as
`remote_user` in the request head, so it needs an SDK that reads it: one newer than 0.7.0 of the PHP
SDK, or 0.4.0 of the Ruby and Python SDKs. Those expose it on HTTP requests and on every event of a
WebSocket connection (`$socket->remoteUser` in PHP, `remote_user` in Ruby and Python). The
`Authorization` header is forwarded as it arrived, to upstream origins as well.

Behind a web server that speaks FastCGI to Volucer, a site with `basic_auth` gets `REMOTE_USER` and
`AUTH_TYPE` from Volucer only. What the web server sends under those names is dropped on a path that
asks for no password: nginx's `$remote_user` is whatever name the client claimed.

The access log records the user in the place nginx's `$remote_user` has, and as `remote_user` in
JSON.

### Caching

The answer to a protected path is marked `Cache-Control: private`: `public` and `s-maxage` are
removed, and so are `CDN-Cache-Control` and `Surrogate-Control`, so that a CDN in front does not
keep a protected file and hand it to anybody. Requests with an `Authorization` header bypass the
[HTTP cache](15-HTTP-CACHE.md).

### Error page

`[server.error_pages]` accepts `"401"`.

## External authentication

```toml
[server.forward_auth]
origin = "http://127.0.0.1:9000"
path   = "/verify"
```

Volucer asks a separate HTTP service about every request, the way nginx's `auth_request` and Caddy's
`forward_auth` do. The auth service answers with a status code; anything in the `2xx` range admits the
request, and the headers named in `copy_headers` are passed on to the backend.

| Key | Default | Meaning |
|---|---|---|
| `origin` | — | The auth service: `http://host:port`, `https://host:port` or `unix:/path/to.sock`. Required. |
| `tls` | none | How to reach an `https://` origin: `ca`, `sni`, and the client-certificate `certificate`/`key` (the same table an upstream backend's `tls` has). |
| `path` | — | The path the subrequest asks for, e.g. `"/verify"`. Required, starts with `/`. |
| `paths` | every path | The paths that are checked. Same matching as under [basic authentication](#protecting-some-paths). |
| `except` | none | Paths inside those that are not checked. Matches strictly, as above. |
| `timeout` | `"5s"` | How long the auth service has to answer. `0` is refused. |
| `copy_headers` | empty | Response headers from the auth answer copied onto the request toward the backend. |
| `user_header` | none | The response header whose value becomes the authenticated user. |

### The subrequest

The auth service receives `GET <path>` with the original query string appended, for example
`GET /verify?next=/admin`. It carries:

- the client's `Cookie` and `Authorization` headers, and nothing else of the original request;
- `Host` and `X-Forwarded-Host` (the original host), `X-Forwarded-For` (the client address
  [`[server.proxy]`](01-CONFIGURATION.md#serverproxy) resolves), `X-Forwarded-Proto` (`http` or
  `https`), `X-Original-Method` and `X-Original-URI`.

The body and every hop-by-hop header stay with the original request. The exchange is pooled between
requests and verifies an `https://` origin with the same TLS options an upstream backend has.

### Outcomes

| Auth answer | What the client gets |
|---|---|
| `2xx` | Admitted. `copy_headers` are set on the request toward the backend, and `user_header`'s value is the user. |
| `401` | `401`, with the auth service's `WWW-Authenticate` when it sent one; without one, a `401` with no challenge. |
| `403` | `403`, with the auth service's body as the reason. |
| `429` | `429`, with the auth service's `Retry-After` when it sent a number of seconds. |
| anything else, a connection failure or a timeout | `502`. Fail closed: the backend is not called. |

A gRPC call is answered `UNAUTHENTICATED` (16), `PERMISSION_DENIED` (7), `RESOURCE_EXHAUSTED` (8) or
`UNAVAILABLE` (14) to match. A `200` answer without the `user_header` header admits the request
without a user.

### Order and sites

The check runs after the [access list](01-CONFIGURATION.md#serveraccess), the rate limits, the
redirect to HTTPS, [`path_access`](#restricting-paths-by-address) and `basic_auth`; before route
redirects, the [HTTP cache](15-HTTP-CACHE.md), static files, WebSocket upgrades and every backend.
When a path is covered by both `basic_auth` and `forward_auth`, both must admit the request (under
`satisfy = "all"`, the default; [`satisfy = "any"`](#restricting-paths-by-address) lets an allowed
address skip both).

A site inherits `[server.forward_auth]`, replaces it as a whole with `[sites.<name>.forward_auth]`,
or turns it off with `forward_auth = false`:

```toml
[sites.open]
forward_auth = false

[sites.own.forward_auth]
origin = "http://127.0.0.1:9001"
path   = "/check"
```

The answer to a checked path is marked `Cache-Control: private`, as [under basic
authentication](#caching), and the HTTP cache is not consulted.

### What the application sees

The copied headers travel to the backend: as request headers to upstream origins and workers, and as
`HTTP_*` CGI parameters behind FastCGI (`X-Auth-User` becomes `HTTP_X_AUTH_USER`). `REMOTE_USER` is
the `user_header` value and `AUTH_TYPE` is `Forward`; a worker receives the name as `remote_user` in
the request head, [as under basic authentication](#what-the-application-sees). Behind a web server
that speaks FastCGI to Volucer, what the web server calls `REMOTE_USER` is dropped unless Volucer
authenticated the request.

## Restricting paths by address

```toml
[server.path_access]
default = "deny"
rules   = [{ action = "allow", range = "10.0.0.0/8" }]
paths   = ["/admin"]
except  = ["/admin/health"]
```

`/admin` now answers `403` to everybody outside `10.0.0.0/8`; the rest of the site is open.

| Key | Default | Meaning |
|---|---|---|
| `default` | `"allow"` | What an address that matches no rule gets. |
| `rules` | empty | `{ action, range }` entries, read top to bottom; the first match decides. |
| `paths` | every path | The paths the rules apply to. |
| `except` | none | Paths inside those that everybody may reach. |
| `satisfy` | `"all"` | `"all"`: the address rules **and** every covering authenticator must admit. `"any"`: an allowed address, or a covering authenticator, admits. |

`rules` and `default` mean what they do in [`[server.access]`](01-CONFIGURATION.md#serveraccess),
and `paths` and `except` match as [under basic authentication](#protecting-some-paths). A table that
refuses nobody (no `deny` rule and no `default = "deny"`) stops a start.

A site inherits the table, replaces it as a whole, or turns it off with `path_access = false`. A site
has one table, so paths that need different ranges belong to different sites, or are left to the
application.

With the default `satisfy = "all"`, the rules are applied before a password is asked for: with both
tables on a path, a client needs an allowed address **and** a password. The right password does not
help an address the rules refuse.

With `satisfy = "any"` (nginx's `satisfy any`), either admits the request:

- an allowed address skips the covering `basic_auth` and `forward_auth` altogether, and
- an address the rules refuse is asked for the authenticator instead; a valid password or a `2xx`
  from the auth service admits it, and only when no authenticator covers the path is the request
  refused with `403` (no password prompt).

When both `basic_auth` and `forward_auth` cover a path under `satisfy = "any"`, a refused address
still has to pass **both** — the mode combines the address rules with the authenticators, not the
authenticators with each other. `satisfy = "any"` is refused when the resolved site has neither
`basic_auth` nor `forward_auth` (its own or inherited), since there would be nothing to admit a
refused address. The answer on a covered path is marked `Cache-Control: private` in either mode.

The address is the one
[`[server.proxy]`](01-CONFIGURATION.md#serverproxy) resolves, so behind a proxy name it there, or
every client looks like the proxy. Over FastCGI it is `REMOTE_ADDR`. A unix socket has no client
address, so a `path_access` table beside a `unix:` `server.http` is refused.

A gRPC call from a refused address is answered `PERMISSION_DENIED` (7). The answer to a restricted
path is marked `Cache-Control: private`, [as above](#caching). The [HTTP cache](15-HTTP-CACHE.md) is
consulted only after the rules, so it cannot hand a refused client a stored page.
