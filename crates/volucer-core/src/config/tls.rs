//! TLS, and the ACME orders that can replace a configured certificate.

use super::*;

/// TLS settings.
///
/// **The presence of this table is what turns TLS on.** There is deliberately no `enabled`
/// key: a flag and a certificate are two statements about the same thing, and two statements
/// can disagree — so a table without a usable certificate is an error instead.
///
/// A relative `certificate`/`key` is resolved against **the directory holding the config
/// file**, which is a deliberate exception to `document_root`'s rule (that one is relative to
/// the process's working directory). A certificate beside `volucer.toml` is the common
/// case, and resolving it against wherever the process happened to start would be a footgun
/// with a security consequence. `volucer check` prints the path it resolved.
///
/// **Both keys may be left out when an ACME authority will issue** — see [`AcmeConfig`]. The server
/// then generates a self-signed pair in memory for the first handshakes, and issuance replaces it.
/// The pair is not written to disk: it is a placeholder, so there is nothing to clean up and no
/// private key lying around for a certificate nothing ever trusted.
///
/// Absent is *only* allowed together with ACME, because otherwise the server would have nothing to
/// present and every handshake that is not an ACME challenge would fail — the mistake the
/// certificate-checked-after-the-port-was-taken defect was
/// about, and the reason this table exists rather than an `enabled` flag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    /// PEM certificate chain, leaf first.
    ///
    /// Absent means "generate one", which requires an ACME authority to replace it.
    #[serde(default)]
    pub certificate: Option<PathBuf>,

    /// PEM private key (PKCS#8, PKCS#1 or SEC1).
    ///
    /// Absent means "generate one", which requires an ACME authority to replace it.
    #[serde(default)]
    pub key: Option<PathBuf>,

    /// Lowest protocol version accepted: `"1.2"` (the default) or `"1.3"`.
    ///
    /// Stated as a string rather than a number because `1.2` and `1.3` are names of
    /// protocol versions, not decimals, and `1.10` must never be expressible.
    #[serde(default)]
    pub min_version: MinTlsVersion,

    /// ALPN protocols to advertise, in preference order.
    ///
    /// `http/1.1` must not be dropped: a client that cannot do `h2` must still connect, and
    /// a listener that advertises only `h2` fails that handshake rather than downgrading.
    #[serde(default = "default_alpn")]
    pub alpn: Vec<String>,

    /// Also answer cleartext HTTP on the same port as TLS.
    ///
    /// Off by default, and it should stay off unless something needs it. It exists for a
    /// deployment behind an upstream proxy that forwards cleartext to `:443`, and for a
    /// migration period — not as a convenience. Accepting cleartext on a port that clients
    /// believe is encrypted is a security decision, so it is explicit, it is logged loudly at
    /// startup, and it is an error beside `https` (that port is already dedicated, so the
    /// sniff would have nothing to decide).
    ///
    /// A **detection, not a downgrade**: the first byte picks which of two paths a connection
    /// takes (a TLS record always begins `0x16`; a plaintext request begins an ASCII method
    /// letter). A client that offers TLS and fails the handshake still fails — there is no
    /// fallback to cleartext on a handshake error.
    #[serde(default)]
    pub plain: bool,

    /// PEM file of the CAs a presented client certificate must chain to (mutual TLS).
    ///
    /// Absent means the listener does not ask for a client certificate, which is the default.
    /// Verification is listener-wide, because the certificate is presented during the handshake,
    /// before any request (or SNI-selected site) exists.
    #[serde(default)]
    pub client_ca: Option<PathBuf>,

    /// Whether a client certificate is required rather than merely verified when offered.
    ///
    /// Refused without `client_ca`: with nothing to verify against, the key names no policy.
    /// `false` (the default) means a client without a certificate is admitted and one that
    /// presents a certificate must still chain to `client_ca`.
    #[serde(default)]
    pub require_client_cert: bool,
}

/// The `[sites.<name>.tls]` override.
///
/// Only the certificate and key can differ per site, because SNI is the whole reason a
/// per-site table exists: the name is claimed before any request is read, so a per-site
/// setting here can only be about *which certificate is presented*. `min_version`, `alpn`
/// and `plain` are properties of the socket the connection arrived on, so a per-site value
/// would describe something the socket does not do — setting one is an error rather than a
/// silently ignored key.
///
/// Both keys may be left out when the site has its own `[sites.<name>.acme]`, for the same reason
/// [`TlsConfig`] allows it: what is generated in memory is replaced by what is issued.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteTlsConfig {
    /// PEM certificate chain for this site's hosts, leaf first.
    #[serde(default)]
    pub certificate: Option<PathBuf>,

    /// PEM private key for this site's hosts.
    #[serde(default)]
    pub key: Option<PathBuf>,
}

