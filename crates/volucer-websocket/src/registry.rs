//! Who is connected, which channel each connection is in, and how a frame reaches them.
//!
//! # This is the one thing the front-end and the dispatcher both hold
//!
//! A WebSocket route is answered by the listener, which owns the socket; a `websocket.publish` call
//! arrives through a worker's channel or through `[rpc]`, which is the dispatcher's side. Neither can
//! see the other, so the registry is shared: `Arc<ConnectionRegistry>` is created with the front-end
//! and handed to the call namespace. That is the entire mechanism by which an application — or a
//! cron script with no worker slot at all — reaches a socket it has never seen.
//!
//! # Why the outbound queue is bounded, and what the bound costs
//!
//! `websocket.publish` must not be able to fail because one client stopped reading. If delivery were
//! a blocking write, one slow client would hold the lock or the task that fans out to ten thousand
//! others; if the queue were unbounded, one slow client would grow the process until it was killed.
//! So each connection has a bounded queue and a full queue **closes that connection** with `1011`
//! and returns the count to the publisher — the slow client loses its connection, nobody else
//! notices, and the publisher learns how many could not keep up.
//!
//! The bound is deliberately small. A WebSocket is a *live* channel: a client that cannot read a
//! few hundred frames is not going to be served by a larger buffer, it is going to be served by
//! being told to reconnect and re-synchronise.
//!
//! # Lock discipline
//!
//! `std::sync::Mutex`, held across no `await`. Every operation here is a map lookup and a
//! `try_send`, which is why a synchronous lock is the right one: an async lock would add a task
//! suspension point between "this connection exists" and "its queue accepted the frame", and a
//! disconnect in that window would be a frame delivered to a closed connection or a publish that
//! reported failure for a connection that had just gone.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use tokio::sync::mpsc;

use crate::error::CloseCode;
use crate::frame::Frame;

/// One live connection's identity.
///
/// A newtype rather than a bare `u64` because it appears in three places that must not be confused:
/// the `connection` parameter of a worker `REQUEST`, the key of this registry, and the id in a log
/// line. A `u64` that could be a request id is a `u64` that will eventually be one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConnectionId(u64);

impl ConnectionId {
    /// The number, for the wire and for a log line.
    ///
    /// The protocol carries it as a JSON number, so the value is public; the type exists so a caller
    /// cannot *construct* one by accident.
    pub fn get(self) -> u64 {
        self.0
    }

    /// Read one back from the wire.
    ///
    /// An id that is not live is refused by the registry rather than by this function, because "was
    /// this ever a connection?" is a question only the registry can answer — and answering it here
    /// would make a stale id indistinguishable from a forged one in a log.
    pub fn from_wire(value: u64) -> Self {
        Self(value)
    }

    /// A connection id for a test, outside any registry.
    #[cfg(test)]
    fn for_test(value: u64) -> Self {
        Self(value)
    }
}

impl std::fmt::Display for ConnectionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The bounds a site's registry enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegistryLimits {
    /// The most connections one site may hold at once.
    ///
    /// Counted per site rather than per process because the cap exists to bound file descriptors and
    /// memory, and a deployment with two sites has two budgets — a shared counter would let one
    /// site's traffic refuse another's.
    pub max_connections: usize,
    /// How many frames may be waiting for one connection before it is closed.
    pub outbound_queue: usize,
    /// The largest frame this deployment will send.
    ///
    /// Held here rather than only on [`crate::frame::Limits`] because the *call plane* has to check it:
    /// `websocket.send` is given base64 and could otherwise ask a connection to send a frame its own
    /// writer will refuse, which arrives as a silent failure rather than as an error to the sender.
    /// One number for both, so a route's `max_frame_bytes` cannot mean two things.
    pub max_frame_bytes: usize,
    /// The largest assembled message this deployment will accept.
    pub max_message_bytes: usize,
}

impl Default for RegistryLimits {
    fn default() -> Self {
        // 512 connections is `max_connections`'s existing default in the listener, so a route that
        // says nothing behaves like a listener that says nothing. 32 queued frames is the plan's
        // figure: enough for a burst of chat messages, far short of a memory problem.
        Self {
            max_connections: 512,
            outbound_queue: 32,
            max_frame_bytes: 1024 * 1024,
            max_message_bytes: 4 * 1024 * 1024,
        }
    }
}

