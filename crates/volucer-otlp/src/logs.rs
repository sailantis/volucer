//! The OTLP log exporter's record type and its volume filters.
//!
//! The unit of export is a finished request — the same [`Record`] the access log writes, owned so
//! it can cross the queue to the exporter thread. The fields become OTLP log-record attributes
//! keyed as the JSON access log names them, so a columnar store can map them to columns and a
//! reader who knows the log format can query the same names.

use std::time::SystemTime;

use volucer_observe::access_log::Record;

/// One request record, owned, ready for the batch queue.
#[derive(Debug, Clone)]
pub struct LogEvent {
    /// When the request completed.
    pub time: SystemTime,
    /// The trace id as bytes, when the record has a valid 32-hex one.
    pub trace_id: Option<[u8; 16]>,
    /// The server span's id as bytes, when the record has a valid 16-hex one.
    pub span_id: Option<[u8; 8]>,
    /// The resolved site the request belonged to, when one was resolved.
    pub site: Option<String>,
    /// The request id as the client saw it.
    pub request_id: String,
    /// `GET`, `POST`, …
    pub method: String,
    /// The request target, path and query.
    pub target: String,
    /// The HTTP version the client spoke.
    pub protocol: String,
    /// The `Host` header, when present.
    pub host: Option<String>,
    /// The client address, when known.
    pub remote_addr: Option<String>,
    /// The authenticated user, when known.
    pub remote_user: Option<String>,
    /// The `User-Agent`, when present.
    pub user_agent: Option<String>,
    /// The `Referer`, when present.
    pub referer: Option<String>,
    /// The response status sent.
    pub status: u16,
    /// Response body bytes known when the response was built (`0` for streamed bodies).
    pub bytes_sent: u64,
    /// Whole request duration in seconds.
    pub request_time: f64,
    /// Time to the origin's first byte, when there was an origin.
    pub origin_time: Option<f64>,
}

impl LogEvent {
    /// Take an owned copy of one finished request record.
    #[must_use]
    pub fn from_record(record: &Record<'_>, site: Option<&str>) -> Self {
        Self {
            time: SystemTime::now(),
            trace_id: record.trace_id.and_then(parse_hex::<16>),
            span_id: record.span_id.and_then(parse_hex::<8>),
            site: site.map(str::to_string),
            request_id: record.id.to_string(),
            method: record.method.to_string(),
            target: record.target.to_string(),
            protocol: record.protocol.to_string(),
            host: record.host.map(str::to_string),
            remote_addr: record.peer.map(|peer| peer.to_string()),
            remote_user: record.remote_user.map(str::to_string),
            user_agent: record.user_agent.map(str::to_string),
            referer: record.referer.map(str::to_string),
            status: record.status,
            bytes_sent: record.bytes_sent,
            request_time: record.total_seconds,
            origin_time: record.origin_seconds,
        }
    }
}

/// 56 bits of deterministic randomness for a record's sampling decision.
///
/// The trace id's rightmost seven bytes when the request has a trace — the exact bytes the trace
/// sampler reads, so a deployment using the same fraction for both keeps the log records of an
/// exported trace — and an FNV-1a hash of the request id otherwise, so an adopted id decides the
/// same way at every hop. Deterministic on purpose: lowering the fraction only ever removes
/// records, and two processes applying the same fraction agree about the same record.
pub(crate) fn log_randomness(record: &Record<'_>) -> u64 {
    if let Some(trace_id) = record.trace_id.and_then(parse_hex::<16>) {
        // Right-aligned in a `u64`, the same arrangement the trace sampler uses, so both read the
        // seven bytes as the same 56-bit number.
        let mut randomness = [0u8; 8];
        randomness[1..].copy_from_slice(&trace_id[9..16]);
        return u64::from_be_bytes(randomness);
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in record.id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Parse lowercase or uppercase hex into `N` bytes; `None` for any other shape.
fn parse_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let bytes = text.as_bytes();
    if bytes.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (index, slot) in out.iter_mut().enumerate() {
        let high = hex_value(bytes[index * 2])?;
        let low = hex_value(bytes[index * 2 + 1])?;
        *slot = (high << 4) | low;
    }
    // An all-zero id is invalid in OTLP; treat it as absent rather than exporting a value every
    // collector rejects or ignores.
    if out.iter().all(|byte| *byte == 0) {
        return None;
    }
    Some(out)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trace_id_becomes_the_same_fifty_six_bits_the_trace_sampler_reads() {
        let record = Record {
            id: "00112233445566778899aabbccddeeff",
            method: "GET",
            target: "/",
            status: 200,
            protocol: "HTTP/1.1",
            peer: None,
            remote_user: None,
            host: None,
            user_agent: None,
            referer: None,
            total_seconds: 0.001,
            origin_seconds: None,
            bytes_sent: 0,
            trace_id: Some("4bf92f3577b34da6a3ce929d0e0e4736"),
            span_id: Some("00f067aa0ba902b7"),
        };
        // The rightmost seven bytes of 4bf92f35 77b34da6 a3ce929d 0e0e4736, as one number.
        let randomness = log_randomness(&record);
        assert_eq!(randomness, 0x00ce_929d_0e0e_4736);
        // The trace sampler's own decision on the same id agrees with the helper the log exporter
        // applies to the same bytes.
        let trace_id = parse_hex::<16>("4bf92f3577b34da6a3ce929d0e0e4736").expect("hex");
        let sampler = volucer_observe::Sampler::ratio(0.5).expect("a sampler");
        assert_eq!(
            sampler.samples(trace_id, None),
            volucer_observe::ratio_keeps_56(randomness, 0.5)
        );
    }

    #[test]
    fn an_untraced_record_samples_from_its_request_id_and_is_stable() {
        let mut record = Record {
            id: "00112233445566778899aabbccddeeff",
            method: "GET",
            target: "/",
            status: 200,
            protocol: "HTTP/1.1",
            peer: None,
            remote_user: None,
            host: None,
            user_agent: None,
            referer: None,
            total_seconds: 0.001,
            origin_seconds: None,
            bytes_sent: 0,
            trace_id: None,
            span_id: None,
        };
        let first = log_randomness(&record);
        assert_eq!(first, log_randomness(&record), "same record, same decision");
        record.id = "ffeeddccbbaa99887766554433221100";
        assert_ne!(first, log_randomness(&record));
    }

    #[test]
    fn malformed_or_all_zero_ids_are_absent_rather_than_exported() {
        assert_eq!(
            parse_hex::<16>("4bf92f3577b34da6a3ce929d0e0e4736").map(|id| id.len()),
            Some(16)
        );
        assert_eq!(
            parse_hex::<16>("4BF92F3577B34DA6A3CE929D0E0E4736").map(|id| id.len()),
            Some(16)
        );
        assert!(parse_hex::<16>("short").is_none());
        assert!(parse_hex::<16>("4bf92f3577b34da6a3ce929d0e0e4736ff").is_none());
        assert!(parse_hex::<16>("zzf92f3577b34da6a3ce929d0e0e4736").is_none());
        assert!(parse_hex::<16>("00000000000000000000000000000000").is_none());
        assert!(parse_hex::<8>("0000000000000000").is_none());
    }
}