/// `[server.hsts]` / `[sites.<name>.hsts]`: `Strict-Transport-Security` (RFC 6797).
///
/// # Why a table, and why the switch is inside it
///
/// Every key but `enabled` is a number or a flag the deployment has to choose, and `max-age` has no
/// default this server can guess: a policy nobody chose is a pin a browser keeps enforcing until
/// the site is reached again **over TLS**, so a wrong value is not undone by editing the file. A
/// bare `hsts = true` would therefore have to invent a duration, and the duration it would have to
/// invent is the one the preload list demands.
///
/// The switch is a *key* rather than the table's presence, which is the one place this departs from
/// `[server.tls]` and `[server.acme]`. Those two create the thing they describe, so their presence
/// is the switch. This table only tunes a response header, and a site has to be able to say "not
/// for me" about a policy it inherits — `enabled = false` is the only way to write that, because
/// removing the table means "inherit".
///
/// # What it cannot do
///
/// HSTS is keyed by the **host name in the browser's own store** (RFC 6797 §8.3), so an IP literal
/// never matches a known host. A site with no `hosts` — the address-only `default_server` shape — can
/// therefore never have its policy honoured, and writing one there is an error rather than an inert
/// key.
///
/// # Where it is sent, and where it is not
///
/// Only over a **secure transport** (§7.2 forbids the header anywhere else, and browsers ignore it
/// there). Over FastCGI volucer sends nothing at all: the proxy in front terminates TLS and writes
/// its own headers, and `HTTPS` is the proxy's claim rather than this server's fact.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HstsConfig {
    /// Whether this table emits a policy.
    ///
    /// Defaults to `true`, so a table that does not mention it means what it says. `false` makes the
    /// table an explicit **off**, which is what a site needs in order to overrule an inherited
    /// `[server.hsts]`.
    #[serde(default)]
    pub enabled: Option<bool>,

    /// `max-age`, in seconds: how long a browser enforces the policy.
    ///
    /// Required on `[server.hsts]`, where there is nothing to inherit from, and required on a
    /// site's table unless the server states one. `0` is refused: in the header it means "delete the
    /// policy", so writing it here would be a table saying two things at once — turn HSTS off with
    /// `enabled = false` instead.
    #[serde(default)]
    pub max_age: Option<TimeSpan>,

    /// `includeSubDomains`: apply the policy to every subdomain of the names this site serves.
    ///
    /// **This reaches names this file never mentions.** A browser that has visited `example.com`
    /// then refuses cleartext to `anything.example.com`, including an internal name that resolves to
    /// a private address — which is why `preflight` warns when another site in this deployment is
    /// such a subdomain.
    #[serde(default)]
    pub include_subdomains: Option<bool>,

    /// `preload`: signal that these names may be added to browsers' built-in HSTS list.
    ///
    /// Refused without `include_subdomains` and a `max_age` of at least a year, which is the
    /// preload list's own bar. This is the closest thing in this file to an irreversible change:
    /// removal takes months, and the names ship inside browsers.
    #[serde(default)]
    pub preload: Option<bool>,
}

impl HstsConfig {
    /// Whether this table asks for a policy, before inheritance is considered.
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// The policy this table produces, with `inherited` supplying whatever it does not state.
    ///
    /// `None` means "send no header": either the table is off, or it states no `max_age` and
    /// inherits none either. Validation refuses the second case, so a `None` from that cause means
    /// the table was resolved without `validate` — and omitting the header is the direction that
    /// cannot pin a browser to a policy nobody wrote.
    pub fn resolved(&self, inherited: Option<&HstsPolicy>) -> Option<HstsPolicy> {
        if !self.is_enabled() {
            return None;
        }
        Some(HstsPolicy {
            max_age_s: self
                .max_age
                .map(TimeSpan::as_secs)
                .or_else(|| inherited.map(|policy| policy.max_age_s))?,
            include_subdomains: self
                .include_subdomains
                .or(inherited.map(|policy| policy.include_subdomains))
                .unwrap_or(false),
            preload: self
                .preload
                .or(inherited.map(|policy| policy.preload))
                .unwrap_or(false),
        })
    }
}

/// A `Strict-Transport-Security` policy, with inheritance already applied.
///
/// Resolved rather than left as the table, for the reason the static layer and the route table are:
/// the header is built on every response over TLS, and a request path that walked an inheritance
/// chain per request would be answering a question the site table already answered once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HstsPolicy {
    /// `max-age`, in seconds.
    pub max_age_s: u64,
    /// Whether subdomains of the site's names are covered too.
    pub include_subdomains: bool,
    /// Whether the policy asks to be preloaded.
    pub preload: bool,
}

impl HstsPolicy {
    /// The `max-age` the preload list requires: one year, in seconds.
    pub const PRELOAD_MIN_MAX_AGE_S: u64 = 31_536_000;

    /// The header value.
    ///
    /// `includeSubDomains` keeps its camel case because that is what the preload list and every
    /// published example spell; directive names are case-insensitive (§6.1), so the spelling is for
    /// readers rather than for parsers.
    pub fn header_value(&self) -> String {
        let mut value = format!("max-age={}", self.max_age_s);
        if self.include_subdomains {
            value.push_str("; includeSubDomains");
        }
        if self.preload {
            value.push_str("; preload");
        }
        value
    }
}

