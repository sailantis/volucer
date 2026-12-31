//! Freshness: what an entry's age is, and what may be done with it.
//!
//! # Monotonic time expires an entry; wall-clock time describes it
//!
//! The two questions are different and mixing them is the classic cache bug:
//!
//! - **"Is this still fresh"** is answered from [`Instant`], so a `Date` from a skewed origin or a
//!   backwards clock step cannot make an entry fresh for ever. Age is measured from the moment the
//!   entry was stored, which is this process's own monotonic reading.
//! - **"What `Age` do I tell the client"** is answered from the origin's `Date`, which is what RFC 9111 §4.2.3
//!   specifies and what a downstream cache expects: `Age` must include whatever time the response sat in an
//!   upstream cache, so it is *not* zero at fill time. **`Date` does not move while the entry sits here**, so
//!   `now − Date` already contains the residence — the local part is the difference between the two readings taken
//!   at fill and now, and it must be added to the upstream part, never to `now − Date`.
//!
//! A store keyed on wall-clock time would expire its whole contents on an NTP correction; a store
//! keyed only on monotonic time could not tell a client how old a response is. Both are needed and
//! each has one job.

use std::time::{Duration, SystemTime};

use hyper::header::HeaderValue;

use crate::value::{CachingMetadata, StoredResponse};

/// Whether a stored entry may be served, and how far past its lifetime it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// Inside the freshness lifetime: serve it and say so.
    Fresh {
        /// The `Age` this response should carry, from the origin's `Date` and the entry's age.
        age: Duration,
    },
    /// Past the lifetime, but inside `stale-while-revalidate` or `stale-if-error`.
    ///
    /// Which of the two permitted it is recorded, because the two are served differently: a
    /// `stale-while-revalidate` answer starts a refresh and returns at once, while a `stale-if-error`
    /// answer is only reachable when the origin has already failed.
    Stale {
        /// What permitted serving it.
        permitted_by: StaleCause,
        /// The `Age` to report.
        age: Duration,
    },
    /// Past every window: the entry is dead and must not be served whatever the origin does.
    Expired,
}

/// What allows a stale entry to be served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleCause {
    /// The entry's policy stated `stale-while-revalidate` and the entry is inside it.
    WhileRevalidate,
    /// The entry's policy stated `stale-if-error` and the entry is inside it.
    IfError,
}

/// The moment an entry was stored, and the arithmetic that follows from it.
///
/// Kept beside the stored response rather than inside it, because it is this process's bookkeeping and
/// not part of the representation: an entry's header list is what the origin said, and `stored_at`
/// belongs to the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryTiming {
    /// When this process stored it, from a monotonic clock.
    pub stored_at: std::time::Instant,
    /// The wall clock at that same moment.
    ///
    /// **Both clocks are needed and neither can be derived from the other.** `Age` is `date`'s distance from
    /// *now*, which is a wall-clock question; the time this process has held the entry is a monotonic one. An
    /// entry that kept only the monotonic reading could not tell a client how old the origin's answer was, and
    /// one that kept only the wall clock would measure its own residence with a clock an NTP step can move.
    /// Taken once at fill so the two halves of [`EntryTiming::client_age`] are measured from the same instant.
    pub stored_wall: SystemTime,
    /// The origin's `Date` as a wall-clock instant, or the fill time when the origin sent none.
    ///
    /// This is what `Age` is computed from: an origin whose `Date` is ten seconds old at fill time was
    /// already ten seconds stale, and a downstream cache has to be told.
    pub date: SystemTime,
    /// Residence before this process mapped the entry from disk.
    ///
    /// A persistent entry's `stored_at` is reset to the moment it is loaded, because `Instant` has no
    /// representation on disk. This offset carries the wall-clock time it had already spent in the cache,
    /// so age and freshness survive a restart without pretending the entry is new.
    pub age_offset: Duration,
    /// When a soft purge marked this entry stale, from the monotonic clock.
    ///
    /// The stale window is measured from the purge, not from the original fill: an entry that has
    /// already sat in the cache longer than `stale_while_revalidate` would otherwise be `Expired`
    /// the instant it is soft-purged instead of being served while one request refreshes it.
    /// `None` for an ordinary entry.
    pub purged_at: Option<std::time::Instant>,
}

impl EntryTiming {
    /// How old this entry is now.
    pub fn age(&self, now: std::time::Instant) -> Duration {
        self.age_offset + now.saturating_duration_since(self.stored_at)
    }

