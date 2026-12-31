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
//! # Stampede control, and why the refresh owner is a normal request
//!
//! A miss and a stale hit are both answered by asking the origin, so both are places where a hundred concurrent
//! clients become a hundred backend requests. [`collapse`] makes exactly one of them the **owner** of the fill;
//! the rest join it. That is the whole of request collapse.
//!
//! `stale-while-revalidate` needs one more decision, and this module makes it the plain one: the owner is a real
//! request that was going to reach the origin anyway, so it refreshes by being answered normally and returning the
//! **fresh** response, while every other request is answered from the stale entry immediately. Nothing is
//! fabricated — no synthetic request, no invented peer address, no second access-log line — which is why this is
//! one branch here rather than a task that has to re-enter `prepare` while suppressing everything that would
//! judge a client. The cost is that the owner pays the origin's latency; the benefit is that nobody else does, and
//! that every log line still describes a request somebody made.
//!
//! `stale-if-error` is the other half: the stale entry is carried on the fill, and served instead of the origin's
//! answer when that answer is a failure. See [`CacheFill::serve_stale`].
//!
//! # One outcome per request, settled at the front-end
//!
//! A request's outcome is not decided in one place — the lookup knows it is going to a producer, the producer knows
//! whether it failed, and a `stale-if-error` serve replaces the answer afterwards. So nothing counts where it
//! decides: each step *states* what it knows into a [`Report`], and [`Report::finish`] records the last statement
//! once, at the single point every response passes through.
//!
//! That is what makes `volucer_cache_lookup_total` a partition rather than a tally of decisions, and it is also why
//! the diagnostic header reaches responses a cache cannot hold. A relayed body, a `5xx`, a gRPC reply and an error
//! page never call [`CacheFill::store`], so a word written there would be missing from exactly the responses an
//! operator is looking at.
//!
//! # What is not here
//!
//! Nothing yet: phases 1–3 of the plan are implemented. A detached refresh — one that produces a fresh copy without
//! any client waiting for it — is not, and is the one piece the `stale-while-revalidate` notes above explain.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Body;
use hyper::header::{
    HeaderName, HeaderValue, AGE, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, DATE,
    IF_MODIFIED_SINCE, IF_NONE_MATCH, VARY,
};
use hyper::{Response, StatusCode as HyperStatus};

use volucer_cache::{
    CachingMetadata, Entry, EntryTiming, Flight, Freshness, KeyRequest, MethodClass, Pools,
    PrimaryKey, StaleCause, StoredResponse, VariantKey, Waited,
};
use volucer_core::cache::{CacheDecision, CacheRequest, ResolvedSiteCache};

use crate::listener::{body_of, ResponseBody};

/// The name of the diagnostic header, written only when `[server.cache] diagnostic = true`.
///
/// A header rather than a log line because the question it answers — "is *this* response cached, and by which
/// path" — is asked from a browser's network panel or a `curl -I`, where a log is not.
pub(crate) const DIAGNOSTIC_HEADER: &str = "x-volucer-cache";

/// What the cache did with this request, as the diagnostic header reports it.
///
/// **A closed set, and deliberately coarse.** It never names a key, a pool, a tag or a backend: the header is
/// public, and each of those is either unbounded or a disclosure. `UNCACHED` covers both a site with no cache and
/// a request a bypass table refused, because an operator asking "why is this not cached" is answered by the
/// `volucer check` output for their rule table, not by a word in a public header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// A fresh entry answered the request.
    Hit,
    /// A stale entry answered while this request refreshed it: this request was the owner.
    Refresh,
    /// A stale entry answered immediately because another request was already refreshing it.
    Stale,
    /// A stale entry answered because the origin failed.
    Error,
    /// Nothing usable was cached; the origin answered.
    Miss,
    /// A bypass table refused the request, or this site has no cache.
    Uncached,
}

impl Outcome {
    /// The header value.
    fn as_str(self) -> &'static str {
        match self {
            Outcome::Hit => "HIT",
            Outcome::Refresh => "REFRESH",
            Outcome::Stale => "STALE",
            Outcome::Error => "ERROR",
            Outcome::Miss => "MISS",
            Outcome::Uncached => "UNCACHED",
        }
    }

    /// This outcome as the number [`Diagnostic`] carries across an `await`.
    ///
    /// Deliberately **not** `NONE` for the first variant: the number is stored in a flag whose zero means "nothing is
    /// owed", so a variant numbering from zero would make `HIT` indistinguishable from no debt. The mapping is
    /// internal to this module and both directions are tested against each other.
    fn number(self) -> u8 {
        match self {
            Outcome::Hit => 1,
            Outcome::Refresh => 2,
            Outcome::Stale => 3,
            Outcome::Error => 4,
            Outcome::Miss => 5,
            Outcome::Uncached => 6,
        }
    }

    /// The inverse of [`Outcome::number`], with `UNCACHED` for the "nothing is owed" zero.
    fn from_number(number: u8) -> Outcome {
        match number {
            1 => Outcome::Hit,
            2 => Outcome::Refresh,
            3 => Outcome::Stale,
            4 => Outcome::Error,
            5 => Outcome::Miss,
            _ => Outcome::Uncached,
        }
    }
}

