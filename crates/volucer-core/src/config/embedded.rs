//! The `embedded_language` backend: an interpreter loaded into this process.
//!
//! This is the `mod_php` shape. There is no socket, no pipe and no frame between the front-end and
//! the interpreter: a request is handed to a native module through a C ABI and its answer comes back
//! in memory. It is the only backend here that removes the transport hop entirely, and it is worth
//! knowing what that costs before choosing it.
//!
//! # One interpreter version per process
//!
//! **This is a hard process-level limit, not a packaging preference.** An interpreter of this kind
//! owns process-global state: the module and allocator registries, the SAPI callbacks, signal and
//! timeout handlers, compile caches, thread-local resources and extension lookup. Two engines in one
//! ordinary address space would have to share all of it, and the failure mode is not a clean error —
//! it is one engine's extension resolving symbols against the other. [`Config::validate`] therefore
//! refuses a second embedded interpreter, by name, rather than letting the module fail at `start`
//! with a message about a lock.
//!
//! `dlmopen` on glibc can give two engines separate link maps, and it is not the answer: it exists on
//! Linux alone, and it does not make extension loading, signal handlers or native dependencies
//! per-engine. A deployment that needs two versions runs two listeners or uses the isolated host.
//!
//! # What it does not do
//!
//! It does not isolate crashes. An interpreter bailout, an `exit()` and a timeout are all contained
//! and arrive as a *response* — that is the ABI's job — but a native extension that segfaults takes
//! the listener with it, exactly as it would with `mod_php`. Recovery is the service manager's, and
//! [`request_scope`](BackendConfig::request_scope) reports this backend as per-request so that the
//! two facts are not confused with each other.
//!
//! [`Config::validate`]: crate::config::Config::validate

use super::*;

