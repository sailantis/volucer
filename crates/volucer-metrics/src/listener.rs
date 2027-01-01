//! The `volucer_listener_*`, `volucer_http3_*` and `volucer_websocket_*` metric sets.
//!
//! These describe what each listening socket did: connections accepted and refused, requests and
//! failures, TLS handshakes, HTTP/3 traffic and WebSocket switches. The counters already existed
//! for the shutdown report; this publishes the same atomics on every scrape.
//!
//! **The `listener` label is a closed set** (`http`, `https`, `http3`, `fastcgi`), chosen by the
//! server at startup. Nothing here is labelled from a request. A deployment only publishes the
//! families its listeners actually have: a plain HTTP listener has no TLS series, and a deployment
//! with no WebSocket routes has no `volucer_websocket_*` series.

use crate::{Kind, Registry};

/// The prefix for listener connection and request counts.
pub const PREFIX: &str = "volucer_listener_";
/// The prefix for HTTP/3 counters.
pub const HTTP3_PREFIX: &str = "volucer_http3_";
/// The prefix for WebSocket counters.
pub const WEBSOCKET_PREFIX: &str = "volucer_websocket_";

/// Register every metric in these sets.
pub fn describe(registry: &Registry) {
    registry.describe(
        &listener_name("connections"),
        Kind::Gauge,
        "Connections currently open on the listener",
    );
    registry.describe(
        &listener_name("requests_total"),
        Kind::Counter,
        "Requests served by the listener",
    );
    registry.describe(
        &listener_name("rejected_total"),
        Kind::Counter,
        "Connections refused by the listener's connection limit",
    );
    registry.describe(
        &listener_name("failed_total"),
        Kind::Counter,
        "Requests the listener could not answer",
    );
    registry.describe(
        &listener_name("tls_handshakes_total"),
        Kind::Counter,
        "Completed TLS handshakes",
    );
    registry.describe(
        &listener_name("tls_handshake_failures_total"),
        Kind::Counter,
        "Failed TLS handshakes",
    );
    registry.describe(
        &listener_name("tls_plaintext_total"),
        Kind::Counter,
        "Cleartext connections accepted on a TLS port",
    );
    registry.describe(
        &listener_name("proxy_protocol_failures_total"),
        Kind::Counter,
        "Connections closed for a missing, malformed or timed-out PROXY protocol header",
    );
    registry.describe(
        &http3_name("connections_total"),
        Kind::Counter,
        "QUIC connections established",
    );
    registry.describe(
        &http3_name("requests_total"),
        Kind::Counter,
        "Requests served over HTTP/3",
    );
    registry.describe(
        &http3_name("handshake_failures_total"),
        Kind::Counter,
        "Failed QUIC handshakes",
    );
    registry.describe(
        &http3_name("oversized_headers_total"),
        Kind::Counter,
        "HTTP/3 requests refused for a header section above max_field_section_size",
    );
    registry.describe(
        &websocket_name("open"),
        Kind::Gauge,
        "WebSocket connections currently open",
    );
    registry.describe(
        &websocket_name("upgrades_total"),
        Kind::Counter,
        "Protocol switches granted to WebSocket clients",
    );
    registry.describe(
        &websocket_name("upgrade_failures_total"),
        Kind::Counter,
        "Protocol switches that failed after the client was promised one",
    );
}

/// One listener's connection and request counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenerCounters {
    pub listener: String,
    /// Connections currently open — a gauge, not a running total.
    pub connections: u64,
    pub requests: u64,
    pub rejected: u64,
    pub failed: u64,
}

/// Publish one listener's connection and request counters.
///
/// Every series is written even at zero: a listener that is configured and has served nothing is
/// a state an operator wants to see, not one to hide behind an absent line.
pub fn publish_listener(registry: &Registry, counters: &ListenerCounters) {
    let listener = counters.listener.as_str();
    let labels = [("listener", listener)];
    registry.gauge_set(
        &listener_name("connections"),
        &labels,
        counters.connections as f64,
    );
    registry.counter_set(&listener_name("requests_total"), &labels, counters.requests);
    registry.counter_set(&listener_name("rejected_total"), &labels, counters.rejected);
    registry.counter_set(&listener_name("failed_total"), &labels, counters.failed);
}

/// One listener's TLS counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TlsCounters {
    pub handshakes: u64,
    pub handshake_failures: u64,
    pub plaintext: u64,
}

/// Publish a TLS listener's handshake counters. Called only for a listener configured with TLS.
pub fn publish_tls(registry: &Registry, listener: &str, counters: &TlsCounters) {
    let labels = [("listener", listener)];
    registry.counter_set(
        &listener_name("tls_handshakes_total"),
        &labels,
        counters.handshakes,
    );
    registry.counter_set(
        &listener_name("tls_handshake_failures_total"),
        &labels,
        counters.handshake_failures,
    );
    registry.counter_set(
        &listener_name("tls_plaintext_total"),
        &labels,
        counters.plaintext,
    );
}

/// Publish a listener's PROXY protocol failure count. Called only when PROXY protocol is enabled.
pub fn publish_proxy_protocol_failures(registry: &Registry, listener: &str, failures: u64) {
    registry.counter_set(
        &listener_name("proxy_protocol_failures_total"),
        &[("listener", listener)],
        failures,
    );
}

/// One listener's HTTP/3 counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct H3Counters {
    pub connections: u64,
    pub requests: u64,
    pub handshake_failures: u64,
    pub oversized_headers: u64,
}

/// Publish an HTTP/3 listener's QUIC and request counters.
pub fn publish_http3(registry: &Registry, listener: &str, counters: &H3Counters) {
    let labels = [("listener", listener)];
    registry.counter_set(
        &http3_name("connections_total"),
        &labels,
        counters.connections,
    );
    registry.counter_set(&http3_name("requests_total"), &labels, counters.requests);
    registry.counter_set(
        &http3_name("handshake_failures_total"),
        &labels,
        counters.handshake_failures,
    );
    registry.counter_set(
        &http3_name("oversized_headers_total"),
        &labels,
        counters.oversized_headers,
    );
}

/// One listener's WebSocket counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WebSocketCounters {
    /// Connections currently open — a gauge.
    pub open: u64,
    pub upgrades: u64,
    pub upgrade_failures: u64,
}

/// Publish a listener's WebSocket counters. Called only when WebSocket routes are configured.
pub fn publish_websocket(registry: &Registry, listener: &str, counters: &WebSocketCounters) {
    let labels = [("listener", listener)];
    registry.gauge_set(&websocket_name("open"), &labels, counters.open as f64);
    registry.counter_set(
        &websocket_name("upgrades_total"),
        &labels,
        counters.upgrades,
    );
    registry.counter_set(
        &websocket_name("upgrade_failures_total"),
        &labels,
        counters.upgrade_failures,
    );
}

fn listener_name(suffix: &str) -> String {
    format!("{PREFIX}{suffix}")
}

fn http3_name(suffix: &str) -> String {
    format!("{HTTP3_PREFIX}{suffix}")
}

fn websocket_name(suffix: &str) -> String {
    format!("{WEBSOCKET_PREFIX}{suffix}")
}
