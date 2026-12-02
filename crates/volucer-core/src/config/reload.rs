//! `[server.reload]` and `[sites.<name>.reload]`: re-run the workers when source files change.
//!
//! A development convenience, off unless a table asks for it. It exists because the alternative is
//! editing a PHP file and typing `volucer workers restart` by hand, which is the loop every
//! persistent-worker server needs and none of them enjoys.
//!
//! # Why it is per site
//!
//! `[server]` **is** the unnamed site (see [`Config::sites`]), which is why this table lives beside
//! `static_files` rather than at the top level. A reload is not an exception to that rule; it is
//! the same question one level down, and it buys three things:
//!
//! - **The unit of a roll is the backends a site's routes name.** [`RespawnSelector`] already
//!   addresses a backend by name, so one site's watcher leaves a co-tenant's pool alone. A
//!   process-wide watcher signals *everything*, which for a two-application deployment means editing
//!   one app's source briefly drains the other app's idle pool.
//! - **A file change belongs to a tree, and a tree belongs to a site.** `apps/api/src` and
//!   `apps/web/src` are different applications with different roots.
//! - **A site may want a different cadence**, or a different consequence.
//!
//! # What a change actually does
//!
//! Three verbs already exist, and this adds no fourth. `on_change` chooses *which* of them runs:
//!
//! | `on_change` | runs | the same thing as |
//! |---|---|---|
//! | `"roll"` (default) | `Verb::Roll` | `SIGUSR2`, `volucer workers restart` |
//! | `"reload"` | `Verb::Reload` | `SIGHUP` |
//! | `"both"` | `Reload`, then `Roll` | a config edit plus a code edit in one save |
//! | `"log"` | nothing | prints what matched, for checking the patterns fire |
//!
//! `"log"` exists because the first thing a developer debugs is *whether the watcher ran at all*.
//!
//! **`"reload"` is necessarily whole-file**: a configuration file is not divisible, so a site asking
//! for it re-reads every site's settings. `"roll"`, the default, is genuinely per-site.
//!
//! [`RespawnSelector`]: https://docs.rs/volucer-server/latest/volucer_server/struct.RespawnSelector.html

use super::*;

/// The default polling interval: one second, which is RoadRunner's default and the floor it refuses
/// to go below ("reload interval is too fast").
pub const DEFAULT_RELOAD_INTERVAL_MS: u64 = 1000;

/// The extensions watched when nothing is configured.
pub const DEFAULT_RELOAD_PATTERNS: [&str; 1] = ["php"];

/// What a detected change makes the server do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnChange {
    /// Replace the idle workers of this site's backends. The default, and what `SIGUSR2` does.
    #[default]
    Roll,
    /// Re-read the configuration file. What `SIGHUP` does, and necessarily whole-file.
    Reload,
    /// Re-read the configuration, then roll. For a save that edits a template and a setting.
    Both,
    /// Change nothing; print what matched. For checking that the patterns and directories actually
    /// fire, which is the first thing a developer needs to know.
    Log,
}

impl OnChange {
    /// The word this is written as, so a log line and a report cannot spell it differently.
    pub fn as_str(self) -> &'static str {
        match self {
            OnChange::Roll => "roll",
            OnChange::Reload => "reload",
            OnChange::Both => "both",
            OnChange::Log => "log",
        }
    }

    /// Whether this action replaces worker processes.
    pub fn rolls(self) -> bool {
        matches!(self, OnChange::Roll | OnChange::Both)
    }

    /// Whether this action re-reads the configuration file.
    pub fn reloads(self) -> bool {
        matches!(self, OnChange::Reload | OnChange::Both)
    }
}

