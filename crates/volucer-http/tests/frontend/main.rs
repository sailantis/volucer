//! Integration tests for the HTTP front-end.
//!
//! These are the tests that prove the front-end actually works end to end: a real `volucer-http`
//! listener, a real HTTP client over a real socket, a real worker pool, and the shipped PHP SDK on
//! the far end. The unit tests in `src/listener/` cover the two conversions in isolation; what is
//! under test here is everything between a browser-shaped request and the bytes that come back.
//!
//! Two things are asserted that a unit test cannot reach. First, that the blocking backends are
//! reached safely from the async front-end — the pool serves through `spawn_blocking`, and a
//! mistake there shows up as a stall rather than a wrong value. Second, that concurrent requests are
//! served in parallel: the pool has more slots than one, and the front-end must not serialise them
//! behind a single blocking call.
//!
//! # Why this is a directory of modules rather than one file
//!
//! It was one file of 5,866 lines and 93 tests, which is past the size where a failing test can be
//! found by scanning. The split follows the section banners the file already carried, so the
//! grouping is one a reader of the old file would recognise, and the modules are in the order those
//! sections appeared.
//!
//! `harness` holds the fixtures — the listener under test, the raw-socket client, the origin
//! fixture, the site-table builders — and every section imports from it. That is why the sections
//! share one *binary* rather than one file per section: `cargo test --test frontend` still runs all
//! 93 tests, `--test frontend -- worker` still selects a section, and there is exactly one copy of
//! the harness rather than one per target.
//!
//! Skipped, with a printed reason, when no `php` binary is on `PATH`.
//!
//! [harness]: crate::harness

mod harness;

mod basic_auth;
mod cache;
mod extension_lists;
mod forward_auth;
mod headers;
mod path_access;
mod proxy_protocol;
mod rate_limits;
mod redirects;
mod routes;
mod sendfile;
mod static_files;
mod timeouts;
mod upstream;
mod upstream_pool;
mod websocket_events;
mod websocket_route;
mod well_known;
mod worker;
