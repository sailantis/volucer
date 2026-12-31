//! Serving files from the document root, without a backend.
//!
//! This is the layer that turns "serves PHP" into "can front a site". It sits
//! above the backends, not beside them: a request is answered here when the path
//! names a real file, and goes to PHP when it does not. That is exactly why an
//! ordinary application with a front controller keeps working — `/about` is not a
//! file, so it is still PHP's.
//!
//! # The two rules it must not break
//!
//! **A URL path is untrusted text**, and it must never name a file outside the
//! document root. `..` segments are refused before anything else happens, and
//! percent-decoding is deliberately *not* applied: the raw path decides which
//! file is served, so `%2e%2e%2f` cannot travel further than the literal string
//! `%2e%2e%2f`. PHP's router, which does decode, is reached through the front
//! controller and is a separate trust boundary.
//!
//! **No blocking call on the runtime thread.** Resolving a path means `stat` and
//! `open`, which are not quick on every filesystem, so the decision is made in a
//! single [`tokio::task::spawn_blocking`] closure that returns a [`Plan`]. Only
//! the bytes are handled on the runtime, through [`tokio::fs::File`], which runs
//! its reads on the blocking pool for us.
//!
//! # What is deliberately missing
//!
//! - **Zero-copy** (`sendfile`, `TransmitFile`). A file is streamed in 64 KiB
//!   blocks instead: a copy per block, and a real cost on large files. Doing
//!   better means `hyper`'s Unix-only `SendFile` body, which is a second code
//!   path rather than a faster one.
//! - **Compression on the fly.** Precompressed variants are served; nothing is
//!   compressed here, because doing it per request spends a worker thread on work
//!   the build should have done once.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use hyper::body::Body;
use hyper::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, ALLOW, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH,
    CONTENT_RANGE, CONTENT_TYPE, ETAG, IF_MATCH, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE,
    LAST_MODIFIED, LOCATION, RANGE, VARY,
};
use hyper::{HeaderMap, Method, Response, StatusCode};

use crate::error::HttpError;
use crate::listener::{body_of, ResponseBody};
use volucer_core::config::ListFormat;
use volucer_core::ExtensionVerdict;
/// The boundary a multi-range answer declares its parts with.
///
/// Fixed rather than random: a boundary only has to be something the parts do not
/// contain, and a part is a slice of a file this server chose, so a literal that
/// cannot appear in a `Content-Range` line is enough. A random one would cost a
/// source of randomness per request and buy nothing.
const MULTIPART_BOUNDARY: &str = "volucer-boundary";

/// How much of a file to hold in memory at once when streaming it.
///
/// Sized against the number of syscalls a large file costs rather than against the
/// largest read the kernel will do: at 64 KiB a 1 MiB file is 16 reads and 16
/// `poll_frame` wakeups, and each of those is a thread hop because `tokio`fs` reads
/// run on the blocking pool. Measured on a 12-core host at c=96, moving to 512 KiB:
///
/// ```text
///     100,000 B    34,956 -> 65,326 rps   (+87%)
///     1,048,576 B   4,291 -> 15,397 rps   (+259%)
/// ```
///
/// 1 MiB was measured too and is not better (14,336 rps at 1 MiB files), so this is
/// the knee, not an arbitrary "bigger is faster". It is also the memory a single
/// in-flight response holds to stream one block, which is why it is not larger: 512
/// KiB against 96 connections is 48 MiB of buffers, and at 1 MiB it would be 96 MiB.
const STREAM_CHUNK: usize = 512 * 1024;

/// The static layer's configuration and document root.
///
/// An alias for the shared type rather than a definition, because the layer is built from a site
/// and therefore has to be buildable by whatever builds the site table — which must not be this
/// front-end, since a reload applies whether or not an HTTP listener exists. The *behaviour* over
/// a file is here; what it decides from is in `volucer_watch`.
pub use volucer_watch::StaticFiles;

/// A response this layer produced. The body is boxed so a file can stream while
/// an error page is a few bytes.
pub type StaticResponse = Response<ResponseBody>;

/// Everything the layer needs to know about a request.
#[derive(Debug)]
pub struct Request<'a> {
    pub method: &'a Method,
    /// The raw request path, still percent-encoded.
    pub path: &'a str,
    pub headers: &'a HeaderMap,
    /// The `Host` header, used verbatim in a redirect.
    pub host: Option<&'a str>,
}

/// Answer a static request, or say it is not one.
///
/// `None` means "not a file: dispatch it". Every error here is a *complete*
/// answer — a 404, 403, 416 — because this layer exists so PHP never sees a
/// request for a file that is not there.
pub async fn respond(
    request: Request<'_>,
    files: &StaticFiles,
) -> Option<Result<StaticResponse, HttpError>> {
    respond_with_root(request, files, None, None).await
}

/// [`respond`] for a request whose route states its own `root`.
///
/// `route_root` is the root and the `path_prefix` it is mounted at. The prefix is required rather than
/// optional because a root without one is refused at startup: a mount with no mount point is the site's
/// document root, which is the other variant.
pub async fn respond_with_root(
    request: Request<'_>,
    files: &StaticFiles,
    route_root: Option<(&Path, &str)>,
    route_directory_listing: Option<bool>,
) -> Option<Result<StaticResponse, HttpError>> {
    if !files.config.enabled {
        return None;
    }

    // Only these are meaningful for a file. Anything else — `POST`, `PUT`,
    // `DELETE` — belongs to the application even when the path names a file,
    // because a framework may well route it.
    if !matches!(
        *request.method,
        Method::GET | Method::HEAD | Method::OPTIONS
    ) {
        return None;
    }

    let plan = decide(&request, files, route_root, route_directory_listing).await;
    Some(match plan {
        Plan::NotAFile => return None,
        Plan::NotFound => Ok(status_only(StatusCode::NOT_FOUND)),
        Plan::Forbidden => Ok(status_only(StatusCode::FORBIDDEN)),
        Plan::BadRequest(reason) => Err(HttpError::BadRequest(reason)),
        Plan::Redirect(location) => Ok(Response::builder()
            .status(StatusCode::MOVED_PERMANENTLY)
            .header(LOCATION, location)
            .body(body_of(Bytes::new()))
            .expect("a redirect is a valid response")),
        Plan::File(file) => answer(&request, files, file).await,
        Plan::Listing(listing) => listing_response(&request, listing),
        // `decide` turns the pending marker into `Listing` before returning; reaching here means
        // the blocking task itself could not be joined, which has no directory contents to show.
        Plan::PendingListing(_) => Ok(status_only(StatusCode::INTERNAL_SERVER_ERROR)),
    })
}

/// One file to serve: where it is, and the handle that already measured it.
///
/// The handle is the point on Windows. There `plan` opens the file it measures, so
/// a request for a real file arrives holding the descriptor its length and
/// modification time came from, and there is no second `open` for a file the server
/// has already opened once. Unix leaves it `None` and opens in the body; see
/// [`measure`] for why the platforms differ.
#[derive(Debug)]
struct ServeFile {
    path: PathBuf,
    encoding: Option<&'static str>,
    length: u64,
    modified: Option<SystemTime>,
    open: Option<File>,
    /// The original path, when a precompressed variant is being served: the content type is the
    /// original file's, not the variant's `.br`/`.gz` extension.
    content_type_path: Option<PathBuf>,
}

/// One entry in a generated directory listing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ListingEntry {
    name: String,
    is_dir: bool,
    /// File size in bytes; 0 for directories.
    size: u64,
    /// Last modification time, when the filesystem reports one.
    modified: Option<SystemTime>,
}

/// A directory listing ready to render.
#[derive(Debug)]
struct Listing {
    /// The request path, shown as the title and heading.
    path: String,
    /// Whether a parent `../` link belongs at the top (not at the document or route root).
    show_parent: bool,
    /// Entries already filtered and sorted: directories first, then files, by name.
    entries: Vec<ListingEntry>,
    /// The rendering chosen by `directory_listing_format`.
    format: ListFormat,
}

/// A directory whose listing must be read off the runtime thread.
#[derive(Debug)]
struct ListingRequest {
    directory: PathBuf,
    path: String,
    show_parent: bool,
    /// Whether a leading `.well-known` entry is published in this listing.
    allow_well_known: bool,
}

/// What the blocking half decided.
///
/// Returning a plan is what keeps every `stat` off the runtime thread while
/// leaving the bytes on it.
#[derive(Debug)]
enum Plan {
    /// Nothing here: the backend's business.
    NotAFile,
    NotFound,
    Forbidden,
    BadRequest(String),
    /// A directory URL without its trailing slash.
    Redirect(String),
    /// A real file, with the handle it was measured through when there is one.
    File(ServeFile),
    /// A generated directory listing, read inside `spawn_blocking` by [`read_listing`].
    Listing(Listing),
    /// The synchronous decision reached a directory that needs a listing read; [`decide`] turns
    /// this marker into [`Plan::Listing`] on the blocking pool.
    PendingListing(ListingRequest),
}

/// The values the decision needs, borrowed from the request.
///
/// Only `Accept-Encoding` is read here: everything else a file's answer depends on
/// is decided after the file has been measured.
#[derive(Debug, Default)]
struct Wanted<'a> {
    accept_encoding: Option<&'a str>,
    /// Whether the client already holds a version, so the answer may be a `304`
    /// with no body.
    ///
    /// Only consulted on Windows, where it decides the syscall order rather than
    /// the response: when it is set the answer is complete from a `stat` alone, so
    /// opening the file first would create a handle nothing reads. A revalidating
    /// client is the common case for a cached asset, so that handle was not a rare
    /// cost. On Unix the order does not depend on it, so it is not computed — see
    /// [`Wanted::revalidating`].
    #[cfg(windows)]
    revalidating: bool,
}

impl<'a> Wanted<'a> {
    fn from(request: &Request<'a>) -> Self {
        Wanted {
            accept_encoding: header(request.headers, ACCEPT_ENCODING),
            #[cfg(windows)]
            revalidating: request.headers.contains_key(IF_NONE_MATCH)
                || request.headers.contains_key(IF_MODIFIED_SINCE),
        }
    }

    /// Whether this looks like a conditional request.
    ///
    /// A method rather than the field, so that Unix does not pay for two header
    /// lookups whose answer it never reads: there it is a constant, and the caller
    /// passes it to a [`measure`] that ignores it.
    #[cfg(windows)]
    fn revalidating(&self) -> bool {
        self.revalidating
    }

    #[cfg(not(windows))]
    fn revalidating(&self) -> bool {
        false
    }
}

/// Make the decision, and reach for the blocking pool only where it is warranted.
async fn decide(
    request: &Request<'_>,
    files: &StaticFiles,
    route_root: Option<(&Path, &str)>,
    route_directory_listing: Option<bool>,
) -> Plan {
    let owned = Owned {
        path: request.path,
        host: request.host,
        wanted: Wanted::from(request),
    };

    // The decision is one `statx` plus string work, and every question that can be
    // answered without touching the filesystem is answered before that syscall.
    // Hopping to the blocking pool for it therefore cost more than the syscall
    // did: a dispatch, two thread wakeups and a `Mutex` handoff. Measured on this
    // host, `GET /<file>` at 1,512 B and c=96: 40k rps before, 80k after, with the
    // per-request cost falling from 90 us to 57 us. Sampling the same load put 31%
    // of this layer's CPU in `_raw_spin_unlock_irqrestore` reached through
    // `futex_wake` / `try_to_wake_up`, with `blocking::pool::Spawner::spawn_thread`
    // in the stack — the hop itself, not the work it carried.
    //
    // The `'static` bound that forced `files.clone()` came from `spawn_blocking`
    // too, so borrowing here drops that clone. It was worth less than it looks:
    // removing it *in addition* to the hop moved nothing (80.1k against 80.4k),
    // and allocation was 0.95% of the profile. It is dropped because it is now
    // free, not because it was the problem.
    //
    // Blocking a runtime thread is only acceptable when the wait is short, and
    // that is the assumption this makes. It holds for a local filesystem, which
    // answers a `statx` in microseconds. It does *not* hold for a document root on
    // a network filesystem (`nfs`, `cifs`, `fuse`), where a `stat` is a round trip
    // that can take milliseconds and would occupy a runtime thread for the
    // duration. That deployment should either mount the root locally, or put the
    // files behind the backend — see `docs/04-STATIC-FILES.md`. Detecting it here
    // would cost a `statfs` per request; the right place for that check is where
    // the listener is built, where it can be decided once instead.
    let planned = plan(&owned, files, route_root, route_directory_listing);
    match planned {
        Plan::PendingListing(request) => {
            // `read_dir` and per-entry metadata are blocking filesystem calls; the listing is
            // assembled inside the blocking pool and never on the runtime thread.
            let files = files.clone();
            match tokio::task::spawn_blocking(move || read_listing(request, &files)).await {
                Ok(plan) => plan,
                Err(_) => Plan::Forbidden,
            }
        }
        other => other,
    }
}

/// What `decide` and its helpers read: the request's own path, host and headers.
#[derive(Debug)]
struct Owned<'a> {
    path: &'a str,
    host: Option<&'a str>,
    wanted: Wanted<'a>,
}

