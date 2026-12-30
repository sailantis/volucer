//! The cache-control subcommands: `cache purge`, `cache ban` and `cache clear`.
//!
//! **Clients of the `[status]` routes, not a second implementation of them.** The routes are where the pools are, so a
//! CLI that reimplemented an invalidation would either have to open a second process's memory or send a signal nobody
//! listens for. The consequence is worth stating because it is a real deployment requirement: the server must have
//! granted `cache.purge` / `cache.ban` in `[status] allow`, and a server that did not answers 404 — which is the same
//! answer an ungranted worker route gives, and the reason the exit status distinguishes it.
//!
//! # Why these are conveniences rather than an interface
//!
//! `curl -XPOST /cache/purge` is the contract and it stays the contract. These exist so a deploy script does not need
//! `curl`, a JSON encoder and an address computed from a TOML file — which is the same reason `workers restart` exists
//! beside `POST /workers/restart`.

use crate::commands::workers::{round_trip, status_base, ProbeAuth};
use crate::*;

/// Which cache route a subcommand drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CacheOperation {
    /// Invalidate one URL, every variant of it.
    Purge,
    /// Invalidate by tag or by path prefix.
    Ban,
    /// Empty every pool.
    Clear,
    /// Report the aggregate state without changing anything.
    Show,
}

/// What `volucer cache` can be asked to do.
#[derive(Subcommand, Debug)]
pub(crate) enum CacheAction {
    /// Invalidate one URL, every variant of it.
    Purge {
        /// The URL to invalidate. An absolute URL or a bare path; a selector that omits the scheme or the host
        /// matches any, which is what makes purging from a shell work without knowing which name a visitor used.
        url: String,
        /// Mark the entry stale instead of removing it: the next request is answered from the copy while one request
        /// refreshes it. Use it when a thundering herd at the origin is worse than serving one stale page.
        #[arg(long)]
        soft: bool,
    },

    /// Invalidate every entry carrying a tag, or whose path starts with a prefix.
    Ban {
        /// The cache tag to invalidate, e.g. `product:7`. Requires `[server.cache.purge] enable_tags`.
        #[arg(long, conflicts_with = "prefix")]
        tag: Option<String>,
        /// A literal path prefix, e.g. `/products/`. Not a pattern: an operator writes what they see in a log.
        #[arg(long)]
        prefix: Option<String>,
    },

    /// Empty every pool. Cannot be undone, so it requires `--yes`.
    Clear {
        /// Confirm the clear. An accidental one turns a warm cache into a thundering herd at the origin.
        #[arg(long)]
        yes: bool,
    },

    /// Report each pool's occupancy and invalidation generation, without changing anything.
    Show,
}

/// What `volucer cache` was asked to do.
pub(crate) struct CacheRequest {
    pub(crate) operation: CacheOperation,
    /// The URL for a purge, or the value for a ban.
    pub(crate) value: Option<String>,
    /// `tag` or `url-prefix`, for a ban.
    pub(crate) kind: Option<String>,
    /// Mark stale rather than remove, for a purge.
    pub(crate) soft: bool,
    /// Skip the confirmation a clear requires.
    pub(crate) yes: bool,
    pub(crate) url: Option<String>,
    pub(crate) config: Option<PathBuf>,
    pub(crate) json: bool,
    pub(crate) timeout: u64,
    pub(crate) auth: ProbeAuth,
}

