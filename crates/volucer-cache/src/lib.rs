//! The HTTP cache's storage: a bounded sharded store, and the freshness arithmetic over it.
//!
//! # What is here, and what is deliberately not
//!
//! This crate answers four questions and nothing else:
//!
//! 1. what a cached response *is* — [`value::StoredResponse`], and what its caching headers say —
//!    [`value::CachingMetadata`];
//! 2. how a URL and a representation are named — [`key::PrimaryKey`], [`key::VariantKey`];
//! 3. how old an entry is and whether it may be served — [`freshness::EntryTiming`],
//!    [`freshness::Freshness`];
//! 4. where the bytes live — [`store::Store`], one per pool, bounded and evicting; a `disk` pool keeps
//!    the entry in one file and maps the body through [`disk`].
//!
//! It does **not** know what a request is. There is no `hyper` request here, no listener, no configuration
//! file: the caller resolves a policy from [`volucer_core::cache`] and hands this crate the answers. That split
//! is what lets the store and the freshness arithmetic be tested with no socket, no clock and no allocator —
//! and it is why phase 2 lands behind a decision phase 1 already proved.
//!
//! # What stampede control adds, and where it lives
//!
//! [`collapse`] is the one piece that is asynchronous, and it is still not a request: it knows a key, a limit
//! and a gate. The decision to serve a stale entry rather than wait is made by the caller's policy, so this
//! crate only ever records what the caller then did ([`store::PoolStats`]) — which is what keeps the two
//! fresh/stale questions in one place, [`freshness`], instead of one per producer.
//!
//! # Where the cache sits
//!
//! After the response exists and before it is written: the stored bytes are what the client would have
//! received, with the hop-by-hop headers already stripped and `Content-Length` already recomputed. On a hit the
//! body is handed straight back with the stored header list replayed, `Age` derived, and the three
//! server-generated headers — HSTS, the request id, and this crate's own diagnostic — added by the listener
//! afterwards. A hit and a miss therefore produce the same final header set, which is a test rather than an
//! intention.

#![deny(unsafe_code)]

pub mod collapse;
pub mod disk;
#[cfg(feature = "redis")]
pub mod epoch;
pub mod freshness;
pub mod key;
pub mod metrics;
pub mod pools;
#[cfg(target_os = "linux")]
pub mod shared;
pub mod store;
pub(crate) mod value;

pub use collapse::{Collapse, Flight, Waited};
pub use disk::DirLock;
#[cfg(feature = "redis")]
pub use epoch::EpochReader;
pub use freshness::{age_value, Entry, EntryTiming, Freshness, StaleCause};
pub use key::{hex, KeyRequest, MethodClass, PrimaryKey, UrlParts, UrlSelector, VariantKey};
pub use metrics::Result;
pub use pools::Pools;
#[cfg(target_os = "linux")]
pub use shared::SharedRegion;
pub use store::{Eviction, Lookup, PoolReport, PoolStats, Recount, Refusal, Store, UNSTAMPED};
pub use value::{CachingMetadata, StoredResponse};

#[cfg(test)]
mod tests;

/// Whether a header name is one a cache must not store.
///
/// Four names, each for a stated reason — see [`value`]'s module documentation:
///
/// - `content-length`, because it is recomputed from the body actually sent and a stored length could disagree
///   with the stored body after a compression decision;
/// - `age`, because it is derived per response and a stored one ages in the wrong direction;
/// - `surrogate-key` and `cache-tag`, because they are this server's control metadata and not something a public
///   client should receive — the same reasoning as the existing `X-Sendfile` stripping.
///
/// The hop-by-hop names are **not** here: the listener has already dropped them by the time a response reaches a
/// cache, and a second list would be two implementations of one rule that could drift.
pub fn is_storage_metadata(name: &str) -> bool {
    matches!(
        name,
        "content-length" | "age" | "surrogate-key" | "cache-tag"
    )
}
