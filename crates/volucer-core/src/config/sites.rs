//! Sites and routes: which document root a host reaches, and which backend a path reaches.
//!
//! A site is decided before `SCRIPT_FILENAME` is resolved and a route after, which is why both tables
//! exist. The static-file settings they share live here too, since a route and a site each carry
//! overrides for them.

use super::*;

/// The name `[server]` is stored under in every table keyed by site name.
///
/// A name that cannot collide with a site's own, because a site name comes from a TOML table key and
/// `<>` is not valid in a bare TOML key. Declared here rather than only in `volucer-watch`, which
/// re-exports it for the maps it builds, so a leaf like [`crate::cache`] can key by a site without
/// depending on the crate that compiles per-site routings — `volucer-watch` depends on this one, and
/// the reverse edge would be a cycle.
pub const DEFAULT_SITE_KEY: &str = "<default>";

/// One site: a document root, and optionally its own routing and static layer.
///
/// Every key except `hosts` and `document_root` falls back to the `[server]`
/// value, so a site that only sets those two inherits the rest — the usual
/// shape when several sites share one application.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SiteConfig {
    /// The `Host` names this site answers to.
    ///
    /// An exact name, case-insensitively, with any `:port` ignored — or a
    /// leading `*.` wildcard, which matches one or more labels (`*.example.com`
    /// matches `a.example.com` and `a.b.example.com`).
    ///
    /// **Empty is allowed only together with [`SiteConfig::addresses`].** A site with neither
    /// would be reachable by nothing, and a site with addresses alone is the deployment this key
    /// exists beside: an internal name served only to the addresses it belongs to, so that a
    /// client reaching the public address cannot select it by sending the name.
    #[serde(default)]
    pub hosts: Vec<String>,

    /// The **local** addresses this site answers on, e.g. `["192.168.9.123"]`.
    ///
    /// This is the destination of the connection — the address the socket is bound to — not the
    /// client's address. `REMOTE_ADDR` is a client's claim about itself once a proxy is in front,
    /// but `getsockname` is a fact about this machine's own socket, and it is the half a `Host`
    /// header cannot provide: `Host` is written by the client, so a site claiming
    /// `host.internal.example` is selectable by anyone who can reach the port and type the name.
    /// Naming the addresses makes it a comparison against the kernel's answer instead.
    ///
    /// Entries are addresses or CIDR ranges, and the forms follow `[server.proxy].trusted_subnets`
    /// exactly — one parser, one set of rules, so a range means the same thing in both places:
    ///
    /// - `192.168.9.123` — one address, the usual case.
    /// - `192.168.9.0/24` — a range, for a site reachable on a whole interface.
    /// - `::1` or `fd00::/8` — IPv6, which is matched as IPv6. **A v4-mapped v6 address is not a v4
    ///   address**, so a listener on `[::]` that receives `::ffff:192.168.9.123` does not select a
    ///   site bound to `192.168.9.123`. Bind the listener to `0.0.0.0` instead, or write the mapped
    ///   range out.
    ///
    /// **Absent means "any address", which is the existing behaviour and the safe default**: a
    /// deployment that says nothing keeps serving whatever its listener reaches. Listing addresses
    /// narrows the site to them.
    ///
    /// A request whose local address matches no site falls to `[server]` — the default site — even
    /// when its `Host` names a site, because a site bound to addresses does not answer elsewhere.
    /// That is the property that makes the binding worth writing: the name alone stops being
    /// enough.
    #[serde(default)]
    pub addresses: Vec<String>,

    /// The protocols this site answers on: `"http"`, `"https"` or `"fastcgi"`.
    ///
    /// Absent means every protocol the deployment serves, which is the existing behaviour. Naming
    /// them is how a site is kept off a listener it has no business on — an internal admin site
    /// that is only ever TLS, or one that is only reachable from the proxy in front.
    ///
    /// The value is the *front-end* that received the request, not the `X-Forwarded-Proto` a
    /// client may claim: `https` means "arrived on a TLS-speaking listener", and over FastCGI it
    /// means `HTTPS` was set by the proxy. A site is not selectable by a header any more than it
    /// is selectable by a name.
    #[serde(default)]
    pub protocols: Option<Vec<SiteProtocol>>,

    /// Answer this site's cleartext requests with a `301` to the `https://` equivalent.
    ///
    /// Absent inherits `[server].redirect_to_https`. It is per site because **only a site knows
    /// whether it has an `https` endpoint to send a client to**: a site bound to an internal
    /// address with `protocols = ["http"]` is deliberately cleartext, and a deployment-wide
    /// redirect would bounce it to a scheme it does not serve.
    ///
    /// Refused when it would be inert — `true` on a site whose `protocols` excludes `"http"`,
    /// because such a site never sees a cleartext request to redirect.
    #[serde(default)]
    pub redirect_to_https: Option<bool>,

    /// `Strict-Transport-Security`, for this site.
    ///
    /// Absent inherits `[server.hsts]`. A table here states only the keys it changes, so a site
    /// that keeps the deployment's policy but widens `max_age_s` names one key.
    ///
    /// See [`HstsConfig`] for why the switch is inside the table rather than the table's presence.
    #[serde(default)]
    pub hsts: Option<HstsConfig>,

    /// This site's password, replacing `[server.basic_auth]` as a whole, or `false` for none.
    ///
    /// Unset inherits `[server]`. See [`BasicAuthConfig`].
    #[serde(default)]
    pub basic_auth: Option<BasicAuthSetting>,

    /// This site's external authentication, replacing `[server.forward_auth]` as a whole, or
    /// `false` for none. Unset inherits `[server]`. See [`ForwardAuthConfig`].
    #[serde(default)]
    pub forward_auth: Option<ForwardAuthSetting>,

    /// Which addresses may reach this site, or some of its paths. Absent inherits `[server]`'s,
    /// `false` turns it off, a table replaces it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_access: Option<PathAccessSetting>,

    /// Publish `/.well-known/`. Absent inherits `[server]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub well_known: Option<bool>,

    /// Response header rules laid over `[server.headers]`, header by header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<HeadersConfig>,

    /// Directory that this site's scripts and files resolve against.
    ///
    /// Absolutised at startup for the same reason `server.document_root` is:
    /// `php-cgi` runs in a persistent pool and `chdir()`s into the directory of
    /// the script it executed, so a relative root resolves against the previous
    /// request's directory from the second request onwards.
    pub document_root: PathBuf,

    /// This site's front controller; see [`ServerConfig::front_controller`].
    #[serde(default)]
    pub front_controller: Option<FrontController>,

    /// This site's script extensions; see [`ServerConfig::script_extensions`].
    ///
    /// Absent inherits the `[server]` list. A site serving a Django app beside a
    /// PHP one is the shape this exists for: the site with the Python worker
    /// names `["py"]`, and the site with the PHP front controller keeps the
    /// default. Listing the extension an *entry point* has rather than every
    /// file the application imports is the rule — the same rule as
    /// `path_suffix`, since a path the router does not recognise reaches the
    /// front controller as application input either way.
    #[serde(default)]
    pub script_extensions: Option<Vec<String>>,

    /// Backend used when a request to this site matches no route.
    #[serde(default)]
    pub default_backend: Option<String>,

    /// This site's route table, replacing the global one when present.
    #[serde(default)]
    pub routes: Option<Vec<RouteConfig>>,

    /// This site's static layer. Absent inherits the `[server]` one.
    #[serde(default)]
    pub static_files: Option<StaticsSetting>,

    /// This site's access log: a table (same keys as `[server.access_log]`) that replaces the
    /// server's log as a whole, or `false` to disable logging for this site. Absent inherits
    /// `[server.access_log]`.
    #[serde(default)]
    pub access_log: Option<AccessLogSetting>,

    /// Whether this site's requests are exported to `[telemetry.logs]`.
    ///
    /// Absent inherits (exported when `[telemetry.logs]` is configured); `false` excludes this
    /// site from `/v1/logs`; `true` is explicit export. **Independent of `access_log`**: a site
    /// that writes no file log can still export, and `access_log = false` does not opt a site out
    /// of OTLP. Ignored when `[telemetry.logs]` is absent — disabling the export temporarily must
    /// not force every site key to be deleted.
    #[serde(default)]
    pub otlp_logs: Option<bool>,

    /// This site's reload table. Absent inherits `[server.reload]`, key by key.
    ///
    /// Key by key rather than wholesale, because a site naming its own `dirs` must keep the
    /// deployment's `interval_ms` — the rule [`SiteConfig::static_files`] follows.
    #[serde(default)]
    pub reload: Option<ReloadOverrides>,

    /// This site's compression overrides. Absent inherits `[server.compression]`.
    #[serde(default)]
    pub compression: Option<CompressionOverrides>,

    /// This site's error pages. Absent inherits `[server.error_pages]`.
    ///
    /// **An overlay, not a replacement**: a key this table does not name keeps the deployment's
    /// page, which is what makes two brands sharing one server possible without restating every
    /// code. The merge happens before wildcard expansion, so a server `"404"` still wins over a site
    /// that only broadened with `"4xx"` — the more specific answer is the one an operator writing
    /// two files would predict.
    #[serde(default)]
    pub error_pages: Option<ErrorPageOverrides>,

    /// What this site answers with; see [`ServeOnly`].
    ///
    /// Absent inherits the `[server]` value, which itself defaults to
    /// `ServeOnly::All`.
    #[serde(default)]
    pub serve_only: Option<ServeOnly>,

    /// This site's own certificate, presented by SNI for the site's hosts.
    ///
    /// Absent inherits `[server.tls]`. This is the only per-site TLS setting, because it is
    /// the only one that is a statement about the site rather than about the socket; see
    /// [`SiteTlsConfig`].
    #[serde(default)]
    pub tls: Option<SiteTlsConfig>,

    /// This site's certificates, obtained automatically.
    ///
    /// Absent inherits `[server.acme]`, which means the deployment's certificate covers this site's
    /// hosts too. Naming a table here gives the site its **own** certificate, for its own names,
    /// which is what a deployment with several unrelated hostnames wants — one certificate per
    /// hostname rather than one covering all of them.
    ///
    /// A site that states its own [`tls`](SiteConfig::tls) is left alone: naming a certificate is a
    /// decision not to have one issued, and honouring both would mean the site had two answers.
    #[serde(default)]
    pub acme: Option<SiteAcmeConfig>,

    /// A WebSocket endpoint on this site: a path, a backend, and the bounds a connection is held to.
    ///
    /// **Absent means no WebSocket route, and that is the shape that makes the feature opt-in.** A
    /// deployment that says nothing here never claims an upgrade, never creates a connection registry,
    /// and never installs the `websocket` call namespace ? so the cost of the feature existing is a
    /// branch in the request path that is not taken.
    ///
    /// The backend must be a kind that has a worker channel to send an event down: `worker` or
    /// `attach`. The other three are refused by name rather than accepted and left to fail on the
    /// first message, because an endpoint that accepts a connection and then has nothing to ask is
    /// worse than a configuration error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websockets: Option<WebSocketConfig>,

    /// A rate limit for every request to this site, in addition to `[server.rate_limit]`.
    ///
    /// **Additive, never a replacement.** The process-wide limit is consulted before the site is
    /// known — before routing, before the static `stat`, before the body is read — because the whole
    /// value of a limit is that a refused request costs a map lookup rather than the work it was
    /// trying to spend. A site limit is a *second* gate, applied after this site has been resolved.
    ///
    /// That ordering is also why a site cannot loosen the deployment's limit: a line here can only
    /// add a bucket, never remove one. The stated use is the opposite of loosening — one site that
    /// deserves a tighter allowance than the rest — and it works without this key ever being able to
    /// make the deployment *less* protected, which is the property that keeps it a one-line change
    /// rather than an audit of the ordering above it.
    #[serde(default)]
    pub rate_limit: Option<RateLimitConfig>,

    /// This site's own cache policy, and which pool holds its entries.
    ///
    /// **This site's traffic's keys, not this process's.** `pool` chooses where the entries live;
    /// `driver`, `max_bytes`, `max_object_bytes`, `eviction`, `lock_wait`, `pools` and `purge` stay
    /// on `[server.cache]`, because each describes a pool or the control plane and both are process
    /// decisions. A site that states one is refused by name with a sentence saying where it belongs
    /// — see [`SERVER_ONLY_CACHE_KEYS`] — rather than by `deny_unknown_fields`.
    ///
    /// The three table-valued blocks inherit differently, and each difference is deliberate:
    /// `rules` **replaces** the server's list (like `routes`), `bypass` **merges additively** (a
    /// safety statement can be tightened and not loosened), and `key` **inherits key by key**.
    #[serde(default)]
    pub cache: Option<CacheOverrides>,
}

