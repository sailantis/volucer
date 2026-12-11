//! How a request becomes a module request: the CGI environment, mapped onto the ABI.
//!
//! # Why this is separate from the pool and from the module
//!
//! Three different things meet in a request and each one is checked independently:
//!
//! - the **environment** is `(Vec<u8>, Vec<u8>)` pairs, because that is what FastCGI carries and what a
//!   header value may legitimately be;
//! - the **ABI** takes `&str`, because it is a C ABI and its lengths are byte counts;
//! - PHP's own `$_SERVER` is a string map, so a name or a value that is not UTF-8 has no
//!   representation in the language at all.
//!
//! A lossy conversion anywhere in that chain loses the fact that it lost something. This module is
//! where the lossy step is named and where its consequence is decided, so the pool does not have to
//! think about it and the module never has to guess.
//!
//! Nothing here is PHP-specific: it is the CGI convention every language module receives, and which
//! interpreter reads which variable is the module's business.

use volucer_fcgi::Request;

/// A request's CGI entries that the ABI cannot carry, and what to do about them.
///
/// Kept as a count rather than logged per request: a deployment that sends one non-UTF-8 header sends
/// it on every request, and a log line per request is how a log becomes useless.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Dropped {
    /// Entries whose name or value was not UTF-8, or whose name was empty, and which therefore never
    /// reached the interpreter.
    pub unusable: usize,
    /// Entries whose name or value contained a NUL, which a C string cannot carry.
    pub nul: usize,
}

impl Dropped {
    /// How many entries were lost.
    #[must_use]
    pub fn total(self) -> usize {
        self.unusable + self.nul
    }

    /// Whether nothing was lost.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.total() == 0
    }
}

/// The entries a module request may carry, and what was lost converting them.
///
/// Borrowed rather than owned: the request's own buffers are alive for the whole call, so copying them
/// into `String`s would be one allocation per entry for nothing.
pub type Pairs<'a> = (Vec<(&'a str, &'a str)>, Dropped);

/// Convert a CGI environment into the pairs the ABI takes.
///
/// # What is deliberately *not* dropped
///
/// An entry with an empty value is kept. `HTTP_X_EMPTY: ""` is a header the client sent, and a module
/// that told its interpreter the header was absent would be answering a different request than the one
/// that arrived. An entry with an empty *name* is dropped, because a C header array cannot express one
/// and no reader could find it.
#[must_use]
pub fn pairs(params: &[(Vec<u8>, Vec<u8>)]) -> Pairs<'_> {
    let mut dropped = Dropped::default();
    let mut out = Vec::with_capacity(params.len());
    for (name, value) in params {
        let (Ok(name), Ok(value)) = (std::str::from_utf8(name), std::str::from_utf8(value)) else {
            dropped.unusable += 1;
            continue;
        };
        if name.is_empty() {
            dropped.unusable += 1;
            continue;
        }
        // A NUL cannot cross a C string, so it is counted rather than truncated: a name or value that
        // became something else would be a variable the application reads under the wrong name.
        if name.contains('\0') || value.contains('\0') {
            dropped.nul += 1;
            continue;
        }
        out.push((name, value));
    }
    (out, dropped)
}

/// The CGI variable a request's script path arrives in.
///
/// One name, spelled once, because two places read it: this pool chooses the script to execute from it,
/// and the module is told the same path. A second spelling is how a deployment ends up executing a
/// script nobody routed to.
pub const SCRIPT_FILENAME: &str = "SCRIPT_FILENAME";

/// The request's script path, as the environment states it.
///
/// `None` when the variable is absent, not UTF-8, or empty — three cases the pool does not distinguish,
/// because all three mean the same thing to it: there is no script to execute, and a request without one
/// is a refusal rather than a call.
#[must_use]
pub fn script_filename(request: &Request) -> Option<&str> {
    request
        .params
        .iter()
        .find(|(name, _)| name.as_slice() == SCRIPT_FILENAME.as_bytes())
        .and_then(|(_, value)| std::str::from_utf8(value).ok())
        .filter(|value| !value.is_empty())
}

/// One CGI variable's value, as UTF-8.
///
/// Used for the four values the ABI has a *field* for rather than a pair slot — method, URI, query and
/// content type — because those are not merely passed to the interpreter: the module builds its own
/// request state from them.
#[must_use]
pub fn value<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request
        .params
        .iter()
        .find(|(key, _)| key.as_slice() == name.as_bytes())
        .and_then(|(_, value)| std::str::from_utf8(value).ok())
}

/// The `Content-Type` header's value.
///
/// Its own function because it is the one header the ABI gives a field to, and the one whose *absence*
/// is meaningful: a request with a body and no content type is parsed differently from one with an empty
/// content type, so `None` and `Some("")` must not be conflated.
#[must_use]
pub fn content_type(request: &Request) -> Option<&str> {
    value(request, "CONTENT_TYPE")
}

