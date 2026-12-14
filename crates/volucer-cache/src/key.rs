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
    /// The request path, kept beside the bytes rather than recovered from them.
    ///
    /// **A URL-prefix ban is written the way an operator reads their access log**, and the key also carries the
    /// site, the scheme, the method class, the query, the generation and the rule — so a prefix tested against the
    /// bytes would match or miss for reasons nobody could predict from what they wrote. One `Arc<str>` per URL,
    /// cloned into each variant's entry rather than repeated per representation.
    path: Arc<str>,
}

impl PrimaryKey {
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
            path: Arc::from(request.path),
        }
    }

    /// The key's bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The request path this URL names, as an operator writes it.
    pub fn path(&self) -> &str {
        &self.path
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
        let mut variant = Vec::with_capacity(64);
        for field in fields {
            push_component(&mut variant, field.as_bytes());
            // **Absent and empty differ.** A client that sent no `Accept-Language` is not the same
            // representation as one that sent an empty one, and a cache that merged them would answer
            // one with the other's bytes. The `Option` is encoded rather than the empty string.
            match headers.header(field) {
                Some(value) => {
                    variant.push(1);
                    push_component(&mut variant, value.as_bytes());
                }
                None => variant.push(0),
            }
        }
        let mut bytes = Vec::with_capacity(primary.bytes.len() + 1 + variant.len());
        bytes.extend_from_slice(&primary.bytes);
        bytes.push(0xff);
        bytes.extend_from_slice(&variant);
        VariantKey {
            primary: primary.clone(),
            variant,
            bytes,
        }
    }

    /// The URL this variant belongs to, for a purge and for the per-URL variant limit.
    pub fn primary(&self) -> &PrimaryKey {
        &self.primary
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