/// The decision, made off the runtime thread.
///
/// `route_root` is a route's `root` when the matching route states one, and `None` for the site's own
/// `document_root`. A route root is a **mount point**: the prefix is stripped before the path is joined,
/// so `path_prefix = "/downloads"` with `root = "/srv/files"` serves `/downloads/report.pdf` from
/// `/srv/files/report.pdf` — nginx's `alias`, which is what this key exists to be.
///
/// It stands in only for the *file* lookup: the script guard below still asks the site's list, so a
/// `.php` under a route root is refused rather than executed — a route root is a mount, not a second
/// application root.
fn plan(
    owned: &Owned,
    files: &StaticFiles,
    root: Option<(&Path, &str)>,
    route_directory_listing: Option<bool>,
) -> Plan {
    let path = owned.path;
    if path.contains('\0') {
        return Plan::BadRequest("the path contains a NUL byte".to_string());
    }
    // On Windows a short name (`SHELL~1.PHT`) resolves to `shell.phtml` without matching the
    // script extension or deny list, which sees only the URL text.
    if cfg!(windows) && volucer_core::path::has_short_name(owned.path) {
        return Plan::NotAFile;
    }

    // A route root is a mount: `{ path_prefix = "/downloads", root = "/srv/files" }` means the URL
    // `/downloads/x` names `/srv/files/x`. Without the strip the prefix would be looked for *inside* the
    // mount as a directory, which is the bug nginx's `alias` documentation is a warning about.
    //
    // The site's root is joined as written, because there the prefix is part of the path.
    let (root, path) = match root {
        Some((root, prefix)) => (root, volucer_core::config::path_after_prefix(path, prefix)),
        None => (files.document_root.as_path(), path),
    };
    // A route's own `root` is matched after its prefix, where no segment is the URL's first.
    let well_known = files.well_known && root == files.document_root.as_path();
    let listing_enabled = route_directory_listing.unwrap_or(files.config.directory_listing);
    let resolved = match resolve_under_root(root, path, well_known) {
        Resolution::Path(path) => path,
        // A dotfile is reported as missing rather than forbidden, matching how
        // nginx hides one: whether a file exists is not a client's business.
        Resolution::Dotfile => return Plan::NotFound,
        // Reported rather than clamped: a client that asked for
        // `../../etc/passwd` should not be told the path simply does not exist.
        Resolution::Outside => return Plan::Forbidden,
    };
    // The lexical check above does not see symlinks: the OS follows a link inside the root to a
    // target outside it. Resolve the target and refuse anything that leaves the root or hides a
    // dotfile/denied/script name behind another URL.
    let canonical_root = std::fs::canonicalize(root).ok();
    if let Some(canonical_root) = &canonical_root {
        if let Ok(target) = std::fs::canonicalize(&resolved) {
            if !target.starts_with(canonical_root) {
                return Plan::Forbidden;
            }
            if let Some(refusal) = canonical_refusal(&target, canonical_root, files, well_known) {
                return refusal;
            }
        }
    }

    // **The checks below read the canonical spelling of the request path**, the one routing and
    // access control already judge. Windows resolves `index.php::$DATA` and `index.php.` to the
    // same file as `index.php`, so a raw check would miss the script guard; a percent-encoded or
    // dot-segment spelling is likewise reduced before the extension lists are asked. The file is
    // still resolved from the raw path (that is deliberate — see `resolve_under_root`).
    let checked = volucer_core::path::canonical_path(owned.path);

    // **`deny` is decided first, before even the script guard**, because it is the only list that
    // can only ever *refuse*. Putting it first is what makes `deny = [".php"]` answer `403` rather
    // than the guard's quiet hand-over to the backend — the promise that a denied extension is
    // never the application's business. No list can make a script be *served*: `skip` and `only`
    // are decided after the guard, so they can only add to its refusal, never replace it.
    //
    // Checked on the *request* path (`owned.path`), matching the guard: a route root strips its
    // prefix before joining, and what must be judged is the name the client asked for rather than
    // the one the mount happens to hold. A directory index is the exception — see below.
    if files.extensions.decide(checked.as_ref()) == ExtensionVerdict::Deny {
        return Plan::Forbidden;
    }

    // A file a backend is meant to execute is never served from disk: sending
    // `index.php` as a file discloses its source, and `<?php …` is a valid
    // response body, so nothing downstream would notice. It goes to the
    // backend, which is also what makes `/index.php/foo` work. This reads the
    // *site's* list rather than PHP's constant, which is why `ScriptExtensions`
    // is shared with the routing layer instead of duplicated: two lists of "what
    // is a script" would drift, and the one that drifted would be the one that
    // serves source code.
    //
    // Checked *before* the stat because it is pure string work: asking the
    // filesystem about a path this layer may never serve is a round trip to learn
    // something the extension already answered.
    // The script guard asks about the *request* path, not the stripped one: a route root may make the
    // two differ (the prefix is not inside the mount), and what must never be served is the path the
    // client asked for. `owned.path` is that, so this reads it rather than the local `path`.
    if files.script_extensions.matches(checked.as_ref()) {
        return Plan::NotAFile;
    }

    // `skip` and `only`, after the guard so they cannot un-refuse a script. The directory index is
    // the one exception and the reason this is not simply `return`: `/assets/` has no extension at
    // all, so an allowlist would hand every directory to the application and stop `index.html`
    // being served. The index is judged below, against its own name, as the file it is.
    match files.extensions.decide(checked.as_ref()) {
        // `deny` already answered above, so this arm is unreachable — kept exhaustive rather than
        // wildcarded so a future variant cannot be silently treated as "serve it".
        ExtensionVerdict::Deny => return Plan::Forbidden,
        // Skipped and outside-an-allowlist both hand the request on. They differ only in *why*,
        // which is what a log line needs and a response does not. A directory URL is the exception:
        // its own path has no extension, so `directory_index`/`directory_listing` still get a say.
        ExtensionVerdict::Skip | ExtensionVerdict::OutsideOnly => {
            if !((files.config.directory_index || listing_enabled) && path.ends_with(['/', '\\'])) {
                return Plan::NotAFile;
            }
        }
        ExtensionVerdict::NotListed => {}
    }

    // A directory URL is answered before anything else is stat-ed, because the only file it can
    // name is one of its index files. The index is a file with its own extension, so it is judged
    // by that extension rather than by the directory's (absent) one: `only = [".css"]` therefore
    // does not serve `index.html`, and `deny = [".html"]` refuses an existing `index.html`. A
    // denied name that is not there does not shadow a later index.
    // Both separators: Windows resolves `/shell.php\` to the same file as `/shell.php`, and the
    // canonical path turns the trailing backslash into `/`, which would hide the script extension.
    if path.ends_with(['/', '\\']) {
        if files.config.directory_index {
            for name in &files.config.index_files {
                let verdict = files.extensions.decide(name);
                if matches!(
                    verdict,
                    ExtensionVerdict::Skip | ExtensionVerdict::OutsideOnly
                ) {
                    continue;
                }
                let index = resolved.join(name);
                if let Some(canonical_root) = &canonical_root {
                    if let Ok(target) = std::fs::canonicalize(&index) {
                        if !target.starts_with(canonical_root) {
                            return Plan::Forbidden;
                        }
                        if let Some(refusal) =
                            canonical_refusal(&target, canonical_root, files, well_known)
                        {
                            return refusal;
                        }
                    }
                }
                if verdict == ExtensionVerdict::Deny {
                    if std::fs::metadata(&index).is_ok_and(|metadata| metadata.is_file()) {
                        return Plan::Forbidden;
                    }
                    continue;
                }
                if let Some((file, metadata)) = measure(&index, owned.wanted.revalidating()) {
                    return describe(index, metadata, file, owned, files);
                }
            }
        }
        if listing_enabled {
            return listing_request(&resolved, owned, root, well_known);
        }
        // A directory with no index is not a file, so PHP gets it — an application may well have a
        // route for it.
        return Plan::NotAFile;
    }

    // One measurement, and it is the only one. What it costs depends on the
    // platform and on whether the answer can be a bodyless `304` at all -- see
    // [`measure`], which is where that decision lives.
    if let Some((file, metadata)) = measure(&resolved, owned.wanted.revalidating()) {
        return describe(resolved, metadata, file, owned, files);
    }

    // Not a regular file. A directory without its trailing slash redirects when it has an index
    // file to serve (with `directory_index`) or a listing to show; anything else is the
    // application's business.
    if std::fs::metadata(&resolved).is_ok_and(|metadata| metadata.is_dir()) {
        let has_index = files.config.directory_index
            && files
                .config
                .index_files
                .iter()
                .any(|name| resolved.join(name).is_file());
        if has_index || listing_enabled {
            // `docs` becomes `docs/`, so relative links inside the page or listing resolve
            // against it.
            return Plan::Redirect(directory_location(owned, files.server_port));
        }
    }

    // Not there, or not something this layer serves. `NotAFile` rather than a
    // 404: a path that names no file may still be the application's, and this
    // layer's job is to get out of the way rather than to shadow a route that
    // exists.
    Plan::NotAFile
}

/// A pending listing for `resolved`, with its parent rule decided against `root`.
fn listing_request(resolved: &Path, owned: &Owned<'_>, root: &Path, well_known: bool) -> Plan {
    let at_root = resolved == root;
    Plan::PendingListing(ListingRequest {
        directory: resolved.to_path_buf(),
        path: owned.path.to_string(),
        show_parent: !at_root,
        // `.well-known` is published only in the document root's own listing, with `well_known`.
        allow_well_known: well_known && at_root,
    })
}

/// How a `read_dir` failure maps to a plan: a missing path is not a file (the application's
/// business), while an existing directory that cannot be read is a `403`.
fn listing_error_plan(kind: std::io::ErrorKind) -> Plan {
    match kind {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => Plan::NotAFile,
        _ => Plan::Forbidden,
    }
}

/// Read and filter a directory listing inside `spawn_blocking`.
///
/// Only what the static layer would serve is listed: dotfiles (except a leading `.well-known` when
/// allowed), script extensions, and entries the extension policy denies, skips or excludes with
/// `only`. Directories sort before files, each group by name.
fn read_listing(request: ListingRequest, files: &StaticFiles) -> Plan {
    let read = match std::fs::read_dir(&request.directory) {
        Ok(read) => read,
        Err(err) => return listing_error_plan(err.kind()),
    };
    let mut entries = Vec::new();
    for entry in read {
        let Ok(entry) = entry else {
            return Plan::Forbidden;
        };
        let Ok(name) = entry.file_name().into_string() else {
            // A name that is not UTF-8 cannot be addressed by a UTF-8 URL path; leaving it out
            // avoids a link no client could follow.
            continue;
        };
        if name.starts_with('.') && !(name == ".well-known" && request.allow_well_known) {
            continue;
        }
        let Ok(metadata) = std::fs::metadata(entry.path()) else {
            continue;
        };
        let is_dir = metadata.is_dir();
        if !is_dir && !metadata.is_file() {
            continue;
        }
        // A directory link ends in `/`, so the static layer's request path ends with `/` too —
        // its extension policy and script guard do not match it, and the directory stays listed
        // even with `only`/`deny`/`skip` configured. Files are filtered by the same rules the
        // static layer would apply to a request for them.
        if !is_dir {
            if files.script_extensions.matches(&name) {
                continue;
            }
            match files.extensions.decide(&name) {
                ExtensionVerdict::NotListed => {}
                ExtensionVerdict::Deny | ExtensionVerdict::Skip | ExtensionVerdict::OutsideOnly => {
                    continue
                }
            }
        }
        entries.push(ListingEntry {
            name,
            is_dir,
            size: if is_dir { 0 } else { metadata.len() },
            modified: metadata.modified().ok(),
        });
    }
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    Plan::Listing(Listing {
        path: request.path,
        show_parent: request.show_parent,
        entries,
        format: files.config.directory_listing_format,
    })
}

