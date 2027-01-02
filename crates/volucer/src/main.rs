//! The `volucer` command line interface.

use runtime::{cache_settings, init_tracing, service_command, worker_grant};

use std::ffi::OsString;
use std::io::{IsTerminal, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// Hosting as a Windows service. Declared unconditionally so `service::is_service_process` — which
// the signal path consults to decide whether a console handler belongs — exists on every platform
// and answers `false` where there is no SCM.
//
// The module is chosen by a `path` rather than two `#[cfg]` blocks on the same `use`, because the
// two implementations are different *programs*, not one program with a flag: Windows registers a
// handler with the SCM, this platform has nothing to register with.
#[cfg_attr(windows, path = "service.rs")]
#[cfg_attr(not(windows), path = "service_stub.rs")]
mod service;

mod commands;
mod config_path;
mod process_metrics;
mod resolution;
mod runtime;

pub(crate) use process_metrics::ProcessMetrics;

use config_path::{
    apply_override, count_pair, implied_front_controller, invalid_override, resolve_config_path,
    string_pair, DEFAULT_CONFIG_NAMES,
};
use resolution::{
    absolute_document_root, resolve_document_root, resolve_error_pages, resolve_sendfile,
    split_pem_pair,
};

#[cfg(test)]
mod tests;

use clap::{Parser, Subcommand};

use volucer_core::config::{resolve_access_log_path, AccessLogFormat, Config, MinTlsVersion};
use volucer_core::php;
use volucer_core::sites::Sites;
use volucer_fcgi::cgi::Routing;
use volucer_http::{HttpLimits, RunningHttp, RunningStatus};
use volucer_server::{
    Consumers, Contention, Dispatcher, FastCgiListener, Limits, RpcListener, ServerError,
    WorkerPool,
};

/// The allocator every thread in this process gets.
///
/// glibc's was **16% of this server's front-end CPU** on the `attach` arm — `malloc`,
/// `_int_malloc`, `_int_free`, `cfree` and `malloc_consolidate` between them — because a
/// request there allocates a complete CGI environment and a copy of its body. Replacing it
/// is worth **+7.8% rps and 11 µs/request** (measured, rotated over three rounds; the
/// figures are in the workspace manifest).
///
/// Two things worth knowing about the measurement, because the first attempt at it was
/// wrong in a way that looked like a result:
///
/// - **The baseline has to be the same commit.** An early build compared a jemalloc binary
///   against one taken before the async worker hand-off, and concluded jemalloc was 12%
///   *slower*. It was measuring the hand-off, not the allocator.
/// - **`MALLOC_ARENA_MAX=2` is not the lever.** It measures 36k rps against 57k, which is
///   the arena contention this allocator removes rather than a tuning knob to reach for.
///
/// `#[global_allocator]` is per binary and this crate owns the only `main`, so this is the
/// one place it can go. The workspace's test binaries each declare a counting allocator of
/// their own and are unaffected.
///
/// Unix only, matching the dependency: Windows would need a C toolchain to build jemalloc
/// and the gain was measured on Linux, so that build keeps the system allocator.
#[cfg(unix)]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[derive(Parser, Debug)]
#[command(
    name = "volucer",
    version,
    about = "Cross-platform PHP application server: persistent workers and FastCGI",
    long_about = None
)]
struct Cli {
    /// Increase log verbosity (`-v`, `-vv`).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run the configured listeners and backends.
    #[command(group(
        clap::ArgGroup::new("backend")
            .multiple(false)
            .args(["php_cgi", "worker", "fcgi"])
    ))]
    Serve {
        /// Path to the configuration file.
        ///
        /// Without `-c`, `VOLUCER_CONFIG` names the file; without either, `volucer.toml` and then
        /// `.volucer.toml` are looked for in the working directory. **A missing default is not an
        /// error** — with no file at all the configuration comes from the command line alone, so at
        /// least one listener must be given with `--listen`, `--fastcgi` or `-o server.http=…`. A
        /// file named explicitly, by `-c` or by the variable, is a hard error when it cannot be
        /// read.
        ///
        /// The content is always TOML; the name and extension are not inspected.
        #[arg(short, long)]
        config: Option<PathBuf>,

        /// HTTP listener, e.g. `127.0.0.1:8080`.
        ///
        /// Shorthand for `-o server.http=<ADDR>`, and applied **before** every `-o` pair, so an
        /// explicit `-o server.http=…` wins over this flag rather than depending on argument order.
        #[arg(long, value_name = "ADDR")]
        listen: Option<String>,

        /// FastCGI listener, e.g. `127.0.0.1:9000` or `unix:/run/volucer.sock`.
        ///
        /// Shorthand for `-o server.fastcgi=<ADDR>`, with the same precedence rule as `--listen`.
        #[arg(long, value_name = "ADDR")]
        fastcgi: Option<String>,

        /// Set one configuration key, in `dot.notation=value` form. Repeatable.
        ///
        /// The value is read as a TOML literal, so `-o backends.app.workers=8` is a number and
        /// `-o server.http=127.0.0.1:8080` is the string it looks like. Quote it to force a
        /// string: `-o 'server.http="0.0.0.0:8080"'`. `${NAME}` and `${NAME:-default}` are
        /// expanded first, as in the file.
        ///
        /// An **array of tables** takes an index: `-o server.routes[0].backend=app` amends the
        /// first route, and `-o server.routes[2].path_prefix=/x` appends when the array holds two
        /// (a larger index is refused rather than padded). A key that itself contains a dot is
        /// quoted: `-o 'server.env."APP.NAME"=x'`.
        ///
        /// **A key that does not exist is an error**, exactly as a typo in `volucer.toml` is —
        /// the strictness is the feature. Applied in the order given, after `--listen` and
        /// `--fastcgi`, so a later pair wins over an earlier one.
        #[arg(short = 'o', long = "override", value_name = "KEY=VALUE")]
        overrides: Vec<String>,

        /// Document root that PHP scripts are resolved against.
        ///
        /// Overrides `server.document_root`; without either, `.`.
        #[arg(long, visible_alias = "root")]
        document_root: Option<PathBuf>,

        /// Front controller, relative to the document root.
        ///
        /// Overrides `server.front_controller`; without either, `index.php`.
        /// Set it empty to serve only actual files, matching nginx's
        /// `location ~ \.php$`.
        #[arg(long)]
        front_controller: Option<String>,

        /// Serve a `php-cgi` pool as the default backend.
        ///
        /// The quick-start flag: `volucer serve --root public --php-cgi` is a complete
        /// deployment, with no `volucer.toml` to write. It sets `backends.cgi.kind=spawn_cgi`,
        /// `backends.cgi.binary`, and points `server.default_backend` at it — three statements
        /// that this flag *makes* rather than infers, which is why nothing is detected without it.
        ///
        /// A bare `--php-cgi` uses `php-cgi`, resolved in the PHP search directories (`PATH`
        /// first), so the name works wherever `volucer check` finds a binary. Give a value to
        /// name one explicitly: `--php-cgi=C:/php-8.3.31/php-cgi.exe`.
        #[arg(
            long = "php-cgi",
            value_name = "PATH",
            num_args = 0..=1,
            default_missing_value = "php-cgi"
        )]
        php_cgi: Option<String>,

        /// Serve a resident worker as the default backend, e.g. `--worker "php worker.php"`.
        ///
        /// Sets `backends.app.kind=worker`, its `command`, and `server.default_backend`.
        /// `--workers` sizes the pool. The value is one command line, split without a shell —
        /// the same tokenizer `[backends.app].command` uses — so quote it as a whole.
        #[arg(long, value_name = "COMMAND")]
        worker: Option<String>,

        /// Serve any FastCGI server as the default backend, e.g.
        /// `--fcgi "python fcgi_app.py --bind {address}"`.
        ///
        /// The non-PHP sibling of `--php-cgi`: it sets `backends.app.kind=spawn_cgi` with a
        /// `command`, and `server.default_backend`. **`{address}` is required** — the pool owns
        /// the address of every slot, so a program that binds one of its own is never reached.
        ///
        /// It also sets `front_controller` to `""` when you have not, because a WSGI or Rack
        /// program is not `index.php`: without that, a path naming no file resolves to
        /// `index.php` and answers 404. Set `--front-controller` yourself to choose one.
        #[arg(long, value_name = "COMMAND")]
        fcgi: Option<String>,

        /// How many slots the `--php-cgi`, `--worker` or `--fcgi` backend starts.
        ///
        /// Shorthand for that backend's `workers`, and an error without one of those flags —
        /// there would be no backend of that name to size. Omitted, a slot is started per
        /// logical CPU, except for `--fcgi`, whose slots are `1` by default because the program
        /// decides its own concurrency through `concurrency`.
        #[arg(long, value_name = "N", requires = "backend")]
        workers: Option<u32>,

        /// How many requests one `--fcgi` slot may serve at once.
        ///
        /// Shorthand for `backends.app.concurrency`, and it means something different from
        /// `--workers`: `--workers` is how many slots, `--concurrency` is how many requests one
        /// slot answers at once. Since `--fcgi` runs its command once per slot with a distinct
        /// `{address}`, this is the app server's own worker count *for that one address* —
        /// `gunicorn --workers 4` in the command means `--concurrency 4`, and the pool then runs
        /// that command `--workers` times. Workers times threads if the server threads.
        ///
        /// Only meaningful with `--fcgi`, because a `worker` decides its own concurrency one
        /// request at a time and `php-cgi` expresses it as `children`; giving it to either is an
        /// error naming that.
        #[arg(long, value_name = "N", alias = "capacity")]
        concurrency: Option<u32>,

        /// Maximum concurrent client connections.
        ///
        /// Overrides `[server] max_connections`. Without either, 512. `0` means no ceiling.
        #[arg(long, value_name = "N")]
        max_connections: Option<usize>,
    },

    /// Hash a password for `[basic_auth]`'s `users` or `users_file`.
    ///
    /// Asks twice without echoing. Piped input is read as the password, up to the first line break.
    HashPassword {
        /// Write an argon2id hash rather than a bcrypt one. bcrypt reads only 72 bytes of a
        /// password, and `htpasswd` tools read bcrypt.
        #[arg(long)]
        argon2id: bool,
    },

    /// Validate the configuration and report what was found on this host.
    #[command(group(
        clap::ArgGroup::new("backend")
            .multiple(false)
            .args(["php_cgi", "worker", "fcgi"])
    ))]
    Check {
        /// Path to the configuration file. Optional, with the same resolution as `serve`:
        /// `VOLUCER_CONFIG`, then `volucer.toml`, then `.volucer.toml`.
        #[arg(short, long)]
        config: Option<PathBuf>,

        /// HTTP listener to check, overriding `server.http`. See `serve --listen`.
        #[arg(long, value_name = "ADDR")]
        listen: Option<String>,

        /// FastCGI listener to check, overriding `server.fastcgi`.
        #[arg(long, value_name = "ADDR")]
        fastcgi: Option<String>,

        /// Set one configuration key, in `dot.notation=value` form. Repeatable.
        ///
        /// The same keys, typing and expansion as `serve --override`, and the same refusal of an
        /// unknown one — which is what makes `check` a rehearsal of `serve` rather than a second
        /// opinion about the file.
        #[arg(short = 'o', long = "override", value_name = "KEY=VALUE")]
        overrides: Vec<String>,

        /// Document root to check, overriding `server.document_root`.
        #[arg(long, visible_alias = "root")]
        document_root: Option<PathBuf>,

        /// Check a `php-cgi` pool as the default backend.
        ///
        /// The same shorthand `serve` takes, so a one-line deployment can be rehearsed with
        /// `check` before it is started. A bare `--php-cgi` names `php-cgi`, resolved in the PHP
        /// search directories.
        #[arg(
            long = "php-cgi",
            value_name = "PATH",
            num_args = 0..=1,
            default_missing_value = "php-cgi"
        )]
        php_cgi: Option<String>,

        /// Check a resident worker as the default backend. See `serve --worker`.
        #[arg(long, value_name = "COMMAND")]
        worker: Option<String>,

        /// Check a generic FastCGI server as the default backend. See `serve --fcgi`.
        #[arg(long, value_name = "COMMAND")]
        fcgi: Option<String>,

        /// Front controller to check, overriding `server.front_controller`. See
        /// `serve --front-controller`.
        #[arg(long)]
        front_controller: Option<String>,

        /// How many slots the backend would start. See `serve --workers`.
        #[arg(long, value_name = "N", requires = "backend")]
        workers: Option<u32>,

        /// How many requests one `--fcgi` slot may serve at once. See `serve --concurrency`.
        #[arg(long, value_name = "N", alias = "capacity")]
        concurrency: Option<u32>,

        /// Extra directories to search for PHP binaries.
        #[arg(long = "php-dir")]
        php_dirs: Vec<PathBuf>,
    },

    /// Ask a running server whether it is healthy, or ready for traffic.
    ///
    /// A subcommand rather than a `curl` in a `HEALTHCHECK` line because the `scratch` image has
    /// no shell and no `curl` — a container health check that cannot execute is a check that
    /// silently never runs, and Docker reads "never ran" as "start-period never elapsed" rather
    /// than as an error. This also makes the probe work in a `distroless` deployment, and makes
    /// the check assert the two things this server distinguishes: `/health` asks whether the
    /// process is alive, `/ready` whether it should be sent traffic.
    Health {
        /// The URL to probe, e.g. `http://127.0.0.1:2114/health`.
        ///
        /// A full URL rather than an address, so the probe does not have to know which listener
        /// serves the route. Wins over `--config` and over `VOLUCER_HEALTH_URL`.
        #[arg(long, conflicts_with = "config")]
        url: Option<String>,

        /// Probe the listener this configuration file names.
        ///
        /// The address comes from `[status].listen`, which is the only one there is
        /// present, because the two share one listener. An unspecified host (`0.0.0.0`, `::`) is
        /// probed on loopback, which is what a container's own address means from inside it.
        ///
        /// Defaults to `VOLUCER_HEALTH_CONFIG`, then `VOLUCER_CONFIG`, then `volucer.toml` and
        /// `.volucer.toml` beside the working directory — so a `HEALTHCHECK` written for the
        /// documented `/etc/volucer/volucer.toml` keeps working when a deployment overrides `CMD`
        /// to point somewhere else, without the image having to guess. A file that cannot be read is
        /// a *failed* probe rather than a skipped one: a container with no configuration cannot
        /// serve, and reporting it healthy because the check could not read its file is the failure
        /// a health check exists to prevent.
        #[arg(long, conflicts_with = "url")]
        config: Option<PathBuf>,

        /// Probe `/ready` instead of `/health`.
        ///
        /// The two answer different questions, and a container is normally kept alive by `/health`
        /// and kept out of a load balancer by `/ready`. Use this one for the second.
        #[arg(long)]
        ready: bool,

        /// How long to wait for an answer, in milliseconds.
        ///
        /// Defaults lower than Docker's own 30 s health-check timeout: a probe that waits longer
        /// than the orchestrator does is a probe whose result is never read.
        #[arg(long, default_value_t = 2000)]
        timeout: u64,

        #[command(flatten)]
        status: StatusClientArgs,
    },

    /// Replace the processes that run your application's code, without dropping a request.
    ///
    /// `restart` is the rolling deploy; `list` reports the pools it acts on. See
    /// `volucer workers restart --help` and `volucer workers list --help`.
    Workers {
        #[command(subcommand)]
        action: WorkersAction,
    },

    /// Inspect a blue/green `upstream` pair and cut over between its two sides.
    ///
    /// **A client of the `[status]` routes, not a second implementation of them.** The server must
    /// have granted `upstream.read` (for `list`) or `upstream.switch` (for `switch`) in
    /// `[status] allow`; one that did not answers 404, the same answer an ungranted worker route
    /// gives. This exists so a deploy script needs no `curl`, no JSON and no address computed from a
    /// TOML file — the reason `workers restart` exists beside `POST /workers/restart`.
    ///
    /// ```text
    /// volucer upstream list              # both sides, which one is active, both pids
    /// volucer upstream switch            # every pair this deployment has
    /// volucer upstream switch app        # one backend, by name
    /// volucer upstream switch app       --json
    /// ```
    ///
    /// A `switch` moves traffic; it does not restart anything. For an `upstream` the successor is
    /// already running (or is started and probed first), and the retired side is stopped after the
    /// flip — see `docs/02-BACKENDS.md`.
    Upstream {
        #[command(subcommand)]
        action: UpstreamAction,

        /// The status listener to talk to, when it is not the one in `--config`.
        #[arg(long = "status-url", global = true)]
        status_url: Option<String>,

        /// Path to the configuration file, to find the status listener and its grants.
        #[arg(short, long, global = true)]
        config: Option<PathBuf>,

        /// Print the server's JSON rather than a summary.
        #[arg(long, global = true)]
        json: bool,

        /// How long to wait for the answer, in milliseconds.
        ///
        /// Longer than the health probe's default by an order of magnitude, because a `switch` boots
        /// a successor and waits for its readiness gate — up to the backend's own `ready_timeout`,
        /// which is thirty seconds unless the file says otherwise.
        #[arg(long, default_value_t = 45_000, global = true)]
        timeout: u64,

        #[command(flatten)]
        status: StatusClientArgs,
    },

    /// Inspect a blue/green `external` FastCGI pair and cut over between its two sides.
    ///
    /// The same two verbs as [`Command::Upstream`], with `external.read` / `external.switch` as the
    /// grants and `/external` as the route. **Nothing is restarted by a switch**, and for this kind
    /// nothing *can* be: volucer starts neither FastCGI server, so both pools keep running under
    /// systemd and a cut-over only changes which socket the next request is sent to.
    ///
    /// ```text
    /// volucer external list              # both sockets, which one is active
    /// volucer external switch            # every external pair this deployment has
    /// volucer external switch fpm        # one backend, by name
    /// ```
    ///
    /// The case this exists for is a **PHP version upgrade**: reloading a systemd unit keeps the same
    /// binary, so the new interpreter has to be a second pool on a second socket.
    External {
        #[command(subcommand)]
        action: UpstreamAction,

        /// The status listener to talk to, when it is not the one in `--config`.
        #[arg(long = "status-url", global = true)]
        status_url: Option<String>,

        /// Path to the configuration file, to find the status listener and its grants.
        #[arg(short, long, global = true)]
        config: Option<PathBuf>,

        /// Print the server's JSON rather than a summary.
        #[arg(long, global = true)]
        json: bool,

        /// How long to wait for the answer, in milliseconds.
        ///
        /// The same generous default as `upstream switch`, although a cut-over here cannot boot
        /// anything: a `reload` command run as part of a roll is what takes the time, and this verb
        /// does not run one.
        #[arg(long, default_value_t = 45_000, global = true)]
        timeout: u64,

        #[command(flatten)]
        status: StatusClientArgs,
    },

    /// Invalidate the HTTP cache: purge one URL, ban a selector, or clear every pool.
    ///
    /// **A client of the `[status]` routes, not a second implementation of them.** The routes are where the pools are,
    /// so the server must have granted `cache.purge` / `cache.ban` in `[status] allow`; one that did not answers 404,
    /// which is the same answer an ungranted worker route gives. This exists so a deploy script needs no `curl`, no
    /// JSON and no address computed from a TOML file — exactly why `workers restart` exists beside
    /// `POST /workers/restart`.
    ///
    /// ```text
    /// volucer cache purge https://example.test/products/7
    /// volucer cache purge /products/7 --soft      # mark stale, refresh on the next request
    /// volucer cache ban --tag product:7
    /// volucer cache ban --prefix /products/
    /// volucer cache clear --yes                   # empties every pool; --yes is required
    /// volucer cache show                          # pools, occupancy, invalidation generation
    /// ```
    Cache {
        #[command(subcommand)]
        action: commands::cache::CacheAction,

        /// The status listener to talk to, when it is not the one in `--config`.
        #[arg(long = "status-url", global = true)]
        status_url: Option<String>,

        /// Path to the configuration file, to find the status listener and its grants.
        #[arg(short, long, global = true)]
        config: Option<PathBuf>,

        /// Print the server's JSON rather than a summary.
        #[arg(long, global = true)]
        json: bool,

        /// How long to wait for the answer, in milliseconds.
        #[arg(long, default_value_t = 5_000, global = true)]
        timeout: u64,

        #[command(flatten)]
        status: StatusClientArgs,
    },

    /// Install, control and run volucer as a Windows service.
    ///
    /// Windows has no signals and no `systemd`, so a Windows deployment is hosted by the Service
    /// Control Manager instead. This is the Windows answer to `systemctl` plus `kill -USR2`, and it
    /// exists on Windows only — on other platforms the subcommand says so rather than pretending.
    ///
    /// `run` is what the SCM itself executes; `install` registers the binary; `control` sends one of
    /// volucer's three verbs to a running service:
    ///
    /// ```text
    /// volucer service install -c C:\volucer\volucer.toml
    /// sc start volucer
    /// volucer service control volucer roll      # deploy: replace every idle worker
    /// volucer service control volucer reload    # re-read the file, reopen the access log
    /// volucer service control volucer stop      # drain, then STOPPED
    /// ```
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },

    /// Install, verify or checksum a language plugin package.
    ///
    /// A package is a directory holding `plugin.toml`, the module it describes and a `SUMS` file
    /// over the lot. These verbs are the packaging and deployment side of that contract, and they
    /// live here because the manifest, the digests and the directory layout are promises the host
    /// enforces — one definition rather than one per plugin repository.
    ///
    /// ```text
    /// volucer plugin sums    out/php-8.5.13                          # write SUMS
    /// volucer plugin verify  out/php-8.5.13                          # check before shipping
    /// volucer plugin install out/php-8.5.13 /opt/volucer/plugins    # verify, then move in
    /// ```
    Plugin {
        #[command(subcommand)]
        action: commands::plugin::PluginAction,
    },

    /// Print the version, the PHP floor, and the protocols this build speaks.
    Version,
}

