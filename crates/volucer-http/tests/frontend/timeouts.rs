//! Client timeouts and the per-IP connection limit, end to end over a real listener.
//!
//! Every test configures a short timeout (150 ms) so the behaviour it pins arrives in well under a
//! second. The assertions are about what the *client* observes: a closed connection, a `408`, a
//! refused extra connection — not about internal timer state.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::harness::*;

/// A static-only listener from `[server]` plus `extra`, with the standard fixture document root.
fn timeout_server(name: &str, extra: &str) -> Option<(Server, PathBuf)> {
    let root = static_root(&format!("timeouts-{name}"));
    let server = start_from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
{extra}
"#,
        root = root.to_string_lossy(),
    ))?;
    Some((server, root))
}

/// Send a `GET` that leaves the connection open afterwards (`Connection: keep-alive`).
fn send_keepalive_get(stream: &mut TcpStream, path: &str) {
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: example.test\r\nConnection: keep-alive\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .expect("write the request");
    stream.flush().expect("flush");
}

/// Read exactly one HTTP/1.1 response from a keep-alive stream, leaving the next response's bytes
/// in `pending`.
///
/// The harness's `exchange` reads to EOF, which is the wrong shape for "the connection is still
/// open": this reads only the header section and the body its framing declares, so the caller can
/// send a second request on the same socket.
fn read_one_response(stream: &mut TcpStream, pending: &mut Vec<u8>) -> Exchange {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    loop {
        if let Some(split) = pending.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&pending[..split]).to_ascii_lowercase();
            let body_start = split + 4;
            let content_length = head.lines().find_map(|line| {
                line.strip_prefix("content-length:")
                    .and_then(|value| value.trim().parse::<usize>().ok())
            });
            if let Some(length) = content_length {
                if pending.len() >= body_start + length {
                    let raw: Vec<u8> = pending.drain(..body_start + length).collect();
                    return parse(&raw);
                }
            } else if head
                .lines()
                .any(|line| line.starts_with("transfer-encoding:") && line.contains("chunked"))
            {
                if let Some(end) = pending[body_start..]
                    .windows(5)
                    .position(|window| window == b"0\r\n\r\n")
                {
                    let raw: Vec<u8> = pending.drain(..body_start + end + 5).collect();
                    return parse(&raw);
                }
            } else {
                panic!(
                    "the response has neither Content-Length nor chunked framing: {}",
                    String::from_utf8_lossy(pending)
                );
            }
        }
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).expect("read the response");
        assert!(n > 0, "the server closed the connection mid-response");
        pending.extend_from_slice(&chunk[..n]);
    }
}

/// One fresh connection's `GET /index.html` status, or `None` when the connection was refused
/// (closed with no response).
fn fresh_connection_status(address: &str) -> Option<u16> {
    let mut stream = TcpStream::connect(address).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let request = b"GET /index.html HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n";
    if stream.write_all(request).is_err() || stream.flush().is_err() {
        return None;
    }
    let mut raw = Vec::new();
    if stream.read_to_end(&mut raw).is_err() || raw.is_empty() {
        return None;
    }
    Some(parse(&raw).status)
}

