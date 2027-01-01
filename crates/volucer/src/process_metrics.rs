//! Handles a metrics scrape reads besides the dispatcher and the cache pools.
//!
//! The status listener is started before the request listeners, so readiness answers during boot.
//! Listeners therefore register themselves here as they come up, and a scrape publishes whatever is
//! registered at that moment — a scrape during boot simply shows fewer series.
//!
//! The atomics are owned by the listeners and read on the scrape, so publishing is a read of
//! process-lifetime totals rather than an increment: every series is written with `counter_set` /
//! `gauge_set`, and two scrapes without traffic report the same numbers.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use volucer_metrics::listener::{H3Counters, ListenerCounters, TlsCounters, WebSocketCounters};
use volucer_metrics::Registry;

/// One registered HTTP listener (HTTP, HTTPS or HTTP/3).
struct HttpListener {
    name: &'static str,
    stats: Arc<volucer_http::HttpStats>,
    /// It is configured for TLS, so its TLS counters are published even at zero.
    tls: bool,
    /// The deployment has WebSocket routes, so its WebSocket counters are published.
    websocket: bool,
    /// PROXY protocol is enabled, so its failure counter is published.
    proxy_protocol: bool,
    /// It serves HTTP/3, so the QUIC counters are published.
    http3: bool,
}

/// One registered FastCGI listener.
struct FastCgiListener {
    name: &'static str,
    stats: Arc<volucer_server::Stats>,
}

#[derive(Default)]
struct Handles {
    http: Vec<HttpListener>,
    fastcgi: Vec<FastCgiListener>,
    /// The job consumers, when this process runs any. Started after the status listener, so it
    /// registers late like the request listeners.
    consumers: Option<Arc<volucer_server::Consumers>>,
}

/// The listeners a scrape reports on, filled in as each one starts.
#[derive(Default)]
pub(crate) struct ProcessMetrics {
    handles: Mutex<Handles>,
}

impl ProcessMetrics {
    /// Register an HTTP or HTTPS listener that has just started.
    pub(crate) fn add_http_listener(
        &self,
        name: &'static str,
        stats: Arc<volucer_http::HttpStats>,
        tls: bool,
        websocket: bool,
        proxy_protocol: bool,
    ) {
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .http
            .push(HttpListener {
                name,
                stats,
                tls,
                websocket,
                proxy_protocol,
                http3: false,
            });
    }

    /// Register an HTTP/3 listener that has just started.
    #[cfg(feature = "http3")]
    pub(crate) fn add_http3_listener(
        &self,
        name: &'static str,
        stats: Arc<volucer_http::HttpStats>,
    ) {
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .http
            .push(HttpListener {
                name,
                stats,
                tls: false,
                websocket: false,
                proxy_protocol: false,
                http3: true,
            });
    }

    /// Register the FastCGI listener, when the deployment has one.
    pub(crate) fn add_fastcgi_listener(&self, stats: Arc<volucer_server::Stats>) {
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .fastcgi
            .push(FastCgiListener {
                name: "fastcgi",
                stats,
            });
    }

    /// Register the job consumers once they have started.
    pub(crate) fn add_consumers(&self, consumers: Arc<volucer_server::Consumers>) {
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .consumers = Some(consumers);
    }

    /// Publish every registered listener's counters on a scrape.
    pub(crate) fn publish(&self, registry: &Registry) {
        let handles = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for listener in &handles.http {
            let stats = &listener.stats;
            volucer_metrics::listener::publish_listener(
                registry,
                &ListenerCounters {
                    listener: listener.name.to_string(),
                    connections: stats.connections.load(Ordering::Relaxed) as u64,
                    requests: stats.requests.load(Ordering::Relaxed) as u64,
                    rejected: stats.rejected.load(Ordering::Relaxed) as u64,
                    failed: stats.failed.load(Ordering::Relaxed) as u64,
                },
            );
            if listener.tls {
                volucer_metrics::listener::publish_tls(
                    registry,
                    listener.name,
                    &TlsCounters {
                        handshakes: stats.handshakes.load(Ordering::Relaxed) as u64,
                        handshake_failures: stats.handshake_failures.load(Ordering::Relaxed) as u64,
                        plaintext: stats.plaintext_on_tls_port.load(Ordering::Relaxed) as u64,
                    },
                );
            }
            if listener.websocket {
                volucer_metrics::listener::publish_websocket(
                    registry,
                    listener.name,
                    &WebSocketCounters {
                        open: stats.websocket_open.load(Ordering::Relaxed) as u64,
                        upgrades: stats.websocket_upgrades.load(Ordering::Relaxed) as u64,
                        upgrade_failures: stats.websocket_upgrade_failures.load(Ordering::Relaxed)
                            as u64,
                    },
                );
            }
            if listener.proxy_protocol {
                volucer_metrics::listener::publish_proxy_protocol_failures(
                    registry,
                    listener.name,
                    stats.proxy_protocol_failures.load(Ordering::Relaxed) as u64,
                );
            }
            if listener.http3 {
                volucer_metrics::listener::publish_http3(
                    registry,
                    listener.name,
                    &H3Counters {
                        connections: stats.h3_connections.load(Ordering::Relaxed) as u64,
                        requests: stats.h3_requests.load(Ordering::Relaxed) as u64,
                        handshake_failures: stats.h3_handshake_failures.load(Ordering::Relaxed)
                            as u64,
                        oversized_headers: stats.h3_oversized_headers.load(Ordering::Relaxed)
                            as u64,
                    },
                );
            }
        }
        for listener in &handles.fastcgi {
            let stats = &listener.stats;
            volucer_metrics::listener::publish_listener(
                registry,
                &ListenerCounters {
                    listener: listener.name.to_string(),
                    connections: stats.connections.load(Ordering::Relaxed) as u64,
                    requests: stats.requests.load(Ordering::Relaxed) as u64,
                    rejected: stats.rejected.load(Ordering::Relaxed) as u64,
                    failed: stats.failed.load(Ordering::Relaxed) as u64,
                },
            );
        }
        if let Some(consumers) = &handles.consumers {
            let (acked, requeued, rejected) = consumers.counts();
            volucer_metrics::jobs::publish_processed(registry, acked, requeued, rejected);
        }
    }
}