/// What `volucer service` can be asked to do.
///
/// One verb per thing the SCM makes possible, plus the entry point it calls. `run` is deliberately
/// public rather than hidden: an operator debugging a service will want to see it fail in a console,
/// and it prints the guidance for `sc start` when it is not being started by the SCM.
#[derive(Subcommand, Debug)]
pub(crate) enum ServiceAction {
    /// Run as a service. This is what the SCM executes; a human wants `volucer serve`.
    Run {
        /// The service name, when it was installed under a name other than `volucer`.
        ///
        /// The SCM matches the registered handler to this name, so a mismatch means every control is
        /// refused. `service install --name` writes it into `binPath=` for you.
        #[arg(long, default_value = service::DEFAULT_SERVICE_NAME)]
        name: String,

        /// Path to the configuration file.
        ///
        /// Defaults to `volucer.toml` beside the working directory, which for a service is
        /// `C:\Windows\System32` — so `service install` always writes this argument explicitly.
        #[arg(short, long)]
        config: Option<PathBuf>,
    },

    /// Register this binary with the SCM as a service.
    Install {
        /// The service name to register. Defaults to `volucer`.
        #[arg(long, default_value = service::DEFAULT_SERVICE_NAME)]
        name: String,

        /// The configuration the service should serve.
        ///
        /// Made absolute before it is given to the SCM, because a service's working directory is
        /// `C:\Windows\System32` — a relative path there names a file that does not exist.
        #[arg(short, long)]
        config: Option<PathBuf>,

        /// Start the service when the machine boots. `--no-auto-start` leaves it to `sc start`.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        auto_start: bool,

        /// Run the service as the account that installed it rather than as `LocalSystem`.
        ///
        /// `LocalSystem` has no `PATH` to the PHP binary, no per-user OPcache directory, and read
        /// access to nothing outside the machine's default ACLs — so a deployment whose application
        /// lives under a user profile needs this.
        ///
        /// **This does not avoid elevation.** Creating any service write to the SCM's database,
        /// which requires an administrator's token whatever account the service will later run as.
        #[arg(long)]
        user: bool,
    },

    /// Stop the service and delete its registration.
    Uninstall {
        /// The service name to remove. Defaults to `volucer`.
        #[arg(long, default_value = service::DEFAULT_SERVICE_NAME)]
        name: String,
    },

    /// Send one of volucer's verbs to a running service.
    ///
    /// The Windows answer to `kill -HUP` and `kill -USR2`. `roll` is the deploy: it replaces every
    /// worker that is not serving a request, and repeats are safe, so a deploy script can loop until
    /// it reports no busy slots.
    ///
    /// **The verb comes first in the usage line**, because `--name` is an option with a value: written
    /// as `service control --name volucer roll`, clap takes `roll` as the name and then reports the
    /// verb missing, which reads as "this verb does not exist". `service control roll --name volucer`
    /// is unambiguous, and it is what the help shows.
    Control {
        /// The service name to control. Defaults to `volucer`.
        ///
        /// `require_equals` so `--name volucer roll` cannot be misread: with an equals sign the
        /// option cannot swallow the positional, and the ambiguity is a parse error instead of a
        /// confusing "unexpected argument".
        #[arg(long, default_value = service::DEFAULT_SERVICE_NAME, require_equals = true)]
        name: String,

        /// Which verb: `stop`, `reload` or `roll`.
        #[arg(value_enum)]
        verb: ServiceVerb,
    },
}

/// The words an operator types for a cache invalidation attached to a roll.
///
/// A separate `ValueEnum` for the reason [`ServiceVerb`] is separate from `Verb`: the CLI vocabulary is
/// written for a person, and it is **one word shorter** than the configuration's — `none` is not a value here,
/// because passing the flag at all is a request to invalidate. The configuration's spelling is the same for the
/// two that matter, so an operator who read `on_roll` in the file is not surprised by the flag.
/// Credentials and trust for a `[status]` listener that asks for them.
///
/// Flattened into every command that talks to the status listener, so the flags read the same on
/// `health`, `workers`, `upstream`, `external` and `cache`. `VOLUCER_STATUS_USER` and
/// `VOLUCER_STATUS_PASSWORD` are read when the flags are absent, the way `VOLUCER_HEALTH_URL` works
/// for the address.
#[derive(clap::Args, Debug, Clone, Default)]
pub(crate) struct StatusClientArgs {
    /// User name for a `[status]` listener protected by `[status.basic_auth]`.
    #[arg(long, global = true)]
    pub(crate) user: Option<String>,

    /// Password for `[status.basic_auth]`. `VOLUCER_STATUS_PASSWORD` is read when absent.
    #[arg(long, global = true)]
    pub(crate) password: Option<String>,

    /// PEM certificate or CA bundle to verify an `https://` status listener.
    ///
    /// With `--config` this defaults to the certificate `[status.tls]` names; with `--url` it
    /// defaults to the public roots, which do not trust a self-signed status certificate.
    #[arg(long, value_name = "PEM", global = true)]
    pub(crate) ca: Option<PathBuf>,
}

