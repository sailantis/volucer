use std::sync::Arc;

use crate::backend::Backend;

use super::Dispatcher;
impl Dispatcher {
    /// The live WebSocket connections, when this deployment has a WebSocket route.
    ///
    /// Read by the front-end that has to answer a handshake and by the one that has to close a site's
    /// connections on shutdown. One handle rather than two, so a connection a listener accepted is a
    /// connection a `websocket.publish` can reach ? which is the entire reason the registry exists.
    pub fn connections(&self) -> Option<&Arc<volucer_websocket::ConnectionRegistry>> {
        self.connections.as_ref()
    }

    /// Ask a backend's pool to serve one WebSocket event, and turn its answer into a frame.
    ///
    /// # Why this is here rather than in the listener
    ///
    /// The listener owns the socket; what to *do* about a message is a question about the backend's
    /// pool. Keeping it here means the frame loop never learns what a worker protocol is, and the
    /// pool never learns what a socket is ? which is the same division that keeps the CGI path and
    /// the WebSocket path from sharing a request type.
    ///
    /// # Why there is no retry
    ///
    /// A message cannot be replayed. The pool's ordinary retry rule is "a request that was never
    /// sent may be sent again", and a WebSocket message has no such state: the client sent it once,
    /// and a handler that ran and failed has already seen it. So a failure is reported, and the
    /// connection stays open ? the *client* decides whether to resend.
    ///
    /// The answer's body becomes the reply frame, and `X-Volucer-Frame` says whether it is text or
    /// binary. An empty body is `Ok(None)`: legal, and it means "nothing to send".
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_websocket(
        &self,
        backend: &str,
        site: &str,
        connection: u64,
        kind: volucer_worker::message::WsKind,
        binary: bool,
        uri: &str,
        headers: &[(String, String)],
        protocol: Option<&str>,
        remote_user: Option<&str>,
        client_cert: Option<&volucer_worker::message::ClientCert>,
        payload: Option<bytes::Bytes>,
    ) -> std::result::Result<Option<volucer_websocket::Frame>, String> {
        let Some(Backend::Worker { pool, .. }) = self.backends.get(backend) else {
            return Err(format!(
                "backend {backend:?} owns no worker pool, so it cannot be asked to serve a \
                 WebSocket connection"
            ));
        };
        crate::worker_pool::websocket::dispatch(
            pool,
            site,
            connection,
            kind,
            binary,
            uri,
            headers,
            protocol,
            remote_user,
            client_cert,
            payload,
        )
        .await
    }
}
