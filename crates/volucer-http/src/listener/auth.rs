use std::sync::OnceLock;

use tokio::sync::Semaphore;
use volucer_core::{AuthStep, BasicAuth, KeyMode};

use super::*;

/// The user `[basic_auth]` admitted, carried in the request's extensions to the CGI environment and
/// the WebSocket events.
#[derive(Clone)]
pub(super) struct RemoteUser(pub(super) String);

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
