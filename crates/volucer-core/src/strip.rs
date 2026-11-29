//! Dropping the headers a client may not assert, on the way to a backend.
//!
//! # The defect this closes
//!
//! An address header is a *claim*. `X-Forwarded-For` is appended to by each hop so an origin can
//! walk it right to left, but an origin with no proxy setting of its own reads the **first**
//! element — which is whatever the client wrote. The same is true of every vendor header in the
//! family: `CF-Connecting-IP`, `True-Client-IP`, `Fastly-Client-IP`. All of them are the truth
//! behind the edge that sets them and a fabrication from a client that sends one directly, and an
//! application that prefers any of them over the address this server resolved is spoofable unless
//! the values are removed *before* the backend sees the request.
//!
//! That makes this a removal list rather than a validation: there is no value a client could send
//! that makes its claim acceptable, so the answer is never "reject this value", it is "this name is
//! not the client's to set".
//!
//! # Why the rule is here and not in each front-end
//!
//! Two front-ends reach four backend kinds, and one of them spells a header `x-forwarded-for` while
//! the other spells it `HTTP_X_FORWARDED_FOR`. Applying the list in three places would be three
//! chances for a deployment to have one protocol that strips and one that does not — and the
//! divergence is invisible, because the request that arrives with an un-stripped header is answered
//! normally. One comparison, driven from one list, is what makes "stripped" mean the same thing on
//! every path.
//!
//! The comparison is ASCII case-insensitive, which is what a header name is (RFC 9110 §5.1). It is
//! done per name rather than by folding both lists once, because the list is a handful of entries
//! and folding a `String` per request per backend would be an allocation on a path that can avoid
//! one.

/// Whether a client's value for `name` must not reach a backend.
///
/// `stripped` is compared case-insensitively and may contain duplicates; both are the caller's
/// business rather than something worth normalising per request.
pub fn is_stripped(name: &str, stripped: &[String]) -> bool {
    stripped
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(name))
}

/// Remove a name from a CGI-shaped header list, keeping the order of the rest.
///
/// See [`remove_from_params`] for the shape this expects.
pub fn retain_unstripped(headers: &mut Vec<(String, String)>, stripped: &[String]) -> usize {
    if stripped.is_empty() {
        return 0;
    }
    let before = headers.len();
    headers.retain(|(name, _)| !is_stripped(name, stripped));
    before - headers.len()
}

/// The request-header name a CGI param exposes, or `None` when the param is not one.
///
/// The inverse of the mapping a CGI environment applies on the way out: `HTTP_` followed by the
/// name upper-cased with `-` replaced by `_`. Returned in the `X-Forwarded-For` spelling, because
/// that is what a configuration names and only the dash-versus-underscore difference is left for
/// [`is_stripped`]'s case-insensitive comparison to absorb.
///
/// **Only `HTTP_`-prefixed params are request headers.** `REMOTE_ADDR`, `SERVER_NAME` and the rest
/// of the environment are the server's own statements, not a client's claims, so a header list
/// cannot mean one of those — and `HTTP_CONTENT_TYPE` is deliberately not a request header either,
/// because a CGI environment carries `CONTENT_TYPE` from the body and an `HTTP_`-prefixed copy is
/// an artefact of a front-end that relayed a header it should not have.
///
/// One implementation for both front-ends: the HTTP one builds the same environment from a
/// `HeaderMap`, so a second copy of this translation would be a second chance to invert it wrongly
/// on one protocol only.
pub fn cgi_header_name(key: &[u8]) -> Option<String> {
    let rest = key.strip_prefix(b"HTTP_")?;
    Some(String::from_utf8_lossy(rest).replace('_', "-"))
}

/// Remove the names a client may not assert from a `PARAMS` list, in the CGI spelling.
///
/// The front-end's own variables are untouched: [`cgi_header_name`] answers `None` for them, and the
/// predicate is written so that "not a request header" means "keep".
///
/// Returns how many names were removed, for the debug line that reports it.
pub fn remove_from_params(params: &mut Vec<(Vec<u8>, Vec<u8>)>, stripped: &[String]) -> usize {
    if stripped.is_empty() {
        return 0;
    }
    let before = params.len();
    params.retain(|(key, _)| match cgi_header_name(key) {
        Some(exposed) => !is_stripped(&exposed, stripped),
        None => true,
    });
    before - params.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn a_name_is_matched_regardless_of_how_either_side_spells_it() {
        // The two front-ends spell one header differently — `x-forwarded-for` over HTTP and
        // `X-Forwarded-For` in the configuration — so a case-sensitive comparison would strip on one
        // protocol and not the other, which is the divergence this module exists to prevent.
        let stripped = names(&["CF-Connecting-IP"]);
        assert!(is_stripped("cf-connecting-ip", &stripped));
        assert!(is_stripped("CF-Connecting-Ip", &stripped));
        assert!(!is_stripped("x-real-ip", &stripped));
    }

    #[test]
    fn an_empty_list_strips_nothing_and_costs_one_length_check() {
        let mut headers = vec![
            ("X-Forwarded-For".to_string(), "1.2.3.4".to_string()),
            ("Accept".to_string(), "*/*".to_string()),
        ];
        assert_eq!(retain_unstripped(&mut headers, &[]), 0);
        assert_eq!(headers.len(), 2);
    }

    #[test]
    fn the_surviving_headers_keep_their_order() {
        // A CGI environment is built by walking this list, and a backend that reads two headers in
        // the order they arrived is entitled to keep doing so. Removal must not sort or reorder.
        let mut headers = vec![
            ("A".to_string(), "1".to_string()),
            ("X-Real-Ip".to_string(), "10.0.0.1".to_string()),
            ("B".to_string(), "2".to_string()),
            ("X-Forwarded-For".to_string(), "10.0.0.1".to_string()),
            ("C".to_string(), "3".to_string()),
        ];
        let removed = retain_unstripped(&mut headers, &names(&["X-Real-Ip", "x-forwarded-for"]));
        assert_eq!(removed, 2);
        let kept: Vec<&str> = headers.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(kept, ["A", "B", "C"]);
    }

    #[test]
    fn every_spelling_of_a_repeated_header_is_removed() {
        // `HeaderMap` is a multimap and a CGI request can carry the same field twice, so a rule that
        // removed the first occurrence would leave the client's second claim in place.
        let mut headers = vec![
            ("X-Forwarded-For".to_string(), "1.2.3.4".to_string()),
            ("x-forwarded-for".to_string(), "5.6.7.8".to_string()),
        ];
        assert_eq!(
            retain_unstripped(&mut headers, &names(&["X-Forwarded-For"])),
            2
        );
        assert!(headers.is_empty());
    }
}