/// Run one cache command against a listening server.
///
/// **The exit status is the interface**, as it is for `workers restart`: `0` for an invalidation that happened, `1` for
/// one the server refused or that could not be delivered. A script that loops on it therefore retries a network failure
/// and stops on a `404` naming a grant the deployment never made — which are different problems with different fixes.
pub(crate) fn cache(request: CacheRequest) -> Result<(), HealthError> {
    // A clear is the one operation that cannot be undone, so the confirmation has to be given explicitly. `--yes` is
    // the flag rather than an interactive prompt: this runs in a deploy script, where a prompt would hang.
    if request.operation == CacheOperation::Clear && !request.yes {
        return Err(HealthError::Selector {
            reason: "a clear empties every pool and cannot be undone; pass --yes to confirm"
                .to_string(),
        });
    }

    let endpoint = status_base(request.url.as_deref(), request.config.as_deref())?;
    // **`status_base` answers a URL**, so the path is appended rather than the base rewritten. It used to be treated
    // as a bare authority here, which produced `http:///a/cache/purge` — a request line with the purge target where
    // the host belonged.
    let (path, method, body) = plan(&request)?;
    let target = format!("{}{path}", endpoint.base.trim_end_matches('/'));
    let (_, status, text) = round_trip(
        &target,
        method,
        body.as_deref(),
        request.timeout,
        &request.auth,
        endpoint.ca.as_deref(),
    )?;
    if request.json {
        println!("{}", text.trim());
    } else {
        print!("{}", human(&request, status, &text));
    }
    match status {
        200 => Ok(()),
        // **404 is the one an operator will meet most**, and it is nearly always a missing grant rather than a bug —
        // so the exit is a failure and the message names the fix.
        404 => Err(HealthError::Selector {
            reason: format!(
                "the server does not serve {path}: add the matching cache.* method to [status] allow, and make sure \
                 [server.cache] is enabled"
            ),
        }),
        // **405 means the path exists and the method does not**, which is a different mistake from a missing route and
        // worth a different message: a `GET` on a purge is a caller that used the wrong subcommand.
        405 => Err(HealthError::Selector {
            reason: format!("the server refused {method} on {path}"),
        }),
        other => Err(HealthError::Refused {
            status: other,
            body: text.trim().to_string(),
        }),
    }
}

/// The path, method and body one operation sends.
fn plan(
    request: &CacheRequest,
) -> Result<(&'static str, &'static str, Option<String>), HealthError> {
    match request.operation {
        CacheOperation::Show => Ok(("/cache", "GET", None)),
        CacheOperation::Clear => Ok((
            "/cache/clear",
            "POST",
            Some(r#"{"confirm":true}"#.to_string()),
        )),
        CacheOperation::Purge => {
            let Some(url) = request.value.as_deref() else {
                return Err(HealthError::Selector {
                    reason: "a purge names the URL to invalidate: volucer cache purge <url>"
                        .to_string(),
                });
            };
            // The JSON is assembled here rather than by a caller, and the URL is escaped for the same reason any
            // value is: a query string may legitimately contain a quote, and a body that failed to parse would be
            // reported as a malformed request rather than as the purge the operator meant.
            let body = match request.soft {
                true => serde_json::json!({ "url": url, "mode": "soft" }),
                false => serde_json::json!({ "url": url }),
            };
            Ok(("/cache/purge", "POST", Some(body.to_string())))
        }
        CacheOperation::Ban => {
            let Some(value) = request.value.as_deref() else {
                return Err(HealthError::Selector {
                    reason: "a ban names what to invalidate: volucer cache ban --tag product:7"
                        .to_string(),
                });
            };
            let kind = request.kind.as_deref().unwrap_or("tag");
            let body = serde_json::json!({ "kind": kind, "value": value });
            Ok(("/cache/ban", "POST", Some(body.to_string())))
        }
    }
}

/// What a person reads, as opposed to what a script parses.
fn human(request: &CacheRequest, status: u16, body: &str) -> String {
    if request.operation == CacheOperation::Show {
        // The route answers a document; a caller who asked for a summary wants the pools, not the braces. A failed
        // parse is printed verbatim rather than swallowed, because a `GET /cache` that answered something else is
        // exactly what an operator is looking for.
        if let Ok(document) = serde_json::from_str::<serde_json::Value>(body) {
            if let Some(pools) = document.get("pools").and_then(|p| p.as_array()) {
                let mut out = String::new();
                for pool in pools {
                    let name = pool.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                    let entries = pool.get("entries").and_then(|v| v.as_u64()).unwrap_or(0);
                    let bytes = pool.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                    let max = pool.get("max_bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                    let generation = pool
                        .get("invalidation")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let refused = pool
                        .get("refused_invalidated")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    out.push_str(&format!(
                        "{name}: {entries} entries, {} of {}, generation {generation}, \
                         {refused} fill(s) refused since an invalidation\n",
                        crate::commands::check::human_bytes(bytes),
                        crate::commands::check::human_bytes(max),
                    ));
                }
                return out;
            }
        }
        return format!("{body}\n");
    }
    let matched = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|d| d.get("matched").and_then(|v| v.as_u64()));
    match matched {
        Some(count) => format!(
            "{count} entr{} matched\n",
            if count == 1 { "y" } else { "ies" }
        ),
        None => format!("HTTP {status}: {}\n", body.trim()),
    }
}
