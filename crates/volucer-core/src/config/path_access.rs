//! `[server.path_access]` and `[sites.<name>.path_access]`.

use std::sync::Arc;

use super::*;
use crate::access::{AccessPolicy, Action, PathAccess, Satisfy};
use crate::pathscope::PathScope;

/// Which addresses may reach a site, or some of its paths.
///
/// ```toml
/// [server.path_access]
/// default = "deny"
/// rules   = [{ action = "allow", range = "10.0.0.0/8" }]
/// paths   = ["/admin"]          # omit for the whole site
/// except  = ["/admin/health"]
/// satisfy = "all"               # "any": either the rules or an authenticator admit
/// ```
///
/// Rules are read as in [`AccessConfig`], and `paths` and `except` as in [`BasicAuthConfig`].
/// Inherited, replaced and turned off per site exactly as `basic_auth` is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathAccessConfig {
    /// What an address that matches no rule gets.
    #[serde(default)]
    pub default: Action,

    /// The rules, evaluated top to bottom; the first match decides.
    #[serde(default)]
    pub rules: Vec<AccessRuleConfig>,

    /// The paths the rules apply to. Empty means every path.
    #[serde(default)]
    pub paths: Vec<String>,

    /// Paths inside those that everybody may reach.
    #[serde(default)]
    pub except: Vec<String>,

    /// Whether the address rules and the site's authenticators both have to admit a request
    /// (`"all"`, the default) or either may (`"any"`). `"any"` needs an authenticator on the
    /// resolved site.
    #[serde(default)]
    pub satisfy: Satisfy,
}

/// A `path_access` key: a table, or `false`.
pub type PathAccessSetting = TableOrOff<PathAccessConfig>;

impl Switchable for PathAccessConfig {
    const KEY: &'static str = "path_access";
    const INSTEAD_OF_TRUE: &'static str = "write a table with the rules";
}

impl PathAccessConfig {
    /// The policy this table describes.
    pub fn policy(&self, where_: &str) -> std::result::Result<PathAccess, String> {
        // A list of `allow` rules under the default `default` is the mistake to catch: it reads as
        // "only these" and admits everybody.
        if self.default == Action::Allow && self.rules.iter().all(|r| r.action == Action::Allow) {
            return Err(format!(
                "{where_} refuses nobody: no rule denies and `default` is \"allow\"; set \
                 default = \"deny\" to admit only the ranges listed"
            ));
        }
        let policy = AccessPolicy::new(
            self.rules.iter().map(|rule| (rule.action, &rule.range)),
            self.default,
        )
        .map_err(|reason| format!("{where_}: {reason}"))?;
        Ok(PathAccess::new(
            PathScope::new(&self.paths, &self.except, where_)?,
            policy,
            self.satisfy,
        ))
    }
}

/// The policy a site serves under: its own table's, `[server]`'s, or none.
///
/// A table that cannot be built locks the site rather than opening it. Validation has already
/// reported such a table to anyone who loads a configuration the ordinary way.
pub(crate) fn site_path_access(
    setting: Option<&PathAccessSetting>,
    inherited: Option<&Arc<PathAccess>>,
    where_: &str,
) -> Option<Arc<PathAccess>> {
    match setting {
        None => inherited.cloned(),
        Some(PathAccessSetting::Off) => None,
        Some(PathAccessSetting::Table(table)) => {
            Some(Arc::new(table.policy(where_).unwrap_or_else(|reason| {
                tracing::error!(%reason, "path_access could not be built; the site is locked");
                PathAccess::locked()
            })))
        }
    }
}