/// Escape text for HTML element content and a double-quoted attribute.
fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// Render a listing as the generated HTML page: a small table with name, size and modified time.
fn render_listing_html(listing: &Listing) -> String {
    const STYLE: &str = "\
body{font-family:system-ui,-apple-system,\"Segoe UI\",sans-serif;background:#f6f7f9;color:#1f2328;margin:0;padding:2rem 1rem}\
main{max-width:56rem;margin:0 auto;background:#fff;border:1px solid #d0d7de;border-radius:8px;padding:1.5rem}\
h1{font-size:1.25rem;margin:0 0 1rem}\
table{border-collapse:collapse;width:100%;font-size:.95rem}\
th,td{padding:.4rem .6rem;text-align:left;border-bottom:1px solid #eaeef2;white-space:nowrap}\
th{font-weight:600;color:#57606a;font-size:.8rem;text-transform:uppercase;letter-spacing:.04em}\
th.size,td.size{text-align:right;font-variant-numeric:tabular-nums}\
td.time{color:#57606a}\
tr:hover td{background:#f6f8fa}\
a{color:#0969da;text-decoration:none}\
a:hover{text-decoration:underline}";
    let title = escape_html(&listing.path);
    let mut out = String::new();
    out.push_str("<!doctype html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n");
    out.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n");
    out.push_str(&format!(
        "<title>Index of {title}</title>\n<style>\n{STYLE}\n</style>\n</head>\n<body>\n<main>\n"
    ));
    out.push_str(&format!("<h1>Index of {title}</h1>\n<table>\n<thead>\n<tr><th>Name</th><th class=\"size\">Size</th><th>Modified</th></tr>\n</thead>\n<tbody>\n"));
    if listing.show_parent {
        out.push_str("<tr><td><a href=\"../\">../</a></td><td class=\"size\">\u{2014}</td><td class=\"time\">\u{2014}</td></tr>\n");
    }
    for entry in &listing.entries {
        let mut encoded = volucer_core::path::percent_encode_path(&entry.name);
        if entry.is_dir {
            encoded.push('/');
        }
        let display = if entry.is_dir {
            format!("{}/", entry.name)
        } else {
            entry.name.clone()
        };
        let size = if entry.is_dir {
            "\u{2014}".to_string()
        } else {
            format_size(entry.size)
        };
        let modified = entry
            .modified
            .map(httpdate::fmt_http_date)
            .unwrap_or_else(|| "\u{2014}".to_string());
        out.push_str(&format!(
            "<tr><td><a href=\"{}\">{}</a></td><td class=\"size\">{}</td><td class=\"time\">{}</td></tr>\n",
            escape_html(&encoded),
            escape_html(&display),
            escape_html(&size),
            escape_html(&modified),
        ));
    }
    out.push_str("</tbody>\n</table>\n</main>\n</body>\n</html>\n");
    out
}

/// Render a listing as a JSON array of entries, for tools.
fn render_listing_json(listing: &Listing) -> String {
    let entries: Vec<serde_json::Value> = listing
        .entries
        .iter()
        .map(|entry| {
            serde_json::json!({
                "name": entry.name,
                "type": if entry.is_dir { "directory" } else { "file" },
                "size": if entry.is_dir {
                    serde_json::Value::Null
                } else {
                    serde_json::Value::from(entry.size)
                },
                "modified": entry.modified.and_then(unix_seconds),
            })
        })
        .collect();
    serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string())
}

/// Format a byte count for people: whole bytes below 1 KiB, one decimal above.
fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Seconds since the Unix epoch, or `None` for a time before it or a clock error.
fn unix_seconds(time: SystemTime) -> Option<u64> {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

/// Answer a generated directory listing: HTML or JSON, no-store, and a HEAD/OPTIONS without the body.
fn listing_response(request: &Request<'_>, listing: Listing) -> Result<StaticResponse, HttpError> {
    let (body, content_type) = match listing.format {
        ListFormat::Html => (render_listing_html(&listing), "text/html; charset=utf-8"),
        ListFormat::Json => (
            render_listing_json(&listing),
            "application/json; charset=utf-8",
        ),
    };
    let mut builder = build(StatusCode::OK)
        .header(CONTENT_TYPE, content_type)
        .header(CACHE_CONTROL, "no-store");
    if request.method == Method::OPTIONS {
        builder = builder.header(ALLOW, "GET, HEAD, OPTIONS");
    }
    let length = body.len();
    let body = if matches!(*request.method, Method::HEAD | Method::OPTIONS) {
        body_of(Bytes::new())
    } else {
        body_of(Bytes::from(body))
    };
    builder
        .header(CONTENT_LENGTH, length)
        .body(body)
        .map_err(|err| HttpError::BadGateway(err.to_string()))
}
/// Measure `path`, opening it only when the response will need the bytes.
///
/// `None` means "not a regular file", which the caller turns into a redirect or
/// `NotAFile`.
///
/// **This is a Windows-only optimisation, and the branch is the point.** On Windows
/// a `stat` of a *present* file is the call that does not scale — 1.10x for 12
/// threads against 1, where the same path's `open` reaches 1.44x — so `stat`+`open`
/// becomes `open`+`fstat`, replacing the serialising call with one that
/// parallelises. Measured at +44% end to end there.
///
/// On Unix the same change is worth nothing: `statx` is ~1.3 us and already scales
/// 7.6x, so there is no serialising call to remove, and an interleaved A/B measured
/// the difference as noise. Unix therefore keeps its original shape — one `stat`,
/// and the `open` left to the body — which is also the only safe order there: a FIFO
/// opened for reading blocks until a writer appears, so the type must be known
/// before the open.
///
/// `revalidating` is the Windows exception again: a `304` is complete from a `stat`
/// alone, and opening a handle nothing reads measured slower than not opening one.
/// A cached asset revalidates on every load, so that is not a rare path.
fn measure(path: &Path, revalidating: bool) -> Option<(Option<File>, std::fs::Metadata)> {
    #[cfg(windows)]
    if !revalidating {
        // A directory cannot be opened on Windows, so this doubles as the type
        // check: `File::open` fails with `PermissionDenied` for a directory and
        // `NotFound` for a missing path, and neither can block. The metadata comes
        // from the handle, so the file served is the file measured.
        let file = File::open(path).ok()?;
        let metadata = file.metadata().ok()?;
        return metadata.is_file().then_some((Some(file), metadata));
    }

    // The parameter stays in the signature on both platforms because the callers
    // compute it unconditionally, but only the Windows branch above reads it. On
    // Unix this is the whole story, and an unread binding under `-D warnings` is an
    // error rather than a hint — which is how this compiled everywhere except the
    // one platform CI builds on.
    #[cfg(not(windows))]
    let _ = revalidating;

    // One `stat`, and the handle is left to the body. `is_dir()` and `is_file()`
    // each stat on their own, so asking both would be two round trips to learn one
    // fact; the metadata answers both and is what the answer is built from.
    let metadata = std::fs::metadata(path).ok()?;
    metadata.is_file().then_some((None, metadata))
}

/// Turn a file that is known to exist into a `Plan::File`.
///
/// The metadata is passed in rather than read here: the caller has already opened
/// (or stat-ed) the path to establish that it is a file, and asking again would be
/// a second round trip for a fact already in hand.
fn describe(
    path: PathBuf,
    metadata: std::fs::Metadata,
    open: Option<File>,
    owned: &Owned<'_>,
    files: &StaticFiles,
) -> Plan {
    let original = (files.config.precompressed && owned.wanted.accept_encoding.is_some())
        .then(|| path.clone());
    let (path, encoding, length, modified, open) = choose_encoding(
        &path,
        metadata.len(),
        metadata.modified().ok(),
        open,
        &owned.wanted,
        files,
    );
    Plan::File(ServeFile {
        path,
        encoding,
        length,
        modified,
        open,
        content_type_path: if encoding.is_some() { original } else { None },
    })
}

/// Resolve a URL path to a file under the document root.
#[derive(Debug)]
enum Resolution {
    Path(PathBuf),
    /// A dotfile component, which the configuration refuses.
    Dotfile,
    /// A path that tries to leave the document root.
    Outside,
}

/// Join a request path onto the document root, refusing escapes.
///
/// Only `Normal` components are accepted, and nothing is percent-decoded: the raw
/// text decides which file is served, so an encoded `..` is a file name that
/// happens not to exist rather than a way out of the root.
fn resolve_under_root(root: &Path, path: &str, well_known: bool) -> Resolution {
    let mut out = root.to_path_buf();
    let mut saw_dotfile = false;
    let mut first = true;

    for component in Path::new(path).components() {
        match component {
            Component::Normal(segment) => {
                // On Windows a segment like `C:` is a drive prefix once pushed: `PathBuf::push`
                // replaces the root with it, giving a drive-relative path outside the document
                // root. Refused here on every platform, the same rule `cgi::climbs_out` applies.
                let name = segment.to_string_lossy();
                let bytes = name.as_bytes();
                if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
                    return Resolution::Outside;
                }
                let published = well_known && first && segment == ".well-known";
                if name.starts_with('.') && !published {
                    saw_dotfile = true;
                }
                first = false;
                out.push(segment);
            }
            // The leading `/`, which is a root marker rather than a segment.
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir | Component::Prefix(_) => return Resolution::Outside,
        }
    }

    if saw_dotfile {
        return Resolution::Dotfile;
    }
    Resolution::Path(out)
}

/// Refuse a symlink-resolved target whose canonical name is hidden, denied or a script extension.
fn canonical_refusal(
    target: &Path,
    canonical_root: &Path,
    files: &StaticFiles,
    well_known: bool,
) -> Option<Plan> {
    let relative = target.strip_prefix(canonical_root).ok()?;
    let mut parts: Vec<String> = Vec::new();
    for (index, component) in relative.components().enumerate() {
        let Component::Normal(name) = component else {
            continue;
        };
        let name = name.to_string_lossy().into_owned();
        if name.starts_with('.') && !(well_known && index == 0 && name == ".well-known") {
            return Some(Plan::NotFound);
        }
        parts.push(name);
    }
    let relative = parts.join("/");
    if relative.is_empty() {
        return None;
    }
    if files.extensions.decide(&relative) == ExtensionVerdict::Deny {
        return Some(Plan::Forbidden);
    }
    if files.script_extensions.matches(&relative) {
        return Some(Plan::NotAFile);
    }
    None
}

/// The `Location` for a directory requested without its trailing slash.
fn directory_location(owned: &Owned<'_>, server_port: Option<u16>) -> String {
    // `Host` is the client's own, and a client follows the redirect, so it is
    // used verbatim — it already carries a port when there is one to carry.
    let path = owned.path.trim_end_matches(['/', '\\']);
    match owned.host {
        Some(host) if !host.is_empty() => format!("//{host}{path}/"),
        _ => {
            // `None` on a listener with no port — a unix socket — and the redirect is then to
            // `//localhost/…` with no port at all, which is what a client of that socket would
            // follow. `:0` or `:80` would both name a port the request did not arrive on.
            let port = match server_port {
                Some(80) | None => String::new(),
                Some(port) => format!(":{port}"),
            };
            format!("//localhost{port}{path}/")
        }
    }
}

/// Serve one file: validators, ranges, precompressed variants.
async fn answer(
    request: &Request<'_>,
    files: &StaticFiles,
    file: ServeFile,
) -> Result<StaticResponse, HttpError> {
    let ServeFile {
        path,
        encoding,
        length,
        modified,
        open,
        content_type_path,
    } = file;
    let content_type_path = content_type_path.as_deref().unwrap_or(&path);
    let mut headers = HeaderMap::new();

    // A `Last-Modified` that cannot be formatted would be worse than none: a
    // client would compare against a value it cannot parse.
    if let Some(modified) = modified {
        if let Ok(value) = httpdate::fmt_http_date(modified).parse() {
            headers.insert(LAST_MODIFIED, value);
        }
    }

    // The validator, from the same two facts a conditional request compares
    // against: the length and the modification time. Strong rather than weak,
    // because the bytes really are the ones the length describes.
    let tag = format!(
        "\"{:x}-{:x}\"",
        length,
        modified
            .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|since| since.as_secs())
            .unwrap_or(0)
    );
    headers.insert(ETAG, tag.parse().expect("a quoted etag"));
    headers.insert(
        CONTENT_TYPE,
        content_type(content_type_path, &files.config.mime_types)
            .parse()
            .expect("validated at startup"),
    );
    headers.insert(ACCEPT_RANGES, "bytes".parse().expect("a literal"));
    headers.insert(
        CACHE_CONTROL,
        files
            .config
            .cache_control
            .parse()
            .expect("validated at startup"),
    );
    if let Some(encoding) = encoding {
        headers.insert(CONTENT_ENCODING, encoding.parse().expect("a literal"));
        // The same URL answers differently by encoding, so a cache must key on
        // it. Without this a proxy that saw the gzip answer could hand it to a
        // client that cannot read it.
        headers.insert(VARY, "accept-encoding".parse().expect("a literal"));
    }

    // Conditional before anything is sent: a client that already has the file
    // should not receive a byte of it, a range overlapping its copy included.
    let precondition = conditional(request, &headers, &tag, modified);
    if let Precondition::Answer(response) = precondition {
        return Ok(response);
    }

    if matches!(*request.method, Method::HEAD | Method::OPTIONS) {
        return head_response(request, &headers, length);
    }

    // A failed `If-Range` is not an error: it means "you have an old copy, take
    // the whole thing", so the range is ignored rather than refused.
    let range = match precondition {
        Precondition::IgnoreRange => None,
        _ => request
            .headers
            .get(RANGE)
            .and_then(|value| value.to_str().ok())
            .map(|value| parse_ranges(value, length)),
    };

    match range {
        None | Some(Ranges::Ignore) => {
            stream(&path, open, 0, length, &headers, StatusCode::OK).await
        }
        Some(Ranges::Unsatisfiable) => Ok(build(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(CONTENT_RANGE, format!("bytes */{length}"))
            .body(body_of(Bytes::new()))
            .expect("headers are valid")),
        Some(Ranges::One(range)) => {
            let mut headers = headers.clone();
            headers.insert(
                CONTENT_RANGE,
                range.content_range(length).parse().expect("a literal"),
            );
            stream(
                &path,
                open,
                range.start,
                range.len(),
                &headers,
                StatusCode::PARTIAL_CONTENT,
            )
            .await
        }
        // A multi-range answer reads the same file once per part, so it keeps the
        // path rather than the handle: a handle carries one file offset, and
        // handing it to the assembler would make the parts depend on each other.
        Some(Ranges::Many(ranges)) => {
            multi_range(
                &path,
                content_type_path,
                ranges,
                length,
                &headers,
                files.config.max_multirange.as_u64(),
                &files.config.mime_types,
            )
            .await
        }
    }
}

