//! On-the-fly compression for responses the server produces itself.
//!
//! The static layer already serves a *precompressed* `.br`/`.gz` variant when one exists, and
//! that remains the right answer for a build artefact: it costs nothing per request. This
//! module exists for what no build step can precompress — a backend's output, which does not
//! exist until the request runs. If it is not compressed here, it is not compressed at all.
//!
//! Two of the five backend kinds reach it differently, and the difference is the body's shape
//! rather than a policy: a CGI answer is a `Vec` that is already in hand ([`from_cgi`] takes it),
//! while an origin streams and has to be asked to declare its length first —
//! [`compress_upstream`] is that half, and it does nothing at all to the answers that cannot be
//! measured.
//!
//! [`from_cgi`]: crate::listener::from_cgi
//!
//! # What it deliberately does not do
//!
//! - **Brotli.** The `brotli` crate defaults to quality 11, which is a build-time setting
//!   misapplied to a request path: the well-known `tower-http` issue took 8.3 s for a 770 KiB
//!   body at that level. Brotli belongs offline, at high quality, producing the `.br` files
//!   [`crate::static_files`] already serves. gzip and zstd cover the dynamic case.
//! - **Anything already encoded.** A response carrying `Content-Encoding` is passed through:
//!   compressing twice makes it larger and changes what the header means.
//! - **Ranged responses.** `Content-Range` means the bytes are a window into another
//!   representation; compressing them would describe a different one.
//! - **Small bodies.** Below [`MIN_LENGTH`] the framing cost exceeds the saving.
//! - **Content that is already compressed.** A `.png` or `.zip` deflates to about its own
//!   size, having spent the CPU to find out.
//!
//! # The zstd window, which is not optional
//!
//! Browsers refuse a zstd frame whose window exceeds 8 MiB. Measured here, zstd's *default*
//! window stays at or below 8 MiB for levels 1–19 even on a 32 MiB input, and only reaches
//! 16 MiB+ at the ultra levels (which switch to single-segment framing, where the window is the
//! whole body). So the limit is not reached at the levels this module uses — but it is set
//! explicitly anyway, because a property that costs one line must not rest on a dependency's
//! default.

use bytes::Bytes;
use http_body_util::BodyExt as _;
use hyper::body::Body as _;
use hyper::header::{
    HeaderMap, HeaderValue, ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_TYPE, VARY,
};
use std::io::Write;

/// Below this, compressing costs more than it saves.
///
/// Chosen from the trade rather than measured on this host: a deflate stream's framing is a
/// few tens of bytes and the CPU is a few microseconds, so a body under about this size gains
/// nothing a client would notice. It is configuration-visible through `min_length`.
pub const MIN_LENGTH: usize = 1024;

/// The largest zstd window a browser will accept, as a window log.
///
/// 2^23 = 8 MiB. See the module documentation: zstd's defaults stay under this at the levels
/// used here, and the clamp exists so that stays true if a level is ever raised.
const MAX_WINDOW_LOG: u32 = 23;

/// Which encodings a deployment offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Encoding {
    /// Every client accepts it. The safe default.
    Gzip,
    /// Smaller than gzip for text and supported by current browsers; the window is clamped.
    Zstd,
}

impl Encoding {
    /// The token as it appears in `Content-Encoding` and `Accept-Encoding`.
    pub fn as_str(self) -> &'static str {
        match self {
            Encoding::Gzip => "gzip",
            Encoding::Zstd => "zstd",
        }
    }
}

/// What a caller asked for, already reduced to a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// Whether compression is offered at all.
    pub enabled: bool,
    /// Encodings in preference order. Ignored when `enabled` is false.
    pub encodings: [Option<Encoding>; 2],
    /// Bodies below this are passed through.
    pub min_length: usize,
    /// The level handed to the encoder, 1–9 for gzip and 1–19 for zstd.
    pub level: u32,
}

