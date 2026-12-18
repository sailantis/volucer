//! The method registry: routing calls to namespaces, narrowed by grants.

use std::collections::BTreeMap;
use std::sync::Arc;

use volucer_worker::{Call, Return};

use super::Namespace;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calls::test_support::call;
    use crate::calls::ConfigNamespace;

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
}
