//! What a cached response is, and what may be derived from it.
//!
//! # Why the entry is not a blob
//!
//! A cache that stored only bytes could not answer a conditional request, could not replay
//! `Content-Type`, and would have to rebuild every header per hit. So an entry is a structured
//! value — a status, an **ordered list of header pairs with repeats preserved**, and a body — and
//! the metadata beside it is parsed once at admission rather than per hit:
//!
//! ```text
//! status:       u16
//! header pairs: Vec<(HeaderName, HeaderValue)>
//! body:         Bytes
//! ```
//!
//! The list is ordered and repeats are kept for a reason [`volucer_http::listener::from_cgi`]
//! already documents: two `Set-Cookie` headers are two cookies, and folding them into a map
//! corrupts both. A header *map* is used for decisions during admission, never for storage.
//!
//! # What is deliberately absent from the stored pairs
//!
//! Three headers are handled by rule rather than replayed, and each is a correctness requirement
//! rather than tidiness:
//!
//! - **`Content-Length` is never stored.** It is recomputed from the body actually sent. A stored
//!   length and a stored body can disagree after a compression decision, and only one of the pair
//!   can be right.
//! - **`Age` is never stored.** It is derived per response from the stored `Date` and the entry's
//!   own age. Storing it would make it a constant that ages in the wrong direction.
//! - **`Date` is stored but not replayed blindly.** It is the origin's clock reading at fill time and
//!   is what `Age` is computed against, so an entry stored without one is given one at fill time:
//!   a cache with no baseline cannot compute `Age` at all.
//!
//! Everything else — including `Set-Cookie`, when a future policy opts into storing it, and
//! `Location` on a `301` — is stored and replayed verbatim. A cache that regenerated headers would
//! be a server pretending to be the origin.

use std::time::{Duration, SystemTime};

use bytes::Bytes;
use hyper::header::{HeaderName, HeaderValue};

/// One stored response: the status, the header pairs, and the bytes.
///
/// Shared rather than owned by each reader, because a hit hands the body to `hyper` while the
/// header list is still being scanned, and copying a 200 KiB page per hit to avoid an `Arc` would
/// undo the reason to cache it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredResponse {
    /// The response status the origin or static layer produced.
    pub status: u16,
    /// The header pairs, in the order they were produced, repeats preserved.
    ///
    /// Never contains `Content-Length` or `Age`; may contain `Date` and `Cache-Control`, which are
    /// also parsed into [`CachingMetadata`] at admission.
    pub headers: Vec<(HeaderName, HeaderValue)>,
    /// The body.
    pub body: Bytes,
}

impl StoredResponse {
    /// How many bytes this entry accounts for, metadata included.
    ///
    /// The body plus a fixed estimate per header pair plus the status. Not the map's own overhead,
    /// which the documentation states is roughly two to three times the counted figure — the bound
    /// is enforced against a number an operator can predict, not against an allocator's answer that
    /// changes between `libc` builds.
    pub fn counted_bytes(&self) -> usize {
        const PER_PAIR: usize = 64;
        self.body.len() + self.headers.len() * PER_PAIR + std::mem::size_of::<u16>()
    }

    /// One header's first value, as text.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.as_str().eq_ignore_ascii_case(name))
            .and_then(|(_, value)| value.to_str().ok())
    }
}