/// A `reload` table as **written**, with one `Option` per key.
///
/// `Option` per key rather than a resolved value, because a site's table is an *override*: naming
/// one key must keep the server's others, which is the rule every per-site table in this file
/// follows. The consequence that matters here is the last one: a site's `reload` table overrides the
/// unnamed site's key by key, so `[sites.api.reload] dirs = [...]` keeps the server's `interval_ms`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReloadOverrides {
    /// How often the directories are walked.
    #[serde(default)]
    pub interval_ms: Option<u64>,

    /// Directories to watch, relative to the configuration file's directory.
    ///
    /// **Required**, and refused when empty: a watcher that watches nothing reads as a setting that
    /// works. This is the same rule `[server.sendfile] roots` follows.
    #[serde(default)]
    pub dirs: Option<Vec<PathBuf>>,

    /// Extensions a file must have to count, without the leading dot.
    #[serde(default)]
    pub patterns: Option<Vec<String>>,

    /// Whether to descend into subdirectories. Defaults to `true`, which is the opposite of
    /// RoadRunner's default and is deliberate: a directory of application code is almost never flat,
    /// so a false default silently watches one level and looks broken.
    #[serde(default)]
    pub recursive: Option<bool>,

    /// Directory *names* to skip, matched on a path component rather than as a substring.
    #[serde(default)]
    pub ignore: Option<Vec<String>>,

    /// What a change makes the server do.
    #[serde(default)]
    pub on_change: Option<OnChange>,

    /// Which backends to roll, or `None` for the ones this site's routes name.
    ///
    /// Written as the `RespawnSelector` grammar so one key covers every case: `"app"` for a backend,
    /// `"app.3"` for one slot, `"fpm,app"` for two. Refused at startup when it names an unknown
    /// backend, so a typo cannot become a watcher that silently rolls nothing.
    #[serde(default)]
    pub backends: Option<Vec<String>>,
}

/// A `reload` table with every default resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReloadConfig {
    /// How often the directories are walked.
    pub interval: std::time::Duration,
    /// Directories to watch, already resolved against the configuration file's directory.
    pub dirs: Vec<PathBuf>,
    /// The extensions a file must have to count, normalised.
    pub patterns: crate::extensions::Extensions,
    /// Whether to descend into subdirectories.
    pub recursive: bool,
    /// Directory names to skip.
    pub ignore: Vec<String>,
    /// What a change makes the server do.
    pub on_change: OnChange,
    /// The backends to roll, or `None` for the site's own.
    ///
    /// Kept as the written strings rather than as a parsed selector, because parsing one needs the
    /// deployment's backend names — which `volucer-core` does not have. The caller that builds the
    /// watcher resolves it once, through `RespawnSelector::parse`, which is also what reports an
    /// unknown name with the list of the real ones.
    pub backends: Option<Vec<String>>,
}

impl ReloadOverrides {
    /// This table applied over `base`.
    ///
    /// Key by key, so a site naming one thing keeps the server's others — the rule `static_files`
    /// and `compression` already follow.
    pub fn apply(&self, base: &ReloadConfig) -> ReloadConfig {
        ReloadConfig {
            interval: self
                .interval_ms
                .map(std::time::Duration::from_millis)
                .unwrap_or(base.interval),
            // `dirs` is the one key that **replaces** rather than inherits, because a list of
            // directories is what a site is describing: merging two trees would watch the
            // deployment's code from every site's watcher, which is the opposite of per-site.
            dirs: self.dirs.clone().unwrap_or_else(|| base.dirs.clone()),
            patterns: self
                .patterns
                .as_ref()
                .map(|patterns| {
                    crate::extensions::Extensions::from_config(patterns, "reload.patterns")
                        .unwrap_or_else(|_| base.patterns.clone())
                })
                .unwrap_or_else(|| base.patterns.clone()),
            recursive: self.recursive.unwrap_or(base.recursive),
            ignore: self.ignore.clone().unwrap_or_else(|| base.ignore.clone()),
            on_change: self.on_change.unwrap_or(base.on_change),
            backends: self.backends.clone().or_else(|| base.backends.clone()),
        }
    }