/// What a deployment serves.
///
/// The name is the rule: *serve only* this. Absent means "serve everything",
/// which is static files first and then a backend — the behaviour that existed
/// before this key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServeOnly {
    /// Static files first, then the backend. The default.
    #[default]
    All,
    /// The backend only: a path naming a file is dispatched like any other.
    Backend,
    /// Files only: a path naming no file is a 404, and no backend is consulted.
    Static,
}

impl ServeOnly {
    /// Whether the static layer runs for this site.
    pub fn serves_files(self) -> bool {
        !matches!(self, ServeOnly::Backend)
    }

    /// Whether a path that names no file may reach a backend.
    pub fn serves_backend(self) -> bool {
        !matches!(self, ServeOnly::Static)
    }

    /// The name as it is written in configuration, for logs and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            ServeOnly::All => "all",
            ServeOnly::Backend => "backend",
            ServeOnly::Static => "static",
        }
    }
}

impl std::fmt::Display for ServeOnly {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A front-end a site can be restricted to.
///
/// Named for the *listener*, not for the wire format, because that is what the deployment
/// configures and what the operator can reason about: `https` is "arrived on the TLS listener", and
/// over FastCGI it is "the proxy set `HTTPS`", which is a fact about the proxy's configuration
/// rather than about the client.
///
/// `http` and `https` are separate values even though one listener can carry both
/// (`[server.tls].plain`), because a site restricted to `https` must not answer the cleartext half
/// of that same port — which is precisely the case the same-port sniff creates and the reason this
/// is decided per *connection* rather than per listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SiteProtocol {
    /// A cleartext HTTP request.
    Http = 1,
    /// A request that arrived over TLS.
    Https = 2,
    /// A request forwarded over the FastCGI listener, from nginx or another web server.
    Fastcgi = 4,
}

impl SiteProtocol {
    /// The name as it is written in configuration, for logs and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            SiteProtocol::Http => "http",
            SiteProtocol::Https => "https",
            SiteProtocol::Fastcgi => "fastcgi",
        }
    }
}