impl From<&volucer_core::config::CompressionSetting> for Settings {
    /// Translate the configuration into the runtime decision, once per request.
    ///
    /// The two types exist for the reason the rest of this crate keeps its config types apart:
    /// `volucer-core` is the leaf and cannot depend on `serde`-free request machinery, and this
    /// module must not grow a dependency on the config graph. The translation is where an
    /// unknown encoding name is dropped rather than defaulted ? a typo in `encodings` must not
    /// silently become gzip, because the operator may have written `br` believing it would
    /// produce brotli.
    fn from(setting: &volucer_core::config::CompressionSetting) -> Self {
        let mut encodings = [None, None];
        // **A disabled deployment allocates nothing here.** This runs on every upstream request,
        // and `to_ascii_lowercase` was a `String` per configured encoding for a decision that
        // `compress_upstream` then discarded on its first line. The comparison is the same byte-wise
        // case-insensitive one, without the allocation.
        if setting.enabled {
            let mut slot = 0;
            for name in &setting.encodings {
                if slot == encodings.len() {
                    break;
                }
                let encoding = if name.eq_ignore_ascii_case("gzip") {
                    Some(Encoding::Gzip)
                } else if name.eq_ignore_ascii_case("zstd") {
                    Some(Encoding::Zstd)
                } else {
                    None
                };
                if let Some(encoding) = encoding {
                    encodings[slot] = Some(encoding);
                    slot += 1;
                }
            }
        }

        Self {
            enabled: setting.enabled,
            encodings,
            min_length: setting
                .min
                .map_or(MIN_LENGTH, volucer_core::ByteSize::as_usize),
            level: setting.level,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            // gzip first: it is the one encoding every client in existence accepts, so a
            // client offering both gets the answer with no compatibility surface at all.
            // zstd is offered because it is smaller and the user asked for it; the order is
            // `q`-value aware, so an explicit preference in the request still wins.
            encodings: [Some(Encoding::Gzip), Some(Encoding::Zstd)],
            min_length: MIN_LENGTH,
            level: 6,
        }
    }
}

/// A compressed body, or the reason there is none.
#[derive(Debug)]
pub enum Outcome {
    /// The body was compressed, with the encoding used.
    Compressed(Bytes, Encoding),
    /// The body is passed through unchanged.
    Unchanged,
}

/// Compress `body` for this request, or say why not.
///
/// Every refusal is silent by design: a response that was not compressed is still a correct
/// response, and an error here would turn an optimisation into an outage.
pub fn compress(
    settings: &Settings,
    request_headers: &HeaderMap,
    response_headers: &HeaderMap,
    content_type: Option<&str>,
    body: Bytes,
) -> Outcome {
    let accept = request_headers
        .get(ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok());
    compress_for(settings, accept, response_headers, content_type, body)
}

/// [`compress`] for a caller that already has the `Accept-Encoding` value.
///
/// The split exists for an `upstream` request, whose header map is moved into the outbound request
/// before the origin has answered — so the value has to be taken first, and re-assembling a
/// `HeaderMap` around it to reach [`compress`] would be a copy per request to carry one `&str`.
fn compress_for(
    settings: &Settings,
    accept: Option<&str>,
    response_headers: &HeaderMap,
    content_type: Option<&str>,
    body: Bytes,
) -> Outcome {
    if !settings.enabled || body.len() < settings.min_length {
        return Outcome::Unchanged;
    }
    // Already encoded, or a window into a different representation: both would be made wrong
    // by compressing, not merely redundant.
    if response_headers.contains_key(CONTENT_ENCODING)
        || response_headers.contains_key(CONTENT_RANGE)
    {
        return Outcome::Unchanged;
    }
    if content_type.is_some_and(already_compressed) {
        return Outcome::Unchanged;
    }
    let Some(accept) = accept else {
        return Outcome::Unchanged;
    };

    let Some(encoding) = choose(settings, accept) else {
        return Outcome::Unchanged;
    };

    match encode(encoding, settings.level, &body) {
        // A compressor that makes the body larger has lost; sending the original is both
        // smaller and honest about what the client received.
        Some(compressed) if compressed.len() < body.len() => {
            Outcome::Compressed(compressed, encoding)
        }
        _ => Outcome::Unchanged,
    }
}

