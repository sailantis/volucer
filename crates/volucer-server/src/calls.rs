//! What answers a worker's call.
//!
//! # Why a registry, and why here
//!
//! [`volucer_worker`]'s read loop sees a `CALL` and hands it to a callback, because whether `kv.get`
//! means anything is a question about the process's configuration and the frame layer has no business
//! knowing the answer. This module *is* the answer: a map from `"<namespace>.<verb>"` to something that
//! can serve it.
//!
//! It lives in `volucer-server` because that is what owns the things a call reaches — the worker pool
//! for `workers.list` and `workers.reset`, the configuration for `config.describe` — and because the
//! front-ends already depend on it. A registry in the CLI would be unreachable from the pool that has to
//! install the handler on each worker's channel.
//!
//! # The three control methods need no service at all
//!
//! `workers.list`, `workers.reset` and `config.describe` read machinery that already exists, so a control
//! plane is available from the first commit that installs a handler rather than after KV is written.
//! That was the argument for making the call path the foundation of the control plane, and this is
//! where it pays.
//!
//! # Capability is per backend
//!
//! A registry is built **for one backend's workers**, and the caller decides which namespaces go in it.
//! A worker serving the public gets a registry with no `workers` namespace, so it cannot restart its
//! siblings; an operator's worker gets one that can. A single process-wide registry would give every
//! worker every capability, which is the shape this module refuses.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use volucer_jobs::Pushed;
use volucer_lock::{Lease, Mode};
use volucer_worker::{Call, Return};

use crate::params::{decode_base64, encode_base64, Params};

/// Serves one namespace's calls.
///
/// `&self` and `Send + Sync`, because one registry is installed on every worker's channel in a pool and
/// those channels live on different threads. Whatever a handler accumulates belongs behind its own lock.
pub trait Namespace: Send + Sync {
    /// The prefix a call's name must start with, without the dot: `"kv"` for `"kv.get"`.
    ///
    /// Returned rather than stored so that a handler and the name it answers to are one thing. An
    /// implementation that computed this would be odd; one that returned a constant different from what
    /// its `serve` matches on is the bug this signature makes awkward.
    fn name(&self) -> &'static str;

    /// Answer one call. Never fails: an error is a [`Return`] that says so.
    ///
    /// The signature is deliberately not a `Result`. A call that cannot be served is an ordinary answer
    /// to an ordinary question — a missing key, a lock somebody else holds — and `Return` already
    /// carries the three outcomes that matter, including the one that says the effect is unknown.
    fn serve(&self, call: &Call) -> Return;
}

/// The set of namespaces one backend's workers may call.
/// A `BTreeMap` rather than a `HashMap`: the keys are read in a deterministic order when the registry
/// describes itself, and a `HashMap`'s iteration order is not stable — which turns "list the methods a
/// worker may call" into output that differs between runs.
///
/// # A namespace is installed *narrowed*, not merely chosen
///
/// The map holds one entry per namespace, and each entry wraps the namespace with the set of methods
/// this backend was granted. Choosing which namespaces to install was enough while a grant named a
/// whole namespace; a grant can now name one method (`workers.list`) or one verb on one storage
/// (`kv.cache.get`), so the filtering has to happen *inside* the namespace — after
/// [`MethodRegistry::serve`] has routed on the text before the first dot, and before the namespace
/// sees the call.
///
/// The wrapper is where that is decided, rather than in each namespace's `serve`, because a namespace
/// that had to know about grants would be a namespace that knew about configuration — and the six of
/// them would each have to get it right.
#[derive(Clone, Default)]
pub struct MethodRegistry {
    namespaces: BTreeMap<String, Arc<dyn Namespace>>,
}