#[test]
fn a_partial_request_header_is_closed_after_the_header_timeout() {
    let Some((server, _root)) = timeout_server("partial", r#"header_read_timeout = "150ms""#)
    else {
        return;
    };
    let mut stream = TcpStream::connect(&server.address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    // A request line and one header, without the empty line that terminates the header section.
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: example.test\r\n")
        .expect("write");
    stream.flush().expect("flush");

    let mut buf = [0u8; 64];
    let read = stream
        .read(&mut buf)
        .expect("the server must close the connection rather than leave the read hanging");
    assert_eq!(
        read,
        0,
        "a partial header must be closed without a response: {:?}",
        String::from_utf8_lossy(&buf[..read])
    );
}

#[test]
fn an_idle_keep_alive_connection_is_closed_after_one_response() {
    let Some((server, _root)) = timeout_server("keepalive", r#"header_read_timeout = "150ms""#)
    else {
        return;
    };
    let mut stream = TcpStream::connect(&server.address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    let started = Instant::now();
    stream
        .write_all(b"GET /index.html HTTP/1.1\r\nHost: example.test\r\n\r\n")
        .expect("write");
    stream.flush().expect("flush");

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .expect("the server must close the idle keep-alive connection");
    let response = parse(&raw);
    assert_eq!(response.status, 200, "{response:?}");
    // The connection stayed open after the response until the header timeout armed for the *next*
    // request fired: that is the behaviour the comment in `connection.rs` used to deny. A little
    // slack below the 150 ms timeout keeps the assertion robust on a loaded machine.
    assert!(
        started.elapsed() >= Duration::from_millis(100),
        "the connection closed immediately instead of idling until header_read_timeout: {:?}",
        started.elapsed()
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the configured timeout did not close the idle connection: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_stalled_request_body_is_answered_with_408() {
    let root = static_root("timeouts-stalled-body");
    let backend = crate::basic_auth::echo_backend();
    let Some(server) = start_from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
default_backend = "echo"
body_read_timeout = "150ms"

[backends.echo]
kind = "external"
socket = "{backend}"
"#,
        root = root.to_string_lossy(),
    )) else {
        return;
    };

    let mut stream = TcpStream::connect(&server.address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    // Declares ten bytes and sends three, then stops: the CGI/external path buffers the body, so
    // the read timeout is reached before anything is dispatched.
    stream
        .write_all(
            b"POST / HTTP/1.1\r\nHost: example.test\r\nContent-Length: 10\r\n\
              Connection: close\r\n\r\nabc",
        )
        .expect("write");
    stream.flush().expect("flush");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the response");
    let response = parse(&raw);
    assert_eq!(response.status, 408, "{response:?}");
    assert_eq!(response.reason, "Request Timeout");
    assert!(
        response.text().contains("request timeout"),
        "the body must say what happened: {}",
        response.text()
    );
}

#[test]
fn a_stalled_response_write_closes_the_connection() {
    let Some((server, root)) = timeout_server("stalled-send", r#"send_timeout = "150ms""#) else {
        return;
    };
    // Larger than any loopback socket buffer, so a client that never reads leaves the server's
    // write parked once the buffer fills; the send timeout is what ends it.
    let big = std::fs::File::create(root.join("big.bin")).expect("create big.bin");
    big.set_len(32 * 1024 * 1024).expect("a 32 MiB sparse file");
    drop(big);

    let mut stream = TcpStream::connect(&server.address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    stream
        .write_all(b"GET /big.bin HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n")
        .expect("write");
    stream.flush().expect("flush");

    // Do not read: let the kernel buffers fill and the server's send timer fire.
    std::thread::sleep(Duration::from_millis(600));

    let mut total = 0usize;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                panic!(
                    "the connection stayed open after a stalled write ({total} bytes read before \
                     the read timed out)"
                );
            }
            // A reset is how a closed socket with unread data at the far end arrives on some
            // platforms; either way the connection is gone.
            Err(_) => break,
        }
    }
    assert!(
        total < 32 * 1024 * 1024,
        "a client that never read cannot have received the whole 32 MiB file"
    );
}

#[test]
fn http2_keepalive_closes_a_peer_that_does_not_answer_the_ping() {
    let Some((server, _root)) = timeout_server(
        "h2-keepalive",
        r#"http2_keepalive_interval = "150ms"
http2_keepalive_timeout = "150ms""#,
    ) else {
        return;
    };
    let mut stream = TcpStream::connect(&server.address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");

    // Cleartext HTTP/2 by prior knowledge: the client connection preface followed by an empty
    // SETTINGS frame (type 0x04, no flags, stream 0).
    let mut preface = Vec::new();
    preface.extend_from_slice(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
    preface.extend_from_slice(&[0, 0, 0, 0x04, 0, 0, 0, 0, 0]);
    stream.write_all(&preface).expect("write the preface");
    stream.flush().expect("flush");

    let mut saw_ping = false;
    loop {
        let mut header = [0u8; 9];
        if !read_exact_or_closed(&mut stream, &mut header) {
            break;
        }
        let length = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
        let kind = header[3];
        let flags = header[4];
        let mut payload = vec![0u8; length];
        if length > 0 && !read_exact_or_closed(&mut stream, &mut payload) {
            break;
        }
        // Acknowledge the server's SETTINGS so the connection completes its handshake.
        if kind == 0x04 && flags & 0x01 == 0 {
            let _ = stream.write_all(&[0, 0, 0, 0x04, 0x01, 0, 0, 0, 0]);
            let _ = stream.flush();
        }
        // A PING without the ACK flag (0x01): record it and deliberately never answer it. The
        // server's keep_alive_timeout must close the connection when the acknowledgement is missing.
        if kind == 0x06 && flags & 0x01 == 0 {
            saw_ping = true;
        }
    }
    assert!(
        saw_ping,
        "the server must send a keep-alive PING before deciding the peer is unresponsive"
    );
}

/// Fill `buf` from `stream`, returning `false` when the connection closed (EOF or reset) and
/// panicking when the read timed out — which would mean the server had left the connection open.
fn read_exact_or_closed(stream: &mut TcpStream, buf: &mut [u8]) -> bool {
    let mut filled = 0;
    while filled < buf.len() {
        match stream.read(&mut buf[filled..]) {
            Ok(0) => return false,
            Ok(n) => filled += n,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                panic!("the server kept the connection open past its keep-alive timeout");
            }
            Err(_) => return false,
        }
    }
    true
}

/// A listener with a per-IP limit of two, on a static root.
fn per_ip_server(name: &str) -> Option<(Server, PathBuf)> {
    timeout_server(name, "max_connections_per_ip = 2")
}

#[test]
fn a_third_connection_from_one_address_is_refused_while_two_keep_working() {
    let Some((server, _root)) = per_ip_server("per-ip") else {
        return;
    };

    let mut first = TcpStream::connect(&server.address).expect("connect");
    first
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    let mut first_buf = Vec::new();
    send_keepalive_get(&mut first, "/index.html");
    assert_eq!(read_one_response(&mut first, &mut first_buf).status, 200);

    let mut second = TcpStream::connect(&server.address).expect("connect");
    second
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    let mut second_buf = Vec::new();
    send_keepalive_get(&mut second, "/index.html");
    assert_eq!(read_one_response(&mut second, &mut second_buf).status, 200);

    // Both slots for 127.0.0.1 are taken: a third connection is accepted at TCP level and then
    // closed without an HTTP response.
    assert_eq!(
        fresh_connection_status(&server.address),
        None,
        "the third connection from the same address must be refused"
    );

    // The two admitted connections are unaffected by the refusal and still serve keep-alive
    // requests.
    send_keepalive_get(&mut first, "/index.html");
    assert_eq!(read_one_response(&mut first, &mut first_buf).status, 200);
    send_keepalive_get(&mut second, "/index.html");
    assert_eq!(read_one_response(&mut second, &mut second_buf).status, 200);

    // Closing them frees both slots: a fresh connection is admitted again.
    drop(first);
    drop(second);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if fresh_connection_status(&server.address) == Some(200) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the per-IP slots were not released when their connections closed"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Another source address has its own per-IP count. Unix-only because binding a loopback source
/// address needs a local-address bind that the Windows test client here does not use.
#[cfg(unix)]
#[test]
fn another_client_address_has_its_own_per_ip_allowance() {
    let Some((server, _root)) = per_ip_server("per-ip-other") else {
        return;
    };

    let mut first = TcpStream::connect(&server.address).expect("connect");
    first
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    let mut first_buf = Vec::new();
    send_keepalive_get(&mut first, "/index.html");
    assert_eq!(read_one_response(&mut first, &mut first_buf).status, 200);

    let mut second = TcpStream::connect(&server.address).expect("connect");
    second
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    let mut second_buf = Vec::new();
    send_keepalive_get(&mut second, "/index.html");
    assert_eq!(read_one_response(&mut second, &mut second_buf).status, 200);

    // 127.0.0.1 has used both slots; 127.0.0.2 is a different client address and is admitted.
    let mut other = connect_from("127.0.0.2", &server.address);
    other
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    let mut other_buf = Vec::new();
    send_keepalive_get(&mut other, "/index.html");
    assert_eq!(read_one_response(&mut other, &mut other_buf).status, 200);
}

/// Open a blocking TCP stream bound to `local` and connected to `address`.
#[cfg(unix)]
fn connect_from(local: &str, address: &str) -> TcpStream {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let socket = tokio::net::TcpSocket::new_v4().expect("a TCP socket");
        let local: std::net::IpAddr = local.parse().expect("a local address");
        socket
            .bind(std::net::SocketAddr::new(local, 0))
            .expect("bind the source address");
        let stream = socket
            .connect(address.parse().expect("the server address"))
            .await
            .expect("connect");
        let stream = stream.into_std().expect("a std stream");
        stream
            .set_nonblocking(false)
            .expect("blocking mode for the std client");
        stream
    })
}
