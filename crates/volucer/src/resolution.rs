//! Resolving configuration into the values a listener is actually built from.
//
//! Almost everything here answers one question: given what the file says and where it is,
//! what does this become once it is on disk? A `document_root` is relative to the config
//! directory, a TLS certificate path may be generated on first use, an `[server.error_pages]`
//! table expands to a status-to-file map.
//
//! Two rules make this a module rather than a scattering of helpers. A resolved value must be
//! computed the same way at startup and on every reload, or a root that worked would stop
//! working after the first `SIGHUP`; and a setting that cannot be resolved is reported with
//! the layer that owns it, not by whichever caller noticed first.

use crate::*;

/// The document root in effect: the flag, else the file, else the working
/// directory.
///
/// The order matters and is stated once, here, so `serve` and `check` cannot
/// disagree about which root will be used — `check` reports on the deployment
/// `serve` would actually start.
pub(crate) fn resolve_document_root(flag: Option<&Path>, config: &Config) -> PathBuf {
    flag.map(Path::to_path_buf)
        .or_else(|| config.server.document_root.clone())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Absolutise the document root, because a relative one silently breaks PHP.
///
/// `SCRIPT_FILENAME` is built by joining this root, and `php-cgi` runs in a
/// persistent pool: it `chdir()`s into the directory of the script it executed.
/// A relative root therefore resolves against the *previous* request's
/// directory from the second request onwards, and the answer is `No input file
/// specified` — verified against php-cgi 8.3.31, where the same path succeeds
/// once and fails every time after. An absolute root has no such dependency.
///
/// Best-effort: if the working directory cannot be read there is nothing better
/// to offer than the path as written, and the preflight warning for a root that
/// does not exist already covers the case where something is wrong.
pub(crate) fn absolute_document_root(root: &Path) -> PathBuf {
    if root.is_absolute() {
        return root.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(root))
        .unwrap_or_else(|_| root.to_path_buf())
}

/// Resolve a TLS path against the directory the configuration was read from.
///
/// Deliberately **not** the document-root rule, which is relative to the process's working
/// directory. A certificate beside `volucer.toml` is the common case, and resolving it
/// against wherever the process happened to start is a footgun with a security consequence:
/// the server would start with whatever certificate it found, or fail to start at all, for a
/// reason invisible in the file. An absolute path is used as written.
///
/// `config_dir` is the file's directory — or the working directory when the deployment has no
/// file at all, which [`Source::dir`] resolves once and every caller shares, so a fileless `check`
/// and a fileless `serve` name the same certificate.
pub(crate) fn resolve_tls_path(path: &Path, config_dir: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    // A bare filename such as `volucer.toml` has an empty parent, which means the working
    // directory — the same answer `Path::parent` gives and the one a reader expects. Joining an
    // empty directory is exactly that, so one arm covers both.
    config_dir.join(path)
}

/// A cache directory, absolute.
///
/// Relative to the **config file's** directory, like `certificate` and `key` and deliberately unlike
/// `document_root`. Resolved once here rather than at each use so `check` and `serve` cannot disagree
/// about where the account and certificates live.
pub(crate) fn acme_cache(config_dir: &Path, cache: &Path) -> PathBuf {
    match cache.is_absolute() {
        true => cache.to_path_buf(),
        false => config_dir.join(cache),
    }
}

/// The ACME engine's view of which authority to talk to.
pub(crate) fn acme_authority(
    authority: &volucer_core::config::ResolvedAcmeAuthority,
) -> volucer_acme::Authority {
    match authority {
        volucer_core::config::ResolvedAcmeAuthority::Named(
            volucer_core::config::Authority::Staging,
        ) => volucer_acme::Authority::Staging,
        volucer_core::config::ResolvedAcmeAuthority::Named(
            volucer_core::config::Authority::Production,
        ) => volucer_acme::Authority::Production,
        volucer_core::config::ResolvedAcmeAuthority::Directory(directory) => {
            volucer_acme::Authority::Directory(directory.clone())
        }
    }
}

/// Whether any ACME table in this configuration issues certificates.
///
/// The single question the prefork layout needs before it decides whether a sidecar and a
/// challenge relay exist: a disabled `[server.acme]` stages defaults only and orders nothing, so it
/// must not fork a sidecar for an engine that does not exist.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn acme_issues(config: &Config) -> bool {
    config.server.acme.as_ref().is_some_and(|acme| acme.enabled)
        || config
            .sites
            .values()
            .any(|site| site.acme.as_ref().is_some_and(|acme| acme.issues()))
}