    /// Whether nothing was written at all, so no watcher should run.
    pub fn is_empty(&self) -> bool {
        self.dirs.is_none()
    }
}

impl Default for ReloadConfig {
    fn default() -> Self {
        ReloadConfig {
            interval: std::time::Duration::from_millis(DEFAULT_RELOAD_INTERVAL_MS),
            dirs: Vec::new(),
            patterns: crate::extensions::Extensions::from_config(
                &DEFAULT_RELOAD_PATTERNS
                    .iter()
                    .map(|pattern| (*pattern).to_string())
                    .collect::<Vec<_>>(),
                "the default reload patterns",
            )
            .expect("the default pattern list is valid by construction"),
            recursive: true,
            ignore: Vec::new(),
            on_change: OnChange::default(),
            backends: None,
        }
    }
}

impl ReloadConfig {
    /// Validate a table that has already been resolved.
    ///
    /// An interval of zero is refused rather than read as "as fast as possible": a poller with no
    /// sleep is a busy loop that would take a core from the server it is meant to help, and zero
    /// cannot mean "off" because *absence* is what turns the feature off.
    pub fn validate(&self, where_: &str) -> Result<()> {
        if self.dirs.is_empty() {
            return Err(Error::Config(format!(
                "{where_}.dirs is empty: name the directories to watch, or remove the table to \
                 turn reloading off"
            )));
        }
        if self.interval.is_zero() {
            return Err(Error::Config(format!(
                "{where_}.interval_ms is zero, which would poll without sleeping; set a value in \
                 milliseconds (1000 is the default), or remove the table to turn reloading off"
            )));
        }
        if self.patterns.is_empty() {
            return Err(Error::Config(format!(
                "{where_}.patterns is empty, so no file could ever match; name at least one \
                 extension, or remove the key to accept the defaults ({})",
                DEFAULT_RELOAD_PATTERNS.join(", ")
            )));
        }
        for ignored in &self.ignore {
            if ignored.trim().is_empty() {
                return Err(Error::Config(format!(
                    "{where_}.ignore contains an empty entry; name a directory, or remove it"
                )));
            }
            if ignored.contains(['/', '\\']) {
                return Err(Error::Config(format!(
                    "{where_}.ignore contains {ignored:?}, which names a path; it is matched on a \
                     path component, so write the directory's name (\"vendor\") and use `dirs` to \
                     narrow the tree"
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(text: &str) -> Config {
        Config::from_toml(text).expect("the fixture parses")
    }

    #[test]
    fn a_deployment_with_no_table_has_no_watcher() {
        let parsed = config("[server]\nhttp = \"127.0.0.1:0\"\n");
        parsed.validate().expect("valid");
        assert!(
            parsed.server.reload.dirs.is_none(),
            "absence is what turns the feature off, so a default must not mean 'watch something'"
        );
    }

    #[test]
    fn a_minimal_table_watches_the_given_directories() {
        let parsed = config(
            "[server]\nhttp = \"127.0.0.1:0\"\n\
             [server.reload]\ndirs = [\"app\", \"views\"]\n",
        );
        parsed.validate().expect("valid");
        let resolved = parsed.server.reload.apply(&ReloadConfig::default());
        assert_eq!(
            resolved.interval,
            std::time::Duration::from_millis(DEFAULT_RELOAD_INTERVAL_MS)
        );
        assert_eq!(resolved.dirs.len(), 2);
        assert!(resolved.recursive, "recursive is the default, unlike RR");
        assert_eq!(resolved.on_change, OnChange::Roll);
        assert_eq!(resolved.patterns.as_slice(), &["php"]);
        assert_eq!(resolved.backends, None);
    }

    #[test]
    fn a_zero_interval_is_refused_rather_than_read_as_fast_as_possible() {
        let parsed = config(
            "[server]\nhttp = \"127.0.0.1:0\"\n\
             [server.reload]\ndirs = [\"app\"]\ninterval_ms = 0\n",
        );
        let err = parsed
            .validate()
            .expect_err("zero would poll without sleeping");
        assert!(err.to_string().contains("interval_ms"), "{err}");
        assert!(err.to_string().contains("server.reload"), "{err}");
    }

    #[test]
    fn an_empty_directory_list_is_refused() {
        let parsed = config("[server]\nhttp = \"127.0.0.1:0\"\n[server.reload]\ndirs = []\n");
        let err = parsed
            .validate()
            .expect_err("a watcher that watches nothing is a lie");
        assert!(err.to_string().contains("dirs"), "{err}");
    }

    #[test]
    fn an_unknown_on_change_is_refused_by_name() {
        let err = Config::from_toml(
            "[server]\nhttp = \"127.0.0.1:0\"\n\
             [server.reload]\ndirs = [\"app\"]\non_change = \"restart\"\n",
        )
        .expect_err("there is no fourth verb to name");
        assert!(err.to_string().contains("on_change"), "{err}");
    }

    #[test]
    fn an_ignore_entry_that_names_a_path_is_refused() {
        let parsed = config(
            "[server]\nhttp = \"127.0.0.1:0\"\n\
             [server.reload]\ndirs = [\"app\"]\nignore = [\"vendor/composer\"]\n",
        );
        let err = parsed
            .validate()
            .expect_err("ignore is matched on a component");
        assert!(err.to_string().contains("ignore"), "{err}");
    }

    #[test]
    fn a_site_that_names_one_key_inherits_the_servers_others() {
        let parsed = config(
            "[server]\nhttp = \"127.0.0.1:0\"\n\
             [server.reload]\ndirs = [\"app\"]\ninterval_ms = 250\nrecursive = false\n\
             [sites.api]\nhosts = [\"api.test\"]\ndocument_root = \"/srv/api\"\n\
             [sites.api.reload]\ndirs = [\"apps/api/src\"]\n",
        );
        parsed.validate().expect("valid");
        let server = parsed.server.reload.apply(&ReloadConfig::default());
        let site = parsed.sites["api"]
            .reload
            .as_ref()
            .expect("the site states a table")
            .apply(&server);

        assert_eq!(
            site.dirs,
            vec![PathBuf::from("apps/api/src")],
            "a site's dirs describe its own tree, so they replace rather than merge"
        );
        assert_eq!(
            site.interval,
            std::time::Duration::from_millis(250),
            "the interval is inherited"
        );
        assert!(!site.recursive, "and so is every other unmentioned key");
    }

    #[test]
    fn every_on_change_reports_what_it_will_do() {
        assert!(OnChange::Roll.rolls() && !OnChange::Roll.reloads());
        assert!(!OnChange::Reload.rolls() && OnChange::Reload.reloads());
        assert!(OnChange::Both.rolls() && OnChange::Both.reloads());
        assert!(!OnChange::Log.rolls() && !OnChange::Log.reloads());
        for (variant, word) in [
            (OnChange::Roll, "roll"),
            (OnChange::Reload, "reload"),
            (OnChange::Both, "both"),
            (OnChange::Log, "log"),
        ] {
            assert_eq!(variant.as_str(), word);
        }
    }

    #[test]
    fn patterns_accept_the_same_spellings_as_every_other_extension_list() {
        let parsed = config(
            "[server]\nhttp = \"127.0.0.1:0\"\n\
             [server.reload]\ndirs = [\"app\"]\npatterns = [\".php\", \"PHP\", \"twig\"]\n",
        );
        parsed.validate().expect("valid");
        let resolved = parsed.server.reload.apply(&ReloadConfig::default());
        assert_eq!(resolved.patterns.as_slice(), &["php", "twig"]);
        assert!(resolved.patterns.matches("/app/View.php"));
        assert!(resolved.patterns.matches("/app/view.twig"));
        assert!(!resolved.patterns.matches("/app/app.js"));
    }
}
