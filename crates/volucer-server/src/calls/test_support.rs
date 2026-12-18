//! Builders shared by the namespaces' unit tests.

use volucer_worker::Call;

/// A call with no params, for the methods that take none.
pub(super) fn call(name: &str) -> Call {
    Call {
        name: name.to_string(),
        params: serde_json::Value::Null,
        traceparent: None,
        token: None,
    }
}

/// A call with `params`, which is what most of these tests need.
///
/// Named `call_with` rather than per-service, because the envelope is the same for every namespace and
/// a `lock_call`/`jobs_call` pair would be the same four lines twice.
pub(super) fn call_with(name: &str, params: serde_json::Value) -> Call {
    Call {
        name: name.to_string(),
        params,
        traceparent: None,
        token: None,
    }
}