impl std::fmt::Display for HstsPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.header_value())
    }
}

/// `[server.acme]`: obtain this deployment's certificates automatically (RFC 8555).
///
/// # Why this is a table and not a boolean
///
/// Every key here has a value a deployment has to decide, and there is no safe default for any of
/// them except the authority — where the safe default is *staging*, spelled as an enum rather than
/// a `bool` so that `true` cannot quietly mean "issue a real certificate for a name somebody owns"
/// at a call site a reader skims. Presence of the table is what turns ACME on, the same rule
/// `[server.tls]` follows: a flag and a set of names are two statements about one thing, and they
/// can disagree.
///
/// # What it needs from `[server.tls]`
///
/// A **certificate to serve until an order completes** — and `[server.tls].certificate`/`.key` may
/// be left out for that, in which case one is generated in memory and never written down. This
/// replaces the earlier answer, which required the *operator* to name a
/// self-signed pair. The invariant — a TLS listener needs something to present — is
/// what matters, and generating satisfies it without asking for work that is thrown away moments
/// later. The pair is a placeholder, so making it durable would leave a private key on disk for a
/// certificate nothing ever trusted.
///
/// So ACME does not contradict "a TLS listener needs a certificate" — it changes *which*
/// certificate, which is precisely what the reload phase made replaceable.
///
/// # Why this type is separate from [`SiteAcmeConfig`]
///
/// The global table's `domains` is **required** and a site's is **optional**, and that difference is
/// the whole reason there are two types. Deriving names from a site's `hosts` is what an operator
/// expects and is safe within one site; deriving across a whole deployment is exactly where a
/// wildcard host bites, because a wildcard cannot be a certificate name. One type with a
/// conditional rule would make "is `domains` allowed to be empty?" depend on where the table
/// appeared, which is the kind of rule a reader has to be told rather than see.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AcmeConfig {
    /// Whether this table issues at all.
    ///
    /// Defaults to `true`, so a table that does not mention it means what it always meant. `false`
    /// makes the table **defaults only**: its `authority`, `contact` and `cache` still apply to
    /// every site that inherits them, and nothing is ordered for `domains`.
    ///
    /// # Why a key rather than deleting the table
    ///
    /// Removing the table is how a deployment turns ACME off, and it is not always what an operator
    /// wants: staging a contact and an authority, or parking an order during an incident, would mean
    /// deleting settings that have to be typed back correctly afterwards. A key that says "not now"
    /// leaves them in place.
    ///
    /// # Why it is not inherited
    ///
    /// A site's `enabled` is its own. If a site inherited `false`, turning the deployment's orders
    /// off would silently stop every site's too — and the sites are the ones with unrelated
    /// hostnames, which is exactly the deployment that has more than one order. So an operator who
    /// wants silence everywhere says so wherever it is wanted.
    ///
    /// A **disabled server table still issues for a site that asks**, because a site's table is its
    /// own order and its own account; the deployment's `enabled` is a statement about the
    /// deployment's names, not about the deployment's settings.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Which Let's Encrypt authority to talk to.
    ///
    /// Defaults to staging, and production must be named. The reason is a rate limit as much as a
    /// safety one: a production account has weekly limits, and a first deployment that reached
    /// production by omission would spend them on its own mistakes.
    ///
    /// An `Option` so writing it beside [`directory`](Self::directory) can be refused: a table that
    /// names both a Let's Encrypt endpoint and a custom directory states two authorities, and
    /// picking one silently would send orders to the wrong CA. [`Self::authority`] is the resolved
    /// answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<Authority>,

    /// A custom ACME directory URL, instead of a Let's Encrypt endpoint.
    ///
    /// Must be an absolute `https://` URL; `http://` is accepted only for a loopback address
    /// (`localhost`, `127.0.0.0/8` or `[::1]`), for a local test CA such as Pebble. Mutually
    /// exclusive with [`authority`](Self::authority), and inherited by `[sites.<name>.acme]`
    /// tables like `authority`. The account and certificate cache files are keyed by this URL, so
    /// a custom authority gets its own account in the cache directory rather than sharing Let's
    /// Encrypt's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,

    /// The names to issue for.
    ///
    /// **Required here, and stated rather than derived.** The deployment-wide table covers hosts
    /// from several sites, and a site's hosts may be a wildcard pattern, which cannot be a name on a
    /// certificate — so a derivation that looked safe for one site would be wrong exactly for the
    /// deployments that need issuance most. A site's own table *may* omit this and derive from its
    /// own `hosts`; see [`SiteAcmeConfig::domains`].
    ///
    /// An empty list is an error rather than "derive from the sites": a mistake that would
    /// otherwise become an ACME request for an empty identifier set.
    #[serde(default)]
    pub domains: Vec<String>,

    /// A contact address for the account, e.g. `mailto:ops@example.com`.
    ///
    /// Optional in the protocol — Let's Encrypt does not require one — and **strongly recommended**
    /// here, because it is the only channel a CA has for warning that renewals are failing for this
    /// account. A deployment with no contact finds out from an expired certificate.
    ///
    /// This is also what the account is keyed by: `rustls-acme`'s directory cache names the account
    /// file after a hash of the contact list and the directory URL, so two tables that list the same
    /// contacts on the same authority **share one account**, and two that differ create two. The
    /// second is invisible in the configuration, so it is reported at startup.
    #[serde(default)]
    pub contact: Vec<String>,

    /// Where the account and issued certificates are cached.
    ///
    /// Relative paths resolve against the config file's directory, the same rule `certificate` and
    /// `key` follow (and deliberately **not** `document_root`'s rule, which is relative to the
    /// process's working directory).
    ///
    /// Not optional in effect: the engine requires a cache, because without one every restart
    /// re-issues and the rate limits are per-week. The default sits beside the configuration file,
    /// which is where an operator looks for it.
    #[serde(default = "default_acme_cache")]
    pub cache: PathBuf,

    /// Which challenge validates each name: `"tls-alpn-01"` (the default) or `"dns-01"`.
    ///
    /// `dns-01` requires [`dns_hook`](Self::dns_hook) and is what makes a wildcard domain
    /// (`*.example.com`) issuable; `tls-alpn-01` cannot validate a wildcard. A site table inherits
    /// this like `authority`.
    #[serde(default)]
    pub challenge: AcmeChallenge,

    /// The command that publishes and removes `_acme-challenge` TXT records for `dns-01`.
    ///
    /// Required when [`challenge`](Self::challenge) is `"dns-01"` and refused otherwise. See
    /// [`DnsHookConfig`] for the environment variables the hook is called with.
    #[serde(default)]
    pub dns_hook: Option<DnsHookConfig>,

    /// External account binding (EAB) credentials, for a CA that requires them.
    ///
    /// Supported with `challenge = "dns-01"` in this release; refused with `tls-alpn-01`. A site
    /// table inherits this like `authority`.
    #[serde(default)]
    pub eab: Option<EabConfig>,
}

