//! Forward-auth: the HTTP subrequest that asks an auth service about a request.
//!
//! `[server.forward_auth]` names an auth service and the paths it covers. For each covered request
//! this sends it `GET <path>?<original query>` and turns the answer into an admission decision —
//! nginx's `auth_request` and Caddy's `forward_auth` are the same shape. The policy (which paths,
//! where, how long) lives in [`volucer_core::forward_auth::ForwardAuth`]; the HTTP call lives here
//! because both front ends depend on this crate and `volucer-core` is the leaf neither an async
//! runtime nor an HTTP client is allowed into.
//!
//! Both front ends share the client type: the HTTP listener awaits [`ForwardAuthClient::check`],
//! and the FastCGI listener — whose connection threads are synchronous — bridges through
//! [`ForwardAuthClient::check_blocking`], which drives the same code on a one-thread runtime
//! created lazily the first time a FastCGI request needs it.

use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use hyper::body::{Body, Frame, SizeHint};
use hyper::header::{
    HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, COOKIE, HOST, RETRY_AFTER, WWW_AUTHENTICATE,
};
use hyper::{Method, StatusCode, Version};
use volucer_core::forward_auth::ForwardAuth;

/// How long an idle subrequest connection is kept in the pool.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// A body with no frames, for a `GET` subrequest.
#[derive(Debug, Clone, Copy, Default)]
pub struct EmptyBody;

impl Body for EmptyBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Poll::Ready(None)
    }

    fn is_end_stream(&self) -> bool {
        true
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(0)
    }
}

/// What the subrequest is told about the original request.
pub struct ForwardAuthContext<'a> {
    /// The original request's headers; only `Cookie` and `Authorization` are read.
    pub headers: &'a HeaderMap,
    /// The original method name.
    pub method: &'a str,
    /// The original path and query, as sent.
    pub target: &'a str,
    /// The original `Host` header value.
    pub host: Option<&'a str>,
    /// The resolved client address.
    pub peer: Option<std::net::IpAddr>,
    /// Whether the original connection was cleartext.
    pub cleartext: bool,
}

/// What the auth service decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardAuthDecision {
    /// Admitted: the headers to copy onto the request toward the backend, and the user when the
    /// policy names a `user_header` that the answer carried.
    Admitted {
        /// The authenticated user, from `user_header`.
        user: Option<String>,
        /// `copy_headers` values, in the names the policy wrote.
        copied: Vec<(String, HeaderValue)>,
    },
    /// `401` from the auth service, carrying its `WWW-Authenticate` when it sent one.
    Unauthorized {
        /// The `WWW-Authenticate` value, if any.
        challenge: Option<String>,
    },
    /// `403` from the auth service.
    Forbidden {
        /// The auth service's body, trimmed for an error page or log line.
        reason: String,
    },
    /// `429` from the auth service, with its `Retry-After` in seconds when it sent one.
    Limited {
        /// Seconds to wait, when the auth service stated a number.
        retry_after: Option<u64>,
    },
    /// The auth service answered something else, could not be reached, or timed out. Fail closed.
    Unavailable {
        /// Why the check could not be completed.
        reason: String,
    },
}

/// A pooled client for one forward-auth policy.
pub struct ForwardAuthClient {
    auth: Arc<ForwardAuth>,
    /// `None` when the client could not be built; `build_error` says why, and every check then
    /// fails closed instead of opening the site.
    client: Option<volucer_upstream::UpstreamClient<EmptyBody>>,
    build_error: Option<String>,
}

impl std::fmt::Debug for ForwardAuthClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForwardAuthClient")
            .field("path", &self.auth.path())
            .field("built", &self.client.is_some())
            .finish()
    }
}

impl ForwardAuthClient {
    /// Build a client for one policy.
    #[must_use]
    pub fn new(auth: Arc<ForwardAuth>) -> Self {
        let (client, build_error) = match volucer_upstream::Origin::from_spec(auth.origin()) {
            Ok(origin) => match volucer_upstream::UpstreamClient::new(origin, Some(IDLE_TIMEOUT)) {
                Ok(client) => (Some(client), None),
                Err(err) => (None, Some(err.to_string())),
            },
            Err(err) => (None, Some(err.to_string())),
        };
        ForwardAuthClient {
            auth,
            client,
            build_error,
        }
    }

    /// The policy this client serves.
    #[must_use]
    pub fn policy(&self) -> &Arc<ForwardAuth> {
        &self.auth
    }