impl std::fmt::Display for SiteProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A front controller as configuration spells it.
///
/// A string is the script's path below the document root. `false` means "serve
/// only real `.php` files", which the global key can only express as an empty
/// string on the command line — TOML cannot tell `front_controller = ""` from an
/// absent key, so the file reserves the meaning and a *flag* supplies it. A site
/// has no flag of its own, so it needs a spelling, and a boolean is one that
/// cannot be confused with a path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FrontController {
    /// A relative path below the document root, e.g. `index.php`.
    Path(String),
    /// `false`: no front controller, so only real scripts are served.
    FilesOnly(bool),
}

impl FrontController {
    /// The controller as a path, or `None` for "serve only real files".
    pub fn as_path(&self) -> Option<&str> {
        match self {
            FrontController::Path(path) => Some(path.as_str()),
            FrontController::FilesOnly(_) => None,
        }
    }
}

/// A static-file setting as configuration spells it.
///
/// A table tunes the layer; `false` turns it off and `true` turns it on with the
/// defaults. The bare boolean exists because "off" is otherwise
/// `static_files = { enabled = false }`, and the short form is what a reader
/// reaches for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StaticsSetting {
    /// The key was not written. On, by default — see `Default` — but *not* an explicit
    /// request, which is what lets a FastCGI-only deployment leave it out and still validate.
    Unspecified,
    /// A tuning table, naming only the keys it changes. Boxed because it is much the largest variant,
    /// and the two others are a unit and a bool.
    Table(Box<StaticOverrides>),
    /// `false` disables the layer; `true` enables it with the defaults.
    Switch(bool),
}

impl Default for StaticsSetting {
    /// Absent means the layer is **on**, with the defaults.
    ///
    /// It used to be off, so that upgrading did not change an existing deployment: a path
    /// that had reached the front controller still did. There are no deployments yet, and
    /// the cost of the old default was that every new site had to be told to serve its own
    /// assets. Turning it on only changes the outcome for a path that names a real,
    /// non-script file — `/about` still reaches the front controller — so a front-controller
    /// application is unaffected either way.
    ///
    /// `Unspecified` rather than `Switch(true)`, because the two have to be told apart:
    /// static content is served over HTTP only, so *asking* for it with no HTTP listener is a
    /// mistake worth reporting, while never mentioning it is not asking for anything. A
    /// FastCGI-only deployment that leaves the key out must still validate.
    fn default() -> Self {
        StaticsSetting::Unspecified
    }
}

impl StaticsSetting {
    /// Whether a deployment actually asked for the static layer, as opposed to getting it by
    /// default. Only an explicit request can be contradicted by the rest of the file.
    pub fn is_explicit(&self) -> bool {
        !matches!(self, StaticsSetting::Unspecified)
    }

    /// Whether the key is present and says "on".
    pub fn asks_for_statics(&self) -> bool {
        match self {
            StaticsSetting::Unspecified => false,
            StaticsSetting::Switch(enabled) => *enabled,
            StaticsSetting::Table(overrides) => overrides.enabled == Some(true),
        }
    }

    /// The setting applied over `base`.
    ///
    /// A site resolves its static layer against the server's rather than against
    /// nothing, so a site naming one key keeps the root's other settings — an
    /// application that overrides `precompressed` must not silently reset
    /// `cache_control` to the default for its whole document root.
    pub fn applied_to(&self, base: &StaticConfig) -> StaticConfig {
        match self {
            // The key was not written, so the layer is the one already in effect. That the
            // *default* is on is expressed by `ServerConfig::statics` seeding the base with
            // `enabled: true`, not by this arm — which is what keeps "absent" and "written
            // true" distinguishable for validation.
            StaticsSetting::Unspecified => base.clone(),
            StaticsSetting::Table(overrides) => overrides.apply(base),
            // A bare boolean says one thing about `enabled` and nothing about the
            // rest, so the rest is inherited — which is what makes
            // `static_files = false` a usable opt-out for a site whose root serves
            // files with settings worth keeping.
            StaticsSetting::Switch(enabled) => StaticConfig {
                enabled: *enabled,
                ..base.clone()
            },
        }
    }

    /// The setting applied over the defaults, which is what a deployment with no
    /// inherited value gets.
    pub fn resolved(&self) -> StaticConfig {
        self.applied_to(&StaticConfig::default())
    }
}

/// The keys a `static_files` table states, each optional.
///
/// `Option` per key rather than a [`StaticConfig`] with defaults, because "did not
/// mention it" and "mentioned it and chose the default" are different answers when
/// the table is an override. Without that distinction a site setting
/// `precompressed = true` would also assert `enabled = false` and
/// `cache_control = "…"` — the defaults — over whatever the server had said.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticOverrides {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub precompressed: Option<bool>,
    #[serde(default)]
    pub directory_index: Option<bool>,
    /// The index file names tried, in order; inherited by a site when omitted.
    #[serde(default)]
    pub index_files: Option<Vec<String>>,
    /// Answer directories without an index with a generated listing.
    #[serde(default)]
    pub directory_listing: Option<bool>,
    /// How a generated listing is rendered: `html` or `json`.
    #[serde(default)]
    pub directory_listing_format: Option<ListFormat>,
    #[serde(default)]
    pub cache_control: Option<String>,
    #[serde(default)]
    pub max_multirange: Option<ByteSize>,
    /// A site's own extension policy, overlaid on the server's.
    ///
    /// **Overlaid, not replaced**, unlike `[sites.x.routes]`: a site that narrows `only` must not
    /// silently start denying nothing, and a site that adds `deny` must keep the deployment's
    /// `skip`. Each of the three keys is inherited independently, which is what makes "this host
    /// additionally refuses `.bak`" expressible without restating the whole policy.
    ///
    /// This is also why the `deny`-beside-`only` check runs on the table as *written*: after
    /// inheritance a site's `skip` can legitimately land beside the server's `deny`.
    #[serde(default)]
    pub extensions: Option<ExtensionOverrides>,
    /// The RoadRunner `forbid` list, written flat beside `extensions`: read as `deny`.
    #[serde(default)]
    pub forbid: Option<Vec<String>>,
    /// The RoadRunner `allow` list, written flat beside `extensions`: read as `only`.
    #[serde(default)]
    pub allow: Option<Vec<String>>,
    /// The `skip` list, written flat beside `extensions`.
    #[serde(default)]
    pub skip: Option<Vec<String>>,
    /// Operator-defined MIME types, overlaid on the server's map by extension.
    #[serde(default)]
    pub mime_types: Option<std::collections::BTreeMap<String, String>>,
}

impl StaticOverrides {
    /// The extension lists this table states, with its flat keys folded in, or `None` when it
    /// states none.
    ///
    /// The flat keys are folded into the table, so a flat key and a table key mean the same thing.
    fn written_extensions(&self) -> Option<ExtensionOverrides> {
        let flat = self.forbid.is_some() || self.allow.is_some() || self.skip.is_some();
        if self.extensions.is_none() && !flat {
            return None;
        }
        let mut written = self.extensions.clone().unwrap_or_default();
        written.set_flat(
            self.forbid.as_ref(),
            self.allow.as_ref(),
            self.skip.as_ref(),
        );
        Some(written)
    }

