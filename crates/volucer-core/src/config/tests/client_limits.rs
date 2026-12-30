//! `[server]`'s client-facing timeouts and the per-IP connection limit.
//!
//! The keys decide when a client that has stopped talking or stopped reading is disconnected, and
//! whether one address may hold every connection slot. Each has a default that keeps the previous
//! behaviour, and each zero spelling is either refused (a zero timeout would cut off healthy
//! clients) or documented as "off" (`http2_keepalive_interval`, `max_connections_per_ip`).

use super::*;
use std::time::Duration;

fn with(extra: &str) -> Config {
    Config::from_toml(&format!("[server]\nhttp = \"127.0.0.1:8080\"\n{extra}\n"))
        .expect("the fixture parses")
}

#[test]
fn the_client_timeouts_default_to_the_previous_hard_coded_values() {
    let config = with("");
    config.validate().expect("defaults validate");

    assert_eq!(config.server.header_read_timeout(), Duration::from_secs(15));
    assert_eq!(
        config.server.http2_keepalive_interval(),
        Duration::from_secs(60)
    );
    assert_eq!(
        config.server.http2_keepalive_timeout(),
        Duration::from_secs(20)
    );
    assert_eq!(config.server.body_read_timeout(), Duration::from_secs(30));
    assert_eq!(config.server.send_timeout(), Duration::from_secs(30));
    assert_eq!(
        config.server.max_connections_per_ip(),
        0,
        "the per-IP limit is opt-in"
    );
}

#[test]
fn every_timeout_and_the_per_ip_limit_are_configurable() {
    let config = with(
        r#"
header_read_timeout = "5s"
http2_keepalive_interval = "90s"
http2_keepalive_timeout = "10s"
body_read_timeout = "45s"
send_timeout = "12s"
max_connections_per_ip = 16
"#,
    );
    config.validate().expect("valid");

    assert_eq!(config.server.header_read_timeout(), Duration::from_secs(5));
    assert_eq!(
        config.server.http2_keepalive_interval(),
        Duration::from_secs(90)
    );
    assert_eq!(
        config.server.http2_keepalive_timeout(),
        Duration::from_secs(10)
    );
    assert_eq!(config.server.body_read_timeout(), Duration::from_secs(45));
    assert_eq!(config.server.send_timeout(), Duration::from_secs(12));
    assert_eq!(config.server.max_connections_per_ip(), 16);
}

#[test]
fn zero_disables_http2_keepalive_pings_and_the_per_ip_limit() {
    let config = with(
        r#"
http2_keepalive_interval = "0s"
max_connections_per_ip = 0
"#,
    );
    config.validate().expect("both zeros are documented as off");
    assert_eq!(config.server.http2_keepalive_interval(), Duration::ZERO);
    assert_eq!(config.server.max_connections_per_ip(), 0);
}

#[test]
fn the_zero_timeouts_are_refused_by_name() {
    for key in [
        "header_read_timeout",
        "http2_keepalive_timeout",
        "body_read_timeout",
        "send_timeout",
    ] {
        let config = with(&format!("{key} = \"0s\"\n"));
        let err = config
            .validate()
            .expect_err("a zero timeout must be refused");
        let message = err.to_string();
        assert!(
            message.contains(&format!("server.{key}")),
            "the refusal must name the key that was written: {message}"
        );
    }
}
