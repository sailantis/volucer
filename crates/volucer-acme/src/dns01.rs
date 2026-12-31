//! The DNS-01 order driver: a second ACME flow beside the TLS-ALPN-01 engine.
//!
//! `rustls-acme` speaks TLS-ALPN-01 and HTTP-01 only, so wildcard certificates, external account
//! binding (EAB) and any CA that requires DNS-01 need an order driven here. `instant-acme` provides
//! the RFC 8555 client (account, order, challenge, finalize); this module adds what a deployment
//! needs around it: the operator's hook command for publishing and removing TXT records, a cache
//! layout of its own so it never collides with `rustls-acme`'s `DirCache`, and a renewal loop
//! matching the TLS-ALPN-01 engine's (renew two-thirds through the certificate's lifetime).
//!
//! # Hook contract
//!
//! The hook is invoked once for `create` and once for `delete` per authorization, with no shell
//! (the command is split by `volucer_core::program::split_command`):
//!
//! - `VOLUCER_ACME_ACTION`: `create` or `delete`
//! - `VOLUCER_ACME_DOMAIN`: the identifier without `*.` (the zone the TXT record belongs to)
//! - `VOLUCER_ACME_TXT_NAME`: `_acme-challenge.<domain>`
//! - `VOLUCER_ACME_TXT_VALUE`: `base64url(SHA-256(key authorization))`
//!
//! `create` must exit 0 only once the record is visible (propagation is the hook's job). `delete`
//! is idempotent and is always invoked after validation, including when validation failed.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::prelude::{Engine, BASE64_URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

use super::{secure_cache_dir, AcmeError, Authority, CertificateSink};

/// The timeout for polling an authorization/order step.
const POLL_TIMEOUT: Duration = Duration::from_secs(120);
/// How long to wait before retrying a failed order, and its ceiling.
const INITIAL_RETRY: Duration = Duration::from_secs(5);
const MAX_RETRY: Duration = Duration::from_secs(3600);

/// The parsed hook command and how long one invocation may run.
#[derive(Debug, Clone)]
pub struct DnsHook {
    program: String,
    args: Vec<String>,
    timeout: Duration,
}

impl DnsHook {
    /// Split `command` with the same tokenizer every other `command` key uses.
    pub fn parse(command: &str, timeout: Duration) -> Result<Self, AcmeError> {
        if timeout.is_zero() {
            return Err(AcmeError::Config(
                "the DNS-01 hook timeout is 0".to_string(),
            ));
        }
        let (program, args) = volucer_core::program::split_command(command)
            .map_err(|reason| AcmeError::Config(format!("the DNS-01 hook command: {reason}")))?;
        if program.is_empty() {
            return Err(AcmeError::Config(
                "the DNS-01 hook command is empty".to_string(),
            ));
        }
        Ok(DnsHook {
            program,
            args,
            timeout,
        })
    }

    /// How long one hook invocation may run.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

/// External account binding credentials, with the HMAC key redacted from `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct ExternalAccount {
    kid: String,
    hmac_key: Vec<u8>,
}

impl ExternalAccount {
    pub fn new(kid: impl Into<String>, hmac_key: Vec<u8>) -> Self {
        ExternalAccount {
            kid: kid.into(),
            hmac_key,
        }
    }

    pub fn kid(&self) -> &str {
        &self.kid
    }
}

impl std::fmt::Debug for ExternalAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalAccount")
            .field("kid", &self.kid)
            .field("hmac_key", &"<redacted>")
            .finish()
    }
}

/// A DNS-01 ACME engine for one set of names: the account, the orders, the renewal loop.
pub struct Dns01Engine {
    domains: Vec<String>,
    authority: Authority,
    cache_dir: PathBuf,
    contact: Vec<String>,
    hook: DnsHook,
    eab: Option<ExternalAccount>,
    sink: Arc<dyn CertificateSink>,
}

impl std::fmt::Debug for Dns01Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dns01Engine")
            .field("domains", &self.domains)
            .field("authority", &self.authority)
            .field("cache_dir", &self.cache_dir)
            .field("eab", &self.eab)
            .finish_non_exhaustive()
    }
}

