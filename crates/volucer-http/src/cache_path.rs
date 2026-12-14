//! The cache as one request sees it: decide, look up, answer, and fill.
//!
//! # Why this is one module rather than code in `prepare`
//!
//! `prepare` has three response producers — the static layer, an origin and a worker — and the plan's rule is
//! that policy is implemented **once** and applied by an adapter, not three times beside three producers. So the
//! decision and the lookup live here, and each producer calls [`CacheFill::store`] on its way out.
//!
//! # The two halves, and why they are separate calls
//!
//! A lookup can happen before any work. A fill can only happen after the response exists. Between them the request
//! may be answered by a file, an origin or a worker, and the cache does not care which: the stored value is what
//! the client would have received. That is what lets one rule set govern a FastCGI pool and an `upstream` origin
//! identically, and it is the property the plan calls "policy is a pure function of the request".
//!
//! # What is not here
//!
//! Request collapse (one fill for concurrent identical requests), `stale-while-revalidate` and `stale-if-error`
//! are phase 3. Until then a stale entry is simply not served and the origin is asked: correct, and slower than it
//! will be. Nothing in this module depends on them arriving.

use std::time::Instant;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Body;
use hyper::header::{
    HeaderName, HeaderValue, AGE, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, DATE,
    IF_MODIFIED_SINCE, IF_NONE_MATCH, VARY,
};
use hyper::{Response, StatusCode as HyperStatus};

use volucer_cache::{
    CachingMetadata, Entry, EntryTiming, Freshness, KeyRequest, MethodClass, Pools, PrimaryKey,
    StoredResponse, VariantKey,
};
use volucer_core::cache::{CacheDecision, CacheRequest, ResolvedSiteCache};

use crate::listener::{body_of, ResponseBody};

/// What the cache decided about this request, and what it needs to answer it later.
///
/// Built once, before any work is done, and carried to whichever producer answers.
///
/// **Owns its policy and borrows nothing from the request.** The policy is `Copy` and borrows only from the
/// generation snapshot, which outlives the request; the request's path and host are consumed into the primary key
/// here rather than kept, because `prepare` moves `parts` into the dispatch task and a borrow of it would make that
/// move impossible. The request headers are therefore taken by [`CacheFill::store`] at fill time, from the clone
/// `prepare` already makes for compression.
pub(crate) struct CacheFill<'a> {
    /// The policy in force, borrowed from the resolved site of this generation.
    policy: volucer_core::cache::EffectiveCachePolicy<'a>,
    /// The pool this site's entries live in, or `None` when the assignment has no store for it.
    store: Option<std::sync::Arc<volucer_cache::Store>>,
    /// The URL this request names.
    primary: PrimaryKey,
    /// The key policy, for the configured `vary_headers` that augment the response's own `Vary`.
    key: &'a volucer_core::config::CacheKeyConfig,
    /// The deployment's cap on any entry's lifetime.
    max_ttl: std::time::Duration,
    /// The hard denial conditions, so a response's status can be refused after it exists.
    ///
    /// **`[server.cache.bypass] status_codes` is a response condition and cannot be asked at request time**, which
    /// is why it rides here rather than being consumed where the policy is decided: the request-stage matcher has
    /// no status to test. Without it in hand the key would parse, validate, appear in `volucer check` and refuse
    /// nothing — a documented safety feature that is silently a no-op, which is worse than an absent one.
    bypass: &'a volucer_core::cache::ResolvedBypass,
    /// Whether this request may **fill** an entry, as opposed to merely reading one.
    ///
    /// True only for `GET`. A `HEAD` reads a `GET` entry — RFC 9110 §9.3.2 requires it to answer with the same
    /// header section, and `hyper` suppresses the body — but it must never *create* one, because a `HEAD`
    /// response's body is empty while its `Content-Length` describes bytes that were not sent. Storing that
    /// produces an entry which answers the next `GET` with a truncated body and the file's full length: a
    /// corruption with no visible cause, and one this flag exists to make unrepresentable.
    may_fill: bool,
}

impl CacheFill<'_> {
    /// Whether this policy lets a file the static layer served be stored.
    ///
    /// Off by default, **even when dynamic caching is on**, because a static cache hit can outlive the deploy that
    /// replaced the file. A deployment that wants it either has versioned URLs or an invalidation path it has
    /// tested; both are statements rather than defaults.
    pub(crate) fn allows_static(&self) -> bool {
        self.policy.allow_static
    }
}

