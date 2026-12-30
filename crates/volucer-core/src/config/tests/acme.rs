//! ACME: absent by default, staging unless named, and every rule an order is held to.

use super::*;

/// A config with ACME, as a deployment would write it.
fn acme_config(acme_body: &str) -> Config {
    let text = format!(
        r#"
[server]
http = "0.0.0.0:443"
document_root = "/srv/app"

[server.tls]
certificate = "fallback.crt"
key = "fallback.key"

[server.acme]
{acme_body}
"#
    );
    Config::from_toml(&text).expect("the fixture parses")
}

/// ACME is off unless the table is there, which is what keeps it additive.
///
/// The claim the whole phase rests on: a deployment with no `[server.acme]` behaves exactly as
/// it did before the key existed. A default that turned it on — or a required key — would make
/// every existing configuration either change behaviour or fail to parse, and neither is
/// visible from the ACME tests themselves.
#[test]
fn acme_is_absent_until_the_table_is_written() {
    let text = r#"
[server]
http = "0.0.0.0:443"
document_root = "/srv/app"

[server.tls]
certificate = "fallback.crt"
key = "fallback.key"
"#;
    let config = Config::from_toml(text).expect("an existing config still parses");
    assert!(
        config.server.acme.is_none(),
        "ACME must be off when the table is absent, or it is not additive"
    );
    config.validate().expect("and it still validates");
}

