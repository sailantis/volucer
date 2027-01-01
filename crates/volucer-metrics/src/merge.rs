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
//!
//! Counters are accumulated as **deltas per worker** rather than re-summed from absolute totals:
//! a worker that is rolled or crashes comes back with its counters at zero, and a summed total
//! that drops would read to Prometheus `rate()` as a reset and produce a spike. Remembering each
//! worker's last reported value lets a backwards step mean "restarted, add what it reports now"
//! and keeps the merged total monotonic. Gauges are readings and are summed (or maxed) fresh.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::{number, Kind};

/// A family's descriptive lines, as first seen in any of the merged texts.
#[derive(Default)]
struct Header {
    help: Option<String>,
    type_line: Option<String>,
    kind: Option<Kind>,
}

/// One remote process's exposition, tagged with the worker slot it answers for and the process
/// instance that produced it.
///
/// The instance id is what tells a rolled or restarted worker apart from one that merely grew: a
/// restarted worker's counters start at zero, and if it serves more requests than its predecessor
/// had before the next scrape, a value comparison alone cannot see the reset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpositionPart {
    pub worker: usize,
    pub instance: String,
    pub text: String,
}

/// Merge state kept across scrapes for one status listener.
///
/// One merger per sidecar: it remembers what each worker last reported so counter deltas add up
/// across scrapes and survive a worker restart.
#[derive(Default)]
pub struct ExpositionMerger {
    /// The process instance last seen in each worker slot. A different instance means the slot was
    /// replaced, and that slot's counter baselines are dropped before the new values are read.
    instances: HashMap<usize, String>,
    /// Last raw value seen per worker slot and series key, for the accumulating families
    /// (counters and histogram lines).
    baselines: HashMap<usize, HashMap<String, f64>>,
    /// Accumulated worker contributions per series, across this merger's lifetime.
    totals: HashMap<(String, String), f64>,
    /// First-seen series order per family, so output does not reshuffle between scrapes.
    order: HashMap<String, Vec<String>>,
    seen: HashSet<(String, String)>,
}

impl ExpositionMerger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Merge `base` with the exposition of every reachable worker.
    ///
    /// `base` is this process's own exposition and its values are already absolute; worker
    /// counters are delta-accumulated into `totals`. A line that cannot be parsed is skipped:
    /// exposition must never fail, and one garbled worker must not cost the scrape the others'
    /// numbers. A worker missing from `parts` keeps its accumulated counter totals (its gauges
    /// simply have no reading this scrape).
    pub fn merge(&mut self, base: &str, parts: &[ExpositionPart]) -> String {
        let texts: Vec<&str> = std::iter::once(base)
            .chain(parts.iter().map(|part| part.text.as_str()))
            .collect();

        // Headers come from the first text that carries them; all processes describe a family with
        // the same help and type, and the base's declared-but-empty families keep their headers.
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

        // The base process's own series, absolute, keyed by `(family, series)`.
        let mut base_values: HashMap<(String, String), f64> = HashMap::new();
        for (family, key, value) in samples(base, &headers) {
            self.register(&family, &key);
            base_values.entry((family, key)).or_insert(value);
        }

        // Worker readings: counters/histograms become deltas into `totals`, gauges are readings
        // for this scrape only.
        let mut gauge_readings: HashMap<(String, String), f64> = HashMap::new();
        for part in parts {
            if self.instances.get(&part.worker) != Some(&part.instance) {
                // The slot was replaced: its old baselines describe a dead process, and the new
                // one's first report is all counted since it started.
                self.instances.insert(part.worker, part.instance.clone());
                self.baselines.remove(&part.worker);
            }
            for (family, key, value) in samples(&part.text, &headers) {
                self.register(&family, &key);
                let kind = headers
                    .get(&family)
                    .and_then(|header| header.kind)
                    .unwrap_or(Kind::Gauge);
                if kind == Kind::Gauge {
                    let max = takes_max(&family);
                    match gauge_readings.entry((family, key)) {
                        std::collections::hash_map::Entry::Occupied(mut slot) => {
                            let slot = slot.get_mut();
                            *slot = if max { slot.max(value) } else { *slot + value };
                        }
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            slot.insert(value);
                        }
                    }
                } else {
                    let baselines = self.baselines.entry(part.worker).or_default();
                    let delta = match baselines.get(&key) {
                        // A value that goes backwards within one instance is treated as a reset
                        // too; the instance id is what normally catches a restart.
                        Some(&last) if value < last => value,
                        Some(&last) => value - last,
                        None => value,
                    };
                    baselines.insert(key.clone(), value);
                    *self.totals.entry((family, key)).or_insert(0.0) += delta;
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
            let Some(keys) = self.order.get(name) else {
                continue;
            };
            for key in keys {
                let slot = (name.clone(), key.clone());
                let value = match header.kind {
                    Some(Kind::Counter) | Some(Kind::Histogram) => {
                        let base = base_values.get(&slot).copied();
                        let total = self.totals.get(&slot).copied();
                        match (base, total) {
                            (Some(base), Some(total)) => Some(base + total),
                            (Some(base), None) => Some(base),
                            (None, Some(total)) => Some(total),
                            (None, None) => None,
                        }
                    }
                    Some(Kind::Gauge) => {
                        let base = base_values.get(&slot).copied();
                        let reading = gauge_readings.get(&slot).copied();
                        match (base, reading) {
                            (Some(base), Some(reading)) => Some(if takes_max(name) {
                                base.max(reading)
                            } else {
                                base + reading
                            }),
                            (Some(base), None) => Some(base),
                            (None, Some(reading)) => Some(reading),
                            (None, None) => None,
                        }
                    }
                    None => None,
                };
                if let Some(value) = value {
                    out.push_str(key);
                    out.push(' ');
                    out.push_str(&number(value));
                    out.push('\n');
                }
            }
        }
        out
    }

    fn register(&mut self, family: &str, key: &str) {
        if self.seen.insert((family.to_string(), key.to_string())) {
            self.order
                .entry(family.to_string())
                .or_default()
                .push(key.to_string());
        }
    }
}