/// Build the cache decision for a request, and look the answer up.
///
/// Returns `Some(response)` when an entry answers the request, and `None` when the caller must produce a response —
/// carrying a [`CacheFill`] it should offer the result to on the way out.
///
/// **Only `site_policy` outlives the call.** The request's own fields are consumed into the key here and are not kept,
/// which is what lets `prepare` later move `parts` into a dispatch task: a `CacheFill` that borrowed the request's
/// `Host` would make that move impossible, and the compiler is right to refuse it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn lookup<'a>(
    site_policy: Option<&'a ResolvedSiteCache>,
    pools: &Pools,
    site: &str,
    scheme: &str,
    host: Option<&str>,
    generation: u64,
    method: &hyper::Method,
    path: &str,
    query: &str,
    headers: &hyper::HeaderMap,
) -> (Option<Response<ResponseBody>>, Option<CacheFill<'a>>) {
    let Some(policy_source) = site_policy else {
        return (None, None);
    };
    // The matcher needs a `HeaderLookup` and the method as text. Both borrowed from what the caller already has.
    let method_text = method.as_str();
    let lookup = crate::listener::HttpHeaders::new(headers);
    let request = CacheRequest {
        // **Without its query string**, which the matcher's own documentation requires: a rule matches a path, and
        // an extension tested against `"/a.css?v=1"` would find none.
        path,
        method: method_text,
        host,
        headers: &lookup,
    };
    let CacheDecision::Cache(policy) = policy_source.decide(&request) else {
        // Disabled or bypassed: no store is consulted and nothing will be filled, which is the whole cost of a
        // deployment that does not cache.
        return (None, None);
    };
    let Some(store) = pools.for_site(site).cloned() else {
        return (None, None);
    };

    let key_request = KeyRequest {
        site,
        scheme,
        host,
        path,
        query,
        method: MethodClass::Get,
        generation,
        rule: policy.rule,
    };
    let primary = PrimaryKey::build(&key_request, &policy_source.key);
    let key = &policy_source.key;
    let max_ttl = policy_source.max_ttl.as_duration();
    let fill = CacheFill {
        policy,
        store: Some(store.clone()),
        primary: primary.clone(),
        key,
        max_ttl,
        bypass: &policy_source.bypass,
        // **Only a `GET` may create an entry.** See the field's documentation: a stored `HEAD` answers the next
        // `GET` with an empty body and the file's full length.
        may_fill: method == hyper::Method::GET,
    };

    // **Which fields this URL varies by is a property of what was stored**, so it is asked of the store before a
    // variant key can be built. `None` means nothing is stored for the URL, which is a miss without a shard lookup —
    // and a miss that must still be counted, or a cold cache reports `miss` 0.
    let Some(vary) = store.vary_fields(&primary) else {
        store.count_miss();
        return (None, Some(fill));
    };
    // The response's own `Vary` plus the policy's `vary_headers`, which is what a fill will store and therefore what
    // a lookup must ask for.
    let fields = with_configured_vary(vary, &fill.key.vary_headers);
    let variant = VariantKey::build(&primary, &fields, &lookup);
    let now = Instant::now();

    let volucer_cache::Lookup::Hit(entry) = store.lookup(&variant, now) else {
        return (None, Some(fill));
    };

    let freshness = entry.timing.freshness(
        now,
        entry.lifetime,
        &entry.metadata,
        policy.stale_while_revalidate.as_duration(),
        policy.stale_if_error.as_duration(),
    );
    let Freshness::Fresh { age } = freshness else {
        // Stale or expired. Phase 3 will serve a stale copy while one request refreshes it; until then the origin
        // is asked, and the entry is left in place so a later request can still be answered if it becomes valid.
        return (None, Some(fill));
    };

    let response = answer(&entry, age, headers);
    (Some(response), Some(fill))
}