/// Whether any issuing ACME table uses TLS-ALPN-01, and so needs the validation-handshake resolver
/// (and, in prefork, the sidecar challenge relay). A DNS-01-only deployment needs neither: no CA
/// connects to the TLS port to validate it.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn acme_uses_tls_alpn(config: &Config) -> bool {
    let server = config.server.acme.as_ref();
    if let Some(acme) = server {
        if acme.enabled && !acme.challenge.is_dns01() {
            return true;
        }
    }
    config.sites.values().any(|site| {
        site.acme.as_ref().is_some_and(|acme| {
            acme.issues() && !acme.resolved_challenge(&config.server.acme).is_dns01()
        })
    })
}

/// One ACME table: the deployment's, or a site's.
///
/// Collected before any engine is built, because the engines and the resolver that carries their
/// challenge sources are mutually dependent: every engine needs the cell the composed resolver will
/// be installed into, and the composed resolver needs every engine's challenge source. Gathering the
/// scopes first is what breaks that cycle without a lock on any path that matters.
///
/// Resolved once here and shared by `serve`, the prefork sidecar, and each prefork worker, so the
/// cache directory, names, authority and contact of a scope cannot differ between the process that
/// owns the ACME engine and the processes that serve the certificate.
#[derive(Debug, Clone)]
pub(crate) struct AcmeScope {
    /// How this table is named in logs — `server.acme`, or the site name.
    pub(crate) label: String,
    /// The names to issue for, already resolved.
    pub(crate) domains: Vec<String>,
    /// Which authority, resolved from `directory`/`authority` and inheritance.
    pub(crate) authority: volucer_core::config::ResolvedAcmeAuthority,
    /// The cache directory, already absolute.
    pub(crate) cache: PathBuf,
    /// `Some(site)` when this is a site's own table. The site name is what scopes its challenge
    /// source, since a validation handshake carries only an SNI name.
    pub(crate) site: Option<String>,
    /// The contact list this scope registers, already resolved against the deployment's.
    ///
    /// Empty is allowed and reported: a CA with no contact has no way to warn that this account's
    /// renewals are failing, which is the failure this feature is most prone to. What it is *not* is
    /// invisible — it is also what the account file is named after, so two scopes that share it
    /// share an account and two that differ do not.
    pub(crate) contact: Vec<String>,
    /// Whether the deployment's contact list is empty, for the one warning worth emitting.
    pub(crate) contact_missing: bool,
    /// Which challenge this table uses, resolved from `challenge` and inheritance.
    pub(crate) challenge: volucer_core::config::AcmeChallenge,
    /// The DNS-01 hook, resolved from `dns_hook` and inheritance; `None` for TLS-ALPN-01.
    pub(crate) dns_hook: Option<volucer_core::config::DnsHookConfig>,
    /// External account binding credentials, resolved from `eab` and inheritance.
    pub(crate) eab: Option<volucer_core::config::EabConfig>,
}

/// One ACME table's driver: the TLS-ALPN-01 engine, or the DNS-01 engine.
///
/// The two share a cache directory but nothing else: TLS-ALPN-01 is answered on the TLS port and
/// needs a challenge source composed into the resolver; DNS-01 is answered by the operator's hook
/// and installs through the same [`CertificateSink`](volucer_acme::CertificateSink). An enum rather
/// than a trait object because each engine's `run` owns its state and the caller has no reason to
/// reach past what the loops call.
pub(crate) enum AcmeEngine {
    Tls(volucer_acme::Engine),
    Dns(volucer_acme::Dns01Engine),
}