impl StatusClientArgs {
    /// Resolve the flags and their environment fallbacks into the probe's own value.
    fn resolved(&self) -> crate::commands::workers::ProbeAuth {
        let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        crate::commands::workers::ProbeAuth {
            user: self.user.clone().or_else(|| env("VOLUCER_STATUS_USER")),
            password: self
                .password
                .clone()
                .or_else(|| env("VOLUCER_STATUS_PASSWORD")),
            ca: self.ca.clone(),
        }
    }
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PurgeCache {
    /// Mark every entry for revalidation — a warm cache stays warm, at one origin request per URL.
    Stale,
    /// Empty every pool — the most correct answer and the most expensive one.
    Clear,
}

impl PurgeCache {
    /// The configuration value this flag means, so the CLI and the file cannot disagree about a mode.
    pub(crate) fn into_mode(self) -> volucer_core::config::CacheOnRoll {
        match self {
            PurgeCache::Stale => volucer_core::config::CacheOnRoll::Stale,
            PurgeCache::Clear => volucer_core::config::CacheOnRoll::Clear,
        }
    }
}

/// The words an operator types for the three verbs.
///
/// A separate `ValueEnum` rather than reusing [`Verb`]: the CLI vocabulary is `roll` and `reload`
/// while the internal one is `Roll` and `Reload`, and the two are allowed to differ — the flag help
/// is written for a person, the enum for the code.
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServiceVerb {
    /// Finish in-flight requests, then exit.
    Stop,
    /// Re-read the configuration file and reopen the access log — the `SIGHUP` equivalent.
    Reload,
    /// Replace every worker that is not serving a request — the `SIGUSR2` equivalent, and the
    /// deploy step.
    Roll,
}

impl From<ServiceVerb> for Verb {
    fn from(verb: ServiceVerb) -> Self {
        match verb {
            ServiceVerb::Stop => Verb::Stop,
            ServiceVerb::Reload => Verb::Reload,
            ServiceVerb::Roll => Verb::Roll,
        }
    }
}

/// What `volucer workers` can be asked to do.
///
/// A nested subcommand rather than a flat `workers-restart`: the namespace is a noun with verbs —
/// `restart` replaces the processes, `list` reports them — and a flat spelling would have to invent a
/// new hyphenated name for each.
#[derive(Subcommand, Debug)]
enum WorkersAction {
    /// Replace every worker that is not serving a request.
    ///
    /// The rolling deploy: new PHP reaches the same addresses, the listener never closes, and a
    /// worker that *is* serving is left alone and reported. That makes this able to exit
    /// successfully having replaced only part of the pool — **sweep again to finish the roll**.
    ///
    /// This is not a configuration reload (that is `SIGHUP`) and not a restart of the server.
    /// Backends, their commands and their worker counts are unchanged: only the processes are new.
    ///
    /// Calls the `[status]` route rather than doing the sweep itself, so a worker's own
    /// `workers.restart` call, a `SIGUSR2` and this command are one code path with one idea of what
    /// an idle slot is. That route must be granted: `[status] allow = ["workers.restart"]`.
    Restart {
        /// Which backends or slots to replace. Omit for all of them.
        ///
        /// Each value is a backend name (`app`), one slot of a backend (`app.3`), every slot of a
        /// backend (`app.*`, the same as `app`), or a comma-separated list (`fpm,app`). The slot
        /// number is the pool-local one `GET /workers` prints — not the global index a
        /// `workers.reset` takes.
        ///
        /// A targeted roll is what makes an in-place deployment cheap: `volucer workers restart fpm`
        /// recycles exactly the pool whose code changed instead of restarting every application on
        /// the host, which is what keeps an otherwise-unrelated backend's OPcache warm.
        #[arg(value_name = "TARGET")]
        targets: Vec<String>,

        /// The URL of the status listener, e.g. `http://127.0.0.1:2114`.
        ///
        /// The base address; `/workers/restart` is appended. Wins over `--config`.
        #[arg(long, conflicts_with = "config")]
        url: Option<String>,

        /// Take the address from this configuration file's `[status] listen`.
        ///
        /// Defaults to `VOLUCER_STATUS_CONFIG`, then `VOLUCER_CONFIG`, then `volucer.toml` and
        /// `.volucer.toml` beside the working directory — the same resolution `health` uses, so one
        /// file answers both.
        #[arg(long, conflicts_with = "url")]
        config: Option<PathBuf>,

        /// Write the sweep's report to stdout instead of only its one-line summary.
        ///
        /// The report is the JSON the route answered with: per backend, which slots were replaced,
        /// which were busy, and which failed. A deploy script wants `complete` from it; a person
        /// wants the summary.
        #[arg(long)]
        json: bool,

        /// How long to wait for the sweep, in milliseconds.
        ///
        /// Longer than `health`'s default by design: one sweep may boot every worker in every pool,
        /// and each boot waits for the application's own handshake.
        #[arg(long, default_value_t = 120_000)]
        timeout: u64,

        /// Ask the roll to invalidate the cache it just made stale, once per backend it swept.
        ///
        /// **For the deployment that has no `on_roll` in its file**, and for the one-off deploy where a cache left
        /// warm is the wrong answer. It is an instruction to the *server*, not a purge this command performs: the
        /// pools live in the process that owns them, so this adds a query parameter and the server decides.
        ///
        /// `stale` is the default when the flag is given bare. It can only ever **strengthen** what
        /// `[server.cache.purge] on_roll` already says, never weaken it: `--purge-cache` beside a file set to
        /// `"none"` turns revalidation on, and `--purge-cache=clear` beside a file set to `"stale"` empties rather
        /// than marks — but `--purge-cache` cannot talk a file's `"clear"` down to `"stale"`.
        #[arg(long, value_name = "MODE", num_args = 0..=1, default_missing_value = "stale")]
        purge_cache: Option<PurgeCache>,

        #[command(flatten)]
        status: StatusClientArgs,
    },

    /// Show every worker in every pool: backend, pid, slot, address of the master, requests served.
    ///
    /// **The same document `GET /workers` answers**, printed rather than piped through `jq`, for the
    /// deployment that has the binary and not the tooling: a `scratch` or `distroless` image has no
    /// shell to run `curl` in and no `jq` to read the answer with — the same reason `volucer health`
    /// exists rather than a `curl` in a `HEALTHCHECK`.
    ///
    /// It is also how a **targeted** roll gets its numbers. `workers restart app.3` takes a
    /// *pool-local* slot, while `workers.reset` takes a *global* index; `--wide` prints both, so the
    /// index a reset wants is readable off the same table.
    ///
    /// The route must be granted: `[status] allow = ["workers.list"]`.
    List {
        /// The URL of the status listener, e.g. `http://127.0.0.1:2114`.
        ///
        /// The base address; `/workers` is appended. Wins over `--config`.
        #[arg(long, conflicts_with = "config")]
        url: Option<String>,

        /// Take the address from this configuration file's `[status] listen`.
        ///
        /// Defaults to `VOLUCER_STATUS_CONFIG`, then `VOLUCER_CONFIG`, then `volucer.toml` and
        /// `.volucer.toml` beside the working directory — the same resolution `health` and
        /// `workers restart` use, so one file answers all three.
        #[arg(long, conflicts_with = "url")]
        config: Option<PathBuf>,

        /// Write the list to stdout as the JSON the route answered with, instead of a table.
        ///
        /// For a dashboard, or for a pipeline that was going to pipe the table into `awk` anyway.
        #[arg(long)]
        json: bool,

        /// Print every column, including the global `index` a `workers.reset` takes.
        ///
        /// The two indexes are different numbers on a deployment with more than one backend, and the
        /// difference is exactly what a person resetting a worker gets wrong. The default table is
        /// narrow enough to fit a terminal; this one is for the moment you need the other number.
        #[arg(long)]
        wide: bool,

        /// How long to wait for an answer, in milliseconds.
        ///
        /// A list answers from memory and takes milliseconds; the default is the same order as
        /// `health`'s, because a *wedged* listener is the case this has to survive rather than a slow
        /// one.
        #[arg(long, default_value_t = 5_000)]
        timeout: u64,

        #[command(flatten)]
        status: StatusClientArgs,
    },
}

/// What `volucer upstream` can be asked to do.
///
/// A nested subcommand for the reason `WorkersAction` is one: the namespace is a noun with verbs.
/// Two verbs and no third — a "restart" is what `workers restart` already does, and adding one here
/// would be two spellings for a roll.
#[derive(Subcommand, Debug)]
enum UpstreamAction {
    /// Report every `upstream` backend: both sides, which one is active, and each side's process.
    ///
    /// Answers from the same state `POST /upstream/switch` moves, so a `list` before and after a
    /// switch is the whole record of what changed. Requires `[status] allow` to name
    /// `upstream.read`; a deployment that granted nothing answers 404.
    List,

    /// Cut the named backends over to the other side of their blue/green pair.
    ///
    /// **The runtime lever, and it does not touch the file.** `active` says which side a *restart*
    /// comes back on, so a switch is undone by the next `volucer serve` — which is deliberate: a
    /// deploy that changes `active` and restarts is a different operation from one that moves traffic
    /// in a running process, and only the second can be undone by restarting.
    ///
    /// Requires `[status] allow` to name `upstream.switch`.
    Switch {
        /// Which upstream backends to switch. Omit for every pair this deployment has.
        ///
        /// Each value is a backend name, and the names are checked against `--config` before anything
        /// is sent — so a typo is an error from this command rather than a request the server answers
        /// with "nothing matched".
        #[arg(value_name = "TARGET")]
        targets: Vec<String>,

        /// The URL of the status listener, e.g. `http://127.0.0.1:2114`.
        ///
        /// The base address; `/upstream/switch` is appended. Wins over `--config`.
        #[arg(long, conflicts_with = "config")]
        url: Option<String>,

        /// Take the address from this configuration file's `[status] listen`.
        ///
        /// Also accepted before the subcommand, where it is the group's own `--config`; spelled
        /// here as well because a flag written *after* the verb reads as that verb's, and an
        /// `unexpected argument` for `upstream switch -c …` is a usage error no script deserves.
        #[arg(short, long, conflicts_with = "url")]
        config: Option<PathBuf>,

        /// Write the report to stdout instead of only its one-line summary.
        #[arg(long)]
        json: bool,

        /// How long to wait for the cut-over, in milliseconds.
        ///
        /// A switch may boot the successor and wait for its readiness gate, so the default is the same
        /// order as a backend's `ready_timeout` rather than a list's.
        #[arg(long)]
        timeout: Option<u64>,
    },
}

/// Run one `<kind> list` / `<kind> switch`, for either pair kind.
///
/// Extracted rather than duplicated because the two `match` arms were identical except for the kind,
/// and the flag-precedence rules below are the sort of thing that must not be got right twice.
fn pair_command(
    kind: volucer_core::config::PairKind,
    action: UpstreamAction,
    status_url: Option<String>,
    config: Option<PathBuf>,
    json: bool,
    timeout: u64,
    auth: &commands::workers::ProbeAuth,
) -> Result<(), ServerError> {
    match action {
        UpstreamAction::List => commands::pairs::pair_list(
            kind,
            status_url.as_deref(),
            config.as_deref(),
            json,
            timeout,
            auth,
        )
        .map_err(|err| ServerError::Probe {
            reason: err.to_string(),
        }),
        UpstreamAction::Switch {
            targets,
            url,
            config: action_config,
            json: action_json,
            timeout: action_timeout,
        } => {
            // The global flags are the fallback and the subcommand's own win, because both are
            // spellings of one decision and a `--config` written after `switch` reads as the
            // subcommand's. Resolved here rather than in clap so the rule lives in one place — the
            // same one `--status-url` and `--config` follow on `cache`.
            let url = url.or(status_url);
            let config = action_config.or(config);
            // `or`, not `max`: a `--timeout` written on the subcommand is a bound the caller asked
            // for, and `max` would silently discard a value *lower* than the global default — so
            // `--timeout 500` could never shorten a wait that is exactly the case worth bounding.
            let timeout = action_timeout.unwrap_or(timeout);
            commands::pairs::pair_switch(
                kind,
                &targets,
                url.as_deref(),
                config.as_deref(),
                json || action_json,
                timeout,
                auth,
            )
            .map_err(|err| ServerError::Probe {
                reason: err.to_string(),
            })
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_tracing(cli.verbose);

    let result = match cli.command {
        Command::Serve {
            config,
            listen,
            fastcgi,
            overrides,
            document_root,
            front_controller,
            php_cgi,
            worker,
            fcgi,
            workers,
            concurrency,
            max_connections,
        } => {
            let backend = Backends::from_flags(php_cgi, worker, fcgi);
            Sizing::from_flags(&backend, workers, concurrency).and_then(|sizing| {
                // An explicit `--front-controller` wins over what `--fcgi` implies; both end up on
                // the one flag path, which is the only spelling the empty value has.
                let front_controller = front_controller
                    .or_else(|| implied_front_controller(&backend).map(str::to_string));
                commands::serve::serve(
                    &Source::resolve_with_backends(
                        config, listen, fastcgi, overrides, backend, sizing,
                    ),
                    document_root.as_deref(),
                    front_controller.as_deref(),
                    max_connections,
                )
            })
        }
        Command::Check {
            config,
            listen,
            fastcgi,
            overrides,
            document_root,
            front_controller,
            php_cgi,
            worker,
            fcgi,
            workers,
            concurrency,
            php_dirs,
        } => {
            let backend = Backends::from_flags(php_cgi, worker, fcgi);
            Sizing::from_flags(&backend, workers, concurrency).and_then(|sizing| {
                let front_controller = front_controller
                    .or_else(|| implied_front_controller(&backend).map(str::to_string));
                commands::check::check(
                    &Source::resolve_with_backends(
                        config, listen, fastcgi, overrides, backend, sizing,
                    ),
                    document_root.as_deref(),
                    front_controller.as_deref(),
                    &php_dirs,
                )
            })
        }
        Command::Health {
            url,
            config,
            ready,
            timeout,
            status,
        } => commands::workers::health(
            url.as_deref(),
            config.as_deref(),
            ready,
            timeout,
            &status.resolved(),
        )
        .map_err(|err| ServerError::Probe {
            reason: err.to_string(),
        }),
        Command::Workers { action } => match action {
            WorkersAction::Restart {
                targets,
                url,
                config,
                json,
                timeout,
                purge_cache,
                status,
            } => commands::workers::workers_restart(
                &targets,
                url.as_deref(),
                config.as_deref(),
                json,
                timeout,
                purge_cache,
                &status.resolved(),
            )
            .map_err(|err| ServerError::Probe {
                reason: err.to_string(),
            }),
            WorkersAction::List {
                url,
                config,
                json,
                wide,
                timeout,
                status,
            } => commands::workers::workers_list(
                url.as_deref(),
                config.as_deref(),
                json,
                wide,
                timeout,
                &status.resolved(),
            )
            .map_err(|err| ServerError::Probe {
                reason: err.to_string(),
            }),
        },
        Command::Upstream {
            action,
            status_url,
            config,
            json,
            timeout,
            status,
        } => pair_command(
            volucer_core::config::PairKind::Upstream,
            action,
            status_url,
            config,
            json,
            timeout,
            &status.resolved(),
        ),
        Command::External {
            action,
            status_url,
            config,
            json,
            timeout,
            status,
        } => pair_command(
            volucer_core::config::PairKind::External,
            action,
            status_url,
            config,
            json,
            timeout,
            &status.resolved(),
        ),
        Command::Cache {
            action,
            status_url,
            config,
            json,
            timeout,
            status,
        } => {
            let operation = match action {
                commands::cache::CacheAction::Purge { url, soft } => Ok((
                    commands::cache::CacheOperation::Purge,
                    Some(url),
                    None,
                    soft,
                    false,
                )),
                commands::cache::CacheAction::Ban { tag, prefix } => {
                    // One of the two is required, and clap cannot express "exactly one of these two options" while
                    // still naming the fix — so the message here is the one an operator reads.
                    match (tag, prefix) {
                        (Some(tag), None) => Ok((
                            commands::cache::CacheOperation::Ban,
                            Some(tag),
                            Some("tag".to_string()),
                            false,
                            false,
                        )),
                        (None, Some(prefix)) => Ok((
                            commands::cache::CacheOperation::Ban,
                            Some(prefix),
                            Some("url-prefix".to_string()),
                            false,
                            false,
                        )),
                        _ => Err(ServerError::Probe {
                            reason:
                                "a ban names one selector: --tag product:7 or --prefix /products/"
                                    .to_string(),
                        }),
                    }
                }
                commands::cache::CacheAction::Clear { yes } => Ok((
                    commands::cache::CacheOperation::Clear,
                    None,
                    None,
                    false,
                    yes,
                )),
                commands::cache::CacheAction::Show => Ok((
                    commands::cache::CacheOperation::Show,
                    None,
                    None,
                    false,
                    false,
                )),
            };
            let (operation, value, kind, soft, yes) = match operation {
                Ok(fields) => fields,
                Err(err) => return finish(Err(err)),
            };
            commands::cache::cache(commands::cache::CacheRequest {
                operation,
                value,
                kind,
                yes,
                soft,
                url: status_url,
                config,
                json,
                timeout,
                auth: status.resolved(),
            })
            .map_err(|err| ServerError::Probe {
                reason: err.to_string(),
            })
        }
        Command::Service { action } => service_command(action),

        Command::Plugin { action } => commands::plugin::plugin(action),

        Command::HashPassword { argon2id } => commands::hash_password::hash_password(argon2id),

        Command::Version => {
            version();
            Ok(())
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => finish(Err(err)),
    }
}

/// Turn a run's result into the process's exit code, reporting a failure once.
///
/// Extracted from `main` so an arm of the command match can report its own failure without returning from the middle of
/// the dispatch — which is what the cache `ban` arm needs when neither selector was given.
fn finish(result: Result<(), ServerError>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            // The subscriber is initialised by now, and `main` still holds the only `Err` a run can
            // produce. `error!` puts a fatal message where a log pipeline expects one; the chain is
            // written as a single event with the causes folded in, because a per-cause event would
            // be several lines pretending to be one error.
            let mut causes = String::new();
            let mut source = std::error::Error::source(&err);
            while let Some(cause) = source {
                causes.push_str(&format!("\n  caused by: {cause}"));
                source = cause.source();
            }
            tracing::error!("volucer: {err}{causes}");
            ExitCode::FAILURE
        }
    }
}

/// Build the process's observability handle from configuration.
///
/// **This is where "off by default" is decided, and it is the only place.** No `[server.access_log]`
/// table produces [`Observability::disabled`], which writes nothing and — because the front-end
/// checks [`Observability::is_enabled`] before building a record — does not allocate a request id's
/// hex form either. A deployment that has not asked for logging therefore pays one branch per
/// request, which is what makes the promise checkable rather than merely stated.
///
/// The path resolves against the config file's directory, the same rule `[server.tls]`'s
/// `certificate` follows. A warning about a missing directory is **not** emitted here: `AccessLog`
/// reports an unopenable file once at runtime, from the only place that knows whether the file could
/// actually be created, and a second weaker check here would be a warning that fires on a directory
/// that exists but is not writable — which teaches an operator to ignore it.
/// The exporter handle, kept alive by the caller for as long as the server serves.
///
/// Dropping it stops the thread and flushes the last batch, so it must **not** be dropped at the end
/// of a builder — which is exactly what returning it here rather than storing it in the
/// `Observability` prevents, since that would put an `Arc` cycle or a hidden lifetime in a type whose
/// whole job is identity.
pub struct Telemetry {
    exporter: Option<Arc<volucer_otlp::Exporter>>,
    metrics: Option<Arc<volucer_otlp::MetricsExporter>>,
    logs: Option<Arc<volucer_otlp::LogsExporter>>,
}

impl Telemetry {
    /// Whether spans are being exported.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.exporter.is_some()
    }

    /// The endpoint, for the startup line and the shutdown summary.
    #[must_use]
    pub fn endpoint(&self) -> Option<&str> {
        self.exporter.as_ref().map(|e| e.endpoint())
    }

    /// Whether metrics are being pushed to the collector.
    #[must_use]
    pub fn metrics_enabled(&self) -> bool {
        self.metrics.is_some()
    }

    /// What the trace exporter did, at shutdown.
    #[must_use]
    pub fn counts(&self) -> Option<volucer_otlp::ExportCounts> {
        self.exporter.as_ref().map(|e| e.counts())
    }

    /// What the metrics exporter did, at shutdown.
    #[must_use]
    pub fn metrics_counts(&self) -> Option<volucer_otlp::MetricsExportCounts> {
        self.metrics.as_ref().map(|e| e.counts())
    }

    /// Whether request records are being exported over OTLP.
    #[must_use]
    pub fn logs_enabled(&self) -> bool {
        self.logs.is_some()
    }

    /// What the log exporter did, at shutdown.
    #[must_use]
    pub fn logs_counts(&self) -> Option<volucer_otlp::ExportCounts> {
        self.logs.as_ref().map(|e| e.counts())
    }

    /// Stop the exporters and flush the last batch.
    ///
    /// Called at shutdown *before* the summary is printed, so the summary can report what the
    /// exporters did — the numbers are only final once the final flush has finished.
    pub fn stop(&self) {
        if let Some(exporter) = self.exporter.as_ref() {
            exporter.stop();
        }
        if let Some(metrics) = self.metrics.as_ref() {
            metrics.stop();
        }
        if let Some(logs) = self.logs.as_ref() {
            logs.stop();
        }
    }
}
/// Why a `health` probe failed, kept separate from [`volucer_core::Error`] because none of its
/// causes are configuration: the probe is a client, and the file it might otherwise complain about
/// is not one it reads.
#[derive(Debug, thiserror::Error)]
enum HealthError {
    #[error(
        "the configuration has no [status] table, so this server serves no \
         /health or /ready to probe; pass --url instead"
    )]
    NoProbeListener,

    #[error("{url} is not an http:// or https:// URL")]
    NotHttp { url: String },

    #[error("TLS to {address} failed: {reason}")]
    Tls { address: String, reason: String },

    #[error("{reason}")]
    Selector { reason: String },

    #[error("{url} does not say where to connect: expected http(s)://host:port/path")]
    NoAuthority { url: String },

    #[error("could not connect to {address}: {source}")]
    Connect {
        address: String,
        #[source]
        source: std::io::Error,
    },

    #[error("could not send the probe to {address}: {source}")]
    Write {
        address: String,
        #[source]
        source: std::io::Error,
    },

    #[error("could not read the answer from {address}: {source}")]
    Read {
        address: String,
        #[source]
        source: std::io::Error,
    },

    #[error("{address} did not answer within {timeout} ms")]
    Timeout { address: String, timeout: u64 },

    #[error(
        "{address} answered {status}: the probe failed. The body was: {body}{hint}",
        hint = crate::commands::workers::unauthorized_hint(*.status)
    )]
    Unhealthy {
        address: String,
        status: u16,
        body: String,
    },

    #[error("{address} answered something that is not HTTP/1.x: {head}")]
    NotHttpResponse { address: String, head: String },

    #[error(
        "{address} answered {status}: {body}{hint}\n  \
         a 404 here means the deployment has not granted the route — \
         [status] allow = [\"workers.restart\"] — or has no worker pool at all",
        hint = crate::commands::workers::unauthorized_hint(*.status)
    )]
    SweepRefused {
        address: String,
        status: u16,
        body: String,
    },

    #[error(
        "{address} answered {status}: {body}{hint}\n  \
         a 404 here means the deployment has not granted the route — \
         [status] allow = [\"workers.list\"] — which is a separate method from \
         `workers.restart`: a deployment that can roll its workers can still keep its pool private",
        hint = crate::commands::workers::unauthorized_hint(*.status)
    )]
    ListRefused {
        address: String,
        status: u16,
        body: String,
    },

    #[error(
        "{address} answered a body this command cannot read as a worker list ({reason}), so \
         nothing is reported. The body was: {body}\n  \
         `--json` prints what arrived, unread, which is the way to see it"
    )]
    ListUnreadable {
        address: String,
        reason: String,
        body: String,
    },

    #[error(
        "the server answered {status}: {body}{hint}",
        hint = crate::commands::workers::unauthorized_hint(*.status)
    )]
    Refused { status: u16, body: String },

    #[error(
        "the rolling restart was accepted but is not complete: {reason}{advice}",
        advice = crate::commands::workers::advice_for(.reason)
    )]
    Incomplete {
        /// What the report actually said, rather than an assumed cause.
        ///
        /// This used to be a fixed sentence claiming "at least one slot was serving a request",
        /// which was wrong whenever the incomplete report was a **failed** replacement instead of a
        /// busy slot. A sweep that could not boot the new code was telling the operator to sweep
        /// again, which cannot fix it — the same class of defect as `check` accepting a
        /// configuration `serve` refuses. The cause is now read from the report.
        reason: String,
    },

    #[error(
        "the pair side was not switched: {reason}\n  \
         the active side is still serving, so the deployment is intact — but it is the side that \
         was serving before, and the new one is not carrying traffic"
    )]
    SwitchRefused {
        /// What the report said, read from its own fields rather than assumed.
        ///
        /// A `409` from `POST /upstream/switch` means the cut-over did not happen: a backend that is
        /// not a pair, or a successor that did not answer. It is **not** a retryable `202` the way an
        /// incomplete sweep is — retrying boots a second successor against a side already known to be
        /// wrong — so it is an error the exit status carries.
        reason: String,
    },

    #[error(transparent)]
    Config(Box<volucer_core::Error>),
}

