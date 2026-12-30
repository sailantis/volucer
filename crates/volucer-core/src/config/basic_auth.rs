//! `[server.basic_auth]` and `[sites.<name>.basic_auth]`.

use std::sync::Arc;

use serde::de::value::MapAccessDeserializer;
use serde::de::{Deserializer, MapAccess, Visitor};
use serde::ser::Serializer;

use super::*;
use crate::basic_auth::{check_hash, check_user_name, parse_users_file, BasicAuth};
use crate::pathscope::PathScope;
use crate::ratelimit::RateLimitPolicy;

/// A password in front of a site, or some of its paths.
///
/// ```toml
/// [server.basic_auth]
/// realm      = "Staging"
/// users      = { alice = "$2y$12$..." }   # `volucer hash-password` writes one
/// users_file = "secrets/htpasswd"         # `name:hash` lines, relative to this file
/// paths      = ["/admin"]                 # omit to protect the whole site
/// except     = ["/admin/health"]
/// ```
///
/// A site inherits `[server]`'s table, replaces it **as a whole** with its own, or turns it off with
/// `basic_auth = false`. Keys are not merged across the two: which users a password prompt accepts
/// should be readable from one table. See [`crate::pathscope`] for how `paths` and `except` match.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BasicAuthConfig {
    /// The name a browser shows in its password prompt.
    #[serde(default = "default_realm")]
    pub realm: String,

    /// User name to password hash (bcrypt or argon2id).
    #[serde(default)]
    pub users: BTreeMap<String, String>,

    /// A file of `name:hash` lines, merged with `users`. Read when the configuration is loaded, so
    /// an edit takes effect on the next reload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub users_file: Option<PathBuf>,

    /// The paths that need a password. Empty means every path.
    #[serde(default)]
    pub paths: Vec<String>,

    /// Paths inside those that do not.
    #[serde(default)]
    pub except: Vec<String>,

    /// How often one client may try a password that has not been verified yet. Defaults to ten a
    /// minute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<AttemptLimit>,

    /// What `users_file` held. `None` until [`Config::expand_basic_auth`] has read it.
    #[serde(skip)]
    file_users: Option<BTreeMap<String, String>>,
}

/// `max_attempts = { rate = 10, interval = "1m" }`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptLimit {
    pub rate: u32,
    #[serde(default = "default_attempt_interval")]
    pub interval: TimeSpan,
}

impl Default for AttemptLimit {
    fn default() -> Self {
        AttemptLimit {
            rate: 10,
            interval: default_attempt_interval(),
        }
    }
}

fn default_realm() -> String {
    "Restricted".to_string()
}

fn default_attempt_interval() -> TimeSpan {
    TimeSpan::from_secs(60)
}

/// Hashes stay out of logs and error messages.
impl std::fmt::Debug for BasicAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BasicAuthConfig")
            .field("realm", &self.realm)
            .field("users", &self.users.keys().collect::<Vec<_>>())
            .field("users_file", &self.users_file)
            .field("paths", &self.paths)
            .field("except", &self.except)
            .field("max_attempts", &self.max_attempts)
            .finish_non_exhaustive()
    }
}

/// A `basic_auth` key: a table, or `false`.
#[derive(Debug, Clone, PartialEq)]
pub enum BasicAuthSetting {
    /// `basic_auth = false`: no password here, whatever `[server]` says.
    Off,
    Table(Box<BasicAuthConfig>),
}

/// Written by hand so that a misspelled key inside the table is reported by name, which an untagged
/// enum cannot do.
impl<'de> Deserialize<'de> for BasicAuthSetting {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Setting;

        impl<'de> Visitor<'de> for Setting {
            type Value = BasicAuthSetting;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a basic_auth table, or `false`")
            }

            fn visit_bool<E: serde::de::Error>(
                self,
                value: bool,
            ) -> std::result::Result<Self::Value, E> {
                if value {
                    return Err(E::custom(
                        "`basic_auth = true` turns nothing on; write a table naming the users",
                    ));
                }
                Ok(BasicAuthSetting::Off)
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                BasicAuthConfig::deserialize(MapAccessDeserializer::new(map))
                    .map(|table| BasicAuthSetting::Table(Box::new(table)))
            }
        }

        deserializer.deserialize_any(Setting)
    }
}

impl Serialize for BasicAuthSetting {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            BasicAuthSetting::Off => serializer.serialize_bool(false),
            BasicAuthSetting::Table(table) => table.serialize(serializer),
        }
    }
}

