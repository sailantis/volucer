![Volucer](docs/images/volucer-logo-text.svg)

<h3 align="center">A cross-platform application server for PHP, Python, Ruby and more</h3>

<p align="center">
Run persistent worker applications with Volucer's PHP SDK, serve FastCGI applications, or route HTTP traffic to an existing server.
</p>

---

**Volucer** is a single binary that runs and serves applications on Linux, macOS, Windows and Docker. It provides the HTTP listener, host- and path-based routing, static-file serving, TLS with automatic ACME certificates, process supervision, and — built with the `http3` feature, which every published release is — HTTP/3 over QUIC alongside HTTP/1.1 and HTTP/2.

Use a worker SDK to keep a PHP application running between requests. For applications that use FastCGI, Volucer can connect to an existing server such as `php-fpm` or start and supervise a compatible backend such as `php-cgi`, `gunicorn`, or a Rack server. It can also route requests to an HTTP server written in another language, such as Go or Node.js.

## How requests are handled

Volucer supports seven backend kinds across three execution models. All use the same listener
and dispatcher, and you can select a different backend for each route in `volucer.toml`.

| Model         | Backend kinds                           | Application lifetime               | Request state                              | Use it for                                                                 |
| ------------- | --------------------------------------- | ---------------------------------- | ------------------------------------------ | -------------------------------------------------------------------------- |
| **Worker**    | `worker`, `attach`                      | Starts once and stays resident     | The application resets its request state   | Persistent PHP, Python, or Ruby apps, or any custom worker                 |
| **FastCGI / HTTP** | `external`, `spawn_cgi`, `upstream` | Managed by the backend or origin   | Reset by the backend / origin              | Existing FastCGI apps, HTTP origins (incl. pools with passive health checks) |
| **Embedded**  | `embedded_language`, `embedded_prefork` | The interpreter is in this process | Reset by the interpreter, per request      | One fewer process and socket, using `volucer-php-plugin`         |

Volucer `0.10.0` also includes a built-in HTTP response cache (`memory`, `disk`, and `redis`,
with shared memory/disk pools for `embedded_prefork`), access control (`basic_auth`,
`forward_auth`, `path_access` with `satisfy = "any"`), inbound and upstream mutual TLS, ACME
DNS-01 / wildcard certificates / EAB / custom directories, PROXY protocol v1 and v2, client
timeouts and per-IP connection limits, per-site access logs with custom formats, configurable
`index_files`, opt-in styled HTML and JSON directory listings, custom MIME types, response
headers, and `well_known = true` for `/.well-known/`.

