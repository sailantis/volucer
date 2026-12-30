//! The PROXY protocol through a real listener: the source address becomes the client peer, a
//! missing or malformed header closes the connection, and `[server.proxy]` still layers on top.

use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use crate::harness::*;

/// A FastCGI backend that answers with the `REMOTE_ADDR` and `HTTP_X_FORWARDED_FOR` it was given.
fn remote_addr_backend() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a backend port");
    let address = listener.local_addr().expect("address").to_string();
    std::thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream);
                while let Ok(Some(request)) =
                    volucer_server::frontend::read_request(&mut reader, 1 << 20)
                {
                    let param = |name: &str| {
                        String::from_utf8_lossy(request.param(name).unwrap_or_default())
                            .into_owned()
                    };
                    let answer = format!(
                        "Status: 200 OK\r\nContent-Type: text/plain\r\n\r\nremote={} xff={}",
                        param("REMOTE_ADDR"),
                        param("HTTP_X_FORWARDED_FOR"),
                    );
                    let written = volucer_server::frontend::write_response(
                        reader.get_mut(),
                        1,
                        answer.as_bytes(),
                        b"",
                        true,
                    );
                    if written.is_err() || !request.keep_conn {
                        break;
                    }
                }
            });
        }
    });
    address
}

/// A listener with PROXY protocol enabled and the remote-address backend.
fn proxied_server(name: &str, extra_server: &str) -> Option<Server> {
    let root = static_root(&format!("proxy-protocol-{name}"));
    let backend = remote_addr_backend();
    start_from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
default_backend = "echo"
proxy_protocol = true
{extra_server}

[backends.echo]
kind = "external"
socket = "{backend}"
"#,
        root = root.to_string_lossy(),
    ))
}

/// Send a PROXY header then a request on a fresh connection, and read the whole response.
fn proxied_exchange(address: &str, header: &[u8], request: &[u8]) -> Exchange {
    let mut stream = TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    stream.write_all(header).expect("write the PROXY header");
    stream.write_all(request).expect("write the request");
    stream.flush().expect("flush");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the response");
    parse(&raw)
}

/// Send bytes on a fresh connection and read whatever comes back before the server closes it.
///
/// A refused connection is closed without a response, so an empty return is the refusal signal; a
/// read timeout panics because it means the server neither answered nor closed.
fn probe(address: &str, bytes: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    let _ = stream.write_all(bytes);
    let _ = stream.flush();
    let mut raw = Vec::new();
    loop {
        let mut chunk = [0u8; 1024];
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                panic!("the server left the connection open instead of closing it");
            }
            // A reset is how a dropped socket with unread bytes arrives on some platforms.
            Err(_) => break,
        }
    }
    raw
}

fn v1_header(src: &str) -> Vec<u8> {
    format!("PROXY TCP4 {src} 127.0.0.1 40000 8080\r\n").into_bytes()
}

/// A request that reaches the echo backend rather than the static layer's `index.html`.
const TO_BACKEND: &[u8] =
    b"GET /index.php HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n";

#[test]
fn a_v1_header_names_the_client_to_the_backend() {
    let Some(server) = proxied_server("v1", "") else {
        return;
    };
    let response = proxied_exchange(&server.address, &v1_header("203.0.113.7"), TO_BACKEND);
    assert_eq!(response.status, 200, "{response:?}");
    assert!(
        response.text().contains("remote=203.0.113.7"),
        "REMOTE_ADDR must be the PROXY source: {}",
        response.text()
    );
    assert!(
        response.text().contains("xff="),
        "the forwarded-for header is empty without [server.proxy]: {}",
        response.text()
    );
}

#[test]
fn a_v2_header_names_the_client_to_the_backend() {
    let Some(server) = proxied_server("v2", "") else {
        return;
    };
    // Signature, version 2 / PROXY command (0x21), INET/STREAM (0x11), 12-byte payload.
    let mut header = b"\r\n\r\n\0\r\nQUIT\n".to_vec();
    header.extend_from_slice(&[0x21, 0x11, 0x00, 0x0C]);
    header.extend_from_slice(&[198, 51, 100, 9, 127, 0, 0, 1, 0x9C, 0x41, 0x1F, 0x90]);
    let response = proxied_exchange(&server.address, &header, TO_BACKEND);
    assert_eq!(response.status, 200, "{response:?}");
    assert!(
        response.text().contains("remote=198.51.100.9"),
        "REMOTE_ADDR must be the PROXY v2 source: {}",
        response.text()
    );
}

#[test]
fn unknown_and_local_headers_fall_back_to_the_socket_peer() {
    let Some(server) = proxied_server("unknown", "") else {
        return;
    };
    let response = proxied_exchange(&server.address, b"PROXY UNKNOWN\r\n", TO_BACKEND);
    assert_eq!(response.status, 200, "{response:?}");
    assert!(
        response.text().contains("remote=127.0.0.1"),
        "a PROXY UNKNOWN header names no client, so the socket peer is used: {}",
        response.text()
    );
}

