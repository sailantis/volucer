//! The `Date` header, cached so that reading it is not a clock read.
//!
//! `hyper` writes this header itself and does it well, except that it checks the wall clock on
//! every poll of a connection future — `Dispatcher::poll_inner` calls `T::update_date()`
//! unconditionally — which on a machine with a slow clock source is measurable several times per
//! request. The header's finest resolution is one second, so a value refreshed on a one-second
//! timer is indistinguishable on the wire and costs an `ArcSwap` load to read.
//!
//! The ticker is one detached thread for the whole process, started on first use. It formats one
//! value per second and swaps it; readers clone a `HeaderValue` (a `Bytes` refcount) rather than
//! format or parse anything.

use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use hyper::header::HeaderValue;

static CACHE: OnceLock<ArcSwap<HeaderValue>> = OnceLock::new();

/// The current date as an HTTP-date header value.
pub fn current() -> HeaderValue {
    let cache = CACHE.get_or_init(|| {
        start_ticker();
        ArcSwap::from_pointee(render())
    });
    cache.load().as_ref().clone()
}

fn start_ticker() {
    let _ = std::thread::Builder::new()
        .name("volucer-date".to_string())
        .spawn(|| {
            // A one-second tick aligned to the next second boundary, so the published value is
            // never more than a few milliseconds stale.
            loop {
                let wait = Duration::from_millis((1000 - (now_millis() % 1000)) as u64)
                    + Duration::from_millis(2);
                std::thread::sleep(wait);
                if let Some(cache) = CACHE.get() {
                    cache.store(std::sync::Arc::new(render()));
                }
            }
        });
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn render() -> HeaderValue {
    let text = httpdate::fmt_http_date(SystemTime::now());
    HeaderValue::from_str(&text).expect("an HTTP-date is a valid header value")
}
