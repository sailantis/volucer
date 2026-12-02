//! A set of file extensions, and the policy a static layer applies to them.
//!
//! Two things live here, and they are separate on purpose.
//!
//! [`Extensions`] is a **set**, with the byte-suffix comparison every reader of an extension list
//! needs. It was extracted from [`crate::script::ScriptExtensions`], which now wraps it, so that
//! the *comparison* exists once. Two implementations of "does this path end with `.php`" is how
//! one of them comes to answer `/INDEX.PHP` and the other not, and the copy that drifts is the one
//! that serves source code.
//!
//! [`ExtensionPolicy`] is a **decision**, and it is the only place the order of that decision is
//! written down. `[server.static_files.extensions]` has three lists that mean different things:
//!
//! | list | statement | outcome |
//! |---|---|---|
//! | `deny` | an extension this layer must never serve | `403`, and the backend is not consulted |
//! | `skip` | an extension this layer does not answer | the request goes to the backend |
//! | `only` | the extensions this layer serves at all | anything else goes to the backend |
//!
//! # Emptiness means three different things, and that is why this is one type per meaning
//!
//! An empty `deny` forbids nothing, an empty `skip` skips nothing, and an empty `only` is not an
//! empty allowlist — it is *no allowlist*, which is how "serve everything except what is denied"
//! is written. So [`Extensions`] accepts an empty list, while
//! [`crate::script::ScriptExtensions`] refuses one: an empty *script* list would send `/index.php`
//! to the front controller as `PATH_INFO`, which is a configuration mistake rather than a policy.
//!
//! # `deny` beside `only` is refused, `skip` beside anything is not
//!
//! `deny` and `only` are both statements about *membership* in the served set: `only` defines the
//! set and `deny` negates a member of it, so an extension in both is a self-contradicting
//! definition. [`ExtensionPolicy::validate`] refuses it.
//!
//! `skip` is not a membership statement at all — it says *where the request goes instead* — so it
//! composes. `deny`+`skip` is allowed and `deny` wins (the client is told the stronger answer);
//! `skip`+`only` is allowed and `skip` wins (the file is handed on rather than served). Refusing
//! those would break a legitimate shape: a site inherits the deployment's lists, so a site must be
//! able to add `skip` to a `deny` it inherited from `[server]` without editing the server's table.

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// A set of file extensions, stored without the leading dot and compared case-insensitively.
///
/// Empty is legal — see the module documentation for why that is not the same as "off".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Extensions {
    extensions: Vec<String>,
}

impl Extensions {
    /// No extensions at all: a list that matches nothing.
    pub fn empty() -> Self {
        Extensions {
            extensions: Vec::new(),
        }
    }

    /// A set from configuration, normalised.
    ///
    /// Accepts both spellings a person writes — `"php"` and `".php"` — because the two appear next
    /// to each other in this project's configuration already: `path_suffix = ".php"` carries the
    /// dot, and an extension in a list of extensions usually does not. A leading dot is optional
    /// (which is friendlier than RoadRunner, whose lists are matched literally and so silently
    /// ignore `"php"`), the comparison is case-insensitive, duplicates collapse, and order is
    /// preserved so a diagnostic prints what was written.
    ///
    /// **Empty is accepted.** Whether that is meaningful is the caller's rule: an empty `only` is
    /// "no allowlist", whereas an empty script list is refused by
    /// [`crate::script::ScriptExtensions::from_config`].
    pub fn from_config(extensions: &[String], where_: &str) -> Result<Self> {
        let mut normalised = Vec::with_capacity(extensions.len());
        for extension in extensions {
            let trimmed = extension.trim();
            let bare = trimmed.strip_prefix('.').unwrap_or(trimmed);

            // A dot *inside* the extension is legal (`php3` has none, but a deployment could
            // serve `tar.gz`-style double extensions from a worker), so the check is on the ends
            // rather than on the whole. What is refused is an extension that could never be the
            // end of a path: empty, or carrying a separator.
            if bare.is_empty() {
                return Err(Error::Config(format!(
                    "{where_} contains an empty extension"
                )));
            }
            if bare.contains(['/', '\\']) {
                return Err(Error::Config(format!(
                    "{where_} contains {trimmed:?}, which names a path rather than an extension"
                )));
            }

            let lower = bare.to_ascii_lowercase();
            if !normalised.contains(&lower) {
                normalised.push(lower);
            }
        }

        Ok(Extensions {
            extensions: normalised,
        })
    }

    /// The extensions, without the leading dot, lowercase.
    pub fn as_slice(&self) -> &[String] {
        &self.extensions
    }

