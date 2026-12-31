//! The configuration as a whole: the `Config` type, and how a file becomes one.

use super::*;

/// Top level configuration, deserialized from `volucer.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,

    /// Named backends. A route (or the default) refers to one of these.
    #[serde(default)]
    pub backends: BTreeMap<String, BackendConfig>,

    /// Named embedded interpreter modules. A backend references one by writing
    /// `module = "<name>"`; several backends may share the same module and run their own lane
    /// pool/mode over the one started engine.
    #[serde(default)]
    pub modules: BTreeMap<String, ModuleConfig>,

    /// The pre-0.3 spelling of [`ServerConfig::default_backend`].
    ///
    /// Accepted by the parser and refused by [`Config::validate`] with a sentence naming the new
    /// location. Without it an upgrading operator reads `unknown field 'default_backend'` from
    /// `toml`, which is true and explains nothing: the key did not disappear, it moved one table
    /// down. Removed in the release after this one.
    ///
    /// **Never serialized.** It exists to be read once and refused, and a shim that appeared in
    /// `config.describe` would tell a worker the deployment has a `default_backend` at the top
    /// level — a claim that is only true for a file the server will not start with.
    #[serde(default, rename = "default_backend", skip_serializing)]
    pub legacy_default_backend: Option<String>,

    /// The pre-0.3 spelling of [`ServerConfig::routes`]. See [`Config::legacy_default_backend`].
    #[serde(default, rename = "routes", skip_serializing)]
    pub legacy_routes: Option<Vec<RouteConfig>>,

    /// Sites, by name. Empty means one site: what `[server]` describes.
    ///
    /// A site exists because a `host` in the route table is matched *after*
    /// `SCRIPT_FILENAME` is resolved, so a route can choose a backend but never
    /// a document root. Hosting two applications in one process therefore needs
    /// the decision made earlier, and that is what this table is for.
    #[serde(default)]
    pub sites: BTreeMap<String, SiteConfig>,

    /// The status listener: readiness, the Prometheus exposition, and the worker-control routes.
    /// Absent means no listener and none of those endpoints.
    ///
    /// **One table, because it is one socket.** It replaced a `[metrics]` table and a `[status]`
    /// table that each named an address for the same listener, which is two settings for one fact —
    /// and the server could only reconcile them by refusing a file where they disagreed. Each
    /// endpoint now exists because its *sub-table* does, which is the same presence-as-enablement
    /// rule `[server.tls]` follows.
    #[serde(default)]
    pub status: Option<StatusConfig>,

    /// The pre-0.4 spelling of [`StatusConfig::metrics`]. See [`Config::legacy_default_backend`].
    ///
    /// Refused by name rather than by `toml`'s `unknown field 'metrics'`, because the setting did
    /// not disappear — it moved one table down and its `address` is now the listener's `listen`.
    #[serde(default, rename = "metrics", skip_serializing)]
    pub legacy_metrics: Option<toml::Value>,

    /// Key-value storages, by name. Absent means none, and a worker cannot then call `kv.*` at all.
    ///
    /// **Named, because one deployment wants several.** A session cache and a fragment cache have
    /// different lifetimes, different bounds and sometimes different backends, and a single global
    /// store would make `clear` — which is per storage, see [`volucer_kv`'s own documentation] —
    /// unable to express that. RoadRunner has the same shape, and this is one of the places
    /// matching it costs nothing.
    ///
    /// A table rather than a list, so that a backend's `services` list can be told *which* storage
    /// it may reach; see [`Config::validate`] for where that is checked.
    #[serde(default)]
    pub kv: BTreeMap<String, KvStorageConfig>,

    /// The resource locks, or absent for none.
    ///
    /// **One table where KV has many**, and that is the difference between the two features rather than
    /// an inconsistency. A KV storage is *named* because a deployment wants several with different
    /// lifetimes and backends, and a worker has to say which one it is calling. A lock backend is a
    /// single mechanism: a lock is named by its *resource*, so two lock tables would be two independent
    /// views of one namespace — two processes locked on `"pdf:create"` through two tables would not see
    /// each other, which is a bug that is invisible in configuration and appears in production.
    ///
    /// The consequence for the call plane is the same as KV's: a backend reaches it by naming the
    /// namespace in `services`, and there is exactly one name to write.
    #[serde(default)]
    pub lock: Option<LockConfig>,

    /// The queues: which pipelines exist, and which of them this server consumes.
    ///
    /// Absent means no queues at all, and then a worker calling `jobs.*` is refused — the same rule every
    /// other service follows.
    #[serde(default)]
    pub jobs: Option<JobsConfig>,

    /// Where spans are exported. Absent means none are, which is the default.
    ///
    /// The same convention as [`Config::metrics`]: the presence of the table is what turns it on. A
    /// `[metrics]` table and a `[telemetry]` table are independent, and a deployment may well have
    /// one without the other — a Prometheus scrape costs one HTTP request a minute, while a trace
    /// exporter sends a request per batch for as long as traffic lasts.
    ///
    /// **`endpoint` is required**, because there is no default collector address that is right for
    /// anyone: `localhost:4318` is a guess that silently exports nothing on a host where the
    /// collector runs elsewhere, and a table whose only key can be defaulted would be a table whose
    /// presence already says everything.
    #[serde(default)]
    pub telemetry: Option<TelemetryConfig>,

    /// The call plane for FastCGI applications. Absent means no listener, and then a backend's
    /// `services` list reaches its workers' channel only.
    ///
    /// **A third listener beside `[metrics]` and `[status]`, deliberately not a route on
    /// `[server]`.** What travels here mutates: `kv.set`, `lock.release`, `jobs.push`,
    /// `workers.reset`. The public listener may be TLS-only, may redirect to HTTPS, and faces the
    /// internet, so a mutation surface on it would be one misconfiguration away from being public —
    /// which is exactly the argument `[metrics]` already makes for its own address, with a stronger
    /// conclusion.
    ///
    /// Unlike the other two, this table alone is not enough: a backend also has to grant a
    /// namespace in its `services`, or the socket would refuse every call. [`Config::validate`]
    /// refuses that combination by name.
    #[serde(default)]
    pub rpc: Option<RpcConfig>,
}

