//! The ACME tables, and the orders they describe.

use super::tls::validate_acme_table;
use super::*;

impl Config {
    /// Validate `[server.acme]`, and the arrangement it has to agree with.
    ///
    /// Every rule here exists because the alternative is a deployment that reports nothing and then
    /// behaves in a way the file does not say. Two of them are about silence, which is the failure
    /// mode ACME has that nothing else in this server does: issuance that never succeeds is
    /// indistinguishable from issuance that is working, until a certificate expires.
    /// Validate the ACME tables — the deployment's and each site's — and the arrangement they have
    /// to agree with.
    ///
    /// Every rule here exists because the alternative is a deployment that reports nothing and then
    /// behaves in a way the file does not say. Two of them are about silence, which is the failure
    /// mode ACME has that nothing else in this server does: issuance that never succeeds is
    /// indistinguishable from issuance that is working, until a certificate expires.
    pub(super) fn validate_acme(&self) -> Result<()> {
        // "Will something be issued" rather than "is a table present": `enabled = false` keeps a
        // table for its settings, and every reader below has to agree that it issues nothing. The
        // difference is not cosmetic — a disabled table that still counted would demand a
        // `[server.tls]` for a deployment that never orders, and would suppress the error for an
        // absent pair that nothing will replace.
        let server_issues = self.server.acme.as_ref().is_some_and(|acme| acme.enabled);
        let site_issues: Vec<(&String, &SiteConfig, &SiteAcmeConfig)> = self
            .sites
            .iter()
            .filter_map(|(name, site)| {
                let acme = site.acme.as_ref()?;
                match acme.issues() {
                    true => Some((name, site, acme)),
                    false => None,
                }
            })
            .collect();
        let any_acme = server_issues || !site_issues.is_empty();

        // TLS has to be on at all, because TLS-ALPN-01 is validated on the TLS port: with no
        // `[server.tls]` there is no TLS listener for the CA to connect to. This holds for a
        // site-level table too, since a per-site certificate is still presented by the server's
        // listener.
        if any_acme && self.server.tls.is_none() {
            return Err(Error::Config(
                "an ACME table is set but [server.tls] is not; the issued certificate is served \
                 by the TLS listener, so add [server.tls] (its certificate and key may be left \
                 out, and one will be generated)"
                    .to_string(),
            ));
        }

        // A **generated** placeholder is only honest when something will replace it. Without that,
        // a listener with nothing to serve fails every handshake that is not a challenge — hazard
        // 56's sibling — and the failure appears at connect time rather than at startup.
        if !any_acme {
            if let Some(tls) = &self.server.tls {
                if tls.certificate.is_none() && tls.key.is_none() {
                    return Err(Error::Config(
                        "server.tls.certificate and server.tls.key are both absent, and no ACME \
                         table will issue a certificate to replace a generated one; name a pair, \
                         or add [server.acme]"
                            .to_string(),
                    ));
                }
            }
        }

        if let Some(acme) = &self.server.acme {
            validate_acme_directory_table(
                "server.acme",
                acme.directory.as_deref(),
                acme.authority.is_some(),
            )?;
            validate_acme_challenge_and_eab(
                "server.acme",
                acme.challenge,
                acme.dns_hook.as_ref(),
                acme.dns_hook.as_ref(),
                acme.eab.as_ref(),
                acme.eab.as_ref(),
            )?;
            // Validated even when disabled, because the settings are still in force: a site that
            // inherits them inherits into a table that has to be well formed, and a bad `cache` or
            // `contact` would be reported at whatever point the site finally used it. The domains
            // rule is the exception — a disabled table issues for nothing, so an empty list is not
            // an error there, and refusing it would make "turn it off" impossible to write for a
            // deployment that never stated any.
            if acme.enabled && acme.domains.is_empty() {
                return Err(Error::Config(
                    "server.acme.domains is empty, so there is nothing to issue for; list the \
                     names the certificate must cover, or set server.acme.enabled = false"
                        .to_string(),
                ));
            }
            if acme.enabled {
                validate_acme_table(
                    "server.acme",
                    &acme.domains,
                    &acme.contact,
                    &acme.cache,
                    acme.challenge,
                )?;
            }
        }

        let mut claimed_names: BTreeMap<String, String> = BTreeMap::new();
        if let Some(acme) = &self.server.acme {
            if acme.enabled {
                for domain in &acme.domains {
                    claimed_names.insert(domain.clone(), "server.acme".to_string());
                }
            }
        }

        for (name, site) in &self.sites {
            let Some(acme) = &site.acme else { continue };
            let label = format!("sites.{name}.acme");
            // Checked for every site table, enabled or not: a disabled table's settings are still
            // inherited by nothing, but a contradictory or malformed authority is a mistake in the
            // file whether or not an order runs today.
            validate_acme_directory_table(
                &label,
                acme.directory.as_deref(),
                acme.authority.is_some(),
            )?;
            let resolved_challenge = acme.resolved_challenge(&self.server.acme);
            validate_acme_challenge_and_eab(
                &label,
                resolved_challenge,
                acme.dns_hook.as_ref(),
                acme.resolved_dns_hook(&self.server.acme),
                acme.eab.as_ref(),
                acme.resolved_eab(&self.server.acme),
            )?;

            // A site that names its own certificate has decided not to have one issued, so it
            // orders nothing and there is no second answer to refuse. Mechanically the two already
            // work together: `CertificateSet` gives such a site no generated placeholder, and an
            // issued certificate overwrites the named entry for the names it covers. Naming a pair
            // *and* asking for one is therefore how a deployment migrates from a certificate
            // another authority issued, serving it until ACME replaces it — which is exactly what
            // `[server.tls]` plus `[server.acme]` has always allowed. The two levels agree.
            //
            // An *absent* pair beside a site ACME table is the other half of the feature: the site
            // starts on a generated placeholder. Half a pair is still half a pair, and
            // `validate_tls` reports that.
            if !acme.issues() {
                continue;
            }

            let (names, dropped) = acme.resolve_domains(&site.hosts, resolved_challenge);
            if names.is_empty() {
                // The derivation found nothing it could put on a certificate. Reported with the
                // patterns that were left out, because "which names did I lose?" is the operator's
                // next question and the answer belongs in this message rather than in a log line.
                return Err(Error::Config(format!(
                    "{label} has no domains and none of sites.{name}.hosts can go on a certificate \
                     ({}); a wildcard needs challenge = \"dns-01\" and a dns_hook, so either set \
                     those or list the real names in {label}.domains",
                    dropped.join(", ")
                )));
            }
            for pattern in &dropped {
                // Logged rather than an error: the certificate simply does not cover that pattern,
                // which the operator may well have intended. It is worth saying out loud because
                // the symptom is a browser warning on a name this site answers to.
                tracing::warn!(
                    site = name,
                    pattern = pattern.as_str(),
                    "this site's ACME table derives its domains from hosts, and this wildcard \
                     pattern cannot be validated with the configured challenge: the site answers \
                     to that pattern and the certificate will not cover it"
                );
            }
            let cache = acme.resolved_cache(&self.server.acme);
            validate_acme_table(
                &label,
                &names,
                acme.resolved_contact(&self.server.acme),
                &cache,
                resolved_challenge,
            )?;

            // A name claimed by two ACME tables cannot be issued twice, and the failure it leads to
            // is invisible. A validation handshake carries only the SNI name, so the deployment's
            // source answers first and returns the *deployment's* challenge certificate — whose
            // `acmeIdentifier` commits to the deployment's key authorization while the site's
            // server is being asked for the site's. The site's order then fails validation on every
            // attempt, and all it can do is retry.
            //
            // Refused rather than warned about because a warning here is indistinguishable from the
            // noise of a first deployment, and because the two ways out are both one edit: drop the
            // name from the deployment's list, or state the site's names so they no longer overlap.
            for domain in &names {
                if let Some(other) = claimed_names.insert(domain.clone(), label.clone()) {
                    return Err(Error::Config(format!(
                        "{domain:?} is issued for by both {other} and {label}; one name belongs to \
                         one order, so remove it from one of them (a site that states its own \
                         `domains` no longer overlaps the deployment's)"
                    )));
                }
            }
        }

        Ok(())
    }
}

