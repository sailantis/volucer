//! The `upstream` and `external` pair subcommands: `list` and `switch`.
//!
//! They speak HTTP to a running server, the same routes `GET /<kind>` and `POST /<kind>/switch` answer,
//! for the reason the sibling `workers` commands do: a listener that is not running still has a valid
//! configuration, and a container image with no shell still needs to ask.
//!
//! # One module for two kinds
//!
//! An `upstream` pair and an `external` pair are the same two questions with a different route prefix,
//! so the implementation is parameterised by [`PairKind`] rather than copied. Two copies would be two
//! places for the exit-status rule to drift, and the exit status is the part a deploy script reads:
//! `0` only for a cut-over that actually happened.
//!
//! # Why a switch is not a reload
//!
//! `switch` moves traffic from one side of a blue/green pair to the other. Its sibling `workers restart`
//! replaces processes, which is the cheapest thing a roll can do only when the backend has no pair and
//! no `reload` command — see `02-BACKENDS.md`. The two verbs are separate because they mean different
//! things: a switch does not restart anything, and for an `external` pair it cannot, because volucer
//! starts neither FastCGI server.

use crate::commands::workers::{
    encode_targets, percent_encode, round_trip, status_base, why_incomplete,
};
use crate::*;
use volucer_core::config::PairKind;

/// `<kind> list` prints what `GET /<kind>` answers, read back through the *server's own* type.
///
/// Deserialized into [`volucer_server::PairState`] rather than walked as a `serde_json::Value`, so the
/// client cannot disagree with the server about a field name — the rule `workers list` follows and the
/// reason both use the crate's own `Serialize`/`Deserialize` pair.
pub(crate) fn pair_list(
    kind: PairKind,
    url: Option<&str>,
    config: Option<&Path>,
    json: bool,
    timeout: u64,
) -> Result<(), HealthError> {
    let (base, _loaded) = status_base(url, config)?;
    if !base.starts_with("http://") {
        return Err(HealthError::NotHttp { url: base });
    }
    let url = format!("{}/{}", base.trim_end_matches('/'), kind.as_str());
    let (authority, status, body) = round_trip(&url, "GET", None, timeout)?;
    if status != 200 {
        return Err(HealthError::SweepRefused {
            address: authority,
            status,
            body: body.trim().to_string(),
        });
    }
    if json {
        println!("{}", body.trim());
        return Ok(());
    }

    let value: serde_json::Value = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
    let states: Vec<volucer_server::PairState> = value
        .get(kind.collection())
        .and_then(|list| serde_json::from_value(list.clone()).ok())
        .unwrap_or_default();
    if states.is_empty() {
        println!("this deployment configures no `{}` backend", kind.as_str());
        return Ok(());
    }
    for state in states {
        println!(
            "{}: {} ({})",
            state.backend,
            state.active,
            if state.pair {
                "blue/green pair"
            } else {
                "single address"
            }
        );
        for side in state.sides {
            let mut line = format!("  {}", side.side);
            if side.active {
                line.push_str(" *");
            }
            line.push_str(&format!("  {}", side.address));
            if let Some(pid) = side.pid {
                line.push_str(&format!("  pid {pid}"));
            } else {
                // Two different things, and the distinction is the one an operator needs: an
                // `external` side is *never* supervised (systemd started it), while an `upstream` side
                // with no `command` is somebody else's process by choice.
                line.push_str(if kind == PairKind::External {
                    "  (systemd)"
                } else {
                    "  (not supervised)"
                });
            }
            if side.reloads {
                line.push_str("  reload: yes");
            }
            println!("{line}");
        }
    }
    Ok(())
}

/// `<kind> switch` asks a running server to cut over to the other side.
///
/// **The exit status distinguishes a cut-over from a refusal**, which is what a deploy script reads: `0`
/// for one that completed, and an error for one the server refused or could not finish. A `409` is the
/// interesting case and is reported as a failure rather than a success — see `status.rs` on why a failed
/// switch is not a retryable `202` the way an incomplete sweep is.
pub(crate) fn pair_switch(
    kind: PairKind,
    targets: &[String],
    url: Option<&str>,
    config: Option<&Path>,
    json: bool,
    timeout: u64,
) -> Result<(), HealthError> {
    // Resolved against the file before anything is sent, for the reason `workers_restart` does it: a
    // typo has to be an error here rather than a request the server answers with "nothing matched".
    let (base, loaded) = status_base(url, config)?;
    if !base.starts_with("http://") {
        return Err(HealthError::NotHttp { url: base });
    }

    let query = match &loaded {
        Some(config) => {
            let names: Vec<&str> = config.backends.keys().map(String::as_str).collect();
            let selector =
                volucer_server::RespawnSelector::parse(targets.iter().map(String::as_str), &names)
                    .map_err(|reason| HealthError::Selector { reason })?;
            encode_targets(&selector)
        }
        None => {
            let raw: Vec<&str> = targets.iter().map(String::as_str).collect();
            match volucer_server::RespawnSelector::parse(raw, &[]) {
                Ok(selector) => encode_targets(&selector),
                Err(_) => {
                    let mut query = String::from("?");
                    for (at, target) in targets.iter().enumerate() {
                        if at > 0 {
                            query.push('&');
                        }
                        query.push_str("target=");
                        query.push_str(&percent_encode(target));
                    }
                    query
                }
            }
        }
    };
    let url = format!(
        "{}/{}/switch{}",
        base.trim_end_matches('/'),
        kind.as_str(),
        query
    );

    let (authority, status, body) = round_trip(&url, "POST", None, timeout)?;
    if !matches!(status, 200 | 409) {
        return Err(HealthError::SweepRefused {
            address: authority,
            status,
            body: body.trim().to_string(),
        });
    }

    if json {
        println!("{}", body.trim());
    } else {
        let value: serde_json::Value =
            serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
        match value.get("backends").and_then(|b| b.as_array()) {
            Some(backends) if !backends.is_empty() => {
                for backend in backends {
                    println!("{}", describe_switch(kind, backend));
                }
            }
            _ => println!(
                "the server reported no `{}` backend to switch",
                kind.as_str()
            ),
        }
    }

    // **A `409` is the server saying the cut-over did not happen**, and the exit status has to carry
    // that: a deploy script that read `0` here would announce a green deployment that is still serving
    // the old side. The report already explains it, so this repeats nothing.
    if status == 409 {
        return Err(HealthError::SwitchRefused {
            reason: why_incomplete(&body),
        });
    }
    Ok(())
}

/// One backend's share of a switch, as one line.
///
/// The same shape [`describe_sweep`] prints, because the two reports are the same type — so a pipeline
/// that parses one log line parses the other.
fn describe_switch(kind: PairKind, report: &serde_json::Value) -> String {
    let backend = report
        .get("backend")
        .and_then(|name| name.as_str())
        .unwrap_or("<unnamed>");
    if let Some(reason) = report.get("reason").and_then(|reason| reason.as_str()) {
        return format!("{backend}: not switched — {reason}");
    }
    if report
        .get("replaced")
        .is_some_and(|list| list.as_array().is_some_and(|list| !list.is_empty()))
    {
        // Named per kind because the sentence is the one log line a deploy reads: "switched" for an
        // `upstream` means a dial target moved, and for an `external` it means the next request goes to
        // the other FastCGI socket. Same verb, different thing moved, and an operator troubleshooting
        // one should not have to remember which.
        return match kind {
            PairKind::Upstream => format!("{backend}: switched"),
            PairKind::External => format!("{backend}: switched (both fpm pools keep running)"),
        };
    }
    format!("{backend}: unchanged")
}
