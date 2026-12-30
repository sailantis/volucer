//! `[server.static_files]`: how files under a document root are served.

use super::*;

/// How files under the document root are served.
///
/// The HTTP front-end only. A file goes to a backend when nothing here matches,
/// which is what keeps a front controller working: with `index.php` configured,
/// a path that names no file is PHP's business, not this layer's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticConfig {
    /// Serve files at all. Off by default, so an existing deployment is not
    /// changed by upgrading: a request that used to reach the front controller
    /// still does.
    #[serde(default)]
    pub enabled: bool,

    /// Serve `file.gz` or `file.br` when the client accepts that encoding.
    ///
    /// Opt-in because it assumes the build produced those files, and silently
    /// serving a stale one is worse than not serving it at all.
    #[serde(default)]
    pub precompressed: bool,

    /// Serve an index file for a directory, with a redirect when the URL has no
    /// trailing slash. When off, no index is tried; a directory is not a file and so goes to PHP
    /// (or to the directory listing when `directory_listing` is on) — which is what an application
    /// with no static build wants.
    #[serde(default = "default_true")]
    pub directory_index: bool,

    /// The index file names tried, in order, for a directory when `directory_index` is on.
    ///
    /// Each entry must be a single plain path segment (no `/`, `\`, `%`, `..`, NUL or leading dot)
    /// and must not be a script extension of the site: the static layer never serves scripts, so
    /// such a name could never be tried. Refused at `check`.
    #[serde(default = "default_index_files")]
    pub index_files: Vec<String>,

    /// Answer a directory that has no index file with a generated HTML listing.
    ///
    /// Off by default: publishing a directory's contents is opt-in. The list contains what the
    /// static layer would serve — dotfiles (except a leading `.well-known` when `well_known` is on),
    /// scripts, `deny`/`skip`/`only`-excluded extensions are left out. A route may override this
    /// with `directory_listing`.
    #[serde(default)]
    pub directory_listing: bool,

    /// How a generated directory listing is rendered.
    ///
    /// `html` (the default) is a styled table with name, size and modified time for people;
    /// `json` is an array of entries for tools. Only read when `directory_listing` is on.
    #[serde(default)]
    pub directory_listing_format: ListFormat,

    /// `Cache-Control` for files served from here.
    ///
    /// One value for everything, deliberately: a per-extension policy is a
    /// guess about someone else's build, and a wrong `immutable` is invisible
    /// until assets go stale.
    #[serde(default = "default_cache_control")]
    pub cache_control: String,

    /// Refuse a multi-range request larger than this many bytes.
    ///
    /// A multipart range answer is assembled in memory, and `bytes=0-,0-,0-,…`
    /// is a cheap way to ask a server to allocate. Single ranges and `Range:
    /// bytes=0-` are unaffected: they are answered by streaming.
    #[serde(default = "default_max_multirange")]
    pub max_multirange: ByteSize,

    /// Operator-defined `Content-Type` values by extension, overlaying the built-in table.
    ///
    /// Keys are normalised to lowercase without the leading dot (`webmanifest` and
    /// `.webmanifest` are the same extension). A site's entries override the same extension and
    /// inherit the rest.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mime_types: BTreeMap<String, String>,

    /// Which extensions this layer may answer for.
    ///
    /// ```toml
    /// [server.static_files.extensions]
    /// skip = [".php"]                      # hand to the backend, with no status
    /// deny = [".sql", ".env", ".bak"]      # 403, and the backend is not consulted
    /// only = [".css", ".js", ".html"]      # serve these, and hand the rest on
    /// ```
    ///
    /// The keys are also accepted **flat**, directly on `[server.static_files]`, because that is
    /// the shape a migration from RoadRunner's `static.allow`/`static.forbid` produces. Both
    /// spellings normalise into one value, so nothing downstream sees two answers.
    #[serde(default)]
    pub extensions: ExtensionOverrides,

    /// The pre-0.8 spelling of [`StaticConfig::extensions`]' `deny` list.
    ///
    /// Accepted and treated as `deny`, with a startup warning rather than silently: RoadRunner's
    /// `forbid` *forwards to PHP* instead of refusing, so honouring it quietly would give a
    /// migrating operator a 403 where the old server handed the file to the application — a
    /// behavioural change disguised as a rename.
    #[serde(default)]
    pub forbid: Option<Vec<String>>,

    /// The pre-0.8 spelling of [`StaticConfig::extensions`]' `only` list.
    ///
    /// Accepted for the same reason, and renamed because `[server.access] default = "allow"`
    /// means *admit* while this list means *serve only these*.
    #[serde(default)]
    pub allow: Option<Vec<String>>,

    /// The pre-0.8 spelling of [`StaticConfig::extensions`]' `skip` list.
    #[serde(default)]
    pub skip: Option<Vec<String>>,
}