impl RegistryLimits {
    /// The framing bounds these limits imply, so the registry and the reader cannot disagree.
    pub fn frame_limits(&self) -> crate::frame::Limits {
        crate::frame::Limits {
            max_frame_bytes: self.max_frame_bytes,
            max_message_bytes: self.max_message_bytes,
        }
    }
}

/// What a connection's writer task is asked to do.
///
/// Frames and the close request travel the same queue so that a close cannot overtake the frames
/// before it: a client that receives the close and then a message would have no way to attribute the
/// message, and an application that published just before closing meant both to arrive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outbound {
    /// Send this frame.
    Frame(Frame),
    /// Send a close frame and end.
    Close(CloseCode),
}

/// One registered connection.
#[derive(Debug)]
struct Connection {
    /// Which site owns it, so a cap and a fan-out are both per site.
    site: String,
    /// The channels it is in. A `BTreeSet` so a fan-out's order is deterministic, which makes a test
    /// that asserts the order frames arrive in meaningful rather than a coin flip.
    channels: BTreeSet<String>,
    /// Where a frame goes.
    queue: mpsc::Sender<Outbound>,
    /// How many frames could not be delivered to this connection.
    ///
    /// Counted per connection rather than per site so the number is attributable: "site A dropped
    /// 40 frames for one client" is diagnosable and "site A dropped 40 frames" is not.
    overflowed: u64,
}

/// Every live WebSocket, by site.
///
/// Cheap to clone behind an `Arc` and cheap to query: the hot operation is `publish`, which takes the
/// lock once, copies the `Sender`s that match a channel, and releases it before any `try_send`. That
/// ordering matters — a `try_send` under the lock would let one connection's queue-full path extend
/// the time every other publisher waits.
#[derive(Debug)]
pub struct ConnectionRegistry {
    limits: RegistryLimits,
    next_id: AtomicU64,
    /// `Mutex<HashMap>` rather than a sharded map: the workload is one lock per message and a map of
    /// thousands, not millions. A sharded structure here would be a second data structure to keep
    /// consistent for a contention problem this design does not have.
    connections: Mutex<HashMap<ConnectionId, Connection>>,
    /// Per-site live counts, kept beside the map rather than recomputed, because the cap check
    /// happens on every handshake and a scan of every connection would make the check O(n).
    counts: Mutex<BTreeMap<String, usize>>,
}

/// A registration's handle.
///
/// Holding it is what keeps the connection in the registry: the `Drop` removes the entry, so a
/// listener task that returns for any reason — an error, a shutdown, a cancelled token — cannot
/// leave a stale connection that a publish would then queue into for ever. The counts are decremented
/// in the same `Drop`, so the two can never disagree.
#[derive(Debug)]
pub struct Channel {
    registry: Arc<ConnectionRegistry>,
    id: ConnectionId,
    site: String,
    queue: mpsc::Receiver<Outbound>,
}

impl Channel {
    /// The connection's id.
    pub fn id(&self) -> ConnectionId {
        self.id
    }

    /// The site that owns it.
    pub fn site(&self) -> &str {
        &self.site
    }

    /// Take the next outbound frame, waiting until there is one.
    ///
    /// `None` means the registry has dropped its `Sender` — either the connection was deregistered,
    /// or the registry itself is gone. Either way there is nothing more to write.
    pub async fn recv(&mut self) -> Option<Outbound> {
        self.queue.recv().await
    }

    /// Take the next outbound frame if one is already waiting.
    ///
    /// An empty queue and a closed one are both `None`: the caller's next action is the same either
    /// way, and distinguishing them would be a distinction with no decision behind it.
    pub fn try_recv(&mut self) -> Option<Outbound> {
        self.queue.try_recv().ok()
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.registry.deregister(self.id, &self.site);
    }
}

