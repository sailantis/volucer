//! `[server.headers]` and `[sites.<name>.headers]`.

use std::path::Path;

use super::*;
use crate::sites::Sites;
use crate::HeaderRule;

const SERVER: &str = "[server]\nhttp = \"127.0.0.1:8080\"\nstatic_files = true\n";

#[test]
fn a_sites_table_is_laid_over_the_servers_header_by_header() {
    let config = Config::from_toml(&format!(
        "{SERVER}\n[server.headers]\nset = {{ \"X-Frame-Options\" = \"DENY\" }}\n\
         remove = [\"X-Powered-By\"]\n\n\
         [sites.a]\nhosts = [\"a.test\"]\ndocument_root = \"/srv/a\"\n\n\
         [sites.a.headers]\ndefault = {{ \"x-frame-options\" = \"SAMEORIGIN\" }}\n"
    ))
    .expect("parses");
    config.validate().expect("valid");
    let sites = Sites::from_config(&config, Path::new("/srv/default"));
    let rules = |host: &str| -> Vec<(String, HeaderRule)> {
        sites
            .resolve_str(host)
            .headers
            .rules()
            .map(|(name, rule)| (name.to_string(), rule.clone()))
            .collect()
    };

    assert_eq!(
        rules("other.test"),
        [
            (
                "X-Frame-Options".to_string(),
                HeaderRule::Set("DENY".into())
            ),
            ("X-Powered-By".to_string(), HeaderRule::Remove),
        ]
    );
    assert_eq!(
        rules("a.test"),
        [
            (
                "x-frame-options".to_string(),
                HeaderRule::Default("SAMEORIGIN".into())
            ),
            ("X-Powered-By".to_string(), HeaderRule::Remove),
        ]
    );
}

#[test]
fn a_site_inherits_or_overrides_well_known() {
    let config = Config::from_toml(&format!(
        "{SERVER}well_known = true\n\n[sites.a]\nhosts = [\"a.test\"]\n\
         document_root = \"/srv/a\"\nwell_known = false\n\n\
         [sites.b]\nhosts = [\"b.test\"]\ndocument_root = \"/srv/b\"\n"
    ))
    .expect("parses");
    let sites = Sites::from_config(&config, Path::new("/srv/default"));
    assert!(sites.resolve_str("other.test").well_known);
    assert!(sites.resolve_str("b.test").well_known);
    assert!(!sites.resolve_str("a.test").well_known);
}

#[test]
fn a_header_that_cannot_be_configured_stops_the_start() {
    let err = Config::from_toml(&format!(
        "{SERVER}\n[server.headers]\nremove = [\"Content-Length\"]\n"
    ))
    .expect("parses")
    .validate()
    .expect_err("refused")
    .to_string();
    assert!(err.contains("server.headers.remove"), "{err}");
}
