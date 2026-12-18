use super::*;

#[test]
fn the_two_front_ends_default_to_the_same_body_limit() {
    // The property the config key exists for: one answer, whichever protocol a request arrived on.
    // These are two independent `Default` impls in two crates, so nothing but this assertion stops
    // them drifting — and a drift would be invisible, because it would only show as one protocol
    // accepting an upload the other refuses.
    assert_eq!(
        HttpLimits::default().max_body_bytes,
        volucer_core::config::DEFAULT_MAX_BODY_BYTES
    );
    assert_eq!(
        volucer_core::config::DEFAULT_MAX_BODY_BYTES,
        32 * 1024 * 1024
    );
}

/// The registry a drain depends on, tested without a socket.
///
/// These are the three properties the drain's correctness rests on: a token registered *after* the
/// stop is asked has already been cancelled (so the race at the accept boundary cannot lose a
/// connection), forgetting one connection leaves its siblings, and `cancel_all` reaches every one.
#[test]
fn a_connection_registered_after_the_stop_is_already_cancelled() {
    let registry = ConnectionRegistry::new();
    let stopping = AtomicBool::new(false);

    let (first, first_token) = registry.register(&stopping);
    assert!(!first_token.is_cancelled());

    // The stop lands between accepting this connection and spawning its task.
    stopping.store(true, Ordering::SeqCst);
    let (second, second_token) = registry.register(&stopping);

    assert!(
        second_token.is_cancelled(),
        "a connection admitted during a stop must be told to finish immediately, or the drain \
         waits for a request it will never serve"
    );
    assert_eq!(registry.open_count(), 2, "both are tracked whoever stops");

    registry.forget(first);
    registry.forget(second);
}

#[test]
fn forgetting_one_connection_leaves_its_siblings_tracked() {
    let registry = ConnectionRegistry::new();
    let stopping = AtomicBool::new(false);

    let (first, _first_token) = registry.register(&stopping);
    let (_second, _second_token) = registry.register(&stopping);
    registry.forget(first);
    registry.forget(first);

    assert_eq!(
        registry.open_count(),
        1,
        "forgetting is idempotent and must not remove a sibling"
    );
}

#[test]
fn cancel_all_reaches_every_open_connection() {
    let registry = ConnectionRegistry::new();
    let stopping = AtomicBool::new(false);

    let tokens: Vec<_> = (0..3).map(|_| registry.register(&stopping).1).collect();
    registry.cancel_all();

    for (index, token) in tokens.iter().enumerate() {
        assert!(token.is_cancelled(), "connection {index} was not cancelled");
    }
}

/// The drain budget is a documented default, not an accident of a derived `Default`.
///
/// `ListenerSettings` lost its `#[derive(Default)]` for exactly this: a derived default would give
/// the drain a zero budget, so every connection would be abandoned the instant a stop arrived —
/// which is the bug the field exists to fix, reintroduced in the tests that should catch it.
#[test]
fn a_default_settings_drains_instead_of_abandoning() {
    assert_eq!(
        ListenerSettings::default().shutdown_timeout,
        std::time::Duration::from_millis(volucer_core::config::DEFAULT_SHUTDOWN_TIMEOUT_MS)
    );
    assert!(
        !ListenerSettings::default().shutdown_timeout.is_zero(),
        "a zero budget means a stop truncates every in-flight response"
    );
}

/// The drain waits for a connection that finishes inside its budget.
///
/// The registry is shrunk by a second thread after a delay the test controls, which is exactly the
/// shape of a live connection completing: the drain must still be waiting when it happens, and must
/// return as soon as the last one goes rather than burning the full budget.
#[test]
fn the_drain_returns_as_soon_as_the_last_connection_finishes() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let registry = Arc::new(ConnectionRegistry::new());
    let stopping = AtomicBool::new(false);
    let (id, _token) = registry.register(&stopping);

    let finisher = {
        let registry = Arc::clone(&registry);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            registry.forget(id);
        })
    };

    let started = std::time::Instant::now();
    runtime.block_on(drain_until(&registry, Duration::from_secs(30)));
    let waited = started.elapsed();
    finisher.join().expect("the finisher thread");

    assert!(
        waited >= Duration::from_millis(120),
        "the drain returned before the connection finished: it does not actually wait"
    );
    assert!(
        waited < Duration::from_secs(5),
        "the drain burned its whole budget after the last connection finished: {waited:?}"
    );
    assert_eq!(registry.open_count(), 0, "the connection was forgotten");
}

/// A drain with nothing to wait for returns immediately, and cancels nothing it does not have.
#[test]
fn an_empty_drain_returns_at_once() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let registry = ConnectionRegistry::new();

    let started = std::time::Instant::now();
    runtime.block_on(drain_until(&registry, Duration::from_secs(30)));

    assert!(
        started.elapsed() < Duration::from_secs(1),
        "an idle listener must not hold a stop for its whole budget"
    );
}

/// A zero budget returns immediately even with a connection still open — the deliberate opt-out.
///
/// This is the one case where a truncated response is the chosen outcome, so the assertion is that
/// the drain does *not* wait: a deployment that asks for an instant recycle and then waits thirty
/// seconds would have a setting that does nothing.
#[test]
fn a_zero_budget_does_not_wait() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let registry = ConnectionRegistry::new();
    let stopping = AtomicBool::new(false);
    let (_id, _token) = registry.register(&stopping);

    let started = std::time::Instant::now();
    runtime.block_on(drain_until(&registry, Duration::ZERO));

    assert!(
        started.elapsed() < Duration::from_millis(200),
        "a zero budget must not wait for connections it has decided to abandon"
    );
    assert_eq!(
        registry.open_count(),
        1,
        "the test's own connection is still registered — the drain does not remove entries, the \
         connection task does"
    );
}

/// The deadline is honoured: an unresponsive connection does not hold the stop for ever.
#[test]
fn a_connection_that_never_finishes_hits_the_deadline() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let registry = ConnectionRegistry::new();
    let stopping = AtomicBool::new(false);
    let (_id, token) = registry.register(&stopping);

    let started = std::time::Instant::now();
    runtime.block_on(drain_until(&registry, Duration::from_millis(150)));
    let waited = started.elapsed();

    assert!(
        waited >= Duration::from_millis(150),
        "the drain gave up before its deadline: {waited:?}"
    );
    assert!(
        waited < Duration::from_secs(5),
        "the drain overran its deadline badly: {waited:?}"
    );
    assert!(
        token.is_cancelled(),
        "the connection was asked to finish before the deadline was waited out"
    );
}