/// The headers-only answer, for the methods that take no body.
///
/// `HEAD` is suppressed by `hyper` while keeping the length it is told, and
/// `OPTIONS` describes the resource without sending it. Both are the headers
/// alone, and neither is a range request.
fn head_response(
    request: &Request<'_>,
    headers: &HeaderMap,
    length: u64,
) -> Result<StaticResponse, HttpError> {
    let mut builder = build(StatusCode::OK);
    for (name, value) in headers.iter() {
        builder = builder.header(name, value);
    }
    if request.method == Method::OPTIONS {
        builder = builder.header(ALLOW, "GET, HEAD, OPTIONS");
    }
    builder
        .header(CONTENT_LENGTH, length)
        .body(body_of(Bytes::new()))
        .map_err(|err| HttpError::BadGateway(err.to_string()))
}

/// What the precondition header fields decided.
enum Precondition {
    /// Send the representation, honouring any range.
    Proceed,
    /// Send this instead: a 304, or a 412 for a failed `If-Match`.
    Answer(StaticResponse),
    /// Ignore any `Range`, because a failed `If-Range` means the client is
    /// working from an older copy and should have the whole representation.
    IgnoreRange,
}

/// If the client already has this exact version, answer without the bytes.
fn conditional(
    request: &Request<'_>,
    headers: &HeaderMap,
    tag: &str,
    modified: Option<SystemTime>,
) -> Precondition {
    let header = |name| {
        request
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
    };

    // `If-Match` is a precondition rather than a cache check: it exists so a
    // client can be sure it is not acting on a version it has never seen. This
    // layer only reads, so a mismatch is a 412 rather than a 304.
    if let Some(value) = header(IF_MATCH) {
        if value.trim() != "*" && !etag_matches(value, tag) {
            return Precondition::Answer(precondition_failed(headers));
        }
    }

    // An entity tag, when present, *is* the validator — `If-Modified-Since` is
    // then ignored, because a stale date must not override a tag the client
    // actually sent.
    let none_match = header(IF_NONE_MATCH);
    if let Some(value) = none_match {
        if etag_matches(value, tag) {
            return Precondition::Answer(not_modified(headers));
        }
    }

    if none_match.is_none() {
        if let (Some(since), Some(modified)) = (header(IF_MODIFIED_SINCE), modified) {
            if let Ok(since) = httpdate::parse_http_date(since) {
                // Truncated to whole seconds, because the header carries no
                // sub-second precision. Comparing the raw `SystemTime` would report
                // the file as newer than the date the client was sent, and the client
                // would re-download an unchanged file for ever.
                if truncate_to_seconds(modified) <= since {
                    return Precondition::Answer(not_modified(headers));
                }
            }
        }
    }

    // `If-Range` decides whether a range may be honoured at all. The comparison
    // does **not** fall back from one kind of validator to the other: a client
    // that sent an entity tag did not send a date, so treating the file's own
    // `Last-Modified` as though the client had sent it would honour a range on a
    // copy the client may have had for weeks.
    if request.headers.contains_key(RANGE) {
        if let Some(value) = header(IF_RANGE) {
            let value = value.trim();
            let current = if looks_like_entity_tag(value) {
                etag_matches(value, tag)
            } else {
                httpdate::parse_http_date(value).ok().is_some_and(|sent| {
                    modified.is_some_and(|modified| truncate_to_seconds(modified) == sent)
                })
            };
            if !current {
                return Precondition::IgnoreRange;
            }
        }
    }

    Precondition::Proceed
}

/// Whether an `If-Range` value is an entity tag rather than a date.
///
/// An entity tag is quoted, optionally with the `W/` weakness prefix; a date is
/// not. There is no third form, so anything unquoted is read as a date.
fn looks_like_entity_tag(value: &str) -> bool {
    value.strip_prefix("W/").unwrap_or(value).starts_with('"')
}
fn truncate_to_seconds(time: SystemTime) -> SystemTime {
    let seconds = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0);
    SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(seconds)
}

/// Whether an `If-Match`/`If-None-Match`/`If-Range` value names this entity tag.
///
/// Strong comparison only, and only a tag the client sent verbatim: weak
/// comparison would accept `W/"…"` for a strong tag, which is the distinction the
/// `W/` prefix exists to make.
fn etag_matches(value: &str, tag: &str) -> bool {
    value.split(',').any(|candidate| candidate.trim() == tag)
}

fn not_modified(headers: &HeaderMap) -> StaticResponse {
    let mut response = build(StatusCode::NOT_MODIFIED);
    for (name, value) in headers.iter() {
        // A 304 must not carry an encoding-specific `Vary` it does not depend
        // on... it does, so everything but the body headers is kept.
        response = response.header(name, value);
    }
    // Deliberately no `Content-Length`: a 304 has no body, and a length would
    // have to be zero to be truthful — which is how a client ends up believing
    // the resource is empty.
    response
        .body(body_of(Bytes::new()))
        .expect("headers are valid")
}

fn precondition_failed(headers: &HeaderMap) -> StaticResponse {
    let mut response = build(StatusCode::PRECONDITION_FAILED);
    if let Some(value) = headers.get(ETAG) {
        response = response.header(ETAG, value);
    }
    response
        .body(body_of(Bytes::new()))
        .expect("headers are valid")
}

/// A refusal with no body.
///
/// **`no-store` is set here rather than left to the caller**, and it is the one header a refusal
/// must never omit: a `404` with no caching directive is *heuristically cacheable* — RFC 9111 §4.2.2
/// lets a cache keep it for any freshness it can guess — so a URL that 404s once can keep 404ing
/// for a client long after the file is deployed. The error-page renderer sets the same header on the
/// answers it builds, which is what keeps the two paths indistinguishable to a cache.
fn status_only(status: StatusCode) -> StaticResponse {
    build(status)
        .header(CACHE_CONTROL, "no-store")
        .body(body_of(Bytes::new()))
        .expect("a status alone is a valid response")
}

fn build(status: StatusCode) -> hyper::http::response::Builder {
    Response::builder().status(status)
}

fn header(headers: &HeaderMap, name: hyper::header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// The `.br`/`.gz` variant to serve instead of the file, when there is one.
///
/// Only an *existing* variant is chosen, so a missing `file.gz` falls back to the
/// original rather than a 404 — the file the client asked for does exist.
///
/// Returns the handle to stream from. When a variant is chosen the handle `open`
/// is dropped and the variant's is opened instead, because a variant is a different
/// file with a different length; the metadata the answer is built from is the
/// variant's own, so a `Last-Modified` and a length never describe the original
/// while the bytes come from the variant.
#[allow(clippy::type_complexity)]
fn choose_encoding(
    path: &Path,
    length: u64,
    modified: Option<SystemTime>,
    open: Option<File>,
    wanted: &Wanted<'_>,
    files: &StaticFiles,
) -> (
    PathBuf,
    Option<&'static str>,
    u64,
    Option<SystemTime>,
    Option<File>,
) {
    if !files.config.precompressed {
        return (path.to_path_buf(), None, length, modified, open);
    }
    let Some(accept) = wanted.accept_encoding else {
        return (path.to_path_buf(), None, length, modified, open);
    };

    // Brotli first: it is smaller than gzip for text, so when the client accepts
    // both and both exist, it is the better answer.
    for (suffix, encoding) in [(".br", "br"), (".gz", "gzip")] {
        if !accepts_encoding(accept, encoding) {
            continue;
        }
        let candidate = PathBuf::from(format!("{}{suffix}", path.display()));
        // Opened rather than stat-ed, and its handle kept: it is the file the body
        // will be read from, so this costs one handle where a `stat` and a later
        // `open` would cost two. The variant's own metadata is what the validators
        // and length describe, because those bytes are the ones being served.
        if let Some((file, metadata)) = measure(&candidate, false) {
            return (
                candidate,
                Some(encoding),
                metadata.len(),
                metadata.modified().ok(),
                file,
            );
        }
    }

    (path.to_path_buf(), None, length, modified, open)
}

/// Whether an `Accept-Encoding` value offers this encoding with a non-zero
/// quality.
fn accepts_encoding(accept: &str, encoding: &str) -> bool {
    for part in accept.split(',') {
        let mut fields = part.split(';');
        let name = fields.next().unwrap_or_default().trim();
        if !name.eq_ignore_ascii_case(encoding) {
            continue;
        }
        let quality = fields
            .find_map(|field| {
                field
                    .trim()
                    .strip_prefix("q=")
                    .and_then(|value| value.parse::<f32>().ok())
            })
            .unwrap_or(1.0);
        return quality > 0.0;
    }
    false
}

/// One byte range, with an inclusive end like the header it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ByteRange {
    start: u64,
    end: u64,
}

impl ByteRange {
    fn len(&self) -> u64 {
        self.end - self.start + 1
    }

    fn content_range(&self, total: u64) -> String {
        format!("bytes {}-{}/{}", self.start, self.end, total)
    }
}

/// What a `Range` header asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ranges {
    One(ByteRange),
    Many(Vec<ByteRange>),
    /// A range that names no byte at all, which is a 416.
    Unsatisfiable,
    /// Nothing usable was asked for, so the whole representation is sent.
    ///
    /// RFC 9110 is explicit that a server which cannot honour a range sends the
    /// whole thing: a missing feature is not a client error.
    Ignore,
}

/// Parse `Range: bytes=…`.
fn parse_ranges(value: &str, length: u64) -> Ranges {
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return Ranges::Ignore;
    };

    let mut ranges = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((start, end)) = part.split_once('-') else {
            return Ranges::Ignore;
        };

        let range = match (start.trim(), end.trim()) {
            // `bytes=-500`: the last 500 bytes, which is what a player seeking to
            // the end of a media file asks for.
            ("", suffix) => match suffix.parse::<u64>() {
                // `bytes=-0` names no byte, which is unsatisfiable rather than
                // malformed: the client asked for a suffix of nothing.
                Ok(0) => return Ranges::Unsatisfiable,
                Ok(_) if length == 0 => return Ranges::Unsatisfiable,
                Ok(suffix) => ByteRange {
                    start: length.saturating_sub(suffix.min(length)),
                    end: length.saturating_sub(1),
                },
                Err(_) => return Ranges::Ignore,
            },
            (start, "") => match start.parse::<u64>() {
                Ok(start) if start < length => ByteRange {
                    start,
                    end: length - 1,
                },
                Ok(_) => return Ranges::Unsatisfiable,
                Err(_) => return Ranges::Ignore,
            },
            (start, end) => match (start.parse::<u64>(), end.parse::<u64>()) {
                (Ok(start), Ok(end)) if start <= end && start < length => ByteRange {
                    start,
                    end: end.min(length - 1),
                },
                // `bytes=100-50` is malformed rather than unsatisfiable, and a
                // malformed range is ignored.
                (Ok(start), Ok(end)) if start > end => return Ranges::Ignore,
                (Ok(_), Ok(_)) => return Ranges::Unsatisfiable,
                _ => return Ranges::Ignore,
            },
        };
        ranges.push(range);
    }

    match ranges.len() {
        0 => Ranges::Ignore,
        1 => Ranges::One(ranges[0]),
        _ => Ranges::Many(ranges),
    }
}

/// Stream a slice of a file as the response body.
///
/// `open` is the handle [`measure`] already took, when there is one. It is `None`
/// on Unix by design, and on Windows for a path that was measured by `stat`.
async fn stream(
    path: &Path,
    open: Option<File>,
    offset: u64,
    length: u64,
    headers: &HeaderMap,
    status: StatusCode,
) -> Result<StaticResponse, HttpError> {
    let mut builder = build(status);
    for (name, value) in headers.iter() {
        builder = builder.header(name, value);
    }
    builder = builder.header(CONTENT_LENGTH, length);

    builder
        .body(stream_body(path, open, offset, length).await?)
        .map_err(|err| HttpError::BadGateway(err.to_string()))
}

/// The size at or below which a slice is read once, on the runtime thread.
///
/// This is the counterpart of a `sendfile`, not a substitute for one: it does not
/// avoid the copy into userspace, it avoids the *hop*. `tokio::fs::File` is a
/// `spawn_blocking` per read by construction — that is the whole of what it is for
/// — so a small file paid two thread wakeups and a `Mutex` handoff to copy a few
/// kilobytes. Below this threshold the slice is read with a single `pread` on the
/// calling thread and handed to `hyper` as one already-in-memory frame, which is
/// the shape a small response wants anyway: exact `Content-Length`, one frame, no
/// stream to poll.
///
/// Measured on a 12-core host, `GET /<file>` at c=96, against the same binary
/// streaming the same file through `tokio::fs::File`:
///
/// ```text
///     file        streamed     one pread
///     ---------   ----------   -----------
///     4,976 B      78,381       242,877     (3.1x)
///     20,000 B     74,736       205,100     (2.7x)
/// ```
///
/// The threshold is where a single `pread` stops being cheap. A local filesystem
/// serves a few hundred kilobytes out of the page cache in tens of microseconds,
/// which is less time than the hop it replaces; a megabyte is not, and would also
/// hold that whole slice in memory per in-flight request. So 100,000 B and above
/// stay streamed — their win comes from [`STREAM_CHUNK`], not from this.
///
/// Reads above this also must not block the runtime thread on a slow device, which
/// is the same assumption [`decide`] documents.
const INLINE_READ_MAX: u64 = 256 * 1024;

