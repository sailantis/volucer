//! The PROXY protocol (v1 and v2): the client address a load balancer puts before the traffic.
//!
//! When `[server] proxy_protocol = true`, every connection to a TCP HTTP listener must begin with
//! one of these headers. The source address in it becomes the connection's client peer, so
//! `REMOTE_ADDR`, the access log, address rules, rate limits and the per-IP connection limit all
//! see the client the proxy saw rather than the proxy itself.
//!
//! **The header is consumed byte for byte.** Nothing after it is read into a buffer, so the TLS
//! ClientHello or HTTP request that follows is still intact for the acceptor or `hyper` — which
//! is what lets the same reader run before the TLS and plaintext branches in
//! [`serve_accepted`](super::connection::serve_accepted).
//!
//! Spec: <https://www.haproxy.org/download/2.9/doc/proxy-protocol.txt>.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::time::Duration;

use tokio::io::AsyncReadExt;

/// The 12-byte v2 signature: `\r\n\r\n\0\r\nQUIT\n`.
const V2_SIGNATURE: [u8; 12] = *b"\r\n\r\n\0\r\nQUIT\n";
/// The v2 fixed header: 12-byte signature plus version/command, family/protocol and a u16 length.
const V2_HEADER_LEN: usize = 16;
/// The largest v2 header a receiver must accept, TLVs included.
const V2_MAX_LEN: usize = 536;
/// The longest v1 line, CRLF included, that a receiver must accept.
const V1_MAX_LEN: usize = 107;

/// The source and destination addresses a PROXY protocol header names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ProxyHeader {
    pub src: SocketAddr,
    pub dst: SocketAddr,
}

/// Why a PROXY protocol header could not be read or understood.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(super) enum ProxyProtocolError {
    #[error("no complete PROXY protocol header arrived within the header read timeout")]
    Timeout,
    #[error("reading the PROXY protocol header: {0}")]
    Io(String),
    #[error("the connection does not begin with a PROXY protocol v1 or v2 header")]
    Unrecognised,
    #[error("the PROXY v1 line is longer than {V1_MAX_LEN} bytes")]
    V1TooLong,
    #[error("the PROXY v1 line is malformed: {0}")]
    MalformedV1(String),
    #[error("the PROXY v2 header declares {declared} payload bytes, more than the {V2_MAX_LEN} byte header limit allows")]
    V2TooLong { declared: usize },
    #[error("the PROXY v2 header is malformed: {0}")]
    MalformedV2(String),
}

/// Read one PROXY protocol header from `stream`, bounded by `timeout`.
///
/// `Ok(None)` means the header was valid but carried no address (`PROXY UNKNOWN` in v1, `LOCAL` or
/// `AF_UNSPEC` in v2); the caller falls back to the socket peer. Any error means the connection
/// must be closed without reading anything further.
pub(super) async fn read_header<S>(
    stream: &mut S,
    timeout: Duration,
) -> Result<Option<ProxyHeader>, ProxyProtocolError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    match tokio::time::timeout(timeout, read_header_inner(stream)).await {
        Ok(result) => result,
        Err(_elapsed) => Err(ProxyProtocolError::Timeout),
    }
}

async fn read_header_inner<S>(stream: &mut S) -> Result<Option<ProxyHeader>, ProxyProtocolError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let first = read_byte(stream).await?;
    if first == V2_SIGNATURE[0] {
        let mut signature = [0u8; 12];
        signature[0] = first;
        stream
            .read_exact(&mut signature[1..])
            .await
            .map_err(io_error)?;
        if signature != V2_SIGNATURE {
            return Err(ProxyProtocolError::Unrecognised);
        }
        let mut fixed = [0u8; 4];
        stream.read_exact(&mut fixed).await.map_err(io_error)?;
        let version = fixed[0] >> 4;
        if version != 2 {
            return Err(ProxyProtocolError::MalformedV2(format!(
                "version {version}, expected 2"
            )));
        }
        let len = usize::from(u16::from_be_bytes([fixed[2], fixed[3]]));
        if len > V2_MAX_LEN - V2_HEADER_LEN {
            return Err(ProxyProtocolError::V2TooLong { declared: len });
        }
        let mut header = Vec::with_capacity(V2_HEADER_LEN + len);
        header.extend_from_slice(&signature);
        header.extend_from_slice(&fixed);
        header.resize(V2_HEADER_LEN + len, 0);
        stream
            .read_exact(&mut header[V2_HEADER_LEN..])
            .await
            .map_err(io_error)?;
        parse_v2(&header)
    } else if first == b'P' {
        let mut line = Vec::with_capacity(V1_MAX_LEN);
        line.push(first);
        loop {
            if line.len() >= V1_MAX_LEN {
                return Err(ProxyProtocolError::V1TooLong);
            }
            let byte = read_byte(stream).await?;
            line.push(byte);
            if byte == b'\n' {
                break;
            }
        }
        parse_v1(&line)
    } else {
        Err(ProxyProtocolError::Unrecognised)
    }
}

