use volucer_core::config::RouteConfig;
use volucer_fcgi::{cgi, Request, Response};

use crate::backend::Backend;
use crate::error::Result;

use super::Dispatcher;
/// Look up a CGI parameter as a lossy UTF-8 string.
fn param(request: &Request, name: &str) -> Option<String> {
    request
        .params
        .iter()
        .find(|(key, _)| key.as_slice() == name.as_bytes())
        .map(|(_, value)| String::from_utf8_lossy(value).into_owned())
}

/// A path with its query and fragment removed.
///
/// One function for both front-ends, because two copies of this rule is how `/api?x=1` comes to
/// route differently depending on which protocol carried it. A `REQUEST_URI` from a CGI client
/// carries its query the same way a request line does, so there is genuinely one rule here and not
/// two that happen to agree.
fn strip_query(path: &str) -> &str {
    path.split(['?', '#']).next().unwrap_or(path)
}

impl Dispatcher {
    /// The routing table in use, so a front-end can resolve paths for logging.
    pub fn routing(&self) -> &cgi::Routing {
        &self.routing
    }

    /// The default backend's name.
    pub fn default_backend(&self) -> &str {
        &self.default
    }

    /// Names of every backend, for diagnostics.
    pub fn backend_names(&self) -> Vec<&str> {
        self.backends.values().map(Backend::name).collect()
    }

    /// Whether any backend was configured.
    ///
    /// False is the static-only deployment, where a request that names no file
    /// has nowhere to go. The front-ends answer 500 for one, and the CLI warns at
    /// startup, so an operator is not left reading a bare "internal error".
    pub fn has_backends(&self) -> bool {
        !self.backends.is_empty()
    }

    /// The backend that should serve this request.
    ///
    /// A route may override the default, and both front-ends reach the decision
    /// through `volucer_core::config::select_backend`, so a request gets the same
    /// answer whichever protocol carried it and whichever front-end asked. That
    /// sharing is the point: the two used to have their own copy of the precedence
    /// rule, and the HTTP one had grown `path_suffix` and the exact-host tiebreak
    /// while this one had not.
    pub fn backend_for(&self, request: &Request) -> &str {
        self.backend_for_routes(&self.routes, request)
    }

    /// [`Dispatcher::backend_for`], against a site's own route table.
    ///
    /// A site carries its own routes, so a request from nginx must be routed by the table
    /// of the site its `Host` names rather than by the server's. Passing the table in keeps
    /// one rule for both front-ends; what differs behind nginx is only that the document root
    /// is already settled, because nginx resolved `SCRIPT_FILENAME` before forwarding.
    pub fn backend_for_routes<'a>(
        &'a self,
        routes: &'a [RouteConfig],
        request: &Request,
    ) -> &'a str {
        self.backend_for_routes_or(routes, request, self.default.as_str())
    }

    /// [`Dispatcher::backend_for_routes`], with a caller-supplied fallback for a request that
    /// matches no route.
    ///
    /// A named site carries its own `default_backend`; passing it keeps the HTTP and FastCGI
    /// front-ends on the site's choice rather than on the server-wide default.
    pub fn backend_for_routes_or<'a>(
        &'a self,
        routes: &'a [RouteConfig],
        request: &Request,
        default: &'a str,
    ) -> &'a str {
        let host = param(request, "HTTP_HOST").or_else(|| param(request, "SERVER_NAME"));
        let path = param(request, "REQUEST_URI");
        let path = path.as_deref().map(strip_query).unwrap_or("/");

        volucer_core::config::select_backend(routes, host.as_deref(), path)
            // A route that matches nothing leaves the decision to `default`, the site's
            // `default_backend` (or the server-wide one when it states none).
            .unwrap_or(default)
    }

    /// The backend that should serve an HTTP request, asked without a CGI environment.
    ///
    /// The same route rule [`Self::backend_for`] uses, reached from the other front-end. It exists
    /// because the HTTP front-end has `Parts`, not a CGI environment, and building one just to ask
    /// this question would be a second, lossy representation of a request that already exists —
    /// the flattening this whole step is about avoiding.
    ///
    /// `host` is the `Host` header as sent. `path` is the request path *without* its query or
    /// fragment, and a caller that forgets is a routing difference between the two front-ends for
    /// `/api?x=1`, so the rule lives here rather than in each caller.
    pub fn backend_for_target(&self, host: Option<&str>, path: &str) -> &str {
        let path = strip_query(path);
        volucer_core::config::select_backend(&self.routes, host, path)
            .unwrap_or(self.default.as_str())
    }

    /// [`Self::backend_for_target`], against a site's own route table.
    pub fn backend_for_target_routes<'a>(
        &'a self,
        routes: &'a [RouteConfig],
        host: Option<&str>,
        path: &str,
    ) -> &'a str {
        let path = strip_query(path);
        volucer_core::config::select_backend(routes, host, path).unwrap_or(self.default.as_str())
    }

    /// Send a request to a backend chosen from a given route table.
    ///
    /// The routes are a parameter rather than a field because a site carries its own: a request
    /// from nginx must be routed by the table of the site its `Host` names. One rule, two callers
    /// — which is what keeps the two front-ends interchangeable.
    pub fn dispatch_with_routes(
        &self,
        routes: &[RouteConfig],
        request: Request,
    ) -> Result<Response> {
        let name = self.backend_for_routes(routes, &request);
        self.dispatch_to(name, request)
    }
}