    /// Ask the auth service about one request.
    pub async fn check(&self, context: &ForwardAuthContext<'_>) -> ForwardAuthDecision {
        let Some(client) = &self.client else {
            return ForwardAuthDecision::Unavailable {
                reason: self
                    .build_error
                    .clone()
                    .unwrap_or_else(|| "the forward-auth client could not be built".to_string()),
            };
        };

        // The subrequest's own header map, built fresh: only the two credential headers travel
        // from the client's request, and every `X-*` header is this server's statement about it.
        // A fresh map is also why body and hop-by-hop headers (`Content-Length`,
        // `Transfer-Encoding`, `Expect`, `Connection`, …) cannot leak into a GET.
        let mut headers = HeaderMap::new();
        for name in [COOKIE, AUTHORIZATION] {
            if let Some(value) = context.headers.get(&name) {
                headers.insert(name, value.clone());
            }
        }
        if let Some(host) = context.host {
            if let Ok(value) = HeaderValue::from_str(host) {
                headers.insert(HOST, value.clone());
                headers.insert(HeaderName::from_static("x-forwarded-host"), value);
            }
        }
        if let Some(peer) = context.peer {
            if let Ok(value) = HeaderValue::from_str(&peer.to_string()) {
                headers.insert(HeaderName::from_static("x-forwarded-for"), value);
            }
        }
        headers.insert(
            HeaderName::from_static("x-forwarded-proto"),
            HeaderValue::from_static(if context.cleartext { "http" } else { "https" }),
        );
        if let Ok(value) = HeaderValue::from_str(context.method) {
            headers.insert(HeaderName::from_static("x-original-method"), value);
        }
        if let Ok(value) = HeaderValue::from_str(context.target) {
            headers.insert(HeaderName::from_static("x-original-uri"), value);
        }

        // The original query rides on the configured path, so an auth service can use it without
        // a second header. A configured path has no query of its own (validation refuses one).
        let target = match context.target.split_once('?').map(|(_, query)| query) {
            Some(query) if !query.is_empty() => format!("{}?{query}", self.auth.path()),
            _ => self.auth.path().to_string(),
        };
        let uri = match target.parse::<hyper::Uri>() {
            Ok(uri) => uri,
            Err(err) => {
                return ForwardAuthDecision::Unavailable {
                    reason: format!("the forward-auth path is not a URI: {err}"),
                };
            }
        };
        let request = volucer_upstream::UpstreamRequest {
            method: Method::GET,
            uri,
            version: Version::HTTP_11,
            headers,
            body: EmptyBody,
            extensions: hyper::http::Extensions::new(),
        };

        let answer = match tokio::time::timeout(self.auth.timeout(), client.request(request)).await
        {
            Ok(Ok(answer)) => answer,
            Ok(Err(err)) => {
                return ForwardAuthDecision::Unavailable {
                    reason: err.to_string(),
                };
            }
            Err(_) => {
                return ForwardAuthDecision::Unavailable {
                    reason: format!(
                        "the auth service did not answer within {}ms",
                        self.auth.timeout().as_millis()
                    ),
                };
            }
        };

        let volucer_upstream::UpstreamResponse {
            status,
            headers,
            body,
            ..
        } = answer;
        // Drain the body for every status (bounded by the same deadline), so hyper can return the
        // connection to the pool instead of closing it after each subrequest. Only a 403's body is
        // kept as its reason.
        let bytes = match tokio::time::timeout(self.auth.timeout(), volucer_upstream::collect(body))
            .await
        {
            Ok(Ok(bytes)) => bytes,
            _ => Bytes::new(),
        };
        let body = if status == StatusCode::FORBIDDEN {
            String::from_utf8_lossy(&bytes)
                .trim()
                .chars()
                .take(200)
                .collect()
        } else {
            String::new()
        };

        if status.is_success() {
            let mut copied = Vec::new();
            for name in self.auth.copy_headers() {
                let Ok(header) = HeaderName::from_bytes(name.as_bytes()) else {
                    continue;
                };
                if let Some(value) = headers.get(&header) {
                    copied.push((name.clone(), value.clone()));
                }
            }
            let user = match self.auth.user_header() {
                Some(name) => match headers.get(name) {
                    Some(value) => match value.to_str() {
                        Ok(text) => Some(text.to_string()),
                        Err(_) => {
                            return ForwardAuthDecision::Unavailable {
                                reason: format!(
                                    "the auth service's {name} header is not a text value"
                                ),
                            };
                        }
                    },
                    None => None,
                },
                None => None,
            };
            return ForwardAuthDecision::Admitted { user, copied };
        }

        match status {
            StatusCode::UNAUTHORIZED => ForwardAuthDecision::Unauthorized {
                challenge: headers
                    .get(WWW_AUTHENTICATE)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string),
            },
            StatusCode::FORBIDDEN => ForwardAuthDecision::Forbidden { reason: body },
            StatusCode::TOO_MANY_REQUESTS => ForwardAuthDecision::Limited {
                retry_after: headers
                    .get(RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|text| text.trim().parse::<u64>().ok()),
            },
            other => ForwardAuthDecision::Unavailable {
                reason: format!("the auth service answered {other}"),
            },
        }
    }

    /// [`ForwardAuthClient::check`] for a synchronous caller: the FastCGI front end's connection
    /// threads are blocking, so the exchange is driven on a small runtime created the first time a
    /// FastCGI request needs one. A process with no `forward_auth` starts no such runtime.
    pub fn check_blocking(&self, context: &ForwardAuthContext<'_>) -> ForwardAuthDecision {
        blocking_runtime().block_on(self.check(context))
    }
}

