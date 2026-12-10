//! `[server].threads`: the one key that lets a deployment say how many cores it may use.
//!
//! `tokio` sizes its multi-threaded runtime from `std::thread::available_parallelism()`, which
//! reports the *machine's* CPU count. A process pinned by `taskset`, capped by a cgroup quota, or
//! sharing a large host therefore starts more runtime threads than it has cores, and pays for the
//! oversubscription. Measured on a 12-core host pinned to 9 cores, the same proxy work cost
//! **44.2 µs/request at 9 workers and 45.7 µs/request at 12** — small, but it is a cost an operator
//! can neither see nor remove without this key.

use super::*;

#[test]
fn absence_means_let_tokio_size_the_runtime_from_the_machine() {
    // The upgrade promise: every existing configuration keeps the behaviour it had before the key
    // existed. `None` is not "zero threads" — it is "no opinion", which is what `worker_threads` is
    // only called with a value for.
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