impl std::fmt::Debug for MethodRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Hand-written because `dyn Namespace` is not `Debug`, and the names are more useful than the
        // handlers anyway.
        f.debug_struct("MethodRegistry")
            .field("namespaces", &self.namespaces.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl MethodRegistry {
    /// An empty registry, which refuses every call by name.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a namespace. A second handler for one name replaces the first.
    ///
    /// Replacing rather than refusing, because `serve` builds this once and a test builds it per case;
    /// an error would be a question with one answer at one call site and no answer at the other.
    #[must_use]
    pub fn with(mut self, namespace: impl Namespace + 'static) -> Self {
        self.namespaces
            .insert(namespace.name().to_string(), Arc::new(namespace));
        self
    }

    /// Add a namespace, serving only the calls `grants` permit.
    ///
    /// The empty set is legal and means the namespace serves nothing, which is what a grant that
    /// named only an unknown verb would produce — `Config::validate` refuses that, so an empty set
    /// here is reachable only from a test-built `Config`. It is not silently widened to "everything",
    /// because widening is what a mistake would need to *not* do.
    #[must_use]
    pub fn with_grants(
        mut self,
        namespace: impl Namespace + 'static,
        grants: Vec<volucer_core::config::Grant>,
    ) -> Self {
        let filtered = Filtered {
            inner: Arc::new(namespace),
            grants,
        };
        self.namespaces
            .insert(filtered.inner.name().to_string(), Arc::new(filtered));
        self
    }

    /// The namespaces this registry serves, sorted.
    pub fn names(&self) -> Vec<&str> {
        self.namespaces.keys().map(String::as_str).collect()
    }

    /// Whether this registry serves anything at all.
    pub fn is_empty(&self) -> bool {
        self.namespaces.is_empty()
    }

    /// Answer one call.
    ///
    /// **A method that is not registered is a `Return` error naming it**, not a dropped frame and not a
    /// dead worker. That is the whole of the "no handler" story at this level: the channel already
    /// refuses when *no registry* is installed, and this refuses when the registry is installed but the
    /// method is not in it, so the two failures are distinguishable in a log.
    pub fn serve(&self, call: &Call) -> Return {
        let Some((namespace, verb)) = call.name.split_once('.') else {
            return Return::refused(format!(
                "call {:?} is not \"<namespace>.<verb>\", so there is nothing to route it to",
                call.name
            ));
        };
        if namespace.is_empty() || verb.is_empty() {
            return Return::refused(format!(
                "call {:?} has an empty namespace or verb",
                call.name
            ));
        }
        match self.namespaces.get(namespace) {
            Some(handler) => handler.serve(call),
            None => Return::refused(format!(
                "no {} namespace is configured for this worker, so {} cannot be served",
                namespace, call.name
            )),
        }
    }
}

/// A namespace narrowed to the grants a backend was given.
///
/// Wraps rather than reimplements: the namespace answers exactly as it always did when the call is
/// granted, and the refusal for an ungranted one comes from here. That split is what keeps a
/// namespace from having to know that grants exist — and keeps one implementation of "is this call
/// granted", rather than six.
struct Filtered {
    inner: Arc<dyn Namespace>,
    /// The parsed `services` entries for this namespace, already filtered to it. Empty means this
    /// namespace serves nothing.
    grants: Vec<volucer_core::config::Grant>,
}

impl Namespace for Filtered {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn serve(&self, call: &Call) -> Return {
        if self.grants.iter().any(|grant| grant.covers(&call.name)) {
            return self.inner.serve(call);
        }
        // **A refusal that names what is missing, not merely that something is.** An application
        // told "refused" for a method its deployment chose not to grant has to guess whether the
        // grant was narrower than it thought or the method was misspelled — and guessing at an
        // authorisation boundary is the worst place to guess. So the message names the call and the
        // grants that would have permitted it.
        Return::refused(format!(
            "{} is not granted to this backend; its services list names {}",
            call.name,
            if self.grants.is_empty() {
                "nothing in this namespace".to_string()
            } else {
                self.grants
                    .iter()
                    .map(|grant| format!("{:?}", grant_name(grant)))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ))
    }
}

/// The spelling a grant would have had in the configuration, for a refusal or a diagnostic.
fn grant_name(grant: &volucer_core::config::Grant) -> String {
    use volucer_core::config::Grant;
    match grant {
        Grant::Namespace { namespace } => namespace.clone(),
        Grant::Method { namespace, verb } => format!("{namespace}.{verb}"),
        Grant::Storage { storage } => format!("kv.{storage}"),
        Grant::StorageMethod { storage, verb } => format!("kv.{storage}.{verb}"),
    }
}

/// The `config.describe` namespace: the configuration, with anything credential-bearing removed.
///
/// # Why redaction is a type and not a convention
///
/// The answer to this call includes driver configuration — a KV store's address, a queue's credentials,
/// a TLS key path — and it travels to a **worker**, which is application code. An application that can
/// read the deployment's credentials can leak them, and the leak looks like nothing at all in a log.
///
/// So the redaction is applied *here*, on the way out, rather than being each namespace's
/// responsibility. This is a deliberate divergence: RoadRunner's `rpc.Config` returns the
/// parsed document, and this deliberately does not.
pub struct ConfigNamespace {
    /// What to describe, already assembled. The caller does the assembly so that what is describable is
    /// a decision made in one place rather than a property of parsing.
    description: serde_json::Value,
}

/// Keys whose values are elided wherever they appear, matched on a **segment** of the key name.
///
/// **By name, not by pattern.** A pattern — "looks like a password" — is a heuristic that will be wrong
/// in both directions, and this is a security boundary: a value that looks like a secret and is not is a
/// confusing answer, and one that is a secret and does not look like it is a leak. So the list is
/// explicit and a new credential field has to be added to it, which is a decision somebody makes.
///
/// # Why a segment and not a substring
///
/// The first version of this used `key.contains(part)`, and `"ca"` then matched `certificate` — so the
/// answer elided every certificate path, which is a fact about the deployment an operator may reasonably
/// want to see and not a secret at all. A test caught it. Splitting on the separators a configuration key
/// uses and comparing whole words keeps `sentinel_password`, `tls_key` and `aws_secret_access_key`
/// matching while `certificate`, `cache` and `category` do not — and unlike a substring rule, a reader
/// can predict the outcome by looking at the key.
const ELIDED_KEY_PARTS: [&str; 7] = [
    "password",
    "token",
    "secret",
    "key",
    "authorization",
    "credential",
    "ca",
];

/// Keys whose **whole value is a map of secrets**, so every value in it is elided whatever it is named.
///
/// # Why a name rule is not enough for these
///
/// `[server.env]`, a backend's `env` and `[telemetry.headers]` are all operator-chosen names, and a name
/// is the one thing this cannot judge: `x-honeycomb-team`, `DATABASE_URL` and `HONEYCOMB_KEY` are three
/// spellings of the same secret and only the third contains a word from
/// [`ELIDED_KEY_PARTS`]. The key itself is kept, because *which* variables and headers exist is a fact
/// about the deployment that an operator wants and a credential does not disclose.
///
/// This is not belt-and-braces over the name rule: it is the rule for a container, and the two together
/// are why a `${DATABASE_PASSWORD}` put in the file by the expansion cannot reach a worker.
const ELIDED_MAPS: [&str; 2] = ["env", "headers"];

/// What replaces an elided value.
///
/// A word rather than an empty string, so that a reader of the answer can tell "there is a value here
/// and you may not see it" from "this field is unset" — two very different operational situations.
const ELIDED: &str = "<elided>";

/// What replaces the userinfo of a URL that carries one.
///
/// A URL is one value with a credential inside it, so it cannot be elided whole — the scheme and the
/// host are the useful half, and a driver's address is what an operator is checking. This is the
/// spelling every client prints, so a reader recognises it as redaction rather than as an odd port.
const ELIDED_USERINFO: &str = "******";

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str) -> Call {
        Call {
            name: name.to_string(),
            params: serde_json::Value::Null,
            traceparent: None,
            token: None,
        }
    }

    /// A jobs namespace over two real memory pipelines, and the drivers behind it.
    ///
    /// **The real driver rather than a stub**, for the reason the lock tests give: the properties worth
    /// pinning are at the boundary between the wire format and the queue — an opaque payload, headers that
    /// are strings — and a stub would have to reimplement what a driver does with them to be asked.
    fn queues() -> (
        JobsNamespace,
        BTreeMap<String, Arc<volucer_jobs::MemoryDriver>>,
    ) {
        let mut drivers: BTreeMap<String, Arc<volucer_jobs::MemoryDriver>> = BTreeMap::new();
        for name in ["emails", "reports"] {
            drivers.insert(
                name.to_string(),
                Arc::new(volucer_jobs::MemoryDriver::single(name)),
            );
        }
        let namespace = JobsNamespace::new(
            drivers
                .iter()
                .map(|(name, driver)| {
                    (
                        name.clone(),
                        Arc::clone(driver) as Arc<dyn volucer_jobs::Driver>,
                    )
                })
                .collect(),
        );
        (namespace, drivers)
    }

    /// A push names the pipeline, the task and the payload, and the driver stores all three.
    #[test]
    fn a_push_reaches_the_named_pipeline_with_an_opaque_payload() {
        let (namespace, drivers) = queues();

        // Bytes above `0x7f`, because that is the whole reason the payload is base64: an application that
        // compresses or encrypts what it queues has such bytes constantly, and a JSON string cannot carry
        // one.
        let payload: Vec<u8> = vec![0x00, 0xff, 0x10, b'{', b'}'];
        let answer = namespace.serve(&call_with(
            "jobs.push",
            serde_json::json!({
                "pipeline": "emails",
                "task": "App\\Jobs\\SendEmail",
                "payload": crate::params::encode_base64(&payload),
                "headers": { "traceparent": "00-abc-def-01", "attempt": "1" },
            }),
        ));
        assert!(answer.ok, "{answer:?}");
        let result = answer.result.expect("a result");
        assert_eq!(result["pushed"], serde_json::json!(true));
        assert!(
            result["id"].as_str().is_some_and(|id| !id.is_empty()),
            "the push answers with the id the driver assigned: {result}"
        );

        let reserved = volucer_jobs::Driver::reserve(
            &*drivers["emails"],
            "emails",
            1,
            Duration::from_secs(60),
        )
        .expect("reserved");
        assert_eq!(reserved.len(), 1);
        assert_eq!(reserved[0].job.task, "App\\Jobs\\SendEmail");
        assert_eq!(
            reserved[0].job.payload, payload,
            "the payload arrived byte for byte, which is the property base64 is there for"
        );
        assert_eq!(reserved[0].job.header("traceparent"), Some("00-abc-def-01"));
        assert_eq!(reserved[0].job.header("attempt"), Some("1"));

        // And the *other* pipeline is untouched, which is what makes the name meaningful.
        assert!(volucer_jobs::Driver::reserve(
            &*drivers["reports"],
            "reports",
            1,
            Duration::from_secs(60)
        )
        .expect("reserved")
        .is_empty());
    }

    /// A payload may be absent, and an empty one is a job with no arguments rather than a mistake.
    #[test]
    fn a_push_needs_no_payload_and_an_empty_one_is_a_payload() {
        let (namespace, drivers) = queues();

        for params in [
            serde_json::json!({ "pipeline": "emails", "task": "App\\Jobs\\Ping" }),
            serde_json::json!({
                "pipeline": "emails",
                "task": "App\\Jobs\\Ping",
                "payload": ""
            }),
        ] {
            let answer = namespace.serve(&call_with("jobs.push", params));
            assert!(answer.ok, "{answer:?}");
        }

        let reserved = volucer_jobs::Driver::reserve(
            &*drivers["emails"],
            "emails",
            10,
            Duration::from_secs(60),
        )
        .expect("reserved");
        assert_eq!(reserved.len(), 2);
        assert!(reserved.iter().all(|held| held.job.payload.is_empty()));
    }

    /// A header that is not a string is refused, naming the header and saying where the value belongs.
    ///
    /// Coercing it would make the queue a place where types go to die: the value would come back as a
    /// string to a consumer that pushed an integer, and the failure would surface in application code far
    /// from the line that caused it.
    #[test]
    fn a_header_that_is_not_a_string_is_refused_by_name() {
        let (namespace, _drivers) = queues();

        let answer = namespace.serve(&call_with(
            "jobs.push",
            serde_json::json!({
                "pipeline": "emails",
                "task": "t",
                "headers": { "attempts": 3 },
            }),
        ));
        assert!(!answer.ok, "{answer:?}");
        let message = answer.error.expect("a reason");
        assert!(
            message.contains("attempts"),
            "it names the header: {message}"
        );
        assert!(
            message.contains("payload"),
            "and says where a structured value belongs: {message}"
        );

        // A headers value that is not an object at all is a different message, because it is a different
        // mistake.
        let answer = namespace.serve(&call_with(
            "jobs.push",
            serde_json::json!({ "pipeline": "emails", "task": "t", "headers": ["a"] }),
        ));
        assert!(!answer.ok);
        assert!(
            answer.error.expect("a reason").contains("object"),
            "headers that are an array must be refused as an array"
        );
    }

    /// Pushing to a pipeline that does not exist is refused with the names that do.
    #[test]
    fn a_push_to_an_unknown_pipeline_is_refused_with_the_ones_that_exist() {
        let (namespace, _drivers) = queues();

        let answer = namespace.serve(&call_with(
            "jobs.push",
            serde_json::json!({ "pipeline": "emials", "task": "t" }),
        ));
        assert!(!answer.ok, "{answer:?}");
        let message = answer.error.expect("a reason");
        assert!(message.contains("emials"), "{message}");
        assert!(
            message.contains("\"emails\""),
            "and what there is: {message}"
        );

        // A namespace with no pipelines at all says something different on purpose: there is nothing to
        // rename *to*.
        let empty = JobsNamespace::new(BTreeMap::new());
        let answer = empty.serve(&call_with(
            "jobs.push",
            serde_json::json!({ "pipeline": "emails", "task": "t" }),
        ));
        assert!(answer
            .error
            .expect("a reason")
            .contains("no pipelines at all"));
    }

    /// A batch is **partially** applied rather than atomic, and says where it stopped.
    ///
    /// The alternative — pretending the batch is one unit — would make a caller's retry duplicate the
    /// pushes that already succeeded. So a batch that fails halfway answers with the ids that made it and
    /// the index that did not, and the caller decides what to do about it.
    #[test]
    fn a_batch_that_fails_halfway_reports_what_it_pushed_rather_than_pretending_to_be_atomic() {
        let (namespace, drivers) = queues();

        let answer = namespace.serve(&call_with(
            "jobs.push_batch",
            serde_json::json!({
                "jobs": [
                    { "pipeline": "emails", "task": "first" },
                    { "pipeline": "emails", "task": "second" },
                    // The third names a pipeline that does not exist, which is the failure a batch has to
                    // survive without lying about.
                    { "pipeline": "emials", "task": "third" },
                    { "pipeline": "emails", "task": "fourth" },
                ]
            }),
        ));
        assert!(answer.ok, "{answer:?}");
        let result = answer.result.expect("a result");
        assert_eq!(result["pushed"], serde_json::json!(2), "{result}");
        assert_eq!(
            result["failed_index"],
            serde_json::json!(2),
            "and the index that failed, so a caller knows what to retry: {result}"
        );
        assert_eq!(
            result["ids"].as_array().map(Vec::len),
            Some(2),
            "with the ids that made it: {result}"
        );
        assert!(
            result["error"]
                .as_str()
                .is_some_and(|e| e.contains("emials")),
            "and a reason naming the pipeline: {result}"
        );

        // The two that succeeded are really there, and the fourth — which came after the failure — is not.
        let reserved = volucer_jobs::Driver::reserve(
            &*drivers["emails"],
            "emails",
            10,
            Duration::from_secs(60),
        )
        .expect("reserved");
        assert_eq!(
            reserved
                .iter()
                .map(|held| held.job.task.as_str())
                .collect::<Vec<_>>(),
            vec!["first", "second"],
            "a batch stops at the failure rather than skipping it, so the caller's retry is the whole tail"
        );
    }

    /// A batch that succeeds in full answers with its ids and no failure index.
    #[test]
    fn a_batch_that_succeeds_reports_every_id() {
        let (namespace, drivers) = queues();

        let answer = namespace.serve(&call_with(
            "jobs.push_batch",
            serde_json::json!({
                "jobs": [
                    { "pipeline": "emails", "task": "a" },
                    { "pipeline": "reports", "task": "b" },
                ]
            }),
        ));
        assert!(answer.ok, "{answer:?}");
        let result = answer.result.expect("a result");
        assert_eq!(result["pushed"], serde_json::json!(2));
        assert_eq!(result["failed_index"], serde_json::json!(null));
        assert_eq!(result["ids"].as_array().map(Vec::len), Some(2));

        // One to each pipeline, which is the property a batch across pipelines needs.
        for pipeline in ["emails", "reports"] {
            assert_eq!(
                volucer_jobs::Driver::size(&*drivers[pipeline], pipeline).expect("size"),
                1
            );
        }
    }

    /// `size` answers both numbers, because the pair is what an operator reads.
    #[test]
    fn size_answers_the_ready_count_and_the_in_flight_count_together() {
        let (namespace, drivers) = queues();

        for task in ["a", "b", "c"] {
            namespace.serve(&call_with(
                "jobs.push",
                serde_json::json!({ "pipeline": "emails", "task": task }),
            ));
        }
        // One of them reserved, so the two numbers are different — which is the case a single number
        // cannot express and the reason both are reported.
        volucer_jobs::Driver::reserve(&*drivers["emails"], "emails", 1, Duration::from_secs(60))
            .expect("reserved");

        let answer = namespace.serve(&call_with(
            "jobs.size",
            serde_json::json!({ "pipeline": "emails" }),
        ));
        assert!(answer.ok, "{answer:?}");
        let result = answer.result.expect("a result");
        assert_eq!(result["size"], serde_json::json!(2));
        assert_eq!(result["in_flight"], serde_json::json!(1));

        // An unknown pipeline is refused by the namespace, before any driver is consulted.
        let answer = namespace.serve(&call_with(
            "jobs.size",
            serde_json::json!({ "pipeline": "emials" }),
        ));
        assert!(!answer.ok);
        assert!(answer.error.expect("a reason").contains("emials"));
    }

    /// `pipelines` lists the names and their drivers, which is what `config.describe` cannot say.
    #[test]
    fn pipelines_lists_each_pipeline_with_its_driver() {
        let (namespace, _drivers) = queues();

        let answer = namespace.serve(&call_with("jobs.pipelines", serde_json::json!({})));
        assert!(answer.ok, "{answer:?}");
        let pipelines = answer.result.expect("a result")["pipelines"]
            .as_array()
            .expect("an array")
            .clone();
        assert_eq!(pipelines.len(), 2);
        assert_eq!(pipelines[0]["name"], serde_json::json!("emails"));
        assert_eq!(pipelines[0]["driver"], serde_json::json!("memory"));
        assert_eq!(pipelines[1]["name"], serde_json::json!("reports"));
    }

    /// A missing `pipeline` or `task`, and a verb that does not exist, are each refused by name.
    #[test]
    fn a_jobs_call_that_cannot_be_understood_is_refused_by_name() {
        let (namespace, _drivers) = queues();

        let missing = namespace.serve(&call_with("jobs.push", serde_json::json!({ "task": "t" })));
        assert!(!missing.ok);
        assert!(missing.error.expect("a reason").contains("pipeline"));

        let missing = namespace.serve(&call_with(
            "jobs.push",
            serde_json::json!({ "pipeline": "emails" }),
        ));
        assert!(!missing.ok);
        assert!(missing.error.expect("a reason").contains("task"));

        let unknown = namespace.serve(&call_with("jobs.reserve", serde_json::json!({})));
        assert!(!unknown.ok);
        let message = unknown.error.expect("a reason");
        assert!(message.contains("reserve"), "{message}");
        assert!(
            message.contains("push_batch"),
            "and lists what does exist, because a typo and a missing feature read the same otherwise: \
             {message}"
        );

        for name in ["jobs", "jobs."] {
            let answer = namespace.serve(&call(name));
            assert!(!answer.ok, "{name} must be refused");
            assert!(answer.error.expect("a reason").contains("jobs method"));
        }
    }

    /// A lock namespace over a real memory backend, and the backend itself for assertions.    ///
    /// **The real driver rather than a stub**, because the properties worth pinning here are the ones at
    /// the boundary between the wire format and the semantics — `ttl = 0` meaning for ever, an absent id
    /// being generated — and a stub would have to reimplement the meaning of a TTL to be asked about it.
    fn locks() -> (LockNamespace, Arc<volucer_lock::MemoryLocks>) {
        let backend = Arc::new(volucer_lock::MemoryLocks::new());
        let namespace = LockNamespace::new(Arc::clone(&backend) as Arc<dyn volucer_lock::Locks>);
        (namespace, backend)
    }

    /// A call with `params`, which is what most of these tests need.
    ///
    /// Named `call_with` rather than per-service, because the envelope is the same for every namespace and
    /// a `lock_call`/`jobs_call` pair would be the same four lines twice.
    fn call_with(name: &str, params: serde_json::Value) -> Call {
        Call {
            name: name.to_string(),
            params,
            traceparent: None,
            token: None,
        }
    }

    /// The `id` an answer carried, or a panic explaining what the answer was instead.
    fn answered_id(answer: &Return) -> String {
        answer
            .result
            .as_ref()
            .and_then(|result| result.get("id"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_else(|| panic!("the answer carries no id: {answer:?}"))
            .to_string()
    }

    /// A fresh id every time, so two calls in one test are two holders rather than one that contends
    /// with itself.
    fn an_id() -> serde_json::Value {
        serde_json::json!(volucer_lock::generate_id())
    }

    /// An acquisition with no id gets one, and the caller is told what it is.
    ///
    /// Without the id in the answer the lock is unappealing and unreleasable: release and renewal are
    /// scoped by it, so a caller that did not choose one has no way to say which holder it is. RoadRunner's
    /// client generates its own instead; the argument for generating it on the server is in the type's
    /// documentation, and this pins that the value comes back either way.
    #[test]
    fn an_acquisition_without_an_id_is_given_one_and_the_answer_carries_it() {
        let (namespace, _backend) = locks();

        let answer = namespace.serve(&call_with(
            "lock.acquire",
            serde_json::json!({ "resource": "pdf:create" }),
        ));
        assert!(answer.ok, "{answer:?}");
        let result = answer.result.clone().expect("a result");
        assert_eq!(result["acquired"], serde_json::json!(true), "{result}");
        assert_eq!(result["mode"], serde_json::json!("exclusive"));

        let id = answered_id(&answer);
        assert_eq!(id.len(), 32, "a generated id is sixteen bytes of hex: {id}");

        // And the id it gave out is the one that releases it.
        let released = namespace.serve(&call_with(
            "lock.release",
            serde_json::json!({ "resource": "pdf:create", "id": id }),
        ));
        assert_eq!(
            released.result.expect("a result")["released"],
            serde_json::json!(true)
        );
    }

    /// `ttl = 0` means held until released — the opposite of what it means to a KV value.
    ///
    /// The test exists because the obvious implementation copies the KV TTL accessor, and in KV a zero TTL
    /// is "delete this key". A lock that did the same would be granted and released inside one call, which
    /// reads to the application as a lock that was never granted but *does not contend* — so it would not
    /// fail loudly, it would fail by letting everything through.
    #[test]
    fn a_zero_ttl_on_a_lock_means_held_until_released() {
        let (namespace, backend) = locks();

        for ttl in [serde_json::json!(0), serde_json::json!(null)] {
            let answer = namespace.serve(&call_with(
                "lock.acquire",
                serde_json::json!({ "resource": "pdf:create", "ttl": ttl, "mode": "shared" }),
            ));
            assert!(answer.ok, "{answer:?}");
            assert_eq!(
                answer.result.expect("a result")["remaining_ms"],
                serde_json::json!(null),
                "a lease with no deadline reports no remaining time"
            );
        }

        let holders = volucer_lock::Locks::holders(&*backend, "pdf:create").expect("holders");
        assert_eq!(
            holders.len(),
            2,
            "both holders are there and neither has a deadline"
        );
        assert!(holders.iter().all(|holder| holder.remaining.is_none()));

        // A non-zero TTL is a real deadline, which is the other half of the same accessor.
        let answer = namespace.serve(&call_with(
            "lock.acquire",
            serde_json::json!({
                "resource": "other",
                "ttl": 5_000_000,
                "mode": "exclusive"
            }),
        ));
        let remaining = answer.result.expect("a result")["remaining_ms"].clone();
        assert!(
            remaining.as_u64().is_some_and(|ms| ms > 4_000 && ms <= 5_000),
            "five million microseconds is five seconds, not five million of something else: {remaining}"
        );
    }

    /// Contention is a successful call with `acquired: false`, not a refusal.
    ///
    /// The distinction is the one RoadRunner's own documentation is emphatic about: a completed call can
    /// still mean "you did not get it", and an application that read `ok` alone would walk into the
    /// section. So `ok` is true and `acquired` is false, and the failure the caller must not miss is the
    /// *third* answer — `unknown` — which is asserted separately below.
    #[test]
    fn contention_is_an_answer_with_acquired_false_rather_than_a_refusal() {
        let (namespace, _backend) = locks();

        let first = namespace.serve(&call_with(
            "lock.acquire",
            serde_json::json!({ "resource": "pdf:create", "id": an_id() }),
        ));
        assert_eq!(
            first.result.expect("a result")["acquired"],
            serde_json::json!(true)
        );

        let second = namespace.serve(&call_with(
            "lock.acquire",
            serde_json::json!({ "resource": "pdf:create", "id": an_id() }),
        ));
        assert!(second.ok, "contention is not an error: {second:?}");
        let result = second.result.expect("a result");
        assert_eq!(result["acquired"], serde_json::json!(false), "{result}");
        assert_eq!(result["mode"], serde_json::json!(null));
        assert!(
            !result["id"].is_null(),
            "and the id that contended is echoed, because the client needs the one it will use next: \
             {result}"
        );

        // A reader is excluded by the writer too, in the same shape.
        let reader = namespace.serve(&call_with(
            "lock.acquire",
            serde_json::json!({ "resource": "pdf:create", "mode": "shared", "id": an_id() }),
        ));
        assert_eq!(
            reader.result.expect("a result")["acquired"],
            serde_json::json!(false)
        );
    }

    /// `try_acquire` does not wait, and `acquire` with no `wait` does not either.
    ///
    /// Asserted by timing, because that is the only thing that distinguishes them from `acquire` with a
    /// wait: an implementation that treated a missing `wait` as "wait for ever" would hang here, and one
    /// that treated `try_acquire` as `acquire` would make the test slow rather than fail — so the bound is
    /// generous enough not to be flaky and tight enough that a real wait would miss it.
    #[test]
    fn neither_try_acquire_nor_an_absent_wait_waits_for_anything() {
        let (namespace, _backend) = locks();
        let held = an_id();
        let acquired = namespace.serve(&call_with(
            "lock.acquire",
            serde_json::json!({ "resource": "pdf:create", "id": held }),
        ));
        assert_eq!(
            acquired.result.expect("a result")["acquired"],
            serde_json::json!(true)
        );

        let started = std::time::Instant::now();
        for method in ["lock.try_acquire", "lock.acquire"] {
            let answer = namespace.serve(&call_with(
                method,
                serde_json::json!({ "resource": "pdf:create", "id": an_id() }),
            ));
            assert_eq!(
                answer.result.expect("a result")["acquired"],
                serde_json::json!(false),
                "{method} must not have acquired it"
            );
        }
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "two calls with nothing to wait on took {:?}, so one of them waited",
            started.elapsed()
        );

        // And `try_acquire` ignores a `wait` it is sent, rather than waiting for it: the method name is
        // the statement, and a client that sends both means the one it called.
        let started = std::time::Instant::now();
        namespace.serve(&call_with(
            "lock.try_acquire",
            serde_json::json!({ "resource": "pdf:create", "id": an_id(), "wait": 10_000_000 }),
        ));
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "try_acquire waited {:?} for a wait it must ignore",
            started.elapsed()
        );
    }

    /// An acquisition that a backend could not decide is `unknown`, never "not acquired".
    ///
    /// The property the whole third answer exists for, and it cannot be reached through the memory driver
    /// — which is the point of a driver that has nothing to fail — so the backend is a stub that fails on
    /// demand. A caller told `acquired: false` here would enter the section believing it was empty.
    #[test]
    fn an_acquisition_a_backend_could_not_decide_is_reported_as_unknown() {
        /// A backend that refuses every acquisition with whatever `Error` it was given.
        #[derive(Debug)]
        struct Failing(volucer_lock::Error);

        impl volucer_lock::Locks for Failing {
            fn name(&self) -> &'static str {
                "failing"
            }
            fn try_acquire(
                &self,
                _resource: &str,
                _id: &str,
                _mode: Mode,
                _lease: Lease,
            ) -> volucer_lock::Result<Option<volucer_lock::Holder>> {
                Err(clone_error(&self.0))
            }
            fn acquire(
                &self,
                resource: &str,
                id: &str,
                mode: Mode,
                lease: Lease,
                _wait: Duration,
            ) -> volucer_lock::Result<Option<volucer_lock::Holder>> {
                self.try_acquire(resource, id, mode, lease)
            }
            fn release(&self, _resource: &str, _id: &str) -> volucer_lock::Result<bool> {
                Err(clone_error(&self.0))
            }
            fn release_all(&self, _resource: &str) -> volucer_lock::Result<bool> {
                Err(clone_error(&self.0))
            }
            fn holders(&self, _resource: &str) -> volucer_lock::Result<Vec<volucer_lock::Holder>> {
                Err(clone_error(&self.0))
            }
            fn update_lease(
                &self,
                _resource: &str,
                _id: &str,
                _lease: Lease,
            ) -> volucer_lock::Result<bool> {
                Err(clone_error(&self.0))
            }
        }

        fn clone_error(err: &volucer_lock::Error) -> volucer_lock::Error {
            match err {
                volucer_lock::Error::Unknown {
                    resource,
                    operation,
                    reason,
                } => volucer_lock::Error::Unknown {
                    resource: resource.clone(),
                    operation,
                    reason: reason.clone(),
                },
                volucer_lock::Error::Backend { driver, reason } => volucer_lock::Error::Backend {
                    driver,
                    reason: reason.clone(),
                },
                other => volucer_lock::Error::Backend {
                    driver: "failing",
                    reason: other.to_string(),
                },
            }
        }

        let backend = Arc::new(Failing(volucer_lock::Error::Backend {
            driver: "redis",
            reason: "the connection dropped after the command was sent".to_string(),
        }));
        let namespace = LockNamespace::new(backend as Arc<dyn volucer_lock::Locks>);

        let answer = namespace.serve(&call_with(
            "lock.acquire",
            serde_json::json!({ "resource": "pdf:create" }),
        ));
        assert!(!answer.ok, "{answer:?}");
        assert!(
            answer.unknown,
            "a failed acquisition must be `unknown`, because the caller cannot tell whether the command \
             ran: {answer:?}"
        );

        // The third case, and the one that is easy to get wrong in the other direction: a *decided*
        // failure during an acquisition. A name the backend refuses locally was never sent anywhere, so
        // it is a refusal — and the version of this code that reported it as unknown is what this
        // assertion was written after.
        #[derive(Debug)]
        struct Refusing;
        impl volucer_lock::Locks for Refusing {
            fn name(&self) -> &'static str {
                "refusing"
            }
            fn try_acquire(
                &self,
                resource: &str,
                _id: &str,
                _mode: Mode,
                _lease: Lease,
            ) -> volucer_lock::Result<Option<volucer_lock::Holder>> {
                Err(volucer_lock::Error::BadResource {
                    reason: format!("{resource:?} is not a name this backend stores"),
                })
            }
            fn acquire(
                &self,
                resource: &str,
                id: &str,
                mode: Mode,
                lease: Lease,
                _wait: Duration,
            ) -> volucer_lock::Result<Option<volucer_lock::Holder>> {
                self.try_acquire(resource, id, mode, lease)
            }
            fn release(&self, _resource: &str, _id: &str) -> volucer_lock::Result<bool> {
                Ok(false)
            }
            fn release_all(&self, _resource: &str) -> volucer_lock::Result<bool> {
                Ok(false)
            }
            fn holders(&self, _resource: &str) -> volucer_lock::Result<Vec<volucer_lock::Holder>> {
                Ok(Vec::new())
            }
            fn update_lease(
                &self,
                _resource: &str,
                _id: &str,
                _lease: Lease,
            ) -> volucer_lock::Result<bool> {
                Ok(false)
            }
        }
        let refusing = LockNamespace::new(Arc::new(Refusing) as Arc<dyn volucer_lock::Locks>);
        let answer = refusing.serve(&call_with(
            "lock.acquire",
            serde_json::json!({ "resource": "pdf:create" }),
        ));
        assert!(!answer.ok, "{answer:?}");
        assert!(
            !answer.unknown,
            "a backend that refused the name touched nothing, so there is nothing undetermined here: \
             {answer:?}"
        );

        // The other direction, and it is what makes the flag mean anything: a failure that *is* decided —
        // a read — is a refusal, so a caller can retry it without wondering.
        let answer = namespace.serve(&call_with(
            "lock.exists",
            serde_json::json!({ "resource": "pdf:create" }),
        ));
        assert!(!answer.ok, "{answer:?}");
        assert!(
            !answer.unknown,
            "a read that failed did nothing, so it is a refusal rather than an unknown: {answer:?}"
        );
    }

    /// `update_ttl` replaces the lease and answers `false` for an id that holds nothing.
    ///
    /// The `false` is the part worth having: a caller renewing a lock it had already lost must stop, and
    /// a method that reported success because the *call* succeeded is how an application keeps writing
    /// into a section two processes are in.
    #[test]
    fn update_ttl_replaces_the_lease_and_tells_a_caller_when_it_renewed_nothing() {
        let (namespace, _backend) = locks();
        let id = an_id();
        namespace.serve(&call_with(
            "lock.acquire",
            serde_json::json!({ "resource": "pdf:create", "id": serde_json::json!(id) }),
        ));

        let renewed = namespace.serve(&call_with(
            "lock.update_ttl",
            serde_json::json!({
                "resource": "pdf:create",
                "id": serde_json::json!(id),
                "ttl": 2_000_000
            }),
        ));
        assert_eq!(
            renewed.result.expect("a result")["updated"],
            serde_json::json!(true)
        );

        let holders = namespace.serve(&call_with(
            "lock.holders",
            serde_json::json!({ "resource": "pdf:create" }),
        ));
        let remaining = holders.result.expect("a result")["holders"][0]["remaining_ms"].clone();
        assert!(
            remaining
                .as_u64()
                .is_some_and(|ms| ms > 1_000 && ms <= 2_000),
            "two seconds, from now, rather than added to whatever was left: {remaining}"
        );

        let nobody = namespace.serve(&call_with(
            "lock.update_ttl",
            serde_json::json!({ "resource": "pdf:create", "id": an_id(), "ttl": 1_000_000 }),
        ));
        assert_eq!(
            nobody.result.expect("a result")["updated"],
            serde_json::json!(false)
        );
    }

    /// A missing `resource`, an unknown `mode`, and a verb that does not exist are each refused by name.
    ///
    /// The three are different mistakes with different fixes, so each message has to say which it is — and
    /// a missing resource must not be reported as a resource the *backend* refused, which would send an
    /// operator looking at the wrong thing.
    #[test]
    fn a_lock_call_that_cannot_be_understood_is_refused_by_name() {
        let (namespace, _backend) = locks();

        let missing = namespace.serve(&call_with("lock.acquire", serde_json::json!({})));
        assert!(!missing.ok);
        let message = missing.error.expect("a reason");
        assert!(message.contains("\"resource\""), "{message}");
        assert!(
            message.contains("required"),
            "a missing parameter must not be reported as a bad one: {message}"
        );

        let bad_mode = namespace.serve(&call_with(
            "lock.acquire",
            serde_json::json!({ "resource": "pdf", "mode": "readonly" }),
        ));
        let message = bad_mode.error.expect("a reason");
        assert!(message.contains("readonly"), "{message}");
        assert!(
            message.contains("shared"),
            "and say what is accepted: {message}"
        );

        let unknown = namespace.serve(&call_with(
            "lock.steal",
            serde_json::json!({ "resource": "pdf" }),
        ));
        let message = unknown.error.expect("a reason");
        assert!(message.contains("steal"), "{message}");
        assert!(
            message.contains("release_all"),
            "and list the methods that do exist, because a typo and a missing feature read the same \
             otherwise: {message}"
        );

        // A name that is not a lock call at all, and one that is only the namespace.
        for name in ["lock", "lock."] {
            let answer = namespace.serve(&call(name));
            assert!(!answer.ok, "{name} must be refused");
            assert!(answer.error.expect("a reason").contains("lock method"));
        }
    }

    /// `release` and `release_all` answer `false` when nothing was there, and `holders` shows the live set.
    #[test]
    fn releasing_what_is_not_held_is_an_answer_rather_than_a_failure() {
        let (namespace, _backend) = locks();

        let nothing = namespace.serve(&call_with(
            "lock.release",
            serde_json::json!({ "resource": "pdf:create", "id": an_id() }),
        ));
        assert!(nothing.ok, "{nothing:?}");
        assert_eq!(
            nothing.result.expect("a result")["released"],
            serde_json::json!(false)
        );

        let all = namespace.serve(&call_with(
            "lock.release_all",
            serde_json::json!({ "resource": "pdf:create" }),
        ));
        assert!(all.ok);
        assert_eq!(
            all.result.expect("a result")["released"],
            serde_json::json!(false)
        );

        let exists = namespace.serve(&call_with(
            "lock.exists",
            serde_json::json!({ "resource": "pdf:create" }),
        ));
        assert_eq!(
            exists.result.expect("a result")["exists"],
            serde_json::json!(false)
        );

        // Now hold it with two readers and a writer's view, to see the list work.
        let held = an_id();
        namespace.serve(&call_with(
            "lock.acquire",
            serde_json::json!({ "resource": "pdf:create", "id": held, "mode": "shared" }),
        ));
        namespace.serve(&call_with(
            "lock.acquire",
            serde_json::json!({ "resource": "pdf:create", "id": an_id(), "mode": "shared" }),
        ));

        let holders = namespace.serve(&call_with(
            "lock.holders",
            serde_json::json!({ "resource": "pdf:create" }),
        ));
        let holders = holders.result.expect("a result")["holders"]
            .as_array()
            .expect("an array")
            .clone();
        assert_eq!(holders.len(), 2, "{holders:?}");
        assert!(holders.iter().all(|holder| holder["mode"] == "shared"));

        let exists = namespace.serve(&call_with(
            "lock.exists",
            serde_json::json!({ "resource": "pdf:create" }),
        ));
        assert_eq!(
            exists.result.expect("a result")["exists"],
            serde_json::json!(true)
        );

        // And the writer's view: `release_all` takes both readers, whatever ids they chose.
        let all = namespace.serve(&call_with(
            "lock.release_all",
            serde_json::json!({ "resource": "pdf:create" }),
        ));
        assert_eq!(
            all.result.expect("a result")["released"],
            serde_json::json!(true)
        );
        assert_eq!(
            namespace
                .serve(&call_with(
                    "lock.exists",
                    serde_json::json!({ "resource": "pdf:create" })
                ))
                .result
                .expect("a result")["exists"],
            serde_json::json!(false)
        );
    }

    /// An acquisition that hands in an id the backend will not take is refused, and nothing is stored.
    #[test]
    fn an_id_the_backend_refuses_is_refused_over_the_wire_by_name() {
        let (namespace, backend) = locks();

        let answer = namespace.serve(&call_with(
            "lock.acquire",
            serde_json::json!({ "resource": "pdf:create", "id": "bad\u{1}id" }),
        ));
        assert!(!answer.ok, "{answer:?}");
        assert!(
            !answer.unknown,
            "a name this server refuses was never sent anywhere, so nothing is undetermined: {answer:?}"
        );
        let message = answer.error.expect("a reason");
        assert!(message.contains("control character"), "{message}");
        assert_eq!(backend.tracked(), 0);
    }

    /// A namespace that answers one name and records what it was asked.
    struct Echo;

    impl Namespace for Echo {
        fn name(&self) -> &'static str {
            "kv"
        }

        fn serve(&self, call: &Call) -> Return {
            match call.name.as_str() {
                // Echoes the params back, so a test can see they arrived unaltered.
                "kv.echo" => Return::ok(call.params.clone()),
                other => Return::refused(format!("kv does not serve {other}")),
            }
        }
    }

    #[test]
    fn a_registered_method_is_served_and_unregistered_ones_are_refused_by_name() {
        let registry = MethodRegistry::new().with(Echo);

        let served = registry.serve(&call("kv.echo"));
        assert!(served.ok);

        let wrong_verb = registry.serve(&call("kv.missing"));
        assert!(!wrong_verb.ok);
        assert!(
            wrong_verb
                .error
                .as_deref()
                .is_some_and(|e| e.contains("kv.missing")),
            "the namespace's own refusal names the verb: {wrong_verb:?}"
        );

        let wrong_ns = registry.serve(&call("lock.acquire"));
        assert!(!wrong_ns.ok);
        assert!(
            wrong_ns
                .error
                .as_deref()
                .is_some_and(|e| e.contains("no lock namespace")),
            "{wrong_ns:?}"
        );
    }

    /// A name with no dot cannot be routed, and says so rather than being treated as a namespace called
    /// `kv` with a missing verb.
    #[test]
    fn a_name_without_a_namespace_or_verb_is_refused() {
        let registry = MethodRegistry::new().with(Echo);

        for name in ["kv", "kv.", ".echo", "", "."] {
            let answer = registry.serve(&call(name));
            assert!(!answer.ok, "{name:?} should not be served");
            assert!(
                !answer.unknown,
                "{name:?}: nothing happened, so nothing is ambiguous"
            );
        }
    }

    #[test]
    fn an_empty_registry_refuses_everything_by_name() {
        let registry = MethodRegistry::new();
        assert!(registry.is_empty());

        let answer = registry.serve(&call("kv.get"));
        assert!(!answer.ok);
        assert!(answer
            .error
            .as_deref()
            .is_some_and(|e| e.contains("kv.get")));
    }

    #[test]
    fn the_namespaces_are_listed_sorted() {
        let registry = MethodRegistry::new()
            .with(Echo)
            .with(ConfigNamespace::new(&()));
        assert_eq!(registry.names(), vec!["config", "kv"]);
    }

    /// The security boundary: a credential must not reach a worker, at any depth.
    ///
    /// The nesting is the point. A flat redaction looks correct against a flat fixture and misses every
    /// credential in a real driver table, which is nested under `pipelines.<name>.config`.
    #[test]
    fn config_describe_elides_every_credential_at_any_depth() {
        let description = serde_json::json!({
            "server": { "http": "127.0.0.1:8080" },
            "redis": {
                "addrs": ["127.0.0.1:6379"],
                "password": "hunter2",
                "sentinel_password": "also-secret",
                "tls_key": "/etc/ssl/key.pem"
            },
            "pipelines": {
                "orders": {
                    "driver": "amqp",
                    "config": { "url": "amqp://user:pw@host", "api_token": "abc123" }
                }
            },
            "tls": { "certificate": "certs/a.crt", "key": "certs/a.key" },
            "storage": [
                { "name": "one", "secret": "s1" },
                { "name": "two", "authorization": "Bearer x" }
            ]
        });

        let namespace = ConfigNamespace::new(&description);
        let answer = namespace.serve(&call("config.describe"));
        assert!(answer.ok);
        let text = serde_json::to_string(&answer.result).expect("serializable");

        for secret in [
            "hunter2",
            "also-secret",
            "/etc/ssl/key.pem",
            "abc123",
            "certs/a.key",
            "s1",
            // The fixture's `url` carries userinfo, and this assertion is what keeps it out. It was
            // missing while `RedisKvConfig::url`'s documentation claimed the redaction covered it —
            // so the claim was true of the key-name rule and false of the value.
            "user:pw@",
            "Bearer x",
        ] {
            assert!(
                !text.contains(secret),
                "{secret:?} must not appear in the description:\n{text}"
            );
        }
        assert!(
            text.contains(ELIDED),
            "and the elision is visible rather than silent:\n{text}"
        );

        // What is *not* a credential is still described, so the answer remains useful.
        assert!(
            text.contains("127.0.0.1:8080"),
            "the listener survives:\n{text}"
        );
        assert!(
            text.contains("certs/a.crt"),
            "a certificate path is not a secret, its key is:\n{text}"
        );
        assert!(text.contains("orders"), "structure survives:\n{text}");
    }

    /// An empty or absent value stays as it was: `"password": ""` means unset, and replacing it with
    /// `<elided>` would make "not configured" indistinguishable from "configured and hidden".
    #[test]
    fn an_empty_credential_field_is_elided_too_because_the_key_is_what_is_decided_about() {
        let namespace = ConfigNamespace::new(&serde_json::json!({ "password": "" }));
        let answer = namespace.serve(&call("config.describe"));
        let text = serde_json::to_string(&answer.result).expect("serializable");
        assert!(
            text.contains(ELIDED),
            "the key is elided whether or not it holds anything: {text}"
        );
    }

    /// A driver field named `sentinel_password` or `tls_key` is caught by a substring, which is why the
    /// match is a substring and not an exact name.
    #[test]
    fn a_credential_field_with_a_prefix_is_caught() {
        for key in [
            "sentinel_password",
            "tls_key",
            "api_token",
            "aws_secret_access_key",
        ] {
            assert!(is_sensitive(key), "{key} should be treated as sensitive");
        }
        for key in ["addrs", "driver", "interval", "certificate", "path"] {
            assert!(!is_sensitive(key), "{key} is not a credential");
        }
    }

    /// A map of operator-named pairs is elided **by value, keeping its keys**.
    ///
    /// The name rule cannot judge these: `DATABASE_URL` and `x-honeycomb-team` are secrets whose names
    /// contain no word from [`ELIDED_KEY_PARTS`], and `[telemetry.headers]` is documented as carrying a
    /// collector key. This is what makes `${...}` in the file safe — a secret supplied through the
    /// environment lands in exactly one of these tables.
    #[test]
    fn every_value_of_an_env_or_headers_map_is_elided_and_its_keys_survive() {
        let description = serde_json::json!({
            "server": { "env": { "APP_ENV": "production", "DATABASE_URL": "postgres://u:p@db/app" } },
            "backends": {
                "app": { "env": { "SENTRY_DSN": "https://abc@sentry/1" } }
            },
            "telemetry": { "headers": { "x-honeycomb-team": "team-secret" } }
        });

        let namespace = ConfigNamespace::new(&description);
        let answer = namespace.serve(&call("config.describe"));
        let text = serde_json::to_string(&answer.result).expect("serializable");

        for secret in [
            "production",
            "postgres://u:p@db/app",
            "https://abc@sentry/1",
            "team-secret",
        ] {
            assert!(
                !text.contains(secret),
                "{secret:?} must not appear:\n{text}"
            );
        }
        // The names are what makes the answer worth having, so they are what survives.
        for key in ["APP_ENV", "DATABASE_URL", "SENTRY_DSN", "x-honeycomb-team"] {
            assert!(
                text.contains(key),
                "{key} should survive as a name:\n{text}"
            );
        }
    }

    /// A URL keeps its scheme, host and path and loses its userinfo.
    ///
    /// The narrowest rule of the three, and the one that has to be: a driver's address is the half an
    /// operator is checking, so eliding the whole value would make `check` useless. `rfind` picks the
    /// **host** boundary, so a password containing `@` cannot leave a fragment behind.
    #[test]
    fn a_url_loses_only_its_userinfo() {
        for (url, expected) in [
            ("redis://127.0.0.1:6379", None),
            (
                "redis://:pw@redis:6379/0",
                Some("redis://******@redis:6379/0"),
            ),
            (
                "redis://user:p@ss@redis:6379/0",
                Some("redis://******@redis:6379/0"),
            ),
            (
                "postgres://u:p@db.example.com:5432/app?sslmode=require",
                Some("postgres://******@db.example.com:5432/app?sslmode=require"),
            ),
            // Not URLs with userinfo, and each must be left exactly as written. The `@` in the path is
            // the case that makes the rule look only at the authority.
            ("http://example.com/users/@me", None),
            ("/run/redis.sock", None),
            ("a plain string", None),
        ] {
            assert_eq!(
                expected.map(str::to_string),
                redact_url_userinfo(url),
                "{url}"
            );
        }
    }

    /// And the rule reaches a value that arrived under a benign key, which is how a driver's `url` is
    /// described.
    #[test]
    fn a_url_under_a_key_that_is_not_sensitive_is_still_redacted() {
        let namespace = ConfigNamespace::new(&serde_json::json!({
            "kv": { "cache": { "url": "redis://:hunter2@redis:6379" } }
        }));
        let text = serde_json::to_string(&namespace.serve(&call("config.describe")).result)
            .expect("serializable");
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("redis:6379"), "the host survives: {text}");
    }

    /// A `kv` namespace over one in-memory storage named `"cache"`.
    ///
    /// The real driver rather than a stub, for the reason [`locks`] gives: the property under test is
    /// what the wire encoding means, and a stub would have to reimplement it to be asked about it.
    fn kv() -> KvNamespace {
        let store: Arc<dyn volucer_kv::Store> =
            Arc::new(volucer_kv::MemoryStore::with_max_bytes(1 << 20));
        KvNamespace::new(BTreeMap::from([("cache".to_string(), store)]))
    }

    /// A batch call's keys are **base64**, like a single call's key.
    ///
    /// This was wrong and nothing caught it: `keys_of` read the list with `string_list` and used each
    /// string's own bytes as the key, so it looked for a key spelled `"Z3JlZXRpbmc="` — the base64 of
    /// `"greeting"` rather than `"greeting"` — and the refusal it produced said "needs a \"keys\" list of
    /// base64-encoded keys", which is the message the code did not implement. A batch was therefore
    /// usable only by a client that sent *unencoded* keys, which the PHP SDK does not, so every
    /// `getMultiple` from the released client missed and every `setMultiple` stored under a key no
    /// single-key `get` could find.
    ///
    /// Both directions are checked against one store: what `setMultiple` wrote must be readable by
    /// `get`, and what `getMultiple` reads must be what `set` wrote. One assertion would pass with both
    /// sides consistently wrong.
    #[test]
    fn a_batch_key_is_base64_in_both_directions() {
        let namespace = kv();
        let encoded = |text: &str| crate::params::encode_base64(text.as_bytes());

        let written = namespace.serve(&call_with(
            "kv.cache.set",
            serde_json::json!({
                "key": encoded("greeting"),
                "value": encoded("hello"),
            }),
        ));
        assert!(written.ok, "the single set must succeed: {written:?}");

        // A batch read of the same key, encoded the way a single call encodes it.
        let read = namespace.serve(&call_with(
            "kv.cache.getMultiple",
            serde_json::json!({ "keys": [encoded("greeting")] }),
        ));
        assert!(read.ok, "the batch read must succeed: {read:?}");
        assert_eq!(
            read.result.as_ref().and_then(|r| r.get("values")),
            Some(&serde_json::json!([encoded("hello")])),
            "the batch must find what the single-key set wrote"
        );

        // And the other direction: what a batch wrote must be readable by `get`.
        let batch = namespace.serve(&call_with(
            "kv.cache.setMultiple",
            serde_json::json!({
                "values": { encoded("farewell"): encoded("bye") },
            }),
        ));
        assert!(batch.ok, "the batch write must succeed: {batch:?}");

        let single = namespace.serve(&call_with(
            "kv.cache.get",
            serde_json::json!({ "key": encoded("farewell") }),
        ));
        assert_eq!(
            single.result.as_ref().and_then(|r| r.get("value")),
            Some(&serde_json::json!(encoded("bye"))),
            "a single-key get must find what the batch wrote"
        );
    }

    /// A batch key that is not base64 is refused by name, rather than looked up as literal bytes.
    ///
    /// The failure this pins is the quiet one: a client that forgot to encode would previously *succeed*
    /// at `setMultiple` and store under a key nothing else could address, so the loss showed up later as
    /// a cache that never hit. A refusal names the key and the reason.
    #[test]
    fn a_batch_key_that_is_not_base64_is_refused() {
        let namespace = kv();
        let answer = namespace.serve(&call_with(
            "kv.cache.getMultiple",
            serde_json::json!({ "keys": ["a"] }),
        ));
        assert!(!answer.ok, "a one-character key is not base64: {answer:?}");
        let error = answer.error.unwrap_or_default();
        assert!(
            error.contains("keys[0]") && error.contains("base64"),
            "the refusal has to name the position and the encoding: {error}"
        );
    }
}