/// An interpreter loaded into this process as a native module.
///
/// The module is named by a path to its shared library, and the configuration this server gives it is
/// module-owned text. Its syntax belongs to the module — the PHP module reads it as `php.ini`-shaped
/// lines, another language module may read it as JSON or YAML. Everything else — which extensions
/// exist, where the document root is — is per request, exactly as it is for the CGI kinds.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbeddedLanguageConfig {
    /// The module: `volucer_php.so`, `volucer_php.dll` or `volucer_php.dylib`.
    ///
    /// An absolute path, or one relative to the configuration file's own directory. **Not a search**
    /// — a server that loaded whichever module happened to sit beside its executable would make
    /// which interpreter runs a question of the filesystem rather than of the configuration, which is
    /// the same argument `volucer-module`'s discovery makes for naming a package directory.
    pub module: String,

    /// Module-specific configuration text, passed to the module unchanged at start.
    ///
    /// The host treats this as opaque bytes with one rule: no NUL byte, because it crosses a C string
    /// boundary. Validating the syntax is the module's job — the PHP module reads `key=value` lines,
    /// and a different language module may read it as JSON or YAML. Applied *before* the engine
    /// starts because that is the only moment `PHP_INI_SYSTEM` directives can be set.
    ///
    /// `ini` remains accepted as a deprecated alias for this key, so existing configurations keep
    /// working after the rename.
    #[serde(default, alias = "ini")]
    pub config: Option<String>,

    /// A file holding module-specific configuration text, resolved relative to this configuration
    /// file's directory (an absolute path is used as written).
    ///
    /// The file's contents are passed to the module exactly as [`config`](Self::config) would be.
    /// Mutually exclusive with `config`: stating both would leave which one wins to an implicit
    /// rule, so validation refuses the pair.
    #[serde(default)]
    pub config_file: Option<String>,

    /// How many requests this interpreter may run at once.
    ///
    /// **This is the lane count, and it is not a pool of processes.** Each lane is a thread that is
    /// attached to the interpreter and executes one request at a time; the count is the concurrency
    /// ceiling, so a request beyond it waits rather than being refused or opening another interpreter
    /// — which cannot be opened.
    ///
    /// **Absent means one lane per logical CPU**, which is the only defensible default: a lane is a
    /// CPU-bound execution unit, so one per core is the number that does not oversubscribe by
    /// construction. A lane per core is *not* a lane per request, and a deployment whose application
    /// blocks on I/O inside the interpreter needs to say so — that is the one case where a larger
    /// number is right, and it is the operator's to make because nothing here can see whether the
    /// application blocks.
    ///
    /// `Option` rather than a number with a `0` default, because the two meanings a `0` could carry
    /// are not both wanted here: `workers = 0` means "size it from the machine" in another table, and
    /// a key whose `0` silently meant the same thing would be a trap for anyone who wrote it to mean
    /// "none". Absent sizes it from the machine; an explicit `0` is refused.
    #[serde(default)]
    pub lanes: Option<u32>,

    /// How long one request may take, in milliseconds.
    ///
    /// Handed to the interpreter as its own `max_execution_time`, so the deadline fires *inside* PHP
    /// where it can unwind the request and produce an error page, rather than here where the only
    /// option would be to abandon a lane that is still running. `0` is refused for that reason: it
    /// would mean "no deadline" in PHP and "no bound at all" here, and a wedged request would hold a
    /// lane for ever.
    pub request_timeout: TimeSpan,

    /// Environment variables for the interpreter's own process view.
    ///
    /// Merged under `[server] env`, like a `worker`'s, and reaching PHP as `$_ENV`/`getenv()` rather
    /// than as request variables. Kept because an application that reads a secret from the
    /// environment reads it the same way under every backend, and one that could not would make
    /// moving between them a code change.
    #[serde(default)]
    pub env: BTreeMap<String, String>,

    /// Request headers this backend must never receive from a client.
    #[serde(default)]
    pub strip_headers: Vec<String>,

    /// The call-plane services this backend's application may reach.
    ///
    /// Reached over the `[rpc]` listener, like `embedded_prefork`: the server injects the address and
    /// this backend's token into each request's environment, and the application dials it.
    #[serde(default)]
    pub services: Vec<String>,

    /// How the interpreter is driven: one request at a time, or one resident application loop.
    ///
    /// `per_request` runs PHP's whole request lifecycle — `php_request_startup()`, the script,
    /// `php_request_shutdown()` — for every HTTP request, and executes
    /// [`script_filename`](Self::script_filename) from the request's own CGI variables. It is what
    /// this backend has always done, and it is the right mode for an application that was written
    /// for `php-fpm`.
    ///
    /// `worker` boots [`entrypoint`](Self::entrypoint) **once per lane**, inside one resident PHP
    /// request, and the script loops over requests itself:
    ///
    /// ```php
    /// while (($envelope = \Volucer\Worker\take_request()) !== null) {
    ///     \Volucer\Worker\send_response(200, [], $kernel->handle($envelope));
    /// }
    /// ```
    ///
    /// The difference is not a transport — both are in-process and pay no hop. It is that the
    /// application's bootstrap (autoload, framework container, routes) runs **once per lane instead
    /// of once per request**. That is where most of a PHP request's cost lives, which is why this is
    /// the mode worth measuring.
    ///
    /// Absent means `per_request`, so an existing configuration keeps its meaning.
    #[serde(default)]
    pub mode: EmbeddedMode,

    /// The worker entrypoint, required by and only meaningful in `mode = "worker"`.
    ///
    /// Absolute, or relative to the configuration file's directory — the same rule
    /// [`module`](Self::module) follows, for the same reason: which script runs should be a fact
    /// about the configuration rather than about where the process was started.
    ///
    /// Separate from `script_filename`, which is a CGI variable naming the script for *this*
    /// request. A worker's entrypoint is chosen once, by the operator, and does not change.
    #[serde(default)]
    pub entrypoint: Option<String>,

    /// The interpreter version this configuration is meant to run, e.g. `"8.5.13"`.
    ///
    /// Optional, and absent means "whatever the module is" — which is the right default for a
    /// development checkout and the wrong one for a deployment, because both failures it catches are
    /// silent until a page is already broken:
    ///
    /// - **The wrong package is installed.** `module` is a path, so a plugin directory replaced by a
    ///   different version loads cleanly and serves requests with an engine nobody chose.
    /// - **The right package is installed beside the wrong extensions.** `extension_dir` in
    ///   [`config`](Self::config) names a directory of shared objects compiled against one module API. An
    ///   engine built against another will fail to load them, or — worse, for an extension that
    ///   resolves Zend symbols — load them against the wrong engine.
    ///
    /// Checked as an **exact** match against what the module reports, not a prefix: `"8.5"` would
    /// accept `8.5.13` and `8.5.1` alike, and a plugin package pins the full version precisely
    /// because an extension cannot tell those two apart. Refused at startup, before the engine is
    /// initialized, because one engine per process means a wrong one that started cannot be replaced
    /// without restarting the listener.
    #[serde(default)]
    pub expect_version: Option<String>,

    /// The Zend module API the extensions in this package were built against, e.g. `20250925`.
    ///
    /// The number that actually decides whether an extension loads: `php -i` reports it as "Zend
    /// Module Api", and a plugin package's own build knows it. Set together with
    /// [`expect_version`](Self::expect_version) — the version says which interpreter an operator
    /// meant, and this says which one its extensions were compiled for.
    #[serde(default)]
    pub expect_module_api: Option<u32>,
}

/// A named embedded interpreter module, declared once and shared by one or more backends.
///
/// The module holds the engine-level settings: which shared library to load, the module
/// configuration applied before the engine starts, and the identity expectations checked against
/// it. A backend references it with `module = "<name>"` and keeps only its own pool settings
/// (`mode`, `entrypoint`, `lanes`, `request_timeout`, `services`, ...).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleConfig {
    /// The module shared library, absolute or relative to the configuration directory.
    pub path: String,

    /// Module-specific configuration text, passed to the module unchanged at start.
    #[serde(default, alias = "ini")]
    pub config: Option<String>,

    /// A file holding module-specific configuration text, resolved against the configuration directory.
    #[serde(default)]
    pub config_file: Option<String>,

    /// The exact interpreter version this module must report.
    #[serde(default)]
    pub expect_version: Option<String>,

    /// The Zend module API the extensions in this package were built against.
    #[serde(default)]
    pub expect_module_api: Option<u32>,
}

impl ModuleConfig {
    /// Check everything about a module table entry that does not need the module loaded.
    ///
    /// # Errors
    ///
    /// A sentence naming the key and the reason.
    pub fn validate(&self, name: &str) -> std::result::Result<(), String> {
        EngineSettings {
            reference: Some(name),
            path: &self.path,
            config: self.config.as_deref(),
            config_file: self.config_file.as_deref(),
            expect_version: self.expect_version.as_deref(),
            expect_module_api: self.expect_module_api,
        }
        .validate_engine(&format!("modules.{name}"))
    }
}

