//! The listener, TLS, HTTP/3 and WebSocket sets: closed `listener` labels and absolute totals.

use volucer_metrics::listener::{
    self, H3Counters, ListenerCounters, TlsCounters, WebSocketCounters,
};
use volucer_metrics::Registry;

fn registry_with_the_set() -> Registry {
    let registry = Registry::new();
    listener::describe(&registry);
    registry
}

#[test]
fn publishes_absolute_listener_totals_and_the_open_connection_gauge() {
    let registry = registry_with_the_set();
    let counters = ListenerCounters {
        listener: "http".to_string(),
        connections: 3,
        requests: 7,
        rejected: 1,
        failed: 2,
    };
    listener::publish_listener(&registry, &counters);
    listener::publish_listener(&registry, &counters);

    let rendered = registry.render();
    assert!(
        rendered.contains("volucer_listener_connections{listener=\"http\"} 3\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("volucer_listener_requests_total{listener=\"http\"} 7\n"),
        "publishing twice must not accumulate: {rendered}"
    );
    assert!(
        rendered.contains("volucer_listener_rejected_total{listener=\"http\"} 1\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("volucer_listener_failed_total{listener=\"http\"} 2\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("# TYPE volucer_listener_connections gauge\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("# TYPE volucer_listener_requests_total counter\n"),
        "{rendered}"
    );
}

#[test]
fn a_listener_without_tls_or_websockets_publishes_only_the_common_families() {
    let registry = registry_with_the_set();
    listener::publish_listener(
        &registry,
        &ListenerCounters {
            listener: "fastcgi".to_string(),
            connections: 0,
            requests: 0,
            rejected: 0,
            failed: 0,
        },
    );
    let rendered = registry.render();
    assert!(
        rendered.contains("volucer_listener_requests_total{listener=\"fastcgi\"} 0\n"),
        "a configured listener with no traffic is visible at zero: {rendered}"
    );
    assert!(!rendered.contains("volucer_listener_tls_"), "{rendered}");
    assert!(!rendered.contains("volucer_websocket_"), "{rendered}");
    assert!(!rendered.contains("volucer_http3_"), "{rendered}");
}

#[test]
fn tls_http3_websocket_and_proxy_families_publish_with_the_listener_label() {
    let registry = registry_with_the_set();
    listener::publish_tls(
        &registry,
        "https",
        &TlsCounters {
            handshakes: 5,
            handshake_failures: 1,
            plaintext: 2,
        },
    );
    listener::publish_proxy_protocol_failures(&registry, "https", 4);
    listener::publish_http3(
        &registry,
        "http3",
        &H3Counters {
            connections: 9,
            requests: 11,
            handshake_failures: 3,
            oversized_headers: 1,
        },
    );
    listener::publish_websocket(
        &registry,
        "https",
        &WebSocketCounters {
            open: 2,
            upgrades: 6,
            upgrade_failures: 1,
        },
    );

    let rendered = registry.render();
    for expected in [
        "volucer_listener_tls_handshakes_total{listener=\"https\"} 5\n",
        "volucer_listener_tls_handshake_failures_total{listener=\"https\"} 1\n",
        "volucer_listener_tls_plaintext_total{listener=\"https\"} 2\n",
        "volucer_listener_proxy_protocol_failures_total{listener=\"https\"} 4\n",
        "volucer_http3_connections_total{listener=\"http3\"} 9\n",
        "volucer_http3_requests_total{listener=\"http3\"} 11\n",
        "volucer_http3_handshake_failures_total{listener=\"http3\"} 3\n",
        "volucer_http3_oversized_headers_total{listener=\"http3\"} 1\n",
        "volucer_websocket_open{listener=\"https\"} 2\n",
        "volucer_websocket_upgrades_total{listener=\"https\"} 6\n",
        "volucer_websocket_upgrade_failures_total{listener=\"https\"} 1\n",
    ] {
        assert!(
            rendered.contains(expected),
            "missing {expected:?} in:\n{rendered}"
        );
    }
    assert!(
        rendered.contains("# TYPE volucer_websocket_open gauge\n"),
        "open WebSockets is a gauge, not a counter: {rendered}"
    );
    assert_eq!(registry.refused_series(), Vec::new());
}