impl ConfigNamespace {
    /// Build the namespace from anything serializable.
    ///
    /// Redaction happens here, once, so the stored value is already safe: a handler that redacted on
    /// each call would be one code path away from returning the raw one, and the raw one would be sitting
    /// in a field waiting to be returned by accident.
    pub fn new<T: serde::Serialize>(description: &T) -> Self {
        let mut value = serde_json::to_value(description).unwrap_or(serde_json::Value::Null);
        redact(&mut value);
        ConfigNamespace { description: value }
    }
}

impl Namespace for ConfigNamespace {
    fn name(&self) -> &'static str {
        "config"
    }

    fn serve(&self, call: &Call) -> Return {
        match call.name.as_str() {
            "config.describe" => Return::ok(self.description.clone()),
            other => Return::refused(format!("the config namespace does not serve {other}")),
        }
    }
}

/// Elide every value whose key looks like a credential, at any depth.
///
/// Recursive, because a driver's configuration is nested: a queue's credentials live under
/// `pipelines.<name>.config`, and a redaction that only looked at the top level would miss every one of
/// them while looking correct on a flat test fixture.
///
/// # Three rules, because a credential can arrive three ways
///
/// 1. **A sensitive key name** — `password`, `secret`, `key` and the rest of
///    [`ELIDED_KEY_PARTS`]. The original rule, and still the only one that works for a driver's own
///    fields.
/// 2. **A map whose values are all operator-named pairs** — [`ELIDED_MAPS`]. An `env` table's names are
///    chosen by the deployment, so `DATABASE_URL` and `x-honeycomb-team` are secrets the name rule
///    cannot see. The **keys survive**, because which variables and headers exist is what makes the
///    answer useful.
/// 3. **A URL carrying userinfo** — `scheme://user:pass@host`. A URL is one value, so it cannot be
///    elided whole without losing the host, which is the part an operator is checking. This is the rule
///    that makes `${DATABASE_URL}` in a driver's `url` safe, and that is the shape the expansion
///    produces.
fn redact(value: &mut serde_json::Value) {
    redact_entries(value, false);
}

