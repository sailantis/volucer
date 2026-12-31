//! Cache keys: the primary key that names a URL, and the variant key that names a representation.
//!
//! # Two keys, and why they are separate
//!
//! A *primary* key names the thing the client asked for: site, path, query, and whichever of host and
//! scheme the policy includes. A *variant* key names one stored representation of that thing, and is
//! the primary key plus the request headers the response said it varies by.
//!
//! They are separate because they answer different questions. "Which representations exist for this
//! URL" is what purge and the per-URL variant limit need; "which one do I serve" is what a lookup
//! needs. A single key would have to be scanned to answer the first.
//!
//! # The encoding is length-prefixed, and that is not fussiness
//!
//! Every component is written as its length then its bytes. A cache key assembled with a delimiter
//! can be made to collide by a client who puts the delimiter in a path: `/a|b` and `/a` + `host:b`
//! are one key in a `|`-joined scheme, and two different responses would then share a slot. Lengths
//! make that unrepresentable rather than unlikely.
//!
//! # What is never in the key
//!
//! - **The backend-rewritten target.** Two public URLs that map to one origin URL are distinct cache
//!   objects unless the operator declares a shared namespace, and a key built from the rewritten
//!   path would silently serve one under the other.
//! - **The method, as free text.** Only `GET` and `HEAD` reach here, and `HEAD` is answered from a
//!   `GET` entry, so the method is one bit rather than a string.
//! - **Anything about the client** except the request headers a response named in `Vary`.

use std::fmt::Write as _;
use std::sync::Arc;

use volucer_core::config::CacheKeyConfig;

/// The one bit of the request that is in every key: which method class it belongs to.
///
/// `HEAD` does not get its own entries. RFC 9110 §9.3.2 says a `HEAD` response must be identical to
/// the `GET` response's header section, so a `HEAD` reaches a `GET` entry and is answered with the
/// body suppressed. Storing a second, bodyless entry under its own class would double the entry count
/// for a URL to hold the same headers twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MethodClass {
    /// `GET` — the class entries are stored under.
    Get,
}

/// Everything a key is built from, taken from the request and the resolved policy.
///
/// Deliberately a plain value rather than the request itself: both front-ends build one of these, and
/// a key that could see a `HeaderMap` would tempt a caller into hashing the whole thing.
pub struct KeyRequest<'a> {
    /// The site name the request resolved to, `"<default>"` for `[server]`.
    ///
    /// In the key whether or not the policy includes the host, because two sites in one pool with
    /// overlapping `hosts` patterns must not share entries — the site name is the resolved identity,
    /// and the host patterns are how it was reached.
    pub site: &'a str,
    /// `"https"` or `"http"`, from the connection rather than any `X-Forwarded-Proto` claim.
    pub scheme: &'a str,
    /// The `Host` the request was addressed to, if it carried one.
    pub host: Option<&'a str>,
    /// The request path, **without** its query string, still percent-encoded.
    pub path: &'a str,
    /// The raw query string without the leading `?`, or `""` when there was none.
    pub query: &'a str,
    /// The method class.
    pub method: MethodClass,
    /// The generation this configuration was, from the reload counter.
    ///
    /// Part of the key so that a reload which changes a policy cannot serve an entry stored under the
    /// previous one. Without it, a rule that was narrowed from `/*` to `/blog/*` would keep serving
    /// every page it had ever cached until the entry expired — and the operator would have no way to
    /// see why. With it, the old entries become unreachable the moment the generation moves, and
    /// `max_ttl` is what eventually frees the bytes.
    pub generation: u64,
    /// The name of the rule that selected this request, or `None` when no rule matched.
    ///
    /// Also part of the key, for the reason the generation is but finer grained: a reload that only
    /// edits one rule's `ttl` moves nothing, and yet that rule's old entries were stored under the
    /// old lifetime. Naming the rule means an entry can never outlive the selectors that produced it.
    pub rule: Option<&'a str>,
}

/// One URL in one site, as a byte string.
///
/// Used as the "which variants exist" key, and as the prefix of every variant key, so that a purge
/// and a lookup agree about what "this URL" means without a second implementation of the rule.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrimaryKey {
    bytes: Vec<u8>,
    /// The URL's components, kept beside the bytes rather than recovered from them.
    ///
    /// **A purge and a ban are written the way an operator reads a URL and an access log**, while the key also
    /// carries the site, the generation and the rule — so a selector tested against the bytes would match or miss for
    /// reasons nobody could predict from what they wrote. Keeping the components is what lets
    /// [`Store::purge_matching`](crate::Store::purge_matching) compare exactly what a fill wrote, instead of
    /// reconstructing a set of candidate keys and hoping it enumerated the same policy the fill did.
    ///
    /// One `Arc<str>` per component per URL, shared by every variant rather than repeated per representation.
    pub url: Arc<UrlParts>,
}