/// Check a table's `directory` and its exclusivity with `authority`.
///
/// One helper for the deployment's table and every site's, so a missing scheme or a `http://` URL
/// pointing off the loopback is refused with the same words wherever it was written.
fn validate_acme_directory_table(
    label: &str,
    directory: Option<&str>,
    has_authority: bool,
) -> Result<()> {
    let Some(directory) = directory else {
        return Ok(());
    };
    if has_authority {
        return Err(Error::Config(format!(
            "{label} sets both `authority` and `directory`; `authority` names a Let's Encrypt \
             endpoint and `directory` names a custom ACME directory — two answers to which CA to \
             talk to. Keep one, and remove the other"
        )));
    }
    validate_acme_directory(label, directory)
}

/// Validate a custom ACME directory URL.
///
/// Absolute `https://` only, with `http://` allowed solely for a loopback address (a local test CA
/// such as Pebble). The URL is parsed by hand rather than with a URL crate because the workspace
/// has none and this needs only the scheme, host and port: everything the ACME client needs is the
/// string itself.
fn validate_acme_directory(label: &str, directory: &str) -> Result<()> {
    let refuse = |reason: String| {
        Err(Error::Config(format!(
            "{label}.directory {directory:?} {reason}; give an absolute https:// URL, or \
             http:// only for a loopback address such as http://127.0.0.1:14000/dir"
        )))
    };
    if directory.is_empty() {
        return refuse("is empty".to_string());
    }
    if directory
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return refuse("contains whitespace or control characters".to_string());
    }
    let (scheme, rest) = if let Some(rest) = directory.strip_prefix("https://") {
        ("https", rest)
    } else if let Some(rest) = directory.strip_prefix("http://") {
        ("http", rest)
    } else {
        return refuse("is not an absolute URL with an `https://` scheme".to_string());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return refuse("has no host".to_string());
    }
    if authority.contains('@') {
        return refuse("carries credentials, which ACME directory URLs do not use".to_string());
    }
    let host: String;
    if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((inside, tail)) = bracketed.split_once(']') else {
            return refuse("has an unclosed IPv6 literal".to_string());
        };
        if inside.parse::<std::net::Ipv6Addr>().is_err() {
            return refuse(format!(
                "has {inside:?} inside brackets, which is not an IPv6 address"
            ));
        }
        if !tail.is_empty() {
            let Some(port) = tail.strip_prefix(':') else {
                return refuse("has text after the IPv6 literal".to_string());
            };
            if port.parse::<u16>().is_err() {
                return refuse(format!(
                    "has {port:?} as a port, which is not a port number"
                ));
            }
        }
        host = inside.to_string();
    } else {
        if authority.matches(':').count() > 1 {
            return refuse("has an unbracketed IPv6 literal".to_string());
        }
        let (name, port) = match authority.split_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (authority, None),
        };
        if name.is_empty() {
            return refuse("has no host".to_string());
        }
        if let Some(port) = port {
            if port.parse::<u16>().is_err() {
                return refuse(format!(
                    "has {port:?} as a port, which is not a port number"
                ));
            }
        }
        host = name.to_string();
    }
    if scheme == "http" {
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        if !loopback {
            return refuse(format!(
                "uses http:// for {host:?}, which is not a loopback address"
            ));
        }
    }
    Ok(())
}