impl Config {
    /// Parse configuration from TOML text, without expanding `${...}`.
    ///
    /// **Deliberately environment-free**, and that is what makes it usable from a test: the
    /// process environment is global, so a parser that read it would make every configuration
    /// fixture depend on the machine it runs on. [`Config::load`] is the entry point that expands
    /// first — one place, so `serve`, `check` and a `SIGHUP` reload cannot disagree about what the
    /// file says.
    ///
    /// It goes through [`Self::from_table`] rather than `toml::from_str`, so a file and a merged
    /// table are refused by one deserializer — the property that makes `-o` a second source rather
    /// than a second parser, and the one that gives the unit migration its single entry point.
    pub fn from_toml(text: &str) -> Result<Self> {
        let table: toml::Table = text.parse()?;
        Self::from_table(table)
    }

    /// Parse a configuration from an already-built TOML table.
    ///
    /// **The entry point a merged configuration uses**, and what makes the command line a second
    /// source rather than a second parser: [`Self::from_toml`] is this function after a parse, so
    /// a file, an `-o` pair and a reload are checked, defaulted and refused by exactly one
    /// deserializer. `deny_unknown_fields` is what that buys — an `-o server.htpp=127.0.0.1:8080`
    /// is a startup error naming the key, exactly as the same typo in a file is, rather than a
    /// setting that parses, is ignored, and looks supported.
    ///
    /// A *type* error here carries no line number, and that is the honest answer rather than a
    /// missing one: a value written on a command line has no line to point at. [`Self::load`] keeps
    /// the file's own spanned message for the case where nothing was overridden.
    pub fn from_table(table: toml::Table) -> Result<Self> {
        // **The unit migration is refused here, before any type is built.** A key this release moved
        // from the name into the value is reported with the spelling that reproduces the number that
        // was written, which `deny_unknown_fields` cannot do: it would say `unknown field
        // 'max_body_bytes'`, true and useless to an operator whose file says exactly what it used to.
        //
        // Doing it here rather than in a per-struct shim is what makes the rule cover every table —
        // including a table added later — and the `-o key=value` command line, which is applied to
        // this same table. See [`crate::quantity::LEGACY_UNIT_KEYS`].
        if let Some((path, entry, raw)) = crate::quantity::find_legacy_unit_key(&table) {
            return Err(Error::Config(entry.refusal(&path, &raw)));
        }
        // **A site may not size a pool.** The same kind of key, and the same reason for refusing it
        // here: `deny_unknown_fields` would say `unknown field 'max_bytes'`, which is true and
        // explains nothing to an operator whose file says exactly what they meant — the key exists,
        // it simply belongs to `[server.cache]`. One scan for the whole file, so it covers every site
        // however many there are.
        if let Some(refusal) = crate::config::find_server_only_site_cache_key(&table) {
            return Err(Error::Config(refusal));
        }
        if let Some(refusal) = crate::config::find_legacy_cache_key(&table) {
            return Err(Error::Config(refusal));
        }
        // **`dotfiles` was removed.** Refused here, by name, for the reason the cache keys are: the
        // untagged `StaticsSetting` would otherwise report only that the table matched no variant.
        if let Some(refusal) = crate::config::find_removed_static_key(&table) {
            return Err(Error::Config(refusal));
        }
        Ok(toml::Value::Table(table).try_into()?)
    }

