//! Canonical forms of a request path: the spellings a URL, a filesystem or an application can
//! resolve to the same resource.
//!
//! Two kinds of caller ask about a path, and they need different answers from the same facts:
//!
//! - **A route** decides which backend answers, so it matches the decoded, dot-resolved,
//!   separator-normalised path — the resource a script resolver or an application would act on.
//!   Case stays significant, as it is for nginx's locations: a route is a URL rule, not only a
//!   filesystem lookup. (`os_spellings` is what the script-dispatch guard uses on a
//!   case-insensitive filesystem, where the OS itself resolves a case variant.)
//! - **A protection** (`[server.basic_auth]`, `[server.path_access]`) over-matches every spelling
//!   it can, because asking for a password too often is an annoyance and asking too rarely is a
//!   disclosure. [`crate::pathscope::PathScope`] owns that policy; the spelling walk here is the
//!   one both share.
//!
//! Percent-decoding is applied **once**, and invalid escapes are left as written — the same rule
//! [`volucer-fcgi`]'s script resolver applies, because the two must not disagree about which file a
//! URL names.

use std::borrow::Cow;

/// The path part of a request target: no query, no fragment.
#[must_use]
pub fn path_of(target: &str) -> &str {
    target.split(['?', '#']).next().unwrap_or(target)
}

/// Percent-decode a URL path, borrowing it when there is nothing to decode.
///
/// Most requests contain no `%` at all, and copying the whole path to discover that is an
/// allocation per request for nothing.
///
/// Invalid escapes are left as-is rather than rejected: a stray `%` in a path is a request an
/// application can answer, not a reason to fail the whole request.
pub fn percent_decode(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    if !bytes.contains(&b'%') {
        return Cow::Borrowed(input);
    }

    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let byte = std::str::from_utf8(&bytes[index + 1..index + 3])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok());
            if let Some(byte) = byte {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    // `String::from_utf8` takes the buffer by value, so the common valid-UTF-8 case keeps the
    // allocation it already made instead of copying out of it.
    match String::from_utf8(out) {
        Ok(text) => Cow::Owned(text),
        Err(err) => Cow::Owned(String::from_utf8_lossy(err.as_bytes()).into_owned()),
    }
}

/// Whether a path has exactly one spelling, so that an exception can safely match it.
#[must_use]
pub fn is_plain(path: &str) -> bool {
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    if path.contains(['%', '\\', ':', ';', '~', '\0']) {
        return false;
    }
    // One trailing slash is allowed; an empty segment anywhere else is not.
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    rest.is_empty()
        || rest
            .split('/')
            .all(|part| !part.is_empty() && !part.ends_with(['.', ' ']))
}

/// One path as the two segment lists a server or an application might act on.
pub(crate) struct Spellings {
    /// With `..` applied, which is what a filesystem or a normalising proxy does.
    pub resolved: Vec<String>,
    /// With `..` kept, which is what an application matching the raw prefix sees.
    pub literal: Vec<String>,
}

/// The case-folded segment lists `[crate::pathscope::PathScope]` matches against.
pub(crate) fn segments(target: &str) -> Spellings {
    spellings(target, true)
}

/// Walk one path into its segments, case-folded or as written.
///
/// Every segment is decoded once (by [`percent_decode`]), split at a Windows stream suffix or a
/// NUL, stripped of the code points HFS+ ignores when comparing names, and trimmed of trailing dots
/// and spaces — the spellings a filesystem can resolve to one name. `..` pops the resolved list
/// (clamped at the root) and is kept in the literal list.
fn spellings(target: &str, fold: bool) -> Spellings {
    let decoded = percent_decode(path_of(target));
    // A `%3F` or `%23` is a query or fragment delimiter to the application once decoded, so the
    // path ends there. Without this, a route that cuts the canonical path at `?` and a protection
    // that does not would disagree about `/admin%3Fanything`.
    let decoded = decoded.split(['?', '#']).next().unwrap_or(&decoded);
    let mut resolved: Vec<String> = Vec::new();
    let mut literal: Vec<String> = Vec::new();

    for part in decoded.split(['/', '\\']) {
        // `name::$DATA` is `name` on NTFS, and a C string ends at a NUL.
        let part = part.split([':', '\0']).next().unwrap_or(part);
        // Code points HFS+ ignores when it compares names.
        let part: String = part
            .chars()
            .filter(|c| {
                !matches!(
                    c,
                    '\u{200c}'..='\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{206a}'..='\u{206f}'
                        | '\u{feff}'
                )
            })
            .collect();
        match part.trim_end_matches(' ') {
            "" | "." => continue,
            ".." => {
                resolved.pop();
                literal.push("..".to_string());
                continue;
            }
            _ => {}
        }
        let name = part.trim_end_matches(['.', ' ']);
        if name.is_empty() {
            continue;
        }
        if fold {
            // Upper then lower, so that `ſ` and the Kelvin sign fold the way a case-insensitive
            // filesystem folds them.
            let folded = name.to_uppercase().to_lowercase();
            resolved.push(folded.clone());
            literal.push(folded);
        } else {
            resolved.push(name.to_string());
            literal.push(name.to_string());
        }
    }

    Spellings { resolved, literal }
}

