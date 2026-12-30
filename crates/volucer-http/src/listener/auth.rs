use std::sync::OnceLock;

use tokio::sync::Semaphore;
use volucer_core::{AuthStep, BasicAuth, KeyMode};

use super::*;

/// The user an authenticator admitted, carried in the request's extensions to the CGI environment
/// and the WebSocket events.
#[derive(Clone)]
pub(super) struct RemoteUser {
    pub(super) user: String,
    /// `AUTH_TYPE`: `"Basic"` for `[basic_auth]`, `"Forward"` for `[forward_auth]`.
    pub(super) auth_type: &'static str,
}

/// What the access rules made of one request, for the parts of `handle_over` that come after it.
#[derive(Default)]
pub(super) struct Admission {
    /// The path is not open to everybody, so no shared cache may keep the answer.
    pub(super) restricted: bool,
    /// Who got in, for the access log.
    pub(super) user: Option<String>,
}

/// Ask one `[basic_auth]` table whether this request may proceed, returning the user when it may.
///
/// The hash is computed on the blocking pool. The permit taken first keeps a burst of guesses from
/// parking a blocking thread each, which would starve the CGI requests that share that pool.
pub(super) async fn authenticate(
    auth: &Arc<BasicAuth>,
    headers: &hyper::HeaderMap,
    resolved_peer: Option<std::net::IpAddr>,
) -> Result<String> {
    let header = headers
        .get(hyper::header::AUTHORIZATION)
        .map(HeaderValue::as_bytes);
    let user = match auth.begin(header, resolved_peer, Instant::now()) {
        AuthStep::Allowed(user) => Some(user),
        AuthStep::Challenge => None,
        AuthStep::Limited(retry_after) => {
            if volucer_upstream::is_grpc(headers) {
                return Err(HttpError::Grpc {
                    status: volucer_upstream::GrpcStatus::ResourceExhausted,
                    reason: "too many password attempts".to_string(),
                });
            }
            return Err(HttpError::RateLimited {
                key: KeyMode::Ip,
                retry_after,
            });
        }
        AuthStep::Verify(attempt) => {
            static SLOTS: OnceLock<Semaphore> = OnceLock::new();
            let _permit = SLOTS
                .get_or_init(|| Semaphore::new(volucer_core::basic_auth::hashing_slots()))
                .acquire()
                .await
                .expect("the semaphore is never closed");
            // A verification that panicked admits nobody.
            tokio::task::spawn_blocking(move || attempt.verify())
                .await
                .ok()
                .flatten()
        }
    };

    user.ok_or_else(|| {
        if volucer_upstream::is_grpc(headers) {
            HttpError::Grpc {
                status: volucer_upstream::GrpcStatus::Unauthenticated,
                reason: "authentication required".to_string(),
            }
        } else {
            HttpError::Unauthorized {
                challenge: auth.challenge(),
            }
        }
    })
}

/// Ask the site's `[forward_auth]` service about a request, admitting it or returning the refusal.
///
/// Returns the authenticated user (from `user_header`, when the service sent it) and the response
/// headers to copy onto the request toward the backend. The policy has already said this path is
/// covered; the caller marks the request restricted.
pub(super) async fn forward_authenticate(
    front_end: &FrontEnd,
    auth: &Arc<volucer_core::forward_auth::ForwardAuth>,
    parts: &hyper::http::request::Parts,
    host: Option<&str>,
    resolved_peer: Option<std::net::IpAddr>,
    cleartext: bool,
) -> Result<(Option<String>, Vec<(String, HeaderValue)>)> {
    let client = front_end.forward_auth.client_for(auth);
    let target = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or(parts.uri.path());
    let decision = client
        .check(&volucer_server::ForwardAuthContext {
            headers: &parts.headers,
            method: parts.method.as_str(),
            target,
            host,
            peer: resolved_peer,
            cleartext,
        })
        .await;
    match decision {
        volucer_server::ForwardAuthDecision::Admitted { user, copied } => Ok((user, copied)),
        volucer_server::ForwardAuthDecision::Unauthorized { challenge } => Err(answer_refusal(
            &parts.headers,
            HttpError::Unauthorized {
                challenge: challenge.unwrap_or_default(),
            },
            volucer_upstream::GrpcStatus::Unauthenticated,
            "authentication required",
        )),
        volucer_server::ForwardAuthDecision::Forbidden { reason } => {
            let reason = if reason.is_empty() {
                "forbidden by the auth service".to_string()
            } else {
                reason
            };
            Err(answer_refusal(
                &parts.headers,
                HttpError::Forbidden(reason.clone()),
                volucer_upstream::GrpcStatus::PermissionDenied,
                &reason,
            ))
        }
        volucer_server::ForwardAuthDecision::Limited { retry_after } => {
            let retry_after = std::time::Duration::from_secs(retry_after.unwrap_or(0));
            Err(answer_refusal(
                &parts.headers,
                HttpError::RateLimited {
                    key: KeyMode::Ip,
                    retry_after,
                },
                volucer_upstream::GrpcStatus::ResourceExhausted,
                "the auth service rate-limited this request",
            ))
        }
        volucer_server::ForwardAuthDecision::Unavailable { reason } => {
            let reason = format!("forward auth: {reason}");
            Err(answer_refusal(
                &parts.headers,
                HttpError::BadGateway(reason.clone()),
                volucer_upstream::GrpcStatus::Unavailable,
                &reason,
            ))
        }
    }
}

/// A refusal on the protocol the request spoke: a gRPC client cannot read an HTTP status.
fn answer_refusal(
    headers: &hyper::HeaderMap,
    http: HttpError,
    status: volucer_upstream::GrpcStatus,
    reason: &str,
) -> HttpError {
    if volucer_upstream::is_grpc(headers) {
        HttpError::Grpc {
            status,
            reason: reason.to_string(),
        }
    } else {
        http
    }
}

/// Keep the answer to a restricted path out of shared caches, whatever the producer said.
///
/// A static file is `public, max-age=3600` by default, which would invite a CDN to hand a protected
/// file to anybody.
pub(super) fn keep_private(headers: &mut hyper::HeaderMap) {
    let value = volucer_core::access::private_cache_control(
        headers
            .get_all(hyper::header::CACHE_CONTROL)
            .iter()
            .filter_map(|value| value.to_str().ok()),
    );
    if let Ok(value) = HeaderValue::from_str(&value) {
        headers.insert(hyper::header::CACHE_CONTROL, value);
    }
    for name in volucer_core::access::SHARED_CACHE_HEADERS {
        headers.remove(*name);
    }
}
