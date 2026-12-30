//! `[server.basic_auth]` and `[sites.<name>.basic_auth]`.

use std::path::Path;
use std::time::Instant;

use super::*;
use crate::basic_auth::tests::cheap_hash;
use crate::sites::Sites;
use crate::AuthStep;

fn parse(text: &str) -> Config {
    Config::from_toml(text).expect("parses")
}

fn text(extra: &str) -> String {
    format!(
        "[server]\nhttp = \"127.0.0.1:8080\"\nstatic_files = true\n\n[server.basic_auth]\n\
         users = {{ alice = \"{}\" }}\n\n{extra}",
        cheap_hash("secret")
    )
}

/// `alice:secret`.
const ALICE: &[u8] = b"Basic YWxpY2U6c2VjcmV0";

fn passes(sites: &Sites, host: &str) -> bool {
    let auth = sites
        .resolve_str(host)
        .basic_auth
        .as_ref()
        .expect("protected");
    match auth.begin(Some(ALICE), None, Instant::now()) {
        AuthStep::Allowed(_) => true,
        AuthStep::Verify(attempt) => attempt.verify().is_some(),
        AuthStep::Challenge | AuthStep::Limited(_) => false,
    }
}

#[test]
fn a_site_inherits_replaces_or_turns_off_the_servers_table() {
    let config = parse(&text(&format!(
        "[sites.plain]\nhosts = [\"plain.test\"]\ndocument_root = \"/srv/plain\"\n\n\
         [sites.open]\nhosts = [\"open.test\"]\ndocument_root = \"/srv/open\"\n\
         basic_auth = false\n\n\
         [sites.own]\nhosts = [\"own.test\"]\ndocument_root = \"/srv/own\"\n\n\
         [sites.own.basic_auth]\nrealm = \"Own\"\nusers = {{ bob = \"{}\" }}\n",
        cheap_hash("secret")
    )));
    config.validate().expect("valid");
    let sites = Sites::from_config(&config, Path::new("/srv/default"));

    assert!(passes(&sites, "unknown.test"));
    assert!(passes(&sites, "plain.test"));
    assert!(sites.resolve_str("open.test").basic_auth.is_none());
    // Replaced as a whole: the server's user is not a user of this site.
    assert!(!passes(&sites, "own.test"));
    let own = sites
        .resolve_str("own.test")
        .basic_auth
        .as_ref()
        .expect("own");
    assert_eq!(own.realm(), "Own");
    assert_eq!(own.user_names().collect::<Vec<_>>(), ["bob"]);
}

#[test]
fn an_unknown_key_is_reported_by_name_and_true_is_refused() {
    let err = Config::from_toml("[server.basic_auth]\nuser = {}\n")
        .expect_err("refused")
        .to_string();
    assert!(err.contains("user"), "{err}");
    let err = Config::from_toml("[server]\nbasic_auth = true\n")
        .expect_err("refused")
        .to_string();
    assert!(err.contains("turns nothing on"), "{err}");
}

#[test]
fn a_table_that_could_not_work_is_refused() {
    for (table, expected) in [
        ("", "names no users"),
        ("users = { alice = \"secret\" }", "bcrypt"),
        ("users_file = \"x\"\nrealm = \"a\\\"b\"", "realm"),
        ("users_file = \"x\"\npaths = [\"admin\"]", "start with `/`"),
        (
            "users_file = \"x\"\nmax_attempts = { rate = 0 }",
            "max_attempts",
        ),
    ] {
        let config = parse(&format!(
            "[server]\nhttp = \"127.0.0.1:8080\"\n[server.basic_auth]\n{table}\n"
        ));
        let err = config.validate().expect_err(table).to_string();
        assert!(err.contains(expected), "{table}: {err}");
    }
}

#[test]
fn a_users_file_is_read_beside_the_configuration() {
    let dir = std::env::temp_dir().join(format!("volucer-basic-auth-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory");
    let table =
        "[server]\nhttp = \"127.0.0.1:8080\"\n[server.basic_auth]\nusers_file = \"users\"\n";

    let mut config = parse(table);
    let err = config
        .expand_basic_auth(&dir)
        .expect_err("there is no file yet")
        .to_string();
    assert!(err.contains("users_file"), "{err}");

    std::fs::write(
        dir.join("users"),
        format!("alice:{}\n", cheap_hash("secret")),
    )
    .expect("written");
    config.expand_basic_auth(&dir).expect("read");
    assert!(passes(
        &Sites::from_config(&config, Path::new("/srv/default")),
        "a.test"
    ));

    // The same user in both places is a mistake, not a precedence rule.
    let mut both = parse(&format!(
        "{table}users = {{ alice = \"{}\" }}\n",
        cheap_hash("x")
    ));
    let err = both
        .expand_basic_auth(&dir)
        .expect_err("refused")
        .to_string();
    assert!(err.contains("both"), "{err}");
    std::fs::remove_dir_all(&dir).ok();
}

/// A caller that builds the site table without loading `users_file` must not get an open site.
#[test]
fn a_table_that_was_never_expanded_locks_the_site() {
    let config = parse(
        "[server]\nhttp = \"127.0.0.1:8080\"\n[server.basic_auth]\nusers_file = \"users\"\n\
         paths = [\"/admin\"]\n",
    );
    let sites = Sites::from_config(&config, Path::new("/srv/default"));
    let auth = sites
        .resolve_str("a.test")
        .basic_auth
        .as_ref()
        .expect("locked");
    assert!(auth.covers_any("/anything", &[], &crate::ScriptExtensions::php()));
    assert!(!passes(&sites, "a.test"));
}

#[test]
fn a_dump_of_the_configuration_shows_no_hashes() {
    let config = parse(&text(""));
    let sites = Sites::from_config(&config, Path::new("/srv/default"));
    for dump in [format!("{config:?}"), format!("{sites:?}")] {
        assert!(dump.contains("alice") && !dump.contains("$2"), "{dump}");
    }
}