/// Whether `path` is already in the canonical route form, so the common case can borrow it.
///
/// The fast path is the ordinary request: ASCII, no escape or backslash or stream suffix, no empty
/// or dot segment, no trailing dot or space. Anything unusual takes the walk, which allocates.
fn is_canonical_fast(path: &str) -> bool {
    if path == "/" {
        return true;
    }
    if !path.starts_with('/') || !path.is_ascii() {
        return false;
    }
    let bytes = path.as_bytes();
    if bytes
        .iter()
        .any(|byte| matches!(byte, b'%' | b'\\' | b':' | 0))
    {
        return false;
    }
    let inner = &path[1..];
    let body = inner.strip_suffix('/').unwrap_or(inner);
    if body.is_empty() {
        // The root is `/`; `//` is not canonical.
        return false;
    }
    body.split('/').all(|part| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && !part.ends_with('.')
            && !part.ends_with(' ')
    })
}

/// The canonical route form of a request target: the decoded, dot-resolved, separator-normalised
/// path, without its query.
///
/// A route, its `rate_limit`, a redirect's `{rest}` and `strip_prefix` all compare against this
/// value, so every decision agrees with the path a script resolver or an application acts on.
/// Case is **not** folded: a route is a case-sensitive URL rule, as nginx's `location` is.
///
/// Ordinary paths are returned borrowed and untouched.
#[must_use]
pub fn canonical_path(target: &str) -> Cow<'_, str> {
    let path = path_of(target);
    if is_canonical_fast(path) {
        return Cow::Borrowed(path);
    }
    Cow::Owned(join(
        &spellings(path, false).resolved,
        has_trailing_separator(path),
    ))
}

/// The case-folded canonical form of `target`, for the script-dispatch guard on a case-insensitive
/// filesystem: the path the OS itself may resolve a differently-cased request to.
#[must_use]
pub fn folded_path(target: &str) -> String {
    let path = path_of(target);
    join(
        &spellings(path, true).resolved,
        has_trailing_separator(path),
    )
}

/// The spellings a route table must consider for a path the OS resolves.
///
/// Always the canonical path; on a case-insensitive filesystem also its case-folded form when the
/// two differ. The caller passes whether the filesystem ignores case (Windows and macOS by default),
/// which keeps this testable on every platform.
#[must_use]
pub fn os_spellings(target: &str, case_insensitive: bool) -> Vec<String> {
    let canonical = canonical_path(target).into_owned();
    let mut spellings = vec![canonical.clone()];
    if case_insensitive {
        let folded = folded_path(target);
        if folded != canonical {
            spellings.push(folded);
        }
    }
    spellings
}

/// Whether any segment of the canonical path is a Windows 8.3 short name (`ADMIN~1`).
///
/// A short name cannot be mapped to the long name by text alone, so a route decision that depends
/// on one is refused rather than guessed.
#[must_use]
pub fn has_short_name(target: &str) -> bool {
    spellings(target, false)
        .resolved
        .iter()
        .any(|part| is_short_name(part))
}

pub(crate) fn is_short_name(part: &str) -> bool {
    part.as_bytes()
        .windows(2)
        .any(|pair| pair[0] == b'~' && pair[1].is_ascii_digit())
}

fn has_trailing_separator(path: &str) -> bool {
    if path.ends_with('/') || path.ends_with('\\') {
        return true;
    }
    // `%2f` at the end decodes to a separator, and the resolved segments see it as one.
    path.contains('%') && percent_decode(path).ends_with(['/', '\\'])
}

fn join(resolved: &[String], trailing: bool) -> String {
    let capacity = resolved.iter().map(|part| part.len() + 1).sum::<usize>() + 1;
    let mut out = String::with_capacity(capacity);
    for part in resolved {
        out.push('/');
        out.push_str(part);
    }
    if out.is_empty() || trailing {
        out.push('/');
    }
    out
}

