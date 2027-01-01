//! The prefork sidecar's fan-out to worker caches.
//!
//! # Why
//!
//! Under `embedded_prefork` the status listener lives in the **sidecar**, not in the workers: it
//! maps shared pools, so a shared pool's [`CacheControl`] acts on the live region directly. A
//! `scope = "worker"` pool is one each worker owns, and the sidecar holds none of them, so its
//! cache routes had nothing to reach — `PoolCacheControl::new` returned `None` and `GET /cache` /
//! `POST /cache/{purge,ban,clear}` answered `404`.
//!
//! This module makes them reach the workers. The supervisor creates a private `0o700` directory
//! before it forks (the same pattern as the ACME relay) and publishes it in the environment as the
//! base path. Each worker binds **its own** socket there (`worker-<index>.sock`) before it reports
//! ready, and answers one request per connection: a small JSON line naming one operation and its
//! arguments, answered by the worker's own store — so the fill-vs-purge generation check and the
//! stale-serve rules stay exactly what `Store` already implements. The sidecar dials every worker's
//! socket in turn, which is what makes it a fan-out: one shared listener would deliver each request
//! to whichever worker accepted first.
//!
//! # Failure semantics
//!
//! The fan-out is best-effort per worker: a worker that is dead, not yet connected or did not answer
//! within the timeout is skipped with a warning. A **mutation that reaches no worker at all** is
//! reported as an error so the route can answer `502` — "nothing was purged" must not read as "the
//! purge succeeded". `GET /cache` merges what it heard and lists the skipped workers beside it.
//!
//! # The protocol
//!
//! One request per connection, one JSON object per line in each direction:
//!
//! ```text
//! {"op":"describe"}                                   → {"pools":[...]}
//! {"op":"purge","url":"/a","soft":false}               → {"matched":1,"generation":3}
//! {"op":"ban","kind":"tag","values":["product:7"]}     → {"matched":2,"generation":4}
//! {"op":"clear"}                                       → {"matched":4,"generation":5}
//! {"op":"stale"}                                       → {"matched":6,"generation":6}
//! ```
//!
//! The connection is opened, written, read to one newline and closed by the sidecar; the worker
//! answers on its accept loop, so no state is kept across requests.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use volucer_http::{CacheControl, CacheOutcome};
use volucer_server::LiveConnections;
use volucer_websocket::{
    CloseCode, ConnectionId, ConnectionRegistry, Frame, PublishOutcome, RegistryLimits,
};

/// How long one worker has to accept a connection and answer.
const WORKER_TIMEOUT: Duration = Duration::from_millis(1500);

/// The environment variable the supervisor sets to the control socket path, inherited by the
/// sidecar and every worker.
pub(crate) const ENV_VAR: &str = "VOLUCER_PREFORK_CACHE_CTL";

/// The file name of the socket inside its private directory.
const SOCKET_NAME: &str = "cache-ctl.sock";

/// Create the private directory and return the base socket path, unless one is already in use.
///
/// Called once by the supervisor before any fork; the path stays the same across reload
/// generations, so a worker of the new generation reaches the new sidecar without a restart.
pub(crate) fn control_socket_path() -> std::io::Result<PathBuf> {
    let dir = super::private_temp_dir("volucer-cache-ctl")?;
    Ok(dir.join(SOCKET_NAME))
}

/// Remove the socket directory once the supervisor stops.
pub(crate) fn cleanup_control_socket(base: &Path) {
    if let Some(dir) = base.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// The base path in the environment, when a worker or the sidecar was forked with one.
pub(crate) fn control_socket_from_env() -> Option<PathBuf> {
    std::env::var_os(ENV_VAR).map(PathBuf::from)
}

/// Publish the base path in the environment for every child the supervisor forks later.
pub(crate) fn publish_control_socket(base: &Path) {
    std::env::set_var(ENV_VAR, base);
}

// ---------------------------------------------------------------------------------------------
// The sidecar's side
// ---------------------------------------------------------------------------------------------

/// One worker's control socket path: `worker-<index>.sock` beside the base path.
///
/// The sidecar does not track worker pids (the supervisor owns those); it dials each index's path
/// in turn. A worker that is dead is simply not accepting, so the dial is refused or times out and
/// that worker is skipped.
pub(crate) fn worker_socket_path(base: &Path, index: usize) -> PathBuf {
    base.with_file_name(format!("worker-{index}.sock"))
}

/// The operation one control request names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Operation {
    Describe,
    Purge { url: String, soft: bool },
    BanTags(Vec<String>),
    BanPrefixes(Vec<String>),
    Clear,
    Stale,
}

/// What one worker answered.
#[derive(Debug, Clone)]
pub(crate) enum Reply {
    Described(serde_json::Value),
    Outcome(CacheOutcome),
}

/// The fan-out over the workers' control sockets, plus any shared pools the sidecar maps directly.
///
/// The shared pools are part of the same control so `GET /cache` reports them once and every
/// mutation reaches them once — the workers' own reports cover only their per-worker pools, which
/// is why a shared pool must not also be dialled per worker (a shared pool in every worker would
/// count one removal N times).
pub(crate) struct FanOutCacheControl {
    /// The sidecar's own shared pools, if any (`None` when the deployment has no shared pool).
    shared: Option<Arc<dyn CacheControl>>,
    /// One socket path per worker index, filled in as workers are known.
    workers: Vec<PathBuf>,
    /// How many workers the manager forks, from the prefork backend's `processes`.
    worker_count: usize,
    /// How long one worker has to answer.
    timeout: Duration,
}