/// The runtime a blocking forward-auth check is driven on.
fn blocking_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("volucer-forward-auth")
            .enable_all()
            .build()
            .expect("a tokio runtime for blocking forward-auth checks")
    })
}

/// One client per forward-auth policy, shared by every request a front end serves.
///
/// Keyed by the policy's `Arc` identity rather than by its fields: a new configuration generation
/// builds a new policy value, and an entry whose policy no site holds any more is pruned when the
/// next client is added, so a reload cannot grow the table without bound.
#[derive(Default)]
pub struct ForwardAuthPool {
    clients: Mutex<Vec<(Arc<ForwardAuth>, Arc<ForwardAuthClient>)>>,
}

impl std::fmt::Debug for ForwardAuthPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let clients = self
            .clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f.debug_struct("ForwardAuthPool")
            .field("clients", &clients.len())
            .finish()
    }
}

impl ForwardAuthPool {
    /// An empty pool; clients are built on first use.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The client for `auth`, building it the first time this policy is seen.
    #[must_use]
    pub fn client_for(&self, auth: &Arc<ForwardAuth>) -> Arc<ForwardAuthClient> {
        let mut clients = self
            .clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((_, client)) = clients.iter().find(|(key, _)| Arc::ptr_eq(key, auth)) {
            return Arc::clone(client);
        }
        // Prune policies only this pool still holds: their generation has retired and no request
        // can reach them again. Two references remain for such a policy — the key in this table and
        // the client's own — so a policy any site still names has at least a third.
        clients.retain(|(key, _)| Arc::strong_count(key) > 2);
        let client = Arc::new(ForwardAuthClient::new(Arc::clone(auth)));
        clients.push((Arc::clone(auth), Arc::clone(&client)));
        client
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use volucer_core::config::OriginSpec;
    use volucer_core::pathscope::PathScope;

    fn policy(path: &str) -> Arc<ForwardAuth> {
        Arc::new(ForwardAuth::new(
            OriginSpec::parse("http://127.0.0.1:1", None).expect("a valid origin"),
            path.to_string(),
            PathScope::default(),
            Duration::from_secs(1),
            Vec::new(),
            None,
        ))
    }

    #[test]
    fn a_retired_policy_is_pruned_and_a_live_one_is_reused() {
        let pool = ForwardAuthPool::new();
        let live = policy("/live");
        let retired = policy("/retired");
        let first = pool.client_for(&retired);
        assert!(
            Arc::ptr_eq(&first, &pool.client_for(&retired)),
            "one policy keeps one client"
        );
        drop(first);
        drop(retired);
        let client = pool.client_for(&live);
        assert!(Arc::ptr_eq(&client, &pool.client_for(&live)));
        let clients = pool
            .clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(
            clients.len(),
            1,
            "the retired generation's client is pruned"
        );
        assert!(Arc::ptr_eq(&clients[0].0, &live));
    }

    #[tokio::test]
    async fn admitted_answers_drain_the_body_so_the_auth_connection_is_reused() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("auth stub binds");
        let address = listener.local_addr().expect("address");
        let accepts = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&accepts);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                counted.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while stream.read(&mut byte).unwrap_or(0) == 1 {
                        head.push(byte[0]);
                        if head.ends_with(b"\r\n\r\n") {
                            head.clear();
                            let answer = b"HTTP/1.1 200 OK\r\nX-Auth-User: bob\r\nContent-Length: 2\r\n\r\nok";
                            if stream.write_all(answer).is_err() || stream.flush().is_err() {
                                break;
                            }
                        }
                    }
                });
            }
        });

        let policy = Arc::new(ForwardAuth::new(
            OriginSpec::parse(&format!("http://{address}"), None).expect("origin"),
            "/verify".to_string(),
            PathScope::default(),
            Duration::from_secs(2),
            Vec::new(),
            Some("X-Auth-User".to_string()),
        ));
        let client = ForwardAuthClient::new(policy);
        let headers = HeaderMap::new();
        let context = ForwardAuthContext {
            headers: &headers,
            method: "GET",
            target: "/admin",
            host: Some("example.test"),
            peer: None,
            cleartext: true,
        };
        for _ in 0..2 {
            match client.check(&context).await {
                ForwardAuthDecision::Admitted { user, .. } => {
                    assert_eq!(user.as_deref(), Some("bob"))
                }
                other => panic!("expected admitted, got {other:?}"),
            }
        }
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "the second subrequest reuses the pooled connection after the body was drained"
        );
    }
}
