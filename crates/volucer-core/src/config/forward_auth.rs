//! `[server.forward_auth]` and `[sites.<name>.forward_auth]`.

use std::sync::Arc;

use super::*;
use crate::forward_auth::ForwardAuth;
use crate::headers::check_configurable_header;
use crate::pathscope::PathScope;

/// External authentication: an HTTP subrequest in front of a site or some of its paths.
///
/// ```toml
/// [server.forward_auth]
/// origin       = "http://127.0.0.1:9000"   # the auth service (nginx auth_request style)
/// path         = "/verify"                 # GET <path>?<original query>
/// paths        = ["/admin"]                # omit to check the whole site
/// except       = ["/admin/health"]
/// copy_headers = ["X-Auth-User"]           # copied onto the request toward the backend
/// user_header  = "X-Auth-User"             # its value becomes REMOTE_USER
/// timeout      = "5s"
/// ```
///
/// A site inherits `[server]`'s table, replaces it **as a whole** with its own, or turns it off with
/// `forward_auth = false`, exactly like `basic_auth`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardAuthConfig {
    /// The auth service's origin: `http://host:port`, `https://host:port` or `unix:/path/to.sock`.
    ///
    /// Parsed with the same [`OriginSpec`] a backend `origin` uses; an `https://` origin is
    /// verified with `tls`, which is the same table an upstream backend uses.
    #[serde(default)]
    pub origin: String,

    /// How to reach and verify an `https://` origin. Refused beside any other scheme.
    #[serde(default)]
    pub tls: Option<UpstreamTlsConfig>,

    /// The path the subrequest asks for, e.g. `"/verify"`. The original query string is appended.
    #[serde(default)]
    pub path: String,

    /// The paths that are checked. Empty means every path.
    #[serde(default)]
    pub paths: Vec<String>,

    /// Paths inside those that are not checked.
    #[serde(default)]
    pub except: Vec<String>,

    /// How long the auth service has to answer. Refused at zero: a subrequest with no deadline
    /// holds the request for ever.
    #[serde(default = "default_forward_auth_timeout")]
    pub timeout: TimeSpan,

    /// Response headers from the auth answer copied onto the request toward the backend.
    #[serde(default)]
    pub copy_headers: Vec<String>,

    /// The response header whose value becomes the authenticated user (`REMOTE_USER`, the access
    /// log, and the worker's `remote_user`).
    #[serde(default)]
    pub user_header: Option<String>,
}

fn default_forward_auth_timeout() -> TimeSpan {
    TimeSpan::from_secs(5)
}

/// RFC 3986 path characters hyper's `Uri` accepts: unreserved, sub-delims, `:`, `@`, `/` and `%`
/// for percent-encoded bytes. Anything else would pass validation and then fail at request time.
fn is_uri_path_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'-' | b'.'
                | b'_'
                | b'~'
                | b'!'
                | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'@'
                | b'/'
                | b'%'
        )
}

impl Switchable for ForwardAuthConfig {
    const KEY: &'static str = "forward_auth";
    const INSTEAD_OF_TRUE: &'static str =
        "write a table naming the auth service: `origin` and `path`";
}

/// A `forward_auth` key: a table, or `false`.
pub type ForwardAuthSetting = TableOrOff<ForwardAuthConfig>;

impl ForwardAuthConfig {
    /// Check everything that can be judged without a network.
    pub fn check(&self, where_: &str) -> std::result::Result<(), String> {
        OriginSpec::parse(&self.origin, self.tls.clone())
            .map_err(|reason| format!("{where_}.origin: {reason}"))?;
        if let Some(tls) = &self.tls {
            tls.check(&format!("{where_}.tls"))?;
        }
        if self.path.is_empty() {
            return Err(format!(
                "{where_}.path is empty; name the path the subrequest asks for, e.g. \"/verify\""
            ));
        }
        if !self.path.starts_with('/') {
            return Err(format!("{where_}.path {:?} must start with '/'", self.path));
        }
        if self.path.contains(['?', '#'])
            || self.path.chars().any(|ch| ch.is_control() || ch == ' ')
        {
            return Err(format!(
                "{where_}.path {:?} must be a plain path: no query, fragment, space or control character",
                self.path
            ));
        }
        if !self.path.bytes().all(is_uri_path_byte) {
            return Err(format!(
                "{where_}.path {:?} contains a character that is not valid in a URI path; use plain ASCII or percent-encode it, e.g. \"/verify\"",
                self.path
            ));
        }
        PathScope::new(&self.paths, &self.except, where_)?;
        if self.timeout.is_zero() {
            return Err(format!(
                "{where_}.timeout is zero, which gives the auth service no time to answer; set a duration or remove the key"
            ));
        }
        for name in &self.copy_headers {
            check_configurable_header(name)
                .map_err(|reason| format!("{where_}.copy_headers: {reason}"))?;
        }
        if let Some(name) = &self.user_header {
            check_configurable_header(name)
                .map_err(|reason| format!("{where_}.user_header: {reason}"))?;
        }
        Ok(())
    }

    /// The policy this table describes.
    pub fn policy(&self, where_: &str) -> std::result::Result<ForwardAuth, String> {
        self.check(where_)?;
        let origin = OriginSpec::parse(&self.origin, self.tls.clone())
            .map_err(|reason| format!("{where_}.origin: {reason}"))?;
        Ok(ForwardAuth::new(
            origin,
            self.path.clone(),
            PathScope::new(&self.paths, &self.except, where_)?,
            self.timeout.as_duration(),
            self.copy_headers.clone(),
            self.user_header.clone(),
        ))
    }
}

/// The policy a site serves under: its own table's, `[server]`'s, or none.
///
/// A table that cannot be built locks the site rather than opening it, as `basic_auth` does.
pub(crate) fn site_forward_auth(
    setting: Option<&ForwardAuthSetting>,
    inherited: Option<&Arc<ForwardAuth>>,
    where_: &str,
) -> Option<Arc<ForwardAuth>> {
    match setting {
        None => inherited.cloned(),
        Some(ForwardAuthSetting::Off) => None,
        Some(ForwardAuthSetting::Table(table)) => {
            Some(Arc::new(table.policy(where_).unwrap_or_else(|reason| {
                tracing::error!(%reason, "forward_auth could not be built; the site is locked");
                ForwardAuth::locked()
            })))
        }
    }
}