impl StaticConfig {
    /// The extension lists as one decision, for the request path.
    ///
    /// Reads **both** spellings — the `extensions` table and the flat keys beside it — so a
    /// configuration written either way behaves identically without validation having to mutate the
    /// parsed file. Built here rather than in the front-end because the HTTP listener must not be
    /// the only thing that can answer "what does this site's policy say": a reload applies while no
    /// HTTP listener may exist at all.
    ///
    /// A list that validation would have refused falls back to the empty set, which is only the
    /// shape a caller sees if it skipped validation — and the empty set serves everything, so the
    /// failure direction is "the layer still works" rather than "the layer refuses everything".
    pub fn extension_policy(&self) -> crate::extensions::ExtensionPolicy {
        crate::extensions::ExtensionPolicy {
            deny: self.deny_extensions(),
            skip: self.skip_extensions(),
            only: self.only_extensions(),
        }
    }

    /// The refused extensions, whichever spelling stated them.
    ///
    /// `forbid` and `deny` are one list under two names, which [`StaticConfig::validate_extensions`]
    /// refuses when both are written; either reaching here alone is the migration path.
    pub fn deny_extensions(&self) -> crate::extensions::Extensions {
        self.extensions
            .deny
            .as_ref()
            .or(self.forbid.as_ref())
            .or(self.extensions.forbid.as_ref())
            .and_then(|list| crate::extensions::Extensions::from_config(list, "deny").ok())
            .unwrap_or_default()
    }

    /// The extensions this layer hands on, or an empty set.
    pub fn skip_extensions(&self) -> crate::extensions::Extensions {
        self.extensions
            .skip
            .as_ref()
            .or(self.skip.as_ref())
            .and_then(|list| crate::extensions::Extensions::from_config(list, "skip").ok())
            .unwrap_or_default()
    }

    /// The allowlist, or `None` for "no allowlist".
    ///
    /// `None` and `Some(empty)` mean the same thing at request time — both are "no allowlist" — but
    /// the distinction is kept because `only = []` in a *file* is an operator writing an empty list
    /// on purpose, and a diagnostic should be able to say so.
    pub fn only_extensions(&self) -> Option<crate::extensions::Extensions> {
        self.extensions
            .only
            .as_ref()
            .or(self.allow.as_ref())
            .and_then(|list| crate::extensions::Extensions::from_config(list, "only").ok())
    }
}

impl Default for StaticConfig {
    fn default() -> Self {
        StaticConfig {
            enabled: false,
            precompressed: false,
            directory_index: true,
            cache_control: default_cache_control(),
            max_multirange: default_max_multirange(),
            index_files: default_index_files(),
            directory_listing: false,
            directory_listing_format: ListFormat::Html,
            mime_types: BTreeMap::new(),
            extensions: ExtensionOverrides::default(),
            forbid: None,
            allow: None,
            skip: None,
        }
    }
}

/// How a generated directory listing is rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ListFormat {
    /// A styled HTML table: name, size and modified time, for people.
    #[default]
    Html,
    /// A JSON array of entries, for tools.
    Json,
}

impl ListFormat {
    /// The name as written in configuration, for logs and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            ListFormat::Html => "html",
            ListFormat::Json => "json",
        }
    }
}

/// Normalise one configured MIME extension: strip one optional leading dot and lowercase it.
///
/// Validation rejects anything that is not a single safe extension before this is used; this is
/// deliberately infallible so resolution can overlay a map without a second error path.
pub(crate) fn normalize_mime_key(raw: &str) -> String {
    raw.strip_prefix('.').unwrap_or(raw).to_ascii_lowercase()
}

/// A configured MIME map with every key normalised, later entries winning (validation has already
/// refused duplicates within one table).
pub(crate) fn normalized_mime_types(map: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    map.iter()
        .map(|(extension, value)| (normalize_mime_key(extension), value.clone()))
        .collect()
}

