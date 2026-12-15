//! A shared invalidation epoch, read from a server another process owns.
//!
//! # Why this is not in the store
//!
//! [`crate::store::Store`] is synchronous and holds no socket, which is what lets its tests run with no
//! runtime and makes the hit path a lock and a clone. A shared epoch needs one asynchronous read, so it lives
//! here and the request path calls it **before** the store, handing the value in through
//! [`crate::store::Store::observe_epoch`].
//!
//! That split is the whole design: the store compares numbers it already has, and the only I/O is one small
//! read that happens at most once per `epoch_refresh`.
//!
//! # Why the read needs no script, and the write does
//!
//! The comparison that has to be atomic — "is this entry older than a purge?" — happens **at lookup**, on a
//! value the reader has already fetched. Nothing on the read path is conditional: a `GET` is one command,
//! atomic by construction, and the store compares numbers it already has.
//!
//! The alternative, refusing a fill at insert, would need compare-and-write *there* and would therefore put a
//! script on the request path. Varnish does not do that either: it appends to a ban list and evaluates objects
//! against it on serve. This is the same idea with the ban list replaced by a counter and per-URL records.
//!
//! The **write** is a compare-and-set, and it does need a script: [`EpochReader::publish`] may only ever raise
//! the fleet's counter, because epochs come from per-process counters that are unrelated to each other — two
//! instances that have purged once both produce `1`, so a plain `SET` lets a slower one overwrite a higher
//! value. `SET ... GT` is the one-command form and is unavailable on the Redis this project tests against
//! (7.0.15 lists neither `GT` nor `LT` in `HELP SET`), which leaves [`PUBLISH_SCRIPT`]. It is the only Lua in
//! the cache, and it is on the invalidate path — never the hit path.
//!
//! # Fail-open, and what "open" means here
//!
//! A read that fails or times out leaves the local counter alone. That is the **fail-closed** direction for
//! invalidation even though it is the fail-open direction for availability: the store keeps whatever epoch it
//! last observed, which is at worst stale by one `epoch_refresh`, and a purge this process performed itself
//! advances its own counter immediately. Nothing is ever made *fresh* by a failed read — only less promptly
//! stale.

use std::sync::atomic::{AtomicU64, Ordering};

use redis::aio::ConnectionManager;
use redis::AsyncCommands;

use volucer_core::cache::SharedCacheSettings;

/// The key a pool's epoch lives under, relative to the pool's prefix.
///
/// **No pool-name suffix**, unlike every entry key, because the prefix already ends in one — `Pools` appends
/// the pool's name when it resolves the settings. Writing it twice would give two pools with one prefix
/// different counters, which is the opposite of what the prefix is for.
const EPOCH_SUFFIX: &str = "epoch";

/// Write the epoch **only if it is greater** than what the server holds, atomically.
///
/// The whole reason this is a script rather than `SET ... GT`: `GT` is unavailable on the Redis this project
/// tests against (7.0.15 answers a syntax error and `HELP SET` lists neither `GT` nor `LT`), and a
/// read-then-`SET` from the client is two operations with a window between them — precisely the window that
/// lets a slower instance overwrite a higher epoch.
///
/// `ARGV[1]` is the candidate epoch. A missing key compares as `0`, so the first publish always writes.
/// Returns `1` when it wrote and `0` when the server already held an equal or greater value; neither is an
/// error, because two processes publishing the same epoch agree.
///
/// **The comparison converts, not compares bytes**: `tonumber` on both sides, so `9` does not look greater
/// than `10` the way the string `"9" > "10"` would.
const PUBLISH_SCRIPT: &str = r#"
local current = redis.call('GET', KEYS[1])
local candidate = tonumber(ARGV[1])
if current and tonumber(current) >= candidate then
    return 0
end
redis.call('SET', KEYS[1], ARGV[1])
return 1
"#;

/// A shared epoch, and the connection that reads it.
pub struct EpochReader {
    /// The pooled client, shared with nothing else: an epoch read is one small command, so a second pool of
    /// the same deployment dials its own.
    connection: ConnectionManager,
    /// The full key, resolved once.
    key: String,
    /// How long one read may take before the reader gives up and keeps its local value.
    timeout: std::time::Duration,
    /// The display-safe address, for a log line.
    address: String,
    /// The last value successfully read, so a failed read can report what it has rather than zero.
    last: AtomicU64,
}

