//! `[server].threads`: the one key that lets a deployment say how many cores it may use.
//!
//! `tokio` sizes its multi-threaded runtime from `std::thread::available_parallelism()`, which
//! reports the *machine's* CPU count. A process pinned by `taskset`, capped by a cgroup quota, or
//! sharing a large host therefore starts more runtime threads than it has cores, and pays for the
//! oversubscription. Measured on a 12-core host pinned to 9 cores, the same proxy work cost
//! **44.2 µs/request at 9 workers and 45.7 µs/request at 12** — small, but it is a cost an operator
//! can neither see nor remove without this key.
//!
//! An absent key now resolves to **half the cores, rounded up**, for every process rather than
//! only one with embedded interpreter lanes: a Volucer process is never only a runtime (backend
//! processes run on the same cores), and half the cores sat inside the measured plateau at every
//! worker count from 8 to 64. See `ServerSettings::threads_for` for the measurements.

use super::*;

/// The environment lock every test here that touches `TOKIO_WORKER_THREADS` holds, because the
/// variable is process-wide and `cargo test` runs these in parallel within one binary.
fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Run `body` with `TOKIO_WORKER_THREADS` removed, restoring the previous value afterwards.
fn without_tokio_env(body: impl FnOnce()) {
    let _serial = env_lock();
    let previous = std::env::var_os("TOKIO_WORKER_THREADS");
    std::env::remove_var("TOKIO_WORKER_THREADS");
    body();
    match previous {
        Some(value) => std::env::set_var("TOKIO_WORKER_THREADS", value),
        None => std::env::remove_var("TOKIO_WORKER_THREADS"),
    }
}

#[test]
fn absence_is_still_no_key_in_the_file() {
    // `threads()` reports what the deployment wrote, not the resolved default: `volucer check`
    // uses it to tell "written" from "defaulted". The resolved answer is `threads_for()`.
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\n";
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("valid");
    assert_eq!(config.server.threads(), None);
}

#[test]
fn a_written_number_is_what_the_runtime_gets() {
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\nthreads = 9\n";
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("valid");
    assert_eq!(config.server.threads(), Some(9));
    assert_eq!(config.server.threads_for(), Some(9));
}

#[test]
fn zero_is_refused_rather_than_read_as_no_threads() {
    // A runtime with no worker threads cannot make progress, so the failure mode of accepting this
    // is a listener that binds, accepts, and answers nothing — which reads as a hung backend rather
    // than as a bad key. Refusing it names the key instead.
    //
    // `from_toml` only deserializes; `validate` is what refuses a syntactically valid value, so the
    // test has to run both — the same two steps `serve` performs.
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\nthreads = 0\n";
    let config = Config::from_toml(text).expect("threads = 0 is valid TOML");
    let err = config
        .validate()
        .expect_err("zero worker threads is refused");
    let message = err.to_string();
    assert!(
        message.contains("threads"),
        "the refusal has to name the key, got: {message}"
    );
    assert!(
        message.contains("omit"),
        "the refusal has to say absence is how to size it from the machine, got: {message}"
    );
}

#[test]
fn an_absent_key_defaults_to_half_the_cores_rounded_up() {
    // Measured on the 12-core attach rig: with 12 attach workers, 6 threads answered 71-74k rps
    // against the one-per-core default's 58k, and was best or within noise at 8, 12, 16, 24, 32,
    // 48 and 64 workers. Embedded lanes measured the same rule first (p99 2.06 ms at twelve
    // threads against 1.44 ms at six, on two different machines). It applies now whether or not
    // the process runs lanes, because a backend process is as much an extra runnable thread as an
    // embedded lane is.
    without_tokio_env(|| {
        let text = "[server]\nhttp = \"127.0.0.1:8080\"\n";
        let config = Config::from_toml(text).expect("parses");
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        assert_eq!(
            config.server.threads_for(),
            Some(cores.div_ceil(2).max(1)),
            "the default is half the available cores, rounded up"
        );
    });
}

#[test]
fn a_runtime_always_keeps_at_least_one_thread() {
    // A runtime with no worker threads cannot make progress at all, so the floor is one even on a
    // one-core host.
    without_tokio_env(|| {
        let text = "[server]\nhttp = \"127.0.0.1:8080\"\n";
        let config = Config::from_toml(text).expect("parses");
        let sized = config.server.threads_for().expect("a default");
        assert!(sized >= 1, "a runtime must always keep a worker thread");
    });
}

#[test]
fn a_written_number_is_never_adjusted() {
    // The rule fills a *default*, not a decision. An operator who sized the runtime from their own
    // measurement knows more about their deployment than this does, and a default that overrode
    // them would be help that is hard to undo.
    without_tokio_env(|| {
        let text = "[server]\nhttp = \"127.0.0.1:8080\"\nthreads = 3\n";
        let config = Config::from_toml(text).expect("parses");
        assert_eq!(config.server.threads_for(), Some(3));
    });
}

#[test]
fn tokio_worker_threads_still_wins_when_the_key_is_absent() {
    // The environment variable is tokio's own and was the only way to size the runtime before the
    // key existed; leaving the answer as `None` lets tokio read, parse and validate it, rather
    // than this code second-guessing a value it does not own.
    without_tokio_env(|| {
        std::env::set_var("TOKIO_WORKER_THREADS", "5");
        let text = "[server]\nhttp = \"127.0.0.1:8080\"\n";
        let config = Config::from_toml(text).expect("parses");
        assert_eq!(config.server.threads_for(), None);
    });
}