/// Validate an operator MIME map: safe single extensions, no duplicates after normalisation, and
/// printable ASCII `Content-Type` values without control characters.
pub(crate) fn validate_mime_types(map: &BTreeMap<String, String>, where_: &str) -> Result<()> {
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    for (raw_key, value) in map {
        let bare = raw_key.strip_prefix('.').unwrap_or(raw_key);
        if bare.is_empty() {
            return Err(Error::Config(format!(
                "{where_}.mime_types contains an empty extension"
            )));
        }
        if bare.contains('.') {
            return Err(Error::Config(format!(
                "{where_}.mime_types names {raw_key:?}, which has a dot inside; the lookup matches \
                 the final extension, so write it as one extension such as `webmanifest`"
            )));
        }
        if !bare
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'_'))
        {
            return Err(Error::Config(format!(
                "{where_}.mime_types names {raw_key:?}, which is not an extension; use ASCII \
                 letters, digits, `+`, `-` or `_`, with an optional leading dot"
            )));
        }
        let key = bare.to_ascii_lowercase();
        if let Some(previous) = seen.insert(key.clone(), raw_key.clone()) {
            return Err(Error::Config(format!(
                "{where_}.mime_types names extension {key:?} twice ({previous:?} and {raw_key:?}); \
                 write it once"
            )));
        }
        if value.trim().is_empty() {
            return Err(Error::Config(format!(
                "{where_}.mime_types.{raw_key} is empty; give the Content-Type value, such as \
                 \"application/manifest+json\""
            )));
        }
        if !value.bytes().all(|byte| (b' '..=b'~').contains(&byte)) {
            return Err(Error::Config(format!(
                "{where_}.mime_types.{raw_key} must be printable ASCII without control characters"
            )));
        }
    }
    Ok(())
}

/// The keys a `static_files` `extensions` table states, each optional.
///
/// `Option` per key rather than a resolved value, so "did not mention it" and "mentioned it and
/// chose the empty list" stay distinguishable in an override — the rule
/// [`StaticOverrides`] already follows. The three flat spellings on `[server.static_files]`
/// arrive here too, so one type holds every way of writing this.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionOverrides {
    /// Extensions this layer refuses with a `403`.
    #[serde(default)]
    pub deny: Option<Vec<String>>,
    /// Extensions this layer does not answer: the request goes to the backend.
    #[serde(default)]
    pub skip: Option<Vec<String>>,
    /// The extensions this layer serves at all; absent or empty means no allowlist.
    #[serde(default, alias = "allow")]
    pub only: Option<Vec<String>>,
    /// The pre-0.8 spelling of [`ExtensionOverrides::deny`], accepted inside the table too.
    #[serde(default, skip_serializing)]
    pub forbid: Option<Vec<String>>,
}

impl ExtensionOverrides {
    /// Whether nothing was written at all, in either spelling.
    pub fn is_empty(&self) -> bool {
        self.deny.is_none() && self.skip.is_none() && self.only.is_none() && self.forbid.is_none()
    }

    /// The `deny` list, whichever spelling stated it.
    ///
    /// `forbid` and `deny` are one list: a file naming both is contradictory and refused by
    /// [`ExtensionOverrides::fold_legacy`].
    pub fn deny_list(&self) -> Option<&[String]> {
        self.deny.as_deref().or(self.forbid.as_deref())
    }

    /// Whether a legacy spelling was used, so the caller can warn.
    ///
    /// `forbid` and `allow` are the RoadRunner names; they are accepted so a `.rr.yaml` migrates,
    /// and reported so an operator learns the volucer spelling rather than keeping the alias.
    pub fn legacy_key(&self, flat_forbid: bool, flat_allow: bool) -> Option<&'static str> {
        if flat_forbid || self.forbid.is_some() {
            Some("forbid (renamed `deny`)")
        } else if flat_allow {
            Some("allow (renamed `only`)")
        } else {
            None
        }
    }

    /// Fill this table from the flat keys on `[server.static_files]`.
    ///
    /// The flat spelling exists so a RoadRunner configuration migrates without a rewrite. One key
    /// written in *two* ways is refused rather than ordered, because two answers to one question is
    /// exactly the ambiguity this table exists to remove.
    pub fn fold_legacy(
        &mut self,
        forbid: Option<&Vec<String>>,
        allow: Option<&Vec<String>>,
        skip: Option<&Vec<String>>,
        where_: &str,
    ) -> Result<()> {
        for (flat, inside, names) in [
            (
                forbid,
                &self.deny,
                "`forbid` and `deny`, which are one list",
            ),
            (
                forbid,
                &self.forbid,
                "`forbid` as a key and inside the table",
            ),
            (skip, &self.skip, "`skip` as a key and inside the table"),
            (allow, &self.only, "`only` as a key and inside the table"),
        ] {
            if flat.is_some() && inside.is_some() {
                return Err(Error::Config(format!(
                    "{where_} states {names}; write it once"
                )));
            }
        }
        self.set_flat(forbid, allow, skip);
        Ok(())
    }

    /// Lay the flat keys over this table, without checking them.
    ///
    /// [`ExtensionOverrides::fold_legacy`] is the checked form and is what validation calls. Resolution
    /// calls this directly, because a configuration that reached it has already been refused for a
    /// key written both ways.
    pub fn set_flat(
        &mut self,
        forbid: Option<&Vec<String>>,
        allow: Option<&Vec<String>>,
        skip: Option<&Vec<String>>,
    ) {
        if let Some(values) = forbid {
            self.deny = Some(values.clone());
        }
        if let Some(values) = allow {
            self.only = Some(values.clone());
        }
        if let Some(values) = skip {
            self.skip = Some(values.clone());
        }
    }
}

