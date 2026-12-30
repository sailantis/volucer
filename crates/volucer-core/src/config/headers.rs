//! `[server.headers]` and `[sites.<name>.headers]`.

use super::*;
use crate::headers::{HeaderRule, ResponseHeaders};

/// What is added to, replaced on or taken from every response.
///
/// ```toml
/// [server.headers]
/// set     = { "X-Frame-Options" = "DENY" }          # replaces the backend's
/// default = { "Referrer-Policy" = "same-origin" }   # only if the response has none
/// remove  = ["X-Powered-By"]
/// ```
///
/// A site's table is laid over `[server]`'s header by header, as `error_pages` is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeadersConfig {
    #[serde(default)]
    pub set: BTreeMap<String, String>,

    #[serde(default)]
    pub default: BTreeMap<String, String>,

    #[serde(default)]
    pub remove: Vec<String>,
}

impl HeadersConfig {
    /// The rules this table states.
    pub fn rules(&self, where_: &str) -> std::result::Result<ResponseHeaders, String> {
        let set = self
            .set
            .iter()
            .map(|(name, value)| ("set", name, HeaderRule::Set(value.clone())));
        let default = self
            .default
            .iter()
            .map(|(name, value)| ("default", name, HeaderRule::Default(value.clone())));
        let remove = self
            .remove
            .iter()
            .map(|name| ("remove", name, HeaderRule::Remove));
        let mut rules = ResponseHeaders::default();
        for (list, name, rule) in set.chain(default).chain(remove) {
            rules
                .add(name, rule)
                .map_err(|reason| format!("{where_}.{list}: {reason}"))?;
        }
        Ok(rules)
    }
}