    /// Whether this set names anything at all.
    ///
    /// The request path asks this once per list, so a deployment that configures no lists pays one
    /// `is_empty` per list rather than a scan.
    pub fn is_empty(&self) -> bool {
        self.extensions.is_empty()
    }

    /// The suffixes these extensions name, with the leading dot restored.
    ///
    /// Returned rather than stored so there is one spelling in the type and one comparison in the
    /// hot path: a caller that needs `".php"` asks for it, and a caller that only needs to know
    /// "does this path end with one" calls [`Extensions::matches`].
    pub fn suffixes(&self) -> Vec<String> {
        self.extensions
            .iter()
            .map(|extension| format!(".{extension}"))
            .collect()
    }

    /// Whether a path ends with one of these extensions, case-insensitively.
    ///
    /// Byte-wise rather than through `to_ascii_lowercase()` of the whole path: allocating a copy of
    /// the path per request to answer a question about its last few bytes is a defect this project
    /// has already fixed once.
    ///
    /// Compared on bytes rather than on a `&str` suffix because a byte offset taken from the end
    /// of a `&str` can land inside a multi-byte character, and slicing there panics. A path with
    /// non-ASCII bytes in it must still be answerable.
    pub fn matches(&self, path: &str) -> bool {
        self.matches_bytes(path.as_bytes())
    }

    /// [`Extensions::matches`], on the bytes of a path.
    ///
    /// Exposed for a caller that walks a path it already has as bytes and must not allocate a
    /// `&str` per candidate.
    pub fn matches_bytes(&self, bytes: &[u8]) -> bool {
        self.extensions.iter().any(|extension| {
            let length = extension.len() + 1;
            bytes.len() >= length
                && bytes[bytes.len() - length] == b'.'
                && bytes[bytes.len() - length + 1..].eq_ignore_ascii_case(extension.as_bytes())
        })
    }

    /// The first extension present in both sets, for a refusal that has to name one.
    ///
    /// `None` when they share nothing, which includes either set being empty.
    pub fn shared_with(&self, other: &Extensions) -> Option<&str> {
        self.extensions
            .iter()
            .find(|extension| other.extensions.contains(extension))
            .map(String::as_str)
    }
}

/// What a static layer decided about a request path's extension.
///
/// The four outcomes are exhaustive, so a caller cannot forget one: a path is either refused, or
/// handed to the backend for one of two different reasons, or not this layer's business at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionVerdict {
    /// The extension is denied: answer `403` and do not consult the backend.
    Deny,
    /// The extension is skipped: hand the request to the backend with no status of our own.
    Skip,
    /// An allowlist is configured and the extension is not in it: hand the request on.
    OutsideOnly,
    /// No list named this extension, so the layer answers for it as it always did.
    NotListed,
}

impl ExtensionVerdict {
    /// Whether the layer answers this request itself rather than handing it on.
    pub fn serves(self) -> bool {
        matches!(self, ExtensionVerdict::NotListed)
    }

    /// The name as it is written in configuration, for a log line or a report.
    pub fn as_str(self) -> &'static str {
        match self {
            ExtensionVerdict::Deny => "deny",
            ExtensionVerdict::Skip => "skip",
            ExtensionVerdict::OutsideOnly => "only",
            ExtensionVerdict::NotListed => "not listed",
        }
    }
}

/// `[server.static_files.extensions]`: what this layer may serve, and what it must not.
///
/// Held by the static layer as one value, so the decision is one call on the request path and the
/// order of that decision is written once. The lists arrive already resolved — a site's
/// inheritance applied — so nothing here knows about configuration files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtensionPolicy {
    /// Extensions this layer refuses with a `403`.
    pub deny: Extensions,
    /// Extensions this layer does not answer: the request goes to the backend.
    pub skip: Extensions,
    /// The extensions this layer serves at all, or `None` for no allowlist.
    pub only: Option<Extensions>,
}

impl ExtensionPolicy {
    /// Whether every list is inert, so a request can skip the decision entirely.
    ///
    /// True for every deployment that wrote no `extensions` table, which is the default and so the
    /// case the request path is optimised for.
    pub fn is_inert(&self) -> bool {
        self.deny.is_empty()
            && self.skip.is_empty()
            && self.only.as_ref().is_none_or(Extensions::is_empty)
    }

    /// Refuse an extension that `deny` and `only` both name.
    ///
    /// The two are statements about the same thing — membership in the served set — so an
    /// extension in both says "I serve this" and "I refuse this", which is a definition that
    /// contradicts itself rather than a stricter version of one. `skip` is exempt because it says
    /// where the request goes instead, which composes with either.
    ///
    /// Called on the table the operator *wrote*, never on a resolved value: a site inherits the
    /// deployment's lists, so checking after inheritance would refuse a site that legitimately adds
    /// `skip` to a `deny` it did not write.
    pub fn validate(&self, where_: &str) -> Result<()> {
        let Some(only) = &self.only else {
            return Ok(());
        };
        if let Some(shared) = self.deny.shared_with(only) {
            return Err(Error::Config(format!(
                "{where_}: \".{shared}\" appears in both `deny` and `only`; `only` lists what this \
                 layer serves and `deny` refuses it, so write it in `deny` and leave it out of \
                 `only`"
            )));
        }
        Ok(())
    }