async fn read_byte<S>(stream: &mut S) -> Result<u8, ProxyProtocolError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut byte = [0u8; 1];
    stream.read_exact(&mut byte).await.map_err(io_error)?;
    Ok(byte[0])
}

fn io_error(err: std::io::Error) -> ProxyProtocolError {
    ProxyProtocolError::Io(err.to_string())
}

/// Parse one complete v1 line, `\r\n` included.
fn parse_v1(line: &[u8]) -> Result<Option<ProxyHeader>, ProxyProtocolError> {
    if line.len() > V1_MAX_LEN {
        return Err(ProxyProtocolError::V1TooLong);
    }
    let text = std::str::from_utf8(line)
        .map_err(|_| ProxyProtocolError::MalformedV1("the line is not ASCII".to_string()))?;
    let body = text.strip_suffix("\r\n").ok_or_else(|| {
        ProxyProtocolError::MalformedV1("the line does not end with CRLF".to_string())
    })?;
    let rest = body.strip_prefix("PROXY ").ok_or_else(|| {
        ProxyProtocolError::MalformedV1("the line does not start with `PROXY `".to_string())
    })?;
    let mut fields = rest.split(' ');
    let protocol = fields
        .next()
        .ok_or_else(|| ProxyProtocolError::MalformedV1("missing the protocol".to_string()))?;
    match protocol {
        "UNKNOWN" => Ok(None),
        "TCP4" | "TCP6" => {
            let mut next = |name: &str| {
                fields
                    .next()
                    .ok_or_else(|| ProxyProtocolError::MalformedV1(format!("missing the {name}")))
            };
            let source = next("source address")?;
            let destination = next("destination address")?;
            let source_port = next("source port")?;
            let destination_port = next("destination port")?;
            if fields.next().is_some() {
                return Err(ProxyProtocolError::MalformedV1(
                    "extra fields after the destination port".to_string(),
                ));
            }
            let parse_ip = |value: &str, name: &str| match protocol {
                "TCP4" => value.parse::<Ipv4Addr>().map(IpAddr::V4).map_err(|_| {
                    ProxyProtocolError::MalformedV1(format!(
                        "the {name} {value:?} is not an IPv4 address"
                    ))
                }),
                _ => value.parse::<Ipv6Addr>().map(IpAddr::V6).map_err(|_| {
                    ProxyProtocolError::MalformedV1(format!(
                        "the {name} {value:?} is not an IPv6 address"
                    ))
                }),
            };
            let parse_port = |value: &str, name: &str| {
                value.parse::<u16>().map_err(|_| {
                    ProxyProtocolError::MalformedV1(format!("the {name} {value:?} is not a port"))
                })
            };
            Ok(Some(ProxyHeader {
                src: SocketAddr::new(
                    parse_ip(source, "source address")?,
                    parse_port(source_port, "source port")?,
                ),
                dst: SocketAddr::new(
                    parse_ip(destination, "destination address")?,
                    parse_port(destination_port, "destination port")?,
                ),
            }))
        }
        other => Err(ProxyProtocolError::MalformedV1(format!(
            "unknown protocol {other:?}"
        ))),
    }
}