/// What the cache did with one request: the word its response carries, and the counter its traffic belongs to.
///
/// **A property of the request, not of a producer.** A response can be produced by a redirect, a static file, an
/// origin, a worker, a gRPC reply or an error page, and several of those never reach a fill — so asking each producer
/// to remember the header is a list that will be incomplete, and the response that was forgotten then carries no
/// header at all. That is the worst reading available, because it is indistinguishable from a request the cache never
/// saw.
///
/// So one question is asked, at the one point every response passes through: *what did the cache do for this
/// request?* Producers do not answer it; they **state** it, as often as they learn something better, and
/// [`Report::finish`] records the last statement. A request that counted a revalidation on its way to the origin and
/// was then answered from a stale copy says `STALE` in the end, because that is what happened.
///
/// Keeping the counter here rather than at each decision is what makes the metric a partition: one request, one
/// counter, whatever path it took.
///
/// Everything is an atomic rather than a `Cell` because a [`CacheFill`] carrying this crosses an `await`, and a
/// future holding a `&Cell` is not `Send`.
pub(crate) struct Report {
    /// The pool this request's outcome belongs to, or `None` when the site's assignment has no store.
    ///
    /// `None` is not "not yet"; it is the answer for a site with no pool, and it makes the counting a no-op rather
    /// than a second question every call site has to ask. Set once, before the lookup, so nothing downstream has to —
    /// which is why this is a `OnceLock` and not a plain field: it is written through a shared reference that was
    /// created before the site existed.
    ///
    /// `OnceLock<Option<_>>` rather than `OnceLock<_>` so that "this site has no pool" is a recorded answer too, and
    /// not a state that reads like a request still deciding.
    store: OnceLock<Option<Arc<volucer_cache::Store>>>,
    /// Set as soon as the site's policy is known, so a response that predates the lookup is still stamped.
    enabled: AtomicBool,
    /// The word this request's response owes, as an [`Outcome::number`].
    word: AtomicU8,
    /// The counter this request's traffic belongs to, as a [`volucer_cache::Result::number`], or [`NOT_COUNTED`].
    counter: AtomicU8,
    /// Why this request was not cached, as `BypassReason::index() + 1`, or `0` when it was not a
    /// bypass. Carried to [`Report::finish`] so the reason counter moves at the same single point
    /// the outcome does.
    bypass_reason: AtomicU8,
    /// Whether this request's response must have `Surrogate-Key` / `Cache-Tag` removed before a client sees it.
    ///
    /// **The half of tag ingestion that a stored copy cannot cover.** `[server.cache.purge] enable_tags` makes those
    /// headers this server's control metadata, so they must never reach a public client — but stripping them only
    /// from the copy written into the store left them on every response a cache does not hold: the fill that stored
    /// one, and every bypassed request, which is any request carrying `Cookie` or `Authorization` and therefore every
    /// logged-in user. The header appeared on misses and vanished on hits.
    ///
    /// Deciding it here rather than in `offer` is what covers the bypassed request, because a bypassed request never
    /// reaches `offer` at all. Applied by [`Report::finish`], which is the one point every response passes through.
    hides_tags: AtomicBool,
    /// Set by [`Report::finish`]. A second settlement would count one request twice.
    settled: AtomicBool,
}

/// A request whose outcome is not counted, because it never reached a pool or never reached the cache.
const NOT_COUNTED: u8 = 0;

impl Report {
    /// A request that has not been answered by the cache, on a site whose policy is not yet known.
    pub(crate) fn new() -> Self {
        Report {
            store: OnceLock::new(),
            enabled: AtomicBool::new(false),
            word: AtomicU8::new(Outcome::Uncached.number()),
            counter: AtomicU8::new(NOT_COUNTED),
            bypass_reason: AtomicU8::new(0),
            hides_tags: AtomicBool::new(false),
            settled: AtomicBool::new(false),
        }
    }

    /// Ask for the header on this request's response.
    ///
    /// Called as soon as the site's policy is known, which is *before* the cache is consulted: the answers that never
    /// reach the cache — a route redirect, a site that serves only files — are exactly the ones an operator needs a
    /// word for, and they would be missed by enabling this at the lookup.
    pub(crate) fn enable(&self) {
        self.enabled.store(true, Ordering::Relaxed);
    }

    /// Strip an origin's invalidation tags from this request's response, whatever answered it.
    ///
    /// Set from the same policy that decides whether the origin's tags are **read**, because accepting a header as
    /// control metadata and letting it reach a client are the same decision seen from two sides — and a deployment
    /// that turned one on without the other would be publishing the invalidation handles it can be purged by.
    ///
    /// Applied in [`Report::finish`] rather than in the fill, because the responses that most need it are the ones a
    /// fill never sees: any request carrying `Cookie` or `Authorization` is bypassed before a fill exists.
    pub(crate) fn hide_tags(&self) {
        self.hides_tags.store(true, Ordering::Relaxed);
    }

    /// Attach the pool this request's outcome belongs to.
    ///
    /// Called once, as soon as the site is known. A second call is ignored, because the pool a request belongs to is
    /// a property of which site answered it.
    pub(crate) fn attach(&self, store: Option<Arc<volucer_cache::Store>>) {
        let _ = self.store.set(store);
    }

    /// State what this request did, if nothing better has been stated since.
    ///
    /// **The last statement wins**, which is why this is an assignment and not a comparison: each caller knows more
    /// than the one before it — a lookup knows it is going to a producer, the producer knows whether it failed — and
    /// the response is the place the final answer belongs.
    fn state(&self, word: Outcome, counter: volucer_cache::Result) {
        self.word.store(word.number(), Ordering::Relaxed);
        self.counter.store(counter.number(), Ordering::Relaxed);
    }

    /// Record why this request was not served by the cache, for `volucer_cache_bypass_total`.
    fn bypass(&self, reason: volucer_cache::metrics::BypassReason) {
        self.bypass_reason
            .store(reason.index() as u8 + 1, Ordering::Relaxed);
    }