impl Dns01Engine {
    /// Build an engine around a cache directory, a set of names, a hook and a sink.
    pub fn new(
        domains: Vec<String>,
        authority: Authority,
        cache_dir: impl Into<PathBuf>,
        contact: Vec<String>,
        hook: DnsHook,
        eab: Option<ExternalAccount>,
        sink: Arc<dyn CertificateSink>,
    ) -> Result<Self, AcmeError> {
        if domains.is_empty() {
            return Err(AcmeError::NoDomains);
        }
        let cache_dir = cache_dir.into();
        secure_cache_dir(&cache_dir)?;
        Ok(Dns01Engine {
            domains,
            authority,
            cache_dir,
            contact,
            hook,
            eab,
            sink,
        })
    }

    pub fn domains(&self) -> &[String] {
        &self.domains
    }

    pub fn authority(&self) -> &Authority {
        &self.authority
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    fn account_path(&self) -> PathBuf {
        self.cache_dir.join(dns01_account_file_name(
            &self.contact,
            self.authority.directory(),
            self.eab.as_ref().map(ExternalAccount::kid),
        ))
    }

    fn cert_path(&self) -> PathBuf {
        dns01_cert_path(&self.cache_dir, &self.domains, self.authority.directory())
    }

    /// Install the cached certificate, when there is one, and say whether it was installed.
    pub fn install_cached(&self) -> bool {
        let Some(pem) = self.read_cached() else {
            return false;
        };
        match self.sink.install(&pem, &self.domains) {
            Ok(()) => {
                tracing::info!(
                    domains = ?self.domains,
                    "the cached DNS-01 certificate is installed; the next handshake serves it"
                );
                true
            }
            Err(err) => {
                tracing::error!(
                    %err,
                    "the cached DNS-01 certificate could not be installed; the configured one keeps serving"
                );
                false
            }
        }
    }

    fn read_cached(&self) -> Option<Vec<u8>> {
        match std::fs::read(self.cert_path()) {
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                tracing::error!(%err, "the DNS-01 certificate cache could not be read; treating it as empty");
                None
            }
        }
    }

    /// Drive the engine for ever: install the cache, wait until two-thirds through its lifetime,
    /// then order a new certificate; retry a failed order with backoff.
    pub async fn run(self) {
        let mut installed: Option<Vec<u8>> = None;
        let mut backoff = INITIAL_RETRY;
        loop {
            if let Some(cached) = self.read_cached() {
                let mut install_failed = false;
                if installed.as_deref() != Some(cached.as_slice()) {
                    match self.sink.install(&cached, &self.domains) {
                        Ok(()) => {
                            tracing::info!(
                                domains = ?self.domains,
                                "the cached DNS-01 certificate is installed; the next handshake serves it"
                            );
                            installed = Some(cached.clone());
                            backoff = INITIAL_RETRY;
                        }
                        Err(err) => {
                            tracing::error!(%err, "the cached DNS-01 certificate could not be installed");
                            install_failed = true;
                        }
                    }
                }
                if install_failed {
                    // Retry installation with backoff instead of sleeping until the certificate's
                    // renewal point while the placeholder keeps serving.
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_RETRY);
                    continue;
                }
                if let Some(renew_at) = renewal_time(&cached) {
                    let now = SystemTime::now();
                    if now < renew_at {
                        let wait = renew_at.duration_since(now).unwrap_or_default();
                        tracing::info!(
                            domains = ?self.domains,
                            renew_in_secs = wait.as_secs(),
                            "the DNS-01 certificate is valid; waiting until its renewal point"
                        );
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                }
            }
            match self.issue().await {
                Ok(bundle) => {
                    tracing::info!(
                        domains = ?self.domains,
                        "a new DNS-01 certificate was issued and installed"
                    );
                    installed = Some(bundle);
                    backoff = INITIAL_RETRY;
                }
                Err(err) => {
                    tracing::error!(
                        %err,
                        domains = ?self.domains,
                        "the DNS-01 order failed; it will be retried"
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_RETRY);
                }
            }
        }
    }