/// [`redact`], with `all_values` set when the containing node is a map of secrets.
fn redact_entries(value: &mut serde_json::Value, all_values: bool) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, entry) in map.iter_mut() {
                // A container is decided by its own key, and then *its* entries by the rule that
                // container implies — so `[telemetry.headers]` elides each header's value rather than
                // the whole table, which keeps the table's shape visible.
                if all_values || is_sensitive(key) {
                    *entry = serde_json::Value::String(ELIDED.to_string());
                } else {
                    redact_entries(entry, is_secret_map(key));
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_entries(item, all_values);
            }
        }
        // A URL inside a map of secrets is already gone; one anywhere else keeps its host. The order
        // matters: `all_values` has already replaced it with `ELIDED` by the time this runs on a child.
        serde_json::Value::String(text) => {
            if let Some(redacted) = redact_url_userinfo(text) {
                *text = redacted;
            }
        }
        _ => {}
    }
}

/// Whether a key names a map whose every value is a secret.
fn is_secret_map(key: &str) -> bool {
    ELIDED_MAPS.contains(&key.to_ascii_lowercase().as_str())
}

/// `scheme://user:pass@host/path` → `scheme://******@host/path`, or `None` when there is no userinfo.
///
/// Deliberately narrow: it looks for `://`, then an `@` **before the next `/`**, and only redacts the
/// part up to the last `@` in that span — so a `@` in a path or a query string, which is legal and
/// common (`/users/@me`), is left alone. A parse failure, a missing `://`, or an `@` after the path
/// begins all mean "not a URL with userinfo" and the value is returned unchanged.
///
/// A `redis://:password@host` has no user, and the empty-name case is redacted too: the password is the
/// credential whether or not anybody wrote a name in front of it.
fn redact_url_userinfo(value: &str) -> Option<String> {
    let scheme_end = value.find("://")? + 3;
    let authority_end = value[scheme_end..]
        .find(['/', '?', '#'])
        .map_or(value.len(), |offset| scheme_end + offset);
    let authority = &value[scheme_end..authority_end];
    let at = authority.rfind('@')?;
    // Rebuilt rather than `replace`d, because the userinfo may itself contain an `@` (a password may)
    // and `rfind` is what picks the *host* boundary rather than the first one.
    Some(format!(
        "{}{ELIDED_USERINFO}@{}{}",
        &value[..scheme_end],
        &authority[at + 1..],
        &value[authority_end..]
    ))
}

/// Whether a key name is one whose value must not be described.
fn is_sensitive(key: &str) -> bool {
    key.to_ascii_lowercase()
        // `sentinel_password`, `tls-key`, `pipelines.orders.config` all split into the words a reader
        // would name them by. A key with no separator is one segment, which is what makes a bare `ca`,
        // `key` or `token` matchable at all.
        .split(['_', '-', '.', ' ', '/'])
        .filter(|segment| !segment.is_empty())
        .any(|segment| ELIDED_KEY_PARTS.contains(&segment))
}

/// The `kv` namespace: key-value storage, holding only the storages *this backend* was granted.
///
/// # One namespace holding a map, and why that is the right shape
///
/// The registry routes on the text before the **first** dot, so `kv.sessions.get` is the `kv` namespace
/// with the verb `sessions.get`. There is therefore one `kv` namespace per registry, and which storages
/// are in it is decided by the `services` list of the backend whose workers it was built for. That is
/// exactly the capability boundary: a worker cannot reach a storage it was not granted, even though
/// every storage in the process shares one namespace prefix, and the refusal names both what it asked
/// for and what it may have.
///
/// # Verbs are the PSR-16 method set, and the wire carries bytes
///
/// `kv.<storage>.get`, `.set`, `.has`, `.delete`, `.clear`, `.ttl`, `.getMultiple`, `.setMultiple`.
/// Keys and values are **base64** on the wire, because a JSON string cannot carry a byte above `0x7f`
/// and an application that compresses or encrypts what it caches has such bytes constantly. See
/// `volucer-kv`'s module documentation for why the value is opaque in the first place.
///
/// Results are objects rather than bare values — `{"value": …}`, `{"present": true}` — so a field can be
/// added later without breaking a client that reads one key.
pub struct KvNamespace {
    /// The storages these workers may reach, by the name they use in a call.
    ///
    /// A `BTreeMap` for the same reason [`MethodRegistry`] holds one: a refusal that lists the available
    /// storages must be stable between two runs, or an operator comparing two log lines sees a difference
    /// that is not there.
    storages: BTreeMap<String, Arc<dyn volucer_kv::Store>>,
}

/// A call's storage and verb, or the reason there is nothing to serve.
///
/// A type rather than a `Return` at each call site so that *routing* is decided in one function. Every
/// method below then begins with a store and a key, or with a refusal, and there is no path on which the
/// two disagree.
enum Resolved<'a> {
    Ready {
        store: &'a Arc<dyn volucer_kv::Store>,
        params: Params,
        /// The verb, without the storage component: `"get"` for `kv.sessions.get`.
        verb: &'a str,
    },
    Refused(Return),
}

impl KvNamespace {
    /// A namespace over the storages one backend may reach.
    pub fn new(storages: BTreeMap<String, Arc<dyn volucer_kv::Store>>) -> Self {
        KvNamespace { storages }
    }

    /// A namespace with no storages, which refuses every call by name.
    pub fn empty() -> Self {
        KvNamespace {
            storages: BTreeMap::new(),
        }
    }

    /// The storages these workers may reach, for a diagnostic or a test.
    pub fn storages(&self) -> Vec<&str> {
        self.storages.keys().map(String::as_str).collect()
    }

    /// Split `kv.<storage>.<verb>` and find the store, or say which part was wrong.
    ///
    /// The refusals are deliberately distinct, because they are different mistakes with different fixes:
    /// a name that is not a `kv` call at all, a storage this backend was not granted, and a verb no
    /// storage has. An operator reading one of them should not have to guess which of the three it is.
    fn resolve<'a>(&'a self, call: &'a Call) -> Resolved<'a> {
        let params = match Params::from_value(&call.params, &call.name) {
            Ok(params) => params,
            Err(err) => {
                return Resolved::Refused(Return::refused(format!(
                    "the {} method was called with {err}",
                    call.name
                )))
            }
        };

        let Some((storage, verb)) = split_storage_verb(&call.name) else {
            return Resolved::Refused(Return::refused(format!(
                "{} is not \"kv.<storage>.<verb>\", so there is nothing to route it to; {}",
                call.name,
                self.available()
            )));
        };
        if verb.is_empty() {
            return Resolved::Refused(Return::refused(format!(
                "{} names a storage but no method; {}",
                call.name,
                self.available()
            )));
        }

        match self.storages.get(storage) {
            Some(store) => Resolved::Ready {
                store,
                params,
                verb,
            },
            None => Resolved::Refused(Return::refused(format!(
                "this backend's workers may not reach the {storage:?} storage; {}",
                self.available()
            ))),
        }
    }