/// Percent-encode a decoded path so it is a valid URI path (`Location`, request target, backend
/// path).
///
/// Keeps the RFC 3986 `pchar` set plus `/`: letters, digits, `-._~`, sub-delims, `:` and `@`. Every
/// other byte, including `%`, a space and non-ASCII, is encoded with uppercase hex.
#[must_use]
pub fn percent_encode_path(path: &str) -> String {
    fn allowed(byte: u8) -> bool {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
                    | b'@'
                    | b'/'
            )
    }
    if path.bytes().all(allowed) {
        return path.to_string();
    }
    let mut out = String::with_capacity(path.len() + 8);
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in path.bytes() {
        if allowed(byte) {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[usize::from(byte >> 4)] as char);
            out.push(HEX[usize::from(byte & 0x0f)] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ordinary_path_is_borrowed_unchanged() {
        for path in ["/", "/uploads", "/uploads/shell.php", "/docs/", "/a/b/c"] {
            assert!(
                matches!(canonical_path(path), Cow::Borrowed(value) if value == path),
                "{path} is already canonical and must not allocate"
            );
        }
    }

    #[test]
    fn every_spelling_of_the_same_path_has_one_canonical_form() {
        for target in [
            "/uploads/shell.php",
            "/%75ploads/shell.php",
            "/uploads%2fshell.php",
            "/%75ploads%2fshell.php",
            "//uploads//shell.php",
            "/./uploads/./shell.php",
            "/public/../uploads/shell.php",
            "/public/%2e%2e/uploads/shell.php",
            "/../uploads/shell.php",
            "/uploads\\shell.php",
            "/uploads/shell.php%2e",
            "/uploads/shell.php.",
            "/uploads/shell.php::$DATA",
            "/uploads/shell.php%00",
            "/uploads%20/shell.php",
            "/uploads/shell.php?x=1",
            "/uploads/shell.php#frag",
            "/uploads/shell.php%3Fx=1",
            "/uploads/shell.php%23frag",
        ] {
            assert_eq!(
                canonical_path(target),
                "/uploads/shell.php",
                "{target} must canonicalise to the same path"
            );
        }
    }

    #[test]
    fn a_trailing_slash_and_a_different_case_are_kept() {
        assert_eq!(canonical_path("/docs/"), "/docs/");
        assert_eq!(canonical_path("/docs%2f"), "/docs/");
        assert_eq!(canonical_path("/Uploads/Shell.PHP"), "/Uploads/Shell.PHP");
        assert_eq!(canonical_path("/"), "/");
        assert_eq!(canonical_path("//"), "/");
        assert_eq!(canonical_path("/."), "/");
        assert_eq!(canonical_path("/a/.."), "/");
    }

    #[test]
    fn the_folded_form_is_the_case_folded_canonical_path() {
        assert_eq!(folded_path("/Uploads/Shell.PHP"), "/uploads/shell.php");
        assert_eq!(folded_path("/%75ploads/Shell.php"), "/uploads/shell.php");
        assert_eq!(folded_path("/docs/"), "/docs/");
        assert_eq!(os_spellings("/Uploads/x", false), vec!["/Uploads/x"]);
        assert_eq!(
            os_spellings("/Uploads/x", true),
            vec!["/Uploads/x", "/uploads/x"]
        );
        // Nothing to add when the two spellings already agree.
        assert_eq!(os_spellings("/uploads/x", true), vec!["/uploads/x"]);
    }

    #[test]
    fn a_short_name_segment_is_detected() {
        assert!(has_short_name("/ADMIN~1/secret.txt"));
        assert!(!has_short_name("/admin/secret.txt"));
        assert!(!has_short_name("/version~x/file"));
    }

    #[test]
    fn percent_encoding_keeps_path_characters_and_encodes_the_rest() {
        assert_eq!(percent_encode_path("/api/send"), "/api/send");
        assert_eq!(percent_encode_path("/a b"), "/a%20b");
        assert_eq!(percent_encode_path("/100%25/x"), "/100%2525/x");
        assert_eq!(percent_encode_path("/a#b"), "/a%23b");
        assert_eq!(percent_encode_path("/a?b"), "/a%3Fb");
        assert_eq!(percent_encode_path("/caf\u{e9}"), "/caf%C3%A9");
    }

    #[test]
    fn a_plain_path_is_what_has_exactly_one_spelling() {
        assert!(is_plain("/health"));
        assert!(is_plain("/health/"));
        assert!(is_plain("/"));
        for target in [
            "/%68ealth",
            "//health",
            "/health/../admin",
            "/health\\..\\admin",
            "/health./x",
            "/health;x",
            "/health::$DATA",
        ] {
            assert!(!is_plain(target), "{target} is not plain");
        }
    }
}
