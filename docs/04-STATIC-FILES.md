# Static files

Volucer serves static files from each site's document root, including directory indexes
and precompressed assets.

## Enabled by default

Static-file serving is enabled by default for every site. No configuration is required.

The static layer serves paths that resolve to real, non-script files. Requests that do not
resolve to a file, or that name a PHP script, continue to the front controller. Enabling
static serving does not change how front-controller applications handle those requests.

## Disable static serving

```toml
[server]
static_files = false
```

`serve_only = "backend"` also disables static serving. When other options use their
defaults, `static_files = true` is shorthand for `enabled = true`.

Static files are served over HTTP. An explicit static-file setting requires a
`server.http` listener. On FastCGI-only deployments, static serving stays disabled unless
configured.

## Files-only site

A files-only site needs no backend. Configure a listener, document root, and
`serve_only = "static"`:

```toml
[server]
http = "127.0.0.1:8080"
document_root = "/srv/site"
serve_only = "static"
```

Use `--front-controller ''` to return 404 for paths that are not files. Otherwise, the default
front controller (`index.php`) remains active; if it cannot handle a request, Volucer returns
500. `volucer check` reports this configuration at startup.

Customize the body of a static-layer `404` with an error page:

```toml
[server.error_pages]
"404" = "pages/404.html"
```