    /// Record this request's outcome and write its word, at the end of the only path every response takes.
    ///
    /// **The counter and the header are settled here together but independently**, which matters: a deployment that
    /// does not want a public header still wants its hit ratio, and settling them as one would make the metrics of
    /// such a deployment vanish.
    ///
    /// **The tag strip is the third thing settled here, and it is here for the same reason as the other two.** It has
    /// to reach a response a fill never produced — a bypassed request, a `304`, an error page — so anywhere earlier is
    /// a place some answer does not pass through.
    pub(crate) fn finish(&self, response: &mut Response<ResponseBody>) {
        if self.settled.swap(true, Ordering::Relaxed) {
            return;
        }
        if self.hides_tags.load(Ordering::Relaxed) {
            response.headers_mut().remove("surrogate-key");
            response.headers_mut().remove("cache-tag");
        }
        if let Some(store) = self.store.get().and_then(Option::as_ref) {
            if let Some(counter) =
                volucer_cache::Result::from_number(self.counter.load(Ordering::Relaxed))
            {
                store.count_outcome(counter);
            }
            let reason = self.bypass_reason.load(Ordering::Relaxed);
            if reason != 0 {
                if let Some(reason) =
                    volucer_cache::metrics::BypassReason::ALL.get(reason as usize - 1)
                {
                    store.count_bypass_reason(*reason);
                }
            }
        }
        if self.enabled.load(Ordering::Relaxed) {
            let word = Outcome::from_number(self.word.load(Ordering::Relaxed));
            stamp(response, word);
        }
    }
}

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
    store: Option<Arc<volucer_cache::Store>>,
    /// The URL this request names.
    primary: PrimaryKey,
    /// The key policy, for the configured `vary_headers` that augment the response's own `Vary`.
    key: &'a volucer_core::config::CacheKeyConfig,
    /// The deployment's cap on any entry's lifetime.
    max_ttl: Duration,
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
    /// This request's outcome, shared with the lookup that built the fill.
    ///
    /// Shared rather than copied because the same value crosses the whole request: the lookup states what it knows,
    /// the fill states what *it* knows, and `finish` records whichever statement came last. A `&Report` also keeps
    /// this a `Send` future, which a `Cell` inside it would not.
    report: &'a Report,
    /// The ownership of the fill this request is making, when it is the owner.
    ///
    /// Held rather than dropped after the lookup because the **fill is what ends it**: the guard releases the
    /// waiters when this value is dropped, and that must happen after the entry is stored. Its placement here is
    /// therefore the whole ordering of a collapsed fill.
    flight: Option<Flight>,
    /// The stale entry this request may answer with if the origin fails.
    ///
    /// Carried from a `stale-if-error` lookup, which is the case where the entry is not servable *now* — the
    /// request must ask the origin, and this is the answer if asking goes wrong. `None` for a fresh miss, where
    /// there is nothing old to fall back to.
    stale: Option<Stale>,
    /// The invalidation generation this request saw before it reached a producer.
    ///
    /// **The whole of the race between a purge and an in-flight fill.** The fill asks the origin after taking this
    /// reading, so a purge that lands in between produces a different generation and the store refuses the answer —
    /// see [`volucer_cache::Store::insert_at_generation`].
    invalidated: u64,
    /// What this fill is, so the diagnostic can say so.
    kind: FillKind,
}

/// An entry that may be served if the origin fails.
struct Stale {
    /// The entry, with the timing `Age` is computed from.
    ///
    /// The age is *not* captured here: it is recomputed at the moment the fallback is served, from the same two
    /// readings a normal hit uses, so a fallback served a minute later reports a minute more — and so the
    /// `stale-if-error` window can be re-checked against the same clock. See [`CacheFill::serve_stale`].
    entry: Arc<Entry>,
}

/// Which kind of fill a request is making.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FillKind {
    /// A cold or expired key: nothing was served, and this request asks the origin.
    Miss,
    /// A stale entry is being replaced while other requests are served from it.
    Refresh,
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

    /// Serve the stale entry, if this request has one and the origin failed.
    ///
    /// RFC 5861 §4: `stale-if-error` permits a stale response when the origin returns `500`, `502`, `503` or `504`,
    /// or when the connection fails. Both arrive here as the same question — "did asking the origin work" — and both
    /// are answered by the same entry, which is why the network failure path in the listener and the `5xx` path
    /// below call this one function.
    ///
    /// `None` when there is nothing to fall back to or the window has closed since the lookup, which is the honest
    /// answer: a stale entry that has since aged out of `stale-if-error` must not be served, and the origin's
    /// failure becomes the client's.
    fn serve_stale(&self) -> Option<Response<ResponseBody>> {
        let stale = self.stale.as_ref()?;
        // A stale entry is only carried by a request that has a pool; the `?` keeps that invariant at the type
        // level rather than trusting it.
        self.store.as_ref()?;
        // **The window is re-checked against a fresh clock read.** The lookup's reading is one request earlier, and
        // an entry at the edge of `stale-if-error` must not be served past it — a fallback is a tolerance, not a
        // licence.
        let now = Instant::now();
        // The same age `freshness()` uses: from the purge for a soft-purged entry, otherwise the
        // full client age (which carries the upstream stay and a disk entry's `age_offset`).
        let age = match stale.entry.timing.purged_at {
            Some(purged) => now.saturating_duration_since(purged),
            None => stale.entry.timing.client_age(now),
        };
        if age > stale.entry.lifetime + stale.entry.metadata.stale_if_error.unwrap_or_default() {
            return None;
        }
        // **The word this request actually ended on**, overwriting the `MISS` it owed on its way to the origin. The
        // counter moves with it: this request was a revalidation, and it is a `stale-if-error` serve because the
        // origin failed — the honest label for what the client received, and still exactly one outcome for one
        // request, which is what keeps the series a partition.
        self.report
            .state(Outcome::Error, volucer_cache::Result::StaleIfError);
        // **An empty header map, not the request's.** A `304` is decided from the client's validators, and a stale
        // fallback is served because the origin failed — answering a conditional request with a `304` here would tell
        // a client its copy is current when the entry is precisely the one this server could not refresh.
        let empty = hyper::HeaderMap::new();
        Some(answer(
            &stale.entry,
            stale.entry.timing.client_age(now),
            &empty,
            &self.policy,
        ))
    }
}