fn default_cache_control() -> String {
    "public, max-age=3600".to_string()
}

/// The index file names tried when configuration says nothing: `index.html`.
pub fn default_index_files() -> Vec<String> {
    vec!["index.html".to_string()]
}

/// Validate `index_files`: non-empty list of plain single path segments that are not script
/// extensions of the site.
pub(crate) fn validate_index_files(
    index_files: &[String],
    scripts: &crate::script::ScriptExtensions,
    where_: &str,
) -> Result<()> {
    if index_files.is_empty() {
        return Err(Error::Config(format!(
            "{where_}.index_files is empty; set directory_index = false to serve no index, or \
             list at least one file name such as \"index.html\""
        )));
    }
    for name in index_files {
        if name.is_empty() {
            return Err(Error::Config(format!(
                "{where_}.index_files contains an empty name"
            )));
        }
        if name.starts_with('.') {
            return Err(Error::Config(format!(
                "{where_}.index_files contains {name:?}, which starts with a dot; dotfiles are \
                 never served by the static layer"
            )));
        }
        if name.contains('/') || name.contains('\\') {
            return Err(Error::Config(format!(
                "{where_}.index_files contains {name:?}, which names a path rather than one file \
                 name; use a single path segment such as \"index.html\""
            )));
        }
        if name.contains('%') || name.contains("..") || name.contains('\0') {
            return Err(Error::Config(format!(
                "{where_}.index_files contains {name:?}, which has `%`, `..` or a NUL byte; write \
                 the plain file name such as \"index.html\""
            )));
        }
        if name.chars().any(|character| character.is_control()) {
            return Err(Error::Config(format!(
                "{where_}.index_files contains {name:?}, which has a control character"
            )));
        }
        if scripts.matches(name) {
            return Err(Error::Config(format!(
                "{where_}.index_files contains {name:?}, which is a script extension for this \
                 site; the static layer never serves scripts, so it could never be tried"
            )));
        }
    }
    Ok(())
}

fn default_max_multirange() -> ByteSize {
    ByteSize::from_bytes(1024 * 1024)
}

/// Refuse the `dotfiles` key, which was removed, before any type is built.
///
/// A table-level scan, like the cache keys' and for the same reason: the message can name the key
/// and where it was written, which an untagged `StaticsSetting` cannot. Returns the configuration
/// path of the first offending key.
pub fn find_removed_static_key(table: &toml::Table) -> Option<String> {
    const WHY: &str =
        "dotfiles are never served, and `well_known = true` publishes `/.well-known/`";
    let names_it = |owner: &toml::Table| {
        owner
            .get("static_files")
            .and_then(toml::Value::as_table)
            .is_some_and(|statics| statics.contains_key("dotfiles"))
    };

    if let Some(server) = table.get("server").and_then(toml::Value::as_table) {
        if names_it(server) {
            return Some(format!(
                "server.static_files.dotfiles was removed: delete the line, because {WHY}"
            ));
        }
    }
    if let Some(sites) = table.get("sites").and_then(toml::Value::as_table) {
        for (name, site) in sites {
            if site.as_table().is_some_and(names_it) {
                return Some(format!(
                    "sites.{name}.static_files.dotfiles was removed: delete the line, because {WHY}"
                ));
            }
        }
    }
    None
}