/// Why a publish could not deliver a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishOutcome {
    /// Every matching connection's queue accepted the frame.
    Delivered { connections: usize },
    /// Every matching connection's queue accepted it, and these were closed instead.
    ///
    /// A distinct variant rather than `Delivered` with a count, because the two answers lead a caller
    /// to different actions: a full queue is a client to be told to reconnect, and an application
    /// that cannot see it will believe its broadcast reached everybody.
    Overflowed {
        connections: usize,
        closed: Vec<ConnectionId>,
    },
    /// No connection was in the channel. Not an error: a channel with no listeners is the normal
    /// state of a chat room nobody has joined.
    NoConnections,
    /// No such connection, for a directed send.
    UnknownConnection(ConnectionId),
}

impl ConnectionRegistry {
    /// A registry with the given bounds.
    pub fn new(limits: RegistryLimits) -> Self {
        Self::new_with_base(limits, 1)
    }

    /// A registry whose connection ids start at `first`.
    ///
    /// Under `embedded_prefork` each worker owns its own registry, and the sidecar's `websocket`
    /// namespace addresses connections by id across all of them. Giving each worker a base
    /// (`worker_index << 32`) keeps every id globally unique and lets the fan-out route a directed
    /// send to the worker that owns it: `id >> 32` is the worker index.
    pub fn new_with_base(limits: RegistryLimits, first: u64) -> Self {
        Self {
            limits,
            next_id: AtomicU64::new(first),
            connections: Mutex::new(HashMap::new()),
            counts: Mutex::new(BTreeMap::new()),
        }
    }

    /// The bounds this registry enforces.
    pub fn limits(&self) -> RegistryLimits {
        self.limits
    }

    /// How many connections a site holds.
    pub fn count(&self, site: &str) -> usize {
        self.counts
            .lock()
            .expect("the counts lock is never poisoned: no code panics while holding it")
            .get(site)
            .copied()
            .unwrap_or(0)
    }

    /// How many connections this registry holds, across every site.
    pub fn total(&self) -> usize {
        self.connections
            .lock()
            .expect("the connections lock is never poisoned: no code panics while holding it")
            .len()
    }

