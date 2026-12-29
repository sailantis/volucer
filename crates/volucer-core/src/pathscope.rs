//! Which URL paths a protection applies to: `[server.basic_auth]` and `[server.path_access]`.
//!
//! # Why this is not the route matcher
//!
//! A route compares the **raw** path, because what it decides is which backend answers. A protection
//! cannot: the file that gets served or run is chosen after percent-decoding, on filesystems that may
//! ignore case, and by applications that read a path their own way. A rule that only matched the raw
//! text would ask for a password at `/admin` and hand the same resource over at `/%61dmin`.
//!
//! # The two directions are deliberately unequal
//!
//! - `paths` (what is protected) **over-matches**. Every spelling that could reach the protected
//!   resource is covered, on every platform, so one configuration protects the same URLs wherever it
//!   runs. Asking for a password too often is an annoyance; asking too rarely is a disclosure.
//! - `except` (what is let through) **under-matches**. It applies only to a path that is already in
//!   its plainest spelling and matches case-sensitively. Anything unusual stays protected.
//!
//! # What this cannot see
//!
//! It guards URLs. An application that routes on a query parameter (`/?page=admin`) or serves one
//! resource under two URLs is outside what a path rule can express, and so is a single file that also
//! has a second name: a directory index (`/admin/index.html` is also `/admin/`) or a precompressed
//! variant (`report.pdf.gz`). Protect directories rather than files.

use crate::script::ScriptExtensions;

/// The paths one protection covers, and the ones it lets through.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PathScope {
    /// Canonical segment lists. Empty means every path.
    paths: Vec<Vec<String>>,
    /// Exact prefixes, without a trailing slash.
    except: Vec<String>,
}

impl PathScope {
    /// Build a scope from the configuration's two lists.
    ///
    /// `where_` is the table the lists were written in, so a refusal names the line to fix.
    pub fn new(paths: &[String], except: &[String], where_: &str) -> Result<Self, String> {
        let mut covered = Vec::with_capacity(paths.len());
        for path in paths {
            check_entry(path, &format!("{where_}.paths"))?;
            if !path.is_ascii() {
                return Err(format!(
                    "{where_}.paths: {path:?} is not ASCII. Filesystems compare non-ASCII names by \
                     their own case and composition rules, which this cannot reproduce, so protect \
                     an ASCII parent directory instead"
                ));
            }
            if path.split('/').any(|segment| segment == "..") {
                return Err(format!("{where_}.paths: {path:?} contains `..`"));
            }
            covered.push(segments(path).resolved);
        }

        let mut exempt = Vec::with_capacity(except.len());
        for path in except {
            check_entry(path, &format!("{where_}.except"))?;
            if !is_plain(path) {
                return Err(format!(
                    "{where_}.except: {path:?} is not a plain path. An exception only applies to a \
                     request spelled the plain way, so this one could never apply"
                ));
            }
            let trimmed = path.trim_end_matches('/');
            if trimmed.is_empty() {
                return Err(format!(
                    "{where_}.except: {path:?} would let every path through; remove the table \
                     instead"
                ));
            }
            exempt.push(trimmed.to_string());
        }

        Ok(PathScope {
            paths: covered,
            except: exempt,
        })
    }

    /// Whether this scope covers every path, apart from the exceptions.
    #[must_use]
    pub fn is_whole_site(&self) -> bool {
        self.paths.is_empty()
    }

    /// Whether a request for `target` (path, optionally with a query) is covered.
    ///
    /// `scripts` is the site's script extensions: an application behind `/index.php/admin` sees
    /// `/admin`, so what follows a script segment is tested as a path of its own.
    #[must_use]
    pub fn covers(&self, target: &str, scripts: &ScriptExtensions) -> bool {
        self.covers_any(target, &[], scripts)
    }

    /// [`PathScope::covers`], where a front end also knows other spellings of the same request.
    ///
    /// Behind `nginx` the script and `PATH_INFO` can differ from the request URI after a rewrite, so
    /// any of them being covered covers the request. Only `target`, the client's own URI, can claim
    /// an exception.
    #[must_use]
    pub fn covers_any(&self, target: &str, others: &[&str], scripts: &ScriptExtensions) -> bool {
        if self.is_exempt(target) {
            return false;
        }
        self.paths.is_empty()
            || std::iter::once(target)
                .chain(others.iter().copied())
                .any(|path| self.matches(path, scripts))
    }

