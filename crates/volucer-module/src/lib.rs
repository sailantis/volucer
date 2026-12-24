//! The host side of a language runtime loaded as a native module.
//!
//! This crate is what Volucer uses to load `volucer_php` (or any other language module) into its own
//! process. It is deliberately **language-neutral**: it knows the shape of a request, a response and
//! a versioned ABI, and nothing about PHP, Zend or any other interpreter.
//!
//! # Why a loader crate, and not a `dlopen` in the backend
//!
//! Three things have to be true before a single byte of a request is dispatched, and each one is a
//! distinct failure that a caller would otherwise reproduce by hand:
//!
//! 1. **The library must be loadable with global symbol visibility.** A Rust `cdylib` exports only
//!    its own `#[no_mangle]` items, so an interpreter's symbols reach an extension only because the
//!    module `NEEDED`s a shared engine — and an extension opened by a *host* resolves against the
//!    process's global scope. `Library::new` is `RTLD_LOCAL`, which is exactly the mode that fails;
//!    see [`load_globally`].
//! 2. **The ABI version must be checked before anything else is called.** A symbol table cannot
//!    distinguish ABI 1 from ABI 2 — the names are the same and the layouts are not.
//! 3. **Every symbol must be resolved up front.** A lazily-resolved function is a missing entry
//!    point discovered mid-request, with a request's state already live.
//!
//! # Layout invariant
//!
//! [`abi`] mirrors the C header. The numbers are asserted on both sides — `offset_of!` here, and
//! `_Static_assert` in the header compiled by the module's build — so a field added to one side and
//! not the other is a build failure rather than a shifted read of a host struct.

pub mod abi;
pub mod discovery;
pub mod install;
pub mod loader;
pub mod manifest;
pub mod package;

pub use abi::{
    Identified, LanguageModule, ModuleStatus, RequestBuilder, RequestView, ResponseHeader,
    ResponseView, ABI_VERSION, ERR_NOT_STARTED, ERR_NO_ENGINE, OUTCOME_EXIT, OUTCOME_OK,
};
pub use discovery::{
    discover, find, matches_version, DiscoveryError, Package, MANIFEST_NAME, SEARCH_PATH_ENV,
};
pub use install::{install, verify_sums, write_sums, InstallError, Installed, SUMS_NAME};
pub use loader::{
    load, load_expecting, load_prefork, probe, probe_raw, Expected, LoadedModule, ModuleError,
};
pub use manifest::{Capability, Manifest, ManifestError, SUPPORTED_ABI};
pub use package::{verify, verify_package, Problem, Report, VerifyError};