impl CacheFill<'_> {
    /// Offer a response to the cache, and return it unchanged.
    ///
    /// A response this cannot hold is returned as it arrived: the object is streamed to the client and simply not
    /// kept. Every refusal here is silent on the request path — a cache that logged every page it declined would
    /// be a log nobody reads — except a too-large answer, which is a debug line naming the bound an operator
    /// should raise.
    ///
    /// **Only an exactly measured body is collected.** A `Full<Bytes>` answer knows its length, and so does a
    /// static file; a relayed response and an origin's `Incoming` do not, and reading one to see how big it is
    /// would turn a stream into an out-of-memory. That is the plan's "no unknown-length publication", and the
    /// `size_hint` check is how it is enforced rather than promised.
    pub(crate) async fn store(
        self,
        response: Response<ResponseBody>,
        status: u16,
        headers: &hyper::HeaderMap,
    ) -> Response<ResponseBody> {
        // A `HEAD` reads an entry but never creates one: its body is empty while its `Content-Length` describes bytes
        // that were not sent.
        if !self.may_fill {
            return response;
        }
        let Some(store) = self.store.as_ref() else {
            return response;
        };
        // **The second half of the policy, decided where the status finally exists.** Two things come from it and
        // both would be silently wrong if computed from the request-stage policy instead:
        //
        // - **admission**, because a rule may narrow to `[200]` and a status-only overlay may opt a `404` in. Asking
        //   `stores_status` alone would ignore the overlays, so `negative-caching` would document a lifetime it never
        //   applied and a rule narrowing to `[200]` would refuse a `404` the deployment had asked for;
        // - **the lifetime**, because a `404`'s `ttl` and a status rule's `ttl` are only known once the status is.
        //
        // The bypass table is consulted here for the same reason: `status_codes` under `[server.cache.bypass]` is
        // the one condition in that table that describes a response rather than a request.
        let response_policy = self.policy.for_status(status);
        if !response_policy.stores || self.bypass.refuses_status(status) {
            return response;
        }
        let Some(exact) = response.body().size_hint().exact() else {
            return response;
        };
        let limit = store.plan().max_object_bytes.as_usize();
        if exact as usize > limit {
            tracing::debug!(
                pool = store.name(),
                bytes = exact,
                max_object_bytes = limit,
                "a response was not cached because it is larger than the pool's object bound"
            );
            return response;
        }

        // Taken apart so the body can be read and the head rebuilt. A `Response` cannot be polled once it has been
        // polled, and the parts are what a stored entry is made of anyway.
        let (parts, body) = response.into_parts();
        let collected = match body.collect().await {
            Ok(collected) => collected,
            // The body failed while being read for the cache. The bytes are gone, so the honest answer is an error
            // rather than a truncated response.
            Err(err) => {
                tracing::debug!(%err, "a response body failed while it was being read for the cache");
                return error_response();
            }
        };
        // A trailer section has nowhere to go in a stored entry, so an answer that carries one is relayed whole and
        // not kept. Refusing is the only way to keep both the promise the trailers make and the entry's shape.
        if collected.trailers().is_some() {
            let bytes = collected.to_bytes();
            return rebuild(parts, bytes);
        }
        let bytes = collected.to_bytes();

        let stored = self.storable(&parts, bytes.clone(), response_policy);
        if let Some(entry) = stored {
            let variant = VariantKey::build(&self.primary, &entry.metadata.vary, &Headers(headers));
            if store.insert(&variant, entry, Instant::now()).is_err() {
                // A refusal is a decision, and the store has already counted it and logged the reason.
            }
        }
        rebuild(parts, bytes)
    }

    /// Turn a response's head and body into an entry, or say why it is not storable.
    ///
    /// `policy` is the [`ResponsePolicy`] for this status, not the request-stage policy: its `ttl` is the one the
    /// deployment asked for a `404` or a status-only rule asked for its statuses, and using the matched rule's
    /// instead would ignore both.
    ///
    /// The three refusals a rule cannot override — `no-store`, `private` and `Vary: *` — are decided by
    /// [`CachingMetadata::may_be_stored`]. What is decided here is the two this server adds:
    ///
    /// - **`require_public`**: a rule may insist the application said `public` or `s-maxage`, because a response that
    ///   says nothing about cacheability is not this server's to age.
    /// - **a lifetime of zero**, which means the entry is stale the instant it is stored and would only occupy bytes.
    fn storable(
        &self,
        parts: &hyper::http::response::Parts,
        body: Bytes,
        policy: volucer_core::cache::ResponsePolicy<'_>,
    ) -> Option<Entry> {
        let mut pairs: Vec<(HeaderName, HeaderValue)> = Vec::with_capacity(parts.headers.len());
        for (name, value) in &parts.headers {
            // Four headers a cache handles by rule rather than replaying — see `volucer_cache::value`. The
            // hop-by-hop names and `Content-Length` are already gone by the time a response reaches here, so this
            // is the cache's own list and it is deliberately short.
            if volucer_cache::is_storage_metadata(name.as_str()) {
                continue;
            }
            pairs.push((name.clone(), value.clone()));
        }
        // **`Date` is stamped when the origin sent none**, because `Age` cannot be computed without a baseline and
        // a cache that reported no age would let a downstream cache treat a ten-minute-old copy as new.
        if !pairs.iter().any(|(name, _)| name == DATE) {
            if let Ok(value) =
                HeaderValue::from_str(&httpdate::fmt_http_date(std::time::SystemTime::now()))
            {
                pairs.push((DATE, value));
            }
        }
        let wall_now = std::time::SystemTime::now();
        let metadata = CachingMetadata::parse(&pairs, wall_now);
        if !metadata.may_be_stored(&pairs) {
            return None;
        }
        if policy.require_public {
            let declares_public = pairs
                .iter()
                .filter(|(name, _)| name == CACHE_CONTROL)
                .filter_map(|(_, value)| value.to_str().ok())
                .any(|text| {
                    let lower = text.to_ascii_lowercase();
                    lower.split(',').any(|directive| {
                        let directive = directive.trim();
                        directive == "public" || directive.starts_with("s-maxage")
                    })
                });
            if !declares_public {
                return None;
            }
        }
        // **The policy's own `vary_headers` augment the response's `Vary`**, and the public header is rewritten so a
        // downstream cache sees the same representation boundary this one uses. Without the rewrite, a client could
        // be sent a variant it did not ask for and could not tell apart.
        let vary = with_configured_vary(metadata.vary.clone(), &self.key.vary_headers);
        let mut metadata = metadata;
        metadata.vary = vary.clone();

        let lifetime = metadata.effective_lifetime(
            policy.ttl.as_duration(),
            self.policy.respect_origin_headers,
            self.max_ttl,
        );
        if lifetime.is_zero() {
            return None;
        }
        // The rewritten `Vary`, in the pair list that is about to be stored. Applied after the parse so the stored
        // list is what a lookup will ask for.
        if !vary.is_empty() {
            pairs.retain(|(name, _)| name != VARY);
            if let Ok(value) = HeaderValue::from_str(&vary.join(", ")) {
                pairs.push((VARY, value));
            }
        }
        // **The stale windows the entry is stored with are the resolved ones.** The origin's own statement wins and
        // the policy's is written in where the origin said nothing — which is the same precedence
        // [`EntryTiming::freshness`] applies. Doing it at fill rather than leaving both `None` matters for the
        // store: `dead_at` is computed from the entry, so an entry stored with no window would be discarded at
        // expiry and could never be served stale even where the policy permits it.
        metadata.stale_while_revalidate = Some(
            metadata
                .stale_while_revalidate
                .unwrap_or(policy.stale_while_revalidate.as_duration()),
        );
        metadata.stale_if_error = Some(
            metadata
                .stale_if_error
                .unwrap_or(policy.stale_if_error.as_duration()),
        );
        let date = pairs
            .iter()
            .find(|(name, _)| name == DATE)
            .and_then(|(_, value)| value.to_str().ok())
            .and_then(|text| httpdate::parse_http_date(text).ok())
            .unwrap_or(wall_now);

        // **One instant for both readings.** `stored_at` and `stored_wall` are taken back to back so the two
        // halves of `Age` — the upstream stay and the residence here — are measured from the same moment, and a
        // clock read in between cannot make them add up to a second more than has passed.
        Some(Entry {
            response: StoredResponse {
                status: parts.status.as_u16(),
                headers: pairs,
                body,
            },
            timing: EntryTiming {
                stored_at: Instant::now(),
                stored_wall: wall_now,
                date,
            },
            metadata,
            lifetime,
            tags: Vec::new(),
        })
    }
}

