# TLS and ACME

Configure HTTPS with certificates you provide or certificates issued automatically
through ACME.

## Turning TLS on

TLS is enabled by adding `[server.tls]`; there is no separate `enabled` option. When
managing certificates manually, both `certificate` and `key` are required. A table with
only one of them is invalid.

```toml
[server]
http = "0.0.0.0:443"

[server.tls]
certificate = "certs/default.crt"   # PEM chain, leaf first
key = "certs/default.key"           # PEM private key
min_version = "1.2"                 # or "1.3"; a floor, not a cap
alpn = ["h2", "http/1.1"]           # h2 preferred; do NOT drop http/1.1
plain = false                       # also answer cleartext on this same port
```

| Key | Type | Default | What it does |
|---|---|---|---|
| `certificate` | path | absent | PEM certificate chain, with the leaf certificate first. |
| `key` | path | absent | PEM private key. |
| `min_version` | string | `"1.2"` | Minimum TLS version: `"1.2"` or `"1.3"`. |
| `alpn` | array of strings | `["h2", "http/1.1"]` | Application protocols offered during negotiation. |
| `plain` | bool | `false` | Also accept cleartext HTTP on the TLS port. |

Relative paths for `certificate` and `key` resolve from the configuration file's
directory. This differs from `document_root`, which is relative to the process working
directory. Resolving certificates beside the configuration file makes their location
independent of where the process was started. `volucer check` displays the resolved paths.

Keep `http/1.1` in `alpn`. Volucer supports both HTTP/2 and HTTP/1.1, and some clients
offer only HTTP/1.1.

### Mutual TLS (client certificates)

```toml
[server.tls]
client_ca = "certs/clients.pem"     # the CAs a client certificate must chain to
require_client_cert = true          # a handshake without a valid one fails
```

| Key | Type | Default | What it does |
|---|---|---|---|
| `client_ca` | path | absent | PEM file of the CAs a presented client certificate must chain to. Absent means no client certificate is requested. |
| `require_client_cert` | bool | `false` | `true`: a handshake without a verified client certificate fails. `false`: a certificate is verified when offered, and a client without one is admitted. Refused without `client_ca`. |

`client_ca` resolves from the configuration file's directory like `certificate` and `key`.
Verification is listener-wide, because the certificate is presented during the handshake,
before any request or SNI-selected site exists, and it covers both the TCP listener and
HTTP/3 over QUIC. A certificate signed by another CA, or none when one is required, fails
the handshake.

Once a certificate verifies, its identity reaches the application:

- **CGI/FastCGI** (`$_SERVER` in PHP, and every CGI backend): `SSL_CLIENT_VERIFY=SUCCESS`,
  `SSL_CLIENT_S_DN` (the subject DN) and `SSL_CLIENT_S_DN_CN` (the common name, when present)
  — the names nginx writes.
- **Workers**: the request head's optional `client_cert: { subject, cn }` field, exposed by
  the SDKs as `Request::$clientCertSubject` / `$clientCertCn` (PHP),
  `Request.client_cert_subject` / `client_cert_cn` (Python) and
  `Request#client_cert_subject` / `client_cert_cn` (Ruby), and the same values on every
  WebSocket event of the connection. They are read by the unreleased SDK versions after
  0.7.0 (PHP) and 0.4.0 (Python and Ruby); an older SDK ignores the field.

Behind a web server that speaks FastCGI to Volucer, nginx terminates TLS and Volucer cannot
verify the chain itself; nginx's `SSL_CLIENT_*` parameters are relayed to the backend and
populate the worker head's `client_cert` when `SSL_CLIENT_VERIFY` is `SUCCESS`.