/// The engine-level settings a backend resolves to, either from `[modules.<name>]` or inline.
#[derive(Debug, Clone, Copy)]
pub struct EngineSettings<'a> {
    /// The `[modules.<name>]` key when the backend references one; `None` for inline settings.
    pub reference: Option<&'a str>,
    pub path: &'a str,
    pub config: Option<&'a str>,
    pub config_file: Option<&'a str>,
    pub expect_version: Option<&'a str>,
    pub expect_module_api: Option<u32>,
}

impl<'a> EngineSettings<'a> {
    /// The inline engine settings of an `embedded_language` backend.
    #[must_use]
    pub fn inline_language(config: &'a EmbeddedLanguageConfig) -> Self {
        Self {
            reference: None,
            path: &config.module,
            config: config.config.as_deref(),
            config_file: config.config_file.as_deref(),
            expect_version: config.expect_version.as_deref(),
            expect_module_api: config.expect_module_api,
        }
    }

    /// The inline engine settings of an `embedded_prefork` backend.
    #[must_use]
    pub fn inline_prefork(config: &'a EmbeddedPreforkConfig) -> Self {
        Self {
            reference: None,
            path: &config.module,
            config: config.config.as_deref(),
            config_file: config.config_file.as_deref(),
            expect_version: config.expect_version.as_deref(),
            expect_module_api: config.expect_module_api,
        }
    }

    /// Check the engine-level fields: module path, config text/file, and identity expectations.
    ///
    /// # Errors
    ///
    /// A sentence naming the key and the reason.
    pub fn validate_engine(&self, what: &str) -> std::result::Result<(), String> {
        if self.path.trim().is_empty() {
            let key = if self.reference.is_some() {
                "path"
            } else {
                "module"
            };
            return Err(format!(
                "{what}.{key} is empty; name the language module to load, for example \
                 \"plugins/php-8.5/volucer_php.so\""
            ));
        }
        if self.config.is_some() && self.config_file.is_some() {
            return Err(format!(
                "{what} sets both `config` and `config_file`; state the module configuration once, \
                 either inline or in a file"
            ));
        }
        if let Some(config) = self.config {
            if config.contains('\0') {
                return Err(format!(
                    "{what}.config contains a NUL byte, which cannot be passed to the interpreter"
                ));
            }
        }
        if let Some(path) = self.config_file {
            if path.trim().is_empty() {
                return Err(format!(
                    "{what}.config_file is empty; remove the key or name the file holding the \
                     module configuration"
                ));
            }
            if path.contains('\0') {
                return Err(format!("{what}.config_file contains a NUL byte"));
            }
        }
        // The expectations are compared against an `int` the module reports...
        if let Some(api) = self.expect_module_api {
            if i32::try_from(api).is_err() {
                return Err(format!(
                    "{what}.expect_module_api is {api}, which is larger than the module API number \
                     an interpreter reports; a Zend module API is a date such as 20250925"
                ));
            }
        }
        if let Some(version) = self.expect_version {
            let version = version.trim();
            if version.is_empty() {
                return Err(format!(
                    "{what}.expect_version is empty; name the exact interpreter version this module \
                     must be, for example \"8.5.13\", or remove the key to accept whatever is \
                     installed"
                ));
            }
            if version.len() < 5 || version.matches('.').count() != 2 {
                return Err(format!(
                    "{what}.expect_version is {version:?}, which is not a full version; this is \
                     compared exactly, so name all three parts, for example \"8.5.13\""
                ));
            }
        }
        Ok(())
    }

    /// The module path, resolved against the configuration directory.
    #[must_use]
    pub fn module_path(&self, base_dir: &std::path::Path) -> std::path::PathBuf {
        resolve_module_path(self.path, base_dir)
    }

    /// The module configuration file, resolved against the configuration directory.
    #[must_use]
    pub fn config_file_path(&self, base_dir: &std::path::Path) -> Option<std::path::PathBuf> {
        self.config_file
            .map(|path| resolve_config_file(path, base_dir))
    }

    /// The module configuration text: inline `config`, or the contents of `config_file`.
    pub fn resolved_config(
        &self,
        base_dir: &std::path::Path,
    ) -> std::result::Result<String, String> {
        if let Some(path) = self.config_file_path(base_dir) {
            return std::fs::read_to_string(&path)
                .map_err(|err| format!("{} could not be read: {err}", path.display()));
        }
        Ok(self.config.unwrap_or_default().to_string())
    }
}

/// Resolve a module path the way an embedded backend has always resolved it.
fn resolve_module_path(path: &str, base_dir: &std::path::Path) -> std::path::PathBuf {
    let path = std::path::Path::new(path);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let beside_the_config = base_dir.join(path);
    if beside_the_config.is_file() {
        return beside_the_config;
    }
    std::path::absolute(path).unwrap_or(beside_the_config)
}

/// Resolve a module configuration file against the configuration directory.
fn resolve_config_file(path: &str, base_dir: &std::path::Path) -> std::path::PathBuf {
    let path = std::path::Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base_dir.join(path)
    }
}

