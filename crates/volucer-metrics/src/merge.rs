//! Merge several processes' expositions into one scrape.
//!
//! Under `embedded_prefork` the status listener lives in the sidecar, while the HTTP listeners
//! and the request counters live in the forked workers. Each worker renders its own registry over
//! its control socket; this merges those texts into the sidecar's own exposition so one `/metrics`
//! page describes the whole deployment.
//!
//! The merge is text-level on purpose: every process renders the same exposition format with the
//! same sorting and escaping, so a series' identity is its `name{labels}` prefix verbatim and a
//! worker needs no second serialization of its registry.

use std::collections::{BTreeMap, HashMap};

use crate::{number, Kind};

/// A family's descriptive lines, as first seen in any of the merged texts.
#[derive(Default)]
struct Header {
    help: Option<String>,
    type_line: Option<String>,
    kind: Option<Kind>,
}

/// One family's merged samples: the `name{labels}` keys in first-seen order with their values,
/// plus a key-to-position index for the sum.
type FamilySamples = (Vec<(String, f64)>, HashMap<String, usize>);

/// Merge `base` with one exposition per remote process.
///
/// Every process reports absolute totals, so duplicate series sum — for counters, cumulative
/// histogram buckets, `_sum`/`_count`, and gauges — which is exactly what a fleet's total is. A
/// line that cannot be parsed is skipped: exposition must never fail, and one garbled worker
/// must not cost the scrape the other workers' numbers.
pub fn merge_expositions(base: &str, parts: &[String]) -> String {
    let texts: Vec<&str> = std::iter::once(base)
        .chain(parts.iter().map(String::as_str))
        .collect();

    // Headers come from the first text that carries them; all processes describe a family with the
    // same help and type, and the base's declared-but-empty families keep their headers here.
    let mut headers: BTreeMap<String, Header> = BTreeMap::new();
    for text in &texts {
        for line in text.lines() {
            let line = line.trim_end();
            if let Some(rest) = line.strip_prefix("# HELP ") {
                let name = rest.split_once(' ').map_or(rest, |(name, _)| name);
                if !name.is_empty() {
                    let header = headers.entry(name.to_string()).or_default();
                    if header.help.is_none() {
                        header.help = Some(line.to_string());
                    }
                }
            } else if let Some(rest) = line.strip_prefix("# TYPE ") {
                if let Some((name, kind_text)) = rest.split_once(' ') {
                    if let Some(kind) = parse_kind(kind_text) {
                        let header = headers.entry(name.to_string()).or_default();
                        if header.type_line.is_none() {
                            header.type_line = Some(line.to_string());
                        }
                        header.kind = Some(kind);
                    }
                }
            }
        }
    }

    let mut samples: BTreeMap<String, FamilySamples> = BTreeMap::new();
    for text in &texts {
        for line in text.lines() {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            // The value is the last whitespace-separated token; label values may contain spaces,
            // but only inside quotes, so splitting from the right is safe without a parser.
            let Some((key, raw_value)) = line.rsplit_once(' ') else {
                continue;
            };
            let Ok(value) = raw_value.parse::<f64>() else {
                continue;
            };
            let metric = key.split_once('{').map_or(key, |(name, _)| name);
            let Some((family, kind)) = family_of(metric, &headers) else {
                continue;
            };
            let (series, index) = samples
                .entry(family.to_string())
                .or_insert_with(|| (Vec::new(), HashMap::new()));
            match index.get(key) {
                Some(&slot) => series[slot].1 = combine(kind, family, series[slot].1, value),
                None => {
                    index.insert(key.to_string(), series.len());
                    series.push((key.to_string(), value));
                }
            }
        }
    }

    let mut out = String::new();
    for (name, header) in &headers {
        if let Some(help) = &header.help {
            out.push_str(help);
            out.push('\n');
        }
        if let Some(type_line) = &header.type_line {
            out.push_str(type_line);
            out.push('\n');
        }
        if let Some((series, _)) = samples.get(name) {
            for (key, value) in series {
                out.push_str(key);
                out.push(' ');
                out.push_str(&number(*value));
                out.push('\n');
            }
        }
    }
    out
}

/// A sample's value combined with the same series from another process.
///
/// Gauges sum for the same reason counters do: connections, open sockets, lanes and queue depth
/// are per-process readings of one pool. Two gauges are per-process identity or clock values that
/// every process reports the same — summing them would multiply a version by the worker count and
/// report an uptime N times too long — so they keep the larger reading.
fn combine(kind: Kind, family: &str, current: f64, incoming: f64) -> f64 {
    match kind {
        Kind::Gauge
            if matches!(
                family,
                "rr_http_embedded_module_api" | "rr_http_uptime_seconds"
            ) =>
        {
            current.max(incoming)
        }
        _ => current + incoming,
    }
}

/// The family a sample line belongs to: its own name, or a histogram's base name when the line is
/// one of its `_bucket` / `_sum` / `_count` companions.
fn family_of<'a>(
    metric: &'a str,
    headers: &'a BTreeMap<String, Header>,
) -> Option<(&'a str, Kind)> {
    if let Some(kind) = headers.get(metric).and_then(|header| header.kind) {
        return Some((metric, kind));
    }
    for suffix in ["_bucket", "_sum", "_count"] {
        if let Some(base) = metric.strip_suffix(suffix) {
            if headers.get(base).and_then(|header| header.kind) == Some(Kind::Histogram) {
                // The map key, not the suffix-stripped slice, so the samples group under the
                // family's header even if the caller's slice lifetime differs.
                return headers
                    .get_key_value(base)
                    .map(|(name, _)| (name.as_str(), Kind::Histogram));
            }
        }
    }
    None
}

fn parse_kind(text: &str) -> Option<Kind> {
    match text {
        "counter" => Some(Kind::Counter),
        "gauge" => Some(Kind::Gauge),
        "histogram" => Some(Kind::Histogram),
        _ => None,
    }
}