    /// The connections currently in a channel, in id order.
    pub fn in_channel(&self, site: &str, channel: &str) -> Vec<ConnectionId> {
        let connections = self
            .connections
            .lock()
            .expect("the connections lock is never poisoned: no code panics while holding it");
        let mut ids: Vec<ConnectionId> = connections
            .iter()
            .filter(|(_, connection)| {
                connection.site == site && connection.channels.contains(channel)
            })
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// The site a connection belongs to, or `None` if the id is not open.
    pub fn site_of(&self, id: ConnectionId) -> Option<String> {
        self.connections
            .lock()
            .expect("the connections lock is never poisoned: no code panics while holding it")
            .get(&id)
            .map(|connection| connection.site.clone())
    }

    /// The channels a connection is in.
    ///
    /// Answers an empty list for an unknown id rather than an error, so that "it was just closed"
    /// and "it was never here" produce the same harmless answer — a caller that needs to tell them
    /// apart is a caller that should not be publishing on a guess.
    pub fn channels_of(&self, id: ConnectionId) -> Vec<String> {
        self.connections
            .lock()
            .expect("the connections lock is never poisoned: no code panics while holding it")
            .get(&id)
            .map(|connection| connection.channels.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Register a connection, or refuse it because the site is at its cap.
    ///
    /// The cap is checked and the count incremented under one lock, so two handshakes arriving in the
    /// same instant cannot both see `count == max - 1`. That is the whole reason the counts live in a
    /// lock rather than in an atomic per site: a read-then-write across two atomics is the classic
    /// admission race, and a connection cap that admits an extra connection is a cap that is off by
    /// however many handshakes arrive together.
    pub fn register(self: &Arc<Self>, site: &str) -> Result<Channel, CloseCode> {
        let mut counts = self
            .counts
            .lock()
            .expect("the counts lock is never poisoned: no code panics while holding it");
        let count = counts.get(site).copied().unwrap_or(0);
        if count >= self.limits.max_connections {
            return Err(CloseCode::Internal);
        }
        counts.insert(site.to_string(), count + 1);
        drop(counts);

        let (queue, receiver) = mpsc::channel(self.limits.outbound_queue);
        let id = ConnectionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.connections
            .lock()
            .expect("the connections lock is never poisoned: no code panics while holding it")
            .insert(
                id,
                Connection {
                    site: site.to_string(),
                    channels: BTreeSet::new(),
                    queue,
                    overflowed: 0,
                },
            );
        Ok(Channel {
            registry: Arc::clone(self),
            id,
            site: site.to_string(),
            queue: receiver,
        })
    }

    /// Remove a connection. Called from [`Channel`]'s `Drop`, so a listener cannot forget to.
    fn deregister(&self, id: ConnectionId, site: &str) {
        self.connections
            .lock()
            .expect("the connections lock is never poisoned: no code panics while holding it")
            .remove(&id);
        let mut counts = self
            .counts
            .lock()
            .expect("the counts lock is never poisoned: no code panics while holding it");
        if let Some(count) = counts.get_mut(site) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                // Removed rather than left at zero, so that a site that has been quiet for a week
                // does not keep an entry in a map that is read on every handshake.
                counts.remove(site);
            }
        }
    }

    /// Put a connection into a channel. Joining a channel it is already in is a no-op.
    ///
    /// Returns whether the membership changed, so a caller can log a real join rather than one
    /// per idempotent repeat.
    pub fn join(&self, id: ConnectionId, channel: &str) -> bool {
        self.connections
            .lock()
            .expect("the connections lock is never poisoned: no code panics while holding it")
            .get_mut(&id)
            .map(|connection| connection.channels.insert(channel.to_string()))
            .unwrap_or(false)
    }

    /// Take a connection out of a channel. Returns whether it was in it.
    pub fn leave(&self, id: ConnectionId, channel: &str) -> bool {
        self.connections
            .lock()
            .expect("the connections lock is never poisoned: no code panics while holding it")
            .get_mut(&id)
            .map(|connection| connection.channels.remove(channel))
            .unwrap_or(false)
    }

    /// Send a frame to one connection.
    ///
    /// The queue-full case is [`PublishOutcome::Overflowed`] with this one id, which is the same
    /// answer a fan-out gives: the caller's next action is to have the connection closed, and it does
    /// not matter whether it was one of a thousand or the only one.
    pub fn send(&self, id: ConnectionId, frame: Frame) -> PublishOutcome {
        {
            let mut connections = self
                .connections
                .lock()
                .expect("the connections lock is never poisoned: no code panics while holding it");
            match connections.get_mut(&id) {
                Some(connection) => {
                    if connection.queue.try_send(Outbound::Frame(frame)).is_ok() {
                        return PublishOutcome::Delivered { connections: 1 };
                    }
                    // Full or closed: either way this connection cannot be written to, and the entry
                    // is only still here because its task has not yet observed the close.
                    connection.overflowed += 1;
                }
                None => return PublishOutcome::UnknownConnection(id),
            }
        }
        PublishOutcome::Overflowed {
            connections: 0,
            closed: vec![id],
        }
    }

    /// Send a frame to every connection in a channel, optionally skipping one.
    ///
    /// `except` is how a chat handler broadcasts to a room without echoing the sender's own message
    /// back to the sender, which every chat implementation needs and which would otherwise be a
    /// filter in application code per message.
    pub fn publish(
        &self,
        site: &str,
        channel: &str,
        frame: Frame,
        except: Option<ConnectionId>,
    ) -> PublishOutcome {
        // The `Sender`s are cloned under the lock and the sends happen after it is released. The
        // difference is not cosmetic: a `try_send` on a full queue is where a slow client is
        // discovered, and doing that discovery while holding a lock every other publisher needs
        // turns one slow client into a stall.
        let targets: Vec<(ConnectionId, mpsc::Sender<Outbound>)> = {
            let connections = self
                .connections
                .lock()
                .expect("the connections lock is never poisoned: no code panics while holding it");
            connections
                .iter()
                .filter(|(id, connection)| {
                    connection.site == site
                        && connection.channels.contains(channel)
                        && Some(**id) != except
                })
                .map(|(id, connection)| (*id, connection.queue.clone()))
                .collect()
        };

        if targets.is_empty() {
            return PublishOutcome::NoConnections;
        }

        let mut delivered = 0usize;
        let mut closed = Vec::new();
        for (id, sender) in targets {
            match sender.try_send(Outbound::Frame(frame.clone())) {
                Ok(()) => delivered += 1,
                Err(_) => {
                    if let Some(connection) = self
                        .connections
                        .lock()
                        .expect("the connections lock is never poisoned: no code panics while holding it")
                        .get_mut(&id)
                    {
                        connection.overflowed += 1;
                    }
                    closed.push(id);
                }
            }
        }

        if closed.is_empty() {
            PublishOutcome::Delivered {
                connections: delivered,
            }
        } else {
            PublishOutcome::Overflowed {
                connections: delivered,
                closed,
            }
        }
    }

    /// Ask a connection to close.
    ///
    /// The queue is used rather than removing the entry, so that a close frame is *sent* before the
    /// socket ends. Removing the entry first would drop the sender, which the writer task reads as
    /// "end silently" — and a client told nothing reconnects immediately, which turns a deliberate
    /// shutdown into a reconnect storm.
    pub fn close(&self, id: ConnectionId, code: CloseCode) -> bool {
        self.connections
            .lock()
            .expect("the connections lock is never poisoned: no code panics while holding it")
            .get(&id)
            .map(|connection| connection.queue.try_send(Outbound::Close(code)).is_ok())
            .unwrap_or(false)
    }

    /// Ask every connection of a site to close, for a graceful shutdown.
    ///
    /// Returns how many were asked. `1001` rather than `1000`: the server is going away and the client
    /// should reconnect, and telling it "normal closure" makes a well-behaved client treat a deploy
    /// as an ending.
    pub fn close_site(&self, site: &str) -> usize {
        let targets: Vec<mpsc::Sender<Outbound>> = {
            let connections = self
                .connections
                .lock()
                .expect("the connections lock is never poisoned: no code panics while holding it");
            connections
                .values()
                .filter(|connection| connection.site == site)
                .map(|connection| connection.queue.clone())
                .collect()
        };
        let count = targets.len();
        for sender in targets {
            let _ = sender.try_send(Outbound::Close(CloseCode::GoingAway));
        }
        count
    }

    /// Every channel a site has at least one connection in, in name order.
    pub fn channels(&self, site: &str) -> Vec<String> {
        let connections = self
            .connections
            .lock()
            .expect("the connections lock is never poisoned: no code panics while holding it");
        let mut names: BTreeSet<&str> = BTreeSet::new();
        for connection in connections.values() {
            if connection.site == site {
                names.extend(connection.channels.iter().map(String::as_str));
            }
        }
        names.into_iter().map(str::to_string).collect()
    }

    /// Every site that has at least one connection, in name order.
    pub fn sites(&self) -> Vec<String> {
        self.counts
            .lock()
            .expect("the counts lock is never poisoned: no code panics while holding it")
            .keys()
            .cloned()
            .collect()
    }

    /// Every site that has at least one connection in a channel, in name order.
    ///
    /// The alternative to asking this is a `publish` that requires the caller to name the site, and a
    /// channel name is already the thing an application reasons about — so requiring a site as well
    /// would make every call carry a piece of the deployment's configuration. A caller with two sites
    /// sharing a channel name gets an ambiguity it is told about instead.
    pub fn sites_with_channel(&self, channel: &str) -> Vec<String> {
        let connections = self
            .connections
            .lock()
            .expect("the connections lock is never poisoned: no code panics while holding it");
        let mut sites: BTreeSet<&str> = BTreeSet::new();
        for connection in connections.values() {
            if connection.channels.contains(channel) {
                sites.insert(&connection.site);
            }
        }
        sites.into_iter().map(str::to_string).collect()
    }

    /// How many frames this connection's queue could not take.
    pub fn overflowed(&self, id: ConnectionId) -> u64 {
        self.connections
            .lock()
            .expect("the connections lock is never poisoned: no code panics while holding it")
            .get(&id)
            .map(|connection| connection.overflowed)
            .unwrap_or(0)
    }
}

/// A message's bytes, shared by every connection that receives it.
///
/// `Bytes` rather than `Vec<u8>` in a `Frame` would be the better type for exactly this reason, and
/// the frame type keeps `Vec<u8>` because the reader fills it. The `Clone` here is what makes a
/// fan-out to N connections N reference-count bumps rather than N copies, which for a 64 KiB frame
/// and a thousand members is the difference between 64 KiB and 64 MiB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedFrame {
    /// The bytes of the message.
    pub payload: Bytes,
    /// Whether the message is text or binary.
    pub binary: bool,
}