impl AcmeEngine {
    pub(crate) fn domains(&self) -> &[String] {
        match self {
            AcmeEngine::Tls(engine) => engine.domains(),
            AcmeEngine::Dns(engine) => engine.domains(),
        }
    }

    pub(crate) async fn install_cached(&self) -> bool {
        match self {
            AcmeEngine::Tls(engine) => engine.install_cached().await,
            AcmeEngine::Dns(engine) => engine.install_cached(),
        }
    }

    pub(crate) async fn run(self) {
        match self {
            AcmeEngine::Tls(engine) => engine.run().await,
            AcmeEngine::Dns(engine) => engine.run().await,
        }
    }
}

/// Build the engine for one scope, choosing the driver from its resolved challenge.
pub(crate) fn build_acme_engine(
    scope: &AcmeScope,
    config_dir: &Path,
    sink: std::sync::Arc<dyn volucer_acme::CertificateSink>,
) -> std::result::Result<AcmeEngine, String> {
    if scope.challenge.is_dns01() {
        build_dns01_engine(scope, config_dir, sink).map(AcmeEngine::Dns)
    } else {
        volucer_acme::Engine::new(
            scope.domains.clone(),
            acme_authority(&scope.authority),
            scope.cache.clone(),
            scope.contact.clone(),
            sink,
        )
        .map(AcmeEngine::Tls)
        .map_err(|err| format!("{}: {err}", scope.label))
    }
}

/// Build a DNS-01 engine from a resolved scope: parse the hook, decode the EAB key and hand both to
/// the engine. Errors are plain sentences naming the scope, for a startup failure.
pub(crate) fn build_dns01_engine(
    scope: &AcmeScope,
    config_dir: &Path,
    sink: std::sync::Arc<dyn volucer_acme::CertificateSink>,
) -> std::result::Result<volucer_acme::Dns01Engine, String> {
    let hook = scope.dns_hook.as_ref().ok_or_else(|| {
        format!(
            "{} uses challenge = \"dns-01\" but has no dns_hook command",
            scope.label
        )
    })?;
    let hook = volucer_acme::DnsHook::parse(&hook.command, hook.timeout.as_duration())
        .map_err(|err| format!("{}: {err}", scope.label))?;
    let eab = match &scope.eab {
        Some(eab) => {
            let key = eab
                .key_bytes(config_dir)
                .map_err(|reason| format!("{}: {reason}", scope.label))?;
            Some(volucer_acme::ExternalAccount::new(eab.kid.clone(), key))
        }
        None => None,
    };
    volucer_acme::Dns01Engine::new(
        scope.domains.clone(),
        acme_authority(&scope.authority),
        scope.cache.clone(),
        scope.contact.clone(),
        hook,
        eab,
        sink,
    )
    .map_err(|err| format!("{}: {err}", scope.label))
}