/// Which ACME challenge validates a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AcmeChallenge {
    /// The TLS-ALPN-01 challenge: validated on the TLS port with a special certificate. The default.
    #[default]
    #[serde(rename = "tls-alpn-01")]
    TlsAlpn01,
    /// The DNS-01 challenge: a TXT record published by [`DnsHookConfig`]. Required for wildcards.
    #[serde(rename = "dns-01")]
    Dns01,
}

impl AcmeChallenge {
    /// The name as it is written in configuration, for `check` and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            AcmeChallenge::TlsAlpn01 => "tls-alpn-01",
            AcmeChallenge::Dns01 => "dns-01",
        }
    }

    /// Whether this is the DNS-01 challenge.
    pub fn is_dns01(self) -> bool {
        matches!(self, AcmeChallenge::Dns01)
    }
}

/// How a `dns-01` hook command is run.
///
/// The command is split by the same tokenizer every other `command` key uses
/// ([`crate::program::split_command`]) — no shell — and is invoked once for `create` and once for
/// `delete` per authorization with these environment variables:
///
/// - `VOLUCER_ACME_ACTION`: `create` or `delete`
/// - `VOLUCER_ACME_DOMAIN`: the identifier without `*.` (the TXT record's zone)
/// - `VOLUCER_ACME_TXT_NAME`: `_acme-challenge.<domain>`
/// - `VOLUCER_ACME_TXT_VALUE`: base64url(SHA-256(key authorization))
///
/// `create` must exit 0 only once the record is visible (the hook owns any propagation wait);
/// `delete` is idempotent and is always invoked after validation, including on failure. A non-zero
/// exit or a timeout fails the order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DnsHookConfig {
    /// The hook program and its arguments.
    pub command: String,

    /// How long one hook invocation may run before it is killed and the order fails.
    ///
    /// Defaults to 60 seconds; `0` is refused.
    #[serde(default = "default_dns_hook_timeout")]
    pub timeout: TimeSpan,
}

/// The DNS-01 hook timeout when configuration says nothing, in milliseconds.
pub const DEFAULT_DNS_HOOK_TIMEOUT_MS: u64 = 60_000;

fn default_dns_hook_timeout() -> TimeSpan {
    TimeSpan::from_millis(DEFAULT_DNS_HOOK_TIMEOUT_MS)
}

/// External account binding (EAB) credentials for a CA that requires them.
///
/// `kid` names the external account; exactly one of `hmac_key` (inline base64url) or
/// `hmac_key_file` (a file holding the base64url key, resolved against the configuration file's
/// directory) supplies the HMAC-SHA256 key. The key is never printed: custom `Debug` redacts it,
/// `config.describe` elides a key named `hmac_key`, and `volucer check` prints only the `kid` and
/// the file path.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EabConfig {
    /// The external account identifier issued by the CA.
    pub kid: String,

    /// The inline base64url-encoded HMAC key. Mutually exclusive with `hmac_key_file`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hmac_key: Option<String>,

    /// A file holding the base64url-encoded HMAC key, relative to the configuration file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hmac_key_file: Option<PathBuf>,

    /// The decoded key, filled by [`Config::expand_acme`] when `hmac_key_file` is used.
    #[serde(skip)]
    hmac_key_bytes: Option<Vec<u8>>,
}