/// Rebuild a response from the parts a cache read took out of it, with the body it already had.
fn rebuild(parts: hyper::http::response::Parts, body: Bytes) -> Response<ResponseBody> {
    let mut response = Response::builder().status(parts.status);
    if let Some(headers) = response.headers_mut() {
        *headers = parts.headers;
    }
    // A response with an extension would lose it here. The cache sits after every producer that uses one — a
    // `Tunnel` never reaches it, because `handle` returns a switched response before this — and the diagnostic
    // header is added by `handle`, not stored, so there is nothing to preserve.
    response
        .body(body_of(body))
        .unwrap_or_else(|_| error_response())
}

/// The refusal to send when a body could not be read back.
fn error_response() -> Response<ResponseBody> {
    Response::builder()
        .status(HyperStatus::INTERNAL_SERVER_ERROR)
        .body(body_of(Bytes::new()))
        .expect("a 500 with an empty body is a valid response")
}

/// Build the response an entry answers with: the stored head, `Age`, and a `304` when the client already has it.
///
/// # Why `Content-Length` is written here rather than stored
///
/// A stored length and a stored body can disagree — after a compression decision, or after a `HEAD` — and only one
/// of the pair can be right. Writing it from the bytes actually sent is the same rule
/// [`crate::listener::from_cgi`] follows, and it is why the header is on
/// [`volucer_cache::is_storage_metadata`]'s list.
///
/// # Why a `304` is decided here rather than by the origin
///
/// A entry that was stored had a validator, or it would not have been worth storing: `ETag` and `Last-Modified` are
/// what make a cached response cheap to revalidate. Answering the conditional request from the entry is what makes
/// the hit a hit rather than a round trip that happens to end in a `304`.
fn answer(
    entry: &Entry,
    age: std::time::Duration,
    request_headers: &hyper::HeaderMap,
) -> Response<ResponseBody> {
    let mut builder = Response::builder().status(entry.response.status);
    if let Some(headers) = builder.headers_mut() {
        for (name, value) in &entry.response.headers {
            headers.append(name, value.clone());
        }
        headers.insert(AGE, volucer_cache::age_value(age));
    }

    if not_modified(entry, request_headers) {
        if let Some(headers) = builder.headers_mut() {
            // **A `304` carries no body and no length.** RFC 9110 §15.4.5: the response is the header section the
            // client already has, so claiming a length would describe bytes that are not sent.
            headers.remove(CONTENT_LENGTH);
            headers.remove(CONTENT_TYPE);
        }
        return builder
            .status(HyperStatus::NOT_MODIFIED)
            .body(body_of(Bytes::new()))
            .unwrap_or_else(|_| error_response());
    }

    if let Some(headers) = builder.headers_mut() {
        if let Ok(value) = HeaderValue::from_str(&entry.response.body.len().to_string()) {
            headers.insert(CONTENT_LENGTH, value);
        }
    }
    builder
        .body(body_of(entry.response.body.clone()))
        .unwrap_or_else(|_| error_response())
}