/// Compress an origin's answer **if it declared a length this server is willing to hold**.
///
/// # Why an origin needs its own entry point
///
/// [`compress`] needs the whole body, and a proxied response does not have one until it is read.
/// So the shape decides, and the only shape that can be compressed without breaking a promise is
/// one where the origin *measured itself*: a `200` with a `Content-Length` under `budget`.
///
/// - **A declared length over the budget is not touched.** Buffering 1 GB to save the client 300 KB
///   is the trade `stream_threshold_bytes` exists to refuse.
/// - **An unknown length is not touched.** A chunked `CSV` export, an SSE feed and a 1 GB download
///   all arrive as one, and reading them whole would convert a relay into an out-of-memory. A
///   response that cannot be compressed is the price of a response that arrives at all. This holds
///   even when `budget` is `0`: unlike a CGI backend, whose reader already has a bounded buffer, an
///   origin's body has no length to stop at, so "buffer everything" would mean "read an SSE feed
///   until the client gives up".
/// - **`budget = 0` buffers every *measured* answer**, however large. A deployment that wrote
///   `stream_threshold_bytes = 0` said it would rather have compression and a declared length than
///   unbounded downloads, which is the same statement the CGI path's `Relay::for_threshold` reads.
///
/// # What is not carried over
///
/// A `304` is refused by the status check, and a `204` carries no body to compress. A `HEAD` is the
/// one shape that *does* carry a non-zero `Content-Length` and no bytes: hyper reports the body it
/// is actually going to hand over, so the declared length and the size hint disagree and the
/// response is left alone rather than read. Buffering it would have produced zero bytes under the
/// origin's `Content-Length`, which is a truncated response this server created.
///
/// That same comparison is how "the origin declared a length" is checked against "the transport will
/// deliver one": a chunked answer has no `Content-Length` and is refused above, and an `Incoming`
/// whose hint is not exact is a stream however a header describes it. One comparison covers `HEAD`
/// and any other shape where the two disagree, without naming them.
///
/// A gRPC reply is refused by `content-type`, for the reason `already_compressed` states: its
/// encoding is negotiated inside the protocol, and a `Content-Encoding` this server chose would
/// describe the gRPC frames rather than the message they carry.
///
/// # The one failure that is reported
///
/// A body that stops arriving mid-stream is a `502` from the caller's side: the origin promised `n`
/// bytes and the connection failed before they were all sent, and compressing is the *only* reason
/// this server would have noticed — a streamed answer is the client's to interpret. Every other
/// reason to skip compression is silent, because a response that is not compressed is still a
/// correct response.
pub async fn compress_upstream(
    settings: &Settings,
    accept: Option<&str>,
    answer: volucer_upstream::UpstreamResponse,
    budget: usize,
) -> volucer_upstream::Result<volucer_upstream::UpstreamResponse> {
    use volucer_upstream::UpstreamResponse;

    if !settings.enabled {
        return Ok(answer);
    }
    // `status` is the origin's, after `translate_response` has dropped hop-by-hop headers.
    if !answer.status.is_success() {
        return Ok(answer);
    }
    if answer.headers.contains_key(CONTENT_ENCODING) || answer.headers.contains_key(CONTENT_RANGE) {
        return Ok(answer);
    }
    if content_type_of(&answer.headers).is_some_and(already_compressed) {
        return Ok(answer);
    }
    let Some(length) = answer.headers.get(CONTENT_LENGTH) else {
        return Ok(answer);
    };
    let Some(length) = length
        .to_str()
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
    else {
        return Ok(answer);
    };
    // A length this server is willing to hold, and one worth compressing at all. Both checks come
    // before the body is read, which is the point of taking them here.
    let over_budget = budget != 0 && length > budget;
    if over_budget || length < settings.min_length {
        return Ok(answer);
    }
    // A `HEAD` carries the length of a body that is not coming, so the two disagree and the answer
    // is refused here rather than read into zero bytes under the origin's `Content-Length`.
    if answer.body.size_hint().exact() != Some(length as u64) {
        return Ok(answer);
    }

    let UpstreamResponse {
        status,
        mut headers,
        extensions,
        body,
        version,
    } = answer;
    // **`collected` rather than `Bytes`, because a body can end with a trailer section.** A gRPC
    // outcome travels there and is already refused above by `content-type`, but nothing stops
    // another origin from using one — and `Bytes` has nowhere to put it, so swallowing the frames
    // would turn a response with trailers into a response without them. Detected after reading,
    // because an HTTP/2 origin may send trailers without declaring them in `Trailer`.
    let collected = body
        .collect()
        .await
        .map_err(|err| volucer_upstream::UpstreamError::Unreachable(err.to_string()))?;
    if collected.trailers().is_some() {
        // Handed back whole, uncompressed: the only way to keep the trailer section on this body
        // type is to leave the body as the collector produced it.
        return Ok(UpstreamResponse {
            status,
            headers,
            extensions,
            body: http_body_util::BodyExt::boxed_unsync(http_body_util::BodyExt::map_err(
                collected,
                std::io::Error::other,
            )),
            version,
        });
    }
    let body = collected.to_bytes();

    let outcome = compress_for(
        settings,
        accept,
        &headers,
        content_type_of(&headers),
        body.clone(),
    );
    match outcome {
        Outcome::Compressed(ref compressed, _encoding) => {
            // `apply` writes the encoding, the measured length and the `Vary` a cache needs. The
            // body was replaced wholesale, so the `Bytes` handle taken above is the last reference
            // to the original and the uncompressed payload is released here rather than living
            // beside the compressed one for the life of the response.
            apply(&mut headers, &outcome);
            let compressed = compressed.clone();
            drop(body);
            Ok(UpstreamResponse {
                status,
                headers,
                extensions,
                body: crate::listener::body_of(compressed),
                version,
            })
        }
        Outcome::Unchanged => Ok(UpstreamResponse {
            status,
            headers,
            extensions,
            body: crate::listener::body_of(body),
            version,
        }),
    }
}