    /// A phrase naming the storages that are reachable, for a refusal.
    fn available(&self) -> String {
        if self.storages.is_empty() {
            // The honest answer, and a different one from "there is a storage and you may not use it":
            // this backend was granted no `kv.<name>` at all, which is a `services` list to write rather
            // than a name to correct.
            "this backend has no kv storage configured".to_string()
        } else {
            format!(
                "it may reach {}",
                self.storages
                    .keys()
                    .map(|name| format!("{name:?}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    }

    /// The TTL a call asked for, in the units PSR-16 gives it in.
    ///
    /// `None` means "no expiry", an explicit `0` becomes [`Some(Duration::ZERO)`] — which the store turns
    /// into a delete — and anything else is seconds. The distinction is preserved all the way down rather
    /// than collapsed here, because collapsing it is how a client that asked for "delete this" gets an
    /// immortal key.
    ///
    /// A TTL beyond `volucer-kv`'s ten-year bound is **clamped by the store rather than refused here**,
    /// deliberately: an application passing `PHP_INT_MAX` means "for ever", and refusing it would turn a
    /// working cache into an error after an unrelated upgrade. See `clamp_ttl`.
    fn ttl_from(params: &Params, method: &str) -> std::result::Result<Option<Duration>, Return> {
        match params.unsigned("ttl") {
            Ok(None) => Ok(None),
            Ok(Some(0)) => Ok(Some(Duration::ZERO)),
            Ok(Some(seconds)) => Ok(Some(Duration::from_secs(seconds))),
            Err(err) => Err(Return::refused(format!("the ttl for {method} {err}"))),
        }
    }

    /// Run a store operation, turning any failure into a refusal.
    ///
    /// One place, so no method can forget: a store error that reached a caller as `ok: true` with no value
    /// would be indistinguishable from a cache miss, and a cache miss is what an application is least
    /// able to notice.
    fn attempt<T>(
        method: &str,
        op: impl FnOnce() -> volucer_kv::Result<T>,
        success: impl FnOnce(T) -> Return,
    ) -> Return {
        match op() {
            Ok(value) => success(value),
            Err(err) => {
                // Logged as well as returned, because the two audiences differ: the worker sees a refusal
                // it can act on, and the operator sees why the cache is not working. A store failure that
                // only reached the application would be a log entry nobody has.
                tracing::warn!(method, %err, "a kv call failed");
                Return::refused(format!("the store refused {method}: {err}"))
            }
        }
    }
}

/// Split `kv.<storage>.<verb>`, or `None` when the name is not a `kv` call at all.
///
/// A name with no second dot becomes the storage with an empty verb, which `KvNamespace::resolve`
/// reports as "names a storage but no method" — a distinct message from "no such storage", because for
/// `kv.sessions.` and `kv.sessions` the storage may well exist and the mistake is the verb.
fn split_storage_verb(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix("kv.")?;
    Some(match rest.split_once('.') {
        Some((storage, verb)) => (storage, verb),
        None => (rest, ""),
    })
}

impl Namespace for KvNamespace {
    fn name(&self) -> &'static str {
        // `kv` and not `kv.<something>`: the registry routes on the text before the first dot, so this is
        // the *only* key under which a storage can be reached, and it is one namespace per backend rather
        // than one per storage — see the type's documentation for why.
        "kv"
    }

    fn serve(&self, call: &Call) -> Return {
        let (store, params, verb) = match self.resolve(call) {
            Resolved::Ready {
                store,
                params,
                verb,
            } => (store, params, verb),
            Resolved::Refused(refusal) => return refusal,
        };

        match verb {
            "get" => Self::get(store, &params),
            "set" => Self::set(store, &params, call),
            "setIfAbsent" => Self::set_if_absent(store, &params, call),
            "has" => Self::has(store, &params),
            "delete" => Self::delete(store, &params),
            "clear" => Self::clear(store),
            "ttl" => Self::ttl(store, &params),
            "getMultiple" => Self::get_multiple(store, &params),
            "setMultiple" => Self::set_multiple(store, &params, call),
            other => Return::refused(format!(
                "no kv storage serves {other:?}; the methods are get, set, setIfAbsent, has, delete, \
                 clear, ttl, getMultiple and setMultiple"
            )),
        }
    }
}

impl KvNamespace {
    /// The key a call names, or the refusal that says what was wrong with it.
    ///
    /// One helper because every method but `clear` and the batches begins the same way, and a method that
    /// read the key itself would be a method that could disagree about whether an empty key is a key.
    fn key_of(params: &Params, method: &str) -> std::result::Result<Vec<u8>, Return> {
        match params.base64("key") {
            Ok(Some(key)) if !key.is_empty() => Ok(key),
            Ok(Some(_)) => Err(Return::refused(format!(
                "{method} was given an empty key, which cannot be stored"
            ))),
            Ok(None) => Err(Return::refused(format!(
                "{method} needs a \"key\" parameter, base64-encoded"
            ))),
            Err(err) => Err(Return::refused(format!("{method} was called with {err}"))),
        }
    }

    fn get(store: &Arc<dyn volucer_kv::Store>, params: &Params) -> Return {
        let key = match Self::key_of(params, "kv.get") {
            Ok(key) => key,
            Err(refusal) => return refusal,
        };
        Self::attempt(
            "get",
            || store.get(&key),
            |value| match value {
                Some(bytes) => Return::ok(serde_json::json!({ "value": encode_base64(&bytes) })),
                // An explicit `null` rather than an absent field, so a client can tell "there is no value"
                // from "the server sent something this client's version does not understand".
                None => Return::ok(serde_json::json!({ "value": null })),
            },
        )
    }

    fn set(store: &Arc<dyn volucer_kv::Store>, params: &Params, call: &Call) -> Return {
        let key = match Self::key_of(params, "kv.set") {
            Ok(key) => key,
            Err(refusal) => return refusal,
        };
        let value = match params.base64("value") {
            Ok(Some(value)) => value,
            // An empty *value* is a value: caching `""` is an ordinary thing to do, and refusing it would
            // be this method inventing a rule PSR-16 does not have.
            Ok(None) => {
                return Return::refused("kv.set needs a \"value\" parameter, base64-encoded")
            }
            Err(err) => return Return::refused(format!("kv.set was called with {err}")),
        };
        let ttl = match Self::ttl_from(params, &call.name) {
            Ok(ttl) => ttl,
            Err(refusal) => return refusal,
        };

        Self::attempt(
            "set",
            || store.set(&key, value, ttl),
            |()| Return::ok(serde_json::json!({ "stored": true })),
        )
    }

    /// `kv.setIfAbsent` — the conditional write.
    ///
    /// **The one method in this namespace that is not a cache operation.** It reaches the store's
    /// `set_if_absent`, which is atomic per driver (`create_new`, a shard lock, `SET NX`), and it is
    /// the answer to an application that needs to protect an invariant:
    /// a lock has no fencing token and cannot stop a late writer, and a conditional write can because
    /// the *storage* decides.
    ///
    /// The answer distinguishes the two outcomes, because the caller's next action differs: `stored`
    /// means this call's value is the one there, and `stored: false` means somebody else's is — which
    /// is a success, not an error, and must not be reported as one.
    fn set_if_absent(store: &Arc<dyn volucer_kv::Store>, params: &Params, call: &Call) -> Return {
        let key = match Self::key_of(params, "kv.setIfAbsent") {
            Ok(key) => key,
            Err(refusal) => return refusal,
        };
        let value = match params.base64("value") {
            Ok(Some(value)) => value,
            Ok(None) => {
                return Return::refused(
                    "kv.setIfAbsent needs a \"value\" parameter, base64-encoded",
                )
            }
            Err(err) => return Return::refused(format!("kv.setIfAbsent was called with {err}")),
        };
        let ttl = match Self::ttl_from(params, &call.name) {
            Ok(ttl) => ttl,
            Err(refusal) => return refusal,
        };

        Self::attempt(
            "set",
            || store.set_if_absent(&key, value, ttl),
            |stored| {
                // `stored` alone, deliberately: `false` is a **successful answer** — somebody else got
                // there first — and a client that read it as a failure would retry a conditional write
                // that was correctly refused. The field is named for the question, not for an outcome.
                Return::ok(serde_json::json!({ "stored": stored }))
            },
        )
    }

    fn has(store: &Arc<dyn volucer_kv::Store>, params: &Params) -> Return {
        let key = match Self::key_of(params, "kv.has") {
            Ok(key) => key,
            Err(refusal) => return refusal,
        };
        // Answered through `ttl` rather than `get`, so that `has` does not copy a value that may be a
        // megabyte out of the store to find out whether it is there. The three-state answer is what makes
        // that possible, and it is the reason `Ttl` exists rather than `Option<Duration>`.
        Self::attempt(
            "has",
            || store.ttl(&key),
            |ttl| Return::ok(serde_json::json!({ "present": ttl.is_present() })),
        )
    }

    fn delete(store: &Arc<dyn volucer_kv::Store>, params: &Params) -> Return {
        let key = match Self::key_of(params, "kv.delete") {
            Ok(key) => key,
            Err(refusal) => return refusal,
        };
        Self::attempt(
            "delete",
            || store.delete(&key),
            |deleted| Return::ok(serde_json::json!({ "deleted": deleted })),
        )
    }

    fn clear(store: &Arc<dyn volucer_kv::Store>) -> Return {
        // Takes no parameters and ignores any it is given, which is deliberate rather than an omission: a
        // client sending `{}` and one sending nothing mean the same thing, and there is no key here whose
        // typo could be mistaken for a default.
        Self::attempt(
            "clear",
            || store.clear(),
            |()| Return::ok(serde_json::json!({ "cleared": true })),
        )
    }

    fn ttl(store: &Arc<dyn volucer_kv::Store>, params: &Params) -> Return {
        let key = match Self::key_of(params, "kv.ttl") {
            Ok(key) => key,
            Err(refusal) => return refusal,
        };
        Self::attempt(
            "ttl",
            || store.ttl(&key),
            |ttl| match ttl {
                // A word rather than a number, because the three states are not a range: a client checking
                // `seconds > 0` would read "never expires" as "expired".
                volucer_kv::Ttl::Missing => Return::ok(serde_json::json!({ "ttl": "missing" })),
                volucer_kv::Ttl::Forever => Return::ok(serde_json::json!({ "ttl": "forever" })),
                volucer_kv::Ttl::In(left) => Return::ok(serde_json::json!({
                    // Rounded *up*, so a client checking `remaining >= 1` does not see zero for a key that
                    // is still there for another 900 microseconds.
                    "ttl": left.as_secs_f64().ceil() as u64,
                })),
            },
        )
    }

    fn get_multiple(store: &Arc<dyn volucer_kv::Store>, params: &Params) -> Return {
        let keys = match Self::keys_of(params, "kv.getMultiple") {
            Ok(keys) => keys,
            Err(refusal) => return refusal,
        };
        let borrowed: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        Self::attempt(
            "getMultiple",
            || store.get_many(&borrowed),
            |values| {
                // Positional on the wire too, and the same length as the request: a client pairing keys
                // with values by index is what a batch is for, so the answer must not be shorter.
                let encoded: Vec<serde_json::Value> = values
                    .into_iter()
                    .map(|value| match value {
                        Some(bytes) => serde_json::Value::String(encode_base64(&bytes)),
                        None => serde_json::Value::Null,
                    })
                    .collect();
                Return::ok(serde_json::json!({ "values": encoded }))
            },
        )
    }

    fn set_multiple(store: &Arc<dyn volucer_kv::Store>, params: &Params, call: &Call) -> Return {
        let ttl = match Self::ttl_from(params, &call.name) {
            Ok(ttl) => ttl,
            Err(refusal) => return refusal,
        };

        // An object rather than a list of pairs: JSON has no pair type, and `{"<base64 key>": "<base64
        // value>"}` is what a PHP caller builds from an array with no work at all.
        let Some(entries) = params.raw("values").and_then(serde_json::Value::as_object) else {
            return Return::refused(
                "kv.setMultiple needs a \"values\" object mapping base64 keys to base64 values",
            );
        };

        let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(entries.len());
        for (encoded_key, encoded_value) in entries {
            let key = match decode_base64(encoded_key) {
                Ok(key) => key,
                Err(reason) => return Return::refused(format!("a key in the batch {reason}")),
            };
            let Some(encoded_value) = encoded_value.as_str() else {
                return Return::refused(
                    "the value for a key in the batch is not a string, so it cannot be base64; every \
                     value must be a base64-encoded string",
                );
            };
            let value = match decode_base64(encoded_value) {
                Ok(value) => value,
                Err(reason) => return Return::refused(format!("a value in the batch {reason}")),
            };
            pairs.push((key, value));
        }

        let count = pairs.len();
        Self::attempt(
            "setMultiple",
            || store.set_many(&pairs, ttl),
            move |()| Return::ok(serde_json::json!({ "stored": count })),
        )
    }

    /// The keys of a batch call, refusing a parameter that is not a list of base64 strings.
    ///
    /// **Decoded, exactly as a single call's `key` is.** This read the list as plain strings and used
    /// their literal UTF-8 bytes, while `setMultiple` decoded both halves of its object — so a batch and a
    /// single key disagreed about what a key *is*, and the refusal below named an encoding the code did
    /// not apply. The symptom was silent rather than loud: `getMultiple` reported every key as missing,
    /// and `setMultiple` stored under a name no `get` could produce, which looks like a cache that never
    /// hits rather than like a bug.
    ///
    /// The position is named (`keys[0]`) because a batch is the one place a parameter can be wrong in
    /// several *equally plausible* ways, and "a key is not base64" would leave a caller re-reading a list
    /// to find which one.
    fn keys_of(params: &Params, method: &str) -> std::result::Result<Vec<Vec<u8>>, Return> {
        let keys = match params.string_list("keys") {
            Ok(Some(keys)) => keys,
            Ok(None) => {
                return Err(Return::refused(format!(
                    "{method} needs a \"keys\" list of base64-encoded keys"
                )))
            }
            Err(err) => return Err(Return::refused(format!("{method} was called with {err}"))),
        };

        let mut decoded = Vec::with_capacity(keys.len());
        for (index, encoded) in keys.into_iter().enumerate() {
            match decode_base64(&encoded) {
                // The same rule a single key follows: an empty key cannot be stored, so it is refused
                // rather than looked up and reported as a miss.
                Ok(key) if key.is_empty() => {
                    return Err(Return::refused(format!(
                        "{method} was given an empty key at keys[{index}], which cannot be stored"
                    )))
                }
                Ok(key) => decoded.push(key),
                Err(reason) => {
                    return Err(Return::refused(format!("{method} keys[{index}] {reason}")))
                }
            }
        }
        Ok(decoded)
    }
}

/// The `lock` namespace: one lock backend, reached by resource name.
///
/// # One namespace holding one backend, unlike `kv`
///
/// `KvNamespace` holds several storages because a deployment names them and a worker has to say which.
/// A lock is named by its **resource**, so there is nothing for a second lock backend to mean: two of
/// them would be two namespaces that do not see each other, and two processes locked on `"pdf:create"`
/// through different ones would both believe they were inside the section. `[lock]` is therefore a
/// single table, and `services = ["lock"]` is the whole of what a worker writes.
///
/// # The verbs, and the two answers that are deliberately not a boolean
///
/// `lock.acquire`, `.try_acquire`, `.release`, `.release_all`, `.exists`, `.holders`, `.update_ttl`.
///
/// An acquisition answers `{"acquired": …, "id": …, "mode": …, "remaining_ms": …}`. `acquired: false` is
/// contention and is a *successful* call, because nothing failed: the caller knows it does not hold the
/// lock, which is exactly what RoadRunner's `Response.Ok` conveys on its own wire and what its
/// documentation tells applications to check before entering the section.
///
/// A backend failure during an acquisition is **`Return::unknown_state`**, not a refusal. That is the
/// whole reason the third answer exists: a Redis that dropped a reply mid-acquire may or may not have set
/// the key, and a caller told "not acquired" would walk into the section anyway. `unknown: true` tells it
/// to resolve the question with `lock.exists` — the instruction RoadRunner's own documentation gives in
/// prose, made mechanical.
///
/// # Ids
///
/// An acquisition with no `id` gets one from [`volucer_lock::generate_id`], and the answer carries it.
/// **The caller must keep it**: an id is what release and renewal are scoped by, and a caller that loses
/// one has a lock nobody can release until its lease runs out. That is a hazard of RoadRunner's design
/// rather than of this implementation — the alternative, a server-held handle keyed by a connection, does
/// not exist here, because a call arrives on a request and the request ends.
///
/// # `ttl` is in microseconds, and zero means "until released"
///
/// Both are RoadRunner's own wire semantics, and both are stated because each is the opposite of an
/// obvious guess. Microseconds because a contended cache fill wants tens of milliseconds and seconds
/// cannot express one. Zero-means-for-ever because that is what a lock TTL of zero has always meant,
/// and it is the *opposite* of what a zero TTL means to a KV value — so a copy of the KV accessor here
/// would have produced a lock released the instant it was granted.
pub struct LockNamespace {
    /// `None` when the deployment configured no `[lock]` table. The namespace is then not installed at
    /// all — see `dispatch.rs` — so this is a belt for a test, not a path a worker can reach.
    locks: Arc<dyn volucer_lock::Locks>,
}

impl LockNamespace {
    /// A namespace over one lock backend.
    pub fn new(locks: Arc<dyn volucer_lock::Locks>) -> Self {
        LockNamespace { locks }
    }

    /// The resource a call names, or a refusal.
    ///
    /// **Required, and checked for shape before the backend sees it**, so a missing `resource` is told
    /// apart from a resource the backend refuses. The first is a client built against a different method
    /// set; the second is a name this server will not store.
    fn resource_of(params: &Params, method: &str) -> std::result::Result<String, Return> {
        match params.required_string("resource") {
            Ok(resource) => Ok(resource),
            Err(err) => Err(Return::refused(format!("{method} was called with {err}"))),
        }
    }

    /// The id a call names, or a fresh one.
    ///
    /// Absent, empty and `null` all mean "generate one", which is deliberate: a client that sends
    /// `"id": ""` because it built the params from a template means what a client that omits the key
    /// means, and refusing it would be a distinction with no purpose behind it.
    fn id_of(params: &Params) -> std::result::Result<String, Return> {
        match params.string("id") {
            Ok(Some(id)) if !id.is_empty() => Ok(id),
            Ok(_) => Ok(volucer_lock::generate_id()),
            Err(err) => Err(Return::refused(format!("the id {err}"))),
        }
    }

    /// The hold a call asks for, from `mode` and `ttl`.
    ///
    /// The mode defaults to **exclusive**, which is the reading a caller who did not think about it
    /// wants: a shared lock is an optimisation for a read path, and defaulting to it would silently stop
    /// two writers from excluding each other.
    fn hold_of(params: &Params, method: &str) -> std::result::Result<(Mode, Lease), Return> {
        let mode = match params.string("mode") {
            Ok(None) => Mode::Exclusive,
            Ok(Some(mode)) => match mode.as_str() {
                "exclusive" | "write" => Mode::Exclusive,
                "shared" | "read" => Mode::Shared,
                other => {
                    return Err(Return::refused(format!(
                        "the mode {other:?} for {method} is neither \"exclusive\" nor \"shared\""
                    )))
                }
            },
            Err(err) => return Err(Return::refused(format!("the mode for {method} {err}"))),
        };
        Ok((mode, Self::lease_of(params, method)?))
    }

    /// The lease a call asks for, from `ttl` in microseconds.
    ///
    /// Zero and absent both mean [`Lease::Forever`] — "held until released" — which is the one place
    /// where copying the KV TTL accessor would have produced a lock released the instant it was granted.
    fn lease_of(params: &Params, method: &str) -> std::result::Result<Lease, Return> {
        match params.microseconds("ttl") {
            Ok(None) => Ok(Lease::Forever),
            Ok(Some(Duration::ZERO)) => Ok(Lease::Forever),
            Ok(Some(ttl)) => Ok(Lease::for_duration(ttl)),
            Err(err) => Err(Return::refused(format!("the ttl for {method} {err}"))),
        }
    }

    /// How long an acquisition may wait, from `wait` in microseconds.
    ///
    /// Absent and zero are both "one attempt", because that is what a zero wait has always meant here and
    /// a client that omits the key is the same client that sent zero.
    fn wait_of(params: &Params, method: &str) -> std::result::Result<Duration, Return> {
        match params.microseconds("wait") {
            Ok(None) => Ok(Duration::ZERO),
            Ok(Some(wait)) => Ok(wait),
            Err(err) => Err(Return::refused(format!("the wait for {method} {err}"))),
        }
    }

    /// Run a backend operation, turning any failure into the right kind of refusal.
    ///
    /// **The one place the unknown/known distinction is decided**, so no verb can get it wrong. Three
    /// kinds of failure arrive here and they are not the same answer:
    ///
    /// - `Error::Unknown` is undetermined by construction — the driver cannot say whether the command
    ///   took effect — so it becomes [`Return::unknown_state`] whatever the verb is.
    /// - `BadResource`, `BadId` and `AlreadyHeld` are **decided**: the backend refused before it touched
    ///   anything, so nothing can be in an unknown state, and a caller may retry with a better name.
    /// - `Error::Backend` is undetermined **during an acquisition only**, because the command may have
    ///   reached the server before the failure and a lock may exist that the caller does not know it
    ///   holds. Everywhere else it is a refusal.
    ///
    /// The first version of this got the last two wrong — it reported *any* failure during an acquisition
    /// as unknown, including a name the backend refused locally — and the test for it caught that. The
    /// reason it matters is not tidiness: `unknown` tells a caller to go and ask, and a flag set on
    /// failures that are perfectly well known is a flag callers learn to ignore.
    fn attempt<T>(
        method: &str,
        resource: &str,
        acquiring: bool,
        op: impl FnOnce() -> volucer_lock::Result<T>,
        success: impl FnOnce(T) -> Return,
    ) -> Return {
        match op() {
            Ok(value) => success(value),
            Err(err) => {
                tracing::warn!(method, resource, %err, "a lock call failed");
                let undetermined = match err {
                    volucer_lock::Error::Unknown {
                        ref reason,
                        operation,
                        ..
                    } => {
                        return Return::unknown_state(format!(
                            "{method} {operation} on {resource:?} left the lock state unknown: {reason}"
                        ))
                    }
                    volucer_lock::Error::Backend { .. } => acquiring,
                    volucer_lock::Error::BadResource { .. }
                    | volucer_lock::Error::BadId { .. }
                    | volucer_lock::Error::AlreadyHeld { .. } => false,
                };

                if undetermined {
                    return Return::unknown_state(format!(
                        "{method} on {resource:?} left the lock state unknown: {err}"
                    ));
                }
                Return::refused(format!("{method} on {resource:?} failed: {err}"))
            }
        }
    }

    /// The answer shape every acquisition uses.
    ///
    /// `id` is echoed even when nothing was acquired, because a client that sent no id has just been
    /// handed one and needs it regardless of the outcome: the next call it makes must use the same one or
    /// it will contend with itself.
    fn held(holder: Option<volucer_lock::Holder>, id: &str) -> Return {
        let Some(holder) = holder else {
            return Return::ok(serde_json::json!({
                "acquired": false,
                "id": id,
                "mode": null,
                "remaining_ms": null,
            }));
        };
        Return::ok(serde_json::json!({
            "acquired": true,
            "id": holder.id,
            "mode": holder.mode.as_str(),
            "remaining_ms": holder.remaining.map(|left| left.as_millis() as u64),
        }))
    }
}

impl Namespace for LockNamespace {
    fn name(&self) -> &'static str {
        // `lock` and nothing else: a lock is named by its resource, so there is one lock namespace per
        // deployment rather than one per backend — see the type's documentation.
        "lock"
    }

    fn serve(&self, call: &Call) -> Return {
        let params = match Params::from_value(&call.params, &call.name) {
            Ok(params) => params,
            Err(err) => {
                return Return::refused(format!("the {} method was called with {err}", call.name))
            }
        };

        // The prefix is stripped here rather than left to `MethodRegistry`, because the registry routes
        // on the text before the first dot: everything below is a verb with no `lock.` on it, which is
        // what makes the match arms read as the method names a client writes.
        let verb = match call.name.strip_prefix("lock.") {
            Some(verb) if !verb.is_empty() => verb,
            _ => {
                return Return::refused(format!(
                    "{} does not name a lock method; {}",
                    call.name, METHODS
                ))
            }
        };

        match verb {
            "acquire" | "try_acquire" => {
                let resource = match Self::resource_of(&params, &call.name) {
                    Ok(resource) => resource,
                    Err(refusal) => return refusal,
                };
                let (mode, lease) = match Self::hold_of(&params, &call.name) {
                    Ok(hold) => hold,
                    Err(refusal) => return refusal,
                };
                // `try_acquire` takes no `wait` and ignores one if it is sent, rather than refusing it:
                // the two methods exist to say different things, and a client that passes both means the
                // one it called.
                let wait = if verb == "try_acquire" {
                    Duration::ZERO
                } else {
                    match Self::wait_of(&params, &call.name) {
                        Ok(wait) => wait,
                        Err(refusal) => return refusal,
                    }
                };
                let id = match Self::id_of(&params) {
                    Ok(id) => id,
                    Err(refusal) => return refusal,
                };
                Self::attempt(
                    verb,
                    &resource,
                    true,
                    || self.locks.acquire(&resource, &id, mode, lease, wait),
                    |holder| Self::held(holder, &id),
                )
            }
            "release" => {
                let resource = match Self::resource_of(&params, &call.name) {
                    Ok(resource) => resource,
                    Err(refusal) => return refusal,
                };
                let id = match Self::id_of(&params) {
                    Ok(id) => id,
                    Err(refusal) => return refusal,
                };
                Self::attempt(
                    "release",
                    &resource,
                    false,
                    || self.locks.release(&resource, &id),
                    // `released: false` is an answer, not a failure: "my lock is already gone" is what a
                    // `finally`-shaped caller most wants to hear, and the `id` is echoed so it can log
                    // which one it was.
                    |released| Return::ok(serde_json::json!({ "released": released, "id": id })),
                )
            }
            "release_all" => {
                let resource = match Self::resource_of(&params, &call.name) {
                    Ok(resource) => resource,
                    Err(refusal) => return refusal,
                };
                Self::attempt(
                    "release_all",
                    &resource,
                    false,
                    || self.locks.release_all(&resource),
                    |released| Return::ok(serde_json::json!({ "released": released })),
                )
            }
            "exists" => {
                let resource = match Self::resource_of(&params, &call.name) {
                    Ok(resource) => resource,
                    Err(refusal) => return refusal,
                };
                Self::attempt(
                    "exists",
                    &resource,
                    false,
                    || self.locks.exists(&resource),
                    |exists| Return::ok(serde_json::json!({ "exists": exists })),
                )
            }
            "holders" => {
                let resource = match Self::resource_of(&params, &call.name) {
                    Ok(resource) => resource,
                    Err(refusal) => return refusal,
                };
                Self::attempt(
                    "holders",
                    &resource,
                    false,
                    || self.locks.holders(&resource),
                    |holders| {
                        // Built rather than serialized through a derive, because `Holder::remaining` is a
                        // `Duration` and the wire carries milliseconds: a `Serialize` on the type would put
                        // seconds-and-nanos in one answer and milliseconds in another, which is how a
                        // client reading two methods comes to disagree with itself.
                        let holders: Vec<serde_json::Value> = holders
                            .into_iter()
                            .map(|holder| {
                                serde_json::json!({
                                    "id": holder.id,
                                    "mode": holder.mode.as_str(),
                                    "remaining_ms": holder.remaining.map(|left| left.as_millis() as u64),
                                })
                            })
                            .collect();
                        Return::ok(serde_json::json!({ "holders": holders }))
                    },
                )
            }
            "update_ttl" => {
                let resource = match Self::resource_of(&params, &call.name) {
                    Ok(resource) => resource,
                    Err(refusal) => return refusal,
                };
                let id = match Self::id_of(&params) {
                    Ok(id) => id,
                    Err(refusal) => return refusal,
                };
                // Only the lease is read here, and the mode is deliberately not consulted: a renewal
                // changes a deadline and nothing else. Taking `mode` and ignoring it would be an argument
                // that looks like it does something.
                let lease = match Self::lease_of(&params, &call.name) {
                    Ok(lease) => lease,
                    Err(refusal) => return refusal,
                };
                Self::attempt(
                    "update_ttl",
                    &resource,
                    false,
                    || self.locks.update_lease(&resource, &id, lease),
                    // `updated: false` means the id holds nothing, which is the answer a caller must act
                    // on: the section it is in is no longer protected.
                    |updated| Return::ok(serde_json::json!({ "updated": updated, "id": id })),
                )
            }
            other => Return::refused(format!(
                "the lock namespace does not serve {other:?}; {METHODS}"
            )),
        }
    }
}

/// The method list, written once so a refusal and the documentation cannot disagree about it.
const METHODS: &str =
    "the lock methods are acquire, try_acquire, release, release_all, exists, holders \
                       and update_ttl";

/// The `jobs` namespace: the **producer** side of a pipeline.
///
/// # Only pushes, and that is the whole of it
///
/// `jobs.push`, `jobs.push_batch`, `jobs.size` and `jobs.pipelines`. A worker cannot *reserve* a job
/// through the call plane, and the reason is the design rather than an omission: a reservation is what a
/// consumer's own channel is for, because a reserved job's lease starts ticking
/// the moment it is handed out — and a job handed into a *request* would be held by a worker that is
/// already busy with something else, with its lease running down while it finishes.
///
/// So the split is: an HTTP worker pushes (a request that needs work done later), a consumer process
/// reserves and acks (which is what it exists for). Both reach the same pipeline; neither can do the
/// other's half.
///
/// # A refused push is a refusal, never an unknown
///
/// There is no `unknown` here and there is deliberately no room for one: a push either put the job in the
/// pipeline or it did not, and a driver that could not tell would be one whose caller has to reconcile.
/// The one thing a caller must be told is *which* pipeline it did not go into, which is why the refusals
/// name it.
pub struct JobsNamespace {
    /// The pipelines this backend may push to, by name.
    ///
    /// A map rather than one driver, because a queue **is** named: unlike a KV storage there is no
    /// per-name capability here — the `jobs` service grants pushing to every pipeline in the deployment —
    /// but the name still has to be resolved to a driver on every call, and this is where that happens.
    pipelines: BTreeMap<String, Arc<dyn volucer_jobs::Driver>>,
}

impl JobsNamespace {
    /// A namespace over the deployment's pipelines.
    pub fn new(pipelines: BTreeMap<String, Arc<dyn volucer_jobs::Driver>>) -> Self {
        JobsNamespace { pipelines }
    }

    /// The driver for a pipeline, or a refusal naming the ones there are.
    ///
    /// `Driver`'s own methods refuse an unknown pipeline too, and this is not a duplicate of that: the
    /// *namespace* has to know which pipelines exist before it can even choose a driver, and a caller
    /// that asked for a pipeline the deployment does not have should be told so by this side rather than by
    /// whichever driver happened to answer.
    fn driver(&self, name: &str) -> std::result::Result<&Arc<dyn volucer_jobs::Driver>, Return> {
        self.pipelines.get(name).ok_or_else(|| {
            Return::refused(format!(
                "there is no pipeline named {name:?}; {}",
                self.available()
            ))
        })
    }

    fn available(&self) -> String {
        if self.pipelines.is_empty() {
            "this deployment configures no pipelines at all".to_string()
        } else {
            format!(
                "this deployment has {}",
                self.pipelines
                    .keys()
                    .map(|name| format!("{name:?}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    }

    /// One pushed job, from a call's params.
    ///
    /// The headers are read as a JSON object of **strings**, refused otherwise rather than stringified:
    /// a header whose value is a number is a caller that meant to put it in the payload, and coercing it
    /// would make the queue a place where types go to die. It is the same rule `Params` enforces for a
    /// typed parameter, applied to a map.
    fn pushed(params: &Params, method: &str) -> std::result::Result<(String, Pushed), Return> {
        let pipeline = match params.required_string("pipeline") {
            Ok(pipeline) => pipeline,
            Err(err) => return Err(Return::refused(format!("{method} was called with {err}"))),
        };

        let task = match params.required_string("task") {
            Ok(task) => task,
            Err(err) => return Err(Return::refused(format!("{method} was called with {err}"))),
        };

        // **Base64, like a KV value and like the lock's resource.** A job payload is the application's
        // own bytes — a serialized object, a compressed blob, an encrypted message — and a JSON string
        // cannot carry a byte above `0x7f`. This is the same decision as the KV value's, and for the same reason.
        let payload = match params.base64("payload") {
            Ok(payload) => payload.unwrap_or_default(),
            Err(err) => return Err(Return::refused(format!("{method} was called with {err}"))),
        };

        let mut job = Pushed::new(task).with_payload(payload);
        if let Some(raw) = params.raw("headers") {
            match raw {
                serde_json::Value::Null => {}
                serde_json::Value::Object(headers) => {
                    for (name, value) in headers {
                        match value.as_str() {
                            Some(value) => {
                                job = job.with_header(name.clone(), value);
                            }
                            None => {
                                return Err(Return::refused(format!(
                                    "{method} was given a header {name:?} that is a {}, and headers are \
                                     strings — put a structured value in the payload instead",
                                    json_type_name(value)
                                )))
                            }
                        }
                    }
                }
                other => {
                    return Err(Return::refused(format!(
                        "{method} was given headers that are a {}, and they must be an object of strings",
                        json_type_name(other)
                    )))
                }
            }
        }

        Ok((pipeline, job))
    }

    /// The answer shape a push uses.
    fn pushed_answer(id: &str) -> Return {
        Return::ok(serde_json::json!({ "pushed": true, "id": id }))
    }
}

impl Namespace for JobsNamespace {
    fn name(&self) -> &'static str {
        "jobs"
    }

    fn serve(&self, call: &Call) -> Return {
        let params = match Params::from_value(&call.params, &call.name) {
            Ok(params) => params,
            Err(err) => {
                return Return::refused(format!("the {} method was called with {err}", call.name))
            }
        };

        let verb = match call.name.strip_prefix("jobs.") {
            Some(verb) if !verb.is_empty() => verb,
            _ => {
                return Return::refused(format!(
                    "{} does not name a jobs method; {}",
                    call.name, METHODS_JOBS
                ))
            }
        };

        match verb {
            "push" => {
                let (pipeline, job) = match Self::pushed(&params, &call.name) {
                    Ok(pair) => pair,
                    Err(refusal) => return refusal,
                };
                let driver = match self.driver(&pipeline) {
                    Ok(driver) => driver,
                    Err(refusal) => return refusal,
                };
                match driver.push(&pipeline, job) {
                    Ok(id) => Self::pushed_answer(&id),
                    Err(err) => {
                        tracing::warn!(pipeline, %err, "a job push failed");
                        Return::refused(format!("the push to {pipeline:?} failed: {err}"))
                    }
                }
            }
            "push_batch" => {
                // The batch is one call where the loop is many, which is what a batch is *for* — and it is
                // deliberately **not atomic**: a batch whose third push fails has already pushed two, and
                // claiming otherwise would make the caller's retry duplicate them. So a partial batch is
                // reported as a partial batch, with the ids that made it.
                let Some(jobs) = params.raw("jobs").and_then(serde_json::Value::as_array) else {
                    return Return::refused(
                        "jobs.push_batch needs a \"jobs\" array of {pipeline, task, payload, headers} \
                         objects",
                    );
                };

                let mut ids: Vec<String> = Vec::with_capacity(jobs.len());
                for (index, entry) in jobs.iter().enumerate() {
                    let nested = match Params::from_value(entry, &call.name) {
                        Ok(nested) => nested,
                        Err(err) => {
                            return Return::ok(serde_json::json!({
                                "pushed": ids.len(),
                                "ids": ids,
                                "failed_index": index,
                                "error": format!("the entry at index {index} was called with {err}"),
                            }))
                        }
                    };
                    let (pipeline, job) = match Self::pushed(&nested, &call.name) {
                        Ok(pair) => pair,
                        Err(refusal) => {
                            return Return::ok(serde_json::json!({
                                "pushed": ids.len(),
                                "ids": ids,
                                "failed_index": index,
                                "error": refusal.error,
                            }))
                        }
                    };
                    let driver = match self.driver(&pipeline) {
                        Ok(driver) => driver,
                        Err(refusal) => {
                            return Return::ok(serde_json::json!({
                                "pushed": ids.len(),
                                "ids": ids,
                                "failed_index": index,
                                "error": refusal.error,
                            }))
                        }
                    };
                    match driver.push(&pipeline, job) {
                        Ok(id) => ids.push(id),
                        Err(err) => {
                            return Return::ok(serde_json::json!({
                                "pushed": ids.len(),
                                "ids": ids,
                                "failed_index": index,
                                "error": format!("the push to {pipeline:?} failed: {err}"),
                            }))
                        }
                    }
                }
                Return::ok(
                    serde_json::json!({ "pushed": ids.len(), "ids": ids, "failed_index": null }),
                )
            }
            "size" => {
                let pipeline = match params.required_string("pipeline") {
                    Ok(pipeline) => pipeline,
                    Err(err) => return Return::refused(format!("jobs.size was called with {err}")),
                };
                let driver = match self.driver(&pipeline) {
                    Ok(driver) => driver,
                    Err(refusal) => return refusal,
                };
                match (driver.size(&pipeline), driver.in_flight(&pipeline)) {
                    (Ok(size), Ok(in_flight)) => Return::ok(serde_json::json!({
                        // Both numbers, in one answer, because the pair is what an operator reads: a queue
                        // whose `size` grows and whose `in_flight` stays flat is a consumer that is stuck,
                        // and neither number says that alone.
                        "size": size,
                        "in_flight": in_flight,
                    })),
                    (Err(err), _) | (_, Err(err)) => Return::refused(format!("{err}")),
                }
            }
            "pipelines" => {
                // The namespace's own list rather than a driver's, because a deployment may have several
                // drivers and the question is which *pipelines* exist. A driver's own `pipelines()` would
                // answer for the pipelines it was given, which is the same set today and would stop being
                // so the moment a second driver arrives.
                let pipelines: Vec<serde_json::Value> = self
                    .pipelines
                    .iter()
                    .map(|(name, driver)| {
                        serde_json::json!({ "name": name, "driver": driver.name() })
                    })
                    .collect();
                Return::ok(serde_json::json!({ "pipelines": pipelines }))
            }
            other => Return::refused(format!(
                "the jobs namespace does not serve {other:?}; {METHODS_JOBS}"
            )),
        }
    }
}

/// The jobs method list, written once so a refusal and the documentation cannot disagree.
const METHODS_JOBS: &str = "the jobs methods are push, push_batch, size and pipelines";

/// The JSON type a value is, for a refusal.
///
/// A free function rather than a method, because the one message that needs it is about a header value
/// inside a map and has no `Params` to ask.
fn json_type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// The `workers` namespace: what the pools look like, and how to restart one worker.
///
/// # Why this needs no new machinery
///
/// Every method here reads something that already exists. `workers.list` reads the pools the dispatcher
/// holds; `workers.reset` calls [`crate::WorkerPool::restart`], which the pool already had for its own
/// tests and for an operator. This is the payoff of making the call path the foundation: a control plane
/// is available from the first commit rather than after KV is written.
///
/// # Why it is a *separate* registry entry and not part of `config`
///
/// Because capability is per backend. A worker serving the public gets a registry
/// with no `workers` namespace, so it cannot restart its siblings; an operator's worker gets one that can.
/// Splitting the namespaces is what makes that a configuration decision rather than a code change.
pub struct WorkersNamespace {
    /// The pools, by backend name. Held weakly rather than as a dispatcher reference, so a registry can
    /// be built before the dispatcher that owns it — which is the order `serve` needs, since the handler
    /// is installed on channels as pools are built.
    pools: Arc<dyn PoolLookup>,
}

/// What the `workers` namespace can ask about the pools, without knowing what a `Dispatcher` is.
///
/// A trait rather than a `&Dispatcher` so that the registry does not depend on the dispatcher's whole
/// surface, and so a test can supply two pools and no configuration. The dispatcher implements it; see
/// `dispatch.rs`.
pub trait PoolLookup: Send + Sync {
    /// One entry per worker, across every pool, in a stable order.
    fn workers(&self) -> Vec<WorkerStatus>;

    /// Restart one worker by its index in [`PoolLookup::workers`].
    ///
    /// Returns [`ResetRefusal`] rather than a `String`, because the caller is not always a `Return`:
    /// the `[status]` listener answers a refusal with a **status code**, and it can only do that if
    /// the reason survives as a type. `curl -f` has to fail on "no such worker" without the caller
    /// parsing a document to find out, and a `String` would force exactly that.
    fn restart(&self, index: usize) -> std::result::Result<(), ResetRefusal>;

    /// Replace every application process that is not serving a request.
    ///
    /// The rolling restart, reachable from the same three places `restart` is — but unlike
    /// `restart` it is **not** about one worker: it is how a deployment puts new code in front of
    /// the same addresses without a second process or a dropped request.
    ///
    /// A default implementation that reports nothing rather than a required method, because the
    /// trait has a second implementor: `volucer-http`'s status listener holds a
    /// `Box<dyn PoolLookup>`-shaped handle and a test there supplies a recorder with no pools at
    /// all. Making this required would force every such fixture to answer a question it has no
    /// pools for, and the honest answer for "no pools" is an empty list.
    fn respawn_idle(&self) -> Vec<crate::respawn::RespawnReport> {
        Vec::new()
    }

    /// The same sweep, restricted to what a selector names.
    ///
    /// A separate method with a default that **ignores the selector and sweeps everything**, and that
    /// direction is deliberate: an implementation that has not been taught about targeting must not
    /// silently roll nothing when asked for `all`, which is what delegating to `respawn_idle` gets
    /// right. The reverse default — returning an empty report — would turn a missed `impl` into a
    /// deploy that quietly did nothing and reported success.
    fn respawn_idle_selected(
        &self,
        selector: &crate::respawn::RespawnSelector,
    ) -> Vec<crate::respawn::RespawnReport> {
        if selector.is_all() {
            self.respawn_idle()
        } else {
            Vec::new()
        }
    }
}

/// Why a `workers.reset` did not happen.
///
/// Three variants and no catch-all, because the three have three different callers' answers: an index
/// that does not exist is the *caller's* mistake and retrying it changes nothing, a slot that is
/// serving a request is a temporary condition worth retrying, and a worker that could not be booted
/// is the deployment's problem. Collapsing them would make the status code the listener picks a
/// guess.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResetRefusal {
    /// No worker has this index, across every pool.
    #[error(
        "worker index {index} does not exist; there are {workers} workers, and the list gives the \
         index to use"
    )]
    NoSuchWorker { index: usize, workers: usize },

    /// The slot is serving a request, and replacing it would lose that request.
    #[error("worker {index} is serving a request; try again when it is idle")]
    Busy { index: usize },

    /// The replacement could not be booted. The slot is **empty** now, so this is not a transient
    /// failure the caller can retry against the same worker.
    #[error("worker {index} could not be replaced: {reason}")]
    Failed { index: usize, reason: String },
}

impl ResetRefusal {
    /// The index this refusal is about, for a message that has to name it.
    #[must_use]
    pub fn index(&self) -> usize {
        match self {
            ResetRefusal::NoSuchWorker { index, .. }
            | ResetRefusal::Busy { index }
            | ResetRefusal::Failed { index, .. } => *index,
        }
    }

    /// Translate a pool-local index into the caller's global one.
    ///
    /// A pool is asked about `index - offset` and answers about that number, so every refusal has to
    /// travel back through the same subtraction. Applied here rather than at the call site because
    /// `dispatch.rs` is the only place that knows an offset exists, and a caller that had to remember
    /// would eventually be a second implementation of the one rule `workers.reset` exists to get right.
    #[must_use]
    pub fn rebased(self, offset: usize) -> Self {
        match self {
            ResetRefusal::NoSuchWorker { index, workers } => ResetRefusal::NoSuchWorker {
                index: index + offset,
                workers: workers + offset,
            },
            ResetRefusal::Busy { index } => ResetRefusal::Busy {
                index: index + offset,
            },
            ResetRefusal::Failed { index, reason } => ResetRefusal::Failed {
                index: index + offset,
                reason,
            },
        }
    }
}

/// One worker, as `workers.list` describes it.
///
/// `Deserialize` as well as `Serialize` because `GET /workers` and `volucer workers list` have to
/// agree about the document, and the way to make two readers agree is to make them one reader: the
/// command decodes this type rather than walking a `serde_json::Value` by field name, so a renamed
/// field is a compile error here instead of a blank column there.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkerStatus {
    /// The backend the pool belongs to, e.g. `app`.
    pub backend: String,
    /// The worker's index **across every pool**, which is what `workers.reset` takes.
    pub index: usize,
    /// The worker's index **within its own pool**, which is what its supervisor calls it.
    ///
    /// Reported as well as [`WorkerStatus::index`] because the two are different numbers whenever a
    /// deployment has two backends, and an operator reading a pool's own log needs the second.
    pub slot: usize,
    /// The process id, for correlating with `ps`.
    pub pid: u32,
    /// Whether the slot is free.
    pub idle: bool,
    /// Requests this worker has served since it booted.
    pub served: u64,
    /// The peak resident set the worker last reported, in bytes.
    pub memory_bytes: u64,
    /// The runtime: the PHP version and SAPI it reported at handshake, as one string.
    pub runtime: String,
    /// Which **master** boot this worker inherited, from [`HelloAck::boot_id`], or `0` for unknown.
    ///
    /// The one figure in this struct that does not change when a worker is recycled, because a
    /// replacement child is forked from the same master and runs the same code. An operator asking
    /// "did the deploy land" reads this: a pool whose slots all report the same non-zero value is a
    /// pool on one master, and a pool with two values is one mid-hand-over. `0` means the SDK
    /// predates the field, which is reported as unknown rather than as "the oldest boot".
    ///
    /// [`HelloAck::boot_id`]: volucer_worker::HelloAck::boot_id
    pub boot_id: u64,
}

impl WorkersNamespace {
    pub fn new(pools: Arc<dyn PoolLookup>) -> Self {
        WorkersNamespace { pools }
    }
}
impl Namespace for WorkersNamespace {
    fn name(&self) -> &'static str {
        "workers"
    }

    fn serve(&self, call: &Call) -> Return {
        match call.name.as_str() {
            "workers.list" => {
                // Serialized through the same codec boundary as everything else, so a field added to
                // `WorkerStatus` appears in the answer without a second place to remember.
                match serde_json::to_value(self.pools.workers()) {
                    Ok(value) => Return::ok(value),
                    Err(err) => {
                        Return::refused(format!("the worker list could not be encoded: {err}"))
                    }
                }
            }
            // Plural, because `MethodRegistry::serve` routes on the text before the **first** dot and
            // this namespace is registered as `"workers"`. The singular name this arm used to match
            // resolved to a `"worker"` namespace that no registry contains, so the lookup refused the
            // call before this arm was ever reached — the method was unreachable from a call from the
            // day it was written, on the worker channel as well as over `[rpc]`. Nothing caught it
            // because the `[status]` route of the same name calls `WorkerControl::restart` directly and
            // never comes through a registry.
            "workers.reset" => {
                // The index is taken from the params rather than from a name, because a name would have to
                // be unique across every pool and a slot's pid changes when it is replaced. The index is
                // what `workers.list` gives out, so the round trip is "list, then reset what you saw".
                let Some(index) = call.params.get("index").and_then(serde_json::Value::as_u64)
                else {
                    return Return::refused(
                        "workers.reset needs an integer \"index\"; take it from workers.list",
                    );
                };
                let Ok(index) = usize::try_from(index) else {
                    return Return::refused(format!(
                        "worker index {index} does not fit this platform"
                    ));
                };
                match self.pools.restart(index) {
                    Ok(()) => Return::ok(serde_json::json!({ "restarted": index })),
                    // A refusal, not an unknown state: `restart` either replaced the worker or it did
                    // not, and the pool knows which. Reporting `unknown` here would teach a caller to
                    // ignore the flag on exactly the call where it matters most.
                    Err(reason) => Return::refused(reason.to_string()),
                }
            }
            // The rolling restart, as a call so that a worker can deploy its siblings and a
            // `[rpc]` client can deploy a deployment. The report is returned whole rather than as a
            // count, because "two of eight replaced" is what tells an operator to sweep again.
            "workers.restart" => {
                let reports = self.pools.respawn_idle();
                match serde_json::to_value(&reports) {
                    Ok(value) => Return::ok(serde_json::json!({
                        "complete": reports.iter().all(crate::respawn::RespawnReport::is_complete),
                        "backends": value,
                    })),
                    Err(err) => Return::refused(format!(
                        "the rolling restart happened, but its report could not be encoded: {err}"
                    )),
                }
            }
            other => Return::refused(format!("the workers namespace does not serve {other}")),
        }
    }
}

/// The `websocket` namespace: the call plane's way to reach a socket.
///
/// # Why this namespace is what makes the architecture work
///
/// A connection's socket belongs to the front-end. An application's code runs in a worker, on a
/// request. Nothing in the worker can see a socket, and — the fact this whole design turns on — nothing
/// in the worker can *start* a conversation, because its exchange thread is parked waiting for work
/// between requests.
///
/// So a push has to come through the call plane, and that has one consequence worth stating plainly: the
/// **same registry answers a `CALL` on a worker's channel and a `CALL` over `[rpc]`**. A broadcast from a
/// queue consumer or a cron script — a process that serves no requests and holds no worker slot — is
/// therefore the same code path as one from a request handler, and it is the reason N connections do not
/// imply N workers.
///
/// # What it deliberately cannot do
///
/// It cannot *receive* a message; messages arrive as worker requests, because they are work. It cannot
/// open a connection; the front-end does that when the client asks. It cannot enumerate who is in a
/// channel; that would be a list of other clients' identities, and this namespace exists to deliver
/// frames rather than to describe people.
pub struct WebSocketNamespace {
    /// The live connections, shared with the front-end that created them.
    connections: Arc<volucer_websocket::ConnectionRegistry>,
}

impl WebSocketNamespace {
    /// A namespace over a deployment's connections.
    pub fn new(connections: Arc<volucer_websocket::ConnectionRegistry>) -> Self {
        WebSocketNamespace { connections }
    }

    /// The connection a call names, or the refusal that says why there is none.
    ///
    /// The two failures are kept apart on purpose: a missing parameter is a mistake in the calling code,
    /// and an id that names nothing is a connection that has closed — which an application must expect
    /// and handle rather than retry.
    fn connection_of(
        params: &Params,
        method: &str,
    ) -> std::result::Result<volucer_websocket::ConnectionId, Return> {
        match params.unsigned("connection") {
            Ok(Some(id)) => Ok(volucer_websocket::ConnectionId::from_wire(id)),
            Ok(None) => Err(Return::refused(format!(
                "{method} needs a \"connection\" parameter naming the connection to reach"
            ))),
            Err(err) => Err(Return::refused(format!("{method} was called with {err}"))),
        }
    }

    /// The payload a call carries, base64-decoded, with a bound.
    ///
    /// Base64 because a call's parameters are JSON and a frame is bytes: sending one as a JSON string
    /// would mean the payload had to be UTF-8, which would make `websocket.send` unable to carry what
    /// `websocket.send` with `binary` is for.
    fn payload_of(
        params: &Params,
        method: &str,
        limit: usize,
    ) -> std::result::Result<bytes::Bytes, Return> {
        let payload = match params.base64("data") {
            Ok(Some(payload)) => payload,
            Ok(None) => {
                return Err(Return::refused(format!(
                    "{method} needs a \"data\" parameter, base64-encoded"
                )))
            }
            Err(err) => return Err(Return::refused(format!("{method} was called with {err}"))),
        };
        if payload.len() > limit {
            // Refused by the server's own `max_frame_bytes` rather than silently truncated: a client
            // that received half a message would have no way to know, and the sender would be told
            // the send succeeded.
            return Err(Return::refused(format!(
                "{method} was given {} bytes of data, and this deployment's max_frame_bytes is {limit}",
                payload.len()
            )));
        }
        Ok(bytes::Bytes::from(payload))
    }

    /// Build a frame from a payload and the `binary` flag.
    fn frame(payload: bytes::Bytes, binary: bool) -> volucer_websocket::Frame {
        if binary {
            volucer_websocket::Frame::Binary(payload)
        } else {
            volucer_websocket::Frame::Text(payload)
        }
    }

    /// The answer for a [`PublishOutcome`], with the fields a caller acts on.
    ///
    /// A full queue is reported as `closed`, not as an error: the frame was *not* delivered to those
    /// connections and they are being closed, which is the policy this crate documents. An application
    /// that cannot see the count will believe its broadcast reached everybody.
    fn report(outcome: volucer_websocket::PublishOutcome) -> Return {
        match outcome {
            volucer_websocket::PublishOutcome::Delivered { connections } => {
                Return::ok(serde_json::json!({ "delivered": connections, "closed": [] }))
            }
            volucer_websocket::PublishOutcome::Overflowed {
                connections,
                closed,
            } => Return::ok(serde_json::json!({
                "delivered": connections,
                "closed": closed.iter().map(|id| id.get()).collect::<Vec<_>>(),
            })),
            // Not an error, and deliberately not an empty success either: "nobody is listening" is an
            // answer a chat server acts on (it may decide not to persist the message), and a client
            // that read it as a failure would retry a broadcast to nobody.
            volucer_websocket::PublishOutcome::NoConnections => {
                Return::ok(serde_json::json!({ "delivered": 0, "closed": [], "connections": 0 }))
            }
            volucer_websocket::PublishOutcome::UnknownConnection(id) => Return::refused(format!(
                "connection {id} is not open; it may have closed between the call and now"
            )),
        }
    }
}

impl Namespace for WebSocketNamespace {
    fn name(&self) -> &'static str {
        "websocket"
    }

    fn serve(&self, call: &Call) -> Return {
        let params = match Params::from_value(&call.params, &call.name) {
            Ok(params) => params,
            Err(err) => {
                return Return::refused(format!("the {} method was called with {err}", call.name))
            }
        };
        let limit = self.connections.limits().max_frame_bytes;

        match call.name.as_str() {
            "websocket.send" => {
                let id = match Self::connection_of(&params, "websocket.send") {
                    Ok(id) => id,
                    Err(refusal) => return refusal,
                };
                let payload = match Self::payload_of(&params, "websocket.send", limit) {
                    Ok(payload) => payload,
                    Err(refusal) => return refusal,
                };
                let binary = match params.boolean("binary") {
                    Ok(binary) => binary.unwrap_or(false),
                    Err(err) => {
                        return Return::refused(format!(
                            "websocket.send was called with {err}"
                        ))
                    }
                };
                Self::report(self.connections.send(id, Self::frame(payload, binary)))
            }
            "websocket.publish" => {
                let channel = match params.required_string("channel") {
                    Ok(channel) if !channel.is_empty() => channel,
                    Ok(_) => {
                        return Return::refused(
                            "websocket.publish needs a non-empty \"channel\" parameter",
                        )
                    }
                    Err(err) => {
                        return Return::refused(format!(
                            "websocket.publish was called with {err}"
                        ))
                    }
                };
                let payload = match Self::payload_of(&params, "websocket.publish", limit) {
                    Ok(payload) => payload,
                    Err(refusal) => return refusal,
                };
                let binary = match params.boolean("binary") {
                    Ok(binary) => binary.unwrap_or(false),
                    Err(err) => {
                        return Return::refused(format!(
                            "websocket.publish was called with {err}"
                        ))
                    }
                };

                // The site is **not** a parameter. An application names the channel it reasons about, and
                // requiring a site as well would make every call carry a piece of the deployment's
                // configuration — so the registry answers where that channel lives. Two sites sharing a
                // channel name is an ambiguity that is reported rather than resolved, because picking one
                // would silently drop the other site's listeners.
                let sites = self.connections.sites_with_channel(&channel);
                match sites.as_slice() {
                    [] => Self::report(volucer_websocket::PublishOutcome::NoConnections),
                    [site] => {
                        let except = match params.unsigned("except") {
                            Ok(Some(id)) => Some(volucer_websocket::ConnectionId::from_wire(id)),
                            Ok(None) => None,
                            Err(err) => {
                                return Return::refused(format!(
                                    "websocket.publish was called with {err}"
                                ))
                            }
                        };
                        Self::report(self.connections.publish(
                            site,
                            &channel,
                            Self::frame(payload, binary),
                            except,
                        ))
                    }
                    many => Return::refused(format!(
                        "the channel {channel:?} is in use on {} sites ({}); a publish names a channel and \
                         this name is not unique in this deployment",
                        many.len(),
                        many.join(", ")
                    )),
                }
            }
            "websocket.close" => {
                let id = match Self::connection_of(&params, "websocket.close") {
                    Ok(id) => id,
                    Err(refusal) => return refusal,
                };
                // The code is a `CloseCode` and not a number, so that a caller cannot send `1005` or
                // `1006` — the two codes RFC 6455 §7.4.1 forbids sending — by naming them.
                let code = match params.unsigned("code") {
                    Ok(None) => volucer_websocket::CloseCode::Normal,
                    Ok(Some(code)) => match close_code_from(code) {
                        Some(code) => code,
                        None => {
                            return Return::refused(format!(
                                "websocket.close was given code {code}, which is not one an application \
                                 may send; the codes are 1000 (normal), 1001 (going away), 1008 (policy) \
                                 and 1011 (internal)"
                            ))
                        }
                    },
                    Err(err) => return Return::refused(format!("websocket.close was called with {err}")),
                };
                if self.connections.close(id, code) {
                    Return::ok(serde_json::json!({ "closing": true }))
                } else {
                    Return::refused(format!(
                        "connection {id} is not open; it may have closed between the call and now"
                    ))
                }
            }
            "websocket.join" => {
                let id = match Self::connection_of(&params, "websocket.join") {
                    Ok(id) => id,
                    Err(refusal) => return refusal,
                };
                let channel = match params.required_string("channel") {
                    Ok(channel) if !channel.is_empty() => channel,
                    Ok(_) => {
                        return Return::refused("websocket.join needs a non-empty \"channel\" parameter")
                    }
                    Err(err) => return Return::refused(format!("websocket.join was called with {err}")),
                };
                // A join for a connection that has closed is **not** an error: a handler's `open` may
                // race the client's own disconnect, and the membership it wanted to establish is moot
                // either way. Answering `joined: false` says "this did not happen", which is true and
                // is what a handler can act on.
                let joined = self.connections.join(id, &channel);
                Return::ok(serde_json::json!({ "joined": joined }))
            }
            "websocket.leave" => {
                let id = match Self::connection_of(&params, "websocket.leave") {
                    Ok(id) => id,
                    Err(refusal) => return refusal,
                };
                let channel = match params.required_string("channel") {
                    Ok(channel) if !channel.is_empty() => channel,
                    Ok(_) => {
                        return Return::refused("websocket.leave needs a non-empty \"channel\" parameter")
                    }
                    Err(err) => return Return::refused(format!("websocket.leave was called with {err}")),
                };
                let left = self.connections.leave(id, &channel);
                Return::ok(serde_json::json!({ "left": left }))
            }
            "websocket.channelsOf" => {
                let id = match Self::connection_of(&params, "websocket.channelsOf") {
                    Ok(id) => id,
                    Err(refusal) => return refusal,
                };
                // An unknown id answers an empty list rather than a refusal, for the reason `join`
                // gives: a connection closes between a handler reading its id and asking about it, and
                // an empty list is the honest answer to "what is this connection in" for a connection
                // that is not there.
                Return::ok(serde_json::json!({
                    "channels": self.connections.channels_of(id),
                }))
            }
            "websocket.connections" => {
                // A count, never a list. A list of who is connected would be a list of other clients'
                // identities, and this namespace exists to deliver frames rather than to describe
                // people; an application that needs identities keeps them itself, in its own storage.
                match params.string("channel") {
                    Ok(Some(channel)) => {
                        // The count across every site, because the channel name is what the caller named.
                        let count: usize = self
                            .connections
                            .sites_with_channel(&channel)
                            .iter()
                            .map(|site| self.connections.in_channel(site, &channel).len())
                            .sum();
                        Return::ok(serde_json::json!({ "connections": count }))
                    }
                    Ok(None) => Return::ok(
                        serde_json::json!({ "connections": self.connections.total() }),
                    ),
                    Err(err) => Return::refused(format!(
                        "websocket.connections was called with {err}"
                    )),
                }
            }
            "websocket.channels" => {
                let sites = match params.string("site") {
                    Ok(Some(site)) => vec![site],
                    Ok(None) => self.connections.sites(),
                    Err(err) => {
                        return Return::refused(format!(
                            "websocket.channels was called with {err}"
                        ))
                    }
                };
                let mut names = std::collections::BTreeSet::new();
                for site in sites {
                    names.extend(self.connections.channels(&site));
                }
                Return::ok(serde_json::json!({
                    "channels": names.into_iter().collect::<Vec<_>>(),
                }))
            }
            other => Return::refused(format!(
                "no websocket method is {other:?}; the methods are send, publish, close, connections and \
                 channels"
            )),
        }
    }
}

/// The close codes an application may send, by number.
///
/// Restricted to the four that describe a *reason* rather than a protocol violation. `1002`, `1007` and
/// `1009` belong to the framing layer, and `1005` and `1006` are explicitly unsendable — so an
/// application that wants to refuse a message is given `1008`, which is what the specification defines it
/// for. Letting a caller send any number would make this server the one that emits a code it may not.
fn close_code_from(code: u64) -> Option<volucer_websocket::CloseCode> {
    use volucer_websocket::CloseCode;
    match code {
        1000 => Some(CloseCode::Normal),
        1001 => Some(CloseCode::GoingAway),
        1008 => Some(CloseCode::Policy),
        1011 => Some(CloseCode::Internal),
        _ => None,
    }
}

#[cfg(test)]
mod websocket_tests {
    use super::*;
    use std::sync::Arc;