/// The parts of a request URL a selector can name.
///
/// One struct rather than four fields, so a comparison is one call and a new component cannot be added to the key
/// without being added here — which is what stops a purge from silently ignoring a dimension.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct UrlParts {
    /// The scheme, as it entered the key.
    pub scheme: String,
    /// The host, or empty when the key policy excludes it or the request had none.
    pub host: String,
    /// The path, exactly as requested.
    pub path: String,
    /// The query string after canonicalisation, which is what the key stored.
    pub query: String,
}

impl UrlParts {
    /// Whether this URL could be the one `selector` names.
    ///
    /// **Every component the selector states must match, and a component it omits matches anything** — which is what
    /// lets an operator purge `/products/7` without knowing whether it was stored over TLS, and also lets them state
    /// the host when two sites share a path.
    pub fn matches(&self, selector: &UrlSelector) -> bool {
        let same = |wanted: &Option<String>, actual: &str| match wanted {
            // Absent from the selector means "any". That is a deliberate convenience for the common case and it is
            // safe: purging a URL that turns out to be a different host's is a cache miss at the origin, while
            // *refusing* to purge one because the operator omitted a scheme would be a purge that quietly did nothing.
            None => true,
            Some(wanted) => wanted == actual,
        };
        // **Only the scheme and the host may be empty in a key**, because a policy may exclude them; a path is always
        // present and a query is empty exactly when the request had none. So an empty actual component means "the key
        // does not carry this dimension" for the first two and "the URL had none" for the last two — and a selector
        // that states a value must not match a key that left the dimension out, or a purge of `https://host/a` would
        // silently also hit `/a` on a deployment that does not separate schemes.
        let dimension = |wanted: &Option<String>, actual: &str| match wanted {
            None => true,
            Some(_) if actual.is_empty() => true,
            Some(wanted) => wanted == actual,
        };
        dimension(&selector.scheme, &self.scheme)
            && dimension(&selector.host, &self.host)
            && self.path == selector.path
            && same(&selector.query, &self.query)
    }
}

/// What a purge names, parsed from the URL an operator wrote.
///
/// **A closed set of comparisons rather than a pattern**: a purge names one URL, and a ban names a path prefix or a
/// tag. No selector exists that can make an invalidation cost more than the comparisons it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlSelector {
    /// The scheme, when the URL stated one.
    pub scheme: Option<String>,
    /// The host, when the URL stated one.
    pub host: Option<String>,
    /// The path, always required.
    pub path: String,
    /// The query, when the URL stated one.
    pub query: Option<String>,
}

impl UrlSelector {
    /// Parse an absolute or path-only URL.
    ///
    /// **A path-only selector is legal and is the common case**, because an operator purging from a shell usually
    /// knows the path and not which of several names a visitor arrived on. `https://example.test/a?b=1` and `/a?b=1`
    /// therefore both parse, and only the second leaves the host unstated.
    ///
    /// `None` for an empty path, which is a selector that could name nothing.
    pub fn parse(url: &str) -> Option<Self> {
        let url = url.trim();
        if url.is_empty() {
            return None;
        }
        let (scheme, rest) = match url.split_once("://") {
            Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
            None => (None, url),
        };
        // An authority is present exactly when the URL had a scheme: `example.test/a` without one is ambiguous with
        // a path, and treating it as a host would make `/a` a host named "".
        let (host, path_and_query) = match scheme {
            // A scheme is present exactly when the URL was absolute, and an authority is present exactly then.
            Some(_) => {
                let (host, rest) = match rest.find('/') {
                    Some(index) => (&rest[..index], &rest[index..]),
                    // `host` alone: the URL names the root.
                    None => (rest, "/"),
                };
                (Some(host.to_ascii_lowercase()), rest)
            }
            None => (None, rest),
        };
        let (path, query) = match path_and_query.split_once('?') {
            Some((path, query)) => (path, Some(query.to_string())),
            None => (path_and_query, None),
        };
        if path.is_empty() {
            return None;
        }
        Some(UrlSelector {
            scheme,
            host,
            path: path.to_string(),
            query,
        })
    }
}

impl PrimaryKey {
    /// Rebuild a primary key from its stored components and raw key bytes.
    ///
    /// A disk entry is loaded before any request exists, so its key bytes and URL parts come from the
    /// file rather than from [`PrimaryKey::build`]. The bytes are the exact bytes the cache hashed and
    /// indexed; the URL parts are what a purge compares against.
    pub fn from_persisted(bytes: Vec<u8>, url: UrlParts) -> Self {
        PrimaryKey {
            bytes,
            url: Arc::new(url),
        }
    }