/// The response a request gets, and the fill it should offer its answer to.
pub(crate) struct Decision<'a> {
    /// The answer, when the cache already had one. The caller returns it as it stands.
    pub(crate) served: Option<Response<ResponseBody>>,
    /// The fill to offer whatever the caller produces, when this request may fill.
    pub(crate) fill: Option<CacheFill<'a>>,
}

impl<'a> Decision<'a> {
    /// Nothing served, nothing to fill: the cache is not involved in this request.
    ///
    /// **`UNCACHED` is an outcome with no fill**, because every other outcome describes something a fill did and there
    /// is nothing left to offer after a bypass or a hit. The header is therefore written by
    /// [`crate::cache_path::stamp_uncached`], which the listener calls on the response it produced — the only place
    /// that knows whether this deployment asked for the header.
    pub(crate) fn uncached() -> Self {
        Decision {
            served: None,
            fill: None,
        }
    }

    /// The caller must produce the response, and this request owns the fill.
    fn fill(fill: CacheFill<'a>) -> Self {
        Decision {
            served: None,
            fill: Some(fill),
        }
    }
}
/// What one look at the store found.
///
/// The four answers [`EntryTiming::freshness`] can give, plus "nothing is stored", each carrying the entry the
/// caller needs. Split from the decision because the decision involves the collapse, which is `async` and must not
/// hold a store guard across an await.
enum Reading {
    /// Inside the freshness lifetime.
    Fresh { entry: Arc<Entry>, age: Duration },
    /// Inside `stale-while-revalidate`.
    WhileRevalidate { entry: Arc<Entry>, age: Duration },
    /// Inside `stale-if-error` only.
    ///
    /// The age is deliberately not carried: a `stale-if-error` serve recomputes it from the entry when the origin
    /// fails, so the value must not be frozen at lookup time. An entry reached here is only usable if the origin
    /// breaks, which may be seconds later.
    IfError { entry: Arc<Entry> },
    /// Past every window.
    Expired,
    /// Nothing is stored for this URL, or not for this representation of it.
    Cold,
}