    /// A registry with one connection already in a channel, which is the state every test starts from.
    fn registry() -> (
        Arc<volucer_websocket::ConnectionRegistry>,
        volucer_websocket::Channel,
        volucer_websocket::ConnectionId,
    ) {
        let registry = Arc::new(volucer_websocket::ConnectionRegistry::new(
            volucer_websocket::RegistryLimits::default(),
        ));
        let channel = registry.register("example.com").expect("under the cap");
        let id = channel.id();
        registry.join(id, "room");
        (registry, channel, id)
    }

    fn call(name: &str, params: serde_json::Value) -> Call {
        Call {
            name: name.to_string(),
            params,
            traceparent: None,
            token: None,
        }
    }

    #[test]
    fn a_send_reaches_the_named_connection_and_nothing_else() {
        let (registry, mut channel, id) = registry();
        let namespace = WebSocketNamespace::new(Arc::clone(&registry));

        let answer = namespace.serve(&call(
            "websocket.send",
            serde_json::json!({ "connection": id.get(), "data": "aGk=" }),
        ));
        assert!(answer.ok, "{answer:?}");
        assert_eq!(answer.result.unwrap()["delivered"], 1);
        assert_eq!(
            channel.try_recv(),
            Some(volucer_websocket::Outbound::Frame(
                volucer_websocket::Frame::Text(bytes::Bytes::from_static(b"hi"))
            ))
        );
    }