**Embedded mode removes the transport hop entirely.** A native module is loaded into the
Volucer process at startup and a request is handed to it through a versioned C ABI, so there
is no socket, no pipe and no frame. Measured on a dedicated 12-core host with the load
generator on a separate machine, it now **matches or beats the hop it removes**: 29,418 rps at
c=32 against 25,656 through `upstream` to the same origin, and 32,655 against 32,954 at c=128.
That is the third measurement, and it is the one that is right. The first two said the
opposite, because this backend's dispatch path had no arm in `request_relayed_async` and fell
through to the blocking one, so every request parked a runtime thread for its whole duration.
Isolating the fix, with all three rounds agreeing: **+32% at c=32, +44% at c=128, p50 down
32%**. The module itself was never the problem — called directly from C it does **256,045 rps
at 3.91 µs per request**. What embedded mode buys is one fewer process and one fewer socket,
at the cost of crash isolation — a native extension that segfaults takes the listener with
it, exactly as it would with `mod_php` — and one interpreter version per process, which is a
process-level constraint rather than a packaging one. The 245,013 rps often quoted beside
this feature is ePHPm's *worker*-mode number with no front-end in front of it. This backend
has that worker mode too: `mode = "worker"` boots an entrypoint once per lane and beats
`per_request` by 2.8x-3.5x, reaching 0.87x-1.10x of ePHPm's worker where `per_request` is
0.69x-0.75x. See
[`embedded_language`](docs/02-BACKENDS.md#embedded_language) for the full table, the
measurement method, and the shape that exposed the bug.

**`embedded_prefork` is the same shape with an NTS engine and a process per worker.** A PHP-free
supervisor binds the listeners, a manager starts the NTS interpreter once and forks `processes`
workers, and each worker serves HTTP through that inherited interpreter with no transport hop —
the Swoole-BASE layout. It trades a small amount of startup complexity for what `embedded_language`
cannot give: a crashed extension takes one worker (replaced by the manager) rather than the
listener, and the engine is the non-thread-safe build that distribution PHP ships extensions for.
See [`embedded_prefork`](docs/02-BACKENDS.md#embedded_prefork).

**Worker mode is language-agnostic.** Volucer starts a command, completes a protocol
handshake, and keeps the process available for requests. The command can be
`php worker.php`, `python worker.py`, `bundle exec worker.rb`, or any other long-running
program that implements the worker protocol.

**FastCGI works with more than PHP.** Volucer can connect to an existing FastCGI pool with
the `external` backend, or start and supervise a FastCGI server with `spawn_cgi`. This
works with `php-fpm`, `php-cgi`, and other FastCGI-compatible servers, including WSGI,
Rack, and Go applications:

```toml
[backends.py]
kind = "spawn_cgi"
command = "gunicorn myapp.wsgi --threads {concurrency} --bind {address}"
workers = 4        # four slots: the command is started four times, four addresses
concurrency = 4    # requests one slot answers at once, i.e. Gunicorn's --threads above
```

The `command` runs once per slot with a different `{address}`, so a concurrency flag inside it
describes **one** address. `workers × concurrency` is what the host runs. `{concurrency}` is
substituted with that number, so the flag and the key cannot drift.

An attached worker and a preforked `php-cgi` pool can share memory pages. In
benchmarks, this reduced proportional set size (PSS) by 4.5x at 16 PHP processes and
9.5x at 64, compared with one process per slot. See the [benchmark results](docs/12-BENCHMARKS.md)
for the method and measurements.

## Install

### Linux and macOS

```sh
curl -fsSL https://github.com/sailantis/volucer/releases/latest/download/install.sh | sh
```

The installer places the binary in `~/.local/bin` and adds that directory to your `PATH`
if needed. It updates the startup file for your shell (`~/.bashrc`, `~/.profile`,
`~/.zshrc`, or `~/.config/fish/config.fish`) and prints the exact change it made. Set
`VOLUCER_MODIFY_PATH=0` to install without editing a shell startup file.

### Windows

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://github.com/sailantis/volucer/releases/latest/download/install.ps1 | iex"
```

The installer places the binary in `%LOCALAPPDATA%\volucer\bin` and adds it to your user
`PATH`. Open a new shell for the change to take effect. Pass `-ModifyPath 0` (or set
`VOLUCER_MODIFY_PATH=0`) to leave `PATH` unchanged.

### Package repository (Linux)

Signed packages for Volucer, its PHP plugin (`volucer-php-plugin` `0.1.0`, NTS and ZTS), and
the matching PHP stack are published at `https://repo.volucer.dev/<family>/<release>/` for
Ubuntu, Debian, Fedora, openSUSE, SLES 16, EL 9, and Alpine (`amd64` and `arm64`). See
[From the package repository](docs/00-GETTING-STARTED.md#from-the-package-repository) for APT,
DNF, zypper, and APK setup instructions.

### In a container

Each release publishes `linux/amd64` and `linux/arm64` images to GitHub Container
Registry:

```sh
docker pull ghcr.io/sailantis/volucer:latest          # musl, scratch-based
docker pull ghcr.io/sailantis/volucer:latest-glibc    # Debian-based, glibc
```

The default image uses musl and is based on `scratch`; the Debian-based glibc image uses the `-glibc` suffix. For reproducible deployments, pin a version tag such as `0.10.0` instead of using `latest`.

To build either image from a checkout, use `packaging/docker/Dockerfile`:

```sh
docker build -f packaging/docker/Dockerfile --target musl -t volucer .
```

The Docker `HEALTHCHECK` runs `volucer health` and reads its probe address from
`[status]`. This works in the `scratch` image, which does not include a shell or `curl`.
See [Docker operations](docs/11-OPERATIONS.md#docker) for `docker run`, Compose, and guidance on choosing `/health` or `/ready`.

Those images do not include PHP, so the `worker` configuration does not run as written.
[Adding PHP to the image](docs/11-OPERATIONS.md#adding-php-to-the-image) shows how to build on
Ubuntu — roughly a third of the size of the same thing on the official `php` image, and with
`pcntl` already compiled in for the `attach` backend.

Two complete recipes are in the repository, built and verified by CI on every pull request:

```sh
docker build -f examples/docker/Dockerfile.ubuntu -t app .   # 294 MB
docker build -f examples/docker/Dockerfile.alpine -t app .   #  98 MB, musl
```

`examples/docker/verify.sh <image>` is what checks them: it starts the container, waits for the
health check, and serves a request.

### Build from source

```sh
cargo install --path crates/volucer
```

You can also download a prebuilt archive from the
[releases page](https://github.com/sailantis/volucer/releases).

Create a `volucer.toml` to configure the listener, document root, and worker — or
`.volucer.toml`, which the static layer answers `404` for, so it can live inside the document
root. `VOLUCER_CONFIG` names the file when you would rather not pass `--config`:

```toml
[server]
http = "0.0.0.0:8080"
document_root = "public"
front_controller = "index.php"
default_backend = "app"

[backends.app]
kind = "worker"
command = "php worker.php"
workers = 8
```

```sh
volucer check      # validate the configuration before you start
volucer serve
```

Before serving requests, run `volucer check` to validate the configuration. It reports
the configured listeners and backends, discovered PHP binaries, and any configuration
warnings.

You can provide the same configuration on the command line instead of using a file. This
is useful for a container `CMD` or systemd `ExecStart`. Use `-o` with any
dot-notated configuration key; `--listen` is shorthand for `server.http`:

```sh
volucer serve --listen 0.0.0.0:8080 \
    -o server.document_root=public \
    -o server.front_controller=index.php \
    -o backends.app.kind=worker \
    -o backends.app.command="php worker.php" \
    -o backends.app.workers=8
```

Unknown keys are rejected, and values use TOML literal syntax. Command-line configuration
uses the same validation and defaults as a configuration file, with two exceptions: arrays
of tables and maps can only be set in a file. The
[configuration guide](docs/01-CONFIGURATION.md#the-command-line-as-a-source) also explains
how relative paths are resolved when no file is present.

[**Getting started →**](docs/00-GETTING-STARTED.md)

## Documentation

The [documentation guide](docs/README.md) links to the full reference. Start with
[Getting Started](docs/00-GETTING-STARTED.md), or browse the topics below:

- [Backends](docs/02-BACKENDS.md) — the seven backend types and when to use them
- [Configuration](docs/01-CONFIGURATION.md) — every key, with its default
- [Routing and Sites](docs/03-ROUTING-AND-SITES.md) — many applications, one process
- [Static Files](docs/04-STATIC-FILES.md) — serve files from the document root
- [TLS and ACME](docs/05-TLS-AND-ACME.md) — configure TLS and automatic certificates
- [Access Control](docs/16-ACCESS-CONTROL.md) — a password or an address range in front of a site or some of its paths
- [The HTTP cache](docs/15-HTTP-CACHE.md) — store cacheable responses in memory, per site and per pool
- [Observability](docs/06-OBSERVABILITY.md) — access logs, metrics, tracing, rate limiting
- [Worker Applications](docs/07-WORKER-APPLICATIONS.md) — write a resident worker
- [Services](docs/08-SERVICES.md) — key-value, locks, queues and gRPC from inside a request
- [Worker Protocol](docs/09-WORKER-PROTOCOL.md) — the wire protocol, for other languages
- [SDKs and Frameworks](docs/10-SDKS-AND-FRAMEWORKS.md) — the PHP, Python and Ruby SDKs
- [Operations](docs/11-OPERATIONS.md) — reloads, containers, systemd, release process
- [Benchmarks](docs/12-BENCHMARKS.md) — measured, with the method and the raw rows

## Worker SDKs

The worker protocol is language-independent. Use one of the SDKs below, or implement the
[protocol](docs/worker-protocol.md) for another language.

| Language | Package                                                                           | Install                                     |
| -------- | --------------------------------------------------------------------------------- | ------------------------------------------- |
| PHP      | [`sailantis/volucer-php-sdk`](https://github.com/sailantis/volucer-php-sdk)       | `composer require sailantis/volucer-worker` |
| Python   | [`sailantis/volucer-python-sdk`](https://github.com/sailantis/volucer-python-sdk) | `pip install volucer-worker`                |
| Ruby     | [`sailantis/volucer-ruby-sdk`](https://github.com/sailantis/volucer-ruby-sdk)     | `gem install volucer-worker`                |

These SDKs provide the worker transport, not an application framework: they do not impose
a router, dependency-injection container, or middleware pipeline. Connect your application
to the worker channel with a small adapter; WSGI and Rack applications can use the
provided handlers directly.

### PHP

```php
<?php
require __DIR__ . '/vendor/autoload.php';

use Volucer\Request;
use Volucer\Response;
use Volucer\Worker;

Worker::connect()->run(function (Request $request): Response {
    return Response::text('hello ' . $request->uri);
});
```

### Python

```python
from volucer_worker import Worker, wsgi
from myapp import application

Worker.connect().run(wsgi.call(application))
```

Requires Python 3.10 or newer. The SDK uses only the standard library, so the worker
protocol does not add runtime dependencies to your application.

### Ruby

```ruby
require 'volucer'
require 'my_app'

Volucer::Worker.connect.run(&Volucer::Rack.handler(MyApp.new))
```

Requires Ruby 3.1 or newer and has no runtime dependencies beyond the standard library.

Each SDK's `connect()` method uses `VOLUCER_WORKER_SOCKET` when set and otherwise connects
over standard input and output. Use it in a worker entry point. The `create()` method
accepts explicit streams for cases where your application manages the connection itself,
including the `attach` backend.

For Django, Flask, or Rails, the `upstream` backend is often simpler: it can supervise
Gunicorn or Puma over HTTP without a Volucer SDK. The `spawn_cgi` backend can likewise run
a FastCGI server such as `flup` or a Rack adapter. Choose a worker SDK when you want the
worker channel and its built-in `kv`, `lock`, `jobs`, and `metrics` services, worker
recycling based on memory use, or to avoid HTTP framing between Volucer and the application.

Framework bridges build on the PHP SDK — see [SDKs and Frameworks](docs/10-SDKS-AND-FRAMEWORKS.md).

## Contributing

See the [documentation](docs/README.md) for design and implementation details.

```sh
cargo test            # unit and integration tests, including live php-cgi
cargo build --release
```

### What the suites need beyond Rust

Integration tests that spawn PHP processes require `php` **and** `php-cgi` on `PATH` — they are
separate packages on most systems, so `brew install php` is not enough for the second. The worker
suites additionally need the [PHP worker SDK](https://github.com/sailantis/volucer-php-sdk) checked
out; `VOLUCER_SDK_DIR` names it, and without the variable a sibling `volucer-php-sdk` directory is
assumed.

None of that is required to build or to run the rest of the suite. What *is* required is being
honest about which suites ran:

```sh
VOLUCER_E2E=1 VOLUCER_SDK_DIR=/path/to/volucer-php-sdk cargo test --workspace
```

`VOLUCER_E2E=1` turns a skip into a failure, and it exists because libtest prints the same
`ok` for a test that passed and a test that quietly decided not to run. On a machine that is
*supposed* to have PHP, "48 passed" must not be able to mean "48 skips". The gate itself lives in
`crates/volucer-testkit` — one function every suite calls, rather than each suite deciding for
itself, which is a distinction that earned its keep: three suites used to skip without consulting
the variable at all.

Contention is exempt on purpose. "No free port" is a race the suite lost today, not a capability
the machine lacks, so it prints and continues even under `VOLUCER_E2E=1`; making it fatal would
turn an occasional rerun into a red build naming the wrong cause. `volucer_testkit` spells that
distinction `skip` versus `skip_transient`.

### When the SDK and the server disagree

The worker suites reach the SDK's `example/worker.php` over the wire and assert on the bytes that
come back, which means the two repositories have to agree on the routes it serves. They do not fail
to agree very often, but when they do the symptom is misleading: an unknown route answers with the
worker's default page, so a route the checkout has never heard of looks like a server that dropped a
stream. `/stream`, `/stream-boom` and `/upload` each arrived in an SDK commit, so a `volucer` commit
that pairs with one of them passes against a developer's checkout and fails in CI, where
`actions/checkout` fetches the SDK's *default branch* rather than the local one.

`volucer_testkit::require_example_routes(&["/stream"])` is the guard. A test names the routes it is
about to drive, and a checkout that does not mention one **panics naming the path**, instead of
failing later on an assertion about relaying. It is a panic rather than a skip because the machine
has everything it needs — the fix is a commit in one repository or the other, not an install
— and a skip would let CI stay green on a suite that cannot pass.

```sh
git -C /path/to/volucer-php-sdk log --oneline -3   # is this checkout the one CI will use?
```

### Live tests

Everything above is hermetic: it talks to fixtures on `127.0.0.1` and needs no network.
`crates/volucer/tests/live.rs` is the exception — it runs the real binary against **real
websites** to prove the four things a fixture cannot: a genuine public certificate chain
accepted by `webpki-roots`, ALPN negotiating HTTP/2 to the *upstream*, real response
shapes, and a virtual host selecting the backend that reaches a real origin. It is opt-in,
because a suite that depends on a third party's server must not make a pull request red for
that party's outage:

```sh
VOLUCER_LIVE=1 cargo test -p volucer --test live
```

`VOLUCER_LIVE=1` also turns a skip into a failure, so a run that could not reach the network
cannot report success. Each origin can be replaced with one of your own through
`VOLUCER_LIVE_<NAME>_ORIGIN` — `VOLUCER_LIVE_H2_ORIGIN`, `VOLUCER_LIVE_ECHO_ORIGIN` and so on,
which is what a release check against an internal deployment wants. The same suite runs daily
in [`.github/workflows/live.yml`](.github/workflows/live.yml), and a push does not run it.

Writing the virtual-host test turned up a divergence worth knowing before putting an `https:`
origin behind a site: over an **HTTP/2** upstream hop the origin receives its own authority as
`Host` (e.g. `httpbin.org:443`) rather than the client's, because an h2 request carries its
identity in `:authority` and that is built from the origin. An HTTP/1.1 hop forwards the
client's `Host` verbatim. The test asserts the HTTP/1.1 behaviour; the three cases — HTTP/1.1,
h2 without the key, h2 with it — are measured in
`crates/volucer-upstream/tests/host_on_the_wire.rs`, and
[`docs/02-BACKENDS.md`](docs/02-BACKENDS.md) documents `preserve_host = true`, which is what an
h2 origin that selects a virtual host by name needs.

The h2 behaviour is opt-in rather than the default because the two deployments want opposite
answers: an origin that validates its own name answers a foreign one with `421 Misdirected
Request`. See the backend docs for when to set it.

`cargo fmt --all --check` is a CI job, so a commit that is not formatted is a red run. Turn the
hook on once per clone and it is refused before it is made:

```sh
git config core.hooksPath .githooks
```

It checks the staged content, so it catches a formatted file that was never `git add`ed — the
commit that would otherwise pass locally and fail in CI. Run `cargo fmt --all` (twice: rustfmt is
not always idempotent in one pass) to fix what it reports, or `git commit --no-verify` to bypass it.

Formatting is not the only thing that only fails in CI. `cargo fmt` reads a file's text, but
`clippy` and `cargo check` read its *cfg expansion*, and this project supports two platforms with
different ones: a parameter whose only reader sits inside `#[cfg(windows)]`, or a file that begins
`#![cfg(unix)]`, compiles to nothing on macOS and Windows. Both of the last two red runs were that
shape — a file that was simply not compiled on the machine checking it. So the CI commands can be
run locally against Linux, in a container of the same toolchain:

```sh
scripts/check-linux.sh              # clippy + check, as the clippy and msrv jobs run them
scripts/check-linux.sh --fmt        # also cargo fmt --all --check
scripts/check-linux.sh --features   # also the http3 and amqp passes
```

It needs Docker, and it puts `target/` in a named volume so Linux artifacts never mix with a host
build. Prefer it to pushing a branch to find out.

`rust-toolchain.toml` pins the channel so that the hook and the CI job are formatting with the
same rustfmt. Without it both ran whatever rustup default they found, which is how a commit can
pass every check locally and still go red. The pin is a minor version (`1.99`), so a patch release
is picked up; it is not the minimum supported compiler, which is `rust-version` in `Cargo.toml` and
is verified by the `msrv` job against an explicit `+1.88.0`. Note that a pin named `1.99` is a
separate rustup toolchain from `stable` even when both are the same version, so the first build
here may install a second copy.

## License

MIT — see [LICENSE](LICENSE).