/// The `embedded_prefork` backend: an NTS interpreter in each forked worker process.
///
/// The configuration is the same as [`EmbeddedLanguageConfig`] with one process-level difference:
/// the interpreter is non-thread-safe, the manager boots it once and forks `processes` workers,
/// and each worker serves through one interpreter. There are no lanes; the [`reactor`](Self::reactor)
/// chooses whether that interpreter shares the worker's thread with HTTP or runs in a lane thread.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbeddedPreforkConfig {
    /// The embedded interpreter module (an NTS build).
    pub module: String,

    /// Module-specific configuration text, passed to the module unchanged at start.
    ///
    /// As for [`EmbeddedLanguageConfig::config`]. `ini` remains accepted as a deprecated alias.
    #[serde(default, alias = "ini")]
    pub config: Option<String>,

    /// A file holding module-specific configuration text, resolved relative to this configuration
    /// file's directory (an absolute path is used as written).
    #[serde(default)]
    pub config_file: Option<String>,

    /// Number of forked worker processes.
    ///
    /// Required rather than defaulted: a prefork deployment must choose how many processes it
    /// wants, and there is no safe machine-derived answer when the front-end runs in each worker.
    pub processes: u32,

    /// How long one request may take, in milliseconds.
    pub request_timeout: TimeSpan,

    /// Environment variables for the interpreter's process view.
    #[serde(default)]
    pub env: BTreeMap<String, String>,

    /// Request headers this backend must never receive from a client.
    #[serde(default)]
    pub strip_headers: Vec<String>,

    /// The call-plane services this backend's application may reach.
    #[serde(default)]
    pub services: Vec<String>,

    /// How the interpreter is driven: one resident worker loop or one request at a time.
    #[serde(default)]
    pub mode: EmbeddedMode,

    /// How a forked worker drives HTTP alongside the interpreter.
    ///
    /// Absent means [`PreforkReactor::default_for`] applies: `worker` runs the two-thread layout
    /// (`threaded`), which overlaps HTTP parsing and response draining with PHP execution and
    /// measured faster once workers are saturated; `per_request` executes directly on the worker's
    /// thread (`inline`), with no lane handoff per request.
    #[serde(default)]
    pub reactor: Option<PreforkReactor>,

    /// The worker entrypoint, required by and only meaningful in `mode = "worker"`.
    #[serde(default)]
    pub entrypoint: Option<String>,

    /// The interpreter version this configuration is meant to run, e.g. `"8.5.13"`.
    #[serde(default)]
    pub expect_version: Option<String>,

    /// The Zend module API the extensions in this package were built against.
    #[serde(default)]
    pub expect_module_api: Option<u32>,
}

impl EmbeddedPreforkConfig {
    /// Check everything that can be checked without loading the module or forking.
    pub fn validate(&self, backend: &str) -> std::result::Result<(), String> {
        self.validate_fields(backend)?;
        // Inline configuration carries its engine settings on the backend; the named-module form
        // is validated on `[modules.<name>]` by `ModuleConfig::validate`.
        self.as_language().validate_engine(backend)?;
        Ok(())
    }

    /// Check the per-backend fields, leaving the engine settings to the caller.
    pub fn validate_fields(&self, backend: &str) -> std::result::Result<(), String> {
        let what = format!("backends.{backend}");
        if self.processes == 0 {
            return Err(format!(
                "{what}.processes is 0, so no request could ever be served; write at least 1"
            ));
        }
        // `services` is judged against the whole configuration by `validate_services` in
        // `validate_backend`, the single place a grant is checked.
        self.as_language().validate_fields(backend)?;
        Ok(())
    }

    /// The shared embedded validation view.
    #[must_use]
    pub fn as_language(&self) -> EmbeddedLanguageConfig {
        EmbeddedLanguageConfig {
            module: self.module.clone(),
            config: self.config.clone(),
            config_file: self.config_file.clone(),
            lanes: Some(1),
            request_timeout: self.request_timeout,
            env: self.env.clone(),
            strip_headers: self.strip_headers.clone(),
            services: self.services.clone(),
            mode: self.mode,
            entrypoint: self.entrypoint.clone(),
            expect_version: self.expect_version.clone(),
            expect_module_api: self.expect_module_api,
        }
    }

    #[must_use]
    pub fn request_timeout(&self) -> std::time::Duration {
        self.request_timeout.as_duration()
    }

    #[must_use]
    pub fn mode(&self) -> EmbeddedMode {
        self.as_language().mode
    }

    #[must_use]
    pub fn reactor(&self) -> PreforkReactor {
        self.reactor
            .unwrap_or_else(|| PreforkReactor::default_for(self.mode))
    }

    #[must_use]
    pub fn is_application_scoped(&self) -> bool {
        self.mode().is_application_scoped()
    }

    #[must_use]
    pub fn module_path(&self, base_dir: &std::path::Path) -> std::path::PathBuf {
        self.as_language().module_path(base_dir)
    }

    /// The module configuration path, resolved against a directory.
    #[must_use]
    pub fn config_file_path(&self, base_dir: &std::path::Path) -> Option<std::path::PathBuf> {
        self.as_language().config_file_path(base_dir)
    }

    /// The module configuration text: inline `config`, or the contents of `config_file`.
    pub fn resolved_config(
        &self,
        base_dir: &std::path::Path,
    ) -> std::result::Result<String, String> {
        self.as_language().resolved_config(base_dir)
    }