    /// The base's lists, with each of the three keys replaced where `written` states it.
    ///
    /// Per key, because the docs promise that a site inherits every list it does not state. Replacing
    /// the whole table made a site's `skip` drop the server's `deny`, so a site served what the server
    /// refused.
    fn overlay_extensions(
        base: &ExtensionOverrides,
        written: &ExtensionOverrides,
    ) -> ExtensionOverrides {
        ExtensionOverrides {
            deny: written
                .deny_list()
                .or(base.deny_list())
                .map(<[String]>::to_vec),
            skip: written.skip.clone().or_else(|| base.skip.clone()),
            only: written.only.clone().or_else(|| base.only.clone()),
            forbid: None,
        }
    }

    /// Refuse a list written both flat and in `extensions`, and warn about the RoadRunner spellings.
    ///
    /// Validation, not parsing, because the refusal is a rule about values: `forbid` beside `deny`
    /// names one list twice, and the message says which. A warning rather than a refusal for
    /// `forbid` and `allow`, because they are accepted for migration, and the docs say so.
    pub fn validate_legacy_keys(&self, where_: &str) -> Result<()> {
        let mut written = self.extensions.clone().unwrap_or_default();
        written.fold_legacy(
            self.forbid.as_ref(),
            self.allow.as_ref(),
            self.skip.as_ref(),
            where_,
        )?;
        if let Some(name) = written.legacy_key(self.forbid.is_some(), self.allow.is_some()) {
            tracing::warn!(
                "{where_} uses the RoadRunner spelling {name}; it is accepted for migration, and \
                 its behaviour differs from RoadRunner's, see docs/04-STATIC-FILES.md"
            );
        }
        Ok(())
    }

    /// Validate `mime_types` as written on this table, before keys are normalised and merged.
    pub fn validate_mime_types(&self, where_: &str) -> Result<()> {
        if let Some(map) = &self.mime_types {
            super::static_files::validate_mime_types(map, where_)?;
        }
        Ok(())
    }

    /// The base settings with these overrides applied.
    ///
    /// `enabled` is the field whose default differs from [`StaticOverrides::default`]: a
    /// site that tunes only `precompressed` gets the layer it was already getting, while
    /// `static_files = false` is one key that says only "off". Both come out of this one
    /// function so the two spellings cannot disagree.
    pub fn apply(&self, base: &StaticConfig) -> StaticConfig {
        StaticConfig {
            enabled: self.enabled.unwrap_or(base.enabled),
            precompressed: self.precompressed.unwrap_or(base.precompressed),
            directory_index: self.directory_index.unwrap_or(base.directory_index),
            index_files: self
                .index_files
                .clone()
                .unwrap_or_else(|| base.index_files.clone()),
            directory_listing: self.directory_listing.unwrap_or(base.directory_listing),
            directory_listing_format: self
                .directory_listing_format
                .unwrap_or(base.directory_listing_format),
            cache_control: self
                .cache_control
                .clone()
                .unwrap_or_else(|| base.cache_control.clone()),
            max_multirange: self.max_multirange.unwrap_or(base.max_multirange),
            mime_types: match &self.mime_types {
                Some(written) => {
                    let mut merged = base.mime_types.clone();
                    merged.extend(super::static_files::normalized_mime_types(written));
                    merged
                }
                None => base.mime_types.clone(),
            },
            extensions: match self.written_extensions() {
                Some(written) => Self::overlay_extensions(&base.extensions, &written),
                None => base.extensions.clone(),
            },
            // The flat aliases were folded into `extensions` above, so a resolved value never carries
            // them — and carrying them forward would let a stale `forbid` outlive the table it was
            // written in.
            forbid: None,
            allow: None,
            skip: None,
        }
    }
}

/// What a matching route asks to be done with the request.
///
/// The distinction that matters is *which layer answers*, not which backend runs: a site's
/// `serve_only` is one setting for the whole site, and a route is the only place a
/// deployment can say "this subtree is files, that one is the application". Without it,
/// `/assets` costs a `stat` on every request and a miss falls through to the front
/// controller, which is what an application host pays for having a document root at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RoutePolicy {
    /// Static files first, then the route's backend. What a site does by default.
    #[default]
    All,
    /// The route's backend only: a path naming a file is dispatched like any other.
    Backend,
    /// Files only: a path naming no file is a 404, and no backend is consulted.
    ///
    /// Refused when the route names no backend *and* the site has no
    /// `default_backend`, because there would be nothing for `/assets/missing.png` to be
    /// a 404 *instead of* — see `Config::validate`.
    Static,
}

impl RoutePolicy {
    /// Whether the static layer runs for a request matched by this route.
    pub fn serves_files(self) -> bool {
        !matches!(self, RoutePolicy::Backend)
    }

    /// Whether a path that names no file may reach the route's backend.
    pub fn serves_backend(self) -> bool {
        !matches!(self, RoutePolicy::Static)
    }

    /// The name as it is written in configuration, for logs and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            RoutePolicy::All => "all",
            RoutePolicy::Backend => "backend",
            RoutePolicy::Static => "static",
        }
    }
}

/// On-the-fly compression of responses a backend produced.
///
/// Absent (or `enabled = false`) means nothing is compressed, which is the default and the
/// cheap choice. The static layer's precompressed `.br`/`.gz` variants are a different
/// mechanism and are unaffected by this: those files cost nothing per request, because the
/// work was done at build time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompressionSetting {
    /// Whether responses are compressed at all.
    #[serde(default)]
    pub enabled: bool,

    /// Encodings to offer, in preference order.
    ///
    /// Order decides ties: a client accepting both `gzip` and `zstd` at the same quality gets
    /// whichever comes first here, so the answer is stable rather than dependent on how the
    /// request happened to be parsed. An explicit `q` value in the request still wins, because
    /// a client knows its own end better than the deployment does.
    #[serde(default = "default_compression_encodings")]
    pub encodings: Vec<String>,

    /// Bodies smaller than this are passed through unchanged.
    ///
    /// A deflate stream's framing is a few tens of bytes and the CPU is a few microseconds, so
    /// below some size the request pays for nothing a client would notice. `volucer-http`'s own
    /// default is 1024 when this is unset.
    #[serde(default)]
    pub min: Option<ByteSize>,

    /// The level handed to the encoder.
    ///
    /// Clamped by encoding rather than refused: gzip accepts 1?9 and zstd 1?19, so a single key
    /// cannot mean the same number to both. Out-of-range values are clamped at the encoder.
    #[serde(default = "default_compression_level")]
    pub level: u32,
}

fn default_compression_encodings() -> Vec<String> {
    // gzip first: every client accepts it, so a client offering both gets the answer with no
    // compatibility surface. zstd second, for the ones that can use it.
    vec!["gzip".to_string(), "zstd".to_string()]
}

/// Level 6 is gzip's own default and is near zstd's sweet spot at these sizes.
fn default_compression_level() -> u32 {
    6
}

impl Default for CompressionSetting {
    fn default() -> Self {
        Self {
            enabled: false,
            encodings: default_compression_encodings(),
            min: None,
            level: default_compression_level(),
        }
    }
}

/// A site's overrides for compression.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompressionOverrides {
    /// Whether this site's responses are compressed.
    #[serde(default)]
    pub enabled: Option<bool>,

    /// This site's encodings, in preference order.
    ///
    /// Replaces the server's list rather than adding to it, the same rule `script_extensions`
    /// and `path_suffix` follow: a site saying "gzip only" must stop returning zstd.
    #[serde(default)]
    pub encodings: Option<Vec<String>>,

    /// This site's minimum length.
    #[serde(default)]
    pub min: Option<ByteSize>,

    /// This site's encoder level.
    #[serde(default)]
    pub level: Option<u32>,
}