    /// Run one complete order and return the combined certificate-and-key PEM that was installed.
    pub async fn issue(&self) -> Result<Vec<u8>, AcmeError> {
        let account = self.account().await?;
        let identifiers: Vec<instant_acme::Identifier> = self
            .domains
            .iter()
            .map(|domain| instant_acme::Identifier::Dns(domain.clone()))
            .collect();
        let mut order = account
            .new_order(&instant_acme::NewOrder::new(&identifiers))
            .await
            .map_err(acme_error)?;

        let mut published: Vec<PublishedRecord> = Vec::new();
        let outcome = self.complete_order(&mut order, &mut published).await;
        // **Always remove the records, including after a failed validation.** A record left behind
        // makes the next order's validation ambiguous and accumulates zone entries.
        let cleanup = self.delete_records(&published).await;
        match (outcome, cleanup) {
            (Ok(bundle), Ok(())) => Ok(bundle),
            (Err(err), _) => Err(err),
            (Ok(_), Err(err)) => Err(err),
        }
    }

    async fn account(&self) -> Result<instant_acme::Account, AcmeError> {
        let credentials_path = self.account_path();
        match std::fs::read(&credentials_path) {
            Ok(bytes) => return self.restore_account(&credentials_path, bytes).await,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(AcmeError::Order(format!(
                    "the ACME account cache {} could not be read: {err}",
                    credentials_path.display()
                )))
            }
        }
        // Two engines in one process sharing a cache directory must not both create an account.
        static ACCOUNT_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
            std::sync::OnceLock::new();
        let _guard = ACCOUNT_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        match std::fs::read(&credentials_path) {
            Ok(bytes) => return self.restore_account(&credentials_path, bytes).await,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(AcmeError::Order(format!(
                    "the ACME account cache {} could not be read: {err}",
                    credentials_path.display()
                )))
            }
        }
        let contacts: Vec<&str> = self.contact.iter().map(String::as_str).collect();
        let external = self
            .eab
            .as_ref()
            .map(|eab| instant_acme::ExternalAccountKey::new(eab.kid.clone(), &eab.hmac_key));
        let new_account = instant_acme::NewAccount {
            contact: &contacts,
            terms_of_service_agreed: true,
            only_return_existing: false,
        };
        let (account, credentials) = instant_acme::Account::builder_with_http(http_client()?)
            .create(
                &new_account,
                self.authority.directory().to_string(),
                external.as_ref(),
            )
            .await
            .map_err(acme_error)?;
        let json = serde_json::to_vec(&credentials).map_err(|err| {
            AcmeError::Order(format!(
                "the ACME account credentials could not be encoded: {err}"
            ))
        })?;
        std::fs::write(&credentials_path, json).map_err(|err| {
            AcmeError::Order(format!(
                "the ACME account could not be cached at {}: {err}",
                credentials_path.display()
            ))
        })?;
        secure_cache_dir(&self.cache_dir)?;
        Ok(account)
    }

    async fn restore_account(
        &self,
        credentials_path: &Path,
        bytes: Vec<u8>,
    ) -> Result<instant_acme::Account, AcmeError> {
        let credentials: instant_acme::AccountCredentials = serde_json::from_slice(&bytes)
            .map_err(|err| {
                AcmeError::Order(format!(
                    "the cached ACME account {} is not readable: {err}",
                    credentials_path.display()
                ))
            })?;
        instant_acme::Account::builder_with_http(http_client()?)
            .from_credentials(credentials)
            .await
            .map_err(|err| {
                AcmeError::Order(format!(
                    "the cached ACME account could not be restored: {err}"
                ))
            })
    }

    async fn complete_order(
        &self,
        order: &mut instant_acme::Order,
        published: &mut Vec<PublishedRecord>,
    ) -> Result<Vec<u8>, AcmeError> {
        if order.state().status == instant_acme::OrderStatus::Pending {
            let mut authorizations = order.authorizations();
            while let Some(authz) = authorizations.next().await {
                let mut authz = authz.map_err(acme_error)?;
                if authz.status == instant_acme::AuthorizationStatus::Valid {
                    continue;
                }
                let raw_domain = match authz.identifier().identifier {
                    instant_acme::Identifier::Dns(name) => name.clone(),
                    other => {
                        return Err(AcmeError::Order(format!(
                            "the CA asked for a non-DNS identifier {other:?}, which DNS-01 cannot validate"
                        )))
                    }
                };
                let domain = base_domain(&raw_domain).to_string();
                let Some(mut challenge) = authz.challenge(instant_acme::ChallengeType::Dns01)
                else {
                    return Err(AcmeError::Order(format!(
                        "the CA offered no dns-01 challenge for {domain}"
                    )));
                };
                let txt_name = txt_record_name(&domain);
                let txt_value = txt_record_value(challenge.key_authorization().as_str());
                // Pushed before the create runs, so a create that fails after partially publishing
                // still gets a delete attempt; the contract makes delete idempotent.
                published.push(PublishedRecord {
                    domain: domain.clone(),
                    txt_name: txt_name.clone(),
                    txt_value: txt_value.clone(),
                });
                run_hook_command(&self.hook, "create", &domain, &txt_name, &txt_value).await?;
                challenge.set_ready().await.map_err(acme_error)?;
            }
        }

        let retry = instant_acme::RetryPolicy::new()
            .initial_delay(Duration::from_millis(200))
            .timeout(POLL_TIMEOUT);
        if order.state().status != instant_acme::OrderStatus::Valid {
            let status = order.poll_ready(&retry).await.map_err(acme_error)?;
            if status != instant_acme::OrderStatus::Ready
                && status != instant_acme::OrderStatus::Valid
            {
                let problem = order
                    .state()
                    .error
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "the order did not become ready".to_string());
                return Err(AcmeError::Order(format!(
                    "the CA did not accept the DNS-01 validation: {problem}"
                )));
            }
        }

        let params = rcgen::CertificateParams::new(self.domains.clone()).map_err(|err| {
            AcmeError::Order(format!(
                "the certificate request names could not be encoded: {err}"
            ))
        })?;
        let key = rcgen::KeyPair::generate().map_err(|err| {
            AcmeError::Order(format!("a certificate key could not be generated: {err}"))
        })?;
        let csr = params.serialize_request(&key).map_err(|err| {
            AcmeError::Order(format!(
                "the certificate request could not be signed: {err}"
            ))
        })?;
        order
            .finalize_csr(csr.der().as_ref())
            .await
            .map_err(acme_error)?;
        let certificate_pem = order.poll_certificate(&retry).await.map_err(acme_error)?;
        let key_pem = key.serialize_pem();
        let mut bundle = certificate_pem.into_bytes();
        if !bundle.ends_with(b"\n") {
            bundle.push(b'\n');
        }
        bundle.extend_from_slice(key_pem.as_bytes());
        if !bundle.ends_with(b"\n") {
            bundle.push(b'\n');
        }
        std::fs::write(self.cert_path(), &bundle).map_err(|err| {
            AcmeError::Order(format!(
                "the issued certificate could not be cached at {}: {err}",
                self.cert_path().display()
            ))
        })?;
        // Tighten the freshly written private key file to 0600 on Unix, matching the account and
        // every cache entry existing at startup; the directory is already 0700.
        secure_cache_dir(&self.cache_dir)?;
        self.sink.install(&bundle, &self.domains).map_err(|err| {
            AcmeError::Order(format!(
                "the issued certificate could not be installed: {err}"
            ))
        })?;
        Ok(bundle)
    }

    async fn delete_records(&self, published: &[PublishedRecord]) -> Result<(), AcmeError> {
        let mut first_error: Option<AcmeError> = None;
        for record in published.iter().rev() {
            if let Err(err) = run_hook_command(
                &self.hook,
                "delete",
                &record.domain,
                &record.txt_name,
                &record.txt_value,
            )
            .await
            {
                tracing::error!(
                    domain = %record.domain,
                    %err,
                    "the DNS-01 delete hook failed"
                );
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

struct PublishedRecord {
    domain: String,
    txt_name: String,
    txt_value: String,
}

/// The identifier without a `*.` wildcard prefix.
fn base_domain(domain: &str) -> &str {
    domain.strip_prefix("*.").unwrap_or(domain)
}

/// The TXT record name for an identifier (wildcard or not).
fn txt_record_name(domain: &str) -> String {
    format!("_acme-challenge.{}", base_domain(domain))
}

/// `base64url(SHA-256(key_authorization))`, the DNS-01 TXT value.
fn txt_record_value(key_authorization: &str) -> String {
    let digest = Sha256::digest(key_authorization.as_bytes());
    BASE64_URL_SAFE_NO_PAD.encode(digest)
}

/// Run one hook invocation with the documented environment.
async fn run_hook_command(
    hook: &DnsHook,
    action: &str,
    domain: &str,
    txt_name: &str,
    txt_value: &str,
) -> Result<(), AcmeError> {
    let mut command = tokio::process::Command::new(&hook.program);
    command
        .args(&hook.args)
        .env("VOLUCER_ACME_ACTION", action)
        .env("VOLUCER_ACME_DOMAIN", domain)
        .env("VOLUCER_ACME_TXT_NAME", txt_name)
        .env("VOLUCER_ACME_TXT_VALUE", txt_value)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = match tokio::time::timeout(hook.timeout, command.output()).await {
        Ok(result) => result.map_err(|err| {
            AcmeError::Order(format!(
                "the DNS-01 hook ({action} for {domain}) could not be started: {err}"
            ))
        })?,
        Err(_elapsed) => {
            tracing::error!(
                action,
                domain,
                timeout_ms = hook.timeout.as_millis(),
                "the DNS-01 hook timed out and was killed"
            );
            return Err(AcmeError::Order(format!(
                "the DNS-01 hook ({action} for {domain}) did not finish within {:?}",
                hook.timeout
            )));
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        tracing::error!(
            action,
            domain,
            status = %output.status,
            stderr = %stderr.trim(),
            stdout = %stdout.trim(),
            "the DNS-01 hook failed"
        );
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        return Err(AcmeError::Order(format!(
            "the DNS-01 hook ({action} for {domain}) failed with {}{}",
            output.status,
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        )));
    }
    tracing::debug!(action, domain, "the DNS-01 hook succeeded");
    Ok(())
}

fn acme_error(err: instant_acme::Error) -> AcmeError {
    AcmeError::Order(err.to_string())
}

/// The ACME HTTP client: HTTPS verified with the platform roots, plain HTTP only for loopback
/// directories (a local test CA such as Pebble or a mock server).
fn http_client() -> Result<Box<dyn instant_acme::HttpClient>, AcmeError> {
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_provider_and_platform_verifier(rustls::crypto::aws_lc_rs::default_provider())
        .map_err(|err| AcmeError::Order(format!("the ACME HTTP client could not be built: {err}")))?
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .build();
    let client: hyper_util::client::legacy::Client<_, instant_acme::BodyWrapper<bytes::Bytes>> =
        hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
            .build(connector);
    Ok(Box::new(client))
}

/// The file name of a cached DNS-01 account: `dns01-account-<hash>.json`.
fn dns01_account_file_name(
    contact: &[String],
    directory_url: &str,
    eab_kid: Option<&str>,
) -> String {
    let mut parts: Vec<&[u8]> = contact.iter().map(String::as_bytes).collect();
    if let Some(kid) = eab_kid {
        parts.push(b"\x1f");
        parts.push(kid.as_bytes());
    }
    format!("dns01-account-{}.json", keyed_hash(&parts, directory_url))
}

/// The file name of a cached DNS-01 certificate: `dns01-cert-<hash>.pem`.
fn dns01_cert_file_name(domains: &[String], directory_url: &str) -> String {
    let parts: Vec<&[u8]> = domains.iter().map(String::as_bytes).collect();
    format!("dns01-cert-{}.pem", keyed_hash(&parts, directory_url))
}

/// The cached certificate's path for a set of names and a directory URL.
pub fn dns01_cert_path(cache_dir: &Path, domains: &[String], directory_url: &str) -> PathBuf {
    cache_dir.join(dns01_cert_file_name(domains, directory_url))
}

/// Read the cached DNS-01 certificate bundle for a table.
///
/// The counterpart of [`super::load_cached_pem`] for DNS-01 scopes, so a prefork worker can
/// install a certificate the sidecar's `Dns01Engine` wrote without owning the engine.
pub async fn load_cached_dns01_pem(
    cache_dir: &Path,
    domains: &[String],
    authority: &Authority,
) -> Result<Option<Vec<u8>>, std::io::Error> {
    let path = dns01_cert_path(cache_dir, domains, authority.directory());
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn keyed_hash(parts: &[&[u8]], directory_url: &str) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
        hasher.update([0u8]);
    }
    hasher.update(directory_url.as_bytes());
    BASE64_URL_SAFE_NO_PAD.encode(hasher.finalize())
}

/// The moment two-thirds through a certificate's lifetime, matching `rustls-acme`'s renewal point.
fn renewal_time(bundle: &[u8]) -> Option<SystemTime> {
    let der = first_certificate_der(bundle)?;
    let (_, certificate) = x509_parser::parse_x509_certificate(&der).ok()?;
    let validity = certificate.validity();
    let not_before = unix_time(validity.not_before.timestamp())?;
    let not_after = unix_time(validity.not_after.timestamp())?;
    let lifetime = not_after.duration_since(not_before).unwrap_or_default();
    not_after.checked_sub(lifetime / 3).or(Some(not_before))
}

fn unix_time(seconds: i64) -> Option<SystemTime> {
    if seconds < 0 {
        return None;
    }
    UNIX_EPOCH.checked_add(Duration::from_secs(seconds as u64))
}

/// Decode the first `CERTIFICATE` PEM block to DER.
fn first_certificate_der(pem: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(pem).ok()?;
    let begin = "-----BEGIN CERTIFICATE-----";
    let end = "-----END CERTIFICATE-----";
    let start = text.find(begin)? + begin.len();
    let stop = text[start..].find(end)? + start;
    let encoded: String = text[start..stop]
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    base64::prelude::BASE64_STANDARD.decode(encoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("volucer-dns01-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn quote(path: &Path) -> String {
        let text = path.display().to_string();
        if text.contains(' ') {
            format!("\"{text}\"")
        } else {
            text
        }
    }

    fn hook_for(script: &Path, log: &Path, timeout: Duration) -> DnsHook {
        #[cfg(windows)]
        let command = format!("cmd /C {} {}", quote(script), quote(log));
        #[cfg(not(windows))]
        let command = format!("sh {} {}", quote(script), quote(log));
        DnsHook::parse(&command, timeout).expect("hook command parses")
    }

    fn write_script(dir: &Path, body: &str) -> PathBuf {
        #[cfg(windows)]
        {
            let path = dir.join("hook.cmd");
            std::fs::write(&path, format!("@echo off\r\n{body}\r\n")).expect("write script");
            path
        }
        #[cfg(not(windows))]
        {
            let path = dir.join("hook.sh");
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write script");
            path
        }
    }

    #[cfg(windows)]
    const RECORD_ENV: &str = r#"echo %VOLUCER_ACME_ACTION% %VOLUCER_ACME_DOMAIN% %VOLUCER_ACME_TXT_NAME% %VOLUCER_ACME_TXT_VALUE%>>"%~1""#;

    #[cfg(not(windows))]
    const LOG_ENV: &str = r#"printf '%s %s %s %s\n' "$VOLUCER_ACME_ACTION" "$VOLUCER_ACME_DOMAIN" "$VOLUCER_ACME_TXT_NAME" "$VOLUCER_ACME_TXT_VALUE" >> "$1""#;

    #[test]
    fn a_dns01_txt_value_is_the_base64url_sha256_of_the_key_authorization() {
        // FIPS 180-4 / RFC 4648 test vector: SHA-256("abc").
        assert_eq!(
            txt_record_value("abc"),
            "ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa0"
        );
    }

    #[test]
    fn a_wildcard_hooks_on_the_base_domain_and_its_txt_name() {
        assert_eq!(base_domain("example.com"), "example.com");
        assert_eq!(base_domain("*.example.com"), "example.com");
        assert_eq!(
            txt_record_name("example.com"),
            "_acme-challenge.example.com"
        );
        assert_eq!(
            txt_record_name("*.example.com"),
            "_acme-challenge.example.com"
        );
    }

    #[test]
    fn the_cache_file_names_are_keyed_and_do_not_clash_with_rustls_acme() {
        let account = dns01_account_file_name(
            &["mailto:ops@example.com".to_string()],
            "https://ca.example/dir",
            None,
        );
        assert!(account.starts_with("dns01-account-") && account.ends_with(".json"));
        assert!(!account.starts_with("cached_account_"));
        assert_ne!(
            account,
            dns01_account_file_name(
                &["mailto:other@example.com".to_string()],
                "https://ca.example/dir",
                None
            )
        );
        assert_ne!(
            account,
            dns01_account_file_name(
                &["mailto:ops@example.com".to_string()],
                "https://other.example/dir",
                None
            )
        );
        assert_ne!(
            account,
            dns01_account_file_name(
                &["mailto:ops@example.com".to_string()],
                "https://ca.example/dir",
                Some("kid-a")
            ),
            "a different EAB key id must use a different account file"
        );

        let cert = dns01_cert_file_name(
            &["example.com".to_string(), "*.example.com".to_string()],
            "https://ca.example/dir",
        );
        assert!(cert.starts_with("dns01-cert-") && cert.ends_with(".pem"));
        assert!(!cert.starts_with("cached_cert_"));
        assert_ne!(
            cert,
            dns01_cert_file_name(
                &["example.com".to_string(), "*.example.com".to_string()],
                "https://other.example/dir"
            )
        );
        assert_ne!(
            cert,
            dns01_cert_file_name(
                &["example.com".to_string(), "*.other.com".to_string()],
                "https://ca.example/dir"
            )
        );
    }

    #[test]
    fn a_missing_or_malformed_certificate_has_no_renewal_time() {
        assert!(renewal_time(b"").is_none());
        assert!(renewal_time(b"not a certificate").is_none());
    }

    #[test]
    fn a_hook_command_with_no_program_or_a_zero_timeout_is_refused() {
        assert!(DnsHook::parse("  ", Duration::from_secs(1)).is_err());
        assert!(DnsHook::parse("hook", Duration::ZERO).is_err());
        let hook =
            DnsHook::parse("hook --flag \"quoted arg\"", Duration::from_secs(2)).expect("parses");
        assert_eq!(hook.program, "hook");
        assert_eq!(hook.args, vec!["--flag", "quoted arg"]);
        assert_eq!(hook.timeout(), Duration::from_secs(2));
    }

    #[test]
    fn the_hook_receives_the_documented_environment_in_create_then_delete_order() {
        let dir = temp_dir("env");
        #[cfg(windows)]
        let script = write_script(&dir, RECORD_ENV);
        #[cfg(not(windows))]
        let script = write_script(&dir, LOG_ENV);
        let log = dir.join("log.txt");
        let hook = hook_for(&script, &log, Duration::from_secs(5));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime
            .block_on(async {
                run_hook_command(
                    &hook,
                    "create",
                    "example.com",
                    "_acme-challenge.example.com",
                    "value-one",
                )
                .await?;
                run_hook_command(
                    &hook,
                    "delete",
                    "example.com",
                    "_acme-challenge.example.com",
                    "value-one",
                )
                .await
            })
            .expect("both runs succeed");

        let text = std::fs::read_to_string(&log).expect("log written");
        let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
        assert_eq!(
            lines,
            vec![
                "create example.com _acme-challenge.example.com value-one",
                "delete example.com _acme-challenge.example.com value-one",
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_nonzero_hook_exit_fails_the_order() {
        let dir = temp_dir("exit");
        #[cfg(windows)]
        let script = write_script(&dir, "exit /b 3");
        #[cfg(not(windows))]
        let script = write_script(&dir, "exit 3");
        let hook = hook_for(&script, &dir.join("unused.log"), Duration::from_secs(5));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let err = runtime
            .block_on(run_hook_command(
                &hook,
                "create",
                "example.com",
                "_acme-challenge.example.com",
                "value",
            ))
            .expect_err("a failing hook fails the order");
        let message = err.to_string();
        assert!(
            message.contains("create for example.com") && message.contains("failed with"),
            "{message}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hook_that_exceeds_its_timeout_is_killed_and_fails() {
        let dir = temp_dir("timeout");
        #[cfg(windows)]
        let script = write_script(&dir, "ping -n 6 127.0.0.1 >nul");
        #[cfg(not(windows))]
        let script = write_script(&dir, "sleep 5");
        let hook = hook_for(&script, &dir.join("unused.log"), Duration::from_millis(150));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let started = Instant::now();
        let err = runtime
            .block_on(run_hook_command(
                &hook,
                "create",
                "example.com",
                "_acme-challenge.example.com",
                "value",
            ))
            .expect_err("the timeout fails the order");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the timeout must return promptly, took {:?}",
            started.elapsed()
        );
        assert!(err.to_string().contains("did not finish"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