/// Whether the client already holds this representation.
///
/// `If-None-Match` is compared by exact tag, with `*` matching any stored tag; a `W/` prefix is stripped from both
/// sides because a weak validator is a statement about equivalence and this server holds the exact bytes. Only when
/// the request states no `If-None-Match` is `If-Modified-Since` consulted, which is the precedence RFC 9110 §13.1.3
/// states.
fn not_modified(entry: &Entry, request_headers: &hyper::HeaderMap) -> bool {
    if let Some(value) = request_headers
        .get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
    {
        let Some(tag) = entry.response.header("etag") else {
            return false;
        };
        if value.trim() == "*" {
            return true;
        }
        return value.split(',').any(|candidate| {
            let candidate = candidate.trim().trim_start_matches("W/");
            candidate == tag.trim().trim_start_matches("W/")
        });
    }
    let Some(since) = request_headers
        .get(IF_MODIFIED_SINCE)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| httpdate::parse_http_date(text.trim()).ok())
    else {
        return false;
    };
    let Some(modified) = entry
        .response
        .header("last-modified")
        .and_then(|text| httpdate::parse_http_date(text.trim()).ok())
    else {
        return false;
    };
    // Not newer than what the client has, so it is the same representation.
    modified <= since
}

/// The response's own `Vary` fields plus the policy's, canonicalised and de-duplicated.
///
/// `vary_headers` is an *addition* to what the response named, never a replacement: an origin that varies on
/// `Accept-Language` said so about its own answer, and a deployment naming `Accept-Encoding` in configuration has
/// not unsaid it. The result is sorted so two spellings of one boundary cannot make two entries.
fn with_configured_vary(mut fields: Vec<String>, configured: &[String]) -> Vec<String> {
    for field in configured {
        let lower = field.trim().to_ascii_lowercase();
        if !lower.is_empty() && !fields.contains(&lower) {
            fields.push(lower);
        }
    }
    fields.sort();
    fields
}

/// `HeaderLookup` over the request's header map, for a variant key and for a fill.
struct Headers<'a>(&'a hyper::HeaderMap);

impl volucer_core::HeaderLookup for Headers<'_> {
    fn header(&self, name: &str) -> Option<&str> {
        self.0.get(name).and_then(|value| value.to_str().ok())
    }
}