impl std::fmt::Debug for EabConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EabConfig")
            .field("kid", &self.kid)
            .field("hmac_key", &self.hmac_key.as_ref().map(|_| "<redacted>"))
            .field("hmac_key_file", &self.hmac_key_file)
            .finish_non_exhaustive()
    }
}

impl EabConfig {
    /// The decoded HMAC key, reading `hmac_key_file` when it was not already expanded.
    ///
    /// Returns a sentence naming the problem, suitable for a startup error or `volucer check`.
    pub fn key_bytes(&self, config_dir: &Path) -> std::result::Result<Vec<u8>, String> {
        if let Some(bytes) = &self.hmac_key_bytes {
            return Ok(bytes.clone());
        }
        if let Some(key) = &self.hmac_key {
            return decode_hmac_key(key).map_err(|reason| format!("eab.hmac_key {reason}"));
        }
        let Some(path) = &self.hmac_key_file else {
            return Err("eab has neither `hmac_key` nor `hmac_key_file`".to_string());
        };
        let resolved = if path.is_absolute() {
            path.clone()
        } else {
            config_dir.join(path)
        };
        let contents = std::fs::read_to_string(&resolved)
            .map_err(|err| format!("{}: {err}", resolved.display()))?;
        decode_hmac_key(&contents).map_err(|reason| format!("{}: {reason}", resolved.display()))
    }
}

/// Decode a base64url-encoded EAB key, accepting the padded and unpadded spellings.
pub(crate) fn decode_hmac_key(encoded: &str) -> std::result::Result<Vec<u8>, String> {
    use base64::prelude::{Engine, BASE64_STANDARD, BASE64_URL_SAFE, BASE64_URL_SAFE_NO_PAD};
    let trimmed = encoded.trim();
    if trimmed.is_empty() {
        return Err("is empty".to_string());
    }
    let bytes = BASE64_URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| BASE64_URL_SAFE.decode(trimmed))
        .or_else(|_| BASE64_STANDARD.decode(trimmed))
        .map_err(|err| format!("is not base64url: {err}"))?;
    if bytes.is_empty() {
        return Err("decodes to no bytes".to_string());
    }
    Ok(bytes)
}

impl Config {
    /// Read every `[server.acme]`/`[sites.<name>.acme]` `eab.hmac_key_file`, relative to `config_dir`.
    ///
    /// Called once per load beside [`Config::expand_basic_auth`], so a file that cannot be read or
    /// decoded fails the load (and therefore `volucer check`) with the table that named it rather
    /// than surfacing weeks later when the first order runs. An inline `hmac_key` is decoded by
    /// validation.
    pub fn expand_acme(&mut self, config_dir: &Path) -> Result<()> {
        fn expand(label: &str, eab: &mut Option<EabConfig>, config_dir: &Path) -> Result<()> {
            let Some(eab) = eab else { return Ok(()) };
            if eab.hmac_key.is_some() || eab.hmac_key_file.is_none() {
                return Ok(());
            }
            let path = eab.hmac_key_file.as_ref().expect("checked above");
            let resolved = if path.is_absolute() {
                path.clone()
            } else {
                config_dir.join(path)
            };
            let contents = std::fs::read_to_string(&resolved).map_err(|err| {
                Error::Config(format!(
                    "{label}.eab.hmac_key_file {}: {err}",
                    resolved.display()
                ))
            })?;
            let bytes = decode_hmac_key(&contents).map_err(|reason| {
                Error::Config(format!(
                    "{label}.eab.hmac_key_file {}: {reason}",
                    resolved.display()
                ))
            })?;
            eab.hmac_key_bytes = Some(bytes);
            Ok(())
        }
        if let Some(acme) = &mut self.server.acme {
            expand("server.acme", &mut acme.eab, config_dir)?;
        }
        for (name, site) in self.sites.iter_mut() {
            if let Some(acme) = &mut site.acme {
                expand(&format!("sites.{name}.acme"), &mut acme.eab, config_dir)?;
            }
        }
        Ok(())
    }
}

impl AcmeConfig {
    /// The Let's Encrypt authority this table names, with the staging default resolved.
    pub fn authority(&self) -> Authority {
        self.authority.unwrap_or_default()
    }

    /// The authority this table talks to: a custom `directory` when named, else the named (or
    /// default staging) Let's Encrypt endpoint.
    pub fn resolved_authority(&self) -> ResolvedAcmeAuthority {
        match &self.directory {
            Some(directory) => ResolvedAcmeAuthority::Directory(directory.clone()),
            None => ResolvedAcmeAuthority::Named(self.authority()),
        }
    }
}

/// The ACME authority a table resolves to, after `directory`/`authority` and inheritance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedAcmeAuthority {
    /// A Let's Encrypt endpoint, staging or production.
    Named(Authority),
    /// A custom ACME directory URL.
    Directory(String),
}