/// Merge `base` with one exposition per remote process, with no state carried between calls.
///
/// A convenience for tests and one-shot merges: every part is treated as the first sighting of a
/// fresh worker, so counters are summed directly. The status listener uses [`ExpositionMerger`]
/// so counters stay monotonic across worker restarts.
pub fn merge_expositions(base: &str, parts: &[String]) -> String {
    let mut merger = ExpositionMerger::new();
    let indexed: Vec<ExpositionPart> = parts
        .iter()
        .enumerate()
        .map(|(worker, text)| ExpositionPart {
            worker,
            instance: format!("part-{worker}"),
            text: text.clone(),
        })
        .collect();
    merger.merge(base, &indexed)
}

/// The gauge families that are per-process identity or clock values (or a configured bound) that
/// every process reports the same: summing them would multiply a version, an uptime or a byte
/// limit by the worker count, so they keep the larger reading.
fn takes_max(family: &str) -> bool {
    matches!(
        family,
        "rr_http_embedded_module_api" | "rr_http_uptime_seconds" | "volucer_cache_max_bytes"
    )
}

/// Every sample line in `text` as `(family, series key, value)`.
fn samples(text: &str, headers: &BTreeMap<String, Header>) -> Vec<(String, String, f64)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // The value is the last whitespace-separated token; label values may contain spaces, but
        // only inside quotes, so splitting from the right is safe without a parser.
        let Some((key, raw_value)) = line.rsplit_once(' ') else {
            continue;
        };
        let Ok(value) = raw_value.parse::<f64>() else {
            continue;
        };
        let metric = key.split_once('{').map_or(key, |(name, _)| name);
        let Some(family) = family_of(metric, headers) else {
            continue;
        };
        out.push((family, key.to_string(), value));
    }
    out
}

/// The family a sample line belongs to: its own name, or a histogram's base name when the line is
/// one of its `_bucket` / `_sum` / `_count` companions.
fn family_of(metric: &str, headers: &BTreeMap<String, Header>) -> Option<String> {
    if headers
        .get(metric)
        .is_some_and(|header| header.kind.is_some())
    {
        return Some(metric.to_string());
    }
    for suffix in ["_bucket", "_sum", "_count"] {
        if let Some(base) = metric.strip_suffix(suffix) {
            if headers.get(base).and_then(|header| header.kind) == Some(Kind::Histogram) {
                return Some(base.to_string());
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