/// The body for a slice of a file.
///
/// Two shapes, chosen by size: a small slice is read here and becomes one in-memory
/// frame; a large one is streamed from a `tokio` file. See [`INLINE_READ_MAX`] for
/// why the boundary is where it is.
///
/// `open` is the handle [`measure`] took, which exists only on Windows — see that
/// function for why. It covers the whole file and a single range of it alike,
/// because seeking a descriptor of this task's own is safe: it is not shared, so a
/// range does not have to resolve the path again. `None` opens the path here, which
/// is what Unix always did.
async fn stream_body(
    path: &Path,
    open: Option<File>,
    offset: u64,
    length: u64,
) -> Result<ResponseBody, HttpError> {
    use tokio::io::AsyncSeekExt;

    let file = match open {
        Some(file) => file,
        None => match File::open(path) {
            Ok(file) => file,
            // Vanished between the `stat` and the `open`. The headers already say
            // 200, so the honest answer is an empty body rather than a truncated
            // one; a client sees a short read and retries.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(body_of(Bytes::new()))
            }
            Err(err) => {
                return Err(HttpError::BadGateway(format!(
                    "cannot open {}: {err}",
                    path.display()
                )))
            }
        },
    };

    if length <= INLINE_READ_MAX {
        let mut buffer = vec![0u8; length as usize];
        if let Err(err) = read_exactly_at(&file, &mut buffer, offset) {
            return Err(HttpError::BadGateway(format!(
                "cannot read {}: {err}",
                path.display()
            )));
        }

        return Ok(body_of(Bytes::from(buffer)));
    }

    let mut file = tokio::fs::File::from_std(file);
    if offset > 0 {
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|err| HttpError::BadGateway(err.to_string()))?;
    }

    Ok(UnsyncBoxBody::new(FileBody {
        file,
        remaining: length,
    }))
}

/// Fill `buffer` from `offset`, on the calling thread.
///
/// `pread` rather than `seek` + `read` because the two shapes differ under
/// concurrency: a `seek` mutates the descriptor, so two tasks sharing one would
/// interleave. This descriptor is not shared, but the platform call that cannot be
/// wrong is the one to use.
///
/// A short read is an error rather than a shorter body. `Content-Length` has already
/// promised `length` bytes, so returning fewer would desynchronise the connection —
/// and the file changing size between the `stat` and here is a deployment in
/// progress, not something a client can be told about mid-response.
fn read_exactly_at(file: &std::fs::File, buffer: &mut [u8], offset: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;

        file.read_exact_at(buffer, offset)
    }

    #[cfg(not(unix))]
    {
        use std::io::{Read, Seek, SeekFrom};

        // Windows has no `pread`, so the descriptor is seeked. It is not shared
        // across tasks, so the ordering the unix comment warns about cannot arise.
        let mut file = file;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(buffer)
    }
}

/// Serve a file a backend named, through the same paths a static file uses.
///
/// The point of `X-Sendfile` is that the answer is *a file*, so it must get everything the static
/// layer already does: `ETag`, `Last-Modified`, `If-None-Match`, `If-Range`, ranges, `HEAD`, and the
/// 64 KiB streamed body. Reimplementing any of that here would be a second answer to the same
/// questions, and the one that drifted would be the one serving a truncated download.
///
/// `resolved` is the path `SendfilePolicy::resolve` returned, **not** the string the backend named:
/// the file opened is then the file that was checked, which closes the time-of-check/time-of-use gap
/// a symlink swapped in between would otherwise open.
///
/// The layer is consulted even when `static_files` is disabled for the site, and that is deliberate:
/// `static_files` governs whether a *request path* is answered from disk, which is a routing
/// decision; this is an answer the application already decided to give. An application-only site
/// that turns the static layer off is exactly the site most likely to need a large download.
pub async fn sendfile(
    request: Request<'_>,
    files: &StaticFiles,
    resolved: PathBuf,
) -> Result<StaticResponse, HttpError> {
    // One `stat`, and it is the only one: `length` and `modified` are what the validators and the
    // body both need, and asking `is_file()` first would be a second round trip to learn the same
    // fact. `resolve` already established it is a regular file, so the error arm is a file that
    // vanished in between — answered as a 404 rather than a 500, because that is what it now is.
    let metadata = match std::fs::metadata(&resolved) {
        Ok(metadata) => metadata,
        Err(err) => {
            return Err(HttpError::NotFound(format!(
                "the file {} named by the application could not be read: {err}",
                resolved.display()
            )))
        }
    };
    let length = metadata.len();
    let modified = metadata.modified().ok();
    answer(
        &request,
        files,
        ServeFile {
            path: resolved,
            encoding: None,
            length,
            modified,
            // Not the handle this layer opened: `resolve` stat-ed the path the
            // backend named, and the file is opened here from the path it
            // returned so the bytes come from the file that was checked.
            open: None,
            content_type_path: None,
        },
    )
    .await
}

/// A file streamed in fixed-size blocks, never buffered whole.
///
/// Hand-written rather than assembled from `http_body_util`'s adapters, because
/// the natural adapters (`StreamBody` over `ReaderStream`) need a `Stream`, and
/// the only way to get one without a new dependency is `futures` — a large tree
/// for a body that is forty lines. `poll_read_buf` does the one thing that is
/// easy to get wrong: filling a `BytesMut` without copying through a `Vec`.
struct FileBody {
    file: tokio::fs::File,
    /// How many bytes are still owed. `take` at the source would do the same,
    /// but keeping the count here means the size hint is exact.
    remaining: u64,
}

impl Body for FileBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<std::result::Result<hyper::body::Frame<Bytes>, std::io::Error>>>
    {
        let this = self.get_mut();
        if this.remaining == 0 {
            return std::task::Poll::Ready(None);
        }

        // Sized to what is left, so the last block of a large file does not
        // allocate 64 KiB to send three bytes.
        let want = (STREAM_CHUNK as u64).min(this.remaining) as usize;
        let mut buffer = bytes::BytesMut::with_capacity(want);

        match tokio_util::io::poll_read_buf(std::pin::Pin::new(&mut this.file), cx, &mut buffer) {
            std::task::Poll::Ready(Ok(0)) => {
                // A short file: the metadata said one thing and the read says
                // another, which is a deployment in progress. Stopping is the
                // only honest option — the framing already promised `length`.
                this.remaining = 0;
                std::task::Poll::Ready(None)
            }
            std::task::Poll::Ready(Ok(read)) => {
                this.remaining -= read as u64;
                std::task::Poll::Ready(Some(Ok(hyper::body::Frame::data(
                    buffer.split_to(read).freeze(),
                ))))
            }
            std::task::Poll::Ready(Err(err)) => {
                // Reported once, and not retried: a client that got a 200 with a
                // truncated body learns the truth from the connection closing.
                this.remaining = 0;
                std::task::Poll::Ready(Some(Err(err)))
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        // Exact, which is what lets `hyper` frame the response with a
        // `Content-Length` rather than chunked encoding.
        hyper::body::SizeHint::with_exact(self.remaining)
    }
}

/// Assemble a multi-range answer.
///
/// The parts are buffered, which is why the configuration has a size limit for
/// them: each part carries its own header, and a client is free to ask for
/// hundreds of tiny slices of a very large file. The limit is checked before a
/// byte is read.
async fn multi_range(
    path: &Path,
    content_type_path: &Path,
    ranges: Vec<ByteRange>,
    total: u64,
    headers: &HeaderMap,
    limit: u64,
    mime_types: &BTreeMap<String, String>,
) -> Result<StaticResponse, HttpError> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    // The framing as well as the payload: a boundary line, a header and two
    // CRLFs per part, plus the closing boundary.
    let framing = ranges.len() as u64 * 256 + 64;
    let payload: u64 = ranges.iter().map(ByteRange::len).sum();
    if framing + payload > limit {
        // Refused rather than answered: the client can ask for the parts
        // individually, which streams rather than buffering.
        return Err(HttpError::BadRequest(format!(
            "a multi-range request for {payload} bytes exceeds the {limit} byte limit; \
             request the ranges one at a time"
        )));
    }

    let mut file =
        tokio::fs::File::from_std(std::fs::File::open(path).map_err(|err| {
            HttpError::BadGateway(format!("cannot open {}: {err}", path.display()))
        })?);

    let mut out: Vec<u8> = Vec::with_capacity((framing + payload) as usize);
    let mut buffer = vec![0u8; STREAM_CHUNK];
    for range in &ranges {
        out.extend_from_slice(format!("--{MULTIPART_BOUNDARY}\r\n").as_bytes());
        out.extend_from_slice(
            format!(
                "Content-Type: {}\r\n",
                content_type(content_type_path, mime_types)
            )
            .as_bytes(),
        );
        out.extend_from_slice(
            format!("Content-Range: {}\r\n\r\n", range.content_range(total)).as_bytes(),
        );

        file.seek(std::io::SeekFrom::Start(range.start))
            .await
            .map_err(|err| HttpError::BadGateway(err.to_string()))?;
        let mut remaining = range.len();
        while remaining > 0 {
            let want = (buffer.len() as u64).min(remaining) as usize;
            let read = file
                .read(&mut buffer[..want])
                .await
                .map_err(|err| HttpError::BadGateway(err.to_string()))?;
            if read == 0 {
                break;
            }
            out.extend_from_slice(&buffer[..read]);
            remaining -= read as u64;
        }
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{MULTIPART_BOUNDARY}--\r\n").as_bytes());

    let mut builder = build(StatusCode::PARTIAL_CONTENT).header(
        CONTENT_TYPE,
        format!("multipart/byteranges; boundary={MULTIPART_BOUNDARY}"),
    );
    for (name, value) in headers.iter() {
        // The single-part headers describe one range, which is wrong for a
        // multipart answer, so only the validators and the caching are carried.
        if name == CONTENT_TYPE || name == CONTENT_RANGE {
            continue;
        }
        builder = builder.header(name, value);
    }
    builder = builder.header(CONTENT_LENGTH, out.len());

    builder
        .body(body_of(Bytes::from(out)))
        .map_err(|err| HttpError::BadGateway(err.to_string()))
}

/// The content type for a file, by extension.
///
/// Operator-configured `static_files.mime_types` entries win over the built-in table, which is a
/// short list of what a web build actually contains rather than a dependency with a thousand
/// entries. Anything in neither is `application/octet-stream`, which is honest: the client asked
/// the server, and the server does not know. Error pages do not go through here; their types
/// come from `config::error_page_content_type`.
fn content_type<'a>(path: &Path, configured: &'a BTreeMap<String, String>) -> Cow<'a, str> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    if !extension.is_empty() {
        if let Some(value) = configured.get(&extension) {
            return Cow::Borrowed(value.as_str());
        }
    }

    let builtin = match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "xml" => "application/xml",
        "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "br" => "application/brotli",
        _ => "application/octet-stream",
    };
    Cow::Borrowed(builtin)
}