    #[test]
    fn a_send_to_a_connection_that_closed_is_refused_rather_than_silently_dropped() {
        // "It closed between the call and now" is an ordinary race, and the answer has to say so: a
        // caller that read it as `delivered: 0` would believe the frame was sent.
        let (registry, channel, id) = registry();
        let namespace = WebSocketNamespace::new(Arc::clone(&registry));
        drop(channel);
        let answer = namespace.serve(&call(
            "websocket.send",
            serde_json::json!({ "connection": id.get(), "data": "aGk=" }),
        ));
        let error = answer.error.clone().expect("a refusal says why");
        assert!(!answer.ok, "{error}");
        assert!(error.contains("not open"), "{error}");
    }

    #[test]
    fn a_publish_finds_its_site_from_the_channel_name() {
        // The point of the whole namespace: an application names a channel, never a site. A call that
        // had to name one would carry the deployment's configuration into application code.
        let (registry, mut channel, id) = registry();
        let namespace = WebSocketNamespace::new(Arc::clone(&registry));

        let answer = namespace.serve(&call(
            "websocket.publish",
            serde_json::json!({ "channel": "room", "data": "aGk=" }),
        ));
        assert!(answer.ok, "{answer:?}");
        assert_eq!(answer.result.unwrap()["delivered"], 1);
        assert!(matches!(
            channel.try_recv(),
            Some(volucer_websocket::Outbound::Frame(_))
        ));
        // And the sender can be excluded, which is what a chat handler needs per message.
        let answer = namespace.serve(&call(
            "websocket.publish",
            serde_json::json!({ "channel": "room", "data": "aGk=", "except": id.get() }),
        ));
        assert_eq!(answer.result.unwrap()["delivered"], 0);
    }