/// What the caching headers of a response say, parsed once at admission.
///
/// `None` lifetime is the load-bearing answer: the response states no freshness of its own, so only
/// a cache rule may give it one. This is why heuristic freshness from `Last-Modified` is never
/// applied — a response the application did not measure is not this server's to age.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CachingMetadata {
    /// `s-maxage`, else `max-age`, else `Expires - Date`. `None` when the response states none.
    ///
    /// `s-maxage` is read first because it is addressed to *this* party: a shared cache obeys it over
    /// `max-age`, which is why the two are not merged.
    pub lifetime: Option<Duration>,
    /// `no-store`: the response may not be held at all, by anybody, and it is not revalidated — it is
    /// not stored.
    pub no_store: bool,
    /// `no-cache`: may be stored, but may not be served without revalidation.
    pub no_cache: bool,
    /// `private`: a shared cache must not hold it.
    pub private: bool,
    /// `must-revalidate`: stale may not be served, not even with `stale-if-error`.
    pub must_revalidate: bool,
    /// `stale-while-revalidate`, in seconds.
    pub stale_while_revalidate: Option<Duration>,
    /// `stale-if-error`, in seconds.
    pub stale_if_error: Option<Duration>,
    /// `immutable`: the client need not revalidate while fresh. Recorded because it is replayed on a
    /// hit; it does not change this server's own freshness arithmetic.
    pub immutable: bool,
    /// `Vary`, as a canonicalised, lowercased, sorted list of field names.
    ///
    /// Empty when the header is absent. `Vary: *` is **not** represented here: it is refused at
    /// admission, because an entry that varies on everything can never be matched and storing it
    /// would only fill a pool with variants nothing can reach.
    pub vary: Vec<String>,
    /// Whether `Vary: *` was stated, which refuses storage.
    pub vary_all: bool,
    /// The cache tags this response carries, from `Surrogate-Key` or `Cache-Tag`.
    ///
    /// **Empty unless `[server.cache.purge] enable_tags` is on**, because a tag is only worth recording if
    /// something can purge by it. Sorted and de-duplicated so a ban is a set comparison rather than a scan,
    /// and bounded — see [`CachingMetadata::MAX_TAGS`] — because an origin that emitted a tag per request
    /// would otherwise make every ban walk an unbounded list.
    pub tags: Vec<String>,
    /// The `Expires` instant as stated, resolved into a lifetime only once the precedence rule runs.
    pub(crate) expires: Option<SystemTime>,
    /// `max-age`, before precedence is applied. Kept so that a later `s-maxage` — which may arrive in
    /// a second `Cache-Control` header — can defer to it without re-reading the first.
    pub(crate) max_age: Option<Duration>,
    /// `s-maxage`, which outranks `max_age` for a shared cache.
    pub(crate) s_maxage: Option<Duration>,
}

impl CachingMetadata {
    /// How many tags one response may name.
    ///
    /// **A bound rather than a preference.** A ban compares against every stored entry's tag set, so an origin
    /// that emitted a tag per request would make each ban proportional to an unbounded list — and the tag index
    /// would grow the same way. Sixteen is enough for the pattern the header exists for (an object, its
    /// category, its owner, a template) and small enough that a ban stays a short comparison.
    pub const MAX_TAGS: usize = 16;

    /// How long one tag may be, in bytes.
    ///
    /// A tag is stored per entry and repeated in an index, so one oversized tag is paid for many times. 128
    /// bytes covers a UUID-namespaced composite and stops a response using the header as storage.
    pub const MAX_TAG_LEN: usize = 128;

    /// Parse the `Cache-Control`, `Expires`, `Vary` and — when asked — the tag headers of a response.
    ///
    /// `wall_now` is the clock reading the entry is being filled at, used only to resolve an
    /// `Expires` into a lifetime relative to the response's own `Date`. A response with no `Date`
    /// has already been given one by the caller, so this sees a complete pair.
    ///
    /// `tags` is whether `[server.cache.purge] enable_tags` is on. **Off by default**, and deliberately not
    /// inferred from the header's presence: a tag nothing can purge by is a string stored and indexed for
    /// nothing, and — because these headers are this server's control metadata — it would also be a header
    /// silently removed from a response on a deployment that never asked for any of it.
    pub fn parse(headers: &[(HeaderName, HeaderValue)], wall_now: SystemTime, tags: bool) -> Self {
        let mut metadata = CachingMetadata::default();

        for (name, value) in headers {
            match name.as_str() {
                "cache-control" => {
                    if let Ok(text) = value.to_str() {
                        metadata.apply_cache_control(text);
                    }
                }
                // A tag list may be split across headers, which is how an application emits one per
                // dimension without joining them itself.
                "surrogate-key" | "cache-tag" if tags => {
                    if let Ok(text) = value.to_str() {
                        metadata.absorb_tags(text);
                    }
                }
                // A second `Expires` is a malformed response; the first is the one that was written
                // beside the `Date` this compares against.
                "expires" if metadata.expires.is_none() => {
                    if let Some(expires) = value.to_str().ok().and_then(parse_http_date) {
                        metadata.expires = Some(expires);
                    }
                }
                "vary" => {
                    if let Ok(text) = value.to_str() {
                        metadata.apply_vary(text);
                    }
                }
                _ => {}
            }
        }

        // **`s-maxage` beats `max-age`, which beats `Expires`** — RFC 9111 §4.2.1. Resolved here, after
        // the whole list has been walked, because the three may appear in any order and in more than
        // one header: deciding while walking would make the answer depend on which came first.
        let date = stored_date(headers).unwrap_or(wall_now);
        metadata.lifetime = metadata.s_maxage.or(metadata.max_age).or_else(|| {
            metadata
                .expires
                .map(|expires| saturating_lifetime(expires, date))
        });

        metadata
    }