/// Every ACME table that issues certificates, in the order engines are built.
///
/// One entry per table rather than one for the deployment with several domain sets, because each
/// table has its **own order and its own account** — and because `rustls-acme` keeps one challenge
/// at a time per state, so one state for two orders would have the second challenge overwrite the
/// first. A table that is turned off, or a site table beside a certificate the site names itself,
/// orders nothing and is skipped: building an engine anyway would start an order nobody asked for,
/// against a per-week rate limit.
pub(crate) fn acme_scopes(config: &Config, config_dir: &Path) -> Vec<AcmeScope> {
    let mut scopes = Vec::new();
    if let Some(acme) = &config.server.acme {
        if acme.enabled {
            let contact_missing = acme.contact.is_empty();
            scopes.push(AcmeScope {
                label: "server.acme".to_string(),
                domains: acme.domains.clone(),
                authority: acme.resolved_authority(),
                cache: acme_cache(config_dir, &acme.cache),
                site: None,
                contact: acme.contact.clone(),
                contact_missing,
                challenge: acme.challenge,
                dns_hook: acme.dns_hook.clone(),
                eab: acme.eab.clone(),
            });
        }
    }
    for (name, site) in &config.sites {
        let Some(site_acme) = &site.acme else {
            continue;
        };
        if !site_acme.issues() {
            continue;
        }
        let challenge = site_acme.resolved_challenge(&config.server.acme);
        let (names, _dropped) = site_acme.resolve_domains(&site.hosts, challenge);
        let contact = site_acme.resolved_contact(&config.server.acme).to_vec();
        scopes.push(AcmeScope {
            label: name.clone(),
            domains: names,
            authority: site_acme.resolved_authority(&config.server.acme),
            cache: acme_cache(config_dir, &site_acme.resolved_cache(&config.server.acme)),
            site: Some(name.clone()),
            contact_missing: contact.is_empty(),
            contact,
            challenge,
            dns_hook: site_acme.resolved_dns_hook(&config.server.acme).cloned(),
            eab: site_acme.resolved_eab(&config.server.acme).cloned(),
        });
    }
    scopes
}

/// Absolute certificate and key for the server's own TLS settings.
///
/// `None` when the pair is stated only partly, which `Config::validate` refuses, or when it is left
/// out entirely so a placeholder is generated — in which case there is no path to resolve and
/// `check` reports the generation rather than a file.
pub(crate) fn resolved_server_tls(config: &Config, config_dir: &Path) -> Option<TlsPaths> {
    let tls = config.server.tls.as_ref()?;
    let certificate = tls.certificate.as_ref()?;
    let key = tls.key.as_ref()?;
    Some(TlsPaths {
        certificate: resolve_tls_path(certificate, config_dir),
        key: resolve_tls_path(key, config_dir),
    })
}

/// Absolute certificate and key for the server's own TLS settings, when they are generated.
///
/// The distinction `check` has to make: a pair that is absent is not a mistake, it is a
/// placeholder — and saying "certificate: (generated)" is the difference between an operator
/// knowing issuance is wired up and wondering where their certificate went.
pub(crate) fn server_tls_is_generated(config: &Config) -> bool {
    config
        .server
        .tls
        .as_ref()
        .is_some_and(|tls| tls.certificate.is_none() && tls.key.is_none())
}

/// Every `(site name, paths)` that states its own certificate, resolved.
pub(crate) fn resolved_site_tls(config: &Config, config_dir: &Path) -> Vec<(String, TlsPaths)> {
    config
        .sites
        .iter()
        .filter_map(|(name, site)| {
            let tls = site.tls.as_ref()?;
            let certificate = tls.certificate.as_ref()?;
            let key = tls.key.as_ref()?;
            Some((
                name.clone(),
                TlsPaths {
                    certificate: resolve_tls_path(certificate, config_dir),
                    key: resolve_tls_path(key, config_dir),
                },
            ))
        })
        .collect()
}

/// Report the `Strict-Transport-Security` policy each site will actually send.
///
/// Printed per site rather than once, because the whole point of the per-site key is that one site
/// can differ — and an operator reading `check` needs to see the header a given name's clients
/// receive. `(none)` for a site is a fact worth printing: it is what a browser will store for that
/// name, and it distinguishes "no policy" from "the deployment's policy, inherited".
pub(crate) fn print_hsts(config: &Config, sites: &Sites) {
    let default = sites.default_site();
    match (&default.hsts, &config.server.hsts) {
        (Some(policy), _) => println!("  hsts:             {policy}"),
        (None, Some(_)) => println!("  hsts:             (disabled)"),
        (None, None) => {}
    }
    // Only sites that state a table of their own, plus any whose resolved policy differs from the
    // deployment's. A site that inherits silently is the ordinary case, and repeating the same
    // header under every name would bury the one that differs.
    for site in sites.named().values() {
        let differs = site.hsts != default.hsts;
        if !differs {
            continue;
        }
        match &site.hsts {
            Some(policy) => println!("    site {}:        {policy}", site.name),
            None => println!(
                "    site {}:        (none: emits no header, though the deployment has one)",
                site.name
            ),
        }
    }
}

