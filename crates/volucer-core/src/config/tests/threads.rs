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

#[test]
fn lanes_halve_the_runtime_thread_count_rather_than_subtracting_from_it() {
    // A lane is a CPU-bound thread the runtime's default does not count, so a process running lanes
    // must not also start one runtime thread per core. Measured on a 12-core host with eight lanes: the
    // old default (12 runtime threads) gave p99 2.07 ms and 154k rps, six gave p99 1.44 ms and 165k.
    //
    // The rule is half the cores rather than cores-minus-lanes, because a runtime thread blocks on I/O
    // and on wake-ups that a lane hands it: replacing it one-for-one with a CPU-bound lane starves the
    // front-end instead of relieving it. Four threads cost 25% of throughput at the lowest total thread
    // count measured, which is what refuted the subtraction.
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\n";
    let config = Config::from_toml(text).expect("parses");
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);

    // With no lanes the answer is still `None`, because "no opinion" must stay distinguishable from a
    // number this code invented: a deployment with no embedded backend keeps `tokio`'s own sizing.
    assert_eq!(config.server.threads_for(0), None);

    // With lanes it is a number, and it is half the cores rounded up.
    assert_eq!(config.server.threads_for(8), Some(cores.div_ceil(2).max(1)));

    // The lane count itself no longer changes the answer, which is the whole difference from the
    // subtraction that was measured and refuted.
    assert_eq!(
        config.server.threads_for(2),
        config.server.threads_for(usize::MAX / 2)
    );
}

#[test]
fn a_runtime_always_keeps_at_least_one_thread() {
    // A runtime with no worker threads cannot make progress at all, so the floor is one even on a
    // one-core host.
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\n";
    let config = Config::from_toml(text).expect("parses");
    let sized = config.server.threads_for(64).expect("lanes present");
    assert!(sized >= 1, "a runtime must always keep a worker thread");
}

#[test]
fn a_written_number_is_never_adjusted_by_the_lane_count() {
    // The rule corrects a *default*, not a decision. An operator who sized the runtime from their own
    // measurement knows more about their deployment than this does, and a default that overrode them
    // would be help that is hard to undo.
    let text = "[server]\nhttp = \"127.0.0.1:8080\"\nthreads = 3\n";
    let config = Config::from_toml(text).expect("parses");
    assert_eq!(config.server.threads_for(8), Some(3));
    assert_eq!(config.server.threads_for(0), Some(3));
}