/// Validate the challenge, DNS-01 hook and EAB settings of one ACME table.
///
/// `own_hook`/`own_eab` are settings written on *this* table; `resolved_hook`/`resolved_eab`
/// include values inherited from `[server.acme]`. `dns-01` requires a resolved hook (whichever
/// table supplies it); `tls-alpn-01` refuses a hook or EAB written on this table, because it
/// would never run there — an inherited value stays in force for the table that supplied it and
/// is not inherited into this table's orders. Structurally every resolved hook/EAB is validated,
/// so a site that inherits a malformed value fails by name too.
fn validate_acme_challenge_and_eab(
    label: &str,
    challenge: AcmeChallenge,
    own_hook: Option<&DnsHookConfig>,
    resolved_hook: Option<&DnsHookConfig>,
    own_eab: Option<&EabConfig>,
    resolved_eab: Option<&EabConfig>,
) -> Result<()> {
    if challenge.is_dns01() {
        if resolved_hook.is_none() {
            return Err(Error::Config(format!(
                "{label}.challenge is \"dns-01\", which needs a `dns_hook` command to publish and \
                 remove the _acme-challenge TXT records; add [server.acme.dns_hook] (or this \
                 table's own dns_hook), or use challenge = \"tls-alpn-01\""
            )));
        }
    } else if own_hook.is_some() {
        return Err(Error::Config(format!(
            "{label}.dns_hook is set but the challenge is tls-alpn-01, where no TXT record is \
             published and the hook would never run; set challenge = \"dns-01\" or remove dns_hook"
        )));
    }
    if let Some(hook) = resolved_hook {
        if hook.command.trim().is_empty() {
            return Err(Error::Config(format!(
                "{label}.dns_hook.command is empty; name the hook program that publishes and \
                 removes the TXT records"
            )));
        }
        crate::program::split_command(&hook.command)
            .map_err(|reason| Error::Config(format!("{label}.dns_hook.command: {reason}")))?;
        if hook.timeout.is_zero() {
            return Err(Error::Config(format!(
                "{label}.dns_hook.timeout is 0, so every hook invocation would fail before it \
                 could run; remove the key for the 60 second default"
            )));
        }
    }
    if !challenge.is_dns01() && own_eab.is_some() {
        return Err(Error::Config(format!(
            "{label}.eab is set but external account binding is supported only with \
             challenge = \"dns-01\" in this release; set challenge = \"dns-01\" and a dns_hook, \
             or remove eab"
        )));
    }
    if let Some(eab) = resolved_eab {
        validate_eab(label, eab)?;
    }
    Ok(())
}

/// Validate one EAB table structurally and decode an inline key.
fn validate_eab(label: &str, eab: &EabConfig) -> Result<()> {
    if eab.kid.trim().is_empty() {
        return Err(Error::Config(format!(
            "{label}.eab.kid is empty; give the external account identifier the CA issued"
        )));
    }
    match (&eab.hmac_key, &eab.hmac_key_file) {
        (Some(_), Some(_)) => Err(Error::Config(format!(
            "{label}.eab sets both `hmac_key` and `hmac_key_file`; give the key one way"
        ))),
        (None, None) => Err(Error::Config(format!(
            "{label}.eab has neither `hmac_key` nor `hmac_key_file`; give the HMAC key the CA \
             issued"
        ))),
        (Some(key), None) => {
            crate::config::decode_hmac_key(key)
                .map_err(|reason| Error::Config(format!("{label}.eab.hmac_key {reason}")))?;
            Ok(())
        }
        (None, Some(path)) => {
            if path.as_os_str().is_empty() {
                return Err(Error::Config(format!(
                    "{label}.eab.hmac_key_file is empty; name the file holding the base64url key"
                )));
            }
            Ok(())
        }
    }
}