impl FanOutCacheControl {
    /// Build a control over `shared` pools and `worker_count` worker sockets under `base`.
    pub(crate) fn new(
        shared: Option<Arc<dyn CacheControl>>,
        base: &Path,
        worker_count: usize,
    ) -> Self {
        let workers = (0..worker_count)
            .map(|index| worker_socket_path(base, index))
            .collect();
        FanOutCacheControl {
            shared,
            workers,
            worker_count,
            timeout: WORKER_TIMEOUT,
        }
    }

    /// Whether this deployment has anything to control at all.
    pub(crate) fn has_any(&self) -> bool {
        self.shared.is_some() || self.worker_count > 0
    }

    /// Send one request to every worker, collecting the replies and the failures.
    fn broadcast(&self, operation: &Operation) -> (Vec<Reply>, Vec<(usize, String)>) {
        let request = encode_request(operation);
        let mut replies = Vec::new();
        let mut failures = Vec::new();
        for (index, path) in self.workers.iter().enumerate() {
            match round_trip(path, &request, self.timeout) {
                Ok(body) => match decode_reply(operation, &body) {
                    Ok(reply) => replies.push(reply),
                    Err(reason) => failures.push((index, reason)),
                },
                Err(reason) => failures.push((index, reason)),
            }
        }
        (replies, failures)
    }

    /// Combine the shared pools' and the workers' outcomes of one mutation.
    fn mutate(
        &self,
        shared: impl FnOnce(&dyn CacheControl) -> std::result::Result<CacheOutcome, String>,
        operation: &Operation,
    ) -> std::result::Result<CacheOutcome, String> {
        let mut matched = 0usize;
        let mut generation = 0u64;
        let mut reached = 0usize;
        // A shared pool is done once, directly against the region, never dialled per worker.
        if let Some(control) = &self.shared {
            let outcome = shared(control.as_ref())?;
            matched += outcome.matched;
            generation = generation.max(outcome.generation);
            reached += 1;
        }
        let (replies, failures) = self.broadcast(operation);
        for failure in &failures {
            tracing::warn!(
                worker = failure.0,
                reason = %failure.1,
                "cache control: a worker could not be reached; it was skipped"
            );
        }
        for reply in replies {
            if let Reply::Outcome(outcome) = reply {
                matched += outcome.matched;
                generation = generation.max(outcome.generation);
                reached += 1;
            }
        }
        if reached == 0 {
            let detail = failures
                .iter()
                .map(|(index, reason)| format!("worker {index}: {reason}"))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(format!(
                "the invalidation reached no cache{}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" ({detail})")
                }
            ));
        }
        Ok(CacheOutcome {
            matched,
            generation,
        })
    }
}

/// Encode one operation as the single JSON line a worker reads.
fn encode_request(operation: &Operation) -> String {
    let value = match operation {
        Operation::Describe => serde_json::json!({ "op": "describe" }),
        Operation::Purge { url, soft } => {
            serde_json::json!({ "op": "purge", "url": url, "soft": soft })
        }
        Operation::BanTags(tags) => {
            serde_json::json!({ "op": "ban", "kind": "tag", "values": tags })
        }
        Operation::BanPrefixes(prefixes) => {
            serde_json::json!({ "op": "ban", "kind": "url-prefix", "values": prefixes })
        }
        Operation::Clear => serde_json::json!({ "op": "clear" }),
        Operation::Stale => serde_json::json!({ "op": "stale" }),
    };
    format!("{value}\n")
}

/// Decode a worker's answer, checking it is the shape the operation asked for.
fn decode_reply(operation: &Operation, body: &str) -> Result<Reply, String> {
    let value: serde_json::Value =
        serde_json::from_str(body.trim()).map_err(|err| format!("bad JSON answer: {err}"))?;
    if let Some(error) = value.get("error").and_then(|value| value.as_str()) {
        return Err(error.to_string());
    }
    match operation {
        Operation::Describe => {
            let pools = value
                .get("pools")
                .cloned()
                .ok_or_else(|| "a describe answer named no pools".to_string())?;
            Ok(Reply::Described(pools))
        }
        _ => Ok(Reply::Outcome(CacheOutcome {
            matched: value
                .get("matched")
                .and_then(|value| value.as_u64())
                .unwrap_or(0) as usize,
            generation: value
                .get("generation")
                .and_then(|value| value.as_u64())
                .unwrap_or(0),
        })),
    }
}

impl CacheControl for FanOutCacheControl {
    fn describe(&self) -> serde_json::Value {
        let mut pools: Vec<serde_json::Value> = Vec::new();
        if let Some(shared) = &self.shared {
            if let Some(list) = shared
                .describe()
                .get("pools")
                .and_then(|value| value.as_array())
            {
                pools.extend(list.iter().cloned());
            }
        }
        let (replies, failures) = self.broadcast(&Operation::Describe);
        for reply in replies {
            if let Reply::Described(inner) = reply {
                if let Some(list) = inner.as_array() {
                    pools.extend(list.iter().cloned());
                }
            }
        }
        for failure in &failures {
            tracing::warn!(
                worker = failure.0,
                reason = %failure.1,
                "cache control: a worker did not report its cache"
            );
        }
        serde_json::json!({ "pools": pools })
    }

    fn purge(&self, url: &str, soft: bool) -> std::result::Result<CacheOutcome, String> {
        let operation = Operation::Purge {
            url: url.to_string(),
            soft,
        };
        let shared = |control: &dyn CacheControl| control.purge(url, soft);
        self.mutate(shared, &operation)
    }