/// `version` prints what is running, and what that build can do.
///
/// The PHP floor is here because it is a build fact an operator has to be able
/// to check from a shell: a worker below it starts and then cannot be asked for
/// a per-request peak. See the README in `sailantis/volucer-php-sdk`.
fn version() {
    println!("volucer {}", env!("CARGO_PKG_VERSION"));
    println!("  front-ends:       HTTP/1.1, HTTP/2 (cleartext), FastCGI, TLS (rustls)");
    println!(
        "  worker protocol:  {}",
        volucer_server::WORKER_PROTOCOL_VERSION
    );
    println!(
        "  php floor:        {}",
        volucer_server::MINIMUM_PHP_VERSION
    );
    // Every `kind` value, in the order `BackendConfig` declares them. `attach` belongs here even
    // though it is the least-used: it is a shape the configuration accepts, and a capability list
    // that omits one is a list an operator cannot check a config against.
    //
    // `embedded_prefork` is Unix-only because it forks, and the configuration refuses it
    // elsewhere — so the banner must not claim it on a platform that cannot serve it.
    let prefork = if cfg!(unix) { ", embedded_prefork" } else { "" };
    println!(
        "  backends:         worker, attach, external fpm, spawn_cgi, upstream, embedded_language{prefork}"
    );
    // ACME is advertised only as *available*, because whether it is in use is a property of the
    // configuration rather than of the build — `volucer check` is where a deployment's own answer
    // is printed. Naming the challenges rather than just "ACME" matters: they are the ones this
    // build can perform, and an operator comparing against another server needs to know that.
    println!("  certificates:     ACME (RFC 8555), tls-alpn-01 and dns-01 challenges");
    // The access log and trace propagation are advertised as *available*, exactly as ACME is:
    // whether either is in use is a property of the configuration, and `check` is where a
    // deployment's own answer is printed. Saying "traceparent" by name matters because it is the
    // W3C header a client or an nginx in front would send, and an operator comparing against
    // another server needs to know which spelling this one reads.
    println!("  observability:    access log (combined, json or custom), W3C tracecontext");
    // OTLP is advertised as *available* for the same reason ACME and the access log are: whether it
    // is in use is a property of the configuration. The endpoint is named because the port is the
    // one fact an operator needs to compare against their collector's own configuration.
    println!("  traces:           OTLP/HTTP export (POST /v1/traces, default port 4318)");
}
/// Where a run's configuration comes from: a file, the command line, or both.
///
/// **Two sources, one deserializer.** The file is read into a `toml::Table`, every override is laid
/// on top of it in order, and the result goes through `Config::from_table` — so a file, an `-o`
/// pair and a `SIGHUP` reload are defaulted, validated and refused by exactly one piece of code.
/// The alternative, a `serde`-only path for flags, would be a second answer to "what does this
/// configuration say", which is the drift `check` exists to prevent.
///
/// The pairs are kept as written rather than as parsed values because [`Reloader`] has to replay
/// them: a reload that re-parsed a *different* representation of the same flags would be a second
/// reading of them, and the one thing a reload must never do is change the meaning of a running
/// deployment.
#[derive(Clone)]
struct Source {
    /// The file, when there is one. `Some` for an explicit `-c` — which is then a hard error if it
    /// cannot be read, so a typo cannot silently become a default server — and for the default
    /// `volucer.toml` when that file exists.
    path: Option<PathBuf>,
    /// Every `-o` pair in the order it applies: `--listen` and `--fastcgi` first, then the
    /// `-o/--override` pairs as given.
    pairs: Vec<String>,
}

impl Source {
    /// Assemble the source from the parsed command line, without the quick-start flags.
    ///
    /// The flags without extra arguments, for a caller that has none.
    /// [`Source::resolve_with_backends`] is the one the command line uses.
    #[cfg(test)]
    fn resolve(
        config: Option<PathBuf>,
        listen: Option<String>,
        fastcgi: Option<String>,
        overrides: Vec<String>,
    ) -> Self {
        Self::resolve_with_backends(
            config,
            listen,
            fastcgi,
            overrides,
            Backends::None,
            Sizing::default(),
        )
    }

    /// [`Source::resolve`] with the quick-start backend flags.
    ///
    /// Six positional arguments is a lot for an in-process API, but this is the shape of the
    /// command line and the whole point of the type: every one of these is a flag, and none of
    /// them has a meaning apart from the others. Kept beside [`Source::resolve`] so the two
    /// callers that pass none of them — every test, and any future subcommand — say what they
    /// mean instead of spelling `None, None`.
    fn resolve_with_backends(
        config: Option<PathBuf>,
        listen: Option<String>,
        fastcgi: Option<String>,
        overrides: Vec<String>,
        backend: Backends,
        sizing: Sizing,
    ) -> Self {
        Self::resolve_from_env(
            config,
            listen,
            fastcgi,
            overrides,
            backend,
            sizing,
            &|name| std::env::var_os(name),
        )
    }

    /// [`Source::resolve_with_backends`], with the environment supplied by the caller.
    ///
    /// The lookup is a parameter for the reason [`volucer_core::env::expand_with`] takes one: the
    /// process environment is global, so a test that wrote it would race every other test in this
    /// binary — and the four-source precedence rule is exactly what needs a test, because it is
    /// stated in one place and relied on by four subcommands.
    fn resolve_from_env(
        config: Option<PathBuf>,
        listen: Option<String>,
        fastcgi: Option<String>,
        overrides: Vec<String>,
        backend: Backends,
        sizing: Sizing,
        lookup: &dyn Fn(&str) -> Option<OsString>,
    ) -> Self {
        let mut pairs = Vec::with_capacity(overrides.len() + 2);
        for (key, address) in [("server.http", listen), ("server.fastcgi", fastcgi)] {
            if let Some(address) = address {
                pairs.push(string_pair(key, &address));
            }
        }

        // Every backend flag is the same *kind* of statement, made here rather than inferred
        // anywhere else: a backend exists, of this kind, with these settings, and it is the
        // default. A deployment that wants a route to reach it instead sets `default_backend`
        // itself, which these pairs are written *before* so the file or an `-o` still wins.
        match backend {
            Backends::None => {}
            Backends::PhpCgi(binary) => {
                pairs.push(string_pair("server.default_backend", "cgi"));
                pairs.push(string_pair("backends.cgi.kind", "spawn_cgi"));
                pairs.push(string_pair("backends.cgi.binary", &binary));
                if let Some(workers) = sizing.workers {
                    pairs.push(count_pair("backends.cgi.workers", workers));
                }
            }
            Backends::Worker(command) => {
                pairs.push(string_pair("server.default_backend", "app"));
                pairs.push(string_pair("backends.app.kind", "worker"));
                pairs.push(string_pair("backends.app.command", &command));
                if let Some(workers) = sizing.workers {
                    pairs.push(count_pair("backends.app.workers", workers));
                }
            }
            Backends::Fcgi(command) => {
                pairs.push(string_pair("server.default_backend", "app"));
                pairs.push(string_pair("backends.app.kind", "spawn_cgi"));
                pairs.push(string_pair("backends.app.command", &command));
                // `concurrency` rather than `children` is how many requests one slot answers,
                // and `workers` is how many slots there are. One slot by default, because a
                // FastCGI application server usually forks for itself; `--concurrency` says how
                // wide that fork is, so the pool holds enough connections to reach every child
                // instead of queueing behind one.
                pairs.push(count_pair(
                    "backends.app.workers",
                    sizing.workers.unwrap_or(1),
                ));
                if let Some(concurrency) = sizing.concurrency {
                    pairs.push(count_pair("backends.app.concurrency", concurrency));
                }
                // The front controller is *not* written here. "Only real files" is expressible
                // only as a flag — `Config::validate` refuses an empty table key on purpose — so
                // [`implied_front_controller`] supplies it through the flag instead.
            }
        }

        pairs.extend(overrides);

        // One resolution, for `serve`, `check` and the probes alike: `-c`, then the subcommand's
        // own variable, then `VOLUCER_CONFIG`, then the default names that exist. A *missing*
        // default is not an error — no flag, no variable and no file means the command line is the
        // whole configuration — while an explicitly named file that cannot be read stays an error,
        // because that is the difference between "I said nothing" and "I named a file that is not
        // there".
        let path = resolve_config_path(config, None, lookup);

        Self { path, pairs }
    }