The page path is relative to the configuration file's directory, not the document root. Its
extension sets `Content-Type`; for example, `pages/404.json` returns JSON. Without a configured
page, Volucer returns an empty response with `Cache-Control: no-store`. See
[Error pages](06-OBSERVABILITY.md#error-pages).

## Request handling

By default, static files and scripts use the same document root:
`server.document_root`.

Paths resolving to files under the document root are served from disk. Other paths go to the
application; for example, `/assets/app.css` may be a file while `/about` goes to the front
controller.

The static layer resolves files from the **raw** path, deliberately without percent-decoding
(see [Security rules](#security-rules)). Routes are selected from the decoded canonical path
(see [Routing and Sites](03-ROUTING-AND-SITES.md#how-the-path-is-matched)); an encoded spelling
under a route whose `policy = "static"` therefore misses the file and answers `404` rather than
falling through to the backend.

## Mount a directory with a route

A `[[server.routes]]` entry with `root` serves its subtree from that directory. Volucer strips
the route's `path_prefix` before joining the remaining request path to `root`. The route root
replaces, rather than nests under, the document root:

```toml
[[server.routes]]
path_prefix = "/downloads"
root = "/srv/files"
policy = "static"
```

`/downloads/report.pdf` maps to `/srv/files/report.pdf`. Range requests, `ETag`, `If-Range`,
and precompressed variants are supported. This serves directories outside the document root
without symlinks or application code.

The route root does not change:

- **Script resolution.** Files ending in `.php`, `.php3`, or `.phtml` are never served
  from disk, including under a route root. The site's script-extension guard still applies,
  so a mount cannot expose source files.
- **Path protections.** Volucer rejects `..` before accessing the filesystem and hides
  dotfiles, as it does under the document root.

Set `root` to an existing absolute path and specify `path_prefix`; otherwise startup fails.

## Which extensions may be served

By default, the layer serves any real, non-script file. Configure these lists to restrict
which files it serves or passes to the backend:

```toml
[server.static_files.extensions]
skip = [".php"]                      # hand to the backend, with no status of our own
deny = [".sql", ".env", ".bak"]      # 403, and the backend is not consulted
only = [".css", ".js", ".html"]      # serve these; hand everything else on
```

| List | Statement | Outcome |
|---|---|---|
| `deny` | an extension this layer must never serve | `403`, `Cache-Control: no-store`; the backend is not consulted |
| `skip` | an extension this layer does not answer | the request goes to the backend, with no status from here |
| `only` | the extensions this layer serves at all | anything else goes to the backend |

A file not matched by any list is served as before. Adding `deny` only removes files from the
served set; `only` changes handling for extensions not listed.

### `deny` refuses at the door

RoadRunner's `static.forbid` passes matching requests to PHP, where the application may still
serve the file. Volucer's `deny` list instead returns `403` without consulting the backend.

The response is `403` because an extension rule denies access. The response includes
`Cache-Control: no-store`; unlike `403`, statuses such as `404` and `410` may be cached
heuristically.

The script-extension guard takes precedence over `skip` and `only`, so those lists cannot
allow a script to be served. `deny = [".php"]` is also allowed; it changes the guard's normal
handoff to the backend into a `403`.

### `skip`, and why it never conflicts

`skip` passes a request to the backend, so it can be combined with either list:

| Pair | Result |
|---|---|---|
| `deny` + `skip` | Allowed; `deny` wins and returns `403` |
| `skip` + `only` | Allowed; `skip` passes the request to the backend |
| `deny` + `only` | **Rejected at startup** |

Only `deny` and `only` together are rejected, because they give conflicting instructions for
the same extension. This check applies to each configuration table before inheritance, so a
site can add `skip` for an extension denied by `[server]`.

### `only` and the directory index

`only` also applies to directory indexes, judged against each index file name. With
`only = [".css"]`, `/docs/` does not serve `index.html` (it falls through to the application, or
to the [directory listing](#directory-listing) when that is enabled). Include `.html` — or the
extension of the configured index files — to serve directory indexes.

### Flat syntax and RoadRunner aliases

The lists can also be set directly on `[server.static_files]`. RoadRunner's `forbid` and
`allow` names are accepted as aliases:

```toml
[server.static_files]
forbid = [".sql"]        # accepted as `deny`, with a warning
allow = [".css", ".js"]  # accepted as `only`, with a warning
skip = [".php"]
```

Using `forbid` or `allow` emits a startup warning because their behavior differs from
RoadRunner's. Defining the same key both directly and under `extensions` is rejected.

Both `php` and `.php` are accepted and normalize to the same entry. RoadRunner matches
extensions literally, so `"php"` is not equivalent to `".php"` there.

> This is separate from the router's hardcoded `.htaccess` refusal
> (`volucer_fcgi::cgi::Routing::forbidden_extensions`), which protects `SCRIPT_FILENAME` on the
> FastCGI front end and is not configurable.

## Directory indexes

A request for a directory is redirected from `/docs` to `/docs/` (301) and then served from an
index file. The names tried, in order, default to `["index.html"]` and are configurable:

```toml
[server.static_files]
directory_index = true                    # the switch for index files (default true)
index_files = ["index.htm", "index.html"] # tried in this order; the first regular file wins
```

`directory_index = false` serves no index file at all (directories then fall through to the
application, or to a directory listing when that is enabled). A site's
`[sites.<name>.static_files]` inherits `index_files` and `directory_index`, and overrides them when
stated.

Each entry in `index_files` must be a single plain file name — no `/`, `\`, `%`, `..`, NUL, control
characters or leading dot — and must not match the site's `script_extensions`: the static layer
never serves scripts, so such an index could never be tried. Both are refused at `check`; an
inherited index name is also checked against a site that widened its `script_extensions`.
`index_files = []` is refused; use `directory_index = false` to serve no index.

The `deny`, `skip` and `only` extension lists apply to each index file as they do to a direct
request: an existing denied index answers `403` (an absent denied index name does not shadow a
later entry in `index_files`), and a skipped or `only`-excluded index is not served.
`X-Sendfile` is unaffected by directory settings.

## Directory listing

Directory listing is **off by default**: a directory with no index falls through to the
application. Enable it to answer such a directory with a generated HTML index instead:

```toml
[server.static_files]
directory_listing = true
```

With it on and no index file found, `GET` (and `HEAD`, which returns headers only) answers with:

- `200`, `Content-Length`, and `Cache-Control: no-store`;
- `Content-Type: text/html; charset=utf-8` by default, or `application/json; charset=utf-8` with
  [`directory_listing_format = "json"`](#json-format);
- for HTML: a page starting `<!doctype html>` with `<meta charset="utf-8">`,
  `<title>Index of <path></title>`, a small inline `<style>` (no external assets or scripts) and a
  table with **Name**, **Size** and **Modified** columns; sizes are human-readable (bytes below
  1 KiB, then KiB/MiB/GiB/TiB with one decimal) and directories show `—`; modified times are UTC
  (`httpdate` format), or `—` when the filesystem reports none;
- entries sorted by name, **directories first**, with directory links ending in `/`;
- entry hrefs percent-encoded for the URL path, and names/attribute values HTML-escaped
  (`& < > " '`);
- a parent `../` row unless the listing is of the document root or a route `root` itself (never
  above it).

`/docs` still redirects to `/docs/` (301) when the directory is listable, so relative links work.
`directory_index = false` with `directory_listing = true` lists directories with their index-like
files shown as ordinary entries. A listing of a directory that cannot be read answers `403` with
`Cache-Control: no-store` (the same refusal as other static-layer refusals); a path that does not
exist is not listed and falls through as before.

### JSON format

`directory_listing_format = "json"` (default `"html"`) renders the same filtered, sorted entries as
a JSON array for tools, with `application/json; charset=utf-8`:

```json
[{"name":"docs","type":"directory","size":null,"modified":1767117536},
 {"name":"a.txt","type":"file","size":1536,"modified":1767117536}]
```

`type` is `"file"` or `"directory"`; `size` is exact bytes (`null` for directories); `modified` is
Unix seconds (`null` when unavailable). The HTML-only parent `../` entry is omitted. The format is a
`static_files` setting (server or site), not a route override.

What is listed is what the static layer would serve:

- dotfiles are left out, except a leading `.well-known` in the document root's own listing when
  [`well_known`](#well-known) is on;
- files matching the site's `script_extensions` are left out;
- files excluded by `extensions.deny`, `extensions.skip` or `extensions.only` are left out;
- directories stay listed (their URL ends in `/`, which the extension policy does not match).

The directory is read and its entries are filtered inside a blocking task, never on the runtime
thread, and the generated body is capped only by the directory itself — there is no pagination.

### Route override

A route may override the site's setting for its subtree:

```toml
[[server.routes]]
path_prefix = "/downloads"
root = "/srv/files"
policy = "static"
directory_listing = true       # or false to turn an inherited listing off here
```

`directory_listing` beside `redirect` or `policy = "backend"` is refused at `check`, because neither
consults the static layer. `volucer check` prints the resolved setting per site and the route
override.

## Security rules

These protections apply even when static serving is disabled:

- **Only `.php`, `.php3`, and `.phtml` files can execute.** Other paths go to the front
  controller as application input, preventing `php-cgi` from returning files it cannot parse,
  such as `/config.json` or `/.env`.
- **Dotfiles are never passed to the application**, including as `PATH_INFO`. Requests
  for dotfiles return 404 for every method.

## Supported features

| Feature | Detail |
|---|---|
| Content types | Uses the configured `mime_types` map over a built-in table of common web content types. Unknown types use `application/octet-stream`. |
| Validators | Sends `ETag` (based on file length and modification time) and `Last-Modified`; supports 304 responses for `If-None-Match` and `If-Modified-Since`. |
| Ranges | Supports single and multiple byte ranges, such as `bytes=0-99`, `bytes=100-`, and `bytes=-500`. Returns 416 for ranges beyond the file and supports `If-Range`. |
| Precompressed files | Tries `file.br`, then `file.gz`, when requested by the client. Disabled by default; the requested file must exist. |
| Directory indexes | Serves the first existing `index_files` entry (default `index.html`) for directories and redirects `/docs` to `/docs/` with a 301 response. |
| Directory listing | Opt-in listing of a directory with no index file (`directory_listing = true` on `static_files` or a route): a styled HTML table with name, size and modified time, or JSON with `directory_listing_format = "json"`. Off by default. |
| Caching | Applies the configured `Cache-Control` value to all served files. |
| Refusals | Returns 404 for dotfiles and 403 for paths containing a `..` segment. Both carry `Cache-Control: no-store`, so a refusal is never heuristically cached. |
| Scripts | Never serves `.php`, `.php3`, or `.phtml` files from disk, preventing source disclosure. |

## Methods

The static layer handles `GET`, `HEAD`, and `OPTIONS`. Other methods, including `POST`,
go to the front controller even when the path names a file. The application can handle
those requests without exposing the file contents.

## Content types

Volucer maps a served file's final extension to a `Content-Type`: first the operator-configured
`mime_types` map, then its built-in table of common web types, and otherwise
`application/octet-stream`. Override or add entries under `static_files.mime_types`:

```toml
[server.static_files.mime_types]
webmanifest = "application/manifest+json"
".x-custom" = "application/x-custom"
css = "text/css; charset=utf-8"
```

Keys are extensions with an optional leading dot, normalised to lowercase without the dot
(`webmanifest` and `.WEBMANIFEST` are the same entry). A configured extension overrides a built-in
type as well as an unknown one. A site's `[sites.<name>.static_files.mime_types]` overlays the
server's map: entries it names replace the same extension, and every other entry is inherited.

At `check`/startup Volucer refuses an empty extension, an entry with a dot inside or characters
outside ASCII letters, digits, `+`, `-` and `_`, duplicate extensions after normalisation, an empty
value, and a value with control or non-printable characters. The value is sent as the header
verbatim, so include any `charset` parameter it needs.

`X-Sendfile` answers go through the same static layer and use the same lookup, including the
site's map. Error pages do **not**: their `Content-Type` comes from the small fixed table in
`config::error_page_content_type` (`text/html` for `.html`/`.htm` and any other extension,
`application/json` for `.json`, `text/plain` for `.txt`, `application/xml` for `.xml`), independent
of `mime_types`; see [Error pages](06-OBSERVABILITY.md#error-pages).

## Precompressed files

```toml
[server.static_files]
precompressed = true
```

If the client accepts a supported encoding, Volucer serves `app.js.br` or `app.js.gz` when
the corresponding file exists.

Volucer does not generate compressed files. It serves prebuilt files and sets the
appropriate `Content-Encoding` header. Generate these files during your build.

This option is disabled by default because it assumes the build produces compressed files.
If a compressed file is missing, Volucer serves the original instead.

## Performance

Static-file requests do not use a PHP worker. Lookups run on the runtime thread: one `stat`
on Unix, or `open` followed by `fstat` on Windows for non-304 responses.

### Windows file lookup

For existing files, Windows `open` followed by `fstat` outperformed `stat` (1.44x versus
1.10x throughput at 12 threads on a 12-core host) and used one handle instead of two.
Interleaved `GET /index.html` results at c=100:

```text
                     stat + open      open + fstat
  200, one URL          10,107          14,550      +44%
  200, twelve URLs      22,177          27,583      +24%
  304 (no body)         19,737          19,737      unchanged
```

`304` responses use `stat` only. Unix also checks with `stat` first: `statx` takes about
1.3 µs and scales 7.6x. Interleaved tests from c=12 to c=400 found lookup-order changes
within measurement noise; opening first could also block on a FIFO.

On the same hardware, static-file performance was:

```text
                     Windows     Linux (ext4)
  static files, c=100    10,470       82,845
  static files, c=400    10,072      158,718
  metadata, one thread    34.3 us      1.3 us
```

Windows handled 6–8x fewer requests per second, largely because of filesystem costs. A Go
server using `os.Stat` and `os.ReadFile` reached 8,546 rps; a route without file access
reached 59,721 rps. Performance tuning has focused on Linux.

On Unix, slices up to 256 KiB are read with one `pread` on the runtime thread; on Windows,
Volucer seeks and reads the file on that thread. These slices are sent in one memory frame
with an exact `Content-Length`. Larger slices stream from a Tokio file in 512 KiB blocks,
also with a `Content-Length` frame rather than chunked encoding.

These thresholds were benchmarked. Reading a small file with `tokio::fs::File` adds a
`spawn_blocking` call, two thread wakeups, and a `Mutex` handoff; avoiding that improved
throughput 3.1x for a 4,976-byte file. Using 512 KiB instead of 64 KiB streaming blocks
improved throughput 3.6x for a 1 MiB file. 1 MiB blocks were slightly slower.

On a local filesystem, a small-file `pread` from the page cache takes microseconds. Network
filesystems require a round trip for each `stat` or read; keep the document root local or serve
remote files through the application.

Volucer does not use zero-copy `sendfile`, which would require a separate Unix-only path. In
one test, a `sendfile`-based server handled about 111,000 responses per second for 4,976-byte
files, compared with 243,000 here. Copy-based streaming was faster for files of 100 KiB or
larger.

## Configuration

| Key | Type | Default | What it does |
|---|---|---|---|
| `enabled` | bool | `true` | Serve files from the document root. |
| `precompressed` | bool | `false` | Serve `file.br` or `file.gz` when the client accepts that encoding. |
| `directory_index` | bool | `true` | Serve an index file for a directory. |
| `index_files` | array of strings | `["index.html"]` | Index file names tried in order; each must be a plain single file name and not a script extension. See [Directory indexes](#directory-indexes). |
| `directory_listing` | bool | `false` | Answer a directory with no index file with a generated listing. See [Directory listing](#directory-listing). |
| `directory_listing_format` | string | `"html"` | Generated listing output: `"html"` (styled table with size and modified time) or `"json"` (array of entries). |
| `cache_control` | string | `"public, max-age=3600"` | Set the `Cache-Control` response header for served files. |
| `max_multirange` | integer | `1048576` | Limit the total size requested by a multi-range request. |
| `extensions` | table | *(none)* | `deny`, `skip` and `only` lists; see [above](#which-extensions-may-be-served). |
| `mime_types` | table of strings | *(empty)* | Extension-to-`Content-Type` overrides; see [Content types](#content-types). |

Requests for dotfiles always return 404 rather than 403, so a client cannot learn whether one
exists. There is no setting that serves them; the one published exception is `.well-known`, below.

### `.well-known`

A path such as `/.well-known/openid-configuration` begins with a dot, so it is answered `404` like
any dotfile. Publish the directory with a switch on the server or on a site:

```toml
[server]
well_known = true
```

With it on, a **leading** `.well-known` segment counts as an ordinary name: a file under it is served
from the document root, and a request for anything else reaches the application. Other dot segments
stay hidden, `/.well-known/.env` included, and so does a `.well-known` further down the path. The
directory is under the same [access rules](16-ACCESS-CONTROL.md) as the rest of the site: behind a
password, list it in `except` if anybody is to fetch it.

The table lists settings that can override inherited values. Omitting `enabled` preserves
the inherited value. For example, this disables the static layer:

```toml
[server.static_files]
enabled = false
```

This changes `cache_control` while leaving `enabled` unchanged:

```toml
[server.static_files]
cache_control = "public, max-age=60"
```

Site settings inherit each key independently. For example, a site that sets
`precompressed = true` still inherits the server's `cache_control`.

**This header is what an HTTP cache reads.** With `[server.cache]` enabled and its default
`respect_origin_headers = true`, `max-age=3600` here would outlast a cache rule's shorter
`ttl`. A rule that must decide how long a file lives states `respect_origin_headers =
false`; see [The HTTP cache](15-HTTP-CACHE.md#the-static-file-overlap-which-needs-one-key).

## Static-file and response compression

Static-file compression and response compression are separate:

| Type | Compressed by | Per-request cost |
|---|---|---|
| Static files | Your build, which creates `.br` or `.gz` files beside the originals | No compression work |
| Backend responses | Volucer, when enabled | CPU on the request path |

Backend response bodies are generated for each request, so they cannot be precompressed
during the build. Configure runtime compression with `[server.compression]`:

```toml
[server.compression]
enabled = true
encodings = ["gzip", "zstd"]   # the default; order decides ties
level = 6                      # gzip 1-9, zstd 1-19, clamped per encoding
min = "1KiB"              # bodies below this are passed through
```

Runtime compression is disabled by default and uses CPU on the request path. Enable it
when the reduction in response size is worth the cost for your workload. An `upstream`
origin is covered too, but only for an answer that declared its own `Content-Length` — a
chunked one is passed through rather than read. See
[Backends](02-BACKENDS.md#compression-of-an-origins-answer).

Gzip is listed first because it is widely supported. Zstandard can also produce smaller
text responses. Its window is limited to 8 MiB, the largest size accepted by current
browsers.

Brotli is not available for runtime compression. Its reference implementation defaults
to quality 11, which is better suited to build-time processing. Generate `.br` files in
advance and serve them with the static-file layer.

### Responses excluded from compression

These responses are not compressed, regardless of configuration:

- Bodies smaller than `min`, or bodies that would become larger after compression.
- Responses that already have `Content-Encoding` or `Content-Range`. A range response
  represents only part of the original content.
- Content that is already compressed or encoded: images other than SVG and icons, video,
  audio, fonts, ZIP/GZIP/Zstandard archives, PDF, WebAssembly, and `application/grpc`,
  which negotiates its own encoding.

Compressed responses include `Vary: accept-encoding`, appended to any existing `Vary`
value. This prevents caches from serving a compressed response to a client that does not
accept that encoding. If a client sets `q=0` for both supported encodings, Volucer sends
the uncompressed response rather than returning 406.

Sites can override these settings. A site's `encodings` list replaces the server-level
list rather than extending it:

```toml
[sites.api.compression]
enabled = true
encodings = ["zstd"]
```