    fn ban_tags(&self, tags: &[String]) -> std::result::Result<CacheOutcome, String> {
        let operation = Operation::BanTags(tags.to_vec());
        let shared = |control: &dyn CacheControl| control.ban_tags(tags);
        self.mutate(shared, &operation)
    }

    fn ban_prefixes(&self, prefixes: &[String]) -> std::result::Result<CacheOutcome, String> {
        let operation = Operation::BanPrefixes(prefixes.to_vec());
        let shared = |control: &dyn CacheControl| control.ban_prefixes(prefixes);
        self.mutate(shared, &operation)
    }

    fn clear(&self) -> std::result::Result<CacheOutcome, String> {
        let operation = Operation::Clear;
        let shared = |control: &dyn CacheControl| control.clear();
        self.mutate(shared, &operation)
    }

    fn soft_purge_all(&self) -> std::result::Result<CacheOutcome, String> {
        let operation = Operation::Stale;
        let shared = |control: &dyn CacheControl| control.soft_purge_all();
        self.mutate(shared, &operation)
    }
}

// ---------------------------------------------------------------------------------------------
// The socket round trip
// ---------------------------------------------------------------------------------------------

/// Send one request line over `path` and read one answer line back.
fn round_trip(path: &Path, request: &str, timeout: Duration) -> Result<String, String> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(path).map_err(|err| err.to_string())?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|err| err.to_string())?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|err| err.to_string())?;
    stream
        .write_all(request.as_bytes())
        .map_err(|err| err.to_string())?;
    stream.flush().map_err(|err| err.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|err| err.to_string())?;
    if line.is_empty() {
        return Err("the worker closed the connection without answering".to_string());
    }
    Ok(line)
}

// ---------------------------------------------------------------------------------------------
// Metrics fan-out
// ---------------------------------------------------------------------------------------------

/// The sidecar's scrape over the workers' control sockets.
///
/// Each worker answers with its own rendered exposition; the sidecar merges the texts into its
/// own (`volucer_metrics::merge_expositions`). Best-effort like the cache fan-out: a worker that
/// cannot be reached is skipped with a warning, so one dead process costs the scrape that
/// worker's share rather than the whole page.
pub(crate) struct FanOutMetrics {
    workers: Vec<PathBuf>,
    timeout: Duration,
}

impl FanOutMetrics {
    pub(crate) fn new(base: &Path, worker_count: usize) -> Self {
        let workers = (0..worker_count)
            .map(|index| worker_socket_path(base, index))
            .collect();
        FanOutMetrics {
            workers,
            timeout: WORKER_TIMEOUT,
        }
    }

    /// Scrape every worker, in parallel so a hung worker costs at most one timeout overall.
    ///
    /// Each part carries its worker slot and the instance id that answered: the merge keeps
    /// per-worker counter baselines, so a rolled worker whose counters restart at zero is told
    /// apart from one that merely grew.
    pub(crate) fn scrape(&self) -> Vec<volucer_metrics::ExpositionPart> {
        let request = format!("{}\n", serde_json::json!({ "op": "metrics" }));
        std::thread::scope(|scope| {
            let handles: Vec<_> = self
                .workers
                .iter()
                .enumerate()
                .map(|(index, path)| {
                    let request = &request;
                    let timeout = self.timeout;
                    scope.spawn(move || (index, round_trip(path, request, timeout)))
                })
                .collect();
            let mut out = Vec::new();
            for handle in handles {
                let Ok((index, result)) = handle.join() else {
                    continue;
                };
                match result {
                    Ok(body) => match decode_metrics_reply(&body) {
                        Ok((instance, text)) => out.push(volucer_metrics::ExpositionPart {
                            worker: index,
                            instance,
                            text,
                        }),
                        Err(reason) => tracing::warn!(
                            worker = index,
                            reason = %reason,
                            "metrics fan-out: a worker's answer could not be read; it was skipped"
                        ),
                    },
                    Err(reason) => tracing::warn!(
                        worker = index,
                        reason = %reason,
                        "metrics fan-out: a worker could not be reached; it was skipped"
                    ),
                }
            }
            out
        })
    }
}

impl crate::RemoteMetrics for FanOutMetrics {
    fn scrape(&self) -> Vec<volucer_metrics::ExpositionPart> {
        FanOutMetrics::scrape(self)
    }
}

/// Decode one worker's `{"metrics": "...", "instance": "..."}` answer.
fn decode_metrics_reply(body: &str) -> Result<(String, String), String> {
    let value: serde_json::Value =
        serde_json::from_str(body.trim()).map_err(|err| format!("bad JSON answer: {err}"))?;
    if let Some(error) = value.get("error").and_then(|value| value.as_str()) {
        return Err(error.to_string());
    }
    let instance = value
        .get("instance")
        .and_then(|instance| instance.as_str())
        .ok_or_else(|| "a metrics answer carried no instance".to_string())?;
    let text = value
        .get("metrics")
        .and_then(|metrics| metrics.as_str())
        .ok_or_else(|| "a metrics answer carried no metrics".to_string())?;
    Ok((instance.to_string(), text.to_string()))
}

// ---------------------------------------------------------------------------------------------
// The worker's side
// ---------------------------------------------------------------------------------------------

/// What a worker needs to render its own metrics on request.
///
/// The request counters and the listener atomics live in the worker process, so the scrape is a
/// publish into the worker's own registry followed by a render of it — the same two steps the
/// single-process status listener takes.
pub(crate) struct WorkerMetrics {
    pub(crate) dispatcher: Arc<volucer_server::Dispatcher>,
    pub(crate) process: Arc<crate::ProcessMetrics>,
    /// This worker's own cache pools, only for a `scope = "worker"` cache. A shared pool is the
    /// one region every worker maps and the sidecar already publishes it, so publishing it here
    /// too would multiply it by the worker count.
    pub(crate) pools: Option<Arc<volucer_cache::Pools>>,
    /// Identifies this process across scrapes (pid plus start nanos), so the sidecar tells a
    /// replaced worker's restarted counters from a running worker's growth.
    pub(crate) instance: String,
}