    /// Build the primary key for a request under a key policy.
    ///
    /// The order of the components is fixed and documented beside each `push` below, because an
    /// operator debugging a collision needs to be able to read the bytes.
    pub fn build(request: &KeyRequest<'_>, policy: &CacheKeyConfig) -> Self {
        let mut bytes = Vec::with_capacity(96);
        // The site, always. Two sites sharing a pool must not share a URL.
        push_component(&mut bytes, request.site.as_bytes());
        if policy.include_scheme {
            push_component(&mut bytes, request.scheme.as_bytes());
        }
        if policy.include_host {
            // `None` and `Some("")` are the same address — no name — and are written the same way so
            // that a request with no `Host` and one with an empty one share an entry rather than
            // creating two for one thing.
            push_component(&mut bytes, request.host.unwrap_or_default().as_bytes());
        }
        // The method class. One byte, because there is exactly one, and writing the word "GET" would
        // suggest that a second could be added without thinking about `HEAD` again.
        push_component(&mut bytes, &[request.method as u8]);
        push_component(&mut bytes, request.path.as_bytes());
        // **The query string, canonicalised only as far as the policy says.** Sorting and dropping
        // parameters are both off by default, because repeated parameters and their order can be
        // significant to an application and merging them is the deployment's decision.
        let query = canonical_query(request.query, policy);
        push_component(&mut bytes, query.as_bytes());
        // The generation, then the rule. Both are decimal because a reader may need to read them and
        // neither is large enough for the difference to matter.
        push_component(&mut bytes, request.generation.to_string().as_bytes());
        push_component(&mut bytes, request.rule.unwrap_or_default().as_bytes());
        PrimaryKey {
            bytes,
            url: Arc::new(UrlParts {
                // **These record what the key records, not what the request contained.** A component the policy
                // excludes is empty here too, so a purge compares exactly the dimensions the entry was stored under.
                // Otherwise a selector stating `https://` would match nothing on a deployment whose keys leave the
                // scheme out, and the purge would report success while changing nothing.
                scheme: if policy.include_scheme {
                    request.scheme.to_string()
                } else {
                    String::new()
                },
                host: if policy.include_host {
                    request.host.unwrap_or_default().to_string()
                } else {
                    String::new()
                },
                path: request.path.to_string(),
                query,
            }),
        }
    }

    /// The key's bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The URL this key names.
    pub fn url(&self) -> &UrlParts {
        &self.url
    }

    /// A human-readable rendering, for `X-Volucer-Cache` diagnostics and for a test's message.
    ///
    /// Never used as a key: it is the length-prefixed bytes that identify an entry, and this is the
    /// same information written so a person can read it.
    pub fn describe(&self) -> String {
        let mut out = String::with_capacity(self.bytes.len());
        for (index, component) in components(&self.bytes).enumerate() {
            if index > 0 {
                out.push('|');
            }
            out.push_str(&String::from_utf8_lossy(component));
        }
        out
    }
}

/// The primary key and the request headers that distinguish a representation of it.
///
/// This is what a store is keyed by. Two requests produce the same variant key exactly when they
/// would be answered by the same stored bytes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VariantKey {
    primary: PrimaryKey,
    /// The canonical `Vary`-derived suffix, empty when the entry varies by nothing.
    ///
    /// Sorted at construction, so that two requests whose headers differ only in the order the
    /// response listed its `Vary` fields produce the same key.
    variant: Vec<u8>,
    /// `primary ++ 0xff ++ variant`, assembled once so `as_bytes` is a borrow.
    bytes: Vec<u8>,
}

impl VariantKey {
    /// The variant key for a request, given the field names the stored entry varies by.
    ///
    /// `fields` is the **stored entry's** `Vary` list, not the request's: which representations exist
    /// is a property of what was stored, and a lookup must ask the same question the fill answered.
    /// Empty `fields` means one representation, and the variant key equals the primary key — which is
    /// the common case and costs one `Vec` clone of a few dozen bytes.
    pub fn build(
        primary: &PrimaryKey,
        fields: &[String],
        headers: &dyn volucer_core::HeaderLookup,
    ) -> Self {
        // Assembled into one buffer: when `fields` is empty — the common case — the variant suffix
        // is nothing and the key is `primary ++ 0xff` in a single allocation, rather than a suffix
        // `Vec` and a second buffer to join the two.
        let mut bytes = Vec::with_capacity(primary.bytes.len() + 1 + fields.len() * 32);
        bytes.extend_from_slice(&primary.bytes);
        bytes.push(0xff);
        let variant_start = bytes.len();
        for field in fields {
            push_component(&mut bytes, field.as_bytes());
            Self::push_vary_value(&mut bytes, field, headers);
        }
        let variant = bytes[variant_start..].to_vec();
        VariantKey {
            primary: primary.clone(),
            variant,
            bytes,
        }
    }