impl BasicAuthConfig {
    /// Everything that can be judged without reading `users_file`.
    pub fn check(&self, where_: &str) -> std::result::Result<(), String> {
        if self.realm.is_empty()
            || !self
                .realm
                .bytes()
                .all(|b| (b' '..=b'~').contains(&b) && b != b'"' && b != b'\\')
        {
            return Err(format!(
                "{where_}.realm must be printable ASCII without `\"` or `\\`"
            ));
        }
        if self.users.is_empty() && self.users_file.is_none() {
            return Err(format!(
                "{where_} names no users; set `users` or `users_file`"
            ));
        }
        for (name, hash) in &self.users {
            check_user_name(name).map_err(|reason| format!("{where_}.users: {reason}"))?;
            check_hash(hash).map_err(|reason| format!("{where_}.users.{name}: {reason}"))?;
        }
        PathScope::new(&self.paths, &self.except, where_)?;
        self.attempt_policy(where_)?;
        Ok(())
    }

    fn attempt_policy(&self, where_: &str) -> std::result::Result<RateLimitPolicy, String> {
        let limit = self.max_attempts.clone().unwrap_or_default();
        RateLimitPolicy::new(
            KeyMode::Ip,
            None,
            limit.rate,
            limit.interval.as_duration(),
            None,
            None,
        )
        .map_err(|reason| format!("{where_}.max_attempts: {reason}"))
    }

    /// The policy this table describes, `users_file` included.
    pub fn policy(&self, where_: &str) -> std::result::Result<BasicAuth, String> {
        self.check(where_)?;
        let mut users = self.users.clone();
        if let Some(path) = &self.users_file {
            let Some(from_file) = &self.file_users else {
                return Err(format!(
                    "{where_}.users_file {} has not been read",
                    path.display()
                ));
            };
            for (name, hash) in from_file {
                if users.insert(name.clone(), hash.clone()).is_some() {
                    return Err(format!(
                        "{where_}: user {name:?} is both in `users` and in `users_file`"
                    ));
                }
            }
        }
        if users.is_empty() {
            return Err(format!("{where_} names no users"));
        }
        Ok(BasicAuth::new(
            self.realm.clone(),
            users,
            PathScope::new(&self.paths, &self.except, where_)?,
            self.attempt_policy(where_)?,
        ))
    }

    /// Read `users_file`, relative to the configuration's directory, and check the whole table.
    fn read_users(&mut self, where_: &str, config_dir: &Path) -> Result<()> {
        if let Some(path) = &self.users_file {
            let resolved = if path.is_absolute() {
                path.clone()
            } else {
                config_dir.join(path)
            };
            let text = std::fs::read_to_string(&resolved).map_err(|err| {
                Error::Config(format!("{where_}.users_file {}: {err}", resolved.display()))
            })?;
            let users = parse_users_file(&text).map_err(|reason| {
                Error::Config(format!(
                    "{where_}.users_file {}: {reason}",
                    resolved.display()
                ))
            })?;
            self.file_users = Some(users);
        }
        self.policy(where_).map_err(Error::Config)?;
        Ok(())
    }
}

/// The policy a site serves under: its own table's, `[server]`'s, or none.
///
/// A table that cannot be built locks the site rather than opening it. [`Config::expand_basic_auth`]
/// has already reported such a table to anyone who loads a configuration the ordinary way.
pub(crate) fn site_basic_auth(
    setting: Option<&BasicAuthSetting>,
    inherited: Option<&Arc<BasicAuth>>,
    where_: &str,
) -> Option<Arc<BasicAuth>> {
    match setting {
        None => inherited.cloned(),
        Some(BasicAuthSetting::Off) => None,
        Some(BasicAuthSetting::Table(table)) => {
            Some(Arc::new(table.policy(where_).unwrap_or_else(|reason| {
                tracing::error!(%reason, "basic_auth could not be built; the site is locked");
                BasicAuth::locked(&table.realm)
            })))
        }
    }
}

impl Config {
    /// Read every `users_file`, relative to `config_dir`.
    ///
    /// Called once per load, beside [`Config::expand_grpc_proto`], so a file that cannot be read
    /// stops a start and leaves a running configuration in place on a reload.
    pub fn expand_basic_auth(&mut self, config_dir: &Path) -> Result<()> {
        if let Some(BasicAuthSetting::Table(table)) = &mut self.server.basic_auth {
            table.read_users("server.basic_auth", config_dir)?;
        }
        for (name, site) in &mut self.sites {
            if let Some(BasicAuthSetting::Table(table)) = &mut site.basic_auth {
                table.read_users(&format!("sites.{name}.basic_auth"), config_dir)?;
            }
        }
        Ok(())
    }
}