Mutual TLS authenticates the connection, not the request: authorization (which paths, which
users) stays in the application or in an authenticator — see
[Access Control](16-ACCESS-CONTROL.md). To reach an origin that requires a client
certificate, give the upstream backend its own certificate (`[backends.<n>.tls] certificate`
and `key`, see [Backends](02-BACKENDS.md#tls-to-an-upstream-origin)); the same `tls` table
is available on `[server.forward_auth]`.

For service-to-service authentication between other components, these remain available:

| Mechanism | Where it is checked | Configurable |
|---|---|---|
| A shared secret in a header | the application, or `[[server.routes]]` | yes, by the application |
| A source address | `[server.access]` | yes, as CIDR rules |
| A client certificate | this listener (`[server.tls].client_ca`) | yes, above |
| An `upstream` in front of a service that needs mTLS | that proxy terminates it and forwards a verified header | yes, via [`[server.proxy]`](01-CONFIGURATION.md#serverproxy) |

`[server.proxy].trusted_headers` is only as good as `trusted_subnets` — a forwarded identity
header from an untrusted peer is a claim, not a fact, so a header-based scheme behind an mTLS
proxy must restrict the subnets that proxy occupies.

## Plain HTTP and TLS together

Volucer supports each of these listener configurations. The `http` setting retains its
existing meaning, so existing cleartext configurations continue to work unchanged.

| Shape | Configuration |
|---|---|
| Cleartext only | `http = "...:8080"`, no `[server.tls]` — **unchanged from before** |
| TLS only | `http = "...:443"` + `[server.tls]` |
| **Both on one port** | `[server.tls].plain = true` |
| Both, conventional ports | `http = "...:80"` and `https = "...:443"` |

When one port serves both protocols, Volucer inspects the first byte of the connection.
A TLS record begins with `0x16`; a cleartext request begins with an ASCII method letter.
The protocol is detected once per connection, not once per request.

This is protocol detection, not a downgrade mechanism. If a client starts a TLS handshake
and that handshake fails, Volucer does not retry the connection as cleartext. Since
accepting cleartext on a TLS port is a security-sensitive choice, `plain` is disabled by
default and its use is logged at startup.

HTTPS does not require a privileged port; `https://host:8443` uses the same TLS handshake
as the default HTTPS port. ACME HTTP-01 validation requires port 80, and a conventional
`:80` to `:443` redirect uses both standard ports.

### Redirecting to HTTPS

```toml
[server]
http = "0.0.0.0:80"
https = "0.0.0.0:443"
redirect_to_https = true

[server.tls]
certificate = "certs/default.crt"
key = "certs/default.key"
```

`redirect_to_https` defaults to `false`. It requires a cleartext listener, either a
separate `https` listener or `plain = true`. Enabling it when TLS is configured on `http`
alone is an error because there would be no cleartext requests to redirect.

The redirect returns 301, preserves the path and query, and uses the configured `https`
port rather than the port that received the request. The default port, `443`, is omitted
from the authority.

Redirects apply only to cleartext connections. When `plain = true`, the same listener
accepts both protocols; redirecting its TLS connections would send clients back to the
same URL and cause a loop. Volucer makes the decision based on the connection protocol.

### Redirecting one site rather than all of them

`redirect_to_https` is also a **site** key, and a site that states nothing inherits the
deployment's answer:

```toml
[server]
redirect_to_https = true

[sites.corp]
hosts = ["internal.corp"]
addresses = ["192.168.9.123"]
protocols = ["http", "https"]
redirect_to_https = false     # deliberately cleartext on this address
```

Per-site configuration allows an internal site to remain cleartext while other sites
redirect to HTTPS. For example, a site bound to an internal address with
`protocols = ["http"]` may not have a certificate and should not redirect clients to a
scheme it does not serve.

Volucer rejects these combinations because the redirect could never work:

- `redirect_to_https = true` when the site's `protocols` excludes `"http"`. The site
  cannot receive cleartext requests to redirect.
- `redirect_to_https = true` when the site's `protocols` excludes `"https"`. The
  redirect would target a scheme the site does not serve.

Volucer resolves redirects using the selected site's settings. It checks the redirect
before doing further request processing; the request body has not been read at that point.

### `Strict-Transport-Security`

```toml
[server.hsts]
max_age = "5m"
include_subdomains = false

[sites.shop.hsts]
max_age = "365d"
include_subdomains = true
preload = true
```

Sites inherit the policy from `[server.hsts]`. A site's HSTS table overrides only the
directives it specifies, so unspecified values continue to inherit. If no HSTS policy is
configured, Volucer sends no HSTS header.

`max_age` is required in `[server.hsts]` because there is no higher-level value to
inherit. There is no `hsts = true` shortcut: browsers retain an HSTS policy until they
receive an updated policy over TLS, so choosing an unsuitable duration can have lasting
effects.

Set `enabled = false` on a site to disable a policy it would otherwise inherit. Removing
the site's HSTS table means "inherit," not "disable."

Volucer rejects `max_age = "0d"`. In an HSTS header, zero removes a stored policy, so it
does not represent an active policy to configure.

`preload = true` requires `include_subdomains = true` and a `max_age` of at least one
year (`31536000`), as required for preload-list inclusion.

HSTS is sent only over a secure transport, as required by RFC 6797 §7.2. On a
`plain = true` listener, Volucer sends it on TLS connections but not cleartext ones.
Redirect responses are cleartext and do not include the header. Error responses, such as
404s, do include it, just as successful responses do.

HSTS is not sent over FastCGI. The proxy terminates TLS and is responsible for response
headers; the `HTTPS` value it sends is not a property of Volucer's connection.

Volucer rejects HSTS configuration in these cases because the policy cannot be applied:

- A site without `hosts` (the address-only default-site shape). Browsers store HSTS by
  hostname, not IP address (RFC 6797 §8.3), so the policy would not apply.
- A site whose `protocols` excludes `"https"`, or a deployment without `[server.tls]`.
  Neither has a secure transport on which to send the header.

`volucer check` warns when one site's `include_subdomains` policy covers another site in
the same configuration. After visiting the parent, a browser will also require HTTPS for
the child hostname, even if it resolves to an internal address. HSTS applies to hostnames,
not addresses, so a policy follows the name wherever it resolves.

## Per-site certificates

```toml
[sites.shop.tls]
certificate = "certs/shop.crt"
key = "certs/shop.key"
```

Only `certificate` and `key` can be set per site. Volucer selects the certificate during
the TLS handshake, before an HTTP request exists. Options such as `min_version`, `alpn`,
and `plain` configure the listener, not an individual site's certificate; setting them
per site is an error.

Volucer selects certificates using SNI, not the HTTP `Host` header. It chooses an exact
name first, then the longest matching `*.` wildcard, and otherwise uses the server
certificate. SNI and `Host` can differ: Volucer presents the certificate selected by SNI,
then routes the request to the site selected by `Host`.

## What TLS costs when it is off

Without `[server.tls]`, Volucer does not inspect the connection for TLS or construct TLS
state. Cleartext requests use the same path as before TLS support was added.

## HTTP/3

HTTP/3 runs over QUIC, which is a different transport rather than a newer framing layer, so
it gets its own **UDP** listener. Everything above the transport is shared: site resolution,
the rate limit, static files, routing, the dispatcher, the access log and the metrics are
the same code that serves HTTP/1.1 and HTTP/2.

```toml
[server]
http = "0.0.0.0:443"

[server.tls]
certificate = "certs/default.crt"
key = "certs/default.key"
alpn = ["h2", "http/1.1"]      # the TCP socket's list -- see below

[server.http3]
listen = "0.0.0.0:443"         # UDP; the same port number as `http` is fine
```

| Key | Type | Default | What it does |
|---|---|---|---|
| `listen` | `host:port` | required | UDP address to bind. `unix:` forms are refused. |
| `max_connections` | integer | `512` | Concurrent QUIC connections. |
| `idle_timeout` | duration | `"30s"` | Idle timeout, per RFC 9308. |
| `alt_svc_max_age` | duration | `"1d"` | The `ma=` in the `Alt-Svc` header. |
| `max_field_section_size` | integer | `16384` | Largest request header section, in bytes. |

**It requires a build with the `http3` feature.** Published releases and the Docker images
carry it; a local build needs `cargo install volucer --features http3`. The configuration
table parses either way, and a build without the listener refuses it by name rather than
reporting an unknown field.

**It requires `[server.tls]`.** QUIC is TLS 1.3 with no cleartext mode anywhere in the
protocol, so there is no equivalent of `plain`. The certificate comes from the same
resolver, which means per-site certificates, ACME issuance and a certificate reload all
reach this listener unchanged — only `min_version` and `alpn` are restart-only, and for
HTTP/3 neither applies: the listener is always TLS 1.3 and its ALPN is `h3`.

**`h3` is not added to `[server.tls].alpn`,** and writing it there is an error. That list
belongs to the TCP socket, which cannot speak HTTP/3 at all: a client that negotiated `h3`
over TCP would send a QUIC Initial down a TCP connection. HTTP/3's ALPN is fixed by RFC
9114 §3.1.

### `Alt-Svc` is not optional

A browser has no way to discover a UDP endpoint. It learns one from `Alt-Svc` on a TCP
response:

```
Alt-Svc: h3=":443"; ma=86400
```

Volucer sends that automatically on every **TLS** answer when `[server.http3]` is present,
naming the port the socket actually bound. It is never sent on a cleartext answer, because
no browser acts on it there. Without the header the listener exists and is never used.

### `max_field_section_size` is a security setting

`h3` 0.0.8 defaults this to unbounded, which is hyperium/h3#379: a `HEADERS` frame made of
one-byte static-table references decodes into a `HeaderMap` with thousands of entries, so a
small request allocates a large one. RFC 9114 §4.2.2 charges each decoded field at least 32
bytes against this budget, so the 16 KiB default caps a section at roughly 512 fields and
the section is rejected *before* the fields are materialised.

Do not raise it above the 512 KiB ceiling that validation enforces. Do not return it to the
crate's default. The test
`an_oversized_header_section_is_answered_431_and_the_listener_survives` is what makes the
mitigation a mitigation rather than a comment.

**The ceiling is derived from a panic, not chosen for roundness.** `h3` 0.0.8 builds the
request's header map with `HeaderMap::with_capacity(fields.len())`, and that call panics above
`http`'s limit — measured, not assumed: `with_capacity(24576)` succeeds and
`with_capacity(24577)` aborts with `size overflows MAX_SIZE`. Because the budget bounds the
*field count* at 32 bytes each, a ceiling above 786 432 bytes would admit the very crash it
exists to prevent. 512 KiB caps the worst case at 16 384 fields, a third below the threshold.
`the_ceiling_cannot_admit_a_panicking_field_count` pins the arithmetic, so an `http` upgrade
that lowers the limit fails a test instead of a deployment. The real fix is hyperium/h3#378,
which replaces the panicking pre-allocation with `try_with_capacity`.

### What differs from the TCP path

**The request body is buffered, up to `max_body`.** A QUIC request stream is read by
the application, so there is no way to hand it across the blocking boundary the CGI path
uses. An HTTP/3 upload therefore meets the same limit a CGI request does, rather than
streaming to an origin unbounded the way an `upstream` request does over TCP. The
**response** still streams, so SSE and large downloads are unaffected.

**Response trailers cross this hop.** They are read from the response body as frames and
written with `send_trailers`, so a gRPC call's `grpc-status` reaches a QUIC client exactly as
it reaches an HTTP/2 one. This is asserted rather than assumed:
`a_grpc_call_over_http_3_reports_its_status_in_the_trailers` and
`an_h2c_origins_trailers_reach_an_http_3_client` cover the two ways a trailer section is
produced — constructed by Volucer from a worker's answer, and passed through from an origin.

**The version stated to an origin is not the version that arrived.** Each hop negotiates its
own protocol, and the client Volucer uses for an `upstream` backend speaks HTTP/1.0, 1.1 and
2 only — so a request that arrives over QUIC is forwarded as HTTP/1.1 (or HTTP/2 by the
connector, if the origin was configured for `h2c` or negotiated `h2` through ALPN). Forwarding
the inbound `HTTP/3` made every HTTP/3 request to an `upstream` backend fail as an unreachable
origin.

**0-RTT is not enabled.** It makes replay a property of the application, and an application
written for a request/response server is not prepared for that.

### Firewall and MTU

The QUIC port is UDP. A TCP-only rule on `:443` means `Alt-Svc` advertises an endpoint that
nothing can reach, and every browser's QUIC attempt silently falls back to TCP after a
retry delay — a slow site rather than an error. See `11-OPERATIONS.md`.

## Automatic certificates

Automatic certificate management is opt-in. Add a `[server.acme]` table to configure it;
without that table, Volucer's behavior is unchanged.

```toml
[server]
http = "0.0.0.0:443"           # the TLS port the challenge is validated on
document_root = "/srv/app"

[server.tls]                    # no certificate or key: one is generated in memory
                                # and replaced by the first issuance

[server.acme]
enabled = true                 # false = keep these settings, order nothing
domains = ["example.com", "www.example.com"]
contact = ["mailto:ops@example.com"]
# authority = "production"      # staging by default; see below
# challenge = "tls-alpn-01"     # or "dns-01" with a dns_hook below
# cache = "acme-cache"          # relative to this file

# [server.acme.dns_hook]        # required for challenge = "dns-01"
# command = "/usr/local/bin/acme-dns-hook"
# timeout = "60s"
```

| Key | Type | Default | What it does |
|---|---|---|---|
| `enabled` | bool | `true` | Issue certificates when enabled. |
| `authority` | string | `"staging"` | Select `"staging"` or `"production"`. |
| `directory` | string | absent | A custom ACME directory URL, instead of `authority` (mutually exclusive). Must be `https://`; `http://` is accepted only for a loopback address such as Pebble. |
| `challenge` | string | `"tls-alpn-01"` | `"tls-alpn-01"` or `"dns-01"`. DNS-01 is required for wildcard names and needs `dns_hook`. |
| `dns_hook` | table | absent | Required with `challenge = "dns-01"`, refused otherwise: `command` and optional `timeout` (default `"60s"`). See [DNS-01 and the hook command](#dns-01-and-the-hook-command). |
| `eab` | table | absent | External account binding: `kid` and exactly one of `hmac_key` or `hmac_key_file`. Supported with `challenge = "dns-01"` in this release. See [External account binding](#external-account-binding). |
| `domains` | array of strings | Derived from the site's hosts | Names to include in the certificate. May contain a bare `*.example.com` only with `challenge = "dns-01"`. |
| `contact` | array of strings | absent | Contact addresses for CA notifications about renewal failures. |
| `cache` | path | `"acme-cache"` | Directory for issued certificates and account data. |

Site tables inherit `authority`/`directory`, `contact`, `cache`, `challenge`, `dns_hook` and `eab` when omitted; a site's own value replaces the inherited one.

The table's presence configures ACME; `enabled` controls whether Volucer uses those
settings to issue certificates. This allows you to retain settings while issuance is
disabled. Removing the table disables ACME and removes those settings.

### The certificate and key may be left out

`[server.tls]` is still required to enable TLS, but ACME allows its `certificate` and
`key` to be omitted. Volucer then generates an in-memory self-signed placeholder for the
configured `domains`. The first issued certificate replaces it. The placeholder is not
written to disk because it is not trusted.

If no certificate and key are configured and no ACME table is enabled to issue one,
startup fails. This also applies when the only ACME table has `enabled = false`.

An issued certificate replaces the certificate currently in use without a restart; new
TLS handshakes receive the updated certificate. `[server.tls]` remains required because
the TLS listener needs a certificate to serve while ACME validation is in progress.

### The challenge

Two challenges are available: `tls-alpn-01` (the default) and `dns-01`. HTTP-01 is not offered.
The default `tls-alpn-01` challenge proves control of one exact name during the TLS handshake on
the port the site already serves, so it needs neither port 80 nor a `well_known` dotfile policy
change. A `dns-01` order proves control by publishing a TXT record instead — it is the only way to
validate a wildcard, and works for hosts behind NAT because no inbound connection to the TLS port
is needed for validation.

Under `embedded_prefork`, a `tls-alpn-01` challenge is answered by the ACME engine in the sidecar
process rather than in a worker. The sidecar listens on a private unix socket for challenge
handshakes, and a worker that sees a handshake offering exactly `acme-tls/1` forwards the connection
to it. Every other handshake stays in the worker, so the listening port, the certificates and the
configuration are unchanged; the only difference is which process holds the in-flight challenge
key. A `dns-01` order needs no relay: the sidecar runs the DNS-01 engine and the hook, and the
workers pick the issued certificate up through the shared cache.

For `tls-alpn-01`, the TLS port must be publicly reachable and each name must resolve to this
machine. For `dns-01`, the hook must be able to reach your DNS provider's API; the TLS port does not
need to accept validation connections.

#### DNS-01 and the hook command

Volucer does not embed DNS provider SDKs. Instead it runs an operator-supplied hook command for
every challenge record:

```toml
[server.acme]
challenge = "dns-01"
domains = ["example.com", "*.example.com"]

[server.acme.dns_hook]
command = "/usr/local/bin/acme-dns-hook --zone example.com"
timeout = "60s"      # default: one invocation's limit; 0 is refused
```

`dns_hook` is required with `challenge = "dns-01"` and refused with `tls-alpn-01`. The command is
split with the same tokenizer as every other `command` key (`volucer-core`'s `split_command`):
double-quoted arguments are one argument, and no shell is involved. The hook is called once for
`create` and once for `delete` per authorization, with these environment variables:

| Variable | Value |
|---|---|
| `VOLUCER_ACME_ACTION` | `create` or `delete` |
| `VOLUCER_ACME_DOMAIN` | The identifier without `*.` — the zone the TXT record belongs to |
| `VOLUCER_ACME_TXT_NAME` | `_acme-challenge.<domain>` |
| `VOLUCER_ACME_TXT_VALUE` | `base64url(SHA-256(key authorization))` |

- **`create`** must exit `0` only once the record is visible to the CA's resolvers. Waiting for
  propagation is the hook's job; Volucer does not poll DNS itself.
- **`delete`** is idempotent and is always invoked after validation, including when validation
  failed or another authorization's hook failed. It receives the same `DOMAIN` and `TXT_NAME`, and
  the value that was published.
- A non-zero exit or an invocation exceeding `timeout` kills the hook, logs its captured output, and
  fails the order; the engine retries with backoff. Under `embedded_prefork` the hook runs in the
  sidecar process.
- More than one authorization may share a domain — for example `example.com` and `*.example.com`
  both publish `_acme-challenge.example.com` with different values. Each gets its own `create` and
  `delete`; keep all records published until the order finishes.

Wildcard names (`*.example.com`) are accepted only with `dns-01`, and must be a bare `*.` followed
by one ordinary domain name. **A wildcard does not cover the apex**: list both `example.com` and
`*.example.com` in `domains` if the certificate must cover both. A site table that derives its
domains from `hosts` includes wildcard hosts when its challenge is `dns-01`; with `tls-alpn-01`
they are left out and reported in `volucer check` and the log.

### Staging is the default

Staging is the default to help avoid production rate limits during initial setup. It uses
the ACME protocol but issues certificates that browsers do not trust.

Set `authority = "production"` to use the production service. The value is an enum rather
than a URL, reducing the chance of selecting production unintentionally.

### `enabled = false`

Retains the table and its settings without issuing certificates. This is useful for
staging configuration or temporarily pausing orders:

```toml
[server.acme]
enabled = false                  # defaults only: stage these, order nothing
contact = ["mailto:ops@example.com"]
authority = "production"
```

- Keep staging settings for sites that inherit them, or pause an order during an incident
  without deleting its configuration. A disabled table can omit `domains` because it
  does not create an order.
- `enabled` is not inherited from `[server.acme]` by a site. Disable issuance on each
  ACME table where you want it paused.

### The cache

Volucer caches issued certificates. On restart, a valid cached certificate is served
immediately without using the CA's issuance rate limit. By default, the cache directory
is `acme-cache` beside the configuration file; account data is stored there as well.

The cache contains the ACME account key and certificate private keys. On startup,
Volucer sets the directory permissions to `0700` and files in it to `0600`. It reapplies
these permissions to existing cache entries as well, including caches created by older
versions or manually. This restricts access to the service account on shared Unix hosts.
Windows uses ACLs inherited from the parent directory instead; a cache under a user's
profile is already private.

If the configured `cache` path exists as a file rather than a directory, startup fails
and reports the path. This identifies the problem before a later write fails during
certificate issuance.

```bash
kill -HUP $(pidof volucer)     # pick up a certificate you replaced by hand
volucer check --config volucer.toml
```

Use `volucer check` to monitor issuance. A failed renewal may not immediately affect
service because the previous certificate remains available, so check reports the
authority (or custom directory), challenge type, configured names (including wildcards),
DNS-01 hook command and timeout, EAB `kid` (never the key), whether a certificate has been
cached, and the remaining validity of each certificate in use. It also warns when Let's
Encrypt production is selected.

The check also reports when no `contact` is configured. Contact details give the CA a
way to notify you about renewal failures.

## One certificate per site

Use a site-level ACME table to issue a separate certificate for a site:

```toml
[server]
http = "0.0.0.0:443"
document_root = "/srv/default"

[server.tls]

[server.acme]
domains = ["example.com", "www.example.com"]
contact = ["mailto:ops@example.com"]

[sites.corp]
hosts         = ["corp.internal", "*.corp.internal"]
document_root = "/srv/corp"

[sites.corp.acme]
# domains omitted: derived from this site's hosts
```

If omitted, `domains` is derived from the site's `hosts`. With the default `tls-alpn-01`
challenge, wildcard entries are excluded and logged because TLS-ALPN-01 cannot validate a
pattern such as `*.corp.internal`. With `challenge = "dns-01"`, a wildcard host such as
`*.corp.internal` is kept on the certificate (it does not cover the apex `corp.internal`; list
both hosts if both are needed). If no names remain, Volucer reports an error listing the
dropped entries rather than submitting an empty request.

`authority`/`directory`, `contact`, `cache`, `challenge`, `dns_hook` and `eab` are also
optional. If omitted, they inherit the deployment-level values. This allows sites to share a
cache directory and, when they use the same contact, an ACME account. A site may override the
inherited `challenge` to `tls-alpn-01` without a `dns_hook`; a `dns_hook` or `eab` written on a
site's own `tls-alpn-01` table is refused, because it would never run there.

The contact list and ACME directory URL determine the account key; the account file is
named using a hash of those values. Sites with the same contact and authority therefore
share an account, while different contacts create separate accounts. This matters because
Let's Encrypt applies rate limits per account.

The site's issued certificate replaces the deployment certificate for that site's hosts
only. A site can also specify its own `[sites.corp.tls]` certificate and key; these are
used until ACME issues a replacement. This supports migration from a certificate managed
outside Volucer.

Each domain must belong to only one ACME table. Volucer rejects a name listed in both a
site table and `[server.acme]`, and identifies the conflicting tables. During validation,
the TLS handshake identifies the domain through SNI. If both tables tried to validate
the same name, the deployment's challenge could answer with a key authorization that
does not match the site's order.

| Use case | Configuration |
|---|---|
| One certificate for the deployment | `[server.acme]` |
| A certificate per site | `[sites.<name>.acme]`, optionally inheriting contact and cache settings |
| A certificate managed outside Volucer | `[sites.<name>.tls]` or `[server.tls]` |
| Retain settings without issuing certificates | Set `enabled = false` on the relevant table |

## ACME provider

By default Volucer talks to Let's Encrypt: `authority` selects `"staging"` (the default) or
`"production"`, and is an enum rather than a URL so production is only reached by naming it.

For any other RFC 8555 certificate authority — an internal CA, a commercial ACME provider, or a
local test CA such as Pebble — name its directory URL instead:

```toml
[server.acme]
directory = "https://acme.internal.example/directory"
domains = ["example.com"]
```

`directory` is mutually exclusive with `authority` on the same table: a table naming both states
two authorities and is refused at `check`. The URL must be an absolute `https://` URL; `http://`
is accepted only for a loopback host (`localhost`, `127.0.0.0/8` or `[::1]`), which is what a
local test CA uses. Site tables inherit `directory` from `[server.acme]` like `authority`, and a
site's own `directory` or `authority` replaces the inherited one.

The account and certificate cache files are keyed by the directory URL as well as the contact
list or domains, so a custom authority has its own account in the cache directory and never
shares one with Let's Encrypt or with another directory. `volucer check` prints the directory URL
and does not show the Let's Encrypt production warning for a custom authority.

### External account binding

Some certificate authorities (for example commercial providers or an internal CA) require
**external account binding** (EAB): the CA issues an account key identifier (`kid`) and an
HMAC key, and the ACME account registration is signed with that key. EAB is supported with the
DNS-01 driver in this release and is refused beside `tls-alpn-01`:

```toml
[server.acme]
challenge = "dns-01"
domains = ["example.com"]
eab = { kid = "kid-from-the-ca", hmac_key_file = "eab.key" }

[server.acme.dns_hook]
command = "/usr/local/bin/acme-dns-hook"
```

| Key | Type | What it does |
|---|---|---|
| `kid` | string | The external account identifier the CA issued. |
| `hmac_key` | string | The base64url-encoded HMAC key inline. Mutually exclusive with `hmac_key_file`. |
| `hmac_key_file` | path | A file holding the base64url-encoded HMAC key, resolved relative to the configuration file. Read and decoded at load, so a missing or malformed file fails `check`/startup. |

Exactly one of `hmac_key` and `hmac_key_file` is required; the key is decoded at validation/load
(padded and unpadded base64url are accepted). The key is never printed: `Debug` output and
`volucer check` show only the `kid` and whether the key is inline or a file (with its resolved
path). Site tables inherit `eab` from `[server.acme]` and may replace it. The account is cached
after the first successful registration, so the EAB key is only needed when the account file does
not exist yet.

### What DNS-01 stores

The DNS-01 driver shares the configured `cache` directory with the TLS-ALPN-01 engine but uses
its own file names — `dns01-account-<hash>.json` for the account and `dns01-cert-<hash>.pem` for
the certificate-and-key bundle — so the two can never read or overwrite each other's files. The
hash incorporates the domains and the directory URL (and the contact list for the account), just
as the TLS-ALPN-01 cache does. Certificates are renewed two-thirds through their lifetime.
