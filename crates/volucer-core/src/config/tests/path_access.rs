//! `[server.path_access]` and `[sites.<name>.path_access]`.

use std::path::Path;

use super::*;
use crate::sites::Sites;

const SERVER: &str = "[server]\nhttp = \"127.0.0.1:8080\"\nstatic_files = true\n";

fn parse(text: &str) -> Config {
    Config::from_toml(text).expect("parses")
}

/// Whether `address` may have `path` on `host`.
fn admits(sites: &Sites, host: &str, path: &str, address: &str) -> bool {
    let site = sites.resolve_str(host);
    site.path_access.as_ref().is_none_or(|access| {
        !access.covers_any(path, &[], &site.script_extensions)
            || access
                .refusal(Some(address.parse().expect("an address")))
                .is_none()
    })
}

fn refusal_of(text: &str) -> String {
    parse(text)
        .validate()
        .expect_err("must be refused")
        .to_string()
}

#[test]
fn a_site_inherits_replaces_or_turns_off_the_servers_table() {
    let config = parse(&format!(
        "{SERVER}\n[server.path_access]\ndefault = \"deny\"\npaths = [\"/admin\"]\n\
         rules = [{{ action = \"allow\", range = \"10.0.0.0/8\" }}]\n\n\
         [sites.plain]\nhosts = [\"plain.test\"]\ndocument_root = \"/srv/plain\"\n\n\
         [sites.open]\nhosts = [\"open.test\"]\ndocument_root = \"/srv/open\"\n\
         path_access = false\n\n\
         [sites.own]\nhosts = [\"own.test\"]\ndocument_root = \"/srv/own\"\n\n\
         [sites.own.path_access]\n\
         rules = [{{ action = \"deny\", range = \"192.0.2.0/24\" }}]\n"
    ));
    config.validate().expect("valid");
    let sites = Sites::from_config(&config, Path::new("/srv/default"));

    for host in ["unknown.test", "plain.test"] {
        assert!(admits(&sites, host, "/admin", "10.1.2.3"), "{host}");
        assert!(!admits(&sites, host, "/admin", "192.0.2.1"), "{host}");
        assert!(!admits(&sites, host, "/%41dmin", "192.0.2.1"), "{host}");
        assert!(admits(&sites, host, "/", "192.0.2.1"), "{host}");
    }
    assert!(admits(&sites, "open.test", "/admin", "192.0.2.1"));
    // Replaced as a whole: the server's paths and default are not this site's.
    assert!(!admits(&sites, "own.test", "/", "192.0.2.1"));
    assert!(admits(&sites, "own.test", "/admin", "203.0.113.1"));
}

#[test]
fn a_table_that_refuses_nobody_is_not_accepted() {
    // The forgotten `default = "deny"`.
    let err = refusal_of(&format!(
        "{SERVER}\n[server.path_access]\n\
         rules = [{{ action = \"allow\", range = \"10.0.0.0/8\" }}]\n"
    ));
    assert!(err.contains("refuses nobody"), "{err}");
    let err = refusal_of(&format!(
        "{SERVER}\n[server.path_access]\npaths = [\"/a\"]\n"
    ));
    assert!(err.contains("refuses nobody"), "{err}");
    // Refusing everybody is a thing one may want for a path.
    parse(&format!(
        "{SERVER}\n[server.path_access]\ndefault = \"deny\"\npaths = [\"/internal\"]\n"
    ))
    .validate()
    .expect("valid");
}

#[test]
fn a_bad_table_is_named() {
    let err = refusal_of(&format!(
        "{SERVER}\n[sites.a]\nhosts = [\"a.test\"]\ndocument_root = \"/srv/a\"\n\n\
         [sites.a.path_access]\ndefault = \"deny\"\n\
         rules = [{{ action = \"allow\", range = \"nonsense\" }}]\n"
    ));
    assert!(err.contains("sites.a.path_access"), "{err}");

    let err = Config::from_toml(&format!("{SERVER}path_access = true\n"))
        .expect_err("true is refused")
        .to_string();
    assert!(err.contains("turns nothing on"), "{err}");

    let err = Config::from_toml(&format!("{SERVER}\n[server.path_access]\nrule = []\n"))
        .expect_err("a misspelled key is refused")
        .to_string();
    assert!(err.contains("rule"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_unix_http_socket_has_no_address_to_judge() {
    let err = refusal_of(
        "[server]\nhttp = \"unix:/run/volucer.sock\"\n\n[server.path_access]\n\
         rules = [{ action = \"deny\", range = \"10.0.0.0/8\" }]\n",
    );
    assert!(err.contains("unix"), "{err}");
}
