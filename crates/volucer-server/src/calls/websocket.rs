//! The `websocket` namespace: the call plane's way to reach a live socket.

use std::sync::Arc;

use volucer_websocket::ConnectionRegistry;

use volucer_worker::{Call, Return};

use super::Namespace;
use crate::params::Params;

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
    /// The live connections, shared with the front-end that created them — or a proxy that fans
    /// calls out to the processes that own them (under `embedded_prefork`).
    connections: Arc<dyn LiveConnections>,
    /// Sites this backend may reach, or `None` for every site (the operator-level `[rpc]` caller
    /// and tests). A backend granted `websocket` is confined to the sites whose WebSocket
    /// endpoint names that backend.
    sites: Option<Vec<String>>,
}

/// What the `websocket` namespace needs from a set of live connections.
///
/// A trait because under `embedded_prefork` the sockets live in the workers while the call plane
/// lives in the sidecar: the sidecar supplies a proxy that forwards each call to the owning
/// worker's registry instead of a local one.
pub trait LiveConnections: Send + Sync {
    fn limits(&self) -> volucer_websocket::RegistryLimits;
    fn total(&self) -> usize;
    fn count(&self, site: &str) -> usize;
    fn site_of(&self, id: volucer_websocket::ConnectionId) -> Option<String>;
    fn in_channel(&self, site: &str, channel: &str) -> Vec<volucer_websocket::ConnectionId>;
    fn channels_of(&self, id: volucer_websocket::ConnectionId) -> Vec<String>;
    fn send(
        &self,
        id: volucer_websocket::ConnectionId,
        frame: volucer_websocket::Frame,
    ) -> volucer_websocket::PublishOutcome;
    fn publish(
        &self,
        site: &str,
        channel: &str,
        frame: volucer_websocket::Frame,
        except: Option<volucer_websocket::ConnectionId>,
    ) -> volucer_websocket::PublishOutcome;
    fn close(
        &self,
        id: volucer_websocket::ConnectionId,
        code: volucer_websocket::CloseCode,
    ) -> bool;
    fn join(&self, id: volucer_websocket::ConnectionId, channel: &str) -> bool;
    fn leave(&self, id: volucer_websocket::ConnectionId, channel: &str) -> bool;
    fn channels(&self, site: &str) -> Vec<String>;
    fn sites(&self) -> Vec<String>;
    fn sites_with_channel(&self, channel: &str) -> Vec<String>;
}

impl LiveConnections for volucer_websocket::ConnectionRegistry {
    fn limits(&self) -> volucer_websocket::RegistryLimits {
        ConnectionRegistry::limits(self)
    }
    fn total(&self) -> usize {
        ConnectionRegistry::total(self)
    }
    fn count(&self, site: &str) -> usize {
        ConnectionRegistry::count(self, site)
    }
    fn site_of(&self, id: volucer_websocket::ConnectionId) -> Option<String> {
        ConnectionRegistry::site_of(self, id)
    }
    fn in_channel(&self, site: &str, channel: &str) -> Vec<volucer_websocket::ConnectionId> {
        ConnectionRegistry::in_channel(self, site, channel)
    }
    fn channels_of(&self, id: volucer_websocket::ConnectionId) -> Vec<String> {
        ConnectionRegistry::channels_of(self, id)
    }
    fn send(
        &self,
        id: volucer_websocket::ConnectionId,
        frame: volucer_websocket::Frame,
    ) -> volucer_websocket::PublishOutcome {
        ConnectionRegistry::send(self, id, frame)
    }
    fn publish(
        &self,
        site: &str,
        channel: &str,
        frame: volucer_websocket::Frame,
        except: Option<volucer_websocket::ConnectionId>,
    ) -> volucer_websocket::PublishOutcome {
        ConnectionRegistry::publish(self, site, channel, frame, except)
    }
    fn close(
        &self,
        id: volucer_websocket::ConnectionId,
        code: volucer_websocket::CloseCode,
    ) -> bool {
        ConnectionRegistry::close(self, id, code)
    }
    fn join(&self, id: volucer_websocket::ConnectionId, channel: &str) -> bool {
        ConnectionRegistry::join(self, id, channel)
    }
    fn leave(&self, id: volucer_websocket::ConnectionId, channel: &str) -> bool {
        ConnectionRegistry::leave(self, id, channel)
    }
    fn channels(&self, site: &str) -> Vec<String> {
        ConnectionRegistry::channels(self, site)
    }
    fn sites(&self) -> Vec<String> {
        ConnectionRegistry::sites(self)
    }
    fn sites_with_channel(&self, channel: &str) -> Vec<String> {
        ConnectionRegistry::sites_with_channel(self, channel)
    }
}

impl WebSocketNamespace {
    /// A namespace over a deployment's connections, reaching every site.
    pub fn new(connections: Arc<dyn LiveConnections>) -> Self {
        WebSocketNamespace {
            connections,
            sites: None,
        }
    }

    /// A namespace confined to `sites`: a worker backend may only reach connections belonging to
    /// the sites whose WebSocket endpoint names it.
    pub fn for_sites(connections: Arc<dyn LiveConnections>, sites: Vec<String>) -> Self {
        WebSocketNamespace {
            connections,
            sites: Some(sites),
        }
    }

    fn allows_site(&self, site: &str) -> bool {
        self.sites
            .as_ref()
            .is_none_or(|sites| sites.iter().any(|allowed| allowed == site))
    }