/// The raw `Cookie` header, as the interpreter wants it.
///
/// The whole header rather than one cookie, because the interpreter parses it: splitting here would be
/// this server implementing a cookie grammar it then has to keep in step with the language's.
#[must_use]
pub fn cookie(request: &Request) -> Option<&str> {
    value(request, "HTTP_COOKIE")
}

/// The path, split from the query string exactly as CGI does.
///
/// `REQUEST_URI` carries both, which is why the ABI has two fields and this is the one place the split
/// lives. A `REQUEST_URI` that is absent or not UTF-8 gives an empty path rather than a guess: the
/// interpreter decides what an empty URI means, and inventing `/` here would serve a different request.
#[must_use]
pub fn uri_and_query(request: &Request) -> (&str, &str) {
    let Some(uri) = value(request, "REQUEST_URI").or_else(|| value(request, "PATH_INFO")) else {
        return ("", "");
    };
    match uri.split_once('?') {
        Some((path, query)) => (path, query),
        None => (uri, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cgi(params: &[(&str, &str)]) -> Request {
        Request {
            params: params
                .iter()
                .map(|(name, value)| (name.as_bytes().to_vec(), value.as_bytes().to_vec()))
                .collect(),
            ..Request::default()
        }
    }

    #[test]
    fn utf8_entries_cross_unchanged() {
        let req = cgi(&[("REQUEST_METHOD", "GET"), ("HTTP_HOST", "example.test")]);
        let (pairs, dropped) = pairs(&req.params);
        assert!(dropped.is_empty());
        assert_eq!(
            pairs,
            vec![("REQUEST_METHOD", "GET"), ("HTTP_HOST", "example.test")]
        );
    }

    #[test]
    fn a_non_utf8_value_is_counted_rather_than_replaced() {
        // Replacing it would be the quiet failure: the application would see a `Host` header it was
        // never sent, and nothing anywhere would say a conversion had happened.
        let mut req = cgi(&[("HTTP_HOST", "ok")]);
        req.params.push((b"HTTP_X_RAW".to_vec(), vec![0xff, 0xfe]));
        let (pairs, dropped) = pairs(&req.params);
        assert_eq!(pairs.len(), 1);
        assert_eq!(dropped.unusable, 1);
    }

    #[test]
    fn an_empty_value_is_kept_and_an_empty_name_is_not() {
        let req = cgi(&[("HTTP_X_EMPTY", ""), ("", "value")]);
        let (pairs, dropped) = pairs(&req.params);
        assert_eq!(pairs, vec![("HTTP_X_EMPTY", "")]);
        assert_eq!(dropped.unusable, 1);
    }

    #[test]
    fn the_script_is_read_from_the_cgi_variable() {
        let req = cgi(&[("SCRIPT_FILENAME", "/srv/app/index.php")]);
        assert_eq!(script_filename(&req), Some("/srv/app/index.php"));

        let empty = cgi(&[("SCRIPT_FILENAME", "")]);
        assert_eq!(script_filename(&empty), None);

        let absent = cgi(&[("PATH_INFO", "/index.php")]);
        assert_eq!(script_filename(&absent), None);
    }

    #[test]
    fn the_uri_is_split_from_its_query_string() {
        let with_query = cgi(&[("REQUEST_URI", "/search?q=one&page=2")]);
        assert_eq!(uri_and_query(&with_query), ("/search", "q=one&page=2"));

        let without = cgi(&[("REQUEST_URI", "/index.php")]);
        assert_eq!(uri_and_query(&without), ("/index.php", ""));

        // A `?` with nothing after it is still a query separator, and `query` is then empty rather
        // than absent — which is what CGI says and what a framework distinguishes.
        let bare = cgi(&[("REQUEST_URI", "/index.php?")]);
        assert_eq!(uri_and_query(&bare), ("/index.php", ""));

        // A query string containing a `?` splits at the first one. `a=1?b=2` is a value with a
        // question mark in it, not a second query.
        let embedded = cgi(&[("REQUEST_URI", "/x?a=1?b=2")]);
        assert_eq!(uri_and_query(&embedded), ("/x", "a=1?b=2"));

        let absent = cgi(&[]);
        assert_eq!(uri_and_query(&absent), ("", ""));
    }

    #[test]
    fn an_absent_content_type_is_distinct_from_an_empty_one() {
        // The ABI gives `Content-Type` a field, and NULL there means "no body to parse". A module that
        // received `Some("")` for an absent header would tell its interpreter the req is an empty
        // typed body, which parses differently.
        let absent = cgi(&[("REQUEST_METHOD", "POST")]);
        assert_eq!(content_type(&absent), None);

        let empty = cgi(&[("CONTENT_TYPE", "")]);
        assert_eq!(content_type(&empty), Some(""));

        let typed = cgi(&[("CONTENT_TYPE", "application/json")]);
        assert_eq!(content_type(&typed), Some("application/json"));
    }

    #[test]
    fn the_cookie_header_is_passed_whole() {
        let req = cgi(&[("HTTP_COOKIE", "a=1; b=2")]);
        assert_eq!(cookie(&req), Some("a=1; b=2"));

        assert_eq!(cookie(&cgi(&[])), None);
    }
}