/// Build the cache decision for a request, and look the answer up.
///
/// Returns a [`Decision`] whose `served` field is `Some` when an entry answers the request, and whose `fill` field
/// is `Some` when the caller should offer its own answer to the cache on the way out.
///
/// **Only `site_policy` outlives the call.** The request's own fields are consumed into the key here and are not kept,
/// which is what lets `prepare` later move `parts` into a dispatch task: a `CacheFill` that borrowed the request's
/// `Host` would make that move impossible, and the compiler is right to refuse it.
///
/// # Why this loops exactly twice
///
/// A miss becomes a fill, and a fill may be somebody else's. After joining one, the answer it produced may be in the
/// store, so the look is repeated — once. Two attempts is the whole protocol: either this request owns the fill, or
/// it has looked twice and goes to the origin, which is the fail-open direction a cache owes its site. A loop with no
/// bound would be a request that a struggling origin could hold for ever.
///
/// **Only the first pass may wait.** An owner may legitimately store nothing — a `no-store` answer, a `private` one,
/// an unknown-length body — so the second look can find the store still cold, and by then the fill it joined has
/// finished. Waiting again would be waiting for an event that already happened; a third request may even hold the key
/// by then, which would make it a wait with nothing to join. The second pass therefore asks the origin itself, which
/// is the same direction the bound on the first wait fails in.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn lookup<'a>(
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
    report: &'a Report,
) -> Decision<'a> {
    let Some(policy_source) = site_policy else {
        return Decision::uncached();
    };
    // The matcher needs a `HeaderLookup` and the method as text. Both borrowed from what the caller already has.
    //
    // **Everything the matcher borrows is consumed before the first `await`.** `CacheRequest` holds a
    // `&dyn HeaderLookup`, which is not `Sync`, so a future that kept it alive across a suspension point would not
    // be `Send` — and `hyper`'s connection future requires one. The decision is therefore taken here, into an owned
    // policy, and the request value dies at the end of this statement.
    let method_text = method.as_str();
    let request_policy = {
        let lookup = crate::listener::HttpHeaders::new(headers);
        let request = CacheRequest {
            // **Without its query string**, which the matcher's own documentation requires: a rule matches a path,
            // and an extension tested against `"/a.css?v=1"` would find none.
            path,
            method: method_text,
            host,
            headers: &lookup,
        };
        policy_source.decide(&request)
    };
    let decision = match request_policy {
        CacheDecision::Cache(policy) => policy,
        // Disabled or bypassed: no store is consulted and nothing will be filled, which is the whole cost of a
        // deployment that does not cache. **Stated as `bypass`**, because it is a member of the partition and a
        // deployment whose bypass table refuses everything must be distinguishable from one that serves hits.
        CacheDecision::Disabled => {
            report.state(Outcome::Uncached, volucer_cache::Result::Bypass);
            report.bypass(volucer_cache::metrics::BypassReason::Disabled);
            return Decision::uncached();
        }
        CacheDecision::Bypass(reason) => {
            report.state(Outcome::Uncached, volucer_cache::Result::Bypass);
            report.bypass(reason.into());
            return Decision::uncached();
        }
    };
    let policy = decision;
    // The `Vary` header values are needed again for every variant key, including the second look after a joined
    // fill, so the lookup trait is rebuilt where it is used rather than borrowed across an await.
    let Some(store) = pools.for_site(site).cloned() else {
        return Decision::uncached();
    };
    // **The shared epoch, refreshed before the store is asked.** With a local epoch this is one `Option` check;
    // with a shared one it is a comparison against `epoch_refresh` and, at most once per interval, one small
    // read. Doing it here rather than inside the store is what keeps the store synchronous and its tests free
    // of a runtime — and it means the value is current for the lookup below, which is the only reader of it on
    // this path.
    pools.refresh_epoch(&policy_source.pool).await;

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
    let make_fill = |kind| CacheFill {
        policy,
        store: Some(Arc::clone(&store)),
        primary: primary.clone(),
        key: &policy_source.key,
        max_ttl: policy_source.max_ttl.as_duration(),
        bypass: &policy_source.bypass,
        // **Only a `GET` may create an entry.** See the field's documentation: a stored `HEAD` answers the next
        // `GET` with an empty body and the file's full length.
        may_fill: method == hyper::Method::GET,
        report,
        flight: None,
        // **Taken before any producer runs**, which is what makes the comparison meaningful: a generation read after
        // the origin was asked would match a purge that arrived while the answer was in flight.
        invalidated: store.invalidation(),
        stale: None,
        kind,
    };
    let while_revalidate = policy.stale_while_revalidate.as_duration();
    let if_error = policy.stale_if_error.as_duration();

    // **Two passes, and only the first may wait** — see the function's documentation. The second is a single look at a
    // store the request already waited for, so a cold answer there goes straight to the origin.
    let mut may_wait = true;

    for _ in 0..2 {
        // **Which fields this URL varies by is a property of what was stored**, so it is asked of the store before a
        // variant key can be built. The *variant* key is what a collapse is keyed on, so a URL with no field list
        // yet has no variant key — see the cold arm.
        //
        // The field list is borrowed under the index's read lock and the key bytes built inside it: cloning the
        // stored list — a `Vec` and a `String` per field — on every lookup was allocation a hit never needed.
        // The lock is released again before the shard lookup below, which takes a different lock.
        let configured = &policy_source.key.vary_headers;
        let variant = store.with_vary_fields(&primary, |vary| {
            let fields = merge_configured_vary(vary, configured);
            VariantKey::build_bytes(
                &primary,
                &fields,
                &crate::listener::HttpHeaders::new(headers),
            )
        });
        let (reading, collapse_key) = match variant {
            Some(variant) => {
                // One clock read for both the store's expiry check and the freshness decision below.
                let now = Instant::now();
                let reading = match store.lookup_key(&variant, &primary.url, now) {
                    volucer_cache::Lookup::Hit(entry) => match entry.timing.freshness(
                        now,
                        entry.lifetime,
                        &entry.metadata,
                        while_revalidate,
                        if_error,
                    ) {
                        Freshness::Fresh { age } => Reading::Fresh { entry, age },
                        Freshness::Stale {
                            permitted_by: StaleCause::WhileRevalidate,
                            age,
                        } => Reading::WhileRevalidate { entry, age },
                        // A `stale-if-error` answer is reachable here only because the entry is past
                        // `stale-while-revalidate`; the origin must still be asked, and this is the fallback.
                        Freshness::Stale {
                            permitted_by: StaleCause::IfError,
                            ..
                        } => Reading::IfError { entry },
                        Freshness::Expired => Reading::Expired,
                    },
                    volucer_cache::Lookup::Miss => Reading::Cold,
                };
                (reading, variant)
            }
            None => {
                store.count_miss();
                // **A cold miss collapses per URL**, because no variant key can be built until a representation has
                // been stored. That is the right granularity: every concurrent request for this URL would have
                // produced the same origin request, and the owner's answer is stored under whichever representation
                // it turned out to be. A waiter whose `Vary` headers need a different representation misses again
                // and fetches its own.
                (Reading::Cold, primary.as_bytes().to_vec())
            }
        };
        // **What this turn owes the outcome partition if it ends up reaching the origin.** A cold key is a `miss`; an
        // entry that expired with no window permitting it is a `revalidation`. Deferred to the one point where the
        // request is certainly going to a producer, because a request that waits for a fill and is then answered from
        // it is a `hit` and must not have counted anything.
        let mut owed = volucer_cache::Result::Miss;

        match reading {
            Reading::Fresh { entry, age } => {
                report.state(Outcome::Hit, volucer_cache::Result::Hit);
                let response = answer(&entry, age, headers, &policy);
                // **No fill is offered.** A hit is a complete answer: `prepare` returns on `served` before it would
                // ever look at a fill, so one offered here could only be dropped. The `Vary` case that once seemed to
                // need it is not this one — a second representation of the same URL is a *miss*, because the store
                // could not compute this request's variant key and therefore took the cold arm.
                return Decision {
                    served: Some(response),
                    fill: None,
                };
            }
            // **Serve the stale copy; let one request do the fetching.** This is the whole of
            // `stale-while-revalidate`, and the branch that matters is the ownership one: the owner returns the
            // origin's answer, everyone else returns this.
            Reading::WhileRevalidate { entry, age } => {
                let mut fill = make_fill(FillKind::Refresh);
                fill.stale = Some(Stale {
                    entry: Arc::clone(&entry),
                });
                // `may_fill` gates ownership because a `HEAD` must not create an entry: owning a refresh would end
                // the fill with nothing stored and wake the waiters for nothing.
                if fill.may_fill {
                    if let Some(flight) = store.collapse().try_own(&collapse_key) {
                        fill.flight = Some(flight);
                        // **The owner reached a backend**, which is what `revalidated` records — and it records it
                        // here, once, because nothing after this point states the outcome again by accident.
                        report.state(Outcome::Refresh, volucer_cache::Result::Revalidated);
                        return Decision::fill(fill);
                    }
                }
                // Somebody else is refreshing, or this is a `HEAD`. Serve the copy at once — waiting here is the
                // one thing `stale-while-revalidate` exists to avoid, which is why this arm never consults
                // `lock_wait`.
                report.state(Outcome::Stale, volucer_cache::Result::Stale);
                // **No fill offered, because there is nothing to fill.** The refresh is running; offering this
                // response would be a second insert for one key, and the entry is already the one being replaced.
                return Decision {
                    served: Some(answer(&entry, age, headers, &policy)),
                    fill: None,
                };
            }
            // **Not servable now, but still servable if the origin fails**, so the origin is asked and the entry
            // rides along as a fallback. Counted as a revalidation because that is what it is: a request that
            // reached a backend.
            Reading::IfError { entry } => {
                let mut fill = make_fill(FillKind::Miss);
                fill.stale = Some(Stale { entry });
                if fill.may_fill {
                    if let Some(flight) = store.collapse().try_own(&collapse_key) {
                        fill.flight = Some(flight);
                    }
                }
                // **A revalidation, which is what a request past every window is.** Stated before the fill because
                // the fill may serve the stale entry instead — `serve_stale` states `ERROR` over this if it does.
                report.state(Outcome::Miss, volucer_cache::Result::Revalidated);
                return Decision::fill(fill);
            }
            // **An expired entry is a revalidation**, not a miss: an entry existed, and a hit ratio for a deployment
            // whose pages are always just-past-expiry must not read as if nothing were cached.
            Reading::Expired => {
                owed = volucer_cache::Result::Revalidated;
            }
            Reading::Cold => {}
        }

        // From here the origin must be asked. One request may own the fill; the request that joined one and found the
        // store still cold asks the origin itself.
        let mut fill = make_fill(FillKind::Miss);
        if fill.may_fill {
            if let Some(flight) = store.collapse().try_own(&collapse_key) {
                fill.flight = Some(flight);
                // **Stated exactly once, and only now that this request is certainly reaching the origin.** A waiter
                // that turns out to be answered from the owner's entry states a `HIT` on the next pass instead, and
                // must never have stated anything before.
                report.state(Outcome::Miss, owed);
                return Decision::fill(fill);
            }
            // A fill is running, and only the first pass may wait for it — see the function's documentation. The
            // bound is what makes this an optimisation rather than a dependency.
            if may_wait {
                let waited = store
                    .collapse()
                    .wait(&collapse_key, store.lock_wait())
                    .await;
                store.count_collapse(waited);
                match waited {
                    // **The fill finished, so the look is worth repeating.** A waiter that is answered from the
                    // entry the owner stored is a `HIT`, and nothing has been counted yet, so the partition stays
                    // exact.
                    Waited::Joined => {
                        // The second pass may not wait: the fill it would join has finished, and an owner that
                        // legitimately stored nothing leaves the store cold. See the function's documentation.
                        may_wait = false;
                        continue;
                    }
                    // It finished between the two calls, or `lock_wait = "0s"` said not to wait. Either way there is
                    // nothing to wait for and this request asks the origin itself.
                    Waited::NotFilling | Waited::TimedOut => {}
                }
            }
        }
        // A `HEAD` cannot fill, so it waits for nothing: joining would leave it dependent on a request it cannot
        // help, for an answer it would then have to re-read. The same is true of a request whose only wait has
        // already been spent.
        report.state(Outcome::Miss, owed);
        return Decision::fill(fill);
    }

    // **Unreachable in practice, and written as a plain answer rather than a panic.** Both passes have returned by
    // now — the only `continue` is guarded by `may_wait`, which it clears — but a request must never take a
    // connection task down because of a cache invariant. A miss with no collapse is exactly what the fall-through
    // above would have produced.
    report.state(Outcome::Miss, volucer_cache::Result::Miss);
    Decision::fill(make_fill(FillKind::Miss))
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
        // **A `5xx` never reaches the store on the way in.** It is the one status the directive turns from a
        // response into a decision — "was the origin reachable" — and it must be answered before any of the
        // admission rules below, or a deployment whose rule names `500` would store the error and serve it for the
        // rest of the lifetime.
        if is_origin_failure(status) {
            if let Some(stale) = self.serve_stale() {
                return stale;
            }
        }
        let (response, word) = self.offer(response, status, headers).await;
        // **What the fill actually did**, stated over the miss it owed. A response it could not hold is still a miss
        // — that is what `offer` returns for every refusal — and a refresh that could not replace its entry is still
        // a refresh, because the origin was reached *because* the entry was stale.
        let counter = match word {
            Outcome::Refresh => volucer_cache::Result::Revalidated,
            _ => volucer_cache::Result::Miss,
        };
        self.report.state(word, counter);
        response
    }

    /// The answer for a request whose backend could not be reached at all.
    ///
    /// The other half of `stale-if-error`: RFC 5861 §4 covers a server error *and* a connection failure, and the two
    /// reach this module from different places — a `5xx` from the ordinary exit of the fill, and a transport failure
    /// as an `Err` from the producer, before any response exists. Both are answered from the same carried entry,
    /// which is why this is a separate call rather than a variant of [`CacheFill::store`].
    pub(crate) fn stale_on_failure(&self) -> Option<Response<ResponseBody>> {
        self.serve_stale()
    }

    /// The fill itself: decide, store, and say what happened.
    async fn offer(
        &self,
        response: Response<ResponseBody>,
        status: u16,
        headers: &hyper::HeaderMap,
    ) -> (Response<ResponseBody>, Outcome) {
        // **A fill that is not owned must not race the owner.** A `stale-if-error` wait joined another request's fill
        // and timed out, so this request is asking the origin as well; `Store::insert` replaces the key, and doing so
        // here would discard bytes the owner has just stored. The guard is dropped when it is not held, so holding one
        // is exactly "this request is the owner".
        if self.flight.is_none() {
            return (response, self.kind_outcome());
        }
        let Some(store) = self.store.as_ref() else {
            return (response, self.kind_outcome());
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
        if !response_policy.stores {
            return (response, self.kind_outcome());
        }
        if self.bypass.refuses_status(status) {
            self.report
                .bypass(volucer_cache::metrics::BypassReason::Status);
            return (response, self.kind_outcome());
        }
        let Some(exact) = response.body().size_hint().exact() else {
            return (response, self.kind_outcome());
        };
        let limit = store.plan().max_object_bytes.as_usize();
        if exact as usize > limit {
            tracing::debug!(
                pool = store.name(),
                bytes = exact,
                max_object_bytes = limit,
                "a response was not cached because it is larger than the pool's object bound"
            );
            return (response, self.kind_outcome());
        }

        // Taken apart so the body can be read and the head rebuilt. A `Response` cannot be polled once it has been
        // polled, and the parts are what a stored entry is made of anyway.
        let (parts, body) = response.into_parts();
        let collected = match body.collect().await {
            Ok(collected) => collected,
            // The body failed while being read for the cache. The bytes are gone, so the honest answer is an error
            // rather than a truncated response — unless a stale entry can stand in for it, which is the one case
            // where the failure is survivable.
            Err(err) => {
                tracing::debug!(%err, "a response body failed while it was being read for the cache");
                if let Some(stale) = self.serve_stale() {
                    return (stale, Outcome::Error);
                }
                return (error_response(), Outcome::Miss);
            }
        };
        // A trailer section has nowhere to go in a stored entry, so an answer that carries one is relayed whole and
        // not kept. Refusing is the only way to keep both the promise the trailers make and the entry's shape.
        if collected.trailers().is_some() {
            let bytes = collected.to_bytes();
            return (rebuild(parts, bytes), self.kind_outcome());
        }
        let bytes = collected.to_bytes();

        let stored = self.storable(&parts, bytes.clone(), response_policy);
        if let Some(entry) = stored {
            let variant = VariantKey::build(&self.primary, &entry.metadata.vary, &Headers(headers));
            // **`invalidated`, not `insert`, because this fill read the store before it went to the origin.** A purge
            // raised in between asked for this answer to be forgotten, and storing it would undo the purge — with
            // nothing telling the operator they had to purge again.
            let inserted = if store.is_disk() {
                // A disk pool writes and maps a file, which is blocking I/O. Keep it off the async runtime
                // thread: the fill is already after the response exists, and the listener awaits this call.
                let store_for_insert = Arc::clone(store);
                let variant_for_insert = variant.clone();
                let seen = self.invalidated;
                tokio::task::spawn_blocking(move || {
                    store_for_insert.insert_at_generation(
                        &variant_for_insert,
                        entry,
                        Instant::now(),
                        seen,
                    )
                })
                .await
                .unwrap_or(Err(volucer_cache::Refusal::EvictionBudget))
            } else {
                store.insert_at_generation(&variant, entry, Instant::now(), self.invalidated)
            };
            if inserted.is_err() {
                // A refusal is a decision, and the store has already counted it and logged the reason.
            }
        }
        (rebuild(parts, bytes), self.kind_outcome())
    }

    /// What the diagnostic says for a response this fill could not replace.
    ///
    /// A refresh that failed to store is still a `REFRESH`: the request did go to the origin because the entry was
    /// stale, and an operator reading the header wants to know why the origin was reached, not whether the new copy
    /// fitted.
    fn kind_outcome(&self) -> Outcome {
        match self.kind {
            FillKind::Miss => Outcome::Miss,
            FillKind::Refresh => Outcome::Refresh,
        }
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
        // **The control headers are taken before they are stripped**, because the strip is what keeps them off the
        // public response and the parse is what reads them — one pass cannot do both. Reading them afterwards would
        // find nothing, which is exactly the bug this ordering exists to prevent.
        let tag_headers: Vec<(HeaderName, HeaderValue)> = if self.policy.enable_tags {
            parts
                .headers
                .iter()
                .filter(|(name, _)| matches!(name.as_str(), "surrogate-key" | "cache-tag"))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        } else {
            Vec::new()
        };
        // **The origin's `Age` joins the freshness baseline.** It is a storage-metadata header and
        // so is not in `pairs`; folding it into `timing.date` makes `stored_wall - date` the
        // response's age at admission, which `freshness()` and the reported `Age` both use. The
        // `Date` header replayed to clients stays what the origin sent.
        let origin_age = parts
            .headers
            .get(hyper::header::AGE)
            .and_then(|value| value.to_str().ok())
            .and_then(|text| text.trim().parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(Duration::ZERO);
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
        let wall_now = std::time::SystemTime::now();
        if !pairs.iter().any(|(name, _)| name == DATE) {
            if let Ok(value) = HeaderValue::from_str(&httpdate::fmt_http_date(wall_now)) {
                pairs.push((DATE, value));
            }
        }
        // **Tags are accepted only when the deployment asked for them**, and the same switch is what decided the
        // headers were stripped above — otherwise a tag would be recorded and still sent to every client.
        let mut metadata = CachingMetadata::parse(&pairs, wall_now, self.policy.enable_tags);
        metadata.absorb_extra_tags(&tag_headers);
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
        let vary = if self.key.vary_headers.is_empty() {
            metadata.vary.clone()
        } else {
            with_configured_vary(metadata.vary.clone(), &self.key.vary_headers)
        };
        metadata.vary = vary.clone();

        let lifetime = metadata.effective_lifetime(
            policy.ttl.as_duration(),
            self.policy.respect_origin_headers,
            self.max_ttl,
        );
        if lifetime.is_zero() {
            return None;
        }
        // **Taken before the metadata moves into the entry.** The tag list is what a ban compares against, and the
        // pair list above has already had `surrogate-key`/`cache-tag` stripped as storage metadata — so reading the
        // headers again here would find nothing to read.
        let metadata_tags = metadata.tags.clone();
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
        // `Age` counts on top of the `Date` distance, so moving the baseline back by it makes the
        // one subtraction `stored_wall - date` the whole of the response's age on arrival.
        let date = date
            .checked_sub(origin_age)
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);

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
                age_offset: Duration::ZERO,
                purged_at: None,
            },
            // **The tags the metadata parsed**, taken here rather than re-read from the header list, because the pair
            // list has already had `surrogate-key`/`cache-tag` stripped as storage metadata — a tag recorded and still
            // sent to the client would hand every visitor the handle used to invalidate the object.
            tags: metadata_tags,
            lifetime,
            metadata,
            // **Stamped by the fill, which is the only party that knows when its fetch began.** `self.invalidated`
            // is the reading taken before the request reached the origin; `insert_at_generation` asserts the two
            // agree rather than overwriting, because a store that stamped on the caller's behalf would be
            // stamping an entry with a reading taken *after* the origin answered.
            epoch: self.invalidated,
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
    policy: &volucer_core::cache::EffectiveCachePolicy<'_>,
) -> Response<ResponseBody> {
    // Built directly rather than through `Response::builder`: the builder validates the status and
    // assembles a default `HeaderMap` that is then extended, reallocating as it grows. The stored
    // list is already the whole map, plus `Age` and `Content-Length`.
    let mut headers = hyper::HeaderMap::with_capacity(entry.response.headers.len() + 2);
    for (name, value) in &entry.response.headers {
        headers.append(name, value.clone());
    }
    headers.insert(AGE, volucer_cache::age_value(age));
    // A rule-declared browser lifetime replaces the origin's directive on answers served from this
    // cache; the `Age` header above tells the browser how much of it is already spent.
    if let Some(ttl) = policy.browser_ttl {
        let seconds = ttl.as_duration().as_secs();
        let value = if policy.immutable {
            format!("public, max-age={seconds}, immutable")
        } else {
            format!("public, max-age={seconds}")
        };
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.insert(CACHE_CONTROL, value);
        }
    }

    if not_modified(entry, request_headers) {
        // **A `304` carries no body and no length.** RFC 9110 §15.4.5: the response is the header section the
        // client already has, so claiming a length would describe bytes that are not sent.
        headers.remove(CONTENT_LENGTH);
        headers.remove(CONTENT_TYPE);
        let mut response = Response::new(body_of(Bytes::new()));
        *response.status_mut() = HyperStatus::NOT_MODIFIED;
        *response.headers_mut() = headers;
        return response;
    }

    // From the integer, not through a `String`: one allocation instead of two on every hit.
    headers.insert(CONTENT_LENGTH, HeaderValue::from(entry.response.body.len()));
    let mut response = Response::new(body_of(entry.response.body.clone()));
    *response.status_mut() =
        HyperStatus::from_u16(entry.response.status).unwrap_or(HyperStatus::INTERNAL_SERVER_ERROR);
    *response.headers_mut() = headers;
    response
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