impl CompressionOverrides {
    /// The base settings with these overrides applied.
    pub fn apply(&self, base: &CompressionSetting) -> CompressionSetting {
        CompressionSetting {
            enabled: self.enabled.unwrap_or(base.enabled),
            encodings: self
                .encodings
                .clone()
                .unwrap_or_else(|| base.encodings.clone()),
            min: self.min.or(base.min),
            level: self.level.unwrap_or(base.level),
        }
    }
}

/// A route entry, selecting a backend for matching requests.
///
/// Both matchers are optional, but at least one must be present — a route with
/// neither is just `default_backend` written the long way, and it would make the
/// precedence rule meaningless. Constraints within one route are **all** of
/// ("and"), not any of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RouteConfig {
    /// Match a request whose path starts with this string, e.g. `/api`.
    #[serde(default)]
    pub path_prefix: Option<String>,

    /// Match a request whose path ends with this string, e.g. `.php`.
    ///
    /// Compared case-insensitively, deliberately: the router decides what a
    /// script is case-insensitively, so a case-sensitive suffix here would let
    /// `/upload.PHP` be recognised as a script by one layer and miss its route in
    /// the other. Two answers to "is this PHP" is the drift the static layer
    /// already guards against by sharing `has_php_extension`.
    #[serde(default)]
    pub path_suffix: Option<String>,

    /// Match a request whose `Host` header is exactly this, ignoring the
    /// `:port` suffix. Case-insensitive.
    #[serde(default)]
    pub host: Option<String>,

    /// Which layer answers. Defaults to `all`, which is what the site already does.
    #[serde(default)]
    pub policy: RoutePolicy,

    /// The backend to dispatch to.
    ///
    /// Optional only for `policy = "static"`, which never dispatches: a route that can
    /// reach a backend without naming one would have to guess, and the guess would be
    /// `default_backend` — which is the site's setting, not this route's. Refused
    /// otherwise, at the route that omitted it.
    ///
    /// **Also optional for a redirect**, which reaches no backend at all: see
    /// [`RouteConfig::redirect`].
    #[serde(default)]
    pub backend: Option<String>,

    /// Answer the matched requests with a redirect instead of serving them.
    ///
    /// ```toml
    /// [[server.routes]]
    /// path_prefix = "/old-blog"
    /// redirect = { status = 301, to = "https://blog.example.com/new" }
    /// ```
    ///
    /// # Why this is not a rewrite engine
    ///
    /// A `Location` and 301/302/307/308 are the whole of it: no regular expressions, no captures, no
    /// substitution. Every SEO migration needs exactly this, and every one of them currently has to
    /// be PHP — a script executed for a request whose entire answer is one header. A rewrite engine
    /// is a language with its own operator surface and its own bugs, and nginx's `rewrite` is the
    /// part of nginx's configuration nobody can read. **Non-Turing-complete is the feature.**
    ///
    /// # The one substitution, and why it is not a regex
    ///
    /// `to` may contain `{path}`, which is replaced with the request's own path-and-query — the
    /// whole of it, verbatim. That is what makes "send everything under `/old` to `/new`, keeping the
    /// rest of the URL" expressible without a capture group:
    ///
    /// ```toml
    /// redirect = { status = 308, to = "/new{path}" }
    /// ```
    ///
    /// A `{path}` that would produce a redirect to the same path it was given is **refused at
    /// startup**, because it is a loop the client cannot escape, and answering it with a 500 at
    /// request time would turn a configuration slip into an incident.
    ///
    /// # What it does not do
    ///
    /// **The `Host` is not rewritten.** A redirect to a relative `to` stays on the host the client
    /// asked for; one to an absolute URL leaves this server. Redirecting a name to another name is a
    /// site-level decision and is left to `redirect_to_https` or to the proxy — a route matching
    /// `host` *and* redirecting would be the same table answering "which site" twice.
    #[serde(default)]
    pub redirect: Option<RedirectConfig>,

    /// The directory this route's **static files** resolve against, instead of the site's
    /// `document_root`.
    ///
    /// ```toml
    /// [[server.routes]]
    /// path_prefix = "/downloads"
    /// root = "/srv/files"
    /// policy = "static"
    /// ```
    ///
    /// This is the mount this server otherwise lacks: a directory outside the document root served
    /// under a URL prefix, without an application script and without a symlink an operator has to
    /// remember to re-create on every deploy. nginx spells it `alias`; this is the same idea with one
    /// root per route rather than a path suffix to concatenate, because the concatenation is exactly
    /// where nginx's `alias` surprises people.
    ///
    /// # Why it is a route key and not a second `document_root`
    ///
    /// A route stating a root still cannot change where *scripts* resolve. `php-cgi`'s
    /// `SCRIPT_FILENAME` comes from the site, because a root that could move it would be a way to
    /// execute an arbitrary file under an unrelated directory. A route root only ever answers
    /// `GET`/`HEAD`/`OPTIONS` from disk through the static layer's source guard — the narrower grant.
    ///
    /// # What the root is checked against
    ///
    /// **An absolute path is required**, and that is deliberate: it is the one meaning that does not
    /// depend on where the process was started, which is the rule `sendfile.roots` already follows.
    /// A *relative* root would resolve against this file's directory, and the site table that builds
    /// the static layer has no configuration directory to resolve it with — so a relative root is a
    /// typo this refuses rather than a path that resolves somewhere surprising.
    ///
    /// A root that does not exist, or that is not a directory, is **refused at startup** rather than
    /// skipped: a skipped root is a feature that silently 404s, and the operator would blame the file.
    ///
    /// Escapes are refused by the same rules the site's own root uses — `..` is refused before any
    /// filesystem access, and dotfiles are hidden — so a route root is a *narrower* place to serve
    /// from, never a way out of one.
    #[serde(default)]
    pub root: Option<PathBuf>,

    /// Override the site's `static_files.directory_listing` for this route's subtree.
    ///
    /// `true` answers a directory with no index file with a generated HTML listing; `false` turns
    /// an inherited listing off for the subtree. Refused beside `redirect` and beside
    /// `policy = "backend"`, where the static layer is never consulted.
    #[serde(default)]
    pub directory_listing: Option<bool>,

    /// A rate limit for the requests this route selects, in addition to `[server.rate_limit]`.
    ///
    /// ```toml
    /// [[server.routes]]
    /// path_prefix = "/api/send"
    /// backend = "app"
    /// rate_limit = { rate = 20, interval = 60000, key = "ip" }
    /// ```
    ///
    /// **Additive, and the route cannot loosen the process limit.** `[server.rate_limit]` is
    /// consulted before routing exists — before the site is resolved, before the static `stat`,
    /// before the body is read — because a limit's whole value is that a refused request costs a map
    /// lookup rather than the work it meant to spend. Moving it after the route table to let a route
    /// *replace* it would give every request a `stat` it was not going to need.
    ///
    /// So the two buckets are independent: the deployment's limit stays in force, and a matched
    /// route adds a second. Two policies over one client are two buckets rather than one shared
    /// counter, because a [`RateLimitPolicy`] owns its own table — which is what makes this a route
    /// key rather than a reason to redesign the limiter.
    ///
    /// The intended shape is a tight limit on one expensive endpoint and a generous deployment
    /// limit everywhere else. It is the reason the process-wide limit is documented as "a floor
    /// rather than the only limit": raising `[server.rate_limit]` so that a dashboard is comfortable
    /// no longer means the collector endpoint lost its protection.
    #[serde(default)]
    pub rate_limit: Option<RateLimitConfig>,

    /// Remove this route's `path_prefix` from the path before forwarding it.
    ///
    /// ```toml
    /// [[server.routes]]
    /// path_prefix = "/analytics"
    /// backend = "umami"
    /// strip_prefix = true
    /// ```
    ///
    /// `/analytics/api/send` reaches the backend as `/api/send`. That is the whole feature: a
    /// service that owns its own paths at the root — an analytics collector mounted under a
    /// namespace, a metrics endpoint behind a name — can be served from a subpath without the
    /// application knowing.
    ///
    /// # Why a boolean rather than a replacement string
    ///
    /// Because the only honest replacement is "delete the prefix". A `from`/`to` pair is a rewrite
    /// engine, and the reason [`RouteConfig::redirect`] is deliberately not one applies here too:
    /// **non-Turing-complete is the feature**. A deployment that needs to map `/a` onto `/b` names
    /// `path_prefix = "/a"` with `strip_prefix = true` and has the backend mount `/b` — which is
    /// where routing belongs, since it is the application that knows its own URLs.
    ///
    /// # What it refuses
    ///
    /// - **A backend that resolves scripts.** A `spawn_cgi` or `external` backend turns the path into
    ///   a `SCRIPT_FILENAME` through the document root, so a stripped prefix would stat a file that is
    ///   not the one the client asked for. Refused at startup rather than producing a 404 nobody can
    ///   explain.
    /// - **A route with no `path_prefix`**, because there is nothing to strip and an operator who
    ///   wrote it is telling this server something it cannot do.
    /// - **A prefix that would empty the path.** `/analytics` alone becomes `/`, never the empty
    ///   string.
    ///
    /// # What it does not touch
    ///
    /// The static layer, a redirect's `{path}`, the route's own `path_prefix` match and
    /// `REQUEST_URI` as a *routing* input — all decided before this. Only the path the **backend**
    /// receives changes, which is why a route with `policy = "static"` refuses it.
    #[serde(default)]
    pub strip_prefix: bool,
}