    /// Read, merge and validate. The only way `serve`, `check` and a reload build a `Config`.
    ///
    /// **`grpc_proto` is expanded here**, between validating and returning, and that placement is
    /// the whole of how the key stays honest. It cannot happen in `Config::validate`, which is a
    /// pure function of the file — every one of its rules is checkable without a disk, and `check`
    /// depends on that to report a file it would not start from. It must not happen later either: a
    /// backend whose grants were still unresolved when the dispatcher was built would answer
    /// `UNIMPLEMENTED` to everything until the next reload. So the read goes where the file's
    /// directory is already known, and what comes out is written back into `grpc_services`, which
    /// every consumer already reads.
    ///
    /// The two refusals are `serve`'s and the reload's alike: a `.proto` that cannot be read, and a
    /// set that resolves to nothing. Both leave the running configuration untouched on a reload,
    /// which is the same whole-or-nothing rule the rest of them follow.
    fn load(&self) -> Result<Config, ServerError> {
        Ok(self.load_with_files()?.0)
    }

    /// [`Source::load`], plus the files the configuration was read from, in **merge order**.
    ///
    /// Included files first, then the file named on the command line — so the last entry is the
    /// one whose keys win. `check` prints these: with `include` a deployment's effective
    /// values can be spread across a dozen files, and an operator editing the file they were told
    /// to edit would find their change keeps being overridden, with nothing to say by what.
    fn load_with_files(&self) -> Result<(Config, Vec<PathBuf>), ServerError> {
        let mut files = Vec::new();
        let mut table = match &self.path {
            Some(path) => {
                let loaded = Config::load_from_path(path)?;
                files.extend(loaded.included);
                files.push(path.clone());
                loaded.table
            }
            None => toml::Table::new(),
        };
        for pair in &self.pairs {
            apply_override(&mut table, pair)?;
        }
        let mut config = Config::from_table(table)?;
        config.validate()?;
        config.expand_grpc_proto(&self.dir())?;
        config.expand_basic_auth(&self.dir())?;
        config.expand_acme(&self.dir())?;
        tracing::info!(source = %self.describe(), files = files.len(), "configuration loaded");
        Ok((config, files))
    }

    /// The directory relative paths resolve against.
    ///
    /// The file's own directory, which is the rule `[server.tls]`'s `certificate`, `[server.acme]`'s
    /// `cache` and the access log already follow — and **the working directory when there is no
    /// file**, the only answer left once the file is gone. One function so `serve`, `check` and the
    /// preflight cannot disagree, and so a fileless deployment's certificate is looked for where the
    /// process was started rather than in a directory that does not exist.
    fn dir(&self) -> PathBuf {
        match &self.path {
            Some(path) => path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("")),
            None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from("")),
        }
    }

    /// How this configuration is named in `serve`'s banner and in `check`'s first line.
    fn describe(&self) -> String {
        match &self.path {
            Some(path) => path.display().to_string(),
            None => format!("command line ({} override(s), no file)", self.pairs.len()),
        }
    }
}

/// One segment of an override's key: a table key, or an index into an array.
///
/// The bracket form exists because the value side cannot reach into an array that is already
/// there: `-o 'server.routes=[…]'` *replaces* the file's routes, so amending one route of twenty
/// had no spelling at all. `-o server.routes[3].backend=staging` is that spelling, and it reads
/// the way the same thing reads in PHP.
#[derive(Debug, PartialEq)]
enum KeySegment {
    /// A table key, and the key a value is finally inserted under.
    Key(String),
    /// An index into an array. Only `[N]` has a form here: `[]` would have to mean "append", which
    /// would make the result depend on how many pairs were written before it.
    Index(usize),
}

/// Which backend a quick-start flag asked for.
///
/// One value rather than three `Option`s threaded separately, because the three flags are one
/// choice — `clap`'s group already refuses them together — and the pairs each one writes are the
/// same three statements with different values.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Backends {
    /// No backend flag: the file, the `-o` pairs, or nothing (a static-only deployment).
    None,
    /// `--php-cgi [PATH]`: a `spawn_cgi` pool driven by the `php-cgi` argv.
    PhpCgi(String),
    /// `--worker COMMAND`: a resident process speaking the worker protocol.
    Worker(String),
    /// `--fcgi COMMAND`: any FastCGI server with `{address}`.
    Fcgi(String),
}

impl Backends {
    /// Read the three flags as one choice. `clap`'s group makes at most one of them `Some`.
    fn from_flags(php_cgi: Option<String>, worker: Option<String>, fcgi: Option<String>) -> Self {
        match (php_cgi, worker, fcgi) {
            (Some(binary), _, _) => Backends::PhpCgi(binary),
            (_, Some(command), _) => Backends::Worker(command),
            (_, _, Some(command)) => Backends::Fcgi(command),
            _ => Backends::None,
        }
    }
}

/// The sizing a quick-start flag asked for: how many slots, and how wide each one is.
///
/// A struct rather than two more positional arguments, because the two mean different things and
/// only one of them applies to each backend: `workers` is slots, `concurrency` is requests per
/// slot. `clap` keeps `--workers` to any backend and `--concurrency` to `--fcgi`, so a `Backends`
/// plus this is a complete statement of what the command line asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Sizing {
    workers: Option<u32>,
    concurrency: Option<u32>,
}

impl Sizing {
    /// Read the two flags, refusing `--concurrency` for a backend it cannot describe.
    ///
    /// **Checked here rather than by `requires = "fcgi"` on the argument**, because clap's
    /// `requires` is satisfied by *presence*: `--php-cgi` takes an optional value, so clap reads it
    /// as never missing, and `--php-cgi --concurrency 4` would pass a `requires` check while
    /// meaning nothing. `backends.cgi.concurrency` is a configuration error for that driver
    /// anyway, so the only honest thing to do is say so before the configuration is built.
    fn from_flags(
        backend: &Backends,
        workers: Option<u32>,
        concurrency: Option<u32>,
    ) -> Result<Self, ServerError> {
        if concurrency.is_some() && !matches!(backend, Backends::Fcgi(_)) {
            return Err(invalid_override(
                "--concurrency sets how many requests one --fcgi slot serves at once, so it needs \
                 --fcgi: a worker answers one request at a time by construction, and a php-cgi \
                 pool expresses the same number as `children`"
                    .to_string(),
            ));
        }
        Ok(Self {
            workers,
            concurrency,
        })
    }
}

/// Build the routing for a site from the site table.
///
/// One place rather than a literal per call site, because the `script_extensions` a site resolves
/// has to reach both the router and the dispatcher: a `Routing` rebuilt from `[server]` at one of
/// them is how a widened list would be honoured by one and not the other.
fn routing_of(site: &volucer_core::ResolvedSite) -> Routing {
    Routing {
        well_known: site.well_known,
        document_root: site.document_root.clone(),
        front_controller: site.front_controller.clone(),
        script_extensions: site.script_extensions.clone(),
        ..Routing::default()
    }
}

/// Resolved certificate and key paths.
struct TlsPaths {
    certificate: PathBuf,
    key: PathBuf,
}

/// What `check` reports about one certificate's lifetime.
struct CertificateLifetime {
    /// Whole days until `not_after`. Negative when it has already passed.
    days_left: i64,
    /// Whether `not_after` is in the past.
    expired: bool,
}

impl CertificateLifetime {
    /// The report, with the warning it deserves.
    ///
    /// The thresholds are chosen against how automation actually fails rather than against a
    /// round number. A renewal is attempted at a third of the way through validity, so anything
    /// under a third means *at least one* attempt has not taken effect yet — worth knowing, not yet
    /// an emergency. Under a week means several have failed in a row.
    fn report(&self, label: &str) -> String {
        if self.expired {
            return format!(
                "{label}: EXPIRED — every client is being shown a certificate warning, and \
                 no ACME renewal has succeeded"
            );
        }
        match self.days_left {
            0..=7 => format!(
                "{label}: {} day(s) left — several renewals in a row have failed; the CA will \
                 also be warning the account contact",
                self.days_left
            ),
            8..=30 => format!(
                "{label}: {} day(s) left — an ACME renewal should have happened by now",
                self.days_left
            ),
            _ => format!("{label}: {} day(s) left", self.days_left),
        }
    }
}

/// Install an ACME-issued certificate into the process's serving table.
///
/// The engine's sink, and the only bridge from issuance to what a handshake resolves against.
///
/// It reaches the **process's one resolver**, not a listener's, for the reason `reload-shared`
/// already established one layer down: an `:80`/`:443` deployment has two TLS-speaking listeners
/// sharing one table, so a certificate installed per listener would appear on one port and not the
/// other — the same one-protocol-only failure, one layer up.
///
/// The resolver arrives through a cell rather than as a field because the two are mutually
/// dependent and only one order can be written: the resolver is composed with the engine's
/// challenge source, so the engine has to exist first, and the engine needs somewhere to install
/// what it issues. A cell breaks the cycle without a lock on any path that matters — nothing writes
/// it after startup, and the only read is on an issuance, which happens seconds or weeks later.
struct ResolverSink {
    resolver: Arc<std::sync::OnceLock<Arc<volucer_http::SniResolver>>>,
    /// Whether what this sink installs should become the **default** certificate.
    ///
    /// True for the deployment's own table, false for a site's — see
    /// [`SniResolver::install_issued`]. A site's engine must not make its certificate answer for
    /// names it was not issued for, which the default entry does.
    takes_default: bool,
}

impl volucer_acme::CertificateSink for ResolverSink {
    fn install(&self, pem: &[u8], domains: &[String]) -> Result<(), volucer_acme::AcmeError> {
        let Some(resolver) = self.resolver.get() else {
            // Only reachable if an issuance completed between the engine starting and the
            // resolver being installed, which `serve` does not allow — but a missing resolver is a
            // certificate installed nowhere, and that is the failure this whole path exists to
            // prevent, so it is an error rather than a silent success.
            tracing::error!(
                "an issued certificate arrived before the serving resolver was installed"
            );
            return Err(volucer_acme::AcmeError::State);
        };

        // `rustls-acme` hands over the certificate and key as *one* PEM blob — the shape its cache
        // stores — so the split is by PEM label rather than by position: a chain may have any
        // number of certificates followed by exactly one key, and "first is the cert, second is
        // the key" would break the moment a chain had an intermediate.
        let (cert_pem, key_pem) = split_pem_pair(pem);
        match resolver.install_issued(&cert_pem, &key_pem, domains, self.takes_default) {
            Ok(replaced) => {
                tracing::info!(
                    domains = ?domains,
                    named_before = replaced.named(),
                    "the issued certificate is now being served"
                );
                Ok(())
            }
            Err(err) => {
                tracing::error!(%err, "an issued certificate could not be installed");
                Err(volucer_acme::AcmeError::State)
            }
        }
    }
}

impl std::fmt::Debug for ResolverSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolverSink")
            .field("installed", &self.resolver.get().is_some())
            .finish_non_exhaustive()
    }
}

/// Readiness, answered from the dispatcher.
///
/// A struct rather than a closure because the endpoint holds it for the process's life and both
/// methods are needed; a pair of closures would be two things to keep in step.
struct DispatcherReadiness {
    dispatcher: Arc<Dispatcher>,
}

impl volucer_http::Readiness for DispatcherReadiness {
    fn is_ready(&self) -> bool {
        self.dispatcher.is_ready()
    }

    fn reasons(&self) -> Vec<String> {
        self.dispatcher.readiness_reasons()
    }
}

/// The exposition, read from the dispatcher's pools at the moment of the scrape.
///
/// This is where `/metrics` stops being a static page and starts describing the process. The
/// registry is the process's one, the `refresh` walks every worker pool, and the render is what the
/// registry already does — so the ordering that matters (read, then render) lives in one place
/// instead of being a rule the listener has to remember.
struct DispatcherMetrics {
    dispatcher: Arc<Dispatcher>,
    /// The process's cache stores, so a scrape reports them.
    ///
    /// Held here rather than reached through the dispatcher because the stores are the front-end's: a
    /// `Dispatcher` knows nothing about caching, and giving it a field for one would be the coupling this
    /// arrangement exists to avoid.
    pools: Arc<volucer_cache::Pools>,
    /// The listeners, registered as they start, so a scrape reports their counters too.
    process: Arc<ProcessMetrics>,
    /// Other processes' expositions to merge into this one, for the prefork sidecar whose workers
    /// serve the requests. `None` for a single-process deployment.
    workers: Option<RemoteExposition>,
    registry: &'static volucer_metrics::Registry,
    path: String,
    prefix: Option<String>,
}

/// Another process's exposition, scraped when this one's status page is.
///
/// Text rather than a registry, because each process owns its registry and the wire between them
/// is the workers' control socket. The prefork sidecar implements this over those sockets.
pub(crate) trait RemoteMetrics: Send + Sync {
    /// The parts that answered this scrape, each tagged with the worker slot and the instance
    /// that produced it.
    fn scrape(&self) -> Vec<volucer_metrics::ExpositionPart>;
}

/// A remote source plus the merge state that keeps worker counters monotonic across scrapes and
/// worker restarts.
struct RemoteExposition {
    source: Arc<dyn RemoteMetrics>,
    merger: std::sync::Mutex<volucer_metrics::ExpositionMerger>,
}

impl RemoteExposition {
    fn new(source: Arc<dyn RemoteMetrics>) -> Self {
        RemoteExposition {
            source,
            merger: std::sync::Mutex::new(volucer_metrics::ExpositionMerger::new()),
        }
    }
}