    #[must_use]
    pub fn resolve_entrypoint(
        &self,
        base_dir: &std::path::Path,
        entrypoint: &str,
    ) -> std::path::PathBuf {
        self.as_language().resolve_entrypoint(base_dir, entrypoint)
    }
}

/// How a forked `embedded_prefork` worker drives the HTTP runtime alongside the interpreter.
///
/// This choice exists only on `embedded_prefork`: `embedded_language` always keeps its HTTP
/// runtime and interpreter lanes on separate threads, because its lanes are independent per-core
/// execution units. A prefork worker is a whole process with one NTS engine, so it can either
/// share that one engine's thread with the HTTP runtime (`inline`) or keep the two-thread layout
/// (`threaded`).
///
/// The key is deliberately undocumented and no default is fixed on the enum: the mode decides.
/// `worker` uses `threaded`, which overlaps HTTP parsing and response draining with PHP
/// execution; `per_request` uses `inline`, which runs the request on the runtime thread with no
/// lane handoff. See [`PreforkReactor::default_for`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PreforkReactor {
    /// One thread per worker: the HTTP runtime is driven from inside `take_request` while PHP
    /// waits for the next request, and `per_request` executes directly on the runtime thread.
    Inline,
    /// Two threads per worker: a current-thread HTTP runtime and a separate interpreter lane.
    ///
    /// It keeps HTTP parsing and response draining running while PHP executes a request, which
    /// helps mixed static/PHP traffic or slow responses, and pays one thread handoff per request.
    Threaded,
}

impl PreforkReactor {
    /// The reactor a mode runs when the configuration does not name one.
    ///
    /// `worker` runs the two-thread layout: interleaved measurements put it ahead at `c=256` and
    /// `c=384` on every published endpoint once workers are saturated. `per_request` runs inline:
    /// the interpreter is entered on the runtime thread itself, with no lane and no handoff, which
    /// measured ahead of the two-thread layout on every route.
    #[must_use]
    pub fn default_for(mode: EmbeddedMode) -> Self {
        match mode {
            EmbeddedMode::Worker => PreforkReactor::Threaded,
            EmbeddedMode::PerRequest => PreforkReactor::Inline,
        }
    }
}

/// Which way this backend drives the interpreter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddedMode {
    /// A complete PHP request lifecycle per HTTP request. The `php-fpm` model.
    #[default]
    PerRequest,
    /// One resident PHP request per lane, looping over HTTP requests. The `worker` model.
    Worker,
}

impl EmbeddedMode {
    /// The phrase `volucer check` prints for this mode.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            EmbeddedMode::PerRequest => "per_request (a full request lifecycle per HTTP request)",
            EmbeddedMode::Worker => "worker (the entrypoint boots once per lane and loops)",
        }
    }

    /// Whether this mode runs the application's bootstrap once per lane rather than once per
    /// request.
    #[must_use]
    pub fn is_application_scoped(self) -> bool {
        matches!(self, EmbeddedMode::Worker)
    }
}

impl Config {
    /// Resolve an `embedded_language` backend's engine settings, named module or inline.
    ///
    /// # Errors
    ///
    /// A sentence naming the backend and the conflicting keys when a backend references
    /// `[modules.<name>]` and also carries engine-level keys of its own.
    pub fn engine_settings_for_language<'a>(
        &'a self,
        backend: &str,
        config: &'a EmbeddedLanguageConfig,
    ) -> std::result::Result<EngineSettings<'a>, String> {
        self.engine_settings(
            backend,
            &config.module,
            config.config.as_deref(),
            config.config_file.as_deref(),
            config.expect_version.as_deref(),
            config.expect_module_api,
        )
    }

    /// Resolve an `embedded_prefork` backend's engine settings, named module or inline.
    pub fn engine_settings_for_prefork<'a>(
        &'a self,
        backend: &str,
        config: &'a EmbeddedPreforkConfig,
    ) -> std::result::Result<EngineSettings<'a>, String> {
        self.engine_settings(
            backend,
            &config.module,
            config.config.as_deref(),
            config.config_file.as_deref(),
            config.expect_version.as_deref(),
            config.expect_module_api,
        )
    }

    fn engine_settings<'a>(
        &'a self,
        backend: &str,
        module: &'a str,
        config: Option<&'a str>,
        config_file: Option<&'a str>,
        expect_version: Option<&'a str>,
        expect_module_api: Option<u32>,
    ) -> std::result::Result<EngineSettings<'a>, String> {
        if let Some(named) = self.modules.get(module) {
            let mut inline = Vec::new();
            if config.is_some() {
                inline.push("config");
            }
            if config_file.is_some() {
                inline.push("config_file");
            }
            if expect_version.is_some() {
                inline.push("expect_version");
            }
            if expect_module_api.is_some() {
                inline.push("expect_module_api");
            }
            if !inline.is_empty() {
                return Err(format!(
                    "backends.{backend} references [modules.{module}] and also sets {}; move the \
                     module settings into [modules.{module}], or remove the reference and keep \
                     them inline",
                    inline.join(", ")
                ));
            }
            return Ok(EngineSettings {
                reference: Some(module),
                path: &named.path,
                config: named.config.as_deref(),
                config_file: named.config_file.as_deref(),
                expect_version: named.expect_version.as_deref(),
                expect_module_api: named.expect_module_api,
            });
        }
        Ok(EngineSettings {
            reference: None,
            path: module,
            config,
            config_file,
            expect_version,
            expect_module_api,
        })
    }
}