/// A route's answer: a status and where to send the client.
///
/// See [`RouteConfig::redirect`] for what this deliberately is not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedirectConfig {
    /// The status: `301`, `302`, `303`, `307` or `308`. Required, because the choice is not
    /// cosmetic.
    ///
    /// The five are the ones RFC 9110 defines for this, and the default is deliberately *not*
    /// filled in:
    ///
    /// - `301` **permanent**, and a client may cache it for ever. A browser that has cached a
    ///   `301` will not ask again, so a `301` written by mistake is not something a reload fixes.
    /// - `302` **found**, temporary, and the common case for "not here right now". A `POST` may be
    ///   turned into a `GET`, which is what most clients have always done and what the standard now
    ///   permits.
    /// - `303` **see other**, which turns any method into a `GET` — the right answer after a
    ///   `POST` succeeds and the client should go and *look* at the result.
    /// - `307`/`308` **temporary/permanent** with the method *preserved*, which is what an API
    ///   redirect needs: a `PUT` that becomes a `GET` silently loses its body.
    ///
    /// Anything else is refused by name, including `300` and `304`, which are in the 3xx range and
    /// are not this.
    pub status: u16,

    /// Where to send the client: a path, or an absolute `http`/`https` URL.
    ///
    /// `{path}` is replaced with the request's path and query. A bare absolute URL is written as it
    /// is. **A `to` that is not one of those is refused at startup** rather than emitted as a
    /// `Location` a client cannot parse.
    pub to: String,
}

impl RedirectConfig {
    /// The tokens a `to` may contain, in the order they are substituted.
    ///
    /// **A closed list of three, and that is the whole design.** `{path}` is the request's whole
    /// path-and-query, `{rest}` is that path with the route's own `path_prefix` removed, and
    /// `{query}` is the query string alone. Every one of them is a verbatim slice of what the client
    /// sent: nothing is decoded, parsed, or re-encoded. That is what keeps a `Location` this server
    /// writes from ever meaning something other than what the client asked for.
    ///
    /// What is deliberately *not* here — and would make this a rewrite engine — is anything that
    /// reads *into* the request: `{query.id}`, `{arg:1}`, captures. Those have no answer at startup
    /// for the ordinary cases (`?q=5` with no `id`, `?id=1&id=2`, `%2F%2Fevil.com` after decoding),
    /// so each one would have to invent a policy per request, and a policy per request is a program.
    pub const TOKENS: [&'static str; 3] = ["{path}", "{rest}", "{query}"];

    /// Whether this redirect can be answered without knowing anything about the request.
    ///
    /// Only a `to` naming none of [`RedirectConfig::TOKENS`] is constant, so the `Location` is one
    /// header written from the configuration — see `validate` for the one property that has to hold
    /// for it to be correct.
    #[must_use]
    pub fn is_constant(&self) -> bool {
        !Self::TOKENS.iter().any(|token| self.to.contains(token))
    }

    /// The `Location` for a request whose path-and-query is `path`, with no route prefix.
    ///
    /// The shorthand for a caller that has no `path_prefix` in hand — and what a `{rest}` beside no
    /// prefix expands to, which validation refuses anyway. See [`RedirectConfig::location_for`].
    #[must_use]
    pub fn location(&self, path: &str) -> String {
        self.expand(path, None)
    }

    /// The `Location` for one request, given the route that matched it.
    ///
    /// `path` is the request's path-and-query, verbatim; `prefix` is the route's own `path_prefix`,
    /// which is what `{rest}` subtracts. Both front ends call *this* rather than
    /// [`RedirectConfig::location`], so a `{rest}` means the same thing on the FastCGI path as on the
    /// HTTP one.
    ///
    /// **One left-to-right pass, not a `replace` per token.** A token's replacement is
    /// client-supplied, so `?next=/{rest}` would be rewritten again by a later pass if the
    /// replacements were applied sequentially; a single pass makes the expansion idempotent by
    /// construction.
    #[must_use]
    pub fn location_for(&self, path: &str, prefix: Option<&str>) -> String {
        self.expand(path, prefix)
    }

    fn expand(&self, path: &str, prefix: Option<&str>) -> String {
        // `{rest}` is the canonical path after the prefix — the same path the route matched — and
        // it is re-encoded for `Location`, so a decoded space cannot become an illegal header.
        // `{path}` and `{query}` stay the request as sent, which is what the docs promise.
        let canonical = crate::path::canonical_path(path);
        let query = query_of(path);
        let mut out = String::with_capacity(self.to.len() + path.len());
        let mut rest = self.to.as_str();
        while !rest.is_empty() {
            // The earliest of the tokens, so a template naming two of them is expanded in one pass and
            // neither replacement is scanned again.
            let Some((at, token)) = Self::TOKENS
                .iter()
                .filter_map(|token| rest.find(token).map(|at| (at, *token)))
                .min_by_key(|(at, _)| *at)
            else {
                out.push_str(rest);
                break;
            };
            out.push_str(&rest[..at]);
            match token {
                "{path}" => out.push_str(path),
                "{rest}" => {
                    out.push_str(&crate::path::percent_encode_path(rest_after(
                        &canonical, prefix,
                    )));
                    if !query.is_empty() {
                        out.push('?');
                        out.push_str(query);
                    }
                }
                "{query}" => out.push_str(query),
                other => out.push_str(other),
            }
            rest = &rest[at + token.len()..];
        }
        out
    }
}

/// The query of a path-and-query, without the `?`; empty when there is none.
///
/// **Verbatim, and never decoded.** A `{query}` is the bytes the client sent after the `?`, which is
/// the only form that can be put back into a `Location` without a decoding policy — and a decoding
/// policy (`%2F%2Fevil.com` becoming `//evil.com`) is precisely how a template would stop being a
/// list of answers and become a program.
fn query_of(path: &str) -> &str {
    path.split_once('?').map_or("", |(_, query)| query)
}

/// The request's path with a route's `path_prefix` removed, and its query.
///
/// `/blog/a/b?x=1` under `/blog` is `/a/b?x=1`. Two callers share this rule and must not each grow a
/// copy: a redirect's `{rest}` token, and the static layer's per-route `root` — where the prefix is the
/// *mount point*, so `/downloads/x` resolves to `<root>/x` rather than `<root>/downloads/x`. Those are
/// the same question ("what is this request's path relative to the route?") asked twice, which is the
/// drift this server refuses everywhere else.
///
/// The remainder carries its own leading `/` and its query, so it is literally "everything after the
/// prefix": an author writing `"/news{rest}"` does not add a second slash, and one who writes
/// `"/news/{rest}"` gets `/news//a/b` — a visible mistake rather than a plausible URL that is wrong.
///
/// A path that does not begin with the prefix on a **segment boundary** — `/blogger` under `/blog` — is
/// returned whole. The router matches textually and can reach here with such a path, and treating
/// `ger/a` as a remainder would redirect to, or serve, something that never existed.
#[must_use]
pub fn path_after_prefix<'a>(path: &'a str, prefix: &str) -> &'a str {
    // One trailing slash is the separator, not part of the name: `/blog/` and `/blog` must describe the
    // same subtree, or the two spellings differ on whether the remainder keeps a slash.
    let prefix = prefix.strip_suffix('/').unwrap_or(prefix);
    let path_only = &path[..path.find('?').unwrap_or(path.len())];
    match path_only.strip_prefix(prefix) {
        // Contiguous with the query, so the remainder is one slice of `path` and nothing is copied.
        Some(after) if after.is_empty() || after.starts_with('/') => &path[prefix.len()..],
        _ => path,
    }
}