/// Publish every live counter of this process into the process registry: the dispatcher's pools,
/// request totals and jobs, the cache pools and the registered listeners. The one publish sequence
/// a scrape and the periodic OTLP push share.
pub(crate) fn publish_process_metrics(
    dispatcher: &Dispatcher,
    pools: &volucer_cache::Pools,
    process: &ProcessMetrics,
) {
    let registry = metrics_registry();
    dispatcher.publish_metrics(registry);
    // **The only place the cache numbers are written**, and the reason they were absent from the page
    // before: `describe` alone registers a family, and the registry omits a published family with no
    // series. A deployment that cached nothing and one whose counters were never published rendered the
    // same empty page.
    pools.publish_metrics(registry);
    process.publish(registry);
}

impl volucer_http::MetricsSource for DispatcherMetrics {
    fn refresh(&self) {
        publish_process_metrics(&self.dispatcher, &self.pools, &self.process);
    }

    fn render(&self) -> String {
        let rendered = self.registry.render();
        match &self.workers {
            Some(workers) => {
                // The lock is held across the scrape too: two overlapping scrapes must not merge
                // out of order, or a stale reading would look like a counter reset and be added
                // to the running total a second time.
                let mut merger = workers
                    .merger
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let parts = workers.source.scrape();
                if parts.is_empty() {
                    rendered
                } else {
                    merger.merge(&rendered, &parts)
                }
            }
            None => rendered,
        }
    }

    fn path(&self) -> &str {
        &self.path
    }

    fn prefix(&self) -> Option<&str> {
        self.prefix.as_deref()
    }
}

/// The process's metric registry, with the `rr_http_*` families already described in it.
///
/// **Process-wide, because one `/metrics` page has to describe the whole process.** Two registries
/// would be two scrapes with half the numbers in each, and a worker pool that published into one
/// while the listener rendered the other is exactly the class of bug this step exists to avoid.
///
/// It is initialised on first use, which is the first scrape — so a deployment with no `[status.metrics]`
/// table never builds it at all, and the `describe` calls (idempotent) cost nothing.
///
/// **The application's own names come from the configuration, and they arrive through
/// [`describe_collected`] rather than here**, because the `LazyLock` initialiser cannot see a
/// `Config`. Both are idempotent, so the order the two run in does not matter — which is what lets
/// the registry keep its "no global configuration" shape while still being process-wide.
static METRICS: std::sync::LazyLock<volucer_metrics::Registry> = std::sync::LazyLock::new(|| {
    let registry = volucer_metrics::Registry::new();
    volucer_metrics::http::describe(&registry);
    volucer_metrics::http::describe_embedded(&registry);
    volucer_metrics::backend::describe(&registry);
    volucer_metrics::calls::describe(&registry);
    volucer_metrics::jobs::describe(&registry);
    volucer_metrics::listener::describe(&registry);
    registry
});

/// The process's metric registry, for a caller outside this module.
///
/// `serve` describes the `volucer_cache_*` families before it has a listener to scrape them, and the registry is a
/// `static` private to this module. A one-line accessor rather than making the static `pub`, so the names it holds
/// stay a property of this file — which is the whole reason [`DispatcherMetrics`] takes a `&'static Registry` rather
/// than building one.
pub(crate) fn metrics_registry() -> &'static volucer_metrics::Registry {
    &METRICS
}
/// [`volucer_http::WorkerControl`] over the dispatcher the request path already goes through.
///
/// A newtype rather than implementing the trait on `Dispatcher`, so the HTTP crate depends on a trait
/// it declares and `volucer-server` never learns that a status listener exists.
///
/// **It holds the dispatcher rather than the pool directory**, because the two methods need different
/// things from it: `workers` and `restart` act on a pool slot by index and go through
/// [`PoolLookup`](volucer_server::PoolLookup) — the *same* implementation the `workers.list` call
/// answers from, so the HTTP route and a worker's own call cannot disagree — while a sweep has to
/// reach every backend kind, including the ones with no pool. Holding the directory alone made the
/// sweep a no-op on a `spawn_cgi` or `upstream` deployment, which is how this was found.
struct PoolControl {
    dispatcher: Arc<Dispatcher>,
}

impl volucer_http::WorkerControl for PoolControl {
    fn workers(&self) -> Vec<volucer_server::WorkerStatus> {
        match self.dispatcher.pools() {
            Some(pools) => volucer_server::PoolLookup::workers(&*pools),
            None => Vec::new(),
        }
    }

    fn restart(&self, index: usize) -> std::result::Result<(), volucer_server::ResetRefusal> {
        match self.dispatcher.pools() {
            Some(pools) => volucer_server::PoolLookup::restart(&*pools, index),
            // A deployment with no pool has no index to act on, and answering "no such worker" with
            // the count it actually has is the accurate refusal rather than a silent success.
            None => Err(volucer_server::ResetRefusal::NoSuchWorker { index, workers: 0 }),
        }
    }

    fn respawn_idle(&self) -> Vec<volucer_server::RespawnReport> {
        // Through the dispatcher, so every backend kind is swept — including the ones that hold no
        // `WorkerPool`. A sweep that only walked the pool directory would report success having
        // replaced nothing on a `spawn_cgi` or `upstream` deployment.
        self.dispatcher.respawn_idle()
    }

    fn respawn_idle_selected(
        &self,
        selector: &volucer_server::RespawnSelector,
    ) -> Vec<volucer_server::RespawnReport> {
        self.dispatcher.respawn_idle_selected(selector)
    }

    fn backend_names(&self) -> Vec<String> {
        // Every backend the dispatcher built, which is what a `target` may name. Not the worker list:
        // `external` and `upstream` have no pool and so contribute no worker entry, but a roll can still
        // reach them — `external` through its `reload` command, `upstream` through its supervisor.
        self.dispatcher
            .backend_names()
            .into_iter()
            .map(str::to_string)
            .collect()
    }
}

impl volucer_http::PairControl for PoolControl {
    fn pairs(&self, kind: volucer_core::config::PairKind) -> Vec<volucer_server::PairState> {
        self.dispatcher.pair_states(kind)
    }

    fn switch_pair(
        &self,
        kind: volucer_core::config::PairKind,
        selector: &volucer_server::RespawnSelector,
    ) -> Vec<volucer_server::RespawnReport> {
        // Through the dispatcher, so `POST /<kind>/switch` and the roll of that backend reach one
        // implementation of a cut-over. A second one here is how the signal and the route came to
        // disagree about a worker sweep once already.
        self.dispatcher.switch_pair(kind, selector)
    }

    fn backend_names(&self) -> Vec<String> {
        // The same list the sweep answers with: a switch names a backend, so the two verbs must accept
        // the same spelling or a `target` that works on one route would be a 400 on the other.
        self.dispatcher
            .backend_names()
            .into_iter()
            .map(str::to_string)
            .collect()
    }
}
/// Set on the first Ctrl-C, SIGTERM, or service stop, so a listener that cannot be told directly can
/// still be waited on.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Called once, at the moment the server is actually serving.
///
/// A hook rather than a direct call because only the service cares, and the service module owns the
/// SCM handle. `Once` because the line it is called from is on the startup path exactly once, and a
/// hook that could run twice would report `RUNNING` twice — which the SCM treats as a protocol
/// violation.
///
/// On every platform other than a Windows service this never fires: nothing installs a hook, so the
/// `Once` runs an empty body.
#[cfg_attr(not(windows), allow(dead_code))]
static SERVICE_READY: std::sync::Once = std::sync::Once::new();

/// What runs when the server first serves, if anything registered anything.
///
/// Set by [`service::serve_as_service`] on Windows. `Once` in both directions: the hook is installed
/// before `serve` is called and fired exactly at the startup line, so neither side can run twice.
static SERVICE_READY_HOOK: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

/// Install the callback a Windows service uses to report `RUNNING` at the right moment.
///
/// Called by the service module before it starts serving. The reason it exists rather than the
/// service simply reporting `RUNNING` itself: only `serve` knows when it is actually serving, and a
/// service reported `RUNNING` while a backend is still booting would make `sc start` return success
/// for a server that is about to exit.
/// Ask the process to stop, the same way a signal does.
///
/// Exposed for the Windows service module, which reaches this in one case only: a `STOP` that arrives
/// before `serve` has published [`CONTROLS`]. Then no verb exists to call, so the flag is the only
/// thing that can be set — and it is exactly what the stop closure sets, so the two paths converge
/// instead of racing.
/// Whether a stop has been requested.
///
/// Read by the Windows service module's tests, which is why it exists: the flag is the only
/// observable effect of a `STOP` that arrives before the verbs are installed, so a test of that path
/// has to read it — and only on Windows, so the lint would otherwise fire on Linux where nothing
/// reads it.
/// `serve` with the configuration a **service** was installed with.
///
/// A service has no command line to re-parse beyond `-c`: `service install` writes the full argument
/// list into `binPath=`, so the only thing left is the config path, and a missing one is a
/// configuration error rather than an implied default. That is the difference from `serve`, where
/// "no file" is a legitimate fileless deployment — a service with no file cannot know what to serve,
/// and defaulting would look like a working service answering 404s.
/// Everything a reload needs to re-read the configuration and apply it.
///
/// One value rather than a handful of arguments, because that is what the handler closure has to
/// capture and a caller that supplied half of them would be a reload that reported success and
/// changed nothing.
///
/// **Unused on Windows**, where there is no `SIGHUP` and therefore nothing that could reload. It is
/// built and passed there anyway rather than `#[cfg]`-ed away, so the two platforms' handler
/// signatures stay the same and the difference is stated in one place — the `signals` module —
/// instead of in every call site.
#[cfg_attr(windows, allow(dead_code))]
struct Reloader {
    /// Where the configuration came from, replayed exactly as it was given: the file (if any) with
    /// the same overrides in the same order. Open decision 9.1's answer — what an operator expects
    /// from `SIGHUP`, and no new concept such as a marker file.
    ///
    /// **A `Source` rather than a path**, because a reload that dropped the overrides would install
    /// a configuration nobody wrote: a deployment started with `-o server.document_root=public`
    /// would move its root to `.` and start serving 404s, with the change attributed to whatever
    /// the operator edited.
    source: Source,
    /// The document root and front controller **the command line resolved**.
    ///
    /// Replayed on a reload because they are part of what the configuration *means*: a deployment
    /// started with `--document-root` on a site-less config takes its root from the flag, and a
    /// reload that dropped it would move the root to `.` — a working server that starts serving
    /// 404s, with the change attributed to whatever the operator edited.
    document_root_flag: Option<PathBuf>,
    front_controller_flag: Option<String>,
    /// The one registry: the shared table and every front-end.
    registry: Arc<volucer_http::Registry>,
    /// The process's certificate table, when TLS is on, so a renewed PEM is picked up too.
    ///
    /// Also the reload's answer to "does ACME manage these certificates?": the composed resolver is
    /// the thing that actually answers handshakes, so asking *it* rather than a second flag is what
    /// keeps the reload's decision from drifting away from the serving path. The engine itself
    /// cannot be held here — `AcmeState` is not `Sync`, so it cannot move into the signal thread.
    tls: Option<Arc<volucer_http::SniResolver>>,
    /// Request identity and the access log, so a `SIGHUP` closes and reopens the log.
    ///
    /// **Held as the same `Arc` both front-ends carry**, which is what makes the reopen visible to
    /// them: the sink lives behind a `Mutex` inside this value, so reopening moves the file every
    /// front-end is writing through rather than installing a second log they do not read.
    ///
    /// A `SIGHUP` action rather than a separate signal because that is nginx's convention and the
    /// one `logrotate`'s default `postrotate` script sends. See
    /// [`volucer_observe::access_log::AccessLog::reopen`].
    observe: Arc<volucer_observe::Observability>,
    /// The rate-limit cell both front-ends consult, so a `SIGHUP` can change the limit.
    ///
    /// **Held as the same `Arc` both front-ends carry**, which is what makes the replacement visible
    /// to them: the policy lives behind an [`Swappable`](volucer_http::Swappable) inside this value,
    /// so replacing it moves the limit every front-end consults rather than installing a second one
    /// they do not read.
    ///
    /// The buckets are carried across by
    /// [`volucer_core::RateLimitPolicy::adopt_buckets`], so a reload that tightens the rate throttles
    /// a caller from where they already were. That is the difference between a limit and a limit that
    /// can be escaped by asking the operator to reload.
    rate_limit: Arc<volucer_http::RateLimitCell>,
    /// Which addresses may reach this server, so a reload can change the list.
    ///
    /// The same cell both front-ends read, for the same reason `rate_limit` is: two would be two
    /// lists. Unlike the rate limit there is nothing to carry across a replacement, so this is a
    /// plain swap — an address list is not a running total.
    access: Arc<volucer_http::AccessCell>,
    /// The sendfile allow-list this process is serving with, so a reload that cannot build a new one
    /// keeps the old one rather than turning the feature off.
    ///
    /// The list itself reaches a request through [`volucer_watch::Reloaded`], like the site table —
    /// this is the *previous value* a failed reload falls back to, which no front end can answer
    /// because the generation that failed was never installed.
    sendfile: Arc<volucer_http::Swappable<Option<volucer_core::SendfilePolicy>>>,
    /// The worker grant, so `[status] allow` can be changed by a
    /// reload.
    ///
    /// The **same cell the status listener reads**, which is what makes the change visible: the
    /// listener consults it per request, so a shut gate makes `/workers` a 404 and a `POST` a 405 on
    /// the very next request rather than at the next restart. Validation has already refused a
    /// wildcard `[status] address` beside the flag, so the *open* direction is as safe through a
    /// reload as it was at startup.
    reset_gate: Arc<volucer_http::WorkerResetGate>,
    /// The cache-control grant and default purge mode, so `[status] allow` and
    /// `[server.cache.purge] soft_purge` can both change by a reload.
    ///
    /// The **same cell the status listener reads**, for the reason `reset_gate` is: the listener asks
    /// it per request, so a route added or removed takes effect on the next request rather than at the
    /// next restart. It is a separate cell from `reset_gate` because the two surfaces are separately
    /// granted — one gates levers on the process, the other a statement about what it will serve next.
    cache_gate: Arc<volucer_http::CacheControlGate>,
    /// The stores this process allocated, so a reload can say when its policy names a pool that is
    /// not among them.
    ///
    /// **For a diagnosis, not for a replacement.** A reload must never rebuild or drop a store — that
    /// would empty the cache and be a stampede nobody asked for — so the only thing to do with this
    /// handle is compare it against the policy and report a pool nothing will ever fill.
    pools: Arc<volucer_cache::Pools>,
    /// The pair-control grants, so `[status] allow` can open or close a cut-over route.
    ///
    /// The **same cells the status listener reads**, for the reason `reset_gate` and `cache_gate` are:
    /// the listener asks them per request, so a granted switch answers on the very next request rather
    /// than at the next restart. The *sides* themselves are restart-only and deliberately not reachable
    /// from here — a reload cannot move a dial target, only the door to the route that moves it, and
    /// `active` is not reloadable for the reason that key's own note gives.
    pair_gates: Arc<crate::runtime::PairGates>,
    /// Serialises reloads. The signal thread, each `[reload]` watcher and an SCM control can call
    /// `reload` at once, and each installs several cells one after another — two overlapping
    /// reloads could leave the new site table beside the old rate limit or access list.
    reload_lock: Mutex<()>,
}