/// How long a certificate is valid for, and whether that is a problem.
///
/// The direct mitigation for ACME's failure mode, which is **silence**: issuance that never
/// succeeds is indistinguishable from issuance that is working, so the only symptom a deployment
/// gets is a certificate that expires. Reading the days left and saying so is what turns weeks of
/// quiet failure into one line an operator sees.
///
/// A day count rather than a timestamp because that is the unit the decision is made in: 41 days
/// means "renewals are working", 3 means "something has been failing for a while".
pub(crate) fn certificate_lifetime(path: &Path) -> Option<CertificateLifetime> {
    let pem = std::fs::read(path).ok()?;
    let (_, pem) = x509_parser::pem::parse_x509_pem(&pem).ok()?;
    let certificate = pem.parse_x509().ok()?;
    let validity = certificate.validity();
    let expiry = validity.not_after.timestamp();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Some(CertificateLifetime {
        days_left: (expiry - now).div_euclid(86_400),
        expired: expiry <= now,
    })
}

/// Split one PEM blob into its certificate chain and its private key.
///
/// By PEM *label* rather than by position, and independent of which block comes first. A chain is
/// not a fixed length, and the two orderings are both real: an operator's bundle usually puts the
/// chain first, while `rustls-acme` writes the key first (`key_pair.serialize_pem()` followed by
/// the certificate chain). Splitting at the first key marker therefore dropped the entire
/// certificate half of every certificate the cache stores.
///
/// Blocks are collected whole, so a chain keeps every intermediate and the key keeps its block.
/// A blob with no key yields an empty key half rather than a guess: it cannot be installed either
/// way, and the loader names the reason (`KeyError::Empty`) instead of a parser failing on an
/// intermediate.
pub(crate) fn split_pem_pair(pem: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut cert = Vec::new();
    let mut key = Vec::new();
    let mut cursor = 0;

    while let Some(relative) = find_bytes(&pem[cursor..], b"-----BEGIN ") {
        let begin = cursor + relative;
        let label_start = begin + b"-----BEGIN ".len();
        let Some(label_end) = find_bytes(&pem[label_start..], b"-----").map(|at| label_start + at)
        else {
            break;
        };
        let label = &pem[label_start..label_end];
        let mut end_marker = b"-----END ".to_vec();
        end_marker.extend_from_slice(label);
        end_marker.extend_from_slice(b"-----");
        let block_end = match find_bytes(&pem[label_end..], &end_marker) {
            Some(at) => {
                let mut after = label_end + at + end_marker.len();
                if pem.get(after) == Some(&b'\r') {
                    after += 1;
                }
                if pem.get(after) == Some(&b'\n') {
                    after += 1;
                }
                after
            }
            // A truncated block is handed to the loader whole rather than silently dropped; the
            // error then names the half that is malformed instead of the half being empty.
            None => pem.len(),
        };
        let block = &pem[begin..block_end];
        match label {
            b"CERTIFICATE" => cert.extend_from_slice(block),
            b"PRIVATE KEY" | b"RSA PRIVATE KEY" | b"EC PRIVATE KEY" | b"ENCRYPTED PRIVATE KEY" => {
                key.extend_from_slice(block)
            }
            _ => {}
        }
        cursor = block_end.max(begin + 1);
        if cursor >= pem.len() {
            break;
        }
    }

    // No PEM block at all: the whole input is the chain, and the key half is empty so the loader
    // reports a missing key rather than the input being silently truncated.
    if cert.is_empty() && key.is_empty() {
        return (pem.to_vec(), Vec::new());
    }
    (cert, key)
}