    fn is_exempt(&self, target: &str) -> bool {
        if self.except.is_empty() {
            return false;
        }
        let path = path_of(target);
        is_plain(path)
            && self.except.iter().any(|prefix| {
                path.strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
    }

    fn matches(&self, target: &str, scripts: &ScriptExtensions) -> bool {
        let spellings = segments(target);
        // A Windows 8.3 short name (`ADMIN~1`) names a directory this cannot work out from the text.
        if spellings.literal.iter().any(|part| is_short_name(part)) {
            return true;
        }
        self.prefixes(&spellings.resolved, scripts) || self.prefixes(&spellings.literal, scripts)
    }

    /// Whether a configured path prefixes `candidate` anywhere an application's own path can start:
    /// at the beginning, or after a script segment.
    fn prefixes(&self, candidate: &[String], scripts: &ScriptExtensions) -> bool {
        std::iter::once(0)
            .chain(
                candidate
                    .iter()
                    .enumerate()
                    .filter(|(_, part)| scripts.matches(part))
                    .map(|(index, _)| index + 1),
            )
            .any(|start| {
                self.paths
                    .iter()
                    .any(|prefix| candidate[start..].starts_with(prefix))
            })
    }
}

/// The rules an entry of either list has to satisfy.
fn check_entry(path: &str, where_: &str) -> Result<(), String> {
    if !path.starts_with('/') {
        return Err(format!("{where_}: {path:?} must start with `/`"));
    }
    if path.contains(['%', '?', '#']) {
        return Err(format!(
            "{where_}: {path:?} must be a decoded path, without `%` escapes, a query or a fragment"
        ));
    }
    Ok(())
}

/// The path part of a request target.
fn path_of(target: &str) -> &str {
    target.split(['?', '#']).next().unwrap_or(target)
}

/// Whether a path has exactly one spelling, so that an exception can safely match it.
fn is_plain(path: &str) -> bool {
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
struct Spellings {
    /// With `..` applied, which is what a filesystem or a normalising proxy does.
    resolved: Vec<String>,
    /// With `..` kept, which is what an application matching the raw prefix sees.
    literal: Vec<String>,
}

/// Canonicalise a path: decoded once, both separators, no empty or `.` segments, no Windows stream
/// suffix or trailing dots and spaces, and case folded.
fn segments(target: &str) -> Spellings {
    let decoded = percent_decode(path_of(target));
    let mut resolved: Vec<String> = Vec::new();
    let mut literal: Vec<String> = Vec::new();

    for part in decoded.split(['/', '\\']) {
        // `name::$DATA` is `name` on NTFS, and a C string ends at a NUL.
        let part = part.split([':', '\0']).next().unwrap_or(part);
        // Code points HFS+ ignores when it compares names.
        let part: String = part
            .chars()
            .filter(|c| !matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'))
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
        // Upper then lower, so that `ſ` and the Kelvin sign fold the way a case-insensitive
        // filesystem folds them.
        let folded = name.to_uppercase().to_lowercase();
        resolved.push(folded.clone());
        literal.push(folded);
    }

    Spellings { resolved, literal }
}

fn is_short_name(part: &str) -> bool {
    part.as_bytes()
        .windows(2)
        .any(|pair| pair[0] == b'~' && pair[1].is_ascii_digit())
}

/// Percent-decode once, leaving an invalid escape as written, as script resolution does.
fn percent_decode(input: &str) -> std::borrow::Cow<'_, str> {
    let bytes = input.as_bytes();
    if !bytes.contains(&b'%') {
        return std::borrow::Cow::Borrowed(input);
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
    std::borrow::Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(paths: &[&str], except: &[&str]) -> PathScope {
        let owned = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        PathScope::new(&owned(paths), &owned(except), "t").expect("a valid scope")
    }

    fn covers(scope: &PathScope, target: &str) -> bool {
        scope.covers(target, &ScriptExtensions::php())
    }

    #[test]
    fn every_spelling_of_a_protected_path_is_covered() {
        let admin = scope(&["/admin"], &[]);
        for target in [
            "/admin",
            "/admin/",
            "/admin/users?page=1",
            "/%61dmin",
            "/%41DMIN/x",
            "/Admin",
            "/ADMIN/x",
            "//admin",
            "/./admin",
            "/public/../admin",
            "/public/%2e%2e/admin",
            "/public%2F..%2Fadmin",
            "/admin\\secret.txt",
            "/public/..\\admin",
            "/admin./x",
            "/admin%20/x",
            "/admin::$DATA",
            "/admin::$INDEX_ALLOCATION/x",
            "/adm\u{200c}in",
            "/index.php/admin",
            "/index.php/admin/users",
            "/app/INDEX.PHP/admin",
            // The application may route on the raw prefix, even though a filesystem would not.
            "/admin/../public",
            "/ADMIN~1/secret.txt",
        ] {
            assert!(covers(&admin, target), "{target} must be covered");
        }
    }

    #[test]
    fn a_different_path_is_not_covered() {
        let admin = scope(&["/admin"], &[]);
        for target in [
            "/",
            "/adminer",
            "/admin-panel",
            "/public/admin",
            "/?next=/admin",
            "/~user/home",
            "/index.php/public/admin",
        ] {
            assert!(!covers(&admin, target), "{target} must not be covered");
        }
    }

    #[test]
    fn an_entry_is_folded_like_a_request() {
        let admin = scope(&["/Admin/Area/"], &[]);
        assert!(covers(&admin, "/admin/area/x"));
        assert!(!covers(&admin, "/admin"));
    }

    #[test]
    fn no_paths_covers_everything() {
        let all = scope(&[], &[]);
        assert!(all.is_whole_site());
        assert!(covers(&all, "/"));
        assert!(covers(&all, "/anything"));
    }

    #[test]
    fn an_exception_applies_only_to_the_plain_spelling() {
        let all = scope(&[], &["/health", "/.well-known/"]);
        for target in [
            "/health",
            "/health/",
            "/health?x=1",
            "/.well-known/security.txt",
        ] {
            assert!(!covers(&all, target), "{target} is excepted");
        }
        for target in [
            "/Health",
            "/%68ealth",
            "//health",
            "/health/../admin",
            "/health/%2e%2e/admin",
            "/health\\..\\admin",
            "/health./x",
            "/health;x",
            "/health::$DATA",
            "/healthz",
            "/.well-known-not",
        ] {
            assert!(covers(&all, target), "{target} must stay covered");
        }
    }

    #[test]
    fn an_exception_narrows_a_path_list() {
        let admin = scope(&["/admin"], &["/admin/health"]);
        assert!(!covers(&admin, "/admin/health"));
        assert!(covers(&admin, "/admin/other"));
        assert!(!covers(&admin, "/elsewhere"));
    }

    #[test]
    fn another_spelling_from_the_front_end_covers_the_request() {
        let admin = scope(&["/admin"], &["/status"]);
        let scripts = ScriptExtensions::php();
        assert!(admin.covers_any("/rewritten", &["/index.php/admin"], &scripts));
        // Only the client's own URI can claim an exception.
        assert!(!admin.covers_any("/status", &["/admin"], &scripts));
        assert!(!admin.covers_any("/rewritten", &["/public"], &scripts));
    }

    #[test]
    fn an_entry_that_could_not_work_is_refused() {
        let refused = |paths: &[&str], except: &[&str]| {
            let owned = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            PathScope::new(&owned(paths), &owned(except), "server.basic_auth").expect_err("refused")
        };
        assert!(refused(&["admin"], &[]).contains("start with `/`"));
        assert!(refused(&["/%61dmin"], &[]).contains("decoded"));
        assert!(refused(&["/a/../b"], &[]).contains(".."));
        assert!(refused(&["/caf\u{e9}"], &[]).contains("ASCII"));
        assert!(refused(&[], &["/a//b"]).contains("plain"));
        assert!(refused(&[], &["/"]).contains("every path"));
        assert!(refused(&[], &["health"]).contains("server.basic_auth.except"));
    }
}