    /// Decide what this layer does with an extension it was asked for.
    ///
    /// `deny` first, so a `deny`+`skip` overlap tells the client the stronger answer rather than
    /// handing the file to an application that may serve it. The verdicts are otherwise disjoint:
    /// `deny`-beside-`only` is refused by [`ExtensionPolicy::validate`], and `skip` before `only`
    /// only decides *which reason* a handed-on request has.
    pub fn decide(&self, path: &str) -> ExtensionVerdict {
        self.decide_bytes(path.as_bytes())
    }

    /// [`ExtensionPolicy::decide`], on the bytes of a path.
    pub fn decide_bytes(&self, bytes: &[u8]) -> ExtensionVerdict {
        if !self.deny.is_empty() && self.deny.matches_bytes(bytes) {
            return ExtensionVerdict::Deny;
        }
        if !self.skip.is_empty() && self.skip.matches_bytes(bytes) {
            return ExtensionVerdict::Skip;
        }
        match &self.only {
            Some(only) if !only.is_empty() && !only.matches_bytes(bytes) => {
                ExtensionVerdict::OutsideOnly
            }
            _ => ExtensionVerdict::NotListed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    fn set(values: &[&str]) -> Extensions {
        Extensions::from_config(&list(values), "test").expect("valid")
    }

    fn policy(deny: &[&str], skip: &[&str], only: Option<&[&str]>) -> ExtensionPolicy {
        ExtensionPolicy {
            deny: set(deny),
            skip: set(skip),
            only: only.map(set),
        }
    }

    #[test]
    fn the_leading_dot_is_optional_and_duplicates_collapse() {
        // RoadRunner matches its lists literally, so `"php"` there silently never matches. Here the
        // two spellings are one entry, because a reader writing either means the same thing.
        let parsed = Extensions::from_config(&list(&[".php", "PHP", "py", ".PY", " rb "]), "test")
            .expect("valid");
        assert_eq!(parsed.as_slice(), &["php", "py", "rb"]);
        assert_eq!(parsed.suffixes(), vec![".php", ".py", ".rb"]);
    }

    #[test]
    fn an_empty_list_is_a_set_that_matches_nothing() {
        // Not an error here, unlike the script list: an empty `deny` forbids nothing and an empty
        // `only` is "no allowlist". The *policy* decides whether empty is meaningful.
        let empty = Extensions::from_config(&[], "test").expect("empty is legal for a set");
        assert!(empty.is_empty());
        assert!(!empty.matches("/index.php"));
        assert!(!empty.matches(""));
    }

    #[test]
    fn an_extension_that_names_a_path_is_refused() {
        for bad in [".", "  ", "py/sh", r"rb\sh"] {
            let err = Extensions::from_config(&list(&[bad]), "test")
                .expect_err("this is not an extension");
            assert!(err.to_string().contains("test"), "{err}");
        }
    }

    #[test]
    fn matching_is_case_insensitive_and_suffix_only() {
        let php = set(&["php", "phtml"]);
        assert!(php.matches("/index.php"));
        assert!(php.matches("/INDEX.PHP"));
        assert!(php.matches("/Index.Php3.php"));
        assert!(php.matches("index.phtml"));
        assert!(!php.matches("/index.php.bak"));
        assert!(!php.matches("/index.ph"));
        assert!(!php.matches(""));
        // A non-ASCII path must not make the byte comparison slice inside a character.
        assert!(php.matches("/caf\u{e9}/index.php"));
        assert!(!php.matches("/caf\u{e9}"));
    }

    #[test]
    fn a_path_that_is_only_an_extension_matches_as_it_always_did() {
        assert!(set(&["php"]).matches(".php"));
        assert!(set(&["php"]).matches("/.php"));
    }

    #[test]
    fn an_unconfigured_policy_serves_everything() {
        let policy = ExtensionPolicy::default();
        assert!(policy.is_inert());
        for path in [
            "/app.css",
            "/dump.sql",
            "/index.php",
            "/archive.docx",
            "/about",
        ] {
            assert_eq!(
                policy.decide(path),
                ExtensionVerdict::NotListed,
                "{path} must be served by an unconfigured layer"
            );
            assert!(policy.decide(path).serves());
        }
    }

    #[test]
    fn deny_refuses_and_leaves_everything_else_alone() {
        // The conservative choice: strictly subtractive, so an unlisted extension keeps working
        // exactly as it did before the table was added.
        let policy = policy(&["sql"], &[], None);
        assert_eq!(policy.decide("/dump.sql"), ExtensionVerdict::Deny);
        assert_eq!(policy.decide("/dump.SQL"), ExtensionVerdict::Deny);
        assert_eq!(policy.decide("/app.css"), ExtensionVerdict::NotListed);
        assert_eq!(policy.decide("/archive.docx"), ExtensionVerdict::NotListed);
        assert_eq!(policy.decide("/about"), ExtensionVerdict::NotListed);
    }

    #[test]
    fn skip_hands_the_request_on_and_grants_no_status_of_its_own() {
        let policy = policy(&[], &["php"], None);
        assert_eq!(policy.decide("/index.php"), ExtensionVerdict::Skip);
        assert!(!policy.decide("/index.php").serves());
        assert_eq!(policy.decide("/app.css"), ExtensionVerdict::NotListed);
    }

    #[test]
    fn only_narrows_and_everything_else_is_handed_on() {
        let policy = policy(&[], &[], Some(&["css", "js"]));
        assert_eq!(policy.decide("/app.css"), ExtensionVerdict::NotListed);
        assert_eq!(policy.decide("/app.js"), ExtensionVerdict::NotListed);
        assert_eq!(policy.decide("/dump.sql"), ExtensionVerdict::OutsideOnly);
        // A path with no extension at all is outside the allowlist too, which is what keeps a front
        // controller working: the application gets it rather than a 404 from this layer.
        assert_eq!(policy.decide("/about"), ExtensionVerdict::OutsideOnly);
    }

    #[test]
    fn an_empty_only_list_is_no_allowlist_rather_than_an_empty_one() {
        // The distinction that justifies an `Option`: `only = []` must not mean "serve nothing".
        let policy = policy(&[], &[], Some(&[]));
        assert!(policy.is_inert());
        assert_eq!(policy.decide("/app.css"), ExtensionVerdict::NotListed);
    }

    #[test]
    fn deny_wins_over_skip_because_the_client_is_told_the_stronger_answer() {
        // Legal, unlike deny-beside-only: `skip` says where a request would go, and `deny` says it
        // does not go anywhere. A file in both is refused.
        let policy = policy(&["php"], &["php"], None);
        policy
            .validate("test")
            .expect("deny beside skip is allowed");
        assert_eq!(policy.decide("/index.php"), ExtensionVerdict::Deny);
    }

    #[test]
    fn skip_beats_only_on_the_reason_a_request_is_handed_on() {
        let policy = policy(&[], &["php"], Some(&["css"]));
        policy
            .validate("test")
            .expect("skip beside only is allowed");
        assert_eq!(policy.decide("/index.php"), ExtensionVerdict::Skip);
        assert_eq!(policy.decide("/dump.sql"), ExtensionVerdict::OutsideOnly);
    }

    #[test]
    fn deny_beside_only_is_refused_and_names_the_extension() {
        let policy = policy(&["sql"], &[], Some(&["css", "sql"]));
        let err = policy
            .validate("server.static_files.extensions")
            .expect_err("the same extension cannot be both refused and served-only");
        let text = err.to_string();
        assert!(text.contains("server.static_files.extensions"), "{text}");
        assert!(text.contains("\".sql\""), "{text}");
        assert!(text.contains("deny"), "{text}");
        assert!(text.contains("only"), "{text}");
    }

    #[test]
    fn deny_beside_only_is_refused_whichever_list_it_was_written_in() {
        // The check must not depend on the order the two lists happen to hold their entries.
        let reversed = policy(&["bak", "sql"], &[], Some(&["sql", "css"]));
        assert!(reversed.validate("test").is_err());
        let first = policy(&["sql"], &[], Some(&["sql"]));
        assert!(first.validate("test").is_err());
    }

    #[test]
    fn a_policy_that_shares_nothing_validates() {
        for (deny, skip, only) in [
            (vec![], vec![], None),
            (vec!["sql"], vec![], None),
            (vec![], vec!["php"], None),
            (vec![], vec![], Some(vec!["css"])),
            (vec!["sql"], vec!["php"], Some(vec!["css"])),
            (vec!["sql"], vec!["sql"], Some(vec!["css"])),
            (vec![], vec!["css"], Some(vec!["css"])),
        ] {
            let policy = policy(&deny, &skip, only.as_deref());
            policy
                .validate("test")
                .unwrap_or_else(|err| panic!("{deny:?}/{skip:?}/{only:?} must be allowed: {err}"));
        }
    }
}