/// The three things a running server can be asked to do, as **one** implementation each.
///
/// Extracted so that a Unix signal, a Windows service control and a test all reach the same three
/// methods. That is not tidiness: `SIGHUP` once stopped the server because two places disagreed
/// about what it meant, and a second copy of "what a roll does" for the SCM would be the same bug
/// with a different trigger. The verbs are the *meaning*; who delivers them is the platform's
/// business and lives in `signals` and `service`.
///
/// Cheap to clone — every field is an `Arc` — because the signal thread, the service thread and the
/// stop closure each need one. Installed into [`CONTROLS`] once so a mechanism that cannot hold a
/// value (a C callback the SCM owns) can still reach it.
#[derive(Clone)]
struct Controls {
    /// Finish in-flight work and exit. Idempotent; a second call forces the exit, which is what an
    /// operator's second Ctrl-C means.
    stop: Arc<dyn Fn() + Send + Sync>,
    /// Re-read the configuration file and apply it, and reopen the access log.
    reload: Arc<Reloader>,
    /// Replace every worker that is not serving a request.
    roll: Arc<Roller>,
}

impl Controls {
    /// Run one verb, by name, so a delivery mechanism can be a table rather than a `match` that
    /// repeats the call.
    fn run(&self, verb: Verb) {
        match verb {
            Verb::Stop => (self.stop)(),
            Verb::Reload => self.reload.reload(),
            Verb::Roll => self.roll.roll(),
        }
    }
}

impl std::fmt::Debug for Controls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Not the closures: they have no identity worth printing, and a `Debug` that dereferenced
        // one would run it if it ever got that wrong.
        f.debug_struct("Controls")
            .field("backends", &self.roll.dispatcher.has_backends())
            .finish()
    }
}

/// The verbs, once `serve` has built them.
///
/// A process-global because the Windows service handler is a C callback the SCM owns: it can capture
/// nothing that has to outlive a closure, and it is registered *before* `serve` has built a reloader
/// or a roller (the SCM allows 30 s for the registration, which is less than an application boot).
/// So the handler is registered first with nothing to call, and this is how it reaches the verbs
/// afterwards.
///
/// **Set exactly once**, by `install_shutdown_handler`. A control that arrives before it is set
/// cannot be delivered — the boot has not finished — and the service module records a stop for that
/// case rather than dropping it. The same shape `SHUTDOWN` already has, and for the same reason.
static CONTROLS: Mutex<Option<Controls>> = Mutex::new(None);

/// Run a verb if the verbs exist yet. `false` when the server is still starting.
///
/// `try_lock` — never `lock` — because a caller may be the SCM's own control thread, which must
/// return promptly rather than wait for a `serve` thread that holds the lock while building the
/// pools.
/// What a caller can ask a running server to do.
///
/// One variant per documented verb, and no more: the platform layers map their own vocabulary onto
/// these (a signal number, a service control code), so adding a fourth verb here is the only place a
/// new *meaning* can be introduced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verb {
    /// Finish in-flight requests, then exit.
    Stop,
    /// Re-read the configuration file, and reopen the access log.
    Reload,
    /// Replace the processes that run application code.
    Roll,
}

/// The `SIGUSR2` / `workers.restart` action: replace every worker that is not serving a request.
///
/// A struct rather than a method on [`Reloader`] because it needs *only* the dispatcher, while a
/// reload needs eleven other things — so putting it here keeps the two verbs from looking like one
/// object with two modes, which is how they came to be confused on `SIGHUP` in the first place.
struct Roller {
    /// The dispatcher a roll sweeps.
    ///
    /// **The dispatcher and not the pool directory**, and that distinction was a bug rather than a
    /// preference: `PoolDirectory` holds `Weak<WorkerPool>` entries, which is every backend kind
    /// *except* `spawn_cgi`, `external` and `upstream`. A sweep reached through the directory
    /// therefore replaced the `worker` and `attach` slots and silently did nothing for the rest —
    /// while `POST /workers/restart`, which goes through the dispatcher, rolled all of them. So the
    /// same deployment answered the route and ignored the signal, and a `spawn_cgi`-only deployment
    /// answered `SIGUSR2` with "no worker pool".
    ///
    /// The dispatcher is already held by the listeners and by [`workers_control`], so this adds no
    /// lifetime the pools did not already have. It is still built and read on Windows, where a
    /// service control asks for the same roll.
    dispatcher: Arc<Dispatcher>,
    /// The cache a completed roll invalidates, when `[server.cache.purge] on_roll` says it should.
    ///
    /// `None` for a deployment with no cache, which is every one that never enabled it — so the common case
    /// pays nothing and cannot invalidate anything.
    cache: Option<Arc<RollCache>>,
}

/// What a roll needs from the cache: the pools, and the gate that says what to do with them.
///
/// **The policy is read from the gate at roll time rather than captured at startup**, for the same reason
/// the purge routes read `soft_purge` per request: a reload that flips `on_roll` must apply to the next roll
/// rather than to the next restart. The pools themselves are still restart-only, because they own bytes — so
/// this is the half of the arrangement a reload can move.
pub(crate) struct RollCache {
    pools: Arc<volucer_cache::Pools>,
    gate: Arc<volucer_http::CacheControlGate>,
}

impl Roller {
    /// Roll application code: replace every worker that is not serving a request.
    ///
    /// **Reported, never silently dropped.** A deployment that asks for a roll and reads nothing has
    /// no way to know whether new code is in front of traffic, so an empty sweep is a warning that
    /// names the reason rather than a quiet success.
    fn roll(&self) {
        self.roll_selected(&volucer_server::RespawnSelector::all())
    }

    /// The same roll, restricted to what a selector names.
    ///
    /// `SIGUSR2` and a service control both want *everything* — there is no target in a signal number
    /// — so they pass [`volucer_server::RespawnSelector::all`]. The selector exists for the CLI and
    /// the route, and it reaches this same method so that a targeted roll and a signal cannot
    /// disagree about what an idle slot is.
    fn roll_selected(&self, selector: &volucer_server::RespawnSelector) {
        if !self.dispatcher.has_backends() {
            tracing::warn!(
                "roll: this deployment has no backends, so there is no application code to roll; \
                 a `worker`, `attach`, `spawn_cgi` or supervised `upstream` backend is what this \
                 replaces"
            );
            return;
        }
        // Through the dispatcher, so a signal, a service control, a `workers.restart` call and the
        // `volucer workers restart` command are one implementation rather than four that could
        // disagree about what an idle slot is — and so every backend kind is reached, not only the
        // ones whose pool the directory happens to hold.
        let reports = self.dispatcher.respawn_idle_selected(selector);
        if reports.is_empty() {
            tracing::warn!(
                "roll: nothing was rolled — the backends are not up yet, or the selector named \
                 no backend this deployment has"
            );
            return;
        }
        for report in &reports {
            // `info` for a complete sweep and `warn` for a partial one, because the two are
            // different facts: "the deploy landed" and "some slots still run the old code".
            if report.is_complete() {
                tracing::info!(backend = %report.backend, "rolling restart: {}", report.summary());
            } else {
                tracing::warn!(
                    backend = %report.backend,
                    "rolling restart: {} — sweep again to finish the roll",
                    report.summary()
                );
            }
        }
        // **After the reports, and only when every backend completed.** A sweep that left a slot behind has
        // not deployed everything, so invalidating then would throw away entries for a deploy that is still
        // in progress — and the sweep that finishes it would invalidate a second time, so the cost is paid
        // twice and the first payment bought nothing.
        let complete = reports
            .iter()
            .all(volucer_server::RespawnReport::is_complete);
        if complete {
            self.invalidate_after_roll();
        } else {
            tracing::info!(
                "roll: the cache was left alone — a cache is invalidated only by a roll that completed, and \
                 this one left slots behind"
            );
        }
    }

    /// Apply `[server.cache.purge] on_roll` to every pool, once a roll has finished.
    ///
    /// **Read from the gate, so a reload moves it.** The policy is a decision about what a deploy means for
    /// what is stored, and the answer a site gave in its file is the one that should apply to the deploy that
    /// is happening now — not the one that was in the file when the process started.
    ///
    /// **The publish is best-effort here, unlike a purge.** A `POST /cache/purge` that could not reach the
    /// fleet's epoch answers `502`, because the caller is waiting and can retry. A roll has already succeeded
    /// and there is nobody to answer, so a failed publish is a warning that names the consequence — the other
    /// instances keep serving until `max_ttl` — rather than a failure that would claim the deploy did not land.
    fn invalidate_after_roll(&self) {
        let Some(cache) = self.cache.as_ref() else {
            return;
        };
        let policy = cache.gate.settings().on_roll;
        if !policy.invalidates() {
            return;
        }
        let (marked, generation) = match policy {
            volucer_core::config::CacheOnRoll::Clear => cache.pools.clear(),
            volucer_core::config::CacheOnRoll::Stale => cache.pools.mark_all_stale(),
            // Reachable only if a new variant is added without a branch here, which `invalidates` would
            // already have refused. Reported rather than ignored, because a silent no-op is how a policy key
            // becomes a knob that does nothing.
            volucer_core::config::CacheOnRoll::None => {
                tracing::warn!("roll: on_roll is \"none\", so nothing was invalidated");
                return;
            }
        };
        // **`block_on`, following the ACME precedent at `serve.rs`** — this is a synchronous method reached
        // from a signal handler, and the publish is one small command.
        let published = futures::executor::block_on(cache.pools.publish_all_epochs(generation));
        match published {
            Ok(()) => tracing::info!(
                on_roll = policy.as_str(),
                marked,
                generation,
                "rolling restart: invalidated the cache, because the code behind every URL changed"
            ),
            Err(reason) => tracing::warn!(
                on_roll = policy.as_str(),
                marked,
                generation,
                %reason,
                "rolling restart: the cache was invalidated here but the news did not reach the fleet, so \
                 other instances may serve a stale page until max_ttl"
            ),
        }
    }
}

