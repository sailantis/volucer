//! The `external` backend: one FastCGI socket, or two for a blue/green pair.

use super::*;
use std::time::Duration;

/// A config with one `external` backend, for the tests below.
fn external_config(backend_body: &str) -> String {
    format!(
        r#"
[server]
default_backend = "fpm"
http = "127.0.0.1:8080"
[backends.fpm]
kind = "external"
{backend_body}
"#
    )
}

fn parse(backend_body: &str) -> std::result::Result<Config, crate::error::Error> {
    let config = Config::from_toml(&external_config(backend_body))?;
    config.validate()?;
    Ok(config)
}

#[test]
fn a_single_socket_reports_one_side() {
    let config = parse(r#"socket = "unix:/run/php/php8.3-fpm.sock""#).expect("validates");
    let BackendConfig::External(external) = &config.backends["fpm"] else {
        panic!("expected an external backend");
    };
    assert!(!external.is_pair());
    assert_eq!(external.active(), PairSide::Blue);
    let sides = external.sides();
    assert_eq!(sides.len(), 1);
    assert_eq!(sides[0].socket, "unix:/run/php/php8.3-fpm.sock");
    assert!(
        !sides[0].is_supervised(),
        "volucer never starts a FastCGI server"
    );
    // The backend-level keys are the single side's keys — the rule that makes `reload` work
    // without a pair.
    assert!(!sides[0].reloads());
}

/// A single backend-level `reload`, which is the shape to start with: a zero-loss deploy and no
/// second address.
#[test]
fn a_backend_level_reload_reaches_the_single_side() {
    let config = parse(
        r#"
socket = "unix:/run/php/php8.3-fpm.sock"
reload = "systemctl reload php8.3-fpm"
reload_timeout = "10s"
"#,
    )
    .expect("validates");
    let BackendConfig::External(external) = &config.backends["fpm"] else {
        panic!("expected an external backend");
    };
    let sides = external.sides();
    assert!(sides[0].reloads());
    assert_eq!(
        sides[0].reload_timeout,
        Duration::from_secs(10),
        "the written deadline is the resolved one"
    );
}

#[test]
fn a_pair_resolves_both_sides_in_declaration_order() {
    let config = parse(
        r#"
active = "green"
[backends.fpm.blue]
socket = "unix:/run/php/php8.3-fpm-blue.sock"
[backends.fpm.green]
socket = "unix:/run/php/php8.3-fpm-green.sock"
"#,
    )
    .expect("validates");
    let BackendConfig::External(external) = &config.backends["fpm"] else {
        panic!("expected an external backend");
    };
    assert!(external.is_pair());
    assert_eq!(external.active(), PairSide::Green);
    let sides = external.sides();
    assert_eq!(sides.len(), 2);
    assert_eq!(sides[0].side, PairSide::Blue);
    assert_eq!(sides[1].side, PairSide::Green);
    assert_eq!(sides[0].socket, "unix:/run/php/php8.3-fpm-blue.sock");
}

/// Each side's own `reload`, which is the shape a pair deploy wants: an automated roll hands over in
/// place, and `external switch` stays available for a manual rollback.
#[test]
fn each_side_takes_its_own_reload() {
    let config = parse(
        r#"
[backends.fpm.blue]
socket = "unix:/run/blue.sock"
reload = "systemctl reload php8.3-fpm@blue"
[backends.fpm.green]
socket = "unix:/run/green.sock"
"#,
    )
    .expect("validates");
    let BackendConfig::External(external) = &config.backends["fpm"] else {
        panic!("expected an external backend");
    };
    let sides = external.sides();
    assert!(sides[0].reloads(), "blue names a reload");
    assert!(!sides[1].reloads(), "green does not");
}

// ---------------------------------------------------------------------------------------------
// The refusals. Each is a way a cut-over fails *silently* if it is written wrongly, which is why
// none of them is a warning.
// ---------------------------------------------------------------------------------------------

#[test]
fn half_a_pair_is_refused() {
    let err = parse(
        r#"
[backends.fpm.blue]
socket = "unix:/run/blue.sock"
"#,
    )
    .expect_err("half a pair has nothing to switch to");
    let text = err.to_string();
    assert!(text.contains("names one side"), "{text}");
    assert!(text.contains("fpm.green"), "and says which to add: {text}");
}

#[test]
fn a_socket_beside_a_pair_is_refused() {
    let err = parse(
        r#"
socket = "unix:/run/single.sock"
[backends.fpm.blue]
socket = "unix:/run/blue.sock"
[backends.fpm.green]
socket = "unix:/run/green.sock"
"#,
    )
    .expect_err("two answers to where the server is");
    let text = err.to_string();
    assert!(text.contains("beside a"), "{text}");
}

#[test]
fn a_backend_with_no_address_at_all_is_refused() {
    let err = parse("max_connections = 4").expect_err("nothing to connect to");
    assert!(err.to_string().contains("has no `socket`"), "{err}");
}

#[test]
fn active_without_a_pair_is_refused() {
    let err = parse(
        r#"
socket = "unix:/run/php/php8.3-fpm.sock"
active = "green"
"#,
    )
    .expect_err("a single socket has no sides");
    let text = err.to_string();
    assert!(text.contains("declares no blue/green pair"), "{text}");
}

/// **The one that reads as harmless and is not**: a cut-over between an address and itself reports
/// success and moves no traffic.
#[test]
fn two_sides_on_one_socket_are_refused() {
    let err = parse(
        r#"
[backends.fpm.blue]
socket = "unix:/run/fpm.sock"
[backends.fpm.green]
socket = "unix:/run/fpm.sock"
"#,
    )
    .expect_err("a switch from an address to itself");
    let text = err.to_string();
    assert!(text.contains("to itself"), "{text}");
}

/// A backend-level `reload` beside a pair could not say which of the two servers it reloads, so it is
/// refused with the spelling that works.
#[test]
fn a_backend_level_reload_beside_a_pair_is_refused_with_the_per_side_spelling() {
    let err = parse(
        r#"
reload = "systemctl reload php8.3-fpm"
[backends.fpm.blue]
socket = "unix:/run/blue.sock"
[backends.fpm.green]
socket = "unix:/run/green.sock"
"#,
    )
    .expect_err("which pool would it reload");
    let text = err.to_string();
    assert!(text.contains("move it into the side's own table"), "{text}");
    assert!(text.contains("backends.fpm.blue"), "{text}");
}

#[test]
fn reload_timeout_without_a_reload_is_refused() {
    let err = parse(
        r#"
socket = "unix:/run/php/php8.3-fpm.sock"
reload_timeout = "10s"
"#,
    )
    .expect_err("a deadline bounding nothing");
    let text = err.to_string();
    assert!(text.contains("bounds nothing"), "{text}");
    assert!(text.contains("reload_timeout"), "{text}");
}

/// **A written `0` is refused rather than quietly becoming the thirty-second default.**
///
/// `sides()` filters a zero out and substitutes the default, so without this check a configuration
/// saying `reload_timeout = "0s"` would validate clean and run with 30 s — a file that says one thing
/// and does another, which is the failure every other zero in this crate is refused to prevent.
#[test]
fn a_zero_reload_timeout_is_refused_rather_than_silently_defaulted() {
    let err = parse(
        r#"
socket = "unix:/run/php/php8.3-fpm.sock"
reload = "systemctl reload php8.3-fpm"
reload_timeout = "0s"
"#,
    )
    .expect_err("zero would kill the command instantly");
    let text = err.to_string();
    assert!(text.contains("reload_timeout"), "{text}");
    assert!(
        text.contains("the instant it started"),
        "the refusal says what zero would do: {text}"
    );

    // And on a side, where the key lives in its own table.
    let err = parse(
        r#"
[backends.fpm.blue]
socket = "unix:/run/blue.sock"
reload = "systemctl reload php8.3-fpm@blue"
reload_timeout = "0s"
[backends.fpm.green]
socket = "unix:/run/green.sock"
"#,
    )
    .expect_err("the same rule per side");
    let text = err.to_string();
    assert!(
        text.contains("fpm.blue.reload_timeout"),
        "names the side: {text}"
    );
}

#[test]
fn an_empty_reload_is_refused() {
    let err = parse(
        r#"
socket = "unix:/run/php/php8.3-fpm.sock"
reload = "   "
"#,
    )
    .expect_err("a blank command");
    let text = err.to_string();
    assert!(text.contains("reload is empty"), "{text}");
}

/// **`{pid}` cannot work here**, and refusing it by name is the difference between a config typo and a
/// `kill -HUP {pid}` run with a literal brace in it.
#[test]
fn a_pid_placeholder_is_refused_because_volucer_did_not_start_this_server() {
    let err = parse(
        r#"
socket = "unix:/run/php/php8.3-fpm.sock"
reload = "kill -USR2 {pid}"
"#,
    )
    .expect_err("there is no pid volucer knows");
    let text = err.to_string();
    assert!(text.contains("{pid}"), "{text}");
    assert!(text.contains("does not start"), "{text}");
    // And it offers the spellings that do work.
    assert!(text.contains("systemctl reload"), "{text}");
}

#[test]
fn a_socket_that_does_not_parse_is_refused_naming_the_side() {
    let err = parse(
        r#"
[backends.fpm.blue]
socket = "unix:/run/blue.sock"
[backends.fpm.green]
socket = "not an address at all"
"#,
    )
    .expect_err("a socket that cannot parse");
    let text = err.to_string();
    assert!(
        text.contains("fpm.green"),
        "the message names the side: {text}"
    );
}