impl ResolvedAcmeAuthority {
    /// The name as it is written in configuration, for logs and diagnostics — or the directory URL
    /// for a custom authority.
    pub fn as_str(&self) -> &str {
        match self {
            ResolvedAcmeAuthority::Named(authority) => authority.as_str(),
            ResolvedAcmeAuthority::Directory(directory) => directory,
        }
    }

    /// The custom directory URL, when this is not a Let's Encrypt endpoint.
    pub fn directory(&self) -> Option<&str> {
        match self {
            ResolvedAcmeAuthority::Directory(directory) => Some(directory),
            ResolvedAcmeAuthority::Named(_) => None,
        }
    }

    /// Whether this is the Let's Encrypt production endpoint. A custom directory is never
    /// "production": the warning it carries is about Let's Encrypt's per-week rate limits.
    pub fn is_production(&self) -> bool {
        matches!(self, ResolvedAcmeAuthority::Named(Authority::Production))
    }
}

/// `[sites.<name>.acme]`: this site's certificates, obtained automatically.
///
/// The same table as [`AcmeConfig`] with one difference and one addition:
///
/// - `authority`, `contact` and `cache` are all **optional**, so a site inherits the deployment's
///   values and states only what is its own. Inheriting the cache is what makes the account shared:
///   the account file is keyed by contact and authority, not by site.
/// - `domains` may be **omitted**, in which case it is derived from the site's own
///   [`hosts`](SiteConfig::hosts), dropping any wildcard pattern.
///
/// The site's certificate **replaces** the deployment's for the hosts it names. A site that states
/// its own [`tls`](SiteConfig::tls) is left alone entirely — naming a certificate is a decision not
/// to have one issued.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SiteAcmeConfig {
    /// Whether this site's table issues; absent means `true`.
    ///
    /// **Not inherited from `[server.acme]`**, which is the one place this table departs from the
    /// usual rule; see [`AcmeConfig::enabled`]. `false` keeps the table and its settings and issues
    /// nothing for this site, so the site falls back to the deployment's certificate.
    #[serde(default)]
    pub enabled: Option<bool>,

    /// Which Let's Encrypt authority to talk to; absent inherits `[server.acme]`.
    ///
    /// Mutually exclusive with [`directory`](Self::directory) on the same table. A site's own
    /// `authority` or `directory` replaces the deployment's, exactly like every other per-site key.
    #[serde(default)]
    pub authority: Option<Authority>,

    /// A custom ACME directory URL; absent inherits `[server.acme]`.
    ///
    /// Same rules as [`AcmeConfig::directory`]: absolute `https://`, `http://` only for a loopback
    /// address, and mutually exclusive with [`authority`](Self::authority) on this table.
    #[serde(default)]
    pub directory: Option<String>,

    /// The names to issue for; absent or empty derives them from this site's `hosts`.
    ///
    /// Deriving drops every wildcard pattern, because `*.example.com` cannot appear on a
    /// certificate — the CA offers `dns-01` for that and this server does not speak it. What is
    /// dropped is **logged at startup**, since a certificate that does not cover a name the site
    /// answers to is a browser warning waiting for someone to notice.
    ///
    /// A derivation that leaves nothing is an **error** rather than an empty order, and the error
    /// quotes the wildcards and says to list the real names.
    #[serde(default)]
    pub domains: Vec<String>,

    /// A contact address for the account; absent inherits `[server.acme]`.
    #[serde(default)]
    pub contact: Option<Vec<String>>,

    /// Where the account and issued certificates are cached; absent inherits `[server.acme]`.
    #[serde(default)]
    pub cache: Option<PathBuf>,

    /// Which challenge validates this site's names; absent inherits `[server.acme]`.
    #[serde(default)]
    pub challenge: Option<AcmeChallenge>,

    /// The DNS-01 hook command for this site; absent inherits `[server.acme]`.
    #[serde(default)]
    pub dns_hook: Option<DnsHookConfig>,

    /// External account binding credentials for this site; absent inherits `[server.acme]`.
    #[serde(default)]
    pub eab: Option<EabConfig>,
}

impl SiteAcmeConfig {
    /// Whether this table's settings are honoured at all.
    ///
    /// Separate from [`SiteAcmeConfig::issues`] because the two are different questions: a disabled
    /// site still **inherits** the deployment's `authority` and `cache` for its own use, and only
    /// stops ordering. Conflating them would make `enabled = false` mean "ignore this table", which
    /// is what deleting it means.
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Whether this site orders a certificate of its own.
    ///
    /// Also false when the site names its own certificate — see [`SiteConfig::tls`] — because naming
    /// one is a decision not to have one issued. `Config::validate` refuses the two together, so a
    /// deployment cannot reach that state, but the readers downstream do not have to know that.
    pub fn issues(&self) -> bool {
        self.is_enabled()
    }