    /// The tag set one header value would produce, for a test that checks the bounds without a full response.
    #[cfg(test)]
    pub(crate) fn absorb_for_test(&mut self, text: &str) {
        self.absorb_tags(text);
    }

    /// Absorb tags from headers that were taken out of the stored pair list.
    ///
    /// `Surrogate-Key` and `Cache-Tag` are stripped from a stored entry because they are this server's control
    /// metadata, so [`CachingMetadata::parse`] never sees them when it is handed the pair list a fill is about to
    /// store. This is how the fill tells it about the ones it set aside — and it is a separate call rather than a
    /// second parse so the two orderings cannot disagree about *whether* tags are read: the switch is asked once, at
    /// the strip.
    pub fn absorb_extra_tags(&mut self, headers: &[(HeaderName, HeaderValue)]) {
        for (_, value) in headers {
            if let Ok(text) = value.to_str() {
                self.absorb_tags(text);
            }
        }
    }

    /// Absorb one `Surrogate-Key`/`Cache-Tag` value into the tag set.    ///
    /// Space-separated, which is what both headers use, and `Cache-Tag`'s commas are accepted because Cloudflare's
    /// spelling is the one most applications already emit. **Bounded twice**: a tag longer than
    /// [`CachingMetadata::MAX_TAG_LEN`] is dropped rather than truncated — a truncated tag would be a name
    /// something can purge by without matching what the application meant — and the set stops at
    /// [`CachingMetadata::MAX_TAGS`].
    ///
    /// Dropping rather than refusing the response is deliberate: a tag is an optimisation for invalidation, and an
    /// origin that overruns the bound should lose a tag rather than its cacheability.
    fn absorb_tags(&mut self, text: &str) {
        for tag in text
            .split([' ', ','])
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            if self.tags.len() >= Self::MAX_TAGS {
                return;
            }
            if tag.len() > Self::MAX_TAG_LEN {
                continue;
            }
            if !self.tags.iter().any(|existing| existing == tag) {
                self.tags.push(tag.to_string());
            }
        }
        self.tags.sort_unstable();
    }

    /// Whether any stored tag matches one of `banned`.
    ///
    /// Both sides are sorted at rest, so this is a merge walk rather than a nested loop — and the comparison is
    /// exact and case-sensitive, because a tag is a name the application chose, not a header name.
    pub fn matches_any_tag<S: AsRef<str>>(&self, banned: &[S]) -> bool {
        self.tags.iter().any(|tag| {
            banned
                .iter()
                .any(|candidate| candidate.as_ref() == tag.as_str())
        })
    }

    /// Apply one `Cache-Control` value's directives.
    ///
    /// Directives are matched case-insensitively and an unrecognised one is ignored, which is what
    /// RFC 9111 §5.2.3 says a cache must do with an extension it does not implement.
    fn apply_cache_control(&mut self, text: &str) {
        /// The largest delta-seconds accepted from an origin. The value is untrusted: adding
        /// `Duration::from_secs(u64::MAX)` to an `Instant` panics, so one year is the cap.
        const MAX_DIRECTIVE_SECONDS: u64 = 365 * 24 * 60 * 60;
        for directive in text.split(',') {
            let directive = directive.trim();
            let (name, argument) = match directive.split_once('=') {
                Some((name, argument)) => (name.trim(), Some(argument.trim().trim_matches('"'))),
                None => (directive, None),
            };
            let seconds = || {
                Duration::from_secs(
                    argument
                        .and_then(|value| value.parse::<u64>().ok())
                        .unwrap_or(0)
                        .min(MAX_DIRECTIVE_SECONDS),
                )
            };
            match name.to_ascii_lowercase().as_str() {
                // `s-maxage` is written by an application that knows it is behind a cache, and it
                // outranks `max-age` for exactly that reason. A second one in one value is malformed
                // and the last wins, matching how every browser reads it.
                "s-maxage" => self.s_maxage = Some(seconds()),
                "max-age" => self.max_age = Some(seconds()),
                "no-store" => self.no_store = true,
                "no-cache" => self.no_cache = true,
                "private" => self.private = true,
                "must-revalidate" => self.must_revalidate = true,
                "immutable" => self.immutable = true,
                "stale-while-revalidate" => self.stale_while_revalidate = Some(seconds()),
                "stale-if-error" => self.stale_if_error = Some(seconds()),
                _ => {}
            }
        }
    }

    /// Apply one `Vary` value.
    ///
    /// The list is **canonicalised here and nowhere else**: lowercased and sorted, so that two
    /// responses stating the same fields in different orders produce the same variant key. A cache
    /// that kept the stated order would store two variants where the origin meant one.
    fn apply_vary(&mut self, text: &str) {
        for field in text.split(',') {
            let field = field.trim();
            if field.is_empty() {
                continue;
            }
            if field == "*" {
                self.vary_all = true;
                continue;
            }
            let lower = field.to_ascii_lowercase();
            if !self.vary.contains(&lower) {
                self.vary.push(lower);
            }
        }
        self.vary.sort();
    }

    /// Whether this response may be stored by a shared cache at all, ignoring policy.
    ///
    /// The four refusals a rule cannot override, and the fourth is the one that matters most:
    ///
    /// - **`no-store`** is an absolute prohibition;
    /// - **`private`** is addressed to shared caches exactly as this one is;
    /// - **`Vary: *`** produces an entry nothing can ever match;
    /// - **`Set-Cookie`**, because a stored cookie would hand one client's session to every subsequent client. It is a
    ///   *response* condition rather than a request one, which is why it cannot be expressed in
    ///   `[server.cache.bypass]` — that table is consulted before the response exists.
    ///
    /// The header list is passed rather than read from `self` because a `Set-Cookie` is not part of the metadata
    /// parse: it is a header whose *presence* refuses, and there is nothing about it to remember.
    pub fn may_be_stored(&self, headers: &[(HeaderName, HeaderValue)]) -> bool {
        if self.no_store || self.private || self.vary_all {
            return false;
        }
        !headers.iter().any(|(name, _)| name == "set-cookie")
    }

    /// The freshness lifetime, capped and defaulted by policy.
    ///
    /// The one place the precedence between an origin and a rule lives, so a caller cannot apply it
    /// in two orders:
    ///
    /// 1. an origin lifetime wins when `respect_origin_headers` is on;
    /// 2. otherwise the rule's `ttl` applies;
    /// 3. and either is capped by `max_ttl`.
    ///
    /// **A rule's `ttl` is a fallback, not an override**, except where the rule stated
    /// `respect_origin_headers = false` — which is how the static layer's `max-age=3600` is beaten by
    /// a 15-second rule, and why that key exists per rule.
    pub fn effective_lifetime(
        &self,
        policy_ttl: Duration,
        respect_origin_headers: bool,
        max_ttl: Duration,
    ) -> Duration {
        let chosen = match (respect_origin_headers, self.lifetime) {
            (true, Some(origin)) => origin,
            _ => policy_ttl,
        };
        chosen.min(max_ttl)
    }
}