impl EmbeddedLanguageConfig {
    /// Check everything that can be checked without loading the module.
    ///
    /// # Errors
    ///
    /// A sentence naming the key and the reason.
    pub fn validate(&self, backend: &str) -> std::result::Result<(), String> {
        self.validate_fields(backend)?;
        self.validate_engine(backend)?;
        Ok(())
    }

    /// Check the inline engine-level fields (module path, config, expectations).
    ///
    /// Used for an inline backend; a backend referencing `[modules.<name>]` leaves these to
    /// [`ModuleConfig::validate`].
    pub fn validate_engine(&self, backend: &str) -> std::result::Result<(), String> {
        let settings = EngineSettings::inline_language(self);
        settings.validate_engine(&format!("backends.{backend}"))
    }

    /// Check the per-backend fields: deadline, lanes, environment, and mode/entrypoint.
    pub fn validate_fields(&self, backend: &str) -> std::result::Result<(), String> {
        let what = format!("backends.{backend}");
        if self.request_timeout.is_zero() {
            return Err(format!(
                "{what}.request_timeout is {}, which would leave a request with no deadline \
                 while holding an interpreter lane for ever; write a span such as \"30s\"",
                self.request_timeout
            ));
        }
        if self.lanes == Some(0) {
            // Refused rather than read as "one per core", because that is what *absent* already means
            // and a key whose `0` silently meant the same thing would be a trap for an operator who
            // wrote it expecting "none".
            return Err(format!(
                "{what}.lanes is 0, so no request could ever be served; remove the key for one lane \
                 per logical CPU, which is the default"
            ));
        }
        crate::env::check_env_table(&format!("{what}.env"), &self.env)?;

        // The mode decides which script runs and where it comes from, so the two keys have to agree
        // before anything is loaded. Both mismatches are refusals rather than warnings: an operator
        // who set `entrypoint` and left `mode` default got the per-request path silently, serving
        // their application one request at a time with a bootstrap each — which works, and is
        // exactly the problem they were trying to fix.
        match self.mode {
            EmbeddedMode::Worker => {
                let Some(entrypoint) = self.entrypoint.as_deref().map(str::trim) else {
                    return Err(format!(
                        "{what}.mode is \"worker\" but {what}.entrypoint is not set; name the script \
                         that boots the application and loops, for example \"public/worker.php\""
                    ));
                };
                if entrypoint.is_empty() {
                    return Err(format!(
                        "{what}.entrypoint is empty; name the script that boots the application and \
                         loops"
                    ));
                }
                if entrypoint.contains('\0') {
                    return Err(format!(
                        "{what}.entrypoint contains a NUL byte, which cannot be passed to the \
                         interpreter"
                    ));
                }
            }
            EmbeddedMode::PerRequest => {
                if self.entrypoint.is_some() {
                    return Err(format!(
                        "{what}.entrypoint is set but {what}.mode is \"per_request\", where the \
                         script comes from each request's SCRIPT_FILENAME; set mode = \"worker\" or \
                         remove the key"
                    ));
                }
            }
        }

        Ok(())
    }

    /// The request deadline, resolved once rather than per request.
    #[must_use]
    pub fn request_timeout(&self) -> std::time::Duration {
        self.request_timeout.as_duration()
    }

    /// The lane count, with absent — one per logical CPU — resolved.
    #[must_use]
    pub fn lane_count(&self) -> usize {
        match self.lanes {
            Some(lanes) => lanes as usize,
            None => std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
        }
    }

    /// The module, resolved against a directory — usually the one holding the configuration file.
    ///
    /// # Why a shared library needs its own rule
    ///
    /// Every other path in this file is a *data* path, and the rule for those is "absolute, or joined to
    /// the configuration's directory". A module is different: the platform loader gives a bare relative
    /// name its own meaning — the library search path on Unix, the working directory on Windows — and a
    /// server whose interpreter depended on `LD_LIBRARY_PATH` would have a deployment where editing the
    /// environment changed which PHP version runs.
    ///
    /// So the result is always absolute. An absolute setting is used as written; a relative one is joined
    /// to `base_dir` when that names a file, and otherwise made absolute against the working directory.
    /// The last case is not an error: the loader's own message names the path it could not open, and it
    /// is more useful than a second refusal here would be.
    #[must_use]
    pub fn module_path(&self, base_dir: &std::path::Path) -> std::path::PathBuf {
        resolve_module_path(&self.module, base_dir)
    }

    /// A worker entrypoint, resolved against a directory — the same rule
    /// [`module_path`](Self::module_path) follows, and for the same reason.
    ///
    /// # Why this does not check that the file exists
    ///
    /// The module reports which path it could not compile, with its own explanation, at start. A second
    /// refusal here would have to guess between "the operator wrote the wrong path" and "the path is
    /// right and PHP could not read it", and it would replace the useful message with a less useful one.
    #[must_use]
    pub fn resolve_entrypoint(
        &self,
        base_dir: &std::path::Path,
        entrypoint: &str,
    ) -> std::path::PathBuf {
        let path = std::path::Path::new(entrypoint);
        if path.is_absolute() {
            return path.to_path_buf();
        }
        let beside_the_config = base_dir.join(path);
        if beside_the_config.is_file() {
            return beside_the_config;
        }
        std::path::absolute(path).unwrap_or(beside_the_config)
    }