    /// The names to issue for: the site's own, or derived from its hosts.
    ///
    /// Returns the names and the wildcard patterns that were dropped, so a caller can report them
    /// rather than let the omission pass unmentioned.
    pub fn resolve_domains(
        &self,
        hosts: &[String],
        challenge: AcmeChallenge,
    ) -> (Vec<String>, Vec<String>) {
        if !self.domains.is_empty() {
            return (self.domains.clone(), Vec::new());
        }
        let mut names = Vec::new();
        let mut dropped = Vec::new();
        for host in hosts {
            // A wildcard is a *pattern*, not a name. With DNS-01 it can go on a certificate as
            // `*.example.com` (a wildcard host is a valid wildcard DNS identifier); with TLS-ALPN-01
            // it cannot be validated, so it is split out for the caller to report.
            if host.contains('*') {
                let dns_wildcard = challenge.is_dns01()
                    && host.starts_with("*.")
                    && !host[2..].contains('*')
                    && host.len() > 2;
                if !dns_wildcard {
                    dropped.push(host.clone());
                    continue;
                }
            }
            if !names.contains(host) {
                names.push(host.clone());
            }
        }
        (names, dropped)
    }

    /// This site's challenge; its own, or the deployment's.
    pub fn resolved_challenge(&self, global: &Option<AcmeConfig>) -> AcmeChallenge {
        self.challenge
            .or_else(|| global.as_ref().map(|acme| acme.challenge))
            .unwrap_or_default()
    }

    /// This site's DNS-01 hook; its own, or the deployment's.
    pub fn resolved_dns_hook<'a>(
        &'a self,
        global: &'a Option<AcmeConfig>,
    ) -> Option<&'a DnsHookConfig> {
        self.dns_hook
            .as_ref()
            .or_else(|| global.as_ref().and_then(|acme| acme.dns_hook.as_ref()))
    }

    /// This site's EAB credentials; its own, or the deployment's.
    pub fn resolved_eab<'a>(&'a self, global: &'a Option<AcmeConfig>) -> Option<&'a EabConfig> {
        self.eab
            .as_ref()
            .or_else(|| global.as_ref().and_then(|acme| acme.eab.as_ref()))
    }

    /// This site's contact list: its own, or the deployment's.
    ///
    /// Inheriting rather than defaulting is deliberate, and it is what makes the **account**
    /// shared: `rustls-acme` names the account file after a hash of the contact list and the
    /// directory URL, so a site that inherits creates no second account.
    pub fn resolved_contact<'a>(&'a self, global: &'a Option<AcmeConfig>) -> &'a [String] {
        match &self.contact {
            Some(contact) => contact,
            None => global.as_ref().map_or(&[], |acme| acme.contact.as_slice()),
        }
    }

    /// This site's cache directory: its own, or the deployment's.
    ///
    /// Inheriting is what lets several sites' certificates live in one directory. The file names
    /// are hashes of `(domains, directory_url)` for a certificate and `(contact, directory_url)`
    /// for the account, so two sites never collide on a certificate and *do* share an account when
    /// their contacts match.
    pub fn resolved_cache(&self, global: &Option<AcmeConfig>) -> PathBuf {
        match &self.cache {
            Some(cache) => cache.clone(),
            None => global
                .as_ref()
                .map_or_else(default_acme_cache, |acme| acme.cache.clone()),
        }
    }

    /// This site's authority: its own, or the deployment's.
    ///
    /// A custom `directory` on either table wins over a named authority on the *more distant*
    /// table: the site's own `authority`/`directory` replaces whatever the deployment states, and
    /// otherwise the deployment's `directory`/`authority` is inherited. `Config::validate` refuses
    /// a table that states both.
    pub fn resolved_authority(&self, global: &Option<AcmeConfig>) -> ResolvedAcmeAuthority {
        if let Some(directory) = &self.directory {
            return ResolvedAcmeAuthority::Directory(directory.clone());
        }
        if let Some(authority) = self.authority {
            return ResolvedAcmeAuthority::Named(authority);
        }
        match global {
            Some(acme) => acme.resolved_authority(),
            None => ResolvedAcmeAuthority::Named(Authority::default()),
        }
    }
}