/// The encoding to use, honouring `q`-values and the deployment's preference order.
///
/// `q=0` is a refusal, which is the part a naive `contains("gzip")` gets wrong: a client
/// sending `gzip;q=0, identity` must not be sent gzip. `*` is treated as accepting whatever
/// the deployment offers at that quality.
pub fn choose(settings: &Settings, accept: &str) -> Option<Encoding> {
    let mut best: Option<(f32, usize, Encoding)> = None;

    for (position, encoding) in settings.encodings.iter().enumerate() {
        let Some(encoding) = encoding else { continue };
        let Some(quality) = quality_of(accept, encoding.as_str()) else {
            continue;
        };
        if quality <= 0.0 {
            continue;
        }
        // Ties are broken by the deployment's order, so `encodings = ["gzip", "zstd"]` means
        // exactly that when a client accepts both equally. Comparing positions rather than the
        // encodings themselves avoids a second opinion about a preference already stated.
        let better = match best {
            None => true,
            Some((existing, existing_position, _)) => {
                quality > existing || (quality == existing && position < existing_position)
            }
        };
        if better {
            best = Some((quality, position, *encoding));
        }
    }

    best.map(|(_, _, encoding)| encoding)
}

/// The quality this `Accept-Encoding` value assigns to `name`, or `None` if absent.
///
/// A missing parameter means `q=1`, per RFC 9110. An explicit `*` entry is consulted when the
/// name itself is absent.
fn quality_of(accept: &str, name: &str) -> Option<f32> {
    let mut wildcard: Option<f32> = None;
    let mut exact: Option<f32> = None;

    for part in accept.split(',') {
        let mut fields = part.split(';');
        let token = fields.next().unwrap_or_default().trim();
        if token.is_empty() {
            continue;
        }
        let quality = fields
            .find_map(|field| {
                let field = field.trim();
                field
                    .strip_prefix("q=")
                    .or_else(|| field.strip_prefix("Q="))
                    .and_then(|value| value.trim().parse::<f32>().ok())
            })
            .unwrap_or(1.0);
        if token.eq_ignore_ascii_case(name) {
            exact = Some(quality);
        } else if token == "*" {
            wildcard = Some(quality);
        }
    }

    exact.or(wildcard)
}

/// Whether a media type is one that compression cannot help.
///
/// Not a blocklist of "bad" types: it is the set that is *already* entropy-coded, where the
/// only thing a second pass produces is CPU heat.
fn already_compressed(content_type: &str) -> bool {
    let media = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();

    media.starts_with("image/")
        && !matches!(
            media.as_str(),
            "image/svg+xml" | "image/x-icon" | "image/vnd.microsoft.icon"
        )
        || media.starts_with("video/")
        || media.starts_with("audio/")
        || media.starts_with("font/")
        || media == "application/zip"
        || media == "application/gzip"
        || media == "application/x-gzip"
        || media == "application/zstd"
        || media == "application/x-zstd"
        || media == "application/x-tar"
        || media == "application/x-7z-compressed"
        || media == "application/x-rar-compressed"
        || media == "application/pdf"
        || media == "application/wasm"
        || media == "application/grpc"
        || media.starts_with("application/grpc+")
}

/// Run the encoder. `None` means the encoder failed, which is never worth failing a request
/// over.
fn encode(encoding: Encoding, level: u32, body: &[u8]) -> Option<Bytes> {
    match encoding {
        Encoding::Gzip => {
            use flate2::{write::GzEncoder, Compression};
            let mut encoder = GzEncoder::new(
                Vec::with_capacity(body.len() / 2),
                Compression::new(level.clamp(1, 9)),
            );
            encoder.write_all(body).ok()?;
            encoder.finish().ok().map(Bytes::from)
        }
        Encoding::Zstd => {
            let mut compressor = zstd::bulk::Compressor::new(level.clamp(1, 19) as i32).ok()?;
            compressor
                .set_parameter(zstd::zstd_safe::CParameter::WindowLog(MAX_WINDOW_LOG))
                .ok()?;
            compressor.compress(body).ok().map(Bytes::from)
        }
    }
}

/// Apply the result of [`compress`] to the response headers.
///
/// `Content-Length` is replaced rather than removed: the length of the compressed body is
/// known, and a response with no length forces the client to read until the connection closes.
pub fn apply(headers: &mut HeaderMap, outcome: &Outcome) {
    let Outcome::Compressed(body, encoding) = outcome else {
        return;
    };
    headers.insert(
        CONTENT_ENCODING,
        HeaderValue::from_static(encoding.as_str()),
    );
    headers.insert(
        CONTENT_LENGTH,
        HeaderValue::from_str(&body.len().to_string()).expect("a decimal length is a valid value"),
    );
    // The same URL now answers differently by encoding, so a cache must key on it — without
    // this a proxy that stored the gzip answer could hand it to a client that cannot read it.
    append_vary(headers);
}