impl SharedFrame {
    /// A text message.
    pub fn text(payload: impl Into<Bytes>) -> Self {
        Self {
            payload: payload.into(),
            binary: false,
        }
    }

    /// A binary message.
    pub fn binary(payload: impl Into<Bytes>) -> Self {
        Self {
            payload: payload.into(),
            binary: true,
        }
    }

    /// The frame to send.
    ///
    /// The `Bytes` is **cloned, not copied**: a fan-out to a thousand members shares one buffer, and
    /// the writer reads it as a slice. That is the whole reason [`crate::frame::Frame`] carries
    /// `Bytes` rather than `Vec<u8>`.
    pub fn frame(&self) -> Frame {
        if self.binary {
            Frame::Binary(self.payload.clone())
        } else {
            Frame::Text(self.payload.clone())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> Arc<ConnectionRegistry> {
        Arc::new(ConnectionRegistry::new(RegistryLimits {
            max_connections: 3,
            outbound_queue: 2,
            ..RegistryLimits::default()
        }))
    }

    #[test]
    fn a_site_that_reached_its_cap_admits_no_more_and_a_dropped_channel_frees_a_place() {
        // The cap has to be exact: a connection cap that admits one extra per simultaneous pair of
        // handshakes is a cap that is off by however many arrive together, which is exactly the
        // moment it matters.
        let registry = registry();
        let first = registry.register("example.com").expect("under the cap");
        let second = registry.register("example.com").expect("under the cap");
        let third = registry.register("example.com").expect("under the cap");
        assert_eq!(registry.count("example.com"), 3);
        assert!(registry.register("example.com").is_err(), "the cap is 3");
        assert!(
            registry.register("other.example").is_ok(),
            "a second site has its own budget"
        );

        drop(second);
        assert_eq!(registry.count("example.com"), 2);
        assert!(
            registry.register("example.com").is_ok(),
            "a place was freed"
        );
        drop((first, third));
    }

    #[test]
    fn dropping_a_channel_removes_it_from_the_registry_and_the_counts() {
        // The two structures must never disagree, which is why `Drop` is the only place either is
        // changed. A listener task that returned early would otherwise leave a connection a publish
        // could queue into for ever.
        let registry = registry();
        let channel = registry.register("example.com").unwrap();
        let id = channel.id();
        assert_eq!(registry.total(), 1);
        assert_eq!(registry.count("example.com"), 1);
        drop(channel);
        assert_eq!(registry.total(), 0);
        assert_eq!(registry.count("example.com"), 0);
        assert_eq!(
            registry.publish(
                "example.com",
                "room",
                Frame::Text(bytes::Bytes::from_static(b"x")),
                None
            ),
            PublishOutcome::NoConnections
        );
        assert_eq!(
            registry.send(id, Frame::Text(bytes::Bytes::from_static(b"x"))),
            PublishOutcome::UnknownConnection(id)
        );
    }

    #[test]
    fn a_publish_reaches_only_the_members_of_the_channel_and_on_that_site() {
        // Three ways for a fan-out to be wrong, all asserted together: the wrong channel, the wrong
        // site, and the sender itself.
        let registry = registry();
        let alice = registry.register("a.example").unwrap();
        let bob = registry.register("a.example").unwrap();
        let carol = registry.register("b.example").unwrap();
        registry.join(alice.id(), "room");
        registry.join(bob.id(), "room");
        registry.join(carol.id(), "room");
        registry.join(bob.id(), "other");

        assert_eq!(
            registry.publish(
                "a.example",
                "room",
                Frame::Text(bytes::Bytes::from_static(b"hi")),
                None
            ),
            PublishOutcome::Delivered { connections: 2 }
        );
        assert_eq!(registry.in_channel("a.example", "room"), {
            let mut expected = vec![alice.id(), bob.id()];
            expected.sort_unstable();
            expected
        });
        assert_eq!(
            registry.in_channel("a.example", "room"),
            vec![alice.id(), bob.id()]
        );

        // `except` is the chat handler's own message not being echoed to itself.
        assert_eq!(
            registry.publish(
                "a.example",
                "room",
                Frame::Text(bytes::Bytes::from_static(b"hi")),
                Some(alice.id())
            ),
            PublishOutcome::Delivered { connections: 1 }
        );
    }

    #[test]
    fn joining_twice_is_one_membership_and_leaving_says_whether_it_was_in() {
        let registry = registry();
        let channel = registry.register("a.example").unwrap();
        assert!(registry.join(channel.id(), "room"));
        assert!(!registry.join(channel.id(), "room"), "already a member");
        assert_eq!(registry.channels_of(channel.id()), ["room"]);
        assert!(registry.leave(channel.id(), "room"));
        assert!(!registry.leave(channel.id(), "room"));
        assert!(registry.channels_of(channel.id()).is_empty());
    }

    #[test]
    fn a_full_queue_closes_that_connection_and_says_which() {
        // The bound is the back-pressure policy: a client that cannot read two frames is a client
        // that will be told to reconnect, and the publisher learns which one.
        let registry = registry();
        let slow = registry.register("a.example").unwrap();
        let fast = registry.register("a.example").unwrap();
        registry.join(slow.id(), "room");
        registry.join(fast.id(), "room");

        // Drain the fast one's queue so only the slow one is full.
        let outcome = registry.publish(
            "a.example",
            "room",
            Frame::Text(bytes::Bytes::from_static(b"1")),
            None,
        );
        assert_eq!(outcome, PublishOutcome::Delivered { connections: 2 });
        let outcome = registry.publish(
            "a.example",
            "room",
            Frame::Text(bytes::Bytes::from_static(b"2")),
            None,
        );
        assert_eq!(outcome, PublishOutcome::Delivered { connections: 2 });
        // The third overflows *both*, because neither has been drained: the bound is per queue, and
        // this test deliberately uses no writer task.
        let outcome = registry.publish(
            "a.example",
            "room",
            Frame::Text(bytes::Bytes::from_static(b"3")),
            None,
        );
        match outcome {
            PublishOutcome::Overflowed {
                connections,
                closed,
            } => {
                assert_eq!(connections, 0, "both queues were full");
                assert_eq!(closed.len(), 2);
                assert!(closed.contains(&slow.id()) && closed.contains(&fast.id()));
            }
            other => panic!("expected an overflow, got {other:?}"),
        }
        assert_eq!(registry.overflowed(slow.id()), 1);
    }

    #[test]
    fn a_drained_queue_accepts_the_next_frame() {
        // The complement of the overflow test: the bound is a queue depth, not a lifetime message
        // budget. A connection whose writer is keeping up must keep receiving.
        let registry = registry();
        let mut channel = registry.register("a.example").unwrap();
        registry.join(channel.id(), "room");
        for expected in 0..10 {
            assert_eq!(
                registry.publish(
                    "a.example",
                    "room",
                    Frame::Text(bytes::Bytes::from_static(b"x")),
                    None
                ),
                PublishOutcome::Delivered { connections: 1 }
            );
            match channel.try_recv() {
                Some(Outbound::Frame(Frame::Text(payload))) => {
                    assert_eq!(&payload[..], b"x", "frame {expected}");
                }
                other => panic!("expected a text frame, got {other:?}"),
            }
        }
        assert_eq!(registry.overflowed(channel.id()), 0);
    }

    #[test]
    fn a_close_is_queued_rather_than_dropped_so_the_frame_reaches_the_client() {
        // The difference between a deploy and a reconnect storm: a client that receives `1001`
        // reconnects deliberately, and one whose socket simply ends reconnects immediately.
        let registry = registry();
        let mut channel = registry.register("a.example").unwrap();
        assert!(registry.close(channel.id(), CloseCode::GoingAway));
        assert_eq!(
            channel.try_recv(),
            Some(Outbound::Close(CloseCode::GoingAway))
        );
        // A close for an id that is gone is a no-op rather than an error: the registry is the last
        // place that knows, and a caller cannot act on the difference.
        assert!(!registry.close(ConnectionId::for_test(999), CloseCode::GoingAway));
    }

    #[test]
    fn a_site_wide_close_reaches_that_site_only() {
        let registry = registry();
        let mut one = registry.register("a.example").unwrap();
        let mut two = registry.register("a.example").unwrap();
        let mut other = registry.register("b.example").unwrap();
        assert_eq!(registry.close_site("a.example"), 2);
        assert_eq!(one.try_recv(), Some(Outbound::Close(CloseCode::GoingAway)));
        assert_eq!(two.try_recv(), Some(Outbound::Close(CloseCode::GoingAway)));
        assert_eq!(other.try_recv(), None, "the other site is untouched");
    }

    #[test]
    fn channels_lists_only_names_that_have_a_member_and_in_order() {
        let registry = registry();
        let one = registry.register("a.example").unwrap();
        let two = registry.register("a.example").unwrap();
        registry.join(one.id(), "zeta");
        registry.join(two.id(), "alpha");
        registry.join(two.id(), "zeta");
        assert_eq!(registry.channels("a.example"), ["alpha", "zeta"]);
        assert!(registry.channels("b.example").is_empty());
        registry.leave(one.id(), "zeta");
        registry.leave(two.id(), "zeta");
        assert_eq!(registry.channels("a.example"), ["alpha"]);
    }

    #[test]
    fn an_unknown_id_answers_emptily_rather_than_lying_about_membership() {
        let registry = registry();
        let unknown = ConnectionId::for_test(42);
        assert!(registry.channels_of(unknown).is_empty());
        assert!(!registry.join(unknown, "room"));
        assert!(!registry.leave(unknown, "room"));
        assert_eq!(registry.overflowed(unknown), 0);
        assert!(registry.in_channel("a.example", "room").is_empty());
    }

    #[test]
    fn a_shared_frame_clones_the_handle_not_the_payload() {
        // The reason `SharedFrame` exists: a broadcast to a thousand members must not be a thousand
        // copies of the message before it is even queued.
        let frame = SharedFrame::text(vec![0x41u8; 64 * 1024]);
        let clone = frame.clone();
        assert_eq!(
            frame.payload.as_ptr(),
            clone.payload.as_ptr(),
            "same buffer"
        );
        assert!(!clone.binary);
        assert_eq!(
            clone.frame(),
            Frame::Text(bytes::Bytes::from(vec![0x41; 64 * 1024]))
        );
        assert!(SharedFrame::binary(vec![1, 2, 3]).binary);
    }

    #[test]
    fn a_connection_id_displayed_is_the_number_the_protocol_carries() {
        assert_eq!(ConnectionId::from_wire(7).to_string(), "7");
        assert_eq!(ConnectionId::from_wire(7).get(), 7);
    }

    #[test]
    fn a_channel_can_be_located_by_name_so_a_call_does_not_have_to_name_a_site() {
        // A channel name is what an application reasons about; a site is a piece of the deployment's
        // configuration. So `websocket.publish` names a channel and this answer says where it is —
        // and when two sites share a channel name, it says that too, instead of picking one.
        let registry = registry();
        let on_a = registry.register("a.example").unwrap();
        let on_b = registry.register("b.example").unwrap();
        registry.join(on_a.id(), "room");
        registry.join(on_b.id(), "room");
        assert_eq!(
            registry.sites_with_channel("room"),
            ["a.example", "b.example"]
        );
        assert!(registry.sites_with_channel("nobody").is_empty());
    }
}