/// The rules every ACME table shares, whoever wrote it.
///
/// Factored out so the deployment's table and a site's table cannot drift: the names, the contact
/// format and the cache are the same questions in both, and the errors name the table they belong
/// to through `label`.
pub(super) fn validate_acme_table(
    label: &str,
    domains: &[String],
    contact: &[String],
    cache: &Path,
    challenge: AcmeChallenge,
) -> Result<()> {
    for domain in domains {
        validate_acme_domain(domain, challenge).map_err(|err| match err {
            Error::Config(message) => Error::Config(message.replace("server.acme", label)),
            other => other,
        })?;
    }

    // Duplicates are not harmful to the order — the CA ignores them — but they are always a
    // mistake, and the mistake they usually are is a copy-paste that left one name out. Saying so
    // is cheaper than the operator discovering the missing name from a browser warning.
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    for (index, domain) in domains.iter().enumerate() {
        if let Some(first) = seen.insert(domain.as_str(), index) {
            return Err(Error::Config(format!(
                "{label}.domains lists {domain:?} twice (positions {first} and {index}); the CA \
                 would ignore the repeat, so this is nearly always a name that was meant to be \
                 here instead"
            )));
        }
    }

    for address in contact {
        // `mailto:` is the only scheme Let's Encrypt accepts, and a bare address — the mistake an
        // operator makes because every other tool takes one — would be sent as an unknown URI
        // scheme and rejected by the CA. Catching it here means the error names the fix.
        if !address.starts_with("mailto:") {
            return Err(Error::Config(format!(
                "{label}.contact {address:?} must be a `mailto:` URI, e.g. \
                 \"mailto:ops@example.com\""
            )));
        }
        if address.len() <= "mailto:".len() {
            return Err(Error::Config(format!(
                "{label}.contact is an empty `mailto:` URI; give an address"
            )));
        }
    }

    if cache.as_os_str().is_empty() {
        return Err(Error::Config(format!(
            "{label}.cache is empty; name a directory, or remove the key to get the default \
             beside this file"
        )));
    }

    Ok(())
}

/// Which ACME authority to use.
///
/// A named enum rather than a `bool`, and the reason is the consequence of getting it wrong: a real
/// certificate for a name somebody owns, at a rate limit that is per-week and per-account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Authority {
    /// Let's Encrypt staging: the real protocol, certificates no browser trusts, and generous
    /// limits. The default.
    #[default]
    Staging,
    /// Let's Encrypt production. Reached only by naming it.
    Production,
}

impl Authority {
    /// The name as it is written in configuration, for logs and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Authority::Staging => "staging",
            Authority::Production => "production",
        }
    }
}

/// The default ACME cache directory, beside the configuration file.
fn default_acme_cache() -> PathBuf {
    PathBuf::from("acme-cache")
}

/// Validate one ACME domain name.
///
/// Stricter than `validate_host_pattern` on purpose, because the two rules are about different
/// things. A *host pattern* may be a wildcard (`*.example.com`) and is matched against a `Host`
/// header, port and all. An ACME *identifier* is a name that goes on a certificate, so:
///
/// - a wildcard is refused, because TLS-ALPN-01 cannot validate one (RFC 8737 requires the
///   identifier to equal the SNI name, and `*.example.com` is not an SNI name a client sends) and
///   the crate's flat domain list could not express one anyway;
/// - a port is refused, because it is not part of a name;
/// - an empty label is refused, because `a..b` is a typo that a CA rejects after a round trip.
///
/// The last is the reason this exists at all: every rule here is something the CA would reject
/// *after* an order had been started, and an error that arrives before the network is free.
pub(super) fn validate_acme_domain(domain: &str, challenge: AcmeChallenge) -> Result<()> {
    if domain.is_empty() {
        return Err(Error::Config(
            "server.acme.domains contains an empty name".to_string(),
        ));
    }
    let name = if domain.contains('*') {
        if !challenge.is_dns01() {
            return Err(Error::Config(format!(
                "server.acme.domains {domain:?} is a wildcard; the TLS-ALPN-01 challenge proves \
                 control of one exact name, so a wildcard cannot be validated this way — set \
                 challenge = \"dns-01\" (with a dns_hook), or list the names individually"
            )));
        }
        if !domain.starts_with("*.") || domain[2..].contains('*') {
            return Err(Error::Config(format!(
                "server.acme.domains {domain:?} is not a valid wildcard name; a wildcard must be \
                 `*.` followed by one domain, such as `*.example.com`"
            )));
        }
        // The apex cannot contain a wildcard; the part after `*.` follows the ordinary rules.
        &domain[2..]
    } else {
        domain
    };
    if name.contains(':') {
        return Err(Error::Config(format!(
            "server.acme.domains {domain:?} contains a port; a certificate names a host, not an \
             address"
        )));
    }
    if name.is_empty() || name.starts_with('.') || name.ends_with('.') || name.contains("..") {
        return Err(Error::Config(format!(
            "server.acme.domains {domain:?} has an empty label; check the name"
        )));
    }
    if !name.contains('.') {
        // Not fatal for a CA — a single-label name is valid in some setups — but it is a mistake
        // in every deployment shape this server is for, and the failure it leads to (the CA cannot
        // resolve it) arrives after a round trip.
        return Err(Error::Config(format!(
            "server.acme.domains {domain:?} has no dot; a certificate cannot be issued for a \
             single-label name, so this is probably a typo"
        )));
    }
    Ok(())
}

/// The lowest TLS protocol version accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum MinTlsVersion {
    /// TLS 1.2 — the default. TLS 1.3 clients still negotiate 1.3; this is a floor.
    #[default]
    #[serde(rename = "1.2")]
    V1_2,
    /// TLS 1.3 only.
    #[serde(rename = "1.3")]
    V1_3,
}

/// ALPN default: HTTP/2 preferred, HTTP/1.1 always offered.
fn default_alpn() -> Vec<String> {
    vec!["h2".to_string(), "http/1.1".to_string()]
}