    /// Read and expand a configuration file into its raw table, following its includes.
    ///
    /// The mergeable form of a file, for a caller that has overrides to lay on top of it. Kept
    /// beside [`Self::load`] so the read and the expansion happen in one place: two reads with two
    /// `${...}` rules is how `serve` and a reload would come to disagree about the same file.
    pub fn table_from_path(path: &Path) -> Result<toml::Table> {
        Ok(Self::load_from_path(path)?.table)
    }

    /// [`Self::table_from_path`], plus every file it read to produce it.
    ///
    /// The list exists for `volucer check`: a configuration assembled from `conf.d` has effective
    /// values that appear in no single file, so a report naming only the file on the command line
    /// would leave an operator editing the wrong one.
    pub fn load_from_path(path: &Path) -> Result<Loaded> {
        includes::load(path)
    }

    /// Read, expand and parse a configuration file, following its includes.
    pub fn load(path: &Path) -> Result<Self> {
        Self::from_table(Self::table_from_path(path)?)
    }

    /// The backend the unnamed site falls back to, given the configured default; else `None`.
    ///
    /// This is the **single** place the rule lives, written once so that `validate`, `check`,
    /// `Dispatcher` and site resolution cannot disagree about it. They each ask this question, and
    /// four copies of it would be four chances to answer differently — a default applied on one path
    /// and not another.
    ///
    /// Three answers, in this order:
    ///
    /// 1. **A backend name**, which is simply passed through. Validation reports a name that matches
    ///    nothing, so this does not test the table — the caller wants the name back either way.
    /// 2. **A lone backend**, whatever it is called: with exactly one backend there is nothing to
    ///    choose.
    /// 3. **`None`**, which `Config::validate` turns into a refusal naming the candidates.
    ///
    /// **Deliberately not "the first backend".** [`Config::backends`] is a `BTreeMap`, so file order
    /// does not survive parsing, and a first-one-wins rule would resolve alphabetically — handing
    /// unrouted requests to `assets` because it sorts before `app`. "Exactly one" has no order to get
    /// wrong, and it is falsifiable by looking at the file.
    ///
    /// **A name, not a backend kind.** A kind was accepted here for a while, so that
    /// `default_backend = "worker"` could select the one backend of that kind. It was reverted: the
    /// key reads like a name, and whether a given value is a name or a role depended on a table
    /// elsewhere in the file. Every other reference to a backend — `routes`, a site's
    /// `default_backend`, `services` — spells it as a name, and one key accepting a second dialect
    /// costs more in comprehension than it saves in keystrokes.
    pub fn implied_backend<'a>(&'a self, stated: Option<&'a str>) -> Option<&'a str> {
        match stated {
            Some(name) => Some(name),
            None => match self.backends.len() {
                1 => self.backends.keys().next().map(String::as_str),
                _ => None,
            },
        }
    }

    /// Whether the default in force was inferred rather than written, and what it is.
    ///
    /// Exists for `volucer check`, which prints a line describing where the default came from. An
    /// operator reading a file with no `default_backend` should be told the server chose one for
    /// them, rather than left to infer it from the absence of an error.
    pub fn inferred_default_backend(&self) -> Option<&str> {
        match self.server.default_backend {
            None => self.implied_backend(None),
            Some(_) => None,
        }
    }
}