/// The `Vary` value a compressed response should carry, given the application's own headers.
///
/// Returned rather than inserted so the caller keeps its ordered list: a `HeaderMap` would
/// collapse anything the application repeated, which is the bug this shape avoids.
pub fn vary_value(existing: &[(hyper::header::HeaderName, HeaderValue)]) -> Option<HeaderValue> {
    let mut parts: Vec<String> = Vec::new();
    for (name, value) in existing {
        if *name != VARY {
            continue;
        }
        let Ok(text) = value.to_str() else { continue };
        if text.split(',').any(|part| part.trim() == "*") {
            // `Vary: *` already means "varies by everything"; a token would be noise.
            return None;
        }
        parts.push(text.to_string());
    }

    if parts.iter().any(|text| {
        text.split(',')
            .any(|p| p.trim().eq_ignore_ascii_case("accept-encoding"))
    }) {
        return None;
    }

    let combined = if parts.is_empty() {
        "accept-encoding".to_string()
    } else {
        format!("{}, accept-encoding", parts.join(", "))
    };
    HeaderValue::from_str(&combined).ok()
}

/// Add `accept-encoding` to `Vary`, preserving whatever the application already sent.
pub fn append_vary(headers: &mut HeaderMap) {
    let mut parts: Vec<String> = Vec::new();
    for value in headers.get_all(VARY) {
        let Ok(text) = value.to_str() else { continue };
        // A `Vary: *` already means "varies by everything"; adding a token would be noise.
        if text.split(',').any(|part| part.trim() == "*") {
            return;
        }
        if text
            .split(',')
            .any(|part| part.trim().eq_ignore_ascii_case("accept-encoding"))
        {
            return;
        }
        parts.push(text.to_string());
    }

    let combined = if parts.is_empty() {
        "accept-encoding".to_string()
    } else {
        format!("{}, accept-encoding", parts.join(", "))
    };
    if let Ok(value) = HeaderValue::from_str(&combined) {
        headers.remove(VARY);
        headers.insert(VARY, value);
    }
}