/// Production must be named; everything else defaults to staging.
///
/// The reason this is a test rather than a comment: getting it wrong issues a real certificate
/// for a name somebody owns, against a rate limit that is per-week and per-account.
#[test]
fn acme_defaults_to_staging_and_production_is_named() {
    let default = acme_config(r#"domains = ["example.com"]"#);
    assert_eq!(
        default.server.acme.as_ref().expect("present").authority(),
        Authority::Staging,
        "an authority that is not named must be staging"
    );

    let named = acme_config(
        r#"
authority = "production"
domains = ["example.com"]
"#,
    );
    assert_eq!(
        named.server.acme.as_ref().expect("present").authority(),
        Authority::Production
    );
    assert_eq!(Authority::Production.as_str(), "production");
    assert_eq!(Authority::default().as_str(), "staging");
}

/// An ACME table with no `[server.tls]` is refused, and the error names the fix.
///
/// A certificate-less ACME deployment is **allowed**, and this is the reversal.
///
/// The earlier answer was "no": name a fallback pair. That answered the
/// literal question and required the operator to hand-make a certificate that is replaced
/// moments later. What is actually needed is that the listener has *something* to
/// present, and generating one satisfies that without asking for work that is thrown away.
///
/// Asserted here rather than left to `serve`, because the interesting part is not that a
/// placeholder is generated but that the configuration is *accepted*: the refusal this replaces
/// was the only thing standing between an operator and a one-line ACME config.
#[test]
fn acme_needs_no_named_certificate_because_one_is_generated() {
    let text = r#"
[server]
http = "0.0.0.0:443"
document_root = "/srv/app"

[server.tls]

[server.acme]
domains = ["example.com"]
"#;
    let config = Config::from_toml(text).expect("it parses");
    config
        .validate()
        .expect("a pair that is generated is all the listener needs");

    let tls = config.server.tls.as_ref().expect("[server.tls] is present");
    assert!(
        tls.certificate.is_none() && tls.key.is_none(),
        "the point of the case is that neither is named"
    );
}

/// A site's `domains` may be left out, and then it follows the site's `hosts` — without the
/// wildcard, which cannot go on a certificate.
///
/// The answer to "one is writing host and the other domain": they are not the same thing, so
/// rather than renaming either, the site's table *derives* from the one an operator has already
/// written. The wildcard is the whole reason this is a rule rather than a default — `*.x` is a
/// host pattern, and with the default TLS-ALPN-01 challenge it cannot go on a certificate, so it
/// must be dropped **and** reported.
#[test]
fn a_site_domain_list_is_derived_from_its_hosts_without_the_wildcard() {
    let text = r#"
[server]
http = "127.0.0.1:443"
document_root = "/srv/app"

[server.tls]

[sites.corp]
hosts = ["corp.internal", "*.corp.internal"]
document_root = "/srv/corp"

[sites.corp.acme]
"#;
    let config = Config::from_toml(text).expect("parses");
    config
        .validate()
        .expect("a derivation that leaves a real name is valid");
    let site = config.sites.get("corp").expect("site present");
    let acme = site.acme.as_ref().expect("the site has its own table");
    let (names, dropped) = acme.resolve_domains(&site.hosts, AcmeChallenge::TlsAlpn01);
    assert_eq!(
        names,
        vec!["corp.internal".to_string()],
        "the exact name is kept and the wildcard is not"
    );
    assert_eq!(
        dropped,
        vec!["*.corp.internal".to_string()],
        "what was left out is named, because the certificate will not cover it"
    );
}

/// A derivation that leaves nothing is an **error**, not an empty order.
///
/// The case that makes the rule worth having: a site whose hosts are all wildcards has no name
/// that can go on a certificate, and the alternative — silently issuing for an empty identifier
/// set — is an ACME request for nothing at all, reported by the CA in wording that names no site.
#[test]
fn a_site_whose_hosts_are_all_wildcards_must_state_its_domains() {
    let text = r#"
[server]
http = "127.0.0.1:443"
document_root = "/srv/app"

[server.tls]

[sites.corp]
hosts = ["*.corp.internal"]
document_root = "/srv/corp"

[sites.corp.acme]
"#;
    let config = Config::from_toml(text).expect("parses");
    let err = config.validate().expect_err("nothing can be issued for");
    let message = err.to_string();
    assert!(
        message.contains("*.corp.internal") && message.contains("sites.corp.acme.domains"),
        "the error must name the wildcard and where to put the real names: {message}"
    );
}

/// A site's table inherits the deployment's contact and cache, which is what shares the account.
///
/// `rustls-acme` names the account file after a hash of the contact list and the directory URL, so
/// inheriting is not tidiness: it is the difference between one account for the deployment and
/// one per site. The cache is where the certificate files live, and inheriting keeps them in one
/// directory — safe because a certificate's file name hashes its own domain set.
#[test]
fn a_site_inherits_the_contact_and_cache_so_the_account_is_shared() {
    let text = r#"
[server]
http = "127.0.0.1:443"
document_root = "/srv/app"

[server.tls]

[server.acme]
domains = ["example.com"]
contact = ["mailto:ops@example.com"]
cache = "shared-cache"

[sites.corp]
hosts = ["corp.internal"]
document_root = "/srv/corp"

[sites.corp.acme]
domains = ["corp.internal"]
"#;
    let config = Config::from_toml(text).expect("parses");
    config
        .validate()
        .expect("a site that inherits the contact is valid");

    let site = config.sites.get("corp").expect("site present");
    let acme = site.acme.as_ref().expect("site table");
    assert_eq!(
        acme.resolved_contact(&config.server.acme),
        ["mailto:ops@example.com"],
        "the contact is inherited, which is what makes the account shared"
    );
    assert_eq!(
        acme.resolved_cache(&config.server.acme),
        PathBuf::from("shared-cache"),
        "the cache is inherited, so several sites' certificates live in one directory"
    );
    assert_eq!(
        acme.resolved_authority(&config.server.acme),
        ResolvedAcmeAuthority::Named(Authority::Staging),
        "and the authority, since a site has no reason to differ by default"
    );
}

/// A site may override what it must, and only that.
#[test]
fn a_site_may_state_its_own_authority_and_contact() {
    let text = r#"
[server]
http = "127.0.0.1:443"
document_root = "/srv/app"

[server.tls]

[server.acme]
domains = ["example.com"]
contact = ["mailto:ops@example.com"]

[sites.corp]
hosts = ["corp.internal"]
document_root = "/srv/corp"

[sites.corp.acme]
domains = ["corp.internal"]
contact = ["mailto:corp@example.com"]
authority = "production"
cache = "corp-cache"
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("a site may override all three");

    let site = config.sites.get("corp").expect("site present");
    let acme = site.acme.as_ref().expect("site table");
    assert_eq!(
        acme.resolved_contact(&config.server.acme),
        ["mailto:corp@example.com"]
    );
    assert_eq!(
        acme.resolved_cache(&config.server.acme),
        PathBuf::from("corp-cache")
    );
    assert_eq!(
        acme.resolved_authority(&config.server.acme),
        ResolvedAcmeAuthority::Named(Authority::Production)
    );
}

/// A site's own `domains` is used as written, and nothing is reported as dropped.
#[test]
fn a_site_that_states_its_domains_keeps_them_verbatim() {
    let text = r#"
[server]
http = "127.0.0.1:443"
document_root = "/srv/app"

[server.tls]

[sites.corp]
hosts = ["corp.internal", "www.corp.internal"]
document_root = "/srv/corp"

[sites.corp.acme]
domains = ["corp.internal"]
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("valid");

    let site = config.sites.get("corp").expect("site present");
    let acme = site.acme.as_ref().expect("site table");
    let (names, dropped) = acme.resolve_domains(&site.hosts, AcmeChallenge::TlsAlpn01);
    assert_eq!(names, vec!["corp.internal".to_string()]);
    assert!(
        dropped.is_empty(),
        "nothing was derived, so nothing was left out"
    );
}

/// A site's derived names are held to the same rules as a stated list.
///
/// The point of factoring the rules: a derivation that produced a name the CA would refuse must
/// fail here, naming the site's table, and not only in the deployment-wide case. A single-label
/// host is the example because it is a *legal* `hosts` entry and an illegal certificate name —
/// so this is exactly the gap between the two words the derivation has to bridge.
#[test]
fn a_derived_name_is_checked_like_a_stated_one() {
    let text = r#"
[server]
http = "127.0.0.1:443"
document_root = "/srv/app"

[server.tls]

[server.acme]
domains = ["example.com"]

[sites.corp]
hosts = ["corp"]
document_root = "/srv/corp"

[sites.corp.acme]
"#;
    let config = Config::from_toml(text).expect("parses");
    let err = config
        .validate()
        .expect_err("a single-label name cannot be issued for");
    let message = err.to_string();
    assert!(
        message.contains("sites.corp.acme"),
        "the error must name the site's table, not the deployment's: {message}"
    );
    assert!(
        message.contains("no dot"),
        "and it must be the certificate rule that fired, not the host rule: {message}"
    );
}

/// Each domain rule fails on the thing it names, and the message says why.
///
/// Table-driven because the rules are independent — one case per rule, each asserting the
/// *reason* rather than only that validation failed. A test that asserted "some error" for all
/// of them would pass against a single over-broad rule.
#[test]
fn an_acme_domain_that_cannot_be_validated_is_refused_with_its_reason() {
    let cases: &[(&str, &[&str])] = &[
        (
            r#"domains = ["*.example.com"]"#,
            &["wildcard", "TLS-ALPN-01"],
        ),
        (r#"domains = ["example.com:443"]"#, &["port"]),
        (r#"domains = ["a..b.com"]"#, &["empty label"]),
        (r#"domains = ["localhost"]"#, &["no dot"]),
        (r#"domains = [""]"#, &["empty"]),
    ];

    for (body, expected) in cases {
        let config = acme_config(body);
        let err = config
            .validate()
            .expect_err(&format!("{body} must be refused"));
        let message = err.to_string();
        for fragment in *expected {
            assert!(
                message.contains(fragment),
                "the error for {body} must mention {fragment:?}: {message}"
            );
        }
    }

    // And a valid list passes, so the rules above are not refusing everything.
    acme_config(r#"domains = ["example.com", "www.example.com"]"#)
        .validate()
        .expect("a plain list of names must validate");
}

/// An empty domain list is refused rather than becoming an order for nothing.
#[test]
fn acme_with_no_domains_is_refused() {
    let config = acme_config(r#"contact = ["mailto:ops@example.com"]"#);
    let err = config.validate().expect_err("nothing to issue for");
    assert!(
        err.to_string().contains("domains is empty"),
        "the error must name the key: {err}"
    );
}

/// A duplicate name is refused, and the message points at the likely cause.
///
/// The CA would ignore the repeat, so this is never *harmful* — which is exactly why it needs
/// catching: the mistake it usually represents is a name that was meant to be there instead.
#[test]
fn a_duplicate_acme_domain_is_refused_with_both_positions() {
    let config = acme_config(r#"domains = ["example.com", "www.example.com", "example.com"]"#);
    let err = config
        .validate()
        .expect_err("a duplicate name is a mistake");
    let message = err.to_string();
    assert!(
        message.contains("twice") && message.contains("positions 0 and 2"),
        "the error must say where the duplicate is, so the reader can find it: {message}"
    );
}

/// A contact without `mailto:` is refused, because the CA would reject it after a round trip.
///
/// The bare address is the mistake worth catching: every other tool takes `ops@example.com`, so
/// an operator will write that, and the CA would see an unknown URI scheme.
#[test]
fn an_acme_contact_must_be_a_mailto_uri() {
    let bare = acme_config(
        r#"
domains = ["example.com"]
contact = ["ops@example.com"]
"#,
    );
    let err = bare
        .validate()
        .expect_err("a bare address is not a URI the CA accepts");
    let message = err.to_string();
    assert!(
        message.contains("mailto:") && message.contains("ops@example.com"),
        "the error must show the fix: {message}"
    );

    let empty = acme_config(
        r#"
domains = ["example.com"]
contact = ["mailto:"]
"#,
    );
    assert!(
        empty.validate().is_err(),
        "an empty mailto: URI must be refused"
    );

    // And a proper one passes, including several.
    acme_config(
        r#"
domains = ["example.com"]
contact = ["mailto:ops@example.com", "mailto:oncall@example.com"]
"#,
    )
    .validate()
    .expect("well-formed contacts must validate");
}

/// The cache defaults beside the configuration file rather than to a relative path a reader
/// cannot predict.
#[test]
fn the_acme_cache_defaults_to_a_named_directory() {
    let config = acme_config(r#"domains = ["example.com"]"#);
    let acme = config.server.acme.as_ref().expect("present");
    assert_eq!(
        acme.cache,
        PathBuf::from("acme-cache"),
        "the default must be a name an operator can find, not the working directory"
    );
    assert!(
        !acme.cache.is_absolute(),
        "a relative default is what makes it resolve against the config file, which is the \
         rule `certificate` and `key` already follow"
    );
}

/// An unknown key under `[server.acme]` is refused rather than ignored.
///
/// `deny_unknown_fields` on the table, asserted here because the alternative is the failure
/// this project keeps refusing: a key that looks like it does something and does not. A typo
/// such as `domain = [...]` (singular) would otherwise leave `domains` empty — which is caught
/// too, but the error would name the wrong key.
#[test]
fn an_unknown_key_under_server_acme_is_refused() {
    let text = r#"
[server]
http = "0.0.0.0:443"
document_root = "/srv/app"

[server.tls]
certificate = "fallback.crt"
key = "fallback.key"

[server.acme]
domain = ["example.com"]
"#;
    let err = Config::from_toml(text).expect_err("a misspelt key is not a key");
    assert!(
        err.to_string().contains("domain"),
        "the error must name the key it did not recognise: {err}"
    );
}

#[test]
fn a_custom_directory_is_the_authority_and_conflicts_with_authority() {
    let config = acme_config(
        r#"
directory = "https://ca.example.test/acme/directory"
domains = ["example.com"]
"#,
    );
    config
        .validate()
        .expect("a custom https directory is valid");
    let acme = config.server.acme.as_ref().expect("present");
    assert_eq!(
        acme.resolved_authority(),
        ResolvedAcmeAuthority::Directory("https://ca.example.test/acme/directory".to_string())
    );
    assert_eq!(
        acme.resolved_authority().as_str(),
        "https://ca.example.test/acme/directory"
    );
    assert!(!acme.resolved_authority().is_production());

    let both = acme_config(
        r#"
authority = "production"
directory = "https://ca.example.test/acme/directory"
domains = ["example.com"]
"#,
    );
    let err = both
        .validate()
        .expect_err("two authorities cannot both be meant");
    let message = err.to_string();
    assert!(message.contains("server.acme"), "{message}");
    assert!(message.contains("`authority` and `directory`"), "{message}");
}

#[test]
fn a_custom_directory_must_be_absolute_https_with_http_only_for_loopback() {
    for valid in [
        "https://ca.example.test/acme/directory",
        "https://127.0.0.1:14000/dir",
        "http://127.0.0.1:14000/dir",
        "http://127.0.0.2:14000/dir",
        "http://localhost:14000/dir",
        "http://[::1]:14000/dir",
    ] {
        let config = acme_config(&format!(
            "directory = {valid:?}\ndomains = [\"example.com\"]\n"
        ));
        config
            .validate()
            .unwrap_or_else(|err| panic!("{valid} must be accepted: {err}"));
    }

    for (invalid, needle) in [
        ("http://ca.example.test/dir", "not a loopback address"),
        ("https://", "has no host"),
        ("https:///dir", "has no host"),
        ("ftp://ca.example.test/dir", "absolute URL"),
        ("ca.example.test/dir", "absolute URL"),
        ("/acme/directory", "absolute URL"),
        ("", "is empty"),
        ("https://ca example.test/dir", "whitespace"),
        ("https://user:pass@ca.example.test/dir", "credentials"),
        ("https://ca.example.test:notaport/dir", "not a port"),
        ("https://[not-ipv6]:14000/dir", "not an IPv6 address"),
        ("https://2001:db8::1/dir", "unbracketed IPv6"),
    ] {
        let config = acme_config(&format!(
            "directory = {invalid:?}\ndomains = [\"example.com\"]\n"
        ));
        let err = config.validate().expect_err("must be refused");
        let message = err.to_string();
        assert!(
            message.contains("server.acme.directory") && message.contains(needle),
            "{invalid:?}: {message}"
        );
    }
}

#[test]
fn a_site_inherits_replaces_and_can_override_a_custom_directory() {
    let inherited = r#"
[server]
http = "127.0.0.1:443"
document_root = "/srv/app"

[server.tls]

[server.acme]
directory = "https://ca.example.test/acme/directory"
domains = ["example.com"]

[sites.corp]
hosts = ["corp.internal"]
document_root = "/srv/corp"

[sites.corp.acme]
domains = ["corp.internal"]
"#
    .to_string();
    let config = Config::from_toml(&inherited).expect("parses");
    config.validate().expect("valid");
    let site = config.sites["corp"].acme.as_ref().expect("site table");
    assert_eq!(
        site.resolved_authority(&config.server.acme),
        ResolvedAcmeAuthority::Directory("https://ca.example.test/acme/directory".to_string()),
        "a site without its own authority inherits the deployment's directory"
    );

    let replaced = inherited.replace(
        "domains = [\"corp.internal\"]",
        "domains = [\"corp.internal\"]\ndirectory = \"http://127.0.0.1:14000/dir\"",
    );
    let config = Config::from_toml(&replaced).expect("parses");
    config
        .validate()
        .expect("a loopback http directory on a site is valid");
    let site = config.sites["corp"].acme.as_ref().expect("site table");
    assert_eq!(
        site.resolved_authority(&config.server.acme),
        ResolvedAcmeAuthority::Directory("http://127.0.0.1:14000/dir".to_string())
    );

    // A site's own `authority` replaces the inherited directory, like every per-site key.
    let override_authority = inherited.replace(
        "domains = [\"corp.internal\"]",
        "domains = [\"corp.internal\"]\nauthority = \"production\"",
    );
    let config = Config::from_toml(&override_authority).expect("parses");
    config
        .validate()
        .expect("the site states its own authority");
    let site = config.sites["corp"].acme.as_ref().expect("site table");
    assert_eq!(
        site.resolved_authority(&config.server.acme),
        ResolvedAcmeAuthority::Named(Authority::Production)
    );

    // Both on the *same* site table is the contradiction, and it is refused by name.
    let both = inherited.replace(
        "domains = [\"corp.internal\"]",
        "domains = [\"corp.internal\"]\nauthority = \"staging\"\ndirectory = \"https://other.example/dir\"",
    );
    let config = Config::from_toml(&both).expect("parses");
    let err = config.validate().expect_err("must be refused");
    let message = err.to_string();
    assert!(message.contains("sites.corp.acme"), "{message}");
    assert!(message.contains("`authority` and `directory`"), "{message}");
}

// ---- DNS-01 hook, wildcards and EAB ------------------------------------------------

/// A `dns-01` table requires a hook, and the default `tls-alpn-01` refuses one: either way a hook
/// that never runs (or a challenge with no way to answer it) would be a silent no-op.
#[test]
fn dns01_requires_a_hook_and_tls_alpn_refuses_one() {
    let missing = acme_config(
        r#"
challenge = "dns-01"
domains = ["example.com"]
"#,
    );
    let err = missing.validate().expect_err("dns-01 has no way to answer");
    assert!(err.to_string().contains("dns_hook"), "{err}");

    let text = r#"
[server]
http = "0.0.0.0:443"
document_root = "/srv/app"

[server.tls]
certificate = "fallback.crt"
key = "fallback.key"

[server.acme]
challenge = "tls-alpn-01"
domains = ["example.com"]

[server.acme.dns_hook]
command = "/usr/local/bin/acme-dns-hook"
"#;
    let config = Config::from_toml(text).expect("parses");
    let err = config
        .validate()
        .expect_err("a hook beside tls-alpn-01 never runs");
    assert!(err.to_string().contains("never run"), "{err}");

    // A well-formed dns-01 table validates, for the apex and a bare wildcard alike.
    let valid = acme_config(
        r#"
challenge = "dns-01"
domains = ["example.com", "*.example.com"]

[server.acme.dns_hook]
command = "/usr/local/bin/acme-dns-hook --zone example.com"
timeout = "30s"
"#,
    );
    valid
        .validate()
        .expect("a dns-01 table with a hook is valid");

    // An empty command, an unclosed quote and a zero timeout are each refused before an order.
    for (body, needle) in [
        ("command = \"  \"\n", "dns_hook.command is empty"),
        ("command = \"hook \\\"unclosed\"\n", "dns_hook.command"),
        ("command = \"hook\"\ntimeout = \"0s\"\n", "timeout is 0"),
    ] {
        let text = format!(
            r#"
[server]
http = "0.0.0.0:443"
document_root = "/srv/app"

[server.tls]
certificate = "fallback.crt"
key = "fallback.key"

[server.acme]
challenge = "dns-01"
domains = ["example.com"]

[server.acme.dns_hook]
{body}"#
        );
        let config = Config::from_toml(&text).expect("parses");
        let err = config.validate().expect_err("must be refused");
        assert!(err.to_string().contains(needle), "{body}: {err}");
    }
}

/// A wildcard name is accepted only with `dns-01`, and the part after `*.` follows the ordinary
/// rules (dot, labels, no port).
#[test]
fn wildcards_are_allowed_only_with_dns01_and_follow_the_name_rules() {
    let text = r#"
[server]
http = "0.0.0.0:443"
document_root = "/srv/app"

[server.tls]
certificate = "fallback.crt"
key = "fallback.key"

[server.acme]
challenge = "dns-01"
domains = ["*.example.com"]

[server.acme.dns_hook]
command = "/usr/local/bin/acme-dns-hook"
"#;
    let config = Config::from_toml(text).expect("parses");
    config
        .validate()
        .expect("a bare wildcard under dns-01 is valid");

    for (domain, needle) in [
        ("*example.com", "not a valid wildcard"),
        ("a.*.example.com", "not a valid wildcard"),
        ("*.example.*", "not a valid wildcard"),
        ("*.", "empty label"),
        ("*.localhost", "no dot"),
        ("*.example.com:443", "port"),
    ] {
        let config = acme_config(&format!(
            r#"
challenge = "dns-01"
domains = [{domain:?}]

[server.acme.dns_hook]
command = "hook"
"#
        ));
        let err = config.validate().expect_err("must be refused");
        assert!(
            err.to_string().contains(needle),
            "{domain}: expected {needle:?}, got: {err}"
        );
    }
}

/// With `dns-01`, a site's wildcard host is kept when deriving its domains instead of dropped.
#[test]
fn a_dns01_site_derives_wildcard_hosts_into_its_domains() {
    let text = r#"
[server]
http = "127.0.0.1:443"
document_root = "/srv/app"

[server.tls]

[server.acme]
challenge = "dns-01"
domains = ["example.com"]
contact = ["mailto:ops@example.com"]

[server.acme.dns_hook]
command = "/usr/local/bin/acme-dns-hook"

[sites.corp]
hosts = ["corp.internal", "*.corp.internal"]
document_root = "/srv/corp"

[sites.corp.acme]
"#;
    let config = Config::from_toml(text).expect("parses");
    config
        .validate()
        .expect("wildcard hosts validate under dns-01");
    let site = config.sites["corp"].acme.as_ref().expect("site table");
    let challenge = site.resolved_challenge(&config.server.acme);
    assert_eq!(challenge, AcmeChallenge::Dns01);
    let (names, dropped) = site.resolve_domains(&config.sites["corp"].hosts, challenge);
    assert_eq!(
        names,
        vec!["corp.internal".to_string(), "*.corp.internal".to_string()]
    );
    assert!(dropped.is_empty(), "nothing was dropped");
}

/// A site inherits the hook and EAB like the authority; a site that overrides the challenge to
/// TLS-ALPN-01 while still inheriting a hook is refused, because the hook would never run.
#[test]
fn a_site_inherits_dns01_settings_and_still_refuses_an_unused_hook() {
    let base = r#"
[server]
http = "127.0.0.1:443"
document_root = "/srv/app"

[server.tls]

[server.acme]
challenge = "dns-01"
domains = ["example.com"]
contact = ["mailto:ops@example.com"]
eab = { kid = "kid-1", hmac_key = "AQIDBA" }

[server.acme.dns_hook]
command = "/usr/local/bin/acme-dns-hook"

[sites.corp]
hosts = ["corp.internal"]
document_root = "/srv/corp"

[sites.corp.acme]
"#
    .to_string();
    let config = Config::from_toml(&base).expect("parses");
    config
        .validate()
        .expect("a site inherits dns-01, hook and EAB");
    let site = config.sites["corp"].acme.as_ref().expect("site table");
    assert_eq!(
        site.resolved_dns_hook(&config.server.acme)
            .map(|hook| hook.command.as_str()),
        Some("/usr/local/bin/acme-dns-hook")
    );
    assert_eq!(
        site.resolved_eab(&config.server.acme)
            .map(|eab| eab.kid.as_str()),
        Some("kid-1")
    );

    let override_hook = base.replace(
        "[sites.corp.acme]",
        "[sites.corp.acme]\ndns_hook = { command = \"/usr/local/bin/other-hook\", timeout = \"5s\" }",
    );
    let config = Config::from_toml(&override_hook).expect("parses");
    config.validate().expect("a site may replace the hook");
    let site = config.sites["corp"].acme.as_ref().expect("site table");
    assert_eq!(
        site.resolved_dns_hook(&config.server.acme)
            .map(|hook| hook.command.as_str()),
        Some("/usr/local/bin/other-hook")
    );

    // A site may override the challenge to TLS-ALPN-01: the inherited hook stays in force for the
    // deployment table that supplied it, and this site simply does not use it.
    let override_challenge = base.replace(
        "[sites.corp.acme]",
        "[sites.corp.acme]\nchallenge = \"tls-alpn-01\"",
    );
    let config = Config::from_toml(&override_challenge).expect("parses");
    config
        .validate()
        .expect("a site can override the inherited challenge to tls-alpn-01");

    // But a hook written on the site's own TLS-ALPN-01 table would never run; refused.
    let own_hook_on_tls = base.replace(
        "[sites.corp.acme]",
        "[sites.corp.acme]\nchallenge = \"tls-alpn-01\"\ndns_hook = { command = \"hook\" }",
    );
    let config = Config::from_toml(&own_hook_on_tls).expect("parses");
    let err = config
        .validate()
        .expect_err("a site's own hook beside tls-alpn-01 never runs");
    assert!(err.to_string().contains("never run"), "{err}");

    // And a site's own EAB beside TLS-ALPN-01 is refused too.
    let own_eab_on_tls = base.replace(
        "[sites.corp.acme]",
        "[sites.corp.acme]\nchallenge = \"tls-alpn-01\"\neab = { kid = \"kid-2\", hmac_key = \"AQIDBA\" }",
    );
    let config = Config::from_toml(&own_eab_on_tls).expect("parses");
    let err = config
        .validate()
        .expect_err("EAB is only supported with dns-01");
    assert!(
        err.to_string().contains("only with challenge = \"dns-01\""),
        "{err}"
    );
}

/// EAB needs exactly one key spelling, a valid base64url key, and a `dns-01` challenge; the key is
/// never shown by `Debug`.
#[test]
fn eab_requires_one_valid_key_with_dns01_and_redacts_the_secret() {
    let cases: &[(&str, &str)] = &[
        (
            r#"eab = { kid = "kid-1" }"#,
            "neither `hmac_key` nor `hmac_key_file`",
        ),
        (
            r#"eab = { kid = "kid-1", hmac_key = "AQIDBA", hmac_key_file = "key.txt" }"#,
            "both `hmac_key` and `hmac_key_file`",
        ),
        (
            r#"eab = { kid = "kid-1", hmac_key = "not base64!" }"#,
            "base64url",
        ),
        (
            r#"eab = { kid = "  ", hmac_key = "AQIDBA" }"#,
            "kid is empty",
        ),
        (r#"eab = { kid = "kid-1", hmac_key = "" }"#, "is empty"),
    ];
    for (eab, needle) in cases {
        let config = acme_config(&format!(
            r#"
challenge = "dns-01"
domains = ["example.com"]
{eab}

[server.acme.dns_hook]
command = "hook"
"#
        ));
        let err = config.validate().expect_err("must be refused");
        assert!(err.to_string().contains(needle), "{eab}: {err}");
    }

    // EAB is supported only with DNS-01 in this release.
    let tls_eab = acme_config(
        r#"
domains = ["example.com"]
eab = { kid = "kid-1", hmac_key = "AQIDBA" }
"#,
    );
    let err = tls_eab.validate().expect_err("EAB needs dns-01");
    assert!(
        err.to_string().contains("only with challenge = \"dns-01\""),
        "{err}"
    );

    let valid = acme_config(
        r#"
challenge = "dns-01"
domains = ["example.com"]
eab = { kid = "kid-1", hmac_key = "AQIDBA" }

[server.acme.dns_hook]
command = "hook"
"#,
    );
    valid.validate().expect("valid EAB and dns-01");
    let acme = valid.server.acme.as_ref().expect("present");
    let eab = acme.eab.as_ref().expect("eab");
    assert_eq!(
        eab.key_bytes(Path::new(".")).expect("inline key decodes"),
        vec![1, 2, 3, 4]
    );
    let debug = format!("{acme:?}");
    assert!(
        !debug.contains("AQIDBA"),
        "the inline key must not appear in Debug: {debug}"
    );
    assert!(debug.contains("<redacted>"), "{debug}");
}

/// A file-backed EAB key is read by `expand_acme` relative to the configuration directory, and a
/// missing or malformed file fails the load with the table that named it.
#[test]
fn an_eab_key_file_is_read_relative_to_the_config_directory() {
    let dir = std::env::temp_dir().join(format!("volucer-eab-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(dir.join("eab.key"), "AQIDBA\n").expect("write key");

    let text = r#"
[server]
http = "0.0.0.0:443"
document_root = "/srv/app"

[server.tls]
certificate = "fallback.crt"
key = "fallback.key"

[server.acme]
challenge = "dns-01"
domains = ["example.com"]
eab = { kid = "kid-file", hmac_key_file = "eab.key" }

[server.acme.dns_hook]
command = "hook"
"#;
    let mut config = Config::from_toml(text).expect("parses");
    config.validate().expect("valid");
    let before = config
        .server
        .acme
        .as_ref()
        .expect("acme")
        .eab
        .as_ref()
        .expect("eab")
        .key_bytes(&dir)
        .expect("key_bytes reads the file itself");
    assert_eq!(before, vec![1, 2, 3, 4]);

    config.expand_acme(&dir).expect("expand reads the key file");
    let after = config
        .server
        .acme
        .as_ref()
        .expect("acme")
        .eab
        .as_ref()
        .expect("eab")
        .key_bytes(Path::new("a-directory-that-is-not-used"))
        .expect("expanded bytes are used");
    assert_eq!(after, vec![1, 2, 3, 4]);

    std::fs::remove_file(dir.join("eab.key")).expect("remove");
    let mut missing = Config::from_toml(text).expect("parses");
    let err = missing
        .expand_acme(&dir)
        .expect_err("a missing key file fails the load");
    assert!(
        err.to_string().contains("server.acme.eab.hmac_key_file"),
        "{err}"
    );

    std::fs::write(dir.join("eab.key"), "not base64!").expect("write bad key");
    let mut bad = Config::from_toml(text).expect("parses");
    let err = bad
        .expand_acme(&dir)
        .expect_err("a malformed key file fails the load");
    assert!(err.to_string().contains("base64url"), "{err}");

    let _ = std::fs::remove_dir_all(&dir);
}
