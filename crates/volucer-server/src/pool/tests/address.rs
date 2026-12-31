use super::*;
use crate::pool::address::{port_is_free, slot_address_of, slot_index_of, SlotAddress};
use std::net::TcpListener;
use std::path::PathBuf;
use volucer_core::config::SpawnDriver;
use volucer_fcgi::Endpoint;

#[test]
fn a_slot_address_knows_how_to_bind_and_how_to_connect() {
    let port = SlotAddress::Port(19_001);
    assert_eq!(
        port.bind_argument("127.0.0.1", SpawnDriver::PhpCgi),
        "127.0.0.1:19001"
    );
    assert_eq!(
        port.bind_argument("127.0.0.1", SpawnDriver::Command),
        "127.0.0.1:19001",
        "a TCP address is spelled the same way for both drivers"
    );
    assert_eq!(
        port.endpoint("127.0.0.1", "test")
            .expect("a port is always an endpoint"),
        Endpoint::Tcp("127.0.0.1:19001".to_string())
    );

    let socket = SlotAddress::Socket(PathBuf::from("/run/volucer/cgi.0.sock"));
    assert_eq!(
        socket.bind_argument("127.0.0.1", SpawnDriver::PhpCgi),
        "/run/volucer/cgi.0.sock",
        "php-cgi takes a bare path for a unix socket, not the `unix:` prefix"
    );
    assert_eq!(
        socket.bind_argument("127.0.0.1", SpawnDriver::Command),
        "unix:/run/volucer/cgi.0.sock",
        "a configured command is handed the `unix:` form, the same spelling \
             VOLUCER_FCGI_ADDRESS carries"
    );
}

/// Where unix sockets exist they resolve to a `Unix` endpoint; where they do
/// not, the same input is an error rather than a silent fallback to TCP.
#[cfg(unix)]
#[test]
fn a_unix_slot_address_resolves_to_a_unix_endpoint() {
    let socket = SlotAddress::Socket(PathBuf::from("/run/volucer/cgi.0.sock"));
    assert_eq!(
        socket
            .endpoint("127.0.0.1", "test")
            .expect("unix sockets exist here"),
        Endpoint::Unix("/run/volucer/cgi.0.sock".to_string())
    );
}

#[cfg(not(unix))]
#[test]
fn a_unix_slot_address_is_refused_where_the_platform_has_none() {
    let socket = SlotAddress::Socket(PathBuf::from("/run/volucer/cgi.0.sock"));
    let err = socket
        .endpoint("127.0.0.1", "test")
        .expect_err("a unix socket cannot be reached here");
    assert!(err.to_string().contains("cannot be a unix socket"), "{err}");
}

/// A Windows pipe slot hands `php-cgi` the bare pipe name and connects to it.
#[cfg(windows)]
#[test]
fn a_pipe_slot_address_binds_and_connects_by_name() {
    let pipe = SlotAddress::Pipe(PathBuf::from(r"\\.\pipe\volucer-cgi.0"));
    assert_eq!(
        pipe.bind_argument("127.0.0.1", SpawnDriver::PhpCgi),
        r"\\.\pipe\volucer-cgi.0",
        "php-cgi takes the pipe name verbatim, not `host:port`"
    );
    assert_eq!(
        pipe.endpoint("127.0.0.1", "test")
            .expect("a pipe is always an endpoint"),
        Endpoint::Pipe(r"\\.\pipe\volucer-cgi.0".to_string())
    );
    // And the round trip has to come back to the same place, or a recycled slot
    // would bind a differently named pipe.
    assert!(matches!(
        slot_address_of(&pipe.endpoint("127.0.0.1", "test").unwrap()),
        SlotAddress::Pipe(_)
    ));
}

#[test]
fn a_slot_address_round_trips_through_an_endpoint() {
    // `slot_address_of` recovers the bind address from a live endpoint, which
    // is how recycling and restart bind the same place again. If that
    // reconstruction drifts, a recycled slot silently moves.
    let port = SlotAddress::Port(19_444);
    let endpoint = port
        .endpoint("127.0.0.1", "test")
        .expect("a port is always reachable");
    match slot_address_of(&endpoint) {
        SlotAddress::Port(recovered) => assert_eq!(recovered, 19_444),
        SlotAddress::Socket(path) => panic!("expected a port, got {path:?}"),
        #[cfg(windows)]
        SlotAddress::Pipe(name) => panic!("expected a port, got pipe {name:?}"),
    }
}

#[cfg(unix)]
#[test]
fn a_unix_slot_address_round_trips_through_an_endpoint() {
    let socket = SlotAddress::Socket(PathBuf::from("/run/volucer/cgi.3.sock"));
    let endpoint = socket
        .endpoint("127.0.0.1", "test")
        .expect("unix sockets exist here");
    match slot_address_of(&endpoint) {
        SlotAddress::Socket(recovered) => {
            assert_eq!(recovered, PathBuf::from("/run/volucer/cgi.3.sock"));
        }
        SlotAddress::Port(port) => panic!("expected a socket, got port {port}"),
        #[cfg(windows)]
        SlotAddress::Pipe(name) => panic!("expected a socket, got pipe {name:?}"),
    }
}

#[test]
fn a_socket_path_spells_its_slot_index() {
    let socket = |path: &str| SlotAddress::Socket(PathBuf::from(path));
    assert_eq!(slot_index_of(&socket("/run/volucer/cgi.0.sock")), 0);
    assert_eq!(slot_index_of(&socket("/run/volucer/cgi.3.sock")), 3);
    assert_eq!(slot_index_of(&socket("/run/volucer/cgi.g2.7.sock")), 7);
    assert_eq!(
        slot_index_of(&SlotAddress::Port(19_001)),
        0,
        "a bare port names no slot"
    );
}

#[test]
fn port_is_free_reports_the_truth() {
    let _serial = port_lock();

    // The "held" half is asserted first and is the one that matters: it is what the startup
    // path uses to decide a port is taken. The "released" half proves the predicate is not
    // simply always false.
    //
    // **The released half has to retry, and the mutex cannot help it.** `port_lock` only
    // serialises this binary; the workspace's integration tests run as *separate processes* and
    // bind ephemeral ports concurrently, so any of them can take the port in the window
    // between `drop(listener)` and the check. On macos-latest that window is unusually wide
    // because the kernel hands the just-released port out first, which is why the failure
    // looked platform-specific. Retrying here is not hiding a product bug: the property under
    // test is "the predicate answers honestly about *some* free port", and a port stolen by
    // another process is the environment changing, not the predicate lying. The "held" half is
    // still asserted on every attempt, and exhausting the attempts is a real failure.
    for attempt in 1..=10 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
        let port = listener.local_addr().unwrap().port();
        assert!(!port_is_free("127.0.0.1", port), "the port is held");
        drop(listener);
        if port_is_free("127.0.0.1", port) {
            return;
        }
        assert!(
            attempt < 10,
            "port_is_free called {port} taken on all 10 attempts after releasing it"
        );
    }
}