/// [`path_after_prefix`] for a route that may state none, which is then the whole path.
fn rest_after<'a>(path: &'a str, prefix: Option<&str>) -> &'a str {
    match prefix {
        Some(prefix) => path_after_prefix(path, prefix),
        None => path,
    }
}

impl RouteConfig {
    /// How specific this route is: the number of constraints it states.
    ///
    /// Used to pick a winner when several routes match, so a route naming a host
    /// and a path beats one naming only the path.
    ///
    /// **A redirect outranks an otherwise equally specific route that serves**, and that is why it
    /// adds to the count rather than being ignored. A deployment migrating `/old` writes a redirect
    /// for the prefix; a pre-existing `/old/api` route with the same two constraints would otherwise
    /// tie, and the tie goes to the earlier entry — which is the one that was there before the
    /// migration and is the one being retired. The redirect is the newer, more specific *intent*, so
    /// it wins outright.
    pub fn specificity(&self) -> usize {
        self.host.is_some() as usize
            + self.path_prefix.is_some() as usize
            + self.path_suffix.is_some() as usize
            + self.redirect.is_some() as usize
    }

    /// Whether this route's host constraint is an exact name rather than a
    /// wildcard.
    ///
    /// An exact host is the more specific claim about the same request, so it wins
    /// a tie against a wildcard that also matches — see [`Config::route_backend`].
    pub fn has_exact_host(&self) -> bool {
        self.host
            .as_deref()
            .is_some_and(|host| !host.starts_with("*."))
    }

    /// Whether this route's constraints all match the given host and **canonical** path.
    ///
    /// Callers reach this through [`select_route_indexed`], which canonicalises the request path
    /// first; `path` here is the decoded, dot-resolved form without its query.
    pub fn matches(&self, host: Option<&str>, path: &str) -> bool {
        if let Some(wanted) = &self.path_prefix {
            // **A segment boundary, not a substring.** `/private` must not match `/privatex`,
            // which is the whole difference between a route that hides a directory and one that
            // hides a directory plus everything whose name happens to start the same way. The
            // rule is `path_after_prefix`'s — the same one `strip_prefix` follows — so a route
            // that matches is a route whose prefix is actually a prefix of the path *segments*.
            let prefix = wanted.strip_suffix('/').unwrap_or(wanted.as_str());
            let path_only = &path[..path.find('?').unwrap_or(path.len())];
            let matched = match path_only.strip_prefix(prefix) {
                // The prefix is the whole path, or is followed by a separator. `/api/` and `/api`
                // both match `prefix = "/api"`, and a query string continues a path rather than a
                // segment.
                Some(after) => after.is_empty() || after.starts_with('/') || after.starts_with('?'),
                None => false,
            };
            if !matched {
                return false;
            }
        }
        if let Some(wanted) = &self.path_suffix {
            // Byte-wise and case-insensitive, like `has_php_extension`, rather than
            // `path.to_ascii_lowercase().ends_with(...)`, which would allocate a copy
            // of the whole path per request to answer a question about its last few
            // bytes. The comparison is on bytes because a byte offset taken from the
            // end of a `&str` can land inside a multi-byte character and slicing
            // there panics, so a path with non-ASCII in it must still be answerable.
            let wanted = wanted.as_bytes();
            let bytes = path.as_bytes();
            if bytes.len() < wanted.len()
                || !bytes[bytes.len() - wanted.len()..].eq_ignore_ascii_case(wanted)
            {
                return false;
            }
        }
        if let Some(wanted) = &self.host {
            if !host_matches(wanted, host) {
                return false;
            }
        }
        true
    }
}

/// Whether a `Host` header matches a configured host pattern.
///
/// One function for the route table, and [`crate::hostmap::HostMap`] for the site and
/// certificate tables. The two are separate implementations of one rule — a map probe versus a
/// walk over the host's own labels — so they are pinned against each other by a test
/// (`this_table_and_host_matches_agree_on_every_shape` in the hostmap module) rather than
/// trusted to stay in step. That test found the divergence it was written for: this function
/// used to accept `a..example.com` for `*.example.com`, because an empty label is still a label
/// by this arithmetic.
///
/// The pattern is an exact name, compared case-insensitively with any `:port` stripped, or a
/// leading `*.` wildcard. `*.example.com` matches `a.example.com` and `a.b.example.com` but
/// *not* `example.com` itself: a wildcard names a subdomain, and treating it as also matching
/// the bare domain would silently widen every rule that used one.
pub fn host_matches(pattern: &str, host: Option<&str>) -> bool {
    let host = host.unwrap_or_default();
    let host = strip_port(host);
    if host.is_empty() {
        return false;
    }

    match pattern.strip_prefix("*.") {
        None => host.eq_ignore_ascii_case(pattern),
        Some(suffix) => {
            // The host must be longer than the suffix *plus* the separating dot, and that dot
            // must be there. Both halves are needed: without the length check, `.example.com`
            // would pass — it is exactly one byte longer than the suffix and that byte is a
            // dot — and the wildcard would be claimed by an empty label.
            let suffix_len = suffix.len();
            if host.len() <= suffix_len + 1 {
                return false;
            }
            let dot = host.len() - suffix_len - 1;
            if host.as_bytes()[dot] != b'.' {
                return false;
            }
            // And the label *before* that dot must be non-empty, which one length check cannot
            // express: `a..example.com` is longer than the suffix, and the byte before the
            // suffix really is a dot — but the label it separates is empty, so this is not a
            // subdomain of `example.com`. A name with a zero-length label is not a host name.
            if dot == 0 || host.as_bytes()[dot - 1] == b'.' {
                return false;
            }
            host[host.len() - suffix_len..].eq_ignore_ascii_case(suffix)
        }
    }
}

