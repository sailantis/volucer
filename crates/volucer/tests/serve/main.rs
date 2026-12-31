//! Smoke tests for the `volucer` binary: the real executable, a real backend, a real socket.
//!
//! `volucer serve` is the product, and the library tests next to it prove the parts in isolation.
//! What is asserted here is what only the shipped binary can be asked: that the configuration file
//! reaches the listener it describes, that a signal reloads or rolls it, that a command line prints
//! what it claims, and that a request travels the whole path.
//!
//! # Why this is a directory of modules
//!
//! It was one file of 5,765 lines and 55 tests covering twelve unrelated subjects, and the cost was
//! concrete: a failure in the ACME reload path and a failure in the `--override` grammar appeared in
//! the same run with nothing but line number to tell them apart. The split follows the seams the
//! tests themselves already drew — each module below is a subject a reader would name, and each
//! depends on `harness` and on nothing else in this directory.
//!
//! | module | what it covers |
//! | --- | --- |
//! | [`listeners`] | a real listener in front of a real backend, HTTP and FastCGI |
//! | [`cli`] | `version`, `health`, `check`, and the configuration/override grammar |
//! | [`origins`] | an HTTP origin behind the binary, and the 502/504 split |
//! | [`reloads`] | `SIGHUP`, ACME, and the TLS surface (`#[cfg(unix)]`) |
//! | [`logging`] | the access log, the request id, worker-list agreement |
//! | [`rolling`] | `SIGUSR2` and a targeted pool roll (`#[cfg(unix)]`) |
//!
//! One test binary, so `cargo test --test serve` still runs all 55 and `--test serve -- reloads`
//! selects a section. `harness` is declared with `#[macro_use]` because it owns the `require_*!`
//! macros, and a `macro_rules!` has to be in scope before the module that calls it is parsed.
//!
//! Skipped, with a printed reason, when `php-cgi` is unavailable or the binary has not been built.

#[macro_use]
mod harness;

mod cli;
mod embedded_crash;
mod listeners;
mod logging;
mod modules;
mod origins;
#[cfg(unix)]
mod prefork;
mod reloads;
mod rolling;
mod watching;