/// The content type a response advertised, for the "already compressed" test.
pub fn content_type_of(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_str(value).expect("a valid value"));
        }
        map
    }

    fn accepting(value: &str) -> HeaderMap {
        let mut map = HeaderMap::new();
        map.insert(
            ACCEPT_ENCODING,
            HeaderValue::from_str(value).expect("valid"),
        );
        map
    }

    fn enabled() -> Settings {
        Settings {
            enabled: true,
            ..Settings::default()
        }
    }

    #[test]
    fn q_zero_is_a_refusal_not_a_miss() {
        // The part a `contains("gzip")` check gets wrong, and the reason it matters: this
        // client has explicitly said it cannot accept gzip.
        assert_eq!(None, choose(&enabled(), "gzip;q=0"));
        assert_eq!(None, choose(&enabled(), "gzip;q=0, identity;q=1"));
        // And a different encoding still wins when it is acceptable.
        assert_eq!(
            Some(Encoding::Zstd),
            choose(&enabled(), "gzip;q=0, zstd;q=1")
        );
    }

    #[test]
    fn a_missing_quality_means_one() {
        assert_eq!(Some(Encoding::Gzip), choose(&enabled(), "gzip"));
        assert_eq!(Some(Encoding::Gzip), choose(&enabled(), "deflate, gzip"));
    }

    #[test]
    fn the_deployments_order_breaks_a_tie() {
        // Both acceptable at q=1: the configured order decides, so the answer is the same on
        // every request rather than whichever the parser happened to see first.
        let gzip_first = Settings {
            enabled: true,
            encodings: [Some(Encoding::Gzip), Some(Encoding::Zstd)],
            ..Settings::default()
        };
        let zstd_first = Settings {
            enabled: true,
            encodings: [Some(Encoding::Zstd), Some(Encoding::Gzip)],
            ..Settings::default()
        };
        assert_eq!(Some(Encoding::Gzip), choose(&gzip_first, "gzip, zstd"));
        assert_eq!(Some(Encoding::Zstd), choose(&zstd_first, "gzip, zstd"));
    }

    #[test]
    fn an_explicit_preference_beats_the_deployments_order() {
        // A client saying "zstd is better" is better informed about its own end than the
        // deployment is.
        assert_eq!(
            Some(Encoding::Zstd),
            choose(&enabled(), "gzip;q=0.5, zstd;q=1.0")
        );
        assert_eq!(
            Some(Encoding::Gzip),
            choose(&enabled(), "gzip;q=1.0, zstd;q=0.1")
        );
    }

    #[test]
    fn a_wildcard_accepts_what_the_deployment_offers() {
        assert_eq!(Some(Encoding::Gzip), choose(&enabled(), "*"));
        assert_eq!(None, choose(&enabled(), "*;q=0"));
    }

    #[test]
    fn an_encoding_the_deployment_does_not_offer_is_never_chosen() {
        let gzip_only = Settings {
            enabled: true,
            encodings: [Some(Encoding::Gzip), None],
            ..Settings::default()
        };
        assert_eq!(None, choose(&gzip_only, "zstd"));
        assert_eq!(Some(Encoding::Gzip), choose(&gzip_only, "zstd, gzip"));
    }

    #[test]
    fn the_threshold_is_what_stops_a_body_that_would_have_compressed() {
        // The isolation the end-to-end test cannot give: this body is highly compressible, so
        // the "did it actually get smaller" check would *accept* it. Only `min_length` can
        // refuse it, which makes the assertion a test of the threshold rather than of the
        // outcome. Removing the threshold makes this fail; removing the size check does not.
        let text = "aaaa".repeat(200); // 800 bytes: below the 1024 default, compresses well
        assert!(text.len() < MIN_LENGTH);
        assert!(
            encode(Encoding::Gzip, 6, text.as_bytes())
                .is_some_and(|compressed| compressed.len() < text.len()),
            "the fixture must be one that compression would otherwise accept"
        );

        let settings = enabled();
        let outcome = compress(
            &settings,
            &accepting("gzip"),
            &HeaderMap::new(),
            Some("text/plain"),
            Bytes::copy_from_slice(text.as_bytes()),
        );
        assert!(
            matches!(outcome, Outcome::Unchanged),
            "a body below min_length must be passed through even when it would shrink"
        );

        // And with the threshold lowered below it, the same body *is* compressed ? so the
        // refusal above came from the threshold and not from something else.
        let lowered = Settings {
            min_length: 100,
            ..enabled()
        };
        let outcome = compress(
            &lowered,
            &accepting("gzip"),
            &HeaderMap::new(),
            Some("text/plain"),
            Bytes::copy_from_slice(text.as_bytes()),
        );
        assert!(
            matches!(outcome, Outcome::Compressed(..)),
            "with a lower threshold the same body compresses"
        );
    }

    #[test]
    fn a_small_body_is_passed_through() {
        let body = Bytes::from_static(b"tiny");
        assert!(matches!(
            compress(
                &enabled(),
                &accepting("gzip"),
                &HeaderMap::new(),
                Some("text/html"),
                body
            ),
            Outcome::Unchanged
        ));
    }

    #[test]
    fn an_already_encoded_response_is_not_encoded_again() {
        let body = Bytes::from(vec![b'a'; 4096]);
        let response = headers(&[("content-encoding", "br")]);
        assert!(matches!(
            compress(
                &enabled(),
                &accepting("gzip"),
                &response,
                Some("text/html"),
                body
            ),
            Outcome::Unchanged
        ));
    }

    #[test]
    fn a_ranged_response_is_never_compressed() {
        // The bytes are a window into another representation; compressing them would describe
        // a representation the client did not ask for.
        let body = Bytes::from(vec![b'a'; 4096]);
        let response = headers(&[("content-range", "bytes 0-99/1000")]);
        assert!(matches!(
            compress(
                &enabled(),
                &accepting("gzip"),
                &response,
                Some("text/plain"),
                body
            ),
            Outcome::Unchanged
        ));
    }

    #[test]
    fn content_that_is_already_entropy_coded_is_skipped() {
        for media in [
            "image/png",
            "image/jpeg",
            "application/zip",
            "video/mp4",
            "font/woff2",
            "application/grpc",
            "application/grpc+proto",
        ] {
            assert!(already_compressed(media), "{media} should be skipped");
        }
        // The two that are text despite being images.
        for media in ["image/svg+xml", "text/html", "application/json"] {
            assert!(!already_compressed(media), "{media} should be compressed");
        }
        // Parameters must not defeat the test.
        assert!(already_compressed("image/png; charset=binary"));
    }

    #[test]
    fn compression_that_makes_a_body_larger_is_abandoned() {
        // 4 KiB of random bytes does not compress; the honest answer is the original.
        let mut state = 0x2545F491u32;
        let body: Vec<u8> = (0..4096)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state & 0xff) as u8
            })
            .collect();
        let outcome = compress(
            &enabled(),
            &accepting("gzip"),
            &HeaderMap::new(),
            Some("application/octet-stream"),
            Bytes::from(body),
        );
        if let Outcome::Compressed(compressed, _) = &outcome {
            panic!(
                "incompressible data must not be sent compressed ({} bytes)",
                compressed.len()
            );
        }
    }

    #[test]
    fn a_text_body_is_actually_smaller_and_round_trips() {
        let text = "hello volucer ".repeat(400);
        let original = Bytes::copy_from_slice(text.as_bytes());
        for encoding in [Encoding::Gzip, Encoding::Zstd] {
            let Some(compressed) = encode(encoding, 6, &original) else {
                panic!("{encoding:?} should encode");
            };
            assert!(
                compressed.len() < original.len(),
                "{encoding:?} should shrink repetitive text: {} vs {}",
                compressed.len(),
                original.len()
            );
            // Both arms produce `Option<Vec<u8>>`: the point is the bytes, and an encoder
            // that cannot be read back is a failure however the decoder reports it.
            let round_tripped: Option<Vec<u8>> = match encoding {
                Encoding::Gzip => {
                    use flate2::read::GzDecoder;
                    use std::io::Read;
                    let mut out = Vec::new();
                    GzDecoder::new(&compressed[..])
                        .read_to_end(&mut out)
                        .ok()
                        .map(|_| out)
                }
                Encoding::Zstd => zstd::stream::decode_all(&compressed[..]).ok(),
            };
            assert_eq!(
                Some(original.to_vec()),
                round_tripped,
                "{encoding:?} must round-trip the bytes exactly"
            );
        }
    }

    #[test]
    fn the_zstd_window_stays_within_what_a_browser_accepts() {
        // The production trap: a frame whose window exceeds 8 MiB is refused by browsers, and
        // it only shows up on large bodies. A 4 MiB body at the default level is enough to
        // produce a multi-byte window descriptor, so the header is parsed rather than assumed.
        let body = vec![b'a'; 4 * 1024 * 1024];
        let frame = encode(Encoding::Zstd, 6, &body).expect("zstd encodes");

        let descriptor = *frame.get(4).expect("a frame header");
        let single_segment = (descriptor >> 5) & 1 == 1;
        if single_segment {
            // Single-segment frames carry no window descriptor; the window is the content size,
            // and the body is under the limit by construction.
            assert!(body.len() <= 1 << MAX_WINDOW_LOG);
            return;
        }
        let fcs_flag = descriptor >> 6;
        let index = 5 + if fcs_flag == 0 { 1 } else { 0 };
        let window_descriptor = *frame.get(index).expect("a window descriptor");
        let window_log = 10 + (window_descriptor as u32 >> 3);
        assert!(
            window_log <= MAX_WINDOW_LOG,
            "zstd window_log {window_log} exceeds the browser limit of {MAX_WINDOW_LOG}"
        );
    }

    #[test]
    fn vary_is_appended_rather_than_replaced() {
        // An application that already varies by `cookie` must keep that, or a cache starts
        // serving one user's response to another.
        let mut response = headers(&[("vary", "cookie")]);
        apply(
            &mut response,
            &Outcome::Compressed(Bytes::new(), Encoding::Gzip),
        );
        let vary = response.get(VARY).unwrap().to_str().unwrap();
        // The exact string, not two `contains` checks: the order and the separator are part of
        // what a cache parses, so a test that only looks for words would pass on a malformed
        // value. The `replace` this used to wrap it in was a no-op that clippy caught.
        assert_eq!("cookie, accept-encoding", vary);
    }

    #[test]
    fn repeated_vary_lines_are_combined_rather_than_dropped() {
        let mut response = HeaderMap::new();
        response.append(VARY, HeaderValue::from_static("cookie"));
        response.append(VARY, HeaderValue::from_static("accept-language"));
        apply(
            &mut response,
            &Outcome::Compressed(Bytes::new(), Encoding::Gzip),
        );
        let vary: Vec<&str> = response
            .get_all(VARY)
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect();
        assert_eq!(vary, vec!["cookie, accept-language, accept-encoding"]);
    }

    #[test]
    fn vary_is_not_duplicated_or_added_to_a_wildcard() {
        let mut already = headers(&[("vary", "accept-encoding")]);
        apply(
            &mut already,
            &Outcome::Compressed(Bytes::new(), Encoding::Gzip),
        );
        assert_eq!("accept-encoding", already.get(VARY).unwrap());

        let mut star = headers(&[("vary", "*")]);
        apply(
            &mut star,
            &Outcome::Compressed(Bytes::new(), Encoding::Gzip),
        );
        assert_eq!("*", star.get(VARY).unwrap());
    }

    #[test]
    fn applying_the_outcome_sets_encoding_and_the_new_length() {
        let mut response = HeaderMap::new();
        let compressed = Bytes::from_static(b"12345");
        apply(
            &mut response,
            &Outcome::Compressed(compressed.clone(), Encoding::Zstd),
        );
        assert_eq!("zstd", response.get(CONTENT_ENCODING).unwrap());
        assert_eq!("5", response.get(CONTENT_LENGTH).unwrap());
        assert_eq!("accept-encoding", response.get(VARY).unwrap());
    }

    #[test]
    fn an_unchanged_outcome_touches_no_header() {
        let mut response = headers(&[("content-type", "text/html")]);
        let before = response.clone();
        apply(&mut response, &Outcome::Unchanged);
        assert_eq!(
            before, response,
            "a pass-through must not alter the response"
        );
    }

    #[test]
    fn disabled_means_disabled() {
        let body = Bytes::from(vec![b'a'; 100_000]);
        let settings = Settings {
            enabled: false,
            ..Settings::default()
        };
        assert!(matches!(
            compress(
                &settings,
                &accepting("gzip"),
                &HeaderMap::new(),
                Some("text/html"),
                body
            ),
            Outcome::Unchanged
        ));
    }

    /// One origin answer, built by hand so the decision can be asked of it directly.
    fn answer(headers: HeaderMap, body: Bytes) -> volucer_upstream::UpstreamResponse {
        volucer_upstream::UpstreamResponse {
            status: hyper::StatusCode::OK,
            headers,
            extensions: hyper::http::Extensions::new(),
            body: crate::listener::body_of(body),
            version: hyper::Version::HTTP_11,
        }
    }

    fn settled(
        settings: &Settings,
        answer: volucer_upstream::UpstreamResponse,
        budget: usize,
    ) -> volucer_upstream::UpstreamResponse {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(compress_upstream(settings, Some("gzip"), answer, budget))
            .expect("a body whose hint matches its header never fails")
    }

    /// A body the transport will not deliver whole is left alone, whatever its header says.
    ///
    /// The `HEAD` case, and the reason it is checked against the size hint rather than the method:
    /// hyper reports the body it is actually going to hand over, so a `HEAD` whose header promises
    /// 2000 bytes is a response whose two lengths disagree. Buffering it would produce zero bytes
    /// under a 2000-byte `Content-Length`, which is a truncated response this server created.
    #[test]
    fn a_declared_length_the_body_does_not_have_is_not_compressed() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("2000"));
        let settings = Settings {
            enabled: true,
            min_length: 0,
            ..Settings::default()
        };

        let out = settled(&settings, answer(headers, Bytes::new()), 1024 * 1024);
        assert!(
            out.headers.get(CONTENT_ENCODING).is_none(),
            "a body that will not arrive must not be described as compressed"
        );
        assert_eq!(
            out.headers.get(CONTENT_LENGTH).unwrap(),
            "2000",
            "and the origin's own length must survive untouched"
        );
    }

    /// A measured body under the budget is compressed, and the header block is rewritten.
    #[test]
    fn a_measured_body_is_compressed_within_the_budget() {
        let text = Bytes::from_static(b"volucer volucer volucer volucer volucer volucer");
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        headers.insert(
            CONTENT_LENGTH,
            HeaderValue::from_str(&text.len().to_string()).unwrap(),
        );
        let settings = Settings {
            enabled: true,
            min_length: 0,
            ..Settings::default()
        };

        let original = text.len();
        let out = settled(&settings, answer(headers, text), 1024 * 1024);
        assert_eq!(out.headers.get(CONTENT_ENCODING).unwrap(), "gzip");
        // `Content-Length` is the compressed measurement, not the origin's: the two cannot both be
        // right, and the wrong one desynchronises the connection.
        let declared: usize = out
            .headers
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
            .expect("a declared length");
        assert!(
            declared < original,
            "the declared length {declared} must be the compressed body's, not the origin's \
             {original}"
        );
    }

    /// **Nothing is compressed for a client that sent no `Accept-Encoding`.**
    ///
    /// The reason this is asserted here rather than only end to end: the value is taken from the
    /// header map *before* it moves into the outbound request, and a mistake in that plumbing would
    /// be invisible except as a body no client can decode.
    #[test]
    fn a_request_without_accept_encoding_gets_the_origins_bytes() {
        let text = Bytes::from_static(b"volucer volucer volucer volucer volucer volucer");
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        headers.insert(
            CONTENT_LENGTH,
            HeaderValue::from_str(&text.len().to_string()).unwrap(),
        );
        let settings = Settings {
            enabled: true,
            min_length: 0,
            ..Settings::default()
        };

        let out = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(compress_upstream(
                &settings,
                None,
                answer(headers, text),
                1024 * 1024,
            ))
            .expect("nothing fails");
        assert!(out.headers.get(CONTENT_ENCODING).is_none());
    }
}