/// Pick a backend from a route table, or `None` when nothing matches.
///
/// Free rather than a method on [`Config`] because a site carries its own table, and
/// the two must be selected by the same rule — a site whose routes were matched even
/// slightly differently from the server's would be a bug nobody could reproduce from
/// reading either table alone.
pub fn select_backend<'a>(
    routes: &'a [RouteConfig],
    host: Option<&str>,
    path: &str,
) -> Option<&'a str> {
    select_route(routes, host, path).and_then(|route| route.backend.as_deref())
}

/// [`select_backend`], keeping the route so its other properties are available.
///
/// **`max_by_key` alone would be wrong, and the difference decides what a backend is granted.**
/// `Iterator::max_by_key` returns the *last* maximum, while the rule this table documents — and
/// which [`Config::route_backend`] states — is that ties go to the **earlier** entry. For a while the
/// two disagreed harmlessly: a tie meant two routes that behaved identically for routing. They no
/// longer behave identically, because `[rpc]` derives a token from the backend a route selects, so
/// reversing the tie hands one backend's call plane to another. `max_by` with a `>=` on the
/// comparison is the standard way to get the first maximum, and it is spelled out rather than
/// relying on `max_by_key`'s documented-but-easy-to-miss reverse scan.
pub fn select_route<'a>(
    routes: &'a [RouteConfig],
    host: Option<&str>,
    path: &str,
) -> Option<&'a RouteConfig> {
    select_route_indexed(routes, host, path).map(|(route, _)| route)
}

/// [`select_route`], keeping the matched route's position in its table.
///
/// The index is what lets a route's own settings be found without searching for it again. A caller
/// that needs both — the request path, which looks up the route's rate limit — would otherwise have
/// to compare each entry against the returned reference, which is a scan on a path whose whole point
/// is to do no avoidable work.
pub fn select_route_indexed<'a>(
    routes: &'a [RouteConfig],
    host: Option<&str>,
    path: &str,
) -> Option<(&'a RouteConfig, usize)> {
    if routes.is_empty() {
        return None;
    }
    // **The canonical path, not the raw text.** A route decides which backend answers and which
    // policy applies, while the script resolver percent-decodes the path and the filesystem
    // resolves `..`, trailing dots and separators. Matching the raw text let `/%75ploads/shell.php`
    // miss a `/uploads` static-only route and reach the default backend, which then ran the file.
    // Every caller goes through here, so both front ends and the route rate limits cannot disagree
    // about which entry matched. An ordinary path borrows untouched.
    let path = crate::path::canonical_path(path);
    // Positions rather than the entries, so the winner's index comes back with it. `max_by` compares
    // `(specificity, exact_host)` exactly as before; only what it carries changed, and it carries a
    // `usize` rather than a clone so the comparison is unchanged in cost.
    routes
        .iter()
        .enumerate()
        .filter(|(_, route)| route.matches(host, &path))
        .max_by(|(_, left), (_, right)| {
            let left = (left.specificity(), left.has_exact_host());
            let right = (right.specificity(), right.has_exact_host());
            // `>=` rather than `>`: on a tie the *earlier* route has to win, so as `max_by` walks
            // forward it must not replace its current best with an equally good later one.
            if left >= right {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            }
        })
        .map(|(index, route)| (route, index))
}

/// Whether a route proves its path names a script, so the caller need not `stat` it.
///
/// `php-cgi` checks that a script exists and answers `No input file specified` when it
/// does not, so *existence* is genuinely its business. What it does **not** do is check
/// that the file is PHP: handed `config.json` it emits it verbatim with a 200. So the `stat` in
/// the router is doing two jobs, and only one of them is
/// removable.
///
/// The removable one is removable exactly when the pattern already pins a script
/// extension: then the file can only be a script, and its absence is PHP's own 404. That is a
/// static property of the configuration, so it is decided once at startup rather than
/// per request — and never written by hand, because the decision belongs with the code
/// that knows why it is safe.
///
/// `extensions` is the site's list rather than a constant. An earlier version of this function compared
/// against `["php", "php3", "phtml"]` directly, so a site that widened the router's list would
/// have had its `.py` routes quietly keep the `stat` — safe, but a second spelling of one rule
/// that could drift in the other direction too.
pub fn skip_stat(
    route: &RouteConfig,
    backend_interprets_path: bool,
    extensions: &crate::script::ScriptExtensions,
) -> bool {
    // A route may name no backend, which means `policy = "static"`: the static layer answers
    // every request under it and nothing dispatches. `backend_interprets_path` is then
    // vacuously false, and treating that as "skip the stat" would remove the one check a
    // files-only subtree depends on -- so the caller is the wrong place to ask. Nothing to skip
    // for: with no backend the stat is the only thing that resolves the request.
    if route.backend.is_none() {
        return false;
    }
    // A backend that does not interpret the path never reads the file it names, so there is
    // nothing for the stat to protect. That covers two kinds for two different reasons: a worker
    // reads `script_filename` as metadata and routes on `REQUEST_URI`, and an upstream is handed
    // the path as a URL and does its own routing with it. See `BackendConfig::interprets_path`.
    if !backend_interprets_path {
        return true;
    }
    // A suffix that pins a script extension, e.g. `.php`. Compared with the same
    // case-insensitive rule the router uses, so the two cannot disagree about `/upload.PHP`.
    route
        .path_suffix
        .as_deref()
        .is_some_and(|suffix| is_script_extension(suffix, extensions))
}

/// Whether a `path_suffix` names a script extension, and nothing but one.
///
/// `".php"` and `"/entry.php"` do; `".json"` and `".css"` do not. A prefix says nothing
/// about the extension at all, which is why only a suffix can make this claim.
fn is_script_extension(suffix: &str, extensions: &crate::script::ScriptExtensions) -> bool {
    // The last `.`-separated part of the suffix is the extension it pins, so a suffix
    // carrying a path (`/api/entry.php`) is judged by its end rather than rejected.
    match suffix.rsplit_once('.') {
        Some((_, extension)) => extensions
            .as_slice()
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known)),
        None => false,
    }
}

/// A `Host` header without its `:port`, handling a bracketed IPv6 literal.
///
/// One implementation, in [`crate::hostmap`], because `host_matches` below and that module's
/// lookup have to normalise a header the same way — a port stripped in one and not the other
/// would make a route and a site disagree about the same request.
use crate::hostmap::strip_port;

impl Config {
    /// The backend that should serve this request, if a route matches it.
    ///
    /// The most specific matching route wins, and ties are broken by declaration
    /// order so the earlier entry wins. "Most specific" is stated rather than
    /// weighted, because a table whose winner could not be predicted by reading
    /// the file would be worse than one that is merely simple:
    ///
    /// 1. A route stating more constraints beats one stating fewer, so
    ///    `host + path_suffix` beats a bare `path_suffix`.
    /// 2. Among routes stating the same number, an exact `host` beats a `*.`
    ///    wildcard, since an exact name is the more specific claim about the same
    ///    request.
    /// 3. Anything still tied is settled by declaration order.
    pub fn route_backend(&self, host: Option<&str>, path: &str) -> Option<&str> {
        select_backend(&self.server.routes, host, path)
    }
}
