//! The `volucer_kv_calls_total` / `volucer_lock_calls_total` sets: closed labels and absolute counts.

use volucer_metrics::calls::{self, Outcome};
use volucer_metrics::Registry;

fn registry_with_the_set() -> Registry {
    let registry = Registry::new();
    calls::describe(&registry);
    registry
}

#[test]
fn publishes_kv_calls_with_storage_operation_and_outcome() {
    let registry = registry_with_the_set();
    calls::publish_kv(&registry, "sessions", "get", Outcome::Ok, 3);
    calls::publish_kv(&registry, "sessions", "get", Outcome::Ok, 3);

    let rendered = registry.render();
    assert!(
        rendered.contains(
            "volucer_kv_calls_total{operation=\"get\",outcome=\"ok\",storage=\"sessions\"} 3\n"
        ),
        "publishing the same total twice must not accumulate: {rendered}"
    );
    assert!(
        rendered.contains("# TYPE volucer_kv_calls_total counter\n"),
        "{rendered}"
    );
    assert_eq!(registry.refused_series(), Vec::new());
}

#[test]
fn publishes_lock_calls_with_operation_and_outcome() {
    let registry = registry_with_the_set();
    for outcome in Outcome::ALL {
        calls::publish_lock(&registry, "acquire", outcome, outcome.index() as u64 + 1);
    }

    let rendered = registry.render();
    for expected in [
        "volucer_lock_calls_total{operation=\"acquire\",outcome=\"ok\"} 1\n",
        "volucer_lock_calls_total{operation=\"acquire\",outcome=\"contended\"} 2\n",
        "volucer_lock_calls_total{operation=\"acquire\",outcome=\"refused\"} 3\n",
        "volucer_lock_calls_total{operation=\"acquire\",outcome=\"unknown_state\"} 4\n",
    ] {
        assert!(
            rendered.contains(expected),
            "missing {expected:?} in:\n{rendered}"
        );
    }
    assert!(
        rendered.contains("# TYPE volucer_lock_calls_total counter\n"),
        "{rendered}"
    );
}

/// The operation lists are the verbs the namespaces actually match on, spelled out so a rename on
/// one side cannot silently drop the other side's series.
#[test]
fn the_operation_lists_are_closed_and_named_as_the_namespaces_serve_them() {
    assert_eq!(
        calls::KV_OPERATIONS,
        [
            "get",
            "set",
            "setIfAbsent",
            "has",
            "delete",
            "clear",
            "ttl",
            "getMultiple",
            "setMultiple"
        ]
    );
    assert_eq!(
        calls::LOCK_OPERATIONS,
        [
            "acquire",
            "try_acquire",
            "release",
            "release_all",
            "exists",
            "holders",
            "update_ttl"
        ]
    );
    assert_eq!(Outcome::ALL.len(), Outcome::COUNT);
}