    #[test]
    fn a_publish_to_a_channel_nobody_is_in_is_an_answer_and_not_an_error() {
        // A chat room nobody has joined is the normal state, and an application may decide not to
        // persist a message because of this answer. An error would make it retry.
        let (registry, _channel, _id) = registry();
        let namespace = WebSocketNamespace::new(Arc::clone(&registry));
        let answer = namespace.serve(&call(
            "websocket.publish",
            serde_json::json!({ "channel": "nobody", "data": "aGk=" }),
        ));
        assert!(answer.ok, "{answer:?}");
        assert_eq!(answer.result.unwrap()["delivered"], 0);
    }

    #[test]
    fn a_channel_name_shared_by_two_sites_is_refused_rather_than_published_to_one() {
        // Picking a site would silently drop the other site's listeners, and an application would have
        // no way to notice. The refusal names both.
        let registry = Arc::new(volucer_websocket::ConnectionRegistry::new(
            volucer_websocket::RegistryLimits::default(),
        ));
        // The handles are held, not dropped: dropping a `Channel` deregisters the connection, which is
        // the behaviour that keeps a listener task from leaving a stale entry behind.
        let _held: Vec<volucer_websocket::Channel> = ["a.example", "b.example"]
            .into_iter()
            .map(|site| {
                let channel = registry.register(site).unwrap();
                registry.join(channel.id(), "room");
                channel
            })
            .collect();
        let namespace = WebSocketNamespace::new(Arc::clone(&registry));
        let answer = namespace.serve(&call(
            "websocket.publish",
            serde_json::json!({ "channel": "room", "data": "aGk=" }),
        ));
        assert!(!answer.ok, "{answer:?}");
        let error = answer.error.unwrap();
        assert!(error.contains("a.example"), "{error}");
        assert!(error.contains("b.example"), "{error}");
    }

    #[test]
    fn a_full_queue_is_reported_as_closed_connections_rather_than_as_success() {
        // The back-pressure policy, from the caller's side: these connections did *not* receive the
        // frame and are being closed, and an application that cannot see the count believes its
        // broadcast reached everybody.
        let registry = Arc::new(volucer_websocket::ConnectionRegistry::new(
            volucer_websocket::RegistryLimits {
                outbound_queue: 1,
                ..volucer_websocket::RegistryLimits::default()
            },
        ));
        let channel = registry.register("example.com").unwrap();
        let id = channel.id();
        registry.join(id, "room");
        let namespace = WebSocketNamespace::new(Arc::clone(&registry));

        let first = namespace.serve(&call(
            "websocket.publish",
            serde_json::json!({ "channel": "room", "data": "aGk=" }),
        ));
        assert_eq!(first.result.expect("an answer")["delivered"], 1);
        let second = namespace.serve(&call(
            "websocket.publish",
            serde_json::json!({ "channel": "room", "data": "aGk=" }),
        ));
        assert!(second.ok, "{second:?}");
        let result = second.result.expect("an answer");
        assert_eq!(result["delivered"], 0);
        assert_eq!(result["closed"], serde_json::json!([id.get()]));
    }

    #[test]
    fn an_application_may_send_only_the_close_codes_that_describe_a_reason() {
        // `1005` and `1006` are unsendable by ?7.4.1, and `1002`/`1007`/`1009` belong to the framing
        // layer. An application refusing a message uses `1008`, which is what it is defined for.
        let (registry, mut channel, id) = registry();
        let namespace = WebSocketNamespace::new(Arc::clone(&registry));
        for code in [1000u64, 1001, 1008, 1011] {
            let answer = namespace.serve(&call(
                "websocket.close",
                serde_json::json!({ "connection": id.get(), "code": code }),
            ));
            assert!(answer.ok, "{code}: {answer:?}");
        }
        // Every close was queued, so the writer sees them in order.
        let queued: Vec<volucer_websocket::CloseCode> = std::iter::from_fn(|| channel.try_recv())
            .filter_map(|item| match item {
                volucer_websocket::Outbound::Close(code) => Some(code),
                _ => None,
            })
            .collect();
        assert_eq!(
            queued,
            vec![
                volucer_websocket::CloseCode::Normal,
                volucer_websocket::CloseCode::GoingAway,
                volucer_websocket::CloseCode::Policy,
                volucer_websocket::CloseCode::Internal,
            ]
        );

        for code in [1005u64, 1006, 1002, 1007, 1009, 4000] {
            let answer = namespace.serve(&call(
                "websocket.close",
                serde_json::json!({ "connection": id.get(), "code": code }),
            ));
            assert!(!answer.ok, "{code} should be refused");
            assert!(
                answer
                    .error
                    .unwrap()
                    .contains("not one an application may send"),
                "{code}"
            );
        }
    }

    #[test]
    fn a_payload_over_the_frame_bound_is_refused_by_the_server_rather_than_truncated() {
        // A sender told "delivered" for a frame the writer will refuse is a sender that never learns
        // its message was lost.
        let registry = Arc::new(volucer_websocket::ConnectionRegistry::new(
            volucer_websocket::RegistryLimits {
                max_frame_bytes: 4,
                ..volucer_websocket::RegistryLimits::default()
            },
        ));
        let channel = registry.register("example.com").unwrap();
        let id = channel.id();
        registry.join(id, "room");
        let namespace = WebSocketNamespace::new(Arc::clone(&registry));

        let answer = namespace.serve(&call(
            "websocket.send",
            serde_json::json!({ "connection": id.get(), "data": "aGVsbG8=" }),
        ));
        let error = answer.error.clone().expect("a refusal says why");
        assert!(error.contains("max_frame_bytes"), "{error}");
    }

    #[test]
    fn a_missing_parameter_names_the_method_that_needs_it() {
        let (registry, _channel, id) = registry();
        // `id` is used below: a request that names a connection but no payload is a different mistake.
        let namespace = WebSocketNamespace::new(Arc::clone(&registry));
        for (method, params, expected) in [
            (
                "websocket.send",
                serde_json::json!({ "data": "aGk=" }),
                "websocket.send needs a \"connection\"",
            ),
            (
                "websocket.send",
                serde_json::json!({ "connection": id.get() }),
                "websocket.send needs a \"data\"",
            ),
            (
                "websocket.publish",
                serde_json::json!({ "data": "aGk=" }),
                "parameter \"channel\" is required and was not given",
            ),
        ] {
            let answer = namespace.serve(&call(method, params));
            assert!(!answer.ok, "{method}: {answer:?}");
            let error = answer.error.unwrap();
            assert!(error.contains(expected), "{method}: {error}");
        }
    }

    #[test]
    fn a_count_is_answered_and_a_list_is_deliberately_not() {
        // `websocket.connections` answers a number. A list would be a list of other clients'
        // identities, which this namespace exists to avoid producing.
        let (registry, _channel, id) = registry();
        let namespace = WebSocketNamespace::new(Arc::clone(&registry));
        let answer = namespace.serve(&call("websocket.connections", serde_json::Value::Null));
        assert_eq!(
            answer.result.expect("an answer"),
            serde_json::json!({ "connections": 1 })
        );
        let answer = namespace.serve(&call(
            "websocket.connections",
            serde_json::json!({ "channel": "room" }),
        ));
        assert_eq!(
            answer.result.unwrap(),
            serde_json::json!({ "connections": 1 })
        );
        let answer = namespace.serve(&call(
            "websocket.connections",
            serde_json::json!({ "channel": "nobody" }),
        ));
        assert_eq!(
            answer.result.expect("an answer"),
            serde_json::json!({ "connections": 0 })
        );
        // The id is still live; the count never leaked it.
        assert_eq!(registry.in_channel("example.com", "room"), vec![id]);
    }

    #[test]
    fn the_channels_list_is_sorted_and_can_be_narrowed_to_one_site() {
        let registry = Arc::new(volucer_websocket::ConnectionRegistry::new(
            volucer_websocket::RegistryLimits::default(),
        ));
        let _held: Vec<volucer_websocket::Channel> = [
            ("a.example", "zeta"),
            ("a.example", "alpha"),
            ("b.example", "beta"),
        ]
        .into_iter()
        .map(|(site, channel)| {
            let handle = registry.register(site).unwrap();
            registry.join(handle.id(), channel);
            handle
        })
        .collect();
        let namespace = WebSocketNamespace::new(Arc::clone(&registry));
        let answer = namespace.serve(&call("websocket.channels", serde_json::Value::Null));
        assert_eq!(
            answer.result.expect("an answer")["channels"],
            serde_json::json!(["alpha", "beta", "zeta"])
        );
        let answer = namespace.serve(&call(
            "websocket.channels",
            serde_json::json!({ "site": "a.example" }),
        ));
        assert_eq!(
            answer.result.expect("an answer")["channels"],
            serde_json::json!(["alpha", "zeta"])
        );
    }

    #[test]
    fn an_unknown_method_names_the_five_that_exist() {
        let (registry, _channel, _id) = registry();
        let namespace = WebSocketNamespace::new(Arc::clone(&registry));
        let answer = namespace.serve(&call("websocket.broadcast", serde_json::Value::Null));
        assert!(!answer.ok);
        let error = answer.error.unwrap();
        for method in ["send", "publish", "close", "connections", "channels"] {
            assert!(error.contains(method), "{method} missing from: {error}");
        }
    }

    #[test]
    fn the_namespace_routes_under_its_own_name_through_a_registry() {
        // The routing is on the text before the *first* dot, which is the bug `workers.restart` once
        // had: a namespace registered as `websocket` cannot be reached as `websockets.send`.
        let (registry, mut channel, _id) = registry();
        let methods = MethodRegistry::new().with(WebSocketNamespace::new(Arc::clone(&registry)));
        let answer = methods.serve(&call(
            "websocket.publish",
            serde_json::json!({ "channel": "room", "data": "aGk=" }),
        ));
        assert!(answer.ok, "{answer:?}");
        assert!(channel.try_recv().is_some());
        let answer = methods.serve(&call(
            "websockets.publish",
            serde_json::json!({ "channel": "room", "data": "aGk=" }),
        ));
        assert!(!answer.ok, "a plural namespace must not route");
    }
}

#[cfg(test)]
mod worker_reset_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A `PoolLookup` that records what it was asked, so a test can assert that a call *arrived*
    /// rather than only that it was answered.
    struct Recording {
        restarts: AtomicUsize,
        last_index: AtomicUsize,
        sweeps: AtomicUsize,
    }

    impl Recording {
        fn new() -> Self {
            Recording {
                restarts: AtomicUsize::new(0),
                last_index: AtomicUsize::new(usize::MAX),
                sweeps: AtomicUsize::new(0),
            }
        }
    }

    impl PoolLookup for Recording {
        fn workers(&self) -> Vec<WorkerStatus> {
            Vec::new()
        }

        fn restart(&self, index: usize) -> std::result::Result<(), ResetRefusal> {
            self.restarts.fetch_add(1, Ordering::Relaxed);
            self.last_index.store(index, Ordering::Relaxed);
            Ok(())
        }

        fn respawn_idle(&self) -> Vec<crate::respawn::RespawnReport> {
            self.sweeps.fetch_add(1, Ordering::Relaxed);
            vec![crate::respawn::RespawnReport {
                backend: "app".to_string(),
                replaced: vec![0, 1],
                ..crate::respawn::RespawnReport::default()
            }]
        }
    }

    fn reset_call(name: &str, index: u64) -> Call {
        Call {
            name: name.to_string(),
            params: serde_json::json!({ "index": index }),
            traceparent: None,
            token: None,
        }
    }

    /// **The bug this test exists for**: the namespace is registered as `"workers"` and
    /// `MethodRegistry::serve` routes on the text before the first dot, so a method named
    /// `"worker.reset"` resolved to a `"worker"` namespace that no registry contains and was refused
    /// by the *lookup*, never reaching the arm that serves it. The method was unreachable from a call
    /// for its whole life, and no test noticed because nothing asserted that a reset *arrived*.
    ///
    /// Asserted through a registry rather than on the namespace directly, because that is the layer
    /// the name has to agree with. A test that called `WorkersNamespace::serve` with the plural name
    /// would pass against the broken registration too.
    #[test]
    fn a_reset_reaches_the_pool_through_the_registry() {
        let pools = Arc::new(Recording::new());
        let registry = MethodRegistry::new().with(WorkersNamespace::new(
            Arc::clone(&pools) as Arc<dyn PoolLookup>
        ));

        let answer = registry.serve(&reset_call("workers.reset", 7));
        assert!(answer.ok, "the reset was served: {answer:?}");
        assert_eq!(
            pools.restarts.load(Ordering::Relaxed),
            1,
            "the call reached the pool rather than being refused by the registry"
        );
        assert_eq!(
            pools.last_index.load(Ordering::Relaxed),
            7,
            "and with the index the caller named"
        );
    }

    /// The refusal the old name produced, pinned so it cannot come back silently. The message is the
    /// registry's — "no worker namespace is configured" — which is exactly what made the defect look
    /// like a deployment mistake rather than a typo.
    #[test]
    fn the_singular_name_is_refused_by_the_registry_and_not_by_the_namespace() {
        let pools = Arc::new(Recording::new());
        let registry = MethodRegistry::new().with(WorkersNamespace::new(
            Arc::clone(&pools) as Arc<dyn PoolLookup>
        ));

        let answer = registry.serve(&reset_call("worker.reset", 0));
        assert!(!answer.ok, "the old name is not a method: {answer:?}");
        assert_eq!(
            pools.restarts.load(Ordering::Relaxed),
            0,
            "and it never reaches the pool"
        );
        assert!(
            answer
                .error
                .as_deref()
                .is_some_and(|e| e.contains("no worker namespace")),
            "refused by the lookup, naming the namespace: {answer:?}"
        );
    }

    /// `workers.list` and `workers.reset` are two methods of one namespace, so both have to route —
    /// the list was the only one that ever did.
    #[test]
    fn both_methods_of_the_namespace_route() {
        let pools = Arc::new(Recording::new());
        let registry = MethodRegistry::new().with(WorkersNamespace::new(
            Arc::clone(&pools) as Arc<dyn PoolLookup>
        ));

        assert!(registry.serve(&reset_call("workers.list", 0)).ok);
        assert!(registry.serve(&reset_call("workers.reset", 0)).ok);
        assert_eq!(pools.restarts.load(Ordering::Relaxed), 1);
    }

    /// **`workers.restart` reaches the pool as a sweep, not as a reset.**
    ///
    /// The three methods of the namespace are one grant surface, so a call plane that learned the
    /// rolling form has to route it to the sweep — otherwise a worker asking to deploy its siblings
    /// would kill one worker and report success. Asserted through a registry, for the same reason the
    /// reset test is: the routing is on the text before the first dot, and only the registry sees it.
    #[test]
    fn a_sweep_reaches_the_pool_through_the_registry_and_is_not_a_reset() {
        let pools = Arc::new(Recording::new());
        let registry = MethodRegistry::new().with(WorkersNamespace::new(
            Arc::clone(&pools) as Arc<dyn PoolLookup>
        ));

        let answer = registry.serve(&reset_call("workers.restart", 0));
        assert!(answer.ok, "the sweep was served: {answer:?}");
        assert_eq!(
            pools.sweeps.load(Ordering::Relaxed),
            1,
            "the call reached the sweep rather than a refusal"
        );
        assert_eq!(
            pools.restarts.load(Ordering::Relaxed),
            0,
            "and it did not recycle a single worker instead: a sweep is not a reset"
        );
        // The answer is the report, because "two of eight replaced" is what tells an operator to
        // sweep again — a bare `ok` would be the answer that hides a partial roll.
        let result = answer
            .result
            .clone()
            .expect("a sweep answers with its report");
        assert_eq!(result["complete"], true, "{answer:?}");
        assert_eq!(result["backends"][0]["backend"], "app", "{answer:?}");
    }
}