/// Whether a status means the origin failed, for `stale-if-error`.
/// RFC 5861 §4 permits a stale response when the origin "generates a server error", which RFC 9110 §15.6 defines as
/// `500`, `502`, `503` and `504`. `501` and `505` are deliberately absent: they mean this server asked the origin
/// something it does not implement, which a stale copy would hide rather than survive — and a `501` from a
/// misconfigured backend would then be served as a working page for as long as the window lasts.
fn is_origin_failure(status: u16) -> bool {
    matches!(status, 500 | 502 | 503 | 504)
}

/// Write the diagnostic header onto a finished response.
///
/// **Inserted, not appended**, so a response carrying its own copy of the name — an application that happened to
/// emit one, or a value stored before this was turned on — cannot end up with two values and an ambiguous reading.
fn stamp(response: &mut Response<ResponseBody>, outcome: Outcome) {
    response
        .headers_mut()
        .insert(DIAGNOSTIC_NAME, HeaderValue::from_static(outcome.as_str()));
}

/// The diagnostic header's name, parsed once at compile time.
const DIAGNOSTIC_NAME: HeaderName = HeaderName::from_static(DIAGNOSTIC_HEADER);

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

/// The same, borrowing the response's field list instead of cloning it.
///
/// The fill path builds an entry from the list anyway, so this only matters for the lookup path: a
/// deployment that configured no `vary_headers` — the ordinary one — hands the stored list straight
/// to the key builder with no `Vec` or `String` allocated.
fn merge_configured_vary<'a>(
    own: &'a [String],
    configured: &[String],
) -> std::borrow::Cow<'a, [String]> {
    if configured.is_empty() {
        return std::borrow::Cow::Borrowed(own);
    }
    std::borrow::Cow::Owned(with_configured_vary(own.to_vec(), configured))
}

/// `HeaderLookup` over the request's header map, for a variant key and for a fill.
struct Headers<'a>(&'a hyper::HeaderMap);

impl volucer_core::HeaderLookup for Headers<'_> {
    fn header(&self, name: &str) -> Option<&str> {
        self.0.get(name).and_then(|value| value.to_str().ok())
    }

    fn header_values(&self, name: &str) -> Vec<&str> {
        self.0
            .get_all(name)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect()
    }
}