    /// The same key, without an owned [`PrimaryKey`] clone.
    ///
    /// For the lookup path, which has the primary key beside it and only needs the bytes to index the
    /// store: a `VariantKey` clones the primary — bytes, URL parts and an `Arc` bump — for a value that
    /// is dropped as soon as the lookup returns.
    pub fn build_bytes(
        primary: &PrimaryKey,
        fields: &[String],
        headers: &dyn volucer_core::HeaderLookup,
    ) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(primary.bytes.len() + 1 + fields.len() * 32);
        bytes.extend_from_slice(&primary.bytes);
        bytes.push(0xff);
        for field in fields {
            push_component(&mut bytes, field.as_bytes());
            Self::push_vary_value(&mut bytes, field, headers);
        }
        bytes
    }

    /// Encode one `Vary` field's value: every header line joined with `", "`, as RFC 9110 §5.3
    /// defines a repeated field's combined value, or a `0` byte when the field is absent. **Absent
    /// and empty differ** (a present empty header is `1` with an empty component), so a client that
    /// sent none is not merged with one that sent an empty value.
    fn push_vary_value(bytes: &mut Vec<u8>, field: &str, headers: &dyn volucer_core::HeaderLookup) {
        let values = headers.header_values(field);
        if values.is_empty() {
            bytes.push(0);
        } else {
            bytes.push(1);
            push_component(bytes, values.join(", ").as_bytes());
        }
    }

    /// The URL this variant belongs to, for a purge and for the per-URL variant limit.
    pub fn primary(&self) -> &PrimaryKey {
        &self.primary
    }

    /// Rebuild a variant key from its stored key bytes and a rebuilt primary key.
    ///
    /// The variant suffix is the bytes after the `0xff` separator that [`VariantKey::build`] wrote.
    pub fn from_persisted(primary: PrimaryKey, bytes: Vec<u8>) -> Self {
        let variant_start = primary.bytes.len() + 1;
        let variant = bytes
            .get(variant_start..)
            .map(<[u8]>::to_vec)
            .unwrap_or_default();
        VariantKey {
            primary,
            variant,
            bytes,
        }
    }

    /// The key's bytes, as the store indexes them.
    ///
    /// One buffer, assembled at build time: `primary ++ 0xff ++ variant`. The separator is not needed
    /// to avoid collisions — both halves are length-prefixed — but it makes the bytes readable in a
    /// debugger, which is worth one byte per entry.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The variant suffix, for a test that wants to assert two requests differ.
    pub fn variant_bytes(&self) -> &[u8] {
        &self.variant
    }
}

/// Append one length-prefixed component.
///
/// A `u32` length is enough for any component that can appear here — a path is bounded by the request
/// line and a query string by the same — and a fixed width keeps the encoding readable.
fn push_component(out: &mut Vec<u8>, component: &[u8]) {
    let length = u32::try_from(component.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(component);
}

/// Walk a length-prefixed buffer's components, for `describe`.
fn components(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut offset = 0;
    std::iter::from_fn(move || {
        let length = u32::from_be_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?);
        let start = offset + 4;
        let end = start.checked_add(length as usize)?;
        let component = bytes.get(start..end)?;
        offset = end;
        Some(component)
    })
}

/// The query string as it enters the key.
///
/// Three behaviours, and only the first is the default:
///
/// - **unchanged**, so `?a=1&a=2` and `?a=2&a=1` are two keys, because an application may read them
///   differently;
/// - `query_ignore` drops the named parameters, which is what a deployment with campaign parameters
///   wants — `utm_source` must not multiply the cache by every newsletter it was sent in;
/// - `query_sort` sorts what remains, which merges the two orderings above.
///
/// Dropping parameters happens before sorting, so a policy that only sorts does not accidentally drop
/// anything. Each parameter is taken as text between `&` separators and split on its **first** `=`,
/// because a value may contain one.
fn canonical_query(query: &str, policy: &CacheKeyConfig) -> String {
    if query.is_empty() {
        return String::new();
    }
    if policy.query_ignore.is_empty() && !policy.query_sort {
        return query.to_string();
    }
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            if policy.query_ignore.is_empty() {
                return true;
            }
            let name = pair.split_once('=').map_or(*pair, |(name, _)| name);
            // Compared case-sensitively: a query parameter's name is the application's identifier and
            // `UTM_Source` is a different parameter from `utm_source`. The configuration is not
            // case-folded either, so what an operator writes is what is compared.
            !policy.query_ignore.iter().any(|ignored| ignored == name)
        })
        .collect();
    let mut kept = kept;
    if policy.query_sort {
        kept.sort_unstable();
    }
    kept.join("&")
}

/// One cache key's human-readable form, for a log line or a diagnostic header.
///
/// Never a key: see [`PrimaryKey::describe`].
pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