impl Reloader {
    /// Re-read the configuration file and apply it, whole or not at all.
    ///
    /// The two failure modes are reported and *nothing is changed*: a file that does not parse, and
    /// a file that parses and does not validate. That is the only safe direction — a reload that
    /// installed half of a file would leave the operator unable to tell which half took effect —
    /// and it is why this returns early rather than applying what it could.
    ///
    /// A reload that succeeds still may not have changed anything the implementation can honour;
    /// the settings that are **restart-only** are named in [`restart_only`] and printed, so an
    /// operator who edited one learns it here rather than from behaviour.
    ///
    /// **A fileless deployment reloads to the same configuration it started with**, because the
    /// overrides are replayed rather than re-read. That is the honest answer to a `SIGHUP`: flags
    /// are not a file, so there is nothing new to pick up, and a reload that changed them would have
    /// to invent a source. The pair is still re-applied, so a reload that *refuses* (say, because a
    /// certificate the overrides name has gone) leaves the previous one serving rather than
    /// half-installing one.
    #[cfg_attr(windows, allow(dead_code))]
    fn reload(&self) {
        let _reload = self
            .reload_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // **The access log is reopened first, and unconditionally — before the file is even read.**
        //
        // Before, because the two are independent: a rotation is a change to the *filesystem*, and a
        // configuration that fails to parse must not leave the log writing into a renamed inode for
        // another day. An operator who sends a `SIGHUP` after `logrotate` and edits the file in the
        // same breath would otherwise get the error they can act on and not the repair they needed.
        //
        // Unconditionally, because a reopen is idempotent and cheap (one close, one open): asking
        // "did the path change" would need the old configuration, and the answer this must give for
        // an *unchanged* path is exactly the one `logrotate` requires.
        //
        // No branch on the result here: `false` means "no file is open", which is either a
        // deployment with no access log — ordinary, and not worth a line on every reload — or a
        // reopen that failed, which `AccessLog::reopen` has already reported at `error` with the
        // reason. A summary here would be the second line saying the same thing, or a misleading
        // one.
        if self.observe.reopen_access_log() {
            tracing::info!("access log reopened for a rotation");
        }

        let config = match self.source.load() {
            Ok(config) => config,
            // `Source::load` reports the same three failures `serve` refuses at startup: an
            // unreadable file, a bad override, and a configuration that parses and does not
            // validate. All of them are *refusals* here — nothing is installed — which is the only
            // safe direction. A reload that half-applied a file would leave the operator unable to
            // tell which half took effect.
            Err(err) => {
                tracing::error!(%err, "reload refused: the configuration was not accepted");
                return;
            }
        };

        // The site table, with the command line replayed, exactly as `serve` built the first one.
        // Built before anything is installed, so a table that cannot be built is a refusal rather
        // than a half-applied reload.
        let document_root = match &self.document_root_flag {
            Some(root) => absolute_document_root(root),
            None => absolute_document_root(&resolve_document_root(None, &config)),
        };
        let sites = Sites::from_config_with(
            &config,
            &document_root,
            self.front_controller_flag.as_deref(),
        );

        let generation = self.registry.generation() + 1;
        // The gRPC grants are rebuilt from the same file and installed in the same swap as the site
        // table: a route names a backend and a grant says whether that backend may serve a service,
        // so a reload that installed one without the other would be half-applied by definition.
        let grpc_grants = Arc::new(config.grpc_grants_all());
        // And the error pages, in the same swap for the same reason: a page is chosen by the status
        // this server answers, so it is part of how a request is answered rather than a table beside
        // the site one. The paths are resolved here because the directory the file was read from is
        // the only thing a reload knows and a request must not.
        let error_pages = resolve_error_pages(&sites, &self.source.dir());
        // The sendfile allow-list is resolved independently of the tables above, so a root that no
        // longer exists leaves the sites, grants and pages reloaded and **keeps the previous list**
        // rather than turning the feature off as a side effect of an unrelated edit. `None` here
        // would be exactly that, which is why the failure is reported and not passed through.
        let sendfile = match resolve_sendfile(&config, &self.source.dir()) {
            Ok(policy) => policy,
            Err(reason) => {
                tracing::error!(
                    %reason,
                    "the sendfile allow-list was not replaced; the previous one is still in force"
                );
                self.sendfile.load().as_ref().as_ref().cloned()
            }
        };
        // **The cache policy, rebuilt from the same file — and a file that fails to resolve it keeps the previous
        // policy.** The stores are not touched: they are the process's, allocated once, and this only moves which rules
        // govern them. A refused policy is reported rather than passed through, because `None` would silently turn
        // caching off as a side effect of an unrelated edit.
        let cache = match volucer_core::cache::SiteCache::from_config(&config) {
            Ok(cache) => {
                // **A pool this process never allocated is named, because nothing else fails.** A reload that turns
                // `[server.cache] enabled` on, or that moves a site onto a pool the plan did not allocate at startup,
                // resolves a policy whose store does not exist — every request is then served uncached and every
                // metric stays at zero, which reads as a cache that is working and finding nothing. The plan itself is
                // restart-only and this is the line that says so in the one case where the operator would not
                // otherwise know.
                let missing = self.pools.unallocated(&cache);
                if !missing.is_empty() {
                    tracing::error!(
                        pools = missing.join(", "),
                        "this configuration enables caching in pools this process never allocated, so those sites \
                         will be served uncached until a restart: `[server.cache.pools]` and `enabled` are allocated \
                         once, at startup"
                    );
                }
                Some(cache)
            }
            Err(reason) => {
                tracing::error!(
                    %reason,
                    "the cache policy was not replaced; the previous one is still in force"
                );
                None
            }
        };
        let _previous = self.registry.apply_with_cache(
            sites,
            grpc_grants,
            error_pages,
            sendfile.clone(),
            cache,
        );
        let _replaced = self.sendfile.replace(sendfile);
        tracing::info!(
            generation,
            source = %self.source.describe(),
            document_root = %document_root.display(),
            sites = config.sites.len(),
            "configuration reloaded"
        );

        // The rate limit, third and independent of both tables above — the same ordering rule the
        // certificates get, and for the same reason: a limit that cannot be built must not take the
        // sites with it, and it is reported rather than silently kept.
        match config.server.rate_limiter() {
            Ok(policy) => {
                let carried = self.rate_limit.replace(policy);
                if carried {
                    tracing::info!(
                        "the rate limit was replaced; every tracked caller keeps the tokens it had"
                    );
                } else {
                    tracing::info!(
                        "the rate limit was replaced and starts from empty buckets — the key mode or \
                         the header changed, so no existing caller's bucket could be carried over"
                    );
                }
            }
            Err(reason) => tracing::error!(
                %reason,
                "the rate limit was not replaced; the previous one is still limiting"
            ),
        }

        // The access list, beside the rate limit and replaced by the same rule: a list that cannot be
        // built must not take the tables above it with it, so it is reported rather than silently
        // kept. Nothing is carried across — an address list is not a running total — so the only
        // outcome worth a line is that it changed.
        match config.server.access_policy() {
            Ok(policy) => {
                let rules = policy.as_ref().map_or(0, |policy| policy.rules().len());
                self.access.replace(policy);
                if rules == 0 {
                    tracing::info!("the access list was replaced; no rule is configured, so every client is admitted");
                } else {
                    tracing::info!(rules, "the access list was replaced");
                }
            }
            Err(reason) => tracing::error!(
                %reason,
                "the access list was not replaced; the previous one is still admitting or refusing"
            ),
        }

        // Certificates are a second, independent table. Refreshed after the sites so that a
        // certificate that cannot be read leaves the *sites* reloaded and the certificates as they
        // were — one table refusing must not take the other with it, and both are whole-or-nothing
        // on their own.
        //
        // This runs even when ACME manages some of the deployment's certificates, and the **merge
        // inside `refresh`** is what makes that safe. It used to be skipped, because a rebuild from
        // the configuration alone would replace an issued certificate with a placeholder;
        // now the rebuild keeps what was issued and re-reads what is named. Skipping would have been
        // simpler and wrong in the other direction: a site's own `[sites.x.tls]` PEM *is* in the
        // configuration, and a renewal of it has to be picked up.
        if let Some(resolver) = &self.tls {
            match resolver.refresh(&volucer_http::CertificateSet::from_config(&config)) {
                Ok(_) => tracing::info!("certificate table refreshed"),
                Err(err) => {
                    tracing::error!(%err, "the certificate table was not replaced; the previous one is still serving")
                }
            }
        }

        // The worker-control grant, fourth and independent of the three above. An ungranted method
        // makes its route 404 on the next request; a granted one makes it answer. The validation that
        // refuses a wildcard `[status] listen` beside `workers.reset` ran when the file was read, so
        // this cannot open a mutation surface at an address the deployment would not have been
        // allowed to start with.
        //
        // A **removed** `[status]` table closes the gate, because the grant it carried is gone — the
        // routes are the grant's, and the grant is the table's. `listen` is restart-only, which is why
        // the listener itself survives; only the surface it used to expose does not.
        let granted = match &config.status {
            Some(status) => worker_grant(status),
            None => volucer_http::WorkerGrant::NONE,
        };
        let was = self.reset_gate.set(granted);
        if was != granted {
            tracing::info!(
                list = granted.list,
                reset = granted.reset,
                restart = granted.restart,
                "this reload changed the worker-control routes: {} list, {} reset, {} restart",
                if granted.list { "granted" } else { "removed" },
                if granted.reset { "granted" } else { "removed" },
                if granted.restart {
                    "granted"
                } else {
                    "removed"
                }
            );
        }

        // **The cache-control surface, fifth and independent of the four above.** Both halves move here, and both
        // have to: the grant says which routes exist, and `soft_purge` says what a purge does when the caller states
        // no mode. Moving one without the other would be a route that answers in the mode the previous file asked
        // for — a setting that looks applied and is not, which is the failure this whole list exists to prevent.
        //
        // The *stores* are not here and must not be: they own bytes and are allocated once, which is why
        // `[server.cache.pools]` is restart-only and why this only moves what governs them. A removed `[status]`
        // table closes the surface, for the reason the worker routes close: the grant is the table's, so a table that
        // is gone grants nothing.
        let settings = cache_settings(&config);
        let was = self.cache_gate.set(settings);
        if was != settings {
            tracing::info!(
                read = settings.grant.read,
                purge = settings.grant.purge,
                ban = settings.grant.ban,
                soft_purge = settings.soft_purge,
                "this reload changed the cache-control surface: {} GET /cache, {} POST /cache/purge, {} the ban \
                 routes, and an unstated purge mode is now {}",
                if settings.grant.read {
                    "granted"
                } else {
                    "removed"
                },
                if settings.grant.purge {
                    "granted"
                } else {
                    "removed"
                },
                if settings.grant.ban {
                    "granted"
                } else {
                    "removed"
                },
                if settings.soft_purge { "soft" } else { "hard" }
            );
        }

        // **The pair-control surfaces, sixth and independent of the five above.** `[status] allow`
        // decides which of the routes exist per kind, and both directions matter: a granted switch
        // makes `POST /<kind>/switch` answer on the next request, and a withdrawn one makes it a 404 —
        // the same rail the worker and cache grants follow, and the reason a deployment can close a
        // cut-over surface without restarting a serving process.
        //
        // The *sides* are not here and must not be: a side is a process and a client, both of which are
        // restart-only, and `active` is deliberately not reloadable either — see the key's own note.
        // What moves here is only the gate.
        for (kind, _) in self.pair_gates.set(config.status.as_ref()) {
            let granted = self.pair_gates.get(kind).routes();
            tracing::info!(
                %kind,
                read = granted.read,
                switch = granted.switch,
                "this reload changed the pair-control surface: {} GET /{kind}, {} POST /{kind}/switch",
                if granted.read { "granted" } else { "removed" },
                if granted.switch {
                    "granted"
                } else {
                    "removed"
                }
            );
        }

        for line in restart_only() {
            tracing::info!("{line}");
        }
    }
}

/// The settings a reload cannot honour, and the reason.
///
/// Named rather than discovered, which is the lesson of the TLS work: a setting the implementation
/// cannot apply has to be *stated*, or the operator finds out from behaviour instead — and a
/// reload that appears to have worked is worse than one that refused.
///
/// Returned as lines so the same text is what `serve` logs and what a test can assert on, rather
/// than a message assembled at the call site.
pub fn restart_only() -> Vec<&'static str> {
    vec![
        "a reload does not change: listener addresses (the sockets are already bound)",
        "a reload does not deploy application code: a worker keeps the code it loaded when it booted, so send SIGUSR2 (or run `volucer workers restart`) to replace the processes — SIGHUP only re-reads this file",
        "a reload does not change: backends, their commands and worker counts (the processes are running)",
        "a reload does not change: an attach backend's `command` (it started a master, and that master is still the one serving; a sweep is what starts a successor)",
        "a reload does not change: [server.env] and a backend's env (the processes are already running with the old values, so a reload would leave a replacement worker on the new ones and its siblings on the old)",
        "a reload does not change: [server.tls] min_version, alpn, client_ca and require_client_cert (the rustls ServerConfig is built once)",
        "a reload does not change: [server.http3] listen, idle_timeout and max_field_section_size (the QUIC endpoint and the h3 settings are built once, so a new address, timeout or header cap is a new socket)",
        "a reload does not change: [server.proxy] (whose forwarded headers are believed is a statement about this deployment's topology, not about a request)",
        "a reload does not change: [server] max_connections_per_ip, header_read_timeout, http2_keepalive_interval, http2_keepalive_timeout, body_read_timeout, send_timeout and proxy_protocol (the accept loop's counters, each connection's timeouts and the header reader are chosen when a connection is accepted)",
        "a reload does not change: [server.access_log] and [sites.<name>.access_log] path, format, template and request_id_header (SIGHUP closes and reopens every log a rotation moved, but the destination and format are chosen at startup)",
        "a reload does not change: [server.cache.pools], max_bytes, driver and shards (the stores are allocated once and own bytes, so replacing one would empty it — the cache *rules* and bypass tables are reloadable, and `volucer check` reports which pool each site uses)",
        "a reload does not change: [status] listen (the listener is bound, so a new address is a new socket)",
        "a reload does not change: an upstream backend's `origin`, `origins`, `strategy`, `health`, blue/green sides and `active` — a side is a process and a client, both built once, a pool's clients and health state are built at startup, and `active` is the side a *restart* starts on. Use `POST /upstream/switch` (or `volucer upstream switch`) to move traffic in a running process; only the status grants above move on a reload",
    ]
}
/// Signal handling, split by platform because the *mechanism* is — the behaviour is not.
///
/// The two implementations are deliberately one call apiece with the same meaning: stop on
/// SIGINT/SIGTERM, and reload on whatever this platform calls "reload". Windows has no `SIGHUP`
/// and no equivalent, so there the only signal is a stop, and reload is unavailable — which is
/// stated here rather than left for an operator on Windows to discover.
#[cfg(unix)]
mod signals {
    use super::{Controls, Verb};
    use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM, SIGUSR1, SIGUSR2};
    use signal_hook::iterator::Signals;

    /// Stop on SIGINT/SIGTERM, reload configuration on SIGHUP, roll application code on SIGUSR2.
    ///
    /// The signal number is what makes this possible, and it is the whole reason `signal-hook` is
    /// used here rather than the `ctrlc` this crate already depends on for Windows: `ctrlc` calls
    /// one handler for every signal it registered and cannot say which arrived, so a handler that
    /// had to tell a reload from a shutdown could not be written against it. Its `termination`
    /// feature also maps SIGHUP to the shutdown callback, which is what made `kill -HUP` stop the
    /// server.
    ///
    /// # Why `SIGUSR2` and not `SIGHUP` for the roll
    ///
    /// Because the two are different deployments and conflating them would surprise every operator
    /// migrating from nginx, where `SIGHUP` is the *configuration* reload and there is no
    /// code-roll signal at all. `SIGUSR2` is what PHP-FPM-adjacent and Gunicorn-style servers use
    /// for "replace the workers with the code that is now on disk", which is exactly what this is.
    ///
    /// # `SIGUSR1` is registered *in order to be ignored*
    ///
    /// It means "reopen the log" in nginx, and a `logrotate` script written for nginx sends it, so
    /// rolling every worker on it would be wrong — but **not registering it is worse than wrong**:
    /// an unregistered signal keeps its default disposition, and the default action for `SIGUSR1` is
    /// to terminate the process. Measured: `kill -USR1` on a running server exited with code 10 and
    /// left nothing in the log. Registering it is what turns that into the warning below, which names
    /// the signal an operator probably meant.
    pub fn install(controls: Controls) -> Result<(), std::io::Error> {
        let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP, SIGUSR1, SIGUSR2])?;
        std::thread::Builder::new()
            .name("signals".into())
            .spawn(move || {
                for signal in signals.forever() {
                    match signal {
                        SIGHUP => {
                            tracing::info!("SIGHUP: reloading configuration");
                            controls.run(Verb::Reload);
                        }
                        SIGUSR2 => {
                            tracing::info!("SIGUSR2: restarting application workers");
                            controls.run(Verb::Roll);
                        }
                        SIGINT | SIGTERM => controls.run(Verb::Stop),
                        // Registered signals only, so nothing else can arrive; named rather than
                        // silently ignored so that adding one to the set above without deciding
                        // what it means is visible here. `SIGUSR1` is named on its own because an
                        // operator *will* send it, expecting nginx's meaning, and "ignoring an
                        // unhandled signal" does not say which one they probably meant.
                        SIGUSR1 => tracing::warn!(
                            "SIGUSR1: ignored. Application code is rolled with SIGUSR2 and \
                             configuration is reloaded with SIGHUP; SIGUSR1 reopens the access log, \
                             which volucer does on SIGHUP"
                        ),
                        other => tracing::warn!(signal = other, "ignoring an unhandled signal"),
                    }
                }
            })
            .map(|_| ())
    }
}

#[cfg(windows)]
mod signals {
    use super::{Controls, Verb};

    /// Stop on Ctrl-C, Ctrl-Break, console close, logoff and system shutdown — **all five are the
    /// same event here**, which is a correction to what the documentation said for a while.
    ///
    /// `ctrlc` calls one handler for every control event it registered and its public API does not
    /// say which arrived (see `ctrlc-3.5.2/src/platform/windows/mod.rs`: the OS handler releases a
    /// semaphore without inspecting the event type). So there is no Ctrl-C-versus-Ctrl-Break
    /// vocabulary to expose, and pretending otherwise would be a `match` with one arm.
    ///
    /// **This is the console path only.** A process started by the SCM has no console, and control
    /// events are never delivered to it — the SCM calls the handler the service registered instead,
    /// which is [`crate::service`]. Installing both would mean two stop paths racing for the same
    /// flag, so `main` chooses one by whether it was launched as a service.
    ///
    /// There is no reload and no roll here: Windows has neither `SIGHUP` nor `SIGUSR2`. A console
    /// deployment rolls with `volucer workers restart` and reloads by restarting, exactly as the
    /// docs say; a service deployment gets both as service controls.
    pub fn install(controls: Controls) -> Result<(), std::io::Error> {
        ctrlc::set_handler(move || controls.run(Verb::Stop)).map_err(std::io::Error::other)
    }
}