    /// The module configuration path, resolved against a directory — usually the one holding the
    /// configuration file.
    #[must_use]
    pub fn config_file_path(&self, base_dir: &std::path::Path) -> Option<std::path::PathBuf> {
        self.config_file
            .as_deref()
            .map(|path| resolve_config_file(path, base_dir))
    }

    /// The module configuration text: inline `config`, or the contents of `config_file`.
    ///
    /// Returns an error naming the file when it cannot be read.
    pub fn resolved_config(
        &self,
        base_dir: &std::path::Path,
    ) -> std::result::Result<String, String> {
        EngineSettings::inline_language(self).resolved_config(base_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(extra: &str) -> EmbeddedLanguageConfig {
        let text = format!(
            r#"
module = "plugins/php-8.5/volucer_php.so"
request_timeout = "30s"
{extra}
"#
        );
        toml::from_str(&text).expect("the fixture parses")
    }

    #[test]
    fn a_minimal_table_is_accepted() {
        let config = config("");
        assert!(config.validate("app").is_ok());
        assert_eq!(config.lanes, None, "the default is resolved, not stored");
        assert_eq!(config.lane_count(), {
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
        });
    }

    #[test]
    fn an_explicit_lane_count_is_used_as_written() {
        let config = config("lanes = 16");
        assert_eq!(config.lane_count(), 16);
    }

    #[test]
    fn a_stated_version_must_be_a_full_one_because_the_check_is_exact() {
        for accepted in ["8.5.13", "8.3.31"] {
            let table = config(&format!("expect_version = \"{accepted}\""));
            assert!(
                table.validate("app").is_ok(),
                "{accepted:?} should be accepted"
            );
        }
        // A minor is refused rather than treated as a prefix. `"8.5"` would accept 8.5.1 and 8.5.13
        // alike, and those are the two an extension cannot tell apart — which is the whole reason a
        // plugin package pins the full version.
        for refused in ["8.5", "8", "", "eight"] {
            let table = config(&format!("expect_version = \"{refused}\""));
            let error = table.validate("app").unwrap_err();
            assert!(
                error.contains("expect_version"),
                "{refused:?} should be refused by name, got {error}"
            );
        }
    }

    #[test]
    fn a_module_api_that_cannot_cross_as_an_int_is_refused() {
        let table = config(&format!("expect_module_api = {}", u32::MAX));
        let error = table.validate("app").unwrap_err();
        assert!(error.contains("expect_module_api"), "{error}");

        // A real one is a date, and the number the ABI carries.
        let table = config("expect_module_api = 20250925");
        assert!(table.validate("app").is_ok());
    }

    #[test]
    fn a_zero_lane_count_is_refused_by_name() {
        let error = config("lanes = 0").validate("app").unwrap_err();
        assert!(error.contains("backends.app.lanes"), "{error}");
    }

    #[test]
    fn a_request_timeout_is_required_and_must_be_nonzero() {
        // The fixture already sets a good value, so a zero needs its own text: a duplicate key is a
        // parse error rather than an override.
        let text = "module = \"m.so\"\nrequest_timeout = \"0s\"\n";
        let config: EmbeddedLanguageConfig = toml::from_str(text).unwrap();
        let error = config.validate("app").unwrap_err();
        assert!(error.contains("request_timeout"), "{error}");

        let missing: std::result::Result<EmbeddedLanguageConfig, _> =
            toml::from_str("module = \"m.so\"\n");
        assert!(
            missing.is_err(),
            "the deadline has no default, because every candidate is a guess"
        );
    }

    #[test]
    fn an_empty_module_path_is_refused() {
        let text = "module = \"  \"\nrequest_timeout = \"1s\"\n";
        let config: EmbeddedLanguageConfig = toml::from_str(text).unwrap();
        let error = config.validate("app").unwrap_err();
        assert!(error.contains("module"), "{error}");
    }

    #[test]
    fn services_are_accepted_and_judged_against_the_whole_configuration() {
        // The type-level check does not judge names; `validate_services` does, with the [rpc] table
        // and the stores in view.
        assert!(config("services = [\"kv\"]").validate("app").is_ok());
    }

    #[test]
    fn config_accepts_module_owned_syntax() {
        // `not a directive` is PHP's rule to enforce, not the host's: the host passes the text
        // through and refuses only what cannot cross the C ABI boundary.
        let table = config(r#"config = "not a directive""#);
        assert!(table.validate("app").is_ok());
        assert_eq!(table.config.as_deref(), Some("not a directive"));
    }

    #[test]
    fn the_deprecated_ini_alias_still_populates_config() {
        let table = config(r#"ini = "; a comment\n\nopcache.enable=1\n""#);
        assert!(table.validate("app").is_ok());
        assert_eq!(
            table.config.as_deref(),
            Some("; a comment\n\nopcache.enable=1\n")
        );
    }

    #[test]
    fn config_refuses_a_nul_byte() {
        let error = config(r#"config = "a\u0000b""#)
            .validate("app")
            .unwrap_err();
        assert!(error.contains("NUL"), "{error}");
    }

    #[test]
    fn config_and_config_file_are_mutually_exclusive() {
        let error = config("config = \"a=1\"\nconfig_file = \"php.ini\"")
            .validate("app")
            .unwrap_err();
        assert!(error.contains("both `config` and `config_file`"), "{error}");
    }

    #[test]
    fn config_file_resolves_against_the_configuration_directory_and_is_read() {
        let dir = std::env::temp_dir().join(format!(
            "volucer-embedded-config-file-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create fixture");
        std::fs::write(dir.join("php-embedded.ini"), "opcache.enable=1\n").expect("write ini");

        let table = config(r#"config_file = "php-embedded.ini""#);
        assert!(table.validate("app").is_ok());
        assert_eq!(
            table.config_file_path(&dir),
            Some(dir.join("php-embedded.ini"))
        );
        assert_eq!(
            table.resolved_config(&dir).expect("readable"),
            "opcache.enable=1\n"
        );

        std::fs::remove_dir_all(&dir).expect("clean fixture");
    }

    #[test]
    fn a_config_file_that_cannot_be_read_names_its_path() {
        let dir = std::env::temp_dir().join(format!(
            "volucer-embedded-config-missing-{}",
            std::process::id()
        ));
        let table = config(r#"config_file = "absent.ini""#);
        let error = table.resolved_config(&dir).unwrap_err();
        assert!(error.contains("absent.ini"), "{error}");
    }

    #[test]
    fn an_env_name_that_cannot_cross_is_refused() {
        let text = "module = \"m.so\"\nrequest_timeout = \"1s\"\n[env]\n\"A=B\" = \"x\"\n";
        let config: EmbeddedLanguageConfig = toml::from_str(text).unwrap();
        assert!(config.validate("app").is_err());
    }

    fn prefork(extra: &str) -> EmbeddedPreforkConfig {
        let text = format!(
            r#"
module = "plugins/php-8.5/nts/volucer_php.so"
processes = 4
request_timeout = "30s"
{extra}
"#
        );
        toml::from_str(&text).expect("the prefork fixture parses")
    }

    #[test]
    fn a_prefork_table_needs_a_process_count() {
        let missing: std::result::Result<EmbeddedPreforkConfig, _> =
            toml::from_str("module = \"m.so\"\nrequest_timeout = \"30s\"\n");
        assert!(
            missing.is_err(),
            "processes has no default: a prefork deployment chooses its worker count"
        );

        let zero: EmbeddedPreforkConfig =
            toml::from_str("module = \"m.so\"\nprocesses = 0\nrequest_timeout = \"30s\"\n")
                .unwrap();
        let error = zero.validate("app").unwrap_err();
        assert!(error.contains("backends.app.processes"), "{error}");
    }

    #[test]
    fn prefork_reuses_the_embedded_validation_for_everything_else() {
        // The shared rules still apply: no zero timeout, module-owned config.
        assert!(prefork("config = \"opcache.enable=1\"")
            .validate("app")
            .is_ok());
        // `services` is judged by `validate_services` in `validate_backend`, not here.
        assert!(prefork("services = [\"kv\"]").validate("app").is_ok());
        assert!(prefork("ini = \"opcache.enable=1\"")
            .validate("app")
            .is_ok());
        assert!(prefork("config = \"not a directive\"")
            .validate("app")
            .is_ok());
        // `lanes` is not a prefork key, and `deny_unknown_fields` refuses it rather than
        // silently ignoring a knob that would otherwise look like it did something.
        let text = "module = \"m.so\"\nprocesses = 2\nrequest_timeout = \"30s\"\nlanes = 8\n";
        assert!(toml::from_str::<EmbeddedPreforkConfig>(text).is_err());
    }

    #[test]
    fn prefork_reports_processes_as_its_concurrency() {
        let config = prefork("");
        assert_eq!(config.processes, 4);
        assert_eq!(config.as_language().lanes, Some(1));
        assert_eq!(config.request_timeout(), std::time::Duration::from_secs(30));
    }

    #[test]
    fn prefork_reactor_defaults_by_mode_and_accepts_both_values() {
        // `per_request` (the default mode) runs inline: no lane, no handoff.
        assert_eq!(prefork("").reactor(), PreforkReactor::Inline);
        // `worker` runs the two-thread layout unless the configuration says otherwise.
        let worker = prefork("mode = \"worker\"");
        assert_eq!(worker.reactor(), PreforkReactor::Threaded);

        // Either key can override either mode's default.
        assert_eq!(
            prefork("mode = \"worker\"\nreactor = \"inline\"").reactor(),
            PreforkReactor::Inline
        );
        assert_eq!(
            prefork("mode = \"per_request\"\nreactor = \"threaded\"").reactor(),
            PreforkReactor::Threaded
        );
        let threaded = prefork("reactor = \"threaded\"");
        assert_eq!(threaded.reactor(), PreforkReactor::Threaded);
        assert!(threaded.validate("app").is_ok());

        // `as_language` deliberately drops the prefork-only reactor knob: an
        // `embedded_language` pool never has a prefork worker's choice to make.
        assert_eq!(threaded.as_language().lanes, Some(1));

        // A typo must be refused rather than silently falling back to a default.
        let text =
            "module = \"m.so\"\nprocesses = 2\nrequest_timeout = \"30s\"\nreactor = \"epoll\"\n";
        assert!(toml::from_str::<EmbeddedPreforkConfig>(text).is_err());
    }
}