    /// Evaluate freshness against the policy that stored the entry.
    ///
    /// The rules, in order, and each is a statement RFC 9111 makes:
    ///
    /// 1. **`no-cache` forces revalidation**, so nothing here is ever served without one. A caller
    ///    that wants to revalidate treats this as [`Freshness::Stale`] and asks the origin.
    /// 2. **`must-revalidate` forbids serving stale at all** — not even for `stale-if-error`, which is
    ///    the distinction that makes the directive worth writing.
    /// 3. **Inside `lifetime`** it is fresh.
    /// 4. **Inside `lifetime + stale_while_revalidate`** it may be served while one request refreshes.
    /// 5. **Inside `lifetime + stale_if_error`** it may be served if the origin has failed.
    /// 6. **Otherwise it is expired.**
    ///
    /// `lifetime` is the effective one already resolved by
    /// [`CachingMetadata::effective_lifetime`], so this function does not re-read the origin's
    /// headers and cannot disagree with admission about how long the entry lives.
    ///
    /// **The age is the current age, not only the residence here**: `client_age` adds the time the
    /// response had already spent upstream before it arrived (`stored_wall - date`, where `date`
    /// includes any origin `Age`). RFC 9111 §4.2.3 applies the current age to the freshness check;
    /// measuring only residence would serve a response whose `Date` was already past its lifetime.
    /// A soft-purged entry instead measures its age from `purged_at`, so the stale window starts
    /// at the purge while the reported `Age` stays the true age.
    pub fn freshness(
        &self,
        now: std::time::Instant,
        lifetime: Duration,
        metadata: &CachingMetadata,
        stale_while_revalidate: Duration,
        stale_if_error: Duration,
    ) -> Freshness {
        let report_age = self.client_age(now);
        let age = match self.purged_at {
            Some(purged) => now.saturating_duration_since(purged),
            None => report_age,
        };

        if metadata.no_cache {
            return Freshness::Expired;
        }
        if age < lifetime {
            return Freshness::Fresh { age: report_age };
        }
        if metadata.must_revalidate {
            return Freshness::Expired;
        }
        let past = age - lifetime;
        // **The origin's own directives win over the deployment's.** A response that said
        // `stale-while-revalidate=5` meant five seconds, not the sixty the pool was configured with: it
        // measured its own volatility and this server did not. The configured window is the fallback for
        // a response that said nothing, which is the same rule `effective_lifetime` follows.
        let while_revalidate = metadata
            .stale_while_revalidate
            .unwrap_or(stale_while_revalidate);
        if past <= while_revalidate {
            return Freshness::Stale {
                permitted_by: StaleCause::WhileRevalidate,
                age: report_age,
            };
        }
        let if_error = metadata.stale_if_error.unwrap_or(stale_if_error);
        if past <= if_error {
            return Freshness::Stale {
                permitted_by: StaleCause::IfError,
                age: report_age,
            };
        }
        Freshness::Expired
    }

    /// The `Age` to report, which includes time the response spent in an upstream cache.
    ///
    /// RFC 9111 §4.2.3: `age_value = now - date`. `date` is the origin's `Date`, so the value already contains
    /// whatever time the response spent upstream — **and the residence in this cache, because `date` does not
    /// move**. Two halves, measured from two clocks:
    ///
    /// - `stored_wall - date` is how old the response already was when it arrived here;
    /// - `now - stored_at` is how long it has sat here, measured monotonically so an NTP correction cannot make
    ///   an entry suddenly old or suddenly young.
    ///
    /// **Adding `now − date` to the residence instead would double-count it**, and it is the arithmetic that looks
    /// right: the first term is already the whole of the answer. Clamped at zero for an origin whose clock is
    /// ahead of this one, which is common enough on a virtual machine that reporting a negative age — or
    /// overflowing on the subtraction — would be a bug in the field.
    pub fn client_age(&self, now: std::time::Instant) -> Duration {
        let here = self.age(now);
        let upstream = self
            .stored_wall
            .duration_since(self.date)
            .unwrap_or(Duration::ZERO);
        upstream + here
    }
}

/// The `Age` header value for one response.
///
/// An `Age` of zero is written rather than omitted: a cache that served an entry it had just filled is
/// still an intermediary, and RFC 9111 §5.1 says the field must be generated. `0` is the honest and
/// correct value, and omitting it would leave a downstream cache unable to tell a fresh response from
/// an unaged one.
pub fn age_value(age: Duration) -> HeaderValue {
    // From the integer rather than through a `String`: one allocation instead of two and no
    // parse-and-copy, on the hit path where every request pays it.
    let seconds = age.as_secs();
    // Most hits answer with an age of a few seconds, and the header's text for each is a constant:
    // rendered once into a table and cloned (a refcount bump) rather than formatted.
    if (seconds as usize) < SMALL_AGES {
        let values = SMALL_AGE_VALUES.get_or_init(|| {
            (0..SMALL_AGES as u64)
                .map(HeaderValue::from)
                .collect::<Vec<_>>()
        });
        return values[seconds as usize].clone();
    }
    HeaderValue::from(seconds)
}

/// How many age values are pre-rendered.
const SMALL_AGES: usize = 256;

static SMALL_AGE_VALUES: std::sync::OnceLock<Vec<HeaderValue>> = std::sync::OnceLock::new();

/// The representation an entry holds, with the timing that describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The stored status, headers and body.
    pub response: StoredResponse,
    /// When it was stored, and the `Date` it is measured against.
    pub timing: EntryTiming,
    /// The caching directives parsed at admission.
    ///
    /// Stored rather than re-parsed per hit: `Cache-Control` may be a dozen directives and parsing it
    /// on the hit path would put a string scan in front of every served byte.
    pub metadata: CachingMetadata,
    /// The effective freshness lifetime, already capped by `max_ttl`.
    pub lifetime: Duration,
    /// The tags this entry was stored under, empty when tag ingestion is off.
    ///
    /// Held so a later purge can find it by tag. Unused by the read path, which is why it costs one
    /// empty `Vec` and no branch.
    pub tags: Vec<String>,
    /// The epoch this entry was stored under, compared at **lookup** rather than only at insert.
    ///
    /// **This is what makes invalidation correct without an atomic compare-and-write.** An entry's own epoch
    /// tells a reader how old its provenance is; [`Store::purged_since`] tells it whether a purge naming this
    /// URL has happened since. A `memory` deployment compares against its own counter and a shared one against
    /// a counter another process owns, and neither needs the write to be conditional — the read declines.
    ///
    /// Zero for an entry stored before this field existed, which is correct: every purge is at least epoch 1,
    /// so an unstamped entry reads as "older than every purge" rather than as fresh.
    pub epoch: u64,
}

impl Entry {
    /// How many bytes this entry accounts for.
    pub fn counted_bytes(&self) -> usize {
        self.response.counted_bytes() + self.tags.iter().map(|tag| tag.len() + 32).sum::<usize>()
    }
}