/// Parse one complete v2 header, signature and payload included.
fn parse_v2(header: &[u8]) -> Result<Option<ProxyHeader>, ProxyProtocolError> {
    if header.len() < V2_HEADER_LEN {
        return Err(ProxyProtocolError::MalformedV2(
            "the fixed 16-byte header is truncated".to_string(),
        ));
    }
    if header[..12] != V2_SIGNATURE {
        return Err(ProxyProtocolError::Unrecognised);
    }
    let version = header[12] >> 4;
    if version != 2 {
        return Err(ProxyProtocolError::MalformedV2(format!(
            "version {version}, expected 2"
        )));
    }
    let command = header[12] & 0x0F;
    let family_protocol = header[13];
    let len = usize::from(u16::from_be_bytes([header[14], header[15]]));
    if V2_HEADER_LEN + len > V2_MAX_LEN {
        return Err(ProxyProtocolError::V2TooLong { declared: len });
    }
    if header.len() != V2_HEADER_LEN + len {
        return Err(ProxyProtocolError::MalformedV2(format!(
            "the length field says {len} payload bytes but the header carries {}",
            header.len().saturating_sub(V2_HEADER_LEN)
        )));
    }
    let payload = &header[V2_HEADER_LEN..];
    match command {
        // LOCAL: the connection is the proxy's own, not a forwarded one.
        0 => return Ok(None),
        1 => {}
        other => {
            return Err(ProxyProtocolError::MalformedV2(format!(
                "unknown command {other:#x}"
            )))
        }
    }
    let family = family_protocol >> 4;
    let protocol = family_protocol & 0x0F;
    match (family, protocol) {
        // AF_UNSPEC: the header was sent, but it names no address.
        (0, _) => Ok(None),
        (1, 1 | 2) => {
            if payload.len() < 12 {
                return Err(ProxyProtocolError::MalformedV2(format!(
                    "an INET address block needs 12 bytes, the payload has {}",
                    payload.len()
                )));
            }
            let source = Ipv4Addr::new(payload[0], payload[1], payload[2], payload[3]);
            let destination = Ipv4Addr::new(payload[4], payload[5], payload[6], payload[7]);
            let source_port = u16::from_be_bytes([payload[8], payload[9]]);
            let destination_port = u16::from_be_bytes([payload[10], payload[11]]);
            Ok(Some(ProxyHeader {
                src: SocketAddr::V4(SocketAddrV4::new(source, source_port)),
                dst: SocketAddr::V4(SocketAddrV4::new(destination, destination_port)),
            }))
        }
        (2, 1 | 2) => {
            if payload.len() < 36 {
                return Err(ProxyProtocolError::MalformedV2(format!(
                    "an INET6 address block needs 36 bytes, the payload has {}",
                    payload.len()
                )));
            }
            let mut source = [0u8; 16];
            source.copy_from_slice(&payload[..16]);
            let mut destination = [0u8; 16];
            destination.copy_from_slice(&payload[16..32]);
            let source_port = u16::from_be_bytes([payload[32], payload[33]]);
            let destination_port = u16::from_be_bytes([payload[34], payload[35]]);
            Ok(Some(ProxyHeader {
                src: SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::from(source), source_port, 0, 0)),
                dst: SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::from(destination),
                    destination_port,
                    0,
                    0,
                )),
            }))
        }
        _ => Err(ProxyProtocolError::MalformedV2(format!(
            "unsupported address family/protocol {family_protocol:#04x}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v2(header: &[u8]) -> Vec<u8> {
        let mut bytes = V2_SIGNATURE.to_vec();
        bytes.extend_from_slice(header);
        bytes
    }

    #[test]
    fn v1_tcp4_names_both_endpoints() {
        let parsed = parse_v1(b"PROXY TCP4 192.0.2.1 198.51.100.2 56324 443\r\n")
            .expect("a valid v1 line")
            .expect("an address-carrying header");
        assert_eq!(
            parsed.src,
            "192.0.2.1:56324".parse::<SocketAddr>().expect("an address")
        );
        assert_eq!(
            parsed.dst,
            "198.51.100.2:443"
                .parse::<SocketAddr>()
                .expect("an address")
        );
    }

    #[test]
    fn v1_tcp6_names_both_endpoints() {
        let parsed = parse_v1(b"PROXY TCP6 2001:db8::1 2001:db8::2 1234 443\r\n")
            .expect("a valid v1 line")
            .expect("an address-carrying header");
        assert_eq!(
            parsed.src.ip(),
            "2001:db8::1".parse::<IpAddr>().expect("an address")
        );
        assert_eq!(parsed.src.port(), 1234);
        assert_eq!(
            parsed.dst.ip(),
            "2001:db8::2".parse::<IpAddr>().expect("an address")
        );
        assert_eq!(parsed.dst.port(), 443);
    }

    #[test]
    fn v1_unknown_carries_no_address() {
        assert_eq!(parse_v1(b"PROXY UNKNOWN\r\n").expect("valid"), None);
        assert_eq!(
            parse_v1(b"PROXY UNKNOWN ffff::1 ffff::2 1 2\r\n")
                .expect("the ignored fields are allowed"),
            None
        );
    }

    #[test]
    fn v1_malformed_lines_are_refused() {
        for line in [
            b"PROXY TCP4 192.0.2.1 198.51.100.2 56324\r\n".as_slice(),
            b"PROXY TCP4 192.0.2.1 198.51.100.2 56324 443 extra\r\n",
            b"PROXY TCP4 2001:db8::1 198.51.100.2 56324 443\r\n",
            b"PROXY TCP4 192.0.2.1 198.51.100.2 99999 443\r\n",
            b"PROXY TCP5 192.0.2.1 198.51.100.2 56324 443\r\n",
            b"PROXY TCP4 192.0.2.1 198.51.100.2 56324 443\n",
            b"GET / HTTP/1.1\r\n",
        ] {
            assert!(
                matches!(parse_v1(line), Err(ProxyProtocolError::MalformedV1(_))),
                "{:?} must be refused",
                String::from_utf8_lossy(line)
            );
        }
    }

    #[test]
    fn v2_ipv4_with_tlv_ignores_the_tlv() {
        let mut bytes = v2(&[0x21, 0x11, 0x00, 0x0C]);
        // src 192.0.2.1, dst 198.51.100.2, sport 56324, dport 443
        bytes.extend_from_slice(&[192, 0, 2, 1, 198, 51, 100, 2, 0xDC, 0x04, 0x01, 0xBB]);
        let parsed = parse_v2(&bytes)
            .expect("a valid v2 header")
            .expect("an address");
        assert_eq!(
            parsed.src,
            "192.0.2.1:56324".parse::<SocketAddr>().expect("an address")
        );
        assert_eq!(
            parsed.dst,
            "198.51.100.2:443"
                .parse::<SocketAddr>()
                .expect("an address")
        );

        // The same header with a TLV appended: length includes it and the address bytes are unchanged.
        let mut with_tlv = v2(&[0x21, 0x11, 0x00, 0x11]);
        with_tlv.extend_from_slice(&[192, 0, 2, 1, 198, 51, 100, 2, 0xDC, 0x04, 0x01, 0xBB]);
        with_tlv.extend_from_slice(&[0x03, 0x00, 0x02, 0xAB, 0xCD]);
        let parsed = parse_v2(&with_tlv)
            .expect("TLVs are skipped")
            .expect("an address");
        assert_eq!(
            parsed.src,
            "192.0.2.1:56324".parse::<SocketAddr>().expect("an address")
        );
    }

    #[test]
    fn v2_ipv6_names_both_endpoints() {
        // version/command 0x21 (v2 PROXY), family/protocol 0x21 (INET6/STREAM), payload 36 bytes.
        let mut bytes = v2(&[0x21, 0x21, 0x00, 0x24]);
        bytes.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        bytes.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        bytes.extend_from_slice(&[0x04, 0xD2, 0x01, 0xBB]);
        let parsed = parse_v2(&bytes)
            .expect("a valid v2 header")
            .expect("an address");
        assert_eq!(
            parsed.src.ip(),
            "2001:db8::1".parse::<IpAddr>().expect("an address")
        );
        assert_eq!(parsed.src.port(), 1234);
        assert_eq!(
            parsed.dst.ip(),
            "2001:db8::2".parse::<IpAddr>().expect("an address")
        );
        assert_eq!(parsed.dst.port(), 443);
    }

    #[test]
    fn v2_local_and_unspec_carry_no_address() {
        // LOCAL command: the connection is the proxy's own.
        let local = v2(&[0x20, 0x00, 0x00, 0x00]);
        assert_eq!(parse_v2(&local).expect("valid LOCAL"), None);
        // PROXY command with AF_UNSPEC.
        let unspec = v2(&[0x21, 0x00, 0x00, 0x00]);
        assert_eq!(parse_v2(&unspec).expect("valid UNSPEC"), None);
    }

    #[test]
    fn v2_malformed_truncated_and_oversize_headers_are_refused() {
        // Truncated fixed header.
        assert!(matches!(
            parse_v2(&V2_SIGNATURE),
            Err(ProxyProtocolError::MalformedV2(_))
        ));
        // Bad signature, with a full 16-byte fixed header so it is the signature that fails.
        assert_eq!(
            parse_v2(b"\r\n\r\n\0\r\nQUIT?\x21\x11\x00\x00"),
            Err(ProxyProtocolError::Unrecognised)
        );
        // Wrong version.
        assert!(matches!(
            parse_v2(&v2(&[0x31, 0x11, 0x00, 0x00])),
            Err(ProxyProtocolError::MalformedV2(_))
        ));
        // Unknown command (2).
        assert!(matches!(
            parse_v2(&v2(&[0x22, 0x11, 0x00, 0x00])),
            Err(ProxyProtocolError::MalformedV2(_))
        ));
        // Declared length exceeds the 536-byte cap before any payload is read (521 + 16 > 536).
        let oversize = v2(&[0x21, 0x11, 0x02, 0x09]);
        assert!(matches!(
            parse_v2(&oversize),
            Err(ProxyProtocolError::V2TooLong { declared: 521 })
        ));
        // Payload shorter than the address block the family requires.
        let short = v2(&[0x21, 0x11, 0x00, 0x0B]);
        assert!(matches!(
            parse_v2(&short),
            Err(ProxyProtocolError::MalformedV2(_))
        ));
        // Declared length disagrees with the bytes present.
        let lying = v2(&[0x21, 0x11, 0x00, 0x0D]);
        assert!(matches!(
            parse_v2(&lying),
            Err(ProxyProtocolError::MalformedV2(_))
        ));
        // Unsupported address family.
        let unix = v2(&[0x21, 0x31, 0x00, 0x00]);
        assert!(matches!(
            parse_v2(&unix),
            Err(ProxyProtocolError::MalformedV2(_))
        ));
    }

    #[tokio::test]
    async fn the_stream_reader_consumes_exactly_the_header() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        let header = b"PROXY TCP4 192.0.2.1 198.51.100.2 56324 443\r\n";
        let trailing = b"GET / HTTP/1.1\r\n";
        let mut wire = header.to_vec();
        wire.extend_from_slice(trailing);
        tokio::io::AsyncWriteExt::write_all(&mut client, &wire)
            .await
            .expect("write the fixture");

        let parsed = read_header(&mut server, Duration::from_secs(1))
            .await
            .expect("a valid header")
            .expect("an address");
        assert_eq!(
            parsed.src,
            "192.0.2.1:56324".parse::<SocketAddr>().expect("an address")
        );

        // The bytes after the header are still there for whatever reads the connection next.
        let mut rest = vec![0u8; trailing.len()];
        tokio::io::AsyncReadExt::read_exact(&mut server, &mut rest)
            .await
            .expect("the trailing request bytes");
        assert_eq!(rest, trailing);
    }

    #[tokio::test]
    async fn the_stream_reader_closes_on_a_non_proxy_first_byte() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        tokio::io::AsyncWriteExt::write_all(&mut client, b"GET / HTTP/1.1\r\n")
            .await
            .expect("write the fixture");
        assert_eq!(
            read_header(&mut server, Duration::from_secs(1)).await,
            Err(ProxyProtocolError::Unrecognised)
        );
    }

    #[tokio::test]
    async fn a_header_that_never_finishes_times_out() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        tokio::io::AsyncWriteExt::write_all(&mut client, b"PROXY TCP4 192.0.2.1")
            .await
            .expect("write a partial header");
        assert_eq!(
            read_header(&mut server, Duration::from_millis(20)).await,
            Err(ProxyProtocolError::Timeout)
        );
    }
}
