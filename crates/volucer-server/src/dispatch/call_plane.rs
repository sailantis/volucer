use std::collections::BTreeMap;
use std::sync::Arc;

use volucer_fcgi::Request;

use crate::calls::MethodRegistry;
use crate::rpc::RpcGrants;

use super::Dispatcher;

/// The call-plane endpoint and token one request carries, borrowed from the dispatcher.
pub struct RpcParams<'a> {
    pub endpoint: &'a str,
    pub token: &'a str,
}
impl Dispatcher {
    /// The call plane, when this deployment has one.
    ///
    /// `None` means either no `[rpc]` table or nothing granted — both of which mean an application is
    /// handed no address, so there is nothing for a request path to inject.
    pub fn rpc(&self) -> Option<&Arc<RpcGrants>> {
        self.rpc.as_ref()
    }

    /// The CGI parameters a request to `backend` must carry so that its application can reach the
    /// call plane.
    ///
    /// **Empty for a backend that granted nothing**, which is the whole of the security rule: the
    /// absence of the address is what stops an application from even trying, the same way the
    /// absence of a call handler on a worker channel stops it there. A backend that has no grant is
    /// not handed a token it has to be careful not to misuse.
    ///
    /// The address is the one the deployment wrote, which is where the listener binds — see the note
    /// on port `0` in `[rpc].listen`.
    pub fn rpc_params(&self, backend: &str) -> Vec<(&'static str, String)> {
        let Some(rpc) = &self.rpc else {
            return Vec::new();
        };
        let Some(token) = rpc.token_for(backend) else {
            return Vec::new();
        };
        vec![
            (
                volucer_core::config::RPC_ENDPOINT_PARAM,
                self.rpc_address.clone(),
            ),
            (volucer_core::config::RPC_TOKEN_PARAM, token.to_string()),
        ]
    }

    /// The call plane's address and token for `backend`, borrowed rather than cloned.
    ///
    /// `None` when this deployment has no call plane or `backend` was granted nothing — the
    /// same security rule as [`Self::rpc_params`], without the two `String`s per request.
    pub fn rpc_params_ref(&self, backend: &str) -> Option<RpcParams<'_>> {
        let rpc = self.rpc.as_ref()?;
        let token = rpc.token_for(backend)?;
        Some(RpcParams {
            endpoint: self.rpc_address.as_str(),
            token,
        })
    }

    /// Write the call plane's address and token into a request that is about to reach `backend`.
    ///
    /// **At the front-end, where the request is already `&mut`, rather than inside
    /// [`Self::dispatch_with_routes`]** — and the reason is mechanical rather than stylistic. Both
    /// front-ends own their `Request` by the time they dispatch, so this is two assignments; the
    /// dispatch path sees only `&Request`, so injecting there would mean cloning one, which for a
    /// `POST` is a copy of the whole body to add two parameters.
    ///
    /// One *rule*, two call sites, and the rule that must not be duplicated is [`Self::rpc_params`]:
    /// which backends have a grant, what their token is, and that a backend without one is handed
    /// nothing at all.
    pub fn inject_rpc_params(&self, backend: &str, request: &mut Request) {
        let Some(params) = self.rpc_params_ref(backend) else {
            return;
        };
        for (key, value) in [
            (volucer_core::config::RPC_ENDPOINT_PARAM, params.endpoint),
            (volucer_core::config::RPC_TOKEN_PARAM, params.token),
        ] {
            // Replace rather than append: two `VOLUCER_RPC` entries is a request whose address is
            // chosen by whichever one the application reads first, which is the rule
            // `HTTP_TRACEPARENT` already follows for the same reason.
            let key = key.as_bytes();
            match request.params.iter_mut().find(|(k, _)| k.as_slice() == key) {
                Some(pair) => pair.1 = value.as_bytes().to_vec(),
                None => request
                    .params
                    .push((key.to_vec(), value.as_bytes().to_vec())),
            }
        }
    }

    /// The method registries this deployment built, by backend name.
    ///
    /// **The same `Arc`s the worker channels hold**, so a call over `[rpc]` reaches the store its
    /// sibling worker reaches rather than a second handle to the same thing — and so a `KvNamespace`
    /// that accumulates anything (a refusal counter, a connection) accumulates it once.
    ///
    /// The map is the deployment's *first generation*, exactly as [`Self::grpc_grants`] is: a reload
    /// rebuilds the dispatcher, and a listener built from a dispatcher therefore starts with what the
    /// process was configured with. Only backends that granted at least one namespace appear.
    pub fn registries(&self) -> &BTreeMap<String, Arc<MethodRegistry>> {
        &self.registries
    }

    /// The gRPC grants this dispatcher was built with, as its first generation.
    ///
    /// The answer a listener must *start* with. A reload replaces the front-end's own copy — see
    /// `volucer_watch::Reloaded::grpc_grants` — so this is read once at bind time and never again.
    pub fn grpc_grants(&self) -> Arc<volucer_watch::GrpcGrantsMap> {
        Arc::clone(&self.grpc_grants)
    }
}