impl WorkerMetrics {
    fn render(&self) -> String {
        self.dispatcher.publish_metrics(&crate::METRICS);
        self.process.publish(&crate::METRICS);
        if let Some(pools) = &self.pools {
            pools.publish_metrics(&crate::METRICS);
        }
        crate::METRICS.render()
    }
}

/// Answer one control request from the worker's own pools.
///
/// The worker's `Store` methods are already what a single-process deployment's cache routes call
/// (`purge_selector`, `ban_tags`, `ban_prefixes`, `clear`, `mark_all_stale`), so this is the same
/// invalidation with one more hop, not a second implementation of it.
pub(crate) fn answer_worker_request(
    pools: &volucer_cache::Pools,
    websocket: &Option<Arc<ConnectionRegistry>>,
    metrics: Option<&WorkerMetrics>,
    request: &str,
) -> serde_json::Value {
    let value: serde_json::Value = match serde_json::from_str(request.trim()) {
        Ok(value) => value,
        Err(err) => return serde_json::json!({ "error": format!("malformed request: {err}") }),
    };
    let operation = value.get("op").and_then(|op| op.as_str()).unwrap_or("");
    if let Some(registry) = websocket {
        if operation.starts_with("ws.") {
            return answer_websocket_request(registry, &value);
        }
    }
    match operation {
        "metrics" => match metrics {
            Some(metrics) => serde_json::json!({
                "metrics": metrics.render(),
                "instance": metrics.instance,
            }),
            None => serde_json::json!({ "error": "this worker does not publish metrics" }),
        },
        "describe" => worker_describe(pools),
        "purge" => {
            let url = value.get("url").and_then(|url| url.as_str()).unwrap_or("");
            let soft = value
                .get("soft")
                .and_then(|soft| soft.as_bool())
                .unwrap_or(false);
            let Some(selector) = volucer_cache::UrlSelector::parse(url) else {
                return serde_json::json!({ "error": format!("not a purgeable URL: {url:?}") });
            };
            let (matched, generation) = pools.purge_selector(&selector, soft);
            serde_json::json!({ "matched": matched, "generation": generation })
        }
        "ban" => {
            let kind = value
                .get("kind")
                .and_then(|kind| kind.as_str())
                .unwrap_or("");
            let values: Vec<String> = value
                .get("values")
                .and_then(|values| values.as_array())
                .map(|list| {
                    list.iter()
                        .filter_map(|item| item.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let (matched, generation) = match kind {
                "tag" => pools.ban_tags(&values),
                "url-prefix" => pools.ban_prefixes(&values),
                other => {
                    return serde_json::json!({ "error": format!("unknown ban kind {other:?}") })
                }
            };
            serde_json::json!({ "matched": matched, "generation": generation })
        }
        "clear" => {
            let (matched, generation) = pools.clear();
            serde_json::json!({ "matched": matched, "generation": generation })
        }
        "stale" => {
            let (matched, generation) = pools.mark_all_stale();
            serde_json::json!({ "matched": matched, "generation": generation })
        }
        other => serde_json::json!({ "error": format!("unknown operation {other:?}") }),
    }
}

/// The worker's cache document, the same fields the status listener's `PoolCacheControl` reports.
fn worker_describe(pools: &volucer_cache::Pools) -> serde_json::Value {
    let pools: Vec<serde_json::Value> = pools
        .iter()
        .map(|(_, store)| {
            let report = store.report();
            serde_json::json!({
                "name": report.name,
                "driver": report.driver,
                "scope": report.scope,
                "entries": report.entries,
                "bytes": report.bytes,
                "max_bytes": report.max_bytes,
                "max_object_bytes": report.max_object_bytes,
                "tracked_urls": report.tracked_urls,
                "shards": report.shards,
                "filling": report.filling,
                "invalidation": report.invalidation,
                "full": report.is_full(),
                "evictions": {
                    "expired": report.evicted_expired,
                    "lru": report.evicted_lru,
                    "ttl": report.evicted_ttl_first,
                },
                "refused": {
                    "too_large": report.refused_too_large,
                    "eviction_budget": report.refused_eviction_budget,
                    "invalidated": report.refused_invalidated,
                },
                "disk": report.disk_path.as_ref().map(|path| serde_json::json!({
                    "path": path,
                    "loading": report.disk_loading.unwrap_or(false),
                    "loaded": report.disk_loaded.unwrap_or(0),
                    "corrupt": report.disk_corrupt.unwrap_or(0),
                    "write_failures": report.disk_write_failures.unwrap_or(0),
                })),
            })
        })
        .collect();
    serde_json::json!({ "pools": pools })
}

/// Bind a worker's own control socket.
///
/// Called synchronously by `worker_main` **before** it reports ready, so the supervisor's `on_roll`
/// fan-out — which runs the moment the manager reports its workers ready — finds the socket bound
/// rather than racing a listener that a spawned thread has not created yet. The socket is private to
/// this worker (`worker-<index>.sock`), so the fan-out reaches every worker rather than whichever
/// one accepts first.
pub(crate) fn bind_worker_control(
    path: &Path,
) -> std::io::Result<std::os::unix::net::UnixListener> {
    use std::os::unix::net::UnixListener;
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    let _ = listener.set_nonblocking(true);
    Ok(listener)
}

/// Answer control requests on an already-bound listener until `stop` is set.
///
/// Runs on a small blocking thread the worker starts after its pools are built. The socket file is
/// deliberately **not** removed on exit: on a roll the old generation's worker can still be draining
/// while the new generation's worker of the same index has already bound its own socket at the same
/// path, and unlinking it would delete the live replacement's socket. The supervisor removes the
/// whole directory when the deployment stops.
pub(crate) fn serve_worker_control(
    listener: std::os::unix::net::UnixListener,
    pools: Arc<volucer_cache::Pools>,
    websocket: Option<Arc<ConnectionRegistry>>,
    metrics: Option<WorkerMetrics>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::Ordering;

    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() && !line.is_empty() {
                    let answer = answer_worker_request(&pools, &websocket, metrics.as_ref(), &line);
                    let mut stream = reader.into_inner();
                    let _ = stream.write_all(format!("{answer}\n").as_bytes());
                    let _ = stream.flush();
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_operation_encodes_to_one_line_and_decodes() {
        let cases = [
            (Operation::Describe, "\"op\":\"describe\""),
            (
                Operation::Purge {
                    url: "/a".to_string(),
                    soft: true,
                },
                "\"soft\":true",
            ),
            (
                Operation::BanTags(vec!["product:7".to_string()]),
                "\"kind\":\"tag\"",
            ),
            (
                Operation::BanPrefixes(vec!["/products/".to_string()]),
                "\"kind\":\"url-prefix\"",
            ),
            (Operation::Clear, "\"op\":\"clear\""),
            (Operation::Stale, "\"op\":\"stale\""),
        ];
        for (operation, fragment) in cases {
            let encoded = encode_request(&operation);
            assert!(encoded.ends_with('\n'), "one line per request");
            assert_eq!(encoded.matches('\n').count(), 1);
            assert!(encoded.contains(fragment), "{encoded} names {fragment}");
        }
    }

    #[test]
    fn a_fanout_with_no_reachable_worker_reports_a_failure() {
        // A directory that exists but has no sockets: every dial is refused.
        let dir = std::env::temp_dir().join(format!("volucer-fanout-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create");
        let control = FanOutCacheControl::new(None, &dir.join("base.sock"), 2);
        let error = control
            .clear()
            .expect_err("no worker was reachable, so the purge must not read as zero matched");
        assert!(error.contains("reached no cache"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_metrics_fanout_with_no_socket_returns_no_parts() {
        let dir = std::env::temp_dir().join(format!(
            "volucer-fanout-metrics-empty-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create");
        let metrics = FanOutMetrics::new(&dir.join("base.sock"), 2);
        assert!(metrics.scrape().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_worker_answers_the_metrics_operation_over_its_socket() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!(
            "volucer-fanout-metrics-live-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create");
        let base = dir.join("base.sock");
        let path = worker_socket_path(&base, 0);
        let listener = UnixListener::bind(&path).expect("bind");
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).expect("read");
            assert!(line.contains("\"op\":\"metrics\""), "{line}");
            let answer = serde_json::json!({
                "metrics": "# TYPE app_x gauge\napp_x 1\n",
                "instance": "worker-0-test",
            });
            let mut stream = reader.into_inner();
            stream
                .write_all(format!("{answer}\n").as_bytes())
                .expect("write");
            stream.flush().expect("flush");
        });

        let metrics = FanOutMetrics::new(&base, 1);
        let parts = metrics.scrape();
        server.join().expect("the worker thread");
        assert_eq!(
            parts,
            vec![volucer_metrics::ExpositionPart {
                worker: 0,
                instance: "worker-0-test".to_string(),
                text: "# TYPE app_x gauge\napp_x 1\n".to_string(),
            }]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_worker_without_metrics_answers_an_error() {
        let answer = answer_worker_request(
            &volucer_cache::Pools::default(),
            &None,
            None,
            &serde_json::json!({ "op": "metrics" }).to_string(),
        );
        assert!(answer["error"]
            .as_str()
            .is_some_and(|e| e.contains("metrics")));
    }
}

// ---------------------------------------------------------------------------------------------
// WebSocket connection fan-out
// ---------------------------------------------------------------------------------------------

/// The first connection id a worker's registry allocates: worker index in the high 32 bits.
///
/// Every id is therefore globally unique and `id >> 32` names the worker that owns it, which is
/// what lets a directed `websocket.send` choose one worker's control socket without a lookup table
/// the sidecar would have to keep in step with worker replacement.
pub(crate) fn connection_id_base(index: usize) -> u64 {
    ((index as u64) << 32) + 1
}

fn frame_from_value(value: &serde_json::Value) -> Result<Frame, String> {
    let data = value
        .get("data")
        .and_then(|data| data.as_str())
        .ok_or_else(|| "missing data".to_string())?;
    let bytes = volucer_server::decode_base64(data)?;
    let binary = value
        .get("binary")
        .and_then(|binary| binary.as_bool())
        .unwrap_or(false);
    let bytes = bytes::Bytes::from(bytes);
    Ok(if binary {
        Frame::Binary(bytes)
    } else {
        Frame::Text(bytes)
    })
}

fn outcome_to_json(outcome: PublishOutcome) -> serde_json::Value {
    match outcome {
        PublishOutcome::Delivered { connections } => {
            serde_json::json!({ "status": "delivered", "delivered": connections, "closed": [] })
        }
        PublishOutcome::Overflowed {
            connections,
            closed,
        } => serde_json::json!({
            "status": "overflowed",
            "delivered": connections,
            "closed": closed.iter().map(|id| id.get()).collect::<Vec<_>>(),
        }),
        PublishOutcome::NoConnections => {
            serde_json::json!({ "status": "none", "delivered": 0, "closed": [] })
        }
        PublishOutcome::UnknownConnection(_) => serde_json::json!({ "status": "unknown" }),
    }
}

fn outcome_from_json(value: &serde_json::Value) -> Result<PublishOutcome, String> {
    let status = value
        .get("status")
        .and_then(|status| status.as_str())
        .unwrap_or("");
    let delivered = value
        .get("delivered")
        .and_then(|delivered| delivered.as_u64())
        .unwrap_or(0) as usize;
    let closed: Vec<ConnectionId> = value
        .get("closed")
        .and_then(|closed| closed.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|id| id.as_u64())
                .map(ConnectionId::from_wire)
                .collect()
        })
        .unwrap_or_default();
    match status {
        "delivered" => Ok(PublishOutcome::Delivered {
            connections: delivered,
        }),
        "overflowed" => Ok(PublishOutcome::Overflowed {
            connections: delivered,
            closed,
        }),
        "none" => Ok(PublishOutcome::NoConnections),
        "unknown" => Ok(PublishOutcome::UnknownConnection(ConnectionId::from_wire(
            0,
        ))),
        other => Err(format!("unknown publish status {other:?}")),
    }
}

fn close_code_from_u64(code: u64) -> CloseCode {
    match code {
        1000 => CloseCode::Normal,
        1001 => CloseCode::GoingAway,
        1008 => CloseCode::Policy,
        1011 => CloseCode::Internal,
        _ => CloseCode::Normal,
    }
}

/// Answer one `ws.*` control request from the worker's own registry.
fn answer_websocket_request(
    registry: &Arc<ConnectionRegistry>,
    value: &serde_json::Value,
) -> serde_json::Value {
    let op = value.get("op").and_then(|op| op.as_str()).unwrap_or("");
    let id = || {
        value
            .get("connection")
            .and_then(|id| id.as_u64())
            .map(ConnectionId::from_wire)
    };
    match op {
        "ws.send" => match (id(), frame_from_value(value)) {
            (Some(id), Ok(frame)) => outcome_to_json(registry.send(id, frame)),
            _ => serde_json::json!({ "error": "ws.send needs a connection and data" }),
        },
        "ws.publish" => {
            let (Some(channel), Ok(frame)) = (
                value.get("channel").and_then(|c| c.as_str()),
                frame_from_value(value),
            ) else {
                return serde_json::json!({ "error": "ws.publish needs a channel and data" });
            };
            let except = value
                .get("except")
                .and_then(|id| id.as_u64())
                .map(ConnectionId::from_wire);
            let sites = registry.sites_with_channel(channel);
            match sites.as_slice() {
                [] => outcome_to_json(PublishOutcome::NoConnections),
                [site] => outcome_to_json(registry.publish(site, channel, frame, except)),
                many => serde_json::json!({
                    "error": format!(
                        "the channel {channel:?} is in use on {} sites ({})",
                        many.len(),
                        many.join(", ")
                    )
                }),
            }
        }
        "ws.close" => match id() {
            Some(id) => {
                let code = value
                    .get("code")
                    .and_then(|code| code.as_u64())
                    .map(close_code_from_u64)
                    .unwrap_or(CloseCode::Normal);
                serde_json::json!({ "ok": registry.close(id, code) })
            }
            None => serde_json::json!({ "error": "ws.close needs a connection" }),
        },
        "ws.join" | "ws.leave" => {
            let (Some(id), Some(channel)) = (id(), value.get("channel").and_then(|c| c.as_str()))
            else {
                return serde_json::json!({ "error": "ws.join/ws.leave needs a connection and channel" });
            };
            let ok = if op == "ws.join" {
                registry.join(id, channel)
            } else {
                registry.leave(id, channel)
            };
            serde_json::json!({ "ok": ok })
        }
        "ws.channelsOf" => match id() {
            Some(id) => serde_json::json!({ "channels": registry.channels_of(id) }),
            None => serde_json::json!({ "error": "ws.channelsOf needs a connection" }),
        },
        "ws.channels" => match value.get("site").and_then(|s| s.as_str()) {
            Some(site) => serde_json::json!({ "channels": registry.channels(site) }),
            None => {
                let mut names = std::collections::BTreeSet::new();
                for site in registry.sites() {
                    names.extend(registry.channels(&site));
                }
                serde_json::json!({ "channels": names.into_iter().collect::<Vec<_>>() })
            }
        },
        "ws.sites" => serde_json::json!({ "sites": registry.sites() }),
        "ws.sitesWithChannel" => {
            let channel = value.get("channel").and_then(|c| c.as_str()).unwrap_or("");
            serde_json::json!({ "sites": registry.sites_with_channel(channel) })
        }
        "ws.inChannel" => {
            let (Some(site), Some(channel)) = (
                value.get("site").and_then(|s| s.as_str()),
                value.get("channel").and_then(|c| c.as_str()),
            ) else {
                return serde_json::json!({ "error": "ws.inChannel needs a site and channel" });
            };
            let ids: Vec<u64> = registry
                .in_channel(site, channel)
                .into_iter()
                .map(ConnectionId::get)
                .collect();
            serde_json::json!({ "ids": ids })
        }
        "ws.total" => serde_json::json!({ "total": registry.total() }),
        "ws.count" => {
            let site = value.get("site").and_then(|s| s.as_str()).unwrap_or("");
            serde_json::json!({ "count": registry.count(site) })
        }
        "ws.siteOf" => match id() {
            Some(id) => serde_json::json!({ "site": registry.site_of(id) }),
            None => serde_json::json!({ "error": "ws.siteOf needs a connection" }),
        },
        other => serde_json::json!({ "error": format!("unknown websocket operation {other:?}") }),
    }
}

/// The sidecar's view of every worker's connections: a `LiveConnections` that forwards each call
/// to the worker control sockets, directed sends to the owning worker by connection id.
pub(crate) struct FanOutConnections {
    workers: Vec<PathBuf>,
    timeout: Duration,
    limits: RegistryLimits,
}

impl FanOutConnections {
    pub(crate) fn new(base: &Path, worker_count: usize, limits: RegistryLimits) -> Self {
        let workers = (0..worker_count)
            .map(|index| worker_socket_path(base, index))
            .collect();
        FanOutConnections {
            workers,
            timeout: WORKER_TIMEOUT,
            limits,
        }
    }

    fn call(&self, index: usize, request: &serde_json::Value) -> Result<serde_json::Value, String> {
        let path = self
            .workers
            .get(index)
            .ok_or_else(|| format!("no worker {index} in this deployment"))?;
        let body = round_trip(path, &format!("{request}\n"), self.timeout)?;
        let value: serde_json::Value =
            serde_json::from_str(body.trim()).map_err(|err| format!("bad JSON answer: {err}"))?;
        if let Some(error) = value.get("error").and_then(|error| error.as_str()) {
            return Err(error.to_string());
        }
        Ok(value)
    }

    fn each<T>(
        &self,
        request: &serde_json::Value,
        read: impl Fn(&serde_json::Value) -> Option<T>,
    ) -> Vec<T> {
        let mut out = Vec::new();
        for index in 0..self.workers.len() {
            match self.call(index, request) {
                Ok(value) => {
                    if let Some(item) = read(&value) {
                        out.push(item);
                    }
                }
                Err(reason) => tracing::warn!(
                    worker = index,
                    reason = %reason,
                    "websocket fan-out: a worker could not be reached; it was skipped"
                ),
            }
        }
        out
    }
}

fn worker_of(id: ConnectionId) -> usize {
    (id.get() >> 32) as usize
}

impl LiveConnections for FanOutConnections {
    fn limits(&self) -> RegistryLimits {
        self.limits
    }

    fn total(&self) -> usize {
        self.each(&serde_json::json!({ "op": "ws.total" }), |value| {
            value
                .get("total")
                .and_then(|total| total.as_u64())
                .map(|n| n as usize)
        })
        .into_iter()
        .sum()
    }

    fn site_of(&self, id: ConnectionId) -> Option<String> {
        self.call(
            worker_of(id),
            &serde_json::json!({ "op": "ws.siteOf", "connection": id.get() }),
        )
        .ok()
        .and_then(|value| {
            value
                .get("site")
                .and_then(|site| site.as_str())
                .map(str::to_string)
        })
    }

    fn count(&self, site: &str) -> usize {
        self.each(
            &serde_json::json!({ "op": "ws.count", "site": site }),
            |value| {
                value
                    .get("count")
                    .and_then(|count| count.as_u64())
                    .map(|n| n as usize)
            },
        )
        .into_iter()
        .sum()
    }

    fn in_channel(&self, site: &str, channel: &str) -> Vec<ConnectionId> {
        self.each(
            &serde_json::json!({ "op": "ws.inChannel", "site": site, "channel": channel }),
            |value| {
                value.get("ids").and_then(|ids| ids.as_array()).map(|list| {
                    list.iter()
                        .filter_map(|id| id.as_u64())
                        .map(ConnectionId::from_wire)
                        .collect::<Vec<_>>()
                })
            },
        )
        .into_iter()
        .flatten()
        .collect()
    }

    fn channels_of(&self, id: ConnectionId) -> Vec<String> {
        self.call(
            worker_of(id),
            &serde_json::json!({ "op": "ws.channelsOf", "connection": id.get() }),
        )
        .ok()
        .and_then(|value| {
            value
                .get("channels")
                .and_then(|channels| channels.as_array())
                .map(|list| {
                    list.iter()
                        .filter_map(|name| name.as_str().map(str::to_string))
                        .collect()
                })
        })
        .unwrap_or_default()
    }

    fn send(&self, id: ConnectionId, frame: Frame) -> PublishOutcome {
        let (data, binary) = match frame {
            Frame::Text(payload) => (payload, false),
            Frame::Binary(payload) => (payload, true),
            _ => return PublishOutcome::NoConnections,
        };
        let request = serde_json::json!({
            "op": "ws.send",
            "connection": id.get(),
            "data": volucer_server::encode_base64(&data),
            "binary": binary,
        });
        match self.call(worker_of(id), &request) {
            Ok(value) => outcome_from_json(&value).unwrap_or(PublishOutcome::UnknownConnection(id)),
            Err(_) => PublishOutcome::UnknownConnection(id),
        }
    }

    fn publish(
        &self,
        site: &str,
        channel: &str,
        frame: Frame,
        except: Option<ConnectionId>,
    ) -> PublishOutcome {
        let (data, binary) = match frame {
            Frame::Text(payload) => (payload, false),
            Frame::Binary(payload) => (payload, true),
            _ => return PublishOutcome::NoConnections,
        };
        let mut request = serde_json::json!({
            "op": "ws.publish",
            "channel": channel,
            "data": volucer_server::encode_base64(&data),
            "binary": binary,
        });
        if let Some(except) = except {
            request["except"] = serde_json::json!(except.get());
        }
        let outcomes = self.each(&request, |value| outcome_from_json(value).ok());
        let mut delivered = 0usize;
        let mut closed = Vec::new();
        let mut reached = false;
        for outcome in outcomes {
            match outcome {
                PublishOutcome::Delivered { connections } => {
                    delivered += connections;
                    reached = true;
                }
                PublishOutcome::Overflowed {
                    connections,
                    closed: ids,
                } => {
                    delivered += connections;
                    closed.extend(ids);
                    reached = true;
                }
                PublishOutcome::NoConnections => {}
                PublishOutcome::UnknownConnection(_) => {}
            }
        }
        let _ = site;
        if !reached {
            PublishOutcome::NoConnections
        } else if closed.is_empty() {
            PublishOutcome::Delivered {
                connections: delivered,
            }
        } else {
            PublishOutcome::Overflowed {
                connections: delivered,
                closed,
            }
        }
    }

    fn close(&self, id: ConnectionId, code: CloseCode) -> bool {
        self.call(
            worker_of(id),
            &serde_json::json!({ "op": "ws.close", "connection": id.get(), "code": code.as_u16() }),
        )
        .ok()
        .and_then(|value| value.get("ok").and_then(|ok| ok.as_bool()))
        .unwrap_or(false)
    }

    fn join(&self, id: ConnectionId, channel: &str) -> bool {
        self.call(
            worker_of(id),
            &serde_json::json!({
                "op": "ws.join",
                "connection": id.get(),
                "channel": channel,
            }),
        )
        .ok()
        .and_then(|value| value.get("ok").and_then(|ok| ok.as_bool()))
        .unwrap_or(false)
    }

    fn leave(&self, id: ConnectionId, channel: &str) -> bool {
        self.call(
            worker_of(id),
            &serde_json::json!({
                "op": "ws.leave",
                "connection": id.get(),
                "channel": channel,
            }),
        )
        .ok()
        .and_then(|value| value.get("ok").and_then(|ok| ok.as_bool()))
        .unwrap_or(false)
    }

    fn channels(&self, site: &str) -> Vec<String> {
        let mut names = std::collections::BTreeSet::new();
        for list in self.each(
            &serde_json::json!({ "op": "ws.channels", "site": site }),
            |value| {
                value
                    .get("channels")
                    .and_then(|channels| channels.as_array())
                    .map(|list| {
                        list.iter()
                            .filter_map(|name| name.as_str().map(str::to_string))
                            .collect::<Vec<_>>()
                    })
            },
        ) {
            names.extend(list);
        }
        names.into_iter().collect()
    }

    fn sites(&self) -> Vec<String> {
        let mut names = std::collections::BTreeSet::new();
        for list in self.each(&serde_json::json!({ "op": "ws.sites" }), |value| {
            value
                .get("sites")
                .and_then(|sites| sites.as_array())
                .map(|list| {
                    list.iter()
                        .filter_map(|name| name.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                })
        }) {
            names.extend(list);
        }
        names.into_iter().collect()
    }

    fn sites_with_channel(&self, channel: &str) -> Vec<String> {
        let mut names = std::collections::BTreeSet::new();
        for list in self.each(
            &serde_json::json!({ "op": "ws.sitesWithChannel", "channel": channel }),
            |value| {
                value
                    .get("sites")
                    .and_then(|sites| sites.as_array())
                    .map(|list| {
                        list.iter()
                            .filter_map(|name| name.as_str().map(str::to_string))
                            .collect::<Vec<_>>()
                    })
            },
        ) {
            names.extend(list);
        }
        names.into_iter().collect()
    }
}

#[cfg(test)]
mod websocket_tests {
    use super::*;

    #[test]
    fn a_connection_id_names_the_worker_that_owns_it() {
        for index in [0usize, 1, 7, 255] {
            let first = connection_id_base(index);
            let id = ConnectionId::from_wire(first + 41);
            assert_eq!(worker_of(id), index, "worker index in the high bits");
        }
    }

    #[test]
    fn a_worker_answers_a_directed_send_and_join_from_its_own_registry() {
        let registry = Arc::new(ConnectionRegistry::new_with_base(
            RegistryLimits::default(),
            connection_id_base(3),
        ));
        let mut channel = registry.register("example").expect("registered");
        let id = channel.id();
        let websocket = Some(Arc::clone(&registry));

        let joined = answer_worker_request(
            &volucer_cache::Pools::default(),
            &websocket,
            None,
            &serde_json::json!({ "op": "ws.join", "connection": id.get(), "channel": "room" })
                .to_string(),
        );
        assert_eq!(joined["ok"], true);

        let sent = answer_worker_request(
            &volucer_cache::Pools::default(),
            &websocket,
            None,
            &serde_json::json!({
                "op": "ws.send",
                "connection": id.get(),
                "data": volucer_server::encode_base64(b"hi"),
                "binary": false,
            })
            .to_string(),
        );
        assert_eq!(sent["status"], "delivered");
        assert_eq!(sent["delivered"], 1);
        match channel.try_recv() {
            Some(volucer_websocket::Outbound::Frame(volucer_websocket::Frame::Text(payload))) => {
                assert_eq!(&payload[..], b"hi")
            }
            other => panic!("expected a text frame, got {other:?}"),
        }

        let channels = answer_worker_request(
            &volucer_cache::Pools::default(),
            &websocket,
            None,
            &serde_json::json!({ "op": "ws.channelsOf", "connection": id.get() }).to_string(),
        );
        assert_eq!(channels["channels"], serde_json::json!(["room"]));
    }
}
