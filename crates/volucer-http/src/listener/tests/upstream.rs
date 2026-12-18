use super::*;

/// The outbound version must be one `hyper-util`'s client can send, whatever arrived.
///
/// This is the bug this helper was extracted for: an HTTP/3 request forwarded with its own
/// version was refused by the pooled client with `UserUnsupportedVersion` *before* a connection
/// was dialled, so every HTTP/3 request to an `upstream` backend answered `502` and blamed an
/// origin that had never been contacted. The assertion is a property of the whole function
/// rather than one case at a time, because a future transport is exactly what would arrive with
/// a version nobody thought about.
#[test]
fn the_version_sent_to_an_origin_is_always_one_the_client_can_send() {
    for inbound in [
        hyper::Version::HTTP_10,
        hyper::Version::HTTP_11,
        hyper::Version::HTTP_2,
        hyper::Version::HTTP_3,
    ] {
        let outbound = upstream_version(inbound);
        assert!(
            matches!(
                outbound,
                hyper::Version::HTTP_10 | hyper::Version::HTTP_11 | hyper::Version::HTTP_2
            ),
            "{inbound:?} produced {outbound:?}, which `hyper-util`'s client refuses before \
                 dialling — the request would fail as an unreachable origin"
        );
    }
}

/// The rule itself: a sendable version passes through, anything else is HTTP/1.1.
///
/// Stated separately from the property test above so a rewrite cannot lose the half that says
/// which version is *chosen* — that HTTP/2 does not become HTTP/2, and that HTTP/1.0 is not
/// silently rounded up to 1.1.
#[test]
fn a_sendable_version_is_carried_through_and_anything_else_becomes_http_1_1() {
    // HTTP/1.x is already sendable, and rewriting it would change what the request means:
    // `HTTP/1.0` asks the origin for connection-close semantics.
    assert_eq!(
        upstream_version(hyper::Version::HTTP_10),
        hyper::Version::HTTP_10
    );
    assert_eq!(
        upstream_version(hyper::Version::HTTP_11),
        hyper::Version::HTTP_11
    );
    // HTTP/2 and HTTP/3 become HTTP/1.1. The outbound hop's protocol is the connector's
    // decision — `protocol = "h2c"` or ALPN — and `hyper-util` sends an HTTP/2 request over an
    // h2c connection regardless of this value.
    assert_eq!(
        upstream_version(hyper::Version::HTTP_2),
        hyper::Version::HTTP_11
    );
    assert_eq!(
        upstream_version(hyper::Version::HTTP_3),
        hyper::Version::HTTP_11
    );
}
