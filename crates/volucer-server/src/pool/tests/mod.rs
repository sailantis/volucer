//! Unit tests for the `spawn_cgi` pool, grouped by the submodule whose behaviour they pin.

use super::*;

/// Serialise the unit tests in this module that need a loopback port.
///
/// The same reasoning as `tests/common::serial`, which the integration tests use, applied one
/// layer down: `port_is_free_reports_the_truth` releases an ephemeral port and then asserts it
/// can be bound again, and "can I bind this port" is a fact about the whole machine, not about
/// this test. Fifteen other tests in this workspace bind ephemeral ports while it runs, so the
/// assertion was racing them for a port number the OS had just handed back. It failed only on
/// macos-latest, where the released port sits in the ephemeral range that the next `bind(0)`
/// picks from first, which is why it looked platform-specific rather than like a race.
fn port_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

mod address;
mod exchange;
mod launch;
#[cfg(unix)]
mod slot;
mod startup;
