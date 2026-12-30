//! `[server.forward_auth]` / `[sites.<name>.forward_auth]`: a site's external-authentication policy.
//!
//! This is the *policy*, not the client: which paths the subrequest covers, where it goes and how
//! long it may take. The HTTP call lives in `volucer-server::forward_auth`, because both front ends
//! depend on that crate and `volucer-core` is the leaf neither async runtime nor HTTP client is
//! allowed into.

use std::time::Duration;

use crate::config::OriginSpec;
use crate::pathscope::PathScope;
use crate::script::ScriptExtensions;

/// A site's external-authentication policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardAuth {
    /// Where the auth service is reached, already validated.
    origin: OriginSpec,
    /// The path the subrequest asks for; the original query is appended.
    path: String,
    /// Which request paths the check covers, and which of them are excepted.
    scope: PathScope,
    /// How long the auth service has to answer before the request is refused.
    timeout: Duration,
    /// Response headers from the auth answer copied onto the request toward the backend.
    copy_headers: Vec<String>,
    /// The response header whose value becomes `REMOTE_USER`, when configured.
    user_header: Option<String>,
}

impl ForwardAuth {
    /// A policy over already validated parts.
    pub fn new(
        origin: OriginSpec,
        path: String,
        scope: PathScope,
        timeout: Duration,
        copy_headers: Vec<String>,
        user_header: Option<String>,
    ) -> Self {
        ForwardAuth {
            origin,
            path,
            scope,
            timeout,
            copy_headers,
            user_header,
        }
    }

    /// A policy that refuses every request: the fail-closed answer for a table that cannot be
    /// built after validation was skipped. Its origin is a closed loopback port, so the subrequest
    /// fails and the request is answered `502` rather than admitted.
    pub fn locked() -> Self {
        ForwardAuth {
            origin: OriginSpec::parse("http://127.0.0.1:1", None).expect("a fixed, valid origin"),
            path: "/".to_string(),
            scope: PathScope::default(),
            timeout: Duration::from_secs(1),
            copy_headers: Vec::new(),
            user_header: None,
        }
    }

    /// Where the auth service is reached.
    pub fn origin(&self) -> &OriginSpec {
        &self.origin
    }

    /// The path the subrequest asks for.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// How long the auth service has to answer.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Response headers to copy from the auth answer onto the request toward the backend.
    pub fn copy_headers(&self) -> &[String] {
        &self.copy_headers
    }

    /// The response header whose value names the authenticated user.
    pub fn user_header(&self) -> Option<&str> {
        self.user_header.as_deref()
    }

    /// Whether this policy covers the request path. See [`PathScope::covers_any`].
    pub fn covers_any(&self, target: &str, others: &[&str], scripts: &ScriptExtensions) -> bool {
        self.scope.covers_any(target, others, scripts)
    }

    /// [`ForwardAuth::covers_any`] with no alternate spellings from the front end.
    pub fn covers(&self, target: &str, scripts: &ScriptExtensions) -> bool {
        self.scope.covers(target, scripts)
    }
}