#[test]
fn a_connection_without_a_header_is_closed() {
    let Some(server) = proxied_server("missing", "") else {
        return;
    };
    let raw = probe(
        &server.address,
        b"GET / HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    );
    assert!(
        raw.is_empty(),
        "a connection with no PROXY header must be closed without a response: {:?}",
        String::from_utf8_lossy(&raw)
    );
}

#[test]
fn a_malformed_header_closes_the_connection() {
    let Some(server) = proxied_server("malformed", r#"header_read_timeout = "150ms""#) else {
        return;
    };
    let raw = probe(
        &server.address,
        b"PROXY TCP4 not-an-address 127.0.0.1 40000 8080\r\nGET / HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    );
    assert!(
        raw.is_empty(),
        "a malformed PROXY header must be closed without a response: {:?}",
        String::from_utf8_lossy(&raw)
    );

    // A PROXY v2 signature followed by a truncated fixed header.
    let raw = probe(&server.address, b"\r\n\r\n\0\r\nQUIT\n\x21\x11");
    assert!(raw.is_empty(), "a truncated v2 header must be closed");
}

#[test]
fn address_rules_see_the_proxy_source() {
    let Some(server) = proxied_server(
        "acl",
        r#"
[server.access]
default = "allow"
rules = [{ action = "deny", range = "203.0.113.7" }]
"#,
    ) else {
        return;
    };
    let denied = proxied_exchange(&server.address, &v1_header("203.0.113.7"), TO_BACKEND);
    assert_eq!(denied.status, 403, "{denied:?}");

    let allowed = proxied_exchange(&server.address, &v1_header("203.0.113.8"), TO_BACKEND);
    assert_eq!(allowed.status, 200, "{allowed:?}");
}

#[test]
fn a_trusted_forwarded_header_wins_over_the_proxy_source() {
    // The socket peer is the proxy (127.0.0.1), which this table trusts, so the header it
    // forwards — not the PROXY source — is the client.
    let Some(server) = proxied_server(
        "trusted",
        r#"
[server.proxy]
trusted_subnets = ["127.0.0.1"]
trusted_headers = ["X-Forwarded-For"]
"#,
    ) else {
        return;
    };
    let response = proxied_exchange(
        &server.address,
        &v1_header("203.0.113.7"),
        b"GET /index.php HTTP/1.1\r\nHost: example.test\r\nX-Forwarded-For: 198.51.100.77\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(response.status, 200, "{response:?}");
    assert!(
        response.text().contains("remote=198.51.100.77"),
        "a trusted forwarded header is the client: {}",
        response.text()
    );
}

#[test]
fn an_untrusted_socket_peer_uses_the_proxy_source_and_ignores_the_header() {
    // 127.0.0.1 is not in this trust list, so the forwarded header is never read; the PROXY
    // source is still the client.
    let Some(server) = proxied_server(
        "untrusted",
        r#"
[server.proxy]
trusted_subnets = ["10.0.0.0/8"]
trusted_headers = ["X-Forwarded-For"]
"#,
    ) else {
        return;
    };
    let response = proxied_exchange(
        &server.address,
        &v1_header("203.0.113.7"),
        b"GET /index.php HTTP/1.1\r\nHost: example.test\r\nX-Forwarded-For: 198.51.100.77\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(response.status, 200, "{response:?}");
    assert!(
        response.text().contains("remote=203.0.113.7"),
        "an untrusted socket peer's headers must not replace the PROXY source: {}",
        response.text()
    );
}

#[test]
fn the_per_ip_limit_is_keyed_on_the_proxy_source() {
    let Some(server) = proxied_server("per-ip", "max_connections_per_ip = 1") else {
        return;
    };

    // Hold one connection open from 203.0.113.7 with a keep-alive request.
    let mut first = TcpStream::connect(&server.address).expect("connect");
    first
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    first
        .write_all(&v1_header("203.0.113.7"))
        .expect("write the header");
    first
        .write_all(
            b"GET /index.html HTTP/1.1\r\nHost: example.test\r\nConnection: keep-alive\r\n\r\n",
        )
        .expect("write the request");
    first.flush().expect("flush");
    let mut first_raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = first.read(&mut chunk).expect("read the first response");
        assert!(n > 0, "the first connection closed mid-response");
        first_raw.extend_from_slice(&chunk[..n]);
        if first_raw.windows(4).any(|window| window == b"\r\n\r\n")
            && String::from_utf8_lossy(&first_raw)
                .to_ascii_lowercase()
                .contains("content-length:")
        {
            // The fixture body is tiny; one read has always carried the whole response.
            break;
        }
    }
    assert!(
        String::from_utf8_lossy(&first_raw).starts_with("HTTP/1.1 200"),
        "the admitted connection must be served: {:?}",
        String::from_utf8_lossy(&first_raw)
    );

    // A second connection carrying the same PROXY source is over the limit of one.
    let mut second = TcpStream::connect(&server.address).expect("connect");
    second
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    let _ = second.write_all(&v1_header("203.0.113.7"));
    let _ = second
        .write_all(b"GET /index.html HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n");
    let _ = second.flush();
    let mut refused = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        match second.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => refused.extend_from_slice(&buf[..n]),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                panic!("the over-limit connection stayed open");
            }
            Err(_) => break,
        }
    }
    assert!(
        refused.is_empty(),
        "a second connection from the same PROXY source must be refused: {:?}",
        String::from_utf8_lossy(&refused)
    );

    // A different PROXY source has its own allowance, even though the socket peer is the same.
    let allowed = proxied_exchange(
        &server.address,
        &v1_header("203.0.113.8"),
        b"GET /index.html HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(
        allowed.status, 200,
        "another PROXY source must be admitted: {allowed:?}"
    );
    drop(first);
}