impl std::fmt::Debug for EpochReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The address is the **redacted** one: a URL may carry a password, and a `Debug` that printed it would
        // put a credential into whatever log line or panic message happened to format this.
        f.debug_struct("EpochReader")
            .field("server", &self.address)
            .field("key", &self.key)
            .field("last", &self.last.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl EpochReader {
    /// Connect to the pool's server, eagerly.
    ///
    /// Eagerly for the same reason `driver = "redis"` connects at startup: a deployment that asked for a
    /// shared epoch and cannot reach the server should learn that when it starts, not from a purge that only
    /// reached one instance.
    pub async fn connect(settings: &SharedCacheSettings, pool: &str) -> Result<Self, String> {
        let client = redis::Client::open(settings.url.as_str()).map_err(|err| {
            format!("cache pool {pool}: the shared epoch's URL is not usable: {err}")
        })?;
        let mut connection = ConnectionManager::new(client).await.map_err(|err| {
            format!(
                "cache pool {pool}: could not connect to {} for its shared epoch: {err}",
                settings.redacted_url()
            )
        })?;
        redis::cmd("PING")
            .query_async::<String>(&mut connection)
            .await
            .map_err(|err| {
                format!(
                    "cache pool {pool}: connected to {} for its shared epoch but it did not answer PING: {err}",
                    settings.redacted_url()
                )
            })?;

        Ok(EpochReader {
            connection,
            key: format!("{}{EPOCH_SUFFIX}", settings.key_prefix),
            timeout: settings.read_timeout.as_duration(),
            address: settings.redacted_url(),
            last: AtomicU64::new(0),
        })
    }

    /// The epoch, as the server states it.
    ///
    /// A missing key is `0`, which is the honest answer for a fleet that has never purged: every entry is
    /// stamped at least 0 and nothing is older than nothing. A failed read answers the last value this process
    /// saw, so a Redis that blinks does not walk the counter back to zero and make purged entries look fresh.
    pub async fn read(&self, pool: &str) -> u64 {
        let mut connection = self.connection.clone();
        let key = self.key.clone();
        let read = async move { connection.get::<_, Option<u64>>(&key).await };
        match tokio::time::timeout(self.timeout, read).await {
            Ok(Ok(value)) => {
                let value = value.unwrap_or(0);
                // **Monotonic even here**, so a replica that momentarily reported an older value cannot undo a
                // purge. `fetch_max` rather than a store.
                self.last.fetch_max(value, Ordering::AcqRel);
                value
            }
            Ok(Err(err)) => {
                let kept = self.last.load(Ordering::Acquire);
                tracing::warn!(
                    pool,
                    server = %self.address,
                    %err,
                    kept,
                    "a shared cache epoch could not be read; the last value this process saw stays in force"
                );
                kept
            }
            Err(_) => {
                let kept = self.last.load(Ordering::Acquire);
                tracing::warn!(
                    pool,
                    server = %self.address,
                    timeout = ?self.timeout,
                    kept,
                    "a shared cache epoch read timed out; the last value this process saw stays in force"
                );
                kept
            }
        }
    }

    /// Publish an epoch this process produced, so the rest of the fleet sees it.
    ///
    /// **A purge is not finished until this returns.** A local `INCR` that never reached the server would be a
    /// purge this instance applied and a peer never heard of — which is the failure a shared epoch exists to
    /// prevent, so the caller treats a failure here as a failed purge rather than as a warning.
    pub async fn publish(&self, epoch: u64) -> Result<(), String> {
        let mut connection = self.connection.clone();
        let key = self.key.clone();
        self.last.fetch_max(epoch, Ordering::AcqRel);
        // **A compare-and-set, because a plain `SET` is last-write-wins and this value must only ever rise.**
        //
        // Epochs come from each process's own `AtomicU64`, and those counters are per-process and unrelated:
        // two instances that have each purged once both produce `1`, while a third that has been running
        // produces `7`. A plain `SET` lets whichever publishes last decide, so a *slower* instance overwrites a
        // *higher* value and the fleet's counter moves down — and a process that starts afterwards reads the
        // lower number, stamps its entries with it, and a later purge cannot catch them.
        //
        // The `fetch_max` above does not help: it keeps a **reader** from walking back, which is a different
        // direction from keeping a **writer** from publishing a smaller number.
        //
        // `SET ... GT` is the one-command form and is **not available here**: this Redis lists neither `GT` nor
        // `LT` in `HELP SET` and answers `SET k v GT` with a syntax error. So it is a script, which is the same
        // shape the lock and jobs drivers already use — a check and a write that must be one operation. This is
        // the only Lua in the cache, and it is on the invalidate path rather than the hit path.
        let write = async move {
            redis::Script::new(PUBLISH_SCRIPT)
                .key(&key)
                .arg(epoch)
                .invoke_async::<i64>(&mut connection)
                .await?;
            Ok::<(), redis::RedisError>(())
        };
        match tokio::time::timeout(self.timeout, write).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(format!(
                "the shared cache epoch could not be published to {}: {err}",
                self.address
            )),
            Err(_) => Err(format!(
                "publishing the shared cache epoch to {} timed out after {:?}",
                self.address, self.timeout
            )),
        }
    }

    /// The last value this process read, without asking the server.
    pub fn last_seen(&self) -> u64 {
        self.last.load(Ordering::Acquire)
    }
}
