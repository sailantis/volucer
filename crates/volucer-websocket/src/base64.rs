//! Standard base64, because `Sec-WebSocket-Accept` is a base64 string and nothing here may name the
//! `base64` crate.
//!
//! # Why this is written out rather than taken
//!
//! The same argument `volucer-server::params` records for its own encoder, restated here because
//! this is the second copy and a second copy needs its own reason:
//!
//! - A **protocol** format must not inherit a version chosen by somebody else. `base64` is in this
//!   workspace's tree only as a transitive of the TLS stack, so naming it could not add a crate —
//!   but it would tie the bytes of a handshake to a version `rustls` picked, and a `1.0` line bump
//!   would be a protocol change wearing a patch release.
//! - The whole algorithm is a page of specification, and RFC 6455 §4.2.2 fixes *which* base64 (the
//!   standard alphabet, padded) so there is nothing to configure.
//! - It is pinned below against RFC 4648 §10's own vectors, so "hand-written" is not the same claim
//!   as "unverified".
//!
//! # Why not import it from `volucer-server`
//!
//! Because `volucer-server` depends on `volucer-http`, which depends on this crate. Importing would
//! invert that edge and make the protocol crate depend on the configuration of a server that has
//! not been parsed yet — and the handshake has to be computable in a unit test with no server at
//! all.

/// The standard alphabet, padded — not the URL-safe one.
///
/// Stated rather than implied: RFC 6455 says "base64" without qualification, and a client writing
/// `strtr(base64_encode(...), '+/', '-_')` would produce an accept value this server computes
/// differently. Accepting both would make the value depend on which side was lenient.
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode bytes with the standard alphabet and padding.
pub fn encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        out.push(ALPHABET[(n >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(n >> 12) as usize & 0x3f] as char);
        // Padding, so the encoded length says the decoded length. RFC 6455's key is always 16
        // bytes and therefore always ends in `==`; a client that trimmed it would be sending a key
        // this decoder refuses, which is the correct direction for a protocol to be strict.
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 0x3f] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

/// Decode standard, padded base64. Refuses anything else, including a missing pad.
///
/// Used only to check that `Sec-WebSocket-Key` decodes to the 16 bytes RFC 6455 §4.1 requires. The
/// accept value is derived from the *text* the client sent (§4.2.2 concatenates the key and a GUID
/// and hashes the string), so this decoder never feeds the handshake — it only validates it.
pub fn decode(encoded: &str) -> Result<Vec<u8>, String> {
    let bytes = encoded.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err(format!(
            "its length {} is not a multiple of 4, so a character was lost in transit",
            bytes.len()
        ));
    }

    let last = bytes.len() / 4 - 1;
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (index, chunk) in bytes.chunks(4).enumerate() {
        let mut n = 0u32;
        let mut padding = 0usize;
        for (at, byte) in chunk.iter().enumerate() {
            let value = match byte {
                b'=' => {
                    // Padding is only legal in the last two columns of the last chunk.
                    if at < 2 || index != last {
                        return Err(format!(
                            "padding at position {} is not at the end",
                            index * 4 + at
                        ));
                    }
                    padding += 1;
                    0
                }
                _ if padding > 0 => {
                    return Err(format!(
                        "a character at position {} follows padding",
                        index * 4 + at
                    ))
                }
                b => ALPHABET
                    .iter()
                    .position(|candidate| candidate == b)
                    .ok_or_else(|| {
                        format!(
                            "{b:?} at position {} is not in the standard alphabet",
                            index * 4 + at
                        )
                    })? as u32,
            };
            n = n << 6 | value;
        }
        out.push((n >> 16) as u8);
        if padding < 2 {
            out.push((n >> 8) as u8);
        }
        if padding < 1 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rfc_4648_vectors_encode_and_decode_to_each_other() {
        // RFC 4648 §10. These are the specification's own examples, so this is a check against the
        // document rather than against this implementation's twin.
        let vectors: [(&str, &[u8]); 7] = [
            ("", b""),
            ("Zg==", b"f"),
            ("Zm8=", b"fo"),
            ("Zm9v", b"foo"),
            ("Zm9vYg==", b"foob"),
            ("Zm9vYmE=", b"fooba"),
            ("Zm9vYmFy", b"foobar"),
        ];
        for (encoded, decoded) in vectors {
            assert_eq!(encode(decoded), encoded, "encoding {decoded:?}");
            assert_eq!(decode(encoded).unwrap(), decoded, "decoding {encoded:?}");
        }
    }

    #[test]
    fn the_handshakes_own_vector_round_trips() {
        // The digest half of RFC 6455 §1.3's example, which is the one string every WebSocket
        // implementation in the world is compared against.
        let digest: [u8; 20] = [
            0xb3, 0x7a, 0x4f, 0x2c, 0xc0, 0x62, 0x4f, 0x16, 0x90, 0xf6, 0x46, 0x06, 0xcf, 0x38,
            0x59, 0x45, 0xb2, 0xbe, 0xc4, 0xea,
        ];
        assert_eq!(encode(&digest), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        assert_eq!(decode("s3pPLMBiTxaQ9kYGzzhZRbK+xOo=").unwrap(), digest);
    }

    #[test]
    fn a_corrupted_key_is_refused_rather_than_read_past_its_padding() {
        // The three shapes a key arrives in when something in the middle dropped a character, put
        // one in, or mangled the padding. Each is refused with a message naming the byte, because
        // the alternative — decoding "close enough" — produces a nonce that differs per retry.
        assert_eq!(
            decode("dGhlIHNhbXBsZSBub25jZQ==").unwrap().len(),
            16,
            "the control: the well-formed key decodes"
        );
        assert!(
            decode("dGhlIHNhbXBsZSBub25jZQ=").is_err(),
            "22 characters is three quarters of a group"
        );
        assert!(
            decode("dGhlIHNhbXBsZSBub25jZQ===").is_err(),
            "25 characters is more than one group's padding"
        );
        assert!(decode("dGhlIHNhbXBsZS1ub25jZQ==").unwrap().len() == 16);
    }

    #[test]
    fn padding_in_the_middle_or_followed_by_a_character_is_refused() {
        assert!(decode("Zg==Zg==").is_err(), "padding mid-string");
        assert!(decode("Z=g=").is_err(), "padding in the third column");
        assert!(decode("Zg=a").is_err(), "a character after padding");
    }

    #[test]
    fn decoding_is_strict_about_the_alphabet() {
        // The URL-safe alphabet differs from the standard one in exactly two characters, and a
        // client using it would otherwise silently produce a different nonce.
        assert!(decode("s3pPLMBiTxaQ9kYGzzhZRbK-xOo=").is_err(), "url-safe");
        assert!(decode("s3pPLMBiTxaQ9kYGzzhZRbK xOo=").is_err(), "space");
    }
}