    /// Refuse a connection id outside this backend's sites, before the registry is touched.
    fn reachable(&self, id: volucer_websocket::ConnectionId) -> Option<Return> {
        let Some(sites) = &self.sites else {
            return None;
        };
        match self.connections.site_of(id) {
            Some(site) if sites.iter().any(|allowed| allowed == &site) => None,
            _ => Some(Return::refused(format!(
                "connection {id} is not reachable from this backend"
            ))),
        }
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
                if let Some(refusal) = self.reachable(id) {
                    return refusal;
                }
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
                let sites: Vec<String> = self
                    .connections
                    .sites_with_channel(&channel)
                    .into_iter()
                    .filter(|site| self.allows_site(site))
                    .collect();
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
                if let Some(refusal) = self.reachable(id) {
                    return refusal;
                }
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
                if let Some(refusal) = self.reachable(id) {
                    return refusal;
                }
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
                if let Some(refusal) = self.reachable(id) {
                    return refusal;
                }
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
                if let Some(refusal) = self.reachable(id) {
                    return refusal;
                }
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
                            .filter(|site| self.allows_site(site))
                            .map(|site| self.connections.in_channel(site, &channel).len())
                            .sum();
                        Return::ok(serde_json::json!({ "connections": count }))
                    }
                    Ok(None) => {
                        let count = match &self.sites {
                            Some(sites) => sites
                                .iter()
                                .map(|site| self.connections.count(site))
                                .sum(),
                            None => self.connections.total(),
                        };
                        Return::ok(serde_json::json!({ "connections": count }))
                    }
                    Err(err) => Return::refused(format!(
                        "websocket.connections was called with {err}"
                    )),
                }
            }
            "websocket.channels" => {
                let sites = match params.string("site") {
                    Ok(Some(site)) => {
                        if !self.allows_site(&site) {
                            return Return::refused(format!(
                                "site {site:?} is not reachable from this backend"
                            ));
                        }
                        vec![site]
                    }
                    Ok(None) => self
                        .connections
                        .sites()
                        .into_iter()
                        .filter(|site| self.allows_site(site))
                        .collect(),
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
mod tests {
    use super::*;
    use crate::calls::MethodRegistry;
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
        let namespace = WebSocketNamespace::new(Arc::clone(&registry) as Arc<dyn LiveConnections>);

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
        let namespace = WebSocketNamespace::new(Arc::clone(&registry) as Arc<dyn LiveConnections>);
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
        let namespace = WebSocketNamespace::new(Arc::clone(&registry) as Arc<dyn LiveConnections>);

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
        let namespace = WebSocketNamespace::new(Arc::clone(&registry) as Arc<dyn LiveConnections>);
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
        let namespace = WebSocketNamespace::new(Arc::clone(&registry) as Arc<dyn LiveConnections>);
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
        let namespace = WebSocketNamespace::new(Arc::clone(&registry) as Arc<dyn LiveConnections>);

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
        let namespace = WebSocketNamespace::new(Arc::clone(&registry) as Arc<dyn LiveConnections>);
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
        let namespace = WebSocketNamespace::new(Arc::clone(&registry) as Arc<dyn LiveConnections>);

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
        let namespace = WebSocketNamespace::new(Arc::clone(&registry) as Arc<dyn LiveConnections>);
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
        let namespace = WebSocketNamespace::new(Arc::clone(&registry) as Arc<dyn LiveConnections>);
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
        let namespace = WebSocketNamespace::new(Arc::clone(&registry) as Arc<dyn LiveConnections>);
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
        let namespace = WebSocketNamespace::new(Arc::clone(&registry) as Arc<dyn LiveConnections>);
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
        let methods = MethodRegistry::new().with(WebSocketNamespace::new(
            Arc::clone(&registry) as Arc<dyn LiveConnections>
        ));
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
    #[test]
    fn a_backend_scoped_namespace_cannot_reach_another_sites_connections() {
        let registry = Arc::new(volucer_websocket::ConnectionRegistry::new(
            volucer_websocket::RegistryLimits::default(),
        ));
        let _alpha = registry.register("alpha").expect("under the cap");
        let beta = registry.register("beta").expect("under the cap");
        let beta_id = beta.id();
        registry.join(beta_id, "room");

        let namespace = WebSocketNamespace::for_sites(
            Arc::clone(&registry) as Arc<dyn LiveConnections>,
            vec!["alpha".to_string()],
        );

        let answer = namespace.serve(&call(
            "websocket.send",
            serde_json::json!({ "connection": beta_id.get(), "data": "aGk=" }),
        ));
        assert!(
            !answer.ok,
            "a connection on another site must be refused: {answer:?}"
        );

        let answer = namespace.serve(&call(
            "websocket.publish",
            serde_json::json!({ "channel": "room", "data": "aGk=" }),
        ));
        assert!(answer.ok, "{answer:?}");
        assert_eq!(answer.result.unwrap()["delivered"], 0);

        let answer = namespace.serve(&call("websocket.connections", serde_json::json!({})));
        assert!(answer.ok, "{answer:?}");
        assert_eq!(
            answer.result.unwrap()["connections"],
            1,
            "only alpha's connection"
        );

        let answer = namespace.serve(&call(
            "websocket.channels",
            serde_json::json!({ "site": "beta" }),
        ));
        assert!(
            !answer.ok,
            "another site's channels must be refused: {answer:?}"
        );
    }
}