/// Parse an HTTP date, as `Expires` and `Date` state it.
///
/// Three formats are permitted by RFC 9110 §5.6.7 and `httpdate` accepts all three; anything else is a
/// malformed header, which is treated as absent rather than as an error. A cache that refused a response
/// because its `Expires` was unparseable would be refusing an answer the client could have had.
fn parse_http_date(text: &str) -> Option<SystemTime> {
    httpdate::parse_http_date(text.trim()).ok()
}

/// The `Date` a response carries, as a wall-clock instant.
fn stored_date(headers: &[(HeaderName, HeaderValue)]) -> Option<SystemTime> {
    headers
        .iter()
        .find(|(name, _)| name.as_str() == "date")
        .and_then(|(_, value)| value.to_str().ok())
        .and_then(parse_http_date)
}

/// `Expires` minus `Date`, saturating at zero rather than underflowing.
///
/// A response whose `Expires` is in the past is **already stale**, and `Duration::ZERO` says that.
/// Subtracting the other way would be a panic in a debug build and an enormous lifetime in a release
/// one — the worst possible pair of answers for the same input.
fn saturating_lifetime(expires: SystemTime, date: SystemTime) -> Duration {
    expires.duration_since(date).unwrap_or(Duration::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_stale_directives_are_clamped() {
        let mut metadata = CachingMetadata::default();
        metadata.apply_cache_control(
            "max-age=60, stale-while-revalidate=18446744073709551615, \
             stale-if-error=99999999999999999999",
        );
        let year = Duration::from_secs(365 * 24 * 60 * 60);
        assert!(metadata.stale_while_revalidate.unwrap() <= year);
        assert!(metadata.stale_if_error.unwrap() <= year);
        assert_eq!(metadata.max_age, Some(Duration::from_secs(60)));
    }
}