/// A `Host` header split into name and port.
pub fn split_host(host: &str, fallback: u16) -> (String, u16) {
    match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() => match port.parse() {
            Ok(port) => (name.to_string(), port),
            Err(_) => (host.to_string(), fallback),
        },
        _ => (host.to_string(), fallback),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use std::fs;
    use volucer_core::config::StaticConfig;

    fn fixture(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "volucer-static-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create the fixture root");
        for (relative, contents) in files {
            let path = root.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create a fixture directory");
            }
            fs::write(&path, contents).expect("write a fixture file");
        }
        root
    }

    fn layer(root: &Path, enabled: bool) -> StaticFiles {
        StaticFiles {
            config: StaticConfig {
                enabled,
                ..StaticConfig::default()
            },
            document_root: root.to_path_buf(),
            server_port: Some(8080),
            script_extensions: volucer_core::ScriptExtensions::default(),
            well_known: false,
            extensions: volucer_core::ExtensionPolicy::default(),
        }
    }

    fn no_headers() -> HeaderMap {
        HeaderMap::new()
    }

    /// Run an async test body on a runtime built here.
    ///
    /// `#[tokio::test]` is not available — the `macros` feature does not resolve
    /// on this machine — and building the runtime explicitly keeps the async
    /// boundary visible in the tests as well as in the production code.
    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a tokio runtime")
            .block_on(future)
    }

    /// A request as the blocking half sees it, with no headers set.
    ///
    /// Built through [`Wanted::from`] rather than by hand, so the tests cannot
    /// drift from the fields the platform actually has.
    fn owned<'a>(path: &'a str, headers: &'a HeaderMap) -> Owned<'a> {
        Owned {
            path,
            host: Some("example.test"),
            wanted: Wanted::from(&Request {
                method: &Method::GET,
                path,
                headers,
                host: Some("example.test"),
            }),
        }
    }

    fn request<'a>(method: &'a Method, path: &'a str, headers: &'a HeaderMap) -> Request<'a> {
        Request {
            method,
            path,
            headers,
            host: Some("example.test"),
        }
    }

    fn name_of(plan: &Plan) -> &'static str {
        match plan {
            Plan::NotAFile => "not a file",
            Plan::NotFound => "not found",
            Plan::Forbidden => "forbidden",
            Plan::BadRequest(_) => "bad request",
            Plan::Redirect(_) => "redirect",
            Plan::File { .. } => "a file",
            Plan::Listing(_) | Plan::PendingListing(_) => "a listing",
        }
    }

    #[test]
    fn static_serving_is_off_unless_it_is_configured() {
        assert!(!StaticConfig::default().enabled);
    }

    #[test]
    fn a_dotfile_is_denied() {
        let root = Path::new("/srv/app");
        assert!(matches!(
            resolve_under_root(root, "/.env", false),
            Resolution::Dotfile
        ));
        assert!(matches!(
            resolve_under_root(root, "/.git/config", false),
            Resolution::Dotfile
        ));
        assert!(matches!(
            resolve_under_root(root, "/assets/app.js", false),
            Resolution::Path(_)
        ));
        // A leading dot alone is the whole rule, so `.well-known` is hidden too until the site
        // publishes it.
        assert!(matches!(
            resolve_under_root(root, "/.well-known/acme-challenge/token", false),
            Resolution::Dotfile
        ));
    }

    #[test]
    fn a_published_well_known_is_the_only_dot_segment_let_through() {
        let root = Path::new("/srv/app");
        for (path, published) in [
            ("/.well-known/security.txt", true),
            ("/.well-known", true),
            ("/.well-known/.env", false),
            ("/sub/.well-known/x", false),
            ("/.Well-Known/x", false),
            ("/.env", false),
        ] {
            assert_eq!(
                matches!(resolve_under_root(root, path, true), Resolution::Path(_)),
                published,
                "{path}"
            );
        }
    }

    #[test]
    fn a_parent_traversal_cannot_leave_the_root() {
        let root = Path::new("/srv/app");
        for path in [
            "/../etc/passwd",
            "/assets/../../etc/passwd",
            // A drive-relative segment: on Windows pushing `C:` onto a path replaces the root.
            "/C:/Windows/win.ini",
            "/assets/C:/Windows/win.ini",
        ] {
            assert!(
                matches!(resolve_under_root(root, path, false), Resolution::Outside),
                "{path} must be refused"
            );
        }
        // The percent-encoded form is deliberately *not* decoded. It cannot
        // escape the root, so the only question is which refusal it earns: the
        // directory name starts with a dot, so the dotfile rule catches it.
        match resolve_under_root(root, "/..%2f..%2fetc/passwd", false) {
            Resolution::Dotfile => {}
            Resolution::Path(found) => assert!(found.starts_with(root), "{}", found.display()),
            Resolution::Outside => panic!("an encoded escape must not be treated as traversal"),
        }
    }

    #[test]
    fn a_suffix_range_takes_the_end_of_the_file() {
        assert_eq!(
            parse_ranges("bytes=-500", 1000),
            Ranges::One(ByteRange {
                start: 500,
                end: 999
            })
        );
        // A suffix longer than the file is the whole file, not an error.
        assert_eq!(
            parse_ranges("bytes=-5000", 1000),
            Ranges::One(ByteRange { start: 0, end: 999 })
        );
    }

    #[test]
    fn an_open_ended_range_reaches_the_last_byte() {
        assert_eq!(
            parse_ranges("bytes=100-", 1000),
            Ranges::One(ByteRange {
                start: 100,
                end: 999
            })
        );
        assert_eq!(
            parse_ranges("bytes=0-", 1000),
            Ranges::One(ByteRange { start: 0, end: 999 })
        );
    }

    #[test]
    fn an_end_past_the_file_is_clamped_not_refused() {
        assert_eq!(
            parse_ranges("bytes=0-9999999", 1000),
            Ranges::One(ByteRange { start: 0, end: 999 })
        );
    }

    #[test]
    fn a_range_that_names_no_byte_is_unsatisfiable() {
        assert_eq!(parse_ranges("bytes=1000-", 1000), Ranges::Unsatisfiable);
        assert_eq!(parse_ranges("bytes=-0", 1000), Ranges::Unsatisfiable);
        assert_eq!(parse_ranges("bytes=5000-6000", 1000), Ranges::Unsatisfiable);
    }

    #[test]
    fn a_malformed_range_is_ignored_so_the_whole_file_is_sent() {
        assert_eq!(parse_ranges("items=0-10", 1000), Ranges::Ignore);
        assert_eq!(parse_ranges("bytes=100-50", 1000), Ranges::Ignore);
        assert_eq!(parse_ranges("", 1000), Ranges::Ignore);
        assert_eq!(parse_ranges("bytes=abc", 1000), Ranges::Ignore);
        assert_eq!(parse_ranges("bytes=abc-def", 1000), Ranges::Ignore);
    }

    #[test]
    fn several_ranges_are_reported_in_order() {
        assert_eq!(
            parse_ranges("bytes=0-99, 500-599", 1000),
            Ranges::Many(vec![
                ByteRange { start: 0, end: 99 },
                ByteRange {
                    start: 500,
                    end: 599
                },
            ])
        );
    }

    #[test]
    fn a_content_range_says_what_was_sent_out_of_what_exists() {
        let range = ByteRange {
            start: 100,
            end: 199,
        };
        assert_eq!(range.len(), 100);
        assert_eq!(range.content_range(1000), "bytes 100-199/1000");
    }

    #[test]
    fn a_multi_range_answer_is_buffered_so_it_is_capped() {
        block_on(async {
            let root = fixture("multilimit", &[("app.txt", &"x".repeat(4096))]);
            let files = StaticFiles {
                config: StaticConfig {
                    enabled: true,
                    // Below the two parts below, so the refusal is observable
                    // without a large file.
                    max_multirange: volucer_core::ByteSize::from_bytes(1024),
                    ..StaticConfig::default()
                },
                document_root: root.clone(),
                server_port: Some(8080),
                script_extensions: volucer_core::ScriptExtensions::default(),
                well_known: false,
                extensions: volucer_core::ExtensionPolicy::default(),
            };

            let mut headers = HeaderMap::new();
            headers.insert(RANGE, "bytes=0-2047,2048-4095".parse().unwrap());
            let answer = respond(request(&Method::GET, "/app.txt", &headers), &files)
                .await
                .expect("static serving is on");
            let err = answer.expect_err("2048 bytes of parts exceed a 1024 byte cap");
            assert_eq!(err.status(), 400, "{err}");

            // Under the cap, the same request is answered.
            let mut headers = HeaderMap::new();
            headers.insert(RANGE, "bytes=0-99,200-299".parse().unwrap());
            let answer = respond(request(&Method::GET, "/app.txt", &headers), &files)
                .await
                .unwrap()
                .expect("two small parts are under the cap");
            assert_eq!(answer.status(), StatusCode::PARTIAL_CONTENT);
            assert!(
                answer
                    .headers()
                    .get(CONTENT_TYPE)
                    .is_some_and(|value| value.to_str().unwrap().starts_with("multipart/")),
                "a multi-range answer declares its own type"
            );

            let _ = fs::remove_dir_all(&root);
        });
    }

    #[test]
    fn a_tag_is_matched_strongly() {
        assert!(etag_matches("\"abc\"", "\"abc\""));
        assert!(etag_matches("\"abc\", \"def\"", "\"def\""));
        // A weak tag is a different validator, not an equivalent one.
        assert!(!etag_matches("W/\"abc\"", "\"abc\""));
        assert!(!etag_matches("\"abc\"", "\"def\""));
    }

    #[test]
    fn an_if_range_value_is_read_as_the_kind_of_validator_it_is() {
        // A quoted value is an entity tag; a date is not. Without this
        // distinction a mismatched tag would be compared as a date and then
        // silently honoured against the file's own Last-Modified.
        assert!(looks_like_entity_tag("\"abc\""));
        assert!(looks_like_entity_tag("W/\"abc\""));
        assert!(!looks_like_entity_tag("Wed, 21 Oct 2015 07:28:00 GMT"));
        assert!(!looks_like_entity_tag("*"));
    }

    #[test]
    fn a_stale_entity_tag_makes_a_range_be_ignored_rather_than_honoured() {
        let mut headers = HeaderMap::new();
        headers.insert(IF_RANGE, "\"stale\"".parse().unwrap());
        headers.insert(RANGE, "bytes=2-5".parse().unwrap());

        match conditional(
            &request(&Method::GET, "/a.txt", &headers),
            &HeaderMap::new(),
            "\"current\"",
            None,
        ) {
            Precondition::IgnoreRange => {}
            other => panic!(
                "a mismatched tag must ignore the range: {}",
                name_of_precondition(&other)
            ),
        }

        // The matching tag honours it.
        let mut headers = HeaderMap::new();
        headers.insert(IF_RANGE, "\"current\"".parse().unwrap());
        headers.insert(RANGE, "bytes=2-5".parse().unwrap());
        assert!(matches!(
            conditional(
                &request(&Method::GET, "/a.txt", &headers),
                &HeaderMap::new(),
                "\"current\"",
                None
            ),
            Precondition::Proceed
        ));
    }

    #[test]
    fn a_matching_if_none_match_is_a_304_and_a_mismatched_one_is_not() {
        let mut headers = HeaderMap::new();
        headers.insert(IF_NONE_MATCH, "\"current\"".parse().unwrap());
        match conditional(
            &request(&Method::GET, "/a.txt", &headers),
            &HeaderMap::new(),
            "\"current\"",
            None,
        ) {
            Precondition::Answer(response) => {
                assert_eq!(response.status(), StatusCode::NOT_MODIFIED)
            }
            other => panic!("expected a 304, got {}", name_of_precondition(&other)),
        }

        let mut headers = HeaderMap::new();
        headers.insert(IF_NONE_MATCH, "\"other\"".parse().unwrap());
        assert!(matches!(
            conditional(
                &request(&Method::GET, "/a.txt", &headers),
                &HeaderMap::new(),
                "\"current\"",
                None
            ),
            Precondition::Proceed
        ));
    }

    #[test]
    fn a_failed_if_match_is_a_412_because_the_representations_disagree() {
        let mut headers = HeaderMap::new();
        headers.insert(IF_MATCH, "\"other\"".parse().unwrap());
        match conditional(
            &request(&Method::GET, "/a.txt", &headers),
            &HeaderMap::new(),
            "\"current\"",
            None,
        ) {
            Precondition::Answer(response) => {
                assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED)
            }
            other => panic!("expected a 412, got {}", name_of_precondition(&other)),
        }
    }

    fn name_of_precondition(precondition: &Precondition) -> &'static str {
        match precondition {
            Precondition::Proceed => "proceed",
            Precondition::Answer(_) => "an answer",
            Precondition::IgnoreRange => "ignore the range",
        }
    }

    /// What the platform promises about the handle a plan carries.
    ///
    /// Windows opens the file while measuring it, so the body must never resolve the
    /// path again — a plan that lost its handle would silently go back to two path
    /// resolutions with no visible difference in the response. Unix leaves the
    /// `open` to the body on purpose, and asserts that instead, so neither platform
    /// can drift into the other's shape unnoticed.
    #[test]
    fn a_planned_file_carries_a_handle_exactly_where_the_platform_opens_one() {
        let root = fixture("carries", &[("a.txt", "hello"), ("b.txt", "world")]);
        let files = layer(&root, true);
        let headers = no_headers();

        for path in ["/a.txt", "/b.txt"] {
            match plan(&owned(path, &headers), &files, None, None) {
                Plan::File(file) => {
                    #[cfg(windows)]
                    assert!(file.open.is_some(), "{path} lost its handle");
                    #[cfg(not(windows))]
                    assert!(file.open.is_none(), "{path} should not be open yet");
                    assert_eq!(file.length, 5);
                    assert_eq!(file.path, root.join(path.trim_start_matches('/')));
                }
                other => panic!("{path}: unexpected {}", name_of(&other)),
            }
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// A variant is a different file, so its length must be the variant's.
    ///
    /// Answering with the original's length and the variant's bytes — or the other
    /// way round — promises a `Content-Length` the body does not satisfy, which
    /// desynchronises the connection. The handle is only checked on the platform
    /// that opens variants eagerly; the length is checked everywhere.
    #[test]
    fn a_variant_is_served_with_its_own_length_and_its_own_handle() {
        let root = fixture(
            "variant-handle",
            &[("a.txt", "plain"), ("a.txt.br", "compressed-bytes")],
        );
        let mut files = layer(&root, true);
        files.config.precompressed = true;

        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT_ENCODING, "br".parse().unwrap());

        match plan(&owned("/a.txt", &headers), &files, None, None) {
            Plan::File(file) => {
                assert_eq!(file.encoding, Some("br"));
                assert_eq!(file.length, 16, "the length must be the variant's");
                assert!(file.path.ends_with("a.txt.br"));

                #[cfg(windows)]
                {
                    assert!(file.open.is_some(), "the variant lost its handle");
                    let mut probe = [0u8; 1];
                    use std::io::Read;
                    let mut open = file.open.unwrap();
                    open.read_exact(&mut probe)
                        .expect("the variant is readable");
                    assert_eq!(&probe, b"c", "the handle must be the variant's");
                }
                #[cfg(not(windows))]
                let _ = file.open;
            }
            other => panic!("unexpected {}", name_of(&other)),
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// A path that is not a regular file is refused rather than opened.
    ///
    /// A FIFO under the document root would block the open until a writer appeared,
    /// which would hang a runtime thread per request instead of answering — so the
    /// type is settled before the open on the platform where that is possible.
    #[cfg(unix)]
    #[test]
    fn a_fifo_is_never_opened() {
        let root = fixture("fifo", &[("index.html", "home")]);
        let fifo = root.join("pipe");
        // `mkfifo` as a subprocess rather than a `libc` call, so the test needs no
        // dependency this crate does not otherwise have.
        let created = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo should be available");
        assert!(created.success(), "could not create the FIFO");

        let files = layer(&root, true);
        // If this hangs, `plan` opened the FIFO: the test is the assertion.
        let outcome = plan(&owned("/pipe", &no_headers()), &files, None, None);
        assert_eq!(name_of(&outcome), "not a file");

        let _ = fs::remove_file(&fifo);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_encoding_is_accepted_only_with_a_non_zero_quality() {
        assert!(accepts_encoding("gzip", "gzip"));
        assert!(accepts_encoding("br, gzip", "gzip"));
        assert!(accepts_encoding("gzip;q=0.5", "gzip"));
        assert!(!accepts_encoding("gzip;q=0", "gzip"));
        assert!(!accepts_encoding("br", "gzip"));
        assert!(!accepts_encoding("identity", "gzip"));
        // A wildcard does not name the encoding, so it is not accepted: serving
        // a precompressed variant requires the client to have asked for it.
        assert!(!accepts_encoding("*", "gzip"));
    }

    #[test]
    fn content_types_cover_what_a_build_produces() {
        let none = BTreeMap::new();
        assert_eq!(
            content_type(Path::new("a/b/app.js"), &none),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            content_type(Path::new("style.CSS"), &none),
            "text/css; charset=utf-8"
        );
        assert_eq!(
            content_type(Path::new("index.html"), &none),
            "text/html; charset=utf-8"
        );
        assert_eq!(content_type(Path::new("font.woff2"), &none), "font/woff2");
        assert_eq!(
            content_type(Path::new("app.wasm"), &none),
            "application/wasm"
        );
        // Honest rather than guessed.
        assert_eq!(
            content_type(Path::new("archive.7z"), &none),
            "application/octet-stream"
        );
        assert_eq!(
            content_type(Path::new("LICENSE"), &none),
            "application/octet-stream"
        );
    }

    #[test]
    fn a_configured_mime_type_overrides_a_builtin_and_an_unknown_one() {
        let mut configured = BTreeMap::new();
        configured.insert(
            "webmanifest".to_string(),
            "application/manifest+json".to_string(),
        );
        configured.insert("css".to_string(), "text/x-custom".to_string());
        assert_eq!(
            content_type(Path::new("site.WEBMANIFEST"), &configured),
            "application/manifest+json"
        );
        assert_eq!(
            content_type(Path::new("assets/app.css"), &configured),
            "text/x-custom"
        );
        assert_eq!(
            content_type(Path::new("assets/app.js"), &configured),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            content_type(Path::new("archive.7z"), &configured),
            "application/octet-stream"
        );
    }

    #[test]
    fn a_host_header_can_be_split_without_assuming_a_port() {
        assert_eq!(
            split_host("example.test", 8080),
            ("example.test".into(), 8080)
        );
        assert_eq!(
            split_host("example.test:443", 8080),
            ("example.test".into(), 443)
        );
        assert_eq!(
            split_host("example.test:", 8080),
            ("example.test:".into(), 8080)
        );
    }

    #[test]
    fn a_directory_url_redirects_to_its_trailing_slash() {
        let headers = no_headers();
        let subject = owned("/docs", &headers);
        assert_eq!(
            directory_location(&subject, Some(8080)),
            "//example.test/docs/"
        );

        // Without a `Host`, the listener's own port is the honest answer.
        let mut bare = owned("/docs", &headers);
        bare.host = None;
        assert_eq!(
            directory_location(&bare, Some(8080)),
            "//localhost:8080/docs/"
        );
        assert_eq!(directory_location(&bare, Some(80)), "//localhost/docs/");
    }

    #[test]
    fn a_path_that_names_no_file_is_not_shadowed_by_its_absent_neighbour() {
        // `plan` stats the resolved path once and decides directory/file/neither
        // from that one metadata. The distinction this pins is the one that matters
        // to a front-controller application, where *every* route is a path that
        // names no file: `docs` exists as a directory, `about` does not exist at
        // all, and both must reach the backend rather than being answered here.
        //
        // An earlier shape asked `is_dir()` and then `is_file()`, which is two
        // `stat`s for one fact — measured at 2.05 `statx` per request against 1.05
        // after collapsing them. The answers are what this test holds; the count is
        // not observable from here, which is why the measurement is a `strace`.
        let root = fixture(
            "plan-one-stat",
            &[("docs/index.html", "docs"), ("file.txt", "x")],
        );
        let files = layer(&root, true);
        let headers = no_headers();

        // A directory with no index reaches the backend, not a redirect to nothing.
        fs::create_dir_all(root.join("empty")).expect("create the directory");
        assert_eq!(
            name_of(&plan(&owned("/empty", &headers), &files, None, None)),
            "not a file"
        );
        assert_eq!(
            name_of(&plan(&owned("/empty/", &headers), &files, None, None)),
            "not a file"
        );

        // A directory *with* an index still gets its redirect, from the same stat.
        assert_eq!(
            name_of(&plan(&owned("/docs", &headers), &files, None, None)),
            "redirect"
        );

        // A path that exists nowhere.
        assert_eq!(
            name_of(&plan(&owned("/about", &headers), &files, None, None)),
            "not a file"
        );

        // And a real file is still served, from the metadata the plan already had.
        match plan(&owned("/file.txt", &headers), &files, None, None) {
            Plan::File(file) => {
                assert_eq!(file.length, 1);
                // The handle travels with the plan on the platform that opens it
                // while measuring; Unix keeps its original shape and leaves the
                // `open` to the body.
                #[cfg(windows)]
                assert!(file.open.is_some(), "the plan should carry its handle");
                #[cfg(not(windows))]
                assert!(file.open.is_none(), "unix leaves the open to the body");
            }
            other => panic!("unexpected: {}", name_of(&other)),
        };

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn only_a_path_that_names_a_file_is_served_here() {
        let root = fixture(
            "plan",
            &[("index.html", "home"), ("assets/logo.svg", "<svg/>")],
        );
        let files = layer(&root, true);
        let headers = no_headers();

        // Not a file: PHP's business, which is how a front controller survives.
        for path in ["/about", "/api/users"] {
            let outcome = plan(&owned(path, &headers), &files, None, None);
            assert_eq!(name_of(&outcome), "not a file", "{path}");
        }

        // A real file: this layer's.
        let outcome = plan(&owned("/assets/logo.svg", &headers), &files, None, None);
        assert_eq!(name_of(&outcome), "a file");

        // A directory with an index is served through the index.
        match plan(&owned("/assets/", &headers), &files, None, None) {
            Plan::NotAFile => {}
            Plan::File(file) => {
                assert!(file.path.ends_with("index.html"), "{}", file.path.display())
            }
            other => panic!("unexpected: {}", name_of(&other)),
        };

        // A directory with no index is not a file, so PHP gets it.
        fs::create_dir_all(root.join("empty")).expect("create the directory");
        let outcome = plan(&owned("/empty/", &headers), &files, None, None);
        assert_eq!(name_of(&outcome), "not a file");

        // And the refusals.
        let outcome = plan(&owned("/../secret", &headers), &files, None, None);
        assert_eq!(name_of(&outcome), "forbidden");
        let outcome = plan(&owned("/.env", &headers), &files, None, None);
        assert_eq!(name_of(&outcome), "not found");

        let _ = fs::remove_dir_all(&root);
    }

    /// A file PHP is meant to execute must never come from this layer.
    ///
    /// This is a source-disclosure hole when it is wrong, and a silent one: PHP
    /// source is a perfectly valid response body, so the only symptom is that
    /// the client received the program instead of the program's output. The file
    /// is written here on purpose — the earlier version of the test above only
    /// asserted `not a file` for `/index.php` in a fixture that never *had* an
    /// `index.php`, so it passed for the wrong reason and hid exactly this.
    #[test]
    fn a_php_script_is_never_served_as_a_file() {
        let root = fixture(
            "phpguard",
            &[
                ("index.php", "<?php echo 'secret';"),
                ("app.php", "<?php echo 'secret';"),
                ("legacy.phtml", "<?php echo 'secret';"),
                ("old.php3", "<?php echo 'secret';"),
                ("public/style.css", "body{}"),
            ],
        );
        let files = layer(&root, true);
        let headers = no_headers();

        for path in [
            "/index.php",
            "/app.php",
            "/legacy.phtml",
            "/old.php3",
            // The spellings the filesystem resolves to the same file: a Windows stream suffix,
            // a trailing dot, a trailing backslash, and a percent-encoded name.
            "/index.php::$DATA",
            "/index.php.",
            "/index.php\\",
            "/%69ndex.php",
        ] {
            let outcome = plan(&owned(path, &headers), &files, None, None);
            assert_eq!(name_of(&outcome), "not a file", "{path} must go to PHP");
        }

        // Extension matching is case-insensitive, like the routing layer's.
        assert_eq!(
            name_of(&plan(&owned("/INDEX.PHP", &headers), &files, None, None)),
            "not a file"
        );

        // A plain file with a misleading name is still a file.
        assert_eq!(
            name_of(&plan(
                &owned("/public/style.css", &headers),
                &files,
                None,
                None
            )),
            "a file"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// A script the *site's* list names must never come from this layer either.
    ///
    /// Step 38's security half. Widening the router alone would make `/app.py` routable and then
    /// this layer would serve it from disk — sending a Python program's source to the client,
    /// which is the same disclosure `index.php` was, in a language whose files are far more likely
    /// to carry credentials. The list is the site's, so the deployment that widened the router is
    /// the one that widened this.
    #[test]
    fn a_widened_script_extension_is_never_served_as_a_file() {
        let root = fixture(
            "widenedguard",
            &[
                ("app.py", "SECRET = 'shhh'\n"),
                ("worker.rb", "SECRET = 'shhh'\n"),
                ("index.php", "<?php echo 'secret';"),
                ("public/app.js", "console.log('fine')"),
            ],
        );
        let mut files = layer(&root, true);
        files.script_extensions =
            volucer_core::ScriptExtensions::from_config(&["py".to_string()], "test")
                .expect("valid");
        let headers = no_headers();

        assert_eq!(
            name_of(&plan(&owned("/app.py", &headers), &files, None, None)),
            "not a file",
            "a Python script must go to the backend, never to the client"
        );
        assert_eq!(
            name_of(&plan(&owned("/APP.PY", &headers), &files, None, None)),
            "not a file",
            "the comparison is case-insensitive, like the router's"
        );
        // The list is the whole list: naming `py` stops `.php` being a script, which is what lets
        // a site say "this tree is Python and nothing else".
        assert_eq!(
            name_of(&plan(&owned("/worker.rb", &headers), &files, None, None)),
            "a file",
            "an extension the site did not name is an ordinary file"
        );
        assert_eq!(
            name_of(&plan(&owned("/index.php", &headers), &files, None, None)),
            "a file",
            "the site replaced the list rather than adding to it"
        );
        assert_eq!(
            name_of(&plan(
                &owned("/public/app.js", &headers),
                &files,
                None,
                None
            )),
            "a file"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_directory_without_a_slash_redirects_rather_than_serving() {
        let root = fixture("dir", &[("docs/index.html", "docs")]);
        let files = layer(&root, true);
        let headers = no_headers();

        match plan(&owned("/docs", &headers), &files, None, None) {
            Plan::Redirect(location) => assert_eq!(location, "//example.test/docs/"),
            other => panic!("expected a redirect, got {}", name_of(&other)),
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_directory_route_goes_to_php_when_directory_indexes_are_off() {
        let root = fixture("noindex", &[("docs/index.html", "docs")]);
        let files = StaticFiles {
            config: StaticConfig {
                enabled: true,
                directory_index: false,
                ..StaticConfig::default()
            },
            document_root: root.clone(),
            server_port: Some(8080),
            script_extensions: volucer_core::ScriptExtensions::default(),
            well_known: false,
            extensions: volucer_core::ExtensionPolicy::default(),
        };
        let headers = no_headers();

        // Without the feature the path is not a file at all, so there is nothing
        // to redirect to and nothing to serve.
        let outcome = plan(&owned("/docs", &headers), &files, None, None);
        assert_eq!(name_of(&outcome), "not a file");
        let outcome = plan(&owned("/docs/", &headers), &files, None, None);
        assert_eq!(name_of(&outcome), "not a file");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_head_request_is_answered_without_a_body() {
        block_on(async {
            let root = fixture("head", &[("app.css", "body { }")]);
            let files = layer(&root, true);
            let headers = no_headers();
            let method = Method::HEAD;

            let response = respond(request(&method, "/app.css", &headers), &files)
                .await
                .expect("static serving is on")
                .expect("a head of a file is not an error");
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers().get(CONTENT_LENGTH).unwrap(),
                "8",
                "a HEAD keeps the length it would have sent"
            );
            assert!(
                response.headers().contains_key(ETAG),
                "a HEAD still describes the resource"
            );
            assert_eq!(
                response.body().size_hint().exact(),
                Some(0),
                "and has no body"
            );

            let _ = fs::remove_dir_all(&root);
        });
    }

    #[test]
    fn a_conditional_request_gets_a_304_without_the_bytes() {
        block_on(async {
            let root = fixture("cond", &[("app.css", "body { }")]);
            let files = layer(&root, true);

            let mut headers = HeaderMap::new();
            let first = respond(request(&Method::GET, "/app.css", &headers), &files)
                .await
                .unwrap()
                .unwrap();
            let tag = first
                .headers()
                .get(ETAG)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();

            headers.insert(IF_NONE_MATCH, tag.parse().unwrap());
            let second = respond(request(&Method::GET, "/app.css", &headers), &files)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(second.status(), StatusCode::NOT_MODIFIED);
            assert_eq!(second.body().size_hint().exact(), Some(0));
            assert!(
                !second.headers().contains_key(CONTENT_LENGTH),
                "a 304 must not claim a length"
            );

            let _ = fs::remove_dir_all(&root);
        });
    }

    #[test]
    fn a_range_request_gets_a_206_with_exactly_those_bytes() {
        block_on(async {
            let root = fixture("range", &[("app.txt", "0123456789")]);
            let files = layer(&root, true);

            let mut headers = HeaderMap::new();
            headers.insert(RANGE, "bytes=2-5".parse().unwrap());
            let response = respond(request(&Method::GET, "/app.txt", &headers), &files)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(
                response.headers().get(CONTENT_RANGE).unwrap(),
                "bytes 2-5/10"
            );
            assert_eq!(response.headers().get(CONTENT_LENGTH).unwrap(), "4");

            let body = response
                .into_body()
                .collect()
                .await
                .expect("the body reads")
                .to_bytes();
            assert_eq!(&body[..], b"2345");

            let _ = fs::remove_dir_all(&root);
        });
    }

    #[test]
    fn a_range_beyond_the_file_is_a_416_that_says_how_long_it_is() {
        block_on(async {
            let root = fixture("unsat", &[("app.txt", "0123456789")]);
            let files = layer(&root, true);

            let mut headers = HeaderMap::new();
            headers.insert(RANGE, "bytes=100-200".parse().unwrap());
            let response = respond(request(&Method::GET, "/app.txt", &headers), &files)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
            assert_eq!(
                response.headers().get(CONTENT_RANGE).unwrap(),
                "bytes */10",
                "a 416 tells the client what would have worked"
            );

            let _ = fs::remove_dir_all(&root);
        });
    }

    #[test]
    fn a_precompressed_variant_is_chosen_only_when_it_exists_and_is_accepted() {
        block_on(async {
            let root = fixture(
                "encoding",
                &[
                    ("app.js", "plain"),
                    ("app.js.gz", "gzipped"),
                    ("app.js.br", "brotli"),
                ],
            );
            let files = StaticFiles {
                config: StaticConfig {
                    enabled: true,
                    precompressed: true,
                    ..StaticConfig::default()
                },
                document_root: root.clone(),
                server_port: Some(8080),
                script_extensions: volucer_core::ScriptExtensions::default(),
                well_known: false,
                extensions: volucer_core::ExtensionPolicy::default(),
            };
            let plain = layer(&root, true);

            async fn pick(
                files: &StaticFiles,
                accept: &str,
            ) -> (String, Option<String>, usize, Option<String>) {
                let mut headers = HeaderMap::new();
                headers.insert(ACCEPT_ENCODING, accept.parse().unwrap());
                let response = respond(request(&Method::GET, "/app.js", &headers), files)
                    .await
                    .expect("static serving is on")
                    .expect("the file exists");
                let encoding = response
                    .headers()
                    .get(CONTENT_ENCODING)
                    .map(|value| value.to_str().unwrap().to_string());
                let content_type = response
                    .headers()
                    .get(CONTENT_TYPE)
                    .map(|value| value.to_str().unwrap().to_string());
                let body = response
                    .into_body()
                    .collect()
                    .await
                    .expect("the body reads")
                    .to_bytes();
                (
                    String::from_utf8_lossy(&body).into_owned(),
                    encoding,
                    body.len(),
                    content_type,
                )
            }

            // Brotli wins when both are on offer, because it is smaller. The content type is the
            // original file's, not `application/brotli` from the `.br` suffix.
            let (body, encoding, _, content_type) = pick(&files, "gzip, br").await;
            assert_eq!(body, "brotli");
            assert_eq!(encoding.as_deref(), Some("br"));
            assert_eq!(
                content_type.as_deref(),
                Some("text/javascript; charset=utf-8")
            );

            let (body, encoding, _, _) = pick(&files, "gzip").await;
            assert_eq!(body, "gzipped");
            assert_eq!(encoding.as_deref(), Some("gzip"));

            // A client that wants none of them gets the original.
            let (body, encoding, _, _) = pick(&files, "identity").await;
            assert_eq!(body, "plain");
            assert_eq!(encoding, None);

            // And with the feature off, always the original.
            let (body, encoding, _, _) = pick(&plain, "gzip, br").await;
            assert_eq!(body, "plain");
            assert_eq!(encoding, None);

            let _ = fs::remove_dir_all(&root);
        });
    }

    #[test]
    fn a_variant_that_is_not_there_falls_back_rather_than_404ing() {
        block_on(async {
            let root = fixture("novariant", &[("app.js", "plain")]);
            let files = StaticFiles {
                config: StaticConfig {
                    enabled: true,
                    precompressed: true,
                    ..StaticConfig::default()
                },
                document_root: root.clone(),
                server_port: Some(8080),
                script_extensions: volucer_core::ScriptExtensions::default(),
                well_known: false,
                extensions: volucer_core::ExtensionPolicy::default(),
            };

            let mut headers = HeaderMap::new();
            headers.insert(ACCEPT_ENCODING, "gzip, br".parse().unwrap());
            let response = respond(request(&Method::GET, "/app.js", &headers), &files)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(!response.headers().contains_key(CONTENT_ENCODING));

            let _ = fs::remove_dir_all(&root);
        });
    }

    #[test]
    fn a_listing_filters_and_sorts_what_the_static_layer_would_serve() {
        let root = fixture(
            "listing-filter",
            &[
                ("a.txt", "a"),
                ("z.txt", "z"),
                ("only.css", "css"),
                ("app.js", "js"),
                ("skip.bin", "bin"),
                ("bad.sql", "sql"),
                ("index.php", "php"),
                (".hidden", "hidden"),
                (".well-known/acme.txt", "acme"),
                ("sub/nested.txt", "nested"),
            ],
        );
        let deny = volucer_core::extensions::Extensions::from_config(&[".sql".to_string()], "deny")
            .expect("valid");
        let skip = volucer_core::extensions::Extensions::from_config(&[".bin".to_string()], "skip")
            .expect("valid");
        let only = volucer_core::extensions::Extensions::from_config(
            &[".txt".to_string(), ".css".to_string()],
            "only",
        )
        .expect("valid");
        let files = StaticFiles {
            config: StaticConfig {
                enabled: true,
                directory_listing: true,
                ..StaticConfig::default()
            },
            document_root: root.clone(),
            server_port: Some(8080),
            script_extensions: volucer_core::ScriptExtensions::default(),
            well_known: false,
            extensions: volucer_core::ExtensionPolicy {
                deny,
                skip,
                only: Some(only),
            },
        };

        let hidden = read_listing(
            ListingRequest {
                directory: root.clone(),
                path: "/".to_string(),
                show_parent: false,
                allow_well_known: false,
            },
            &files,
        );
        let Plan::Listing(listing) = hidden else {
            panic!("expected a listing, got {}", name_of(&hidden));
        };
        let names: Vec<(String, bool)> = listing
            .entries
            .iter()
            .map(|entry| (entry.name.clone(), entry.is_dir))
            .collect();
        assert_eq!(
            names,
            vec![
                ("sub".to_string(), true),
                ("a.txt".to_string(), false),
                ("only.css".to_string(), false),
                ("z.txt".to_string(), false),
            ],
            "directories first, then files the static layer would serve; \
             dotfiles, scripts, denied, skipped and only-excluded files are left out"
        );
        assert!(!listing.show_parent);

        let published = read_listing(
            ListingRequest {
                directory: root.clone(),
                path: "/".to_string(),
                show_parent: false,
                allow_well_known: true,
            },
            &files,
        );
        let Plan::Listing(listing) = published else {
            panic!("expected a listing");
        };
        assert!(
            listing
                .entries
                .iter()
                .any(|entry| entry.name == ".well-known" && entry.is_dir),
            "a leading .well-known is published when well_known is on"
        );

        // A path that is not a directory falls through, not a 403.
        assert_eq!(
            name_of(&read_listing(
                ListingRequest {
                    directory: root.join("does-not-exist"),
                    path: "/does-not-exist/".to_string(),
                    show_parent: false,
                    allow_well_known: false,
                },
                &files,
            )),
            "not a file"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_directory_is_not_a_file_but_an_unreadable_one_is_forbidden() {
        assert_eq!(
            name_of(&listing_error_plan(std::io::ErrorKind::NotFound)),
            "not a file"
        );
        assert_eq!(
            name_of(&listing_error_plan(std::io::ErrorKind::NotADirectory)),
            "not a file"
        );
        assert_eq!(
            name_of(&listing_error_plan(std::io::ErrorKind::PermissionDenied)),
            "forbidden"
        );
    }

    #[test]
    fn render_listing_escapes_names_and_percent_encodes_hrefs() {
        let listing = Listing {
            path: "/docs/ <&>".to_string(),
            show_parent: true,
            format: ListFormat::Html,
            entries: vec![
                ListingEntry {
                    name: "sub".to_string(),
                    is_dir: true,
                    size: 0,
                    modified: Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1024)),
                },
                ListingEntry {
                    name: "a b&<\"'>#.txt".to_string(),
                    is_dir: false,
                    size: 1536,
                    modified: Some(SystemTime::UNIX_EPOCH),
                },
            ],
        };
        let html = render_listing_html(&listing);
        assert!(html.starts_with("<!doctype html>\n"));
        assert!(html.contains("<meta charset=\"utf-8\">"));
        assert!(
            html.contains("<style>\n"),
            "inline style is present: {html}"
        );
        assert!(
            html.contains("<title>Index of /docs/ &lt;&amp;&gt;</title>"),
            "{html}"
        );
        assert!(
            html.contains("<h1>Index of /docs/ &lt;&amp;&gt;</h1>"),
            "{html}"
        );
        assert!(
            html.contains("<tr><td><a href=\"../\">../</a></td><td class=\"size\">\u{2014}</td><td class=\"time\">\u{2014}</td></tr>"),
            "{html}"
        );
        assert!(
            html.contains(
                "<tr><td><a href=\"sub/\">sub/</a></td><td class=\"size\">\u{2014}</td><td class=\"time\">Thu, 01 Jan 1970 00:17:04 GMT</td></tr>"
            ),
            "directory links end in a slash and show no size: {html}"
        );
        let encoded = "a%20b&amp;%3C%22&#39;%3E%23.txt";
        let display = "a b&amp;&lt;&quot;&#39;&gt;#.txt";
        assert!(
            html.contains(&format!(
                "<tr><td><a href=\"{encoded}\">{display}</a></td><td class=\"size\">1.5 KiB</td><td class=\"time\">Thu, 01 Jan 1970 00:00:00 GMT</td></tr>"
            )),
            "href encoded and escaped, name escaped, size and time shown: {html}"
        );

        let mut rootless = listing;
        rootless.show_parent = false;
        let html = render_listing_html(&rootless);
        assert!(!html.contains("href=\"../\""), "no parent link at the root");
    }

    #[test]
    fn render_listing_json_lists_entries_with_exact_fields() {
        let listing = Listing {
            path: "/docs/".to_string(),
            show_parent: true,
            format: ListFormat::Json,
            entries: vec![
                ListingEntry {
                    name: "sub".to_string(),
                    is_dir: true,
                    size: 0,
                    modified: Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(42)),
                },
                ListingEntry {
                    name: "a\"b.txt".to_string(),
                    is_dir: false,
                    size: 1536,
                    modified: None,
                },
            ],
        };
        let json = render_listing_json(&listing);
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(
            parsed,
            serde_json::json!([
                {"name": "sub", "type": "directory", "size": null, "modified": 42},
                {"name": "a\"b.txt", "type": "file", "size": 1536, "modified": null},
            ])
        );
        assert!(!json.contains(".."), "the parent link is HTML-only: {json}");
    }

    #[test]
    fn format_size_is_readable_and_exact_below_a_kib() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1.0 KiB");
        assert_eq!(format_size(1536), "1.5 KiB");
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(format_size(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }
}