/// The offset of `needle` in `haystack`, or `None`.
///
/// `windows` rather than a dependency: this runs once per issuance, on a few kilobytes.
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Run the configured listeners until interrupted.
///
/// Both front-ends share one dispatcher, so a request gets the same backend
/// whichever protocol carried it. The FastCGI listener runs on this thread; the
/// HTTP listener needs a `tokio` runtime, so it runs on one of its own. That is
/// the async boundary made concrete: the runtime exists for the HTTP front-end,
/// and nothing else in the program depends on it.
/// The endpoint a listener answers on, for its startup line.
///
/// A listener at `unix:/run/volucer.sock` has no address to report, so it reports the path — which is
/// what an operator matches against their `nginx` `upstream` block. Printing a `SocketAddr` there
/// would mean printing a port that does not exist.
pub(crate) fn endpoint(running: &RunningHttp) -> String {
    match running.local_addr() {
        Some(address) => address.to_string(),
        None => running.configured_address().to_string(),
    }
}

/// [`expand_error_pages`]'s result as a status list a person can read.
///
/// A class expands to a hundred codes, so the report collapses contiguous runs: `500-599` rather
/// than a hundred comma-separated numbers, and `404, 410, 500-599` for a table that names one code
/// inside a class. This is presentation only — the lookup the request path uses is per status.
pub(crate) fn status_ranges(statuses: &[u16]) -> String {
    let mut sorted = statuses.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let mut ranges: Vec<(u16, u16)> = Vec::new();
    for status in sorted {
        match ranges.last_mut() {
            Some((_, end)) if *end + 1 == status => *end = status,
            _ => ranges.push((status, status)),
        }
    }

    ranges
        .into_iter()
        .map(|(start, end)| {
            if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Resolve every site's error pages into the map a listener serves from.
///
/// A free function used by `serve` and by the reload, so the first generation and every reload
/// resolve the paths the same way — a reload that resolved against the process's working directory
/// instead of the file's would make a page work at startup and 404 after the first `SIGHUP`, which
/// is the class of difference this codebase keeps removing.
///
/// **Expanded per site, and expanded here rather than at request time.** A table may name an exact
/// code, a class (`4xx`), or `default`, and resolving them at startup turns the request path into
/// one `BTreeMap` lookup with no wildcard arithmetic — the same trade `Routing` and `StaticFiles`
/// make, for the same reason. The expansion walks 400–599, which is two hundred entries per site
/// at worst and only when a wildcard was written at all.
///
/// **Merged per key before it expands**, so a server `"404"` still wins over a site that only
/// broadened with `"4xx"` — the more specific answer is the one an operator writing two files
/// predicts.
///
/// A page whose file is missing is **not** a startup failure: the feature is a nicer body for an
/// error, and refusing to serve because a `404` page is absent would be a deployment that cannot
/// start for a cosmetic reason. `check` reports it instead, and the renderer falls back to the
/// plain-text page it always sent.
pub(crate) fn resolve_error_pages(
    sites: &volucer_core::sites::Sites,
    config_dir: &Path,
) -> std::collections::BTreeMap<String, std::collections::BTreeMap<u16, PathBuf>> {
    let mut resolved = std::collections::BTreeMap::new();
    // The default site first, so the map's shape is the same whether or not `[sites]` exists.
    for site in std::iter::once(sites.default_site()).chain(sites.named().values()) {
        resolved.insert(
            site.name.clone(),
            expand_error_pages(&site.error_pages, config_dir),
        );
    }
    resolved
}

/// One site's table, with each key expanded to the statuses it answers.
pub(crate) fn expand_error_pages(
    pages: &volucer_core::config::ErrorPages,
    config_dir: &Path,
) -> std::collections::BTreeMap<u16, PathBuf> {
    pages.expanded(config_dir)
}

/// Resolve `[server.sendfile]` into the allow-list a front end consults.
///
/// A free function beside [`resolve_error_pages`] and for the same reason: `serve` and every reload
/// must resolve the roots the same way, or a root that worked at startup would stop working after
/// the first `SIGHUP`.
///
/// **A root that does not resolve is a hard error here**, unlike a missing error page. An error page
/// is cosmetic — the status is the answer and the body is decoration — while a root that silently
/// does not resolve is the feature off, and the 403 an operator would then see blames the
/// application rather than the configuration.
pub(crate) fn resolve_sendfile(
    config: &Config,
    config_dir: &Path,
) -> std::result::Result<Option<volucer_core::SendfilePolicy>, String> {
    volucer_core::SendfilePolicy::new(config.server.sendfile.as_ref(), config_dir)
}

/// One site's watcher, resolved: the tree to poll and the backends to roll.
pub(crate) struct ReloadPlan {
    /// The site this plan belongs to, for a log line.
    pub site: String,
    /// The tree to watch.
    pub plan: volucer_reload::Plan,
    /// How often to walk it.
    pub interval: std::time::Duration,
    /// What a change makes the process do.
    pub on_change: volucer_core::config::OnChange,
    /// The selector a `"roll"` sweeps, or `None` for everything.
    ///
    /// Resolved here rather than in the core crate because it needs the deployment's backend names,
    /// which only this layer has — and because `RespawnSelector::parse` is the one place that
    /// reports an unknown name with the list of the real ones.
    pub selector: Option<volucer_server::RespawnSelector>,
    /// The backends it will reach, for `check` and the startup banner.
    pub backends: Vec<String>,
}

impl std::fmt::Debug for ReloadPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReloadPlan")
            .field("site", &self.site)
            .field("dirs", &self.plan.dirs)
            .field("interval", &self.interval)
            .field("on_change", &self.on_change.as_str())
            .field("backends", &self.backends)
            .finish_non_exhaustive()
    }
}

/// Resolve every `[reload]` table into the plans that start watchers.
///
/// `dirs` are resolved against the configuration file's directory, the rule `[server.tls]
/// certificate`, `[server.acme] cache`, `[server.access_log] path` and `[server.sendfile] roots`
/// all follow — so a watcher looks where the rest of the file does rather than where the process
/// happened to be started.
///
/// A directory that does not exist is **warned about and kept**, not refused: a developer who has
/// not created `views/` yet must still be able to start the server, and the warning plus
/// `volucer check` is what makes the typo visible. The walk skips a missing directory anyway, so
/// the only cost of keeping it is one failed `read_dir` per tick until it appears — and then the
/// watcher starts working without a restart.
pub(crate) fn resolve_reloads(
    sites: &Sites,
    config_dir: &Path,
    known_backends: &[&str],
) -> std::result::Result<Vec<ReloadPlan>, String> {
    let mut plans = Vec::new();
    for site in sites.every() {
        let Some(reload) = &site.reload else {
            continue;
        };

        let dirs: Vec<PathBuf> = reload
            .dirs
            .iter()
            .map(|dir| {
                let resolved = if dir.is_absolute() {
                    dir.clone()
                } else {
                    config_dir.join(dir)
                };
                if !resolved.is_dir() {
                    tracing::warn!(
                        site = %site.name,
                        dir = %resolved.display(),
                        "a [reload] directory does not exist yet; it will be watched once it appears"
                    );
                }
                resolved
            })
            .collect();

        // `backends` replaces the derived set rather than extending it, following the rule
        // `[sites.x.routes]` already uses: narrowing is the whole point of the key, so adding to
        // the derived set instead would make it impossible.
        let (selector, backends) = match &reload.backends {
            Some(written) => {
                let selector = volucer_server::RespawnSelector::parse(
                    written.iter().map(String::as_str),
                    known_backends,
                )
                .map_err(|reason| format!("sites.{}.reload.backends: {reason}", site.name))?;
                let names = selector
                    .targets()
                    .iter()
                    .map(|target| match target {
                        volucer_server::RespawnTarget::All => "<all>".to_string(),
                        volucer_server::RespawnTarget::Backend(name) => name.clone(),
                        volucer_server::RespawnTarget::Slot { backend, .. } => {
                            format!("{backend}.*")
                        }
                    })
                    .collect::<Vec<_>>();
                (Some(selector), names)
            }
            // Derived: the backends this site's own routes and `default_backend` name, which is
            // exactly the set whose code a change in this site's tree would invalidate.
            None => {
                let names = sites.reachable_backends(site);
                if names.is_empty() {
                    (None, vec!["<all>".to_string()])
                } else {
                    let selector = volucer_server::RespawnSelector::parse(
                        names.iter().map(String::as_str),
                        known_backends,
                    )
                    .map_err(|reason| format!("sites.{}.reload.backends: {reason}", site.name))?;
                    (Some(selector), names)
                }
            }
        };

        plans.push(ReloadPlan {
            site: site.name.clone(),
            plan: volucer_reload::Plan {
                dirs,
                patterns: reload.patterns.clone(),
                recursive: reload.recursive,
                ignore: reload.ignore.clone(),
            },
            interval: reload.interval,
            on_change: reload.on_change,
            selector,
            backends,
        });
    }
    Ok(plans)
}

/// Print the TLS counters, when the listener had TLS at all.
///
/// Printed rather than traced for the same reason the request counts are: a failed handshake is
/// invisible from the client's side — the client sees a handshake error and never reaches this
/// log — so the number is the only signal that a port is refusing everyone.
pub(crate) fn report_tls(stats: &volucer_http::HttpStats) {
    let (handshakes, failures, plaintext) = stats.tls_snapshot();
    if handshakes == 0 && failures == 0 && plaintext == 0 {
        return;
    }
    println!("tls: {handshakes} handshake(s), {failures} failed");
    if plaintext > 0 {
        println!("tls: {plaintext} cleartext connection(s) accepted on the TLS port");
    }
}

/// Print the WebSocket counters, when the listener served any.
///
/// Silent on a deployment that never switched a connection, and never silent otherwise — which is the
/// difference between this and a line printed unconditionally. The two numbers that matter are ones
/// the client cannot report: a socket still open when the process stops is a client that believes it
/// is connected, and a failed upgrade is a switch that was promised and never completed, so its own
/// debug line is the only trace and this is the only total.
pub(crate) fn report_websockets(stats: &volucer_http::HttpStats) {
    let counters = stats.websocket_snapshot();
    if counters.open == 0 && counters.upgrades == 0 && counters.upgrade_failures == 0 {
        return;
    }
    println!(
        "websocket: {} upgrade(s), {} open at stop, {} failed after the switch",
        counters.upgrades, counters.open, counters.upgrade_failures
    );
}

/// The one line of slot-contention report, as a string.
///
/// Its own function because it is a format, not a side effect: the numbers are what a
/// measurement is read from, so the text they land in is worth a test that does not need
/// a server, a signal or a terminal.
pub(crate) fn contention_line(contention: &Contention) -> String {
    // The wait figures are optional because the pool does not measure them unless configured
    // to. Saying "not measured" is the honest rendering of that: printing `0 us` would report an
    // uninstrumented pool as an uncontended one, which is the one reading an operator would draw
    // the wrong conclusion from.
    let (Some(mean), Some(p50), Some(p99), Some(busiest), Some(busiest_us)) = (
        contention.mean_us,
        contention.p50_us,
        contention.p99_us,
        contention.busiest,
        contention.busiest_us,
    ) else {
        return format!(
            "slots: {} worker(s), {} request(s), wait not measured \
             (`measure_wait = true` on the backend to report it)",
            contention.workers, contention.served,
        );
    };
    format!(
        "slots: {} worker(s), {} request(s), wait mean {} us, wait p50 {} us, wait p99 {} us, \
         busiest slot {} at {} us",
        contention.workers, contention.served, mean, p50, p99, busiest, busiest_us,
    )
}
