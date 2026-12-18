use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[cfg(unix)]
use volucer_fcgi::AsyncClient;
use volucer_fcgi::{Client, Endpoint};

use super::address::{slot_address_of, SlotAddress};

/// One `php-cgi` listening socket, the process tree behind it, and its connections.
///
/// **A slot is an address with a concurrency, not a process.** With `children = 0` the two are
/// the same thing and this is what it always was — one process, one connection, the slot
/// mutex serialising requests. With `children = n` the master has forked `n` children that
/// share the listening socket, so it can answer `n` requests at once and needs `n`
/// connections to do it. Everything the pool decides — recycle, restart, kill, count — stays
/// per slot, which is what keeps `children` a number the pool declared and can therefore
/// enforce rather than a number hidden inside a process.
#[derive(Debug)]
pub(super) struct Slot {
    /// The master process. With children it serves nothing itself: it forks, reaps and
    /// replaces, and the children accept.
    pub(super) child: Child,
    /// The slot's position, derived from the address it was given.
    ///
    /// **From the address rather than from a parameter**, because `spawn_slot` already receives the
    /// address and the index is part of it (`{prefix}.{index}.sock`, `\\.\pipe\{name}.{index}`). A
    /// second parameter would be a second source of truth for a number the path already spells.
    pub(super) index: u32,
    /// Loopback TCP or a unix socket, depending on the configuration.
    pub(super) endpoint: Endpoint,
    /// Requests this slot has served, for `max_requests` recycling.
    ///
    /// **An `AtomicU64` rather than a `u64`**, because a *relayed* response is still being served
    /// after it has been handed to the front-end: the reader thread counts it, and it can only do so
    /// through a shared handle. A plain counter would make `max_requests` a suggestion for a
    /// deployment that streams.
    ///
    /// **Slot-wide, not per child.** `php-cgi` gives no way to see a child's count from
    /// outside, and the replacement unit is the group — which is the only thing `killpg` can
    /// express. So this counter measures what the pool can act on.
    pub(super) served: Arc<AtomicU64>,
    /// Live connections, up to the slot's concurrency.
    ///
    /// The slot's warm connections, in whichever mode the requests that left them put them.
    ///
    /// **One list, one connection per child, and a mode — not one list per mode.** `php-cgi` serves
    /// one *connection* at a time per child (`FCGI_MPXS_CONNS` is 0), so a slot that kept a warm
    /// connection in each mode would hold two sockets against one child and the second request would
    /// wait for the first child to finish — measured as an 8-second stall, with `connect` succeeding
    /// and the write never being read. A slot therefore owns at most `concurrency` connections, and
    /// each is tagged with the runtime mode it is currently in.
    pub(super) clients: Vec<WarmClient>,
    /// Set when this slot has served `max_requests` and must be replaced before it serves again.
    ///
    /// **A flag rather than a replacement, because the request that crosses the limit can be a
    /// *streamed* one.** Its last byte arrives on a reader thread or a pump task — neither of which
    /// may stop and respawn a process tree while it is unwinding a response — so the reader records
    /// the fact and [`CgiPool::next_slot_index`] acts on it, before the slot is handed out again.
    pub(super) recycle_due: bool,
    /// Set while this slot has no listener that can be trusted to accept.
    ///
    /// **The gap this closes is the whole reason it exists.** [`CgiPool::replace_locked`] stops the
    /// old process before it starts the replacement, because one address can only be bound once —
    /// so between the `kill` and the successor's first `accept` a request admitted to this slot is
    /// answered `502`, and on a slow application boot that window is bounded only by
    /// [`STARTUP_TIMEOUT`]. Marking the slot for exactly that window keeps the request path from
    /// being the thing that discovers it.
    ///
    /// Not an `AtomicBool` and not outside the slot's lock: every writer holds the lock (both
    /// `replace_locked` callers, and `restart`), and both readers — [`CgiPool::next_slot_index`] and
    /// the idleness probe in [`CgiPool::respawn_idle`] — do too, so the flag cannot be read torn.
    pub(super) replacing: bool,
    /// Which generation of this slot's address the process is bound to.
    ///
    /// `0` for the slot the pool started with, then `1`, `2`, … for each graceful replacement. The
    /// address is derived from it, so a successor never has to wait for the predecessor to release a
    /// port: it binds `…g1` while the predecessor still owns `…g0`.
    pub(super) generation: u64,
    /// The process and address a graceful replacement is draining, if one is.
    ///
    /// **Held by the slot rather than by a single field on the pool**, because it is per slot: two
    /// slots at different points in a roll each have their own predecessor, and the `overlap_slots`
    /// bound is a count over these. The retired process is killed and reaped when the slot's in-flight
    /// count reaches zero, or after [`CgiPool::drain_timeout`] — see [`RetiredGeneration`].
    pub(super) retiring: Vec<RetiredGeneration>,
}

/// A generation of a slot that no new request may be sent to, and the process still serving the ones
/// already admitted.
#[derive(Debug)]
pub(super) struct RetiredGeneration {
    /// The predecessor's master, killed by group when the drain completes.
    pub(super) child: Child,
    /// Its address, unlinked on the same occasion.
    pub(super) endpoint: Endpoint,
    /// When the drain deadline expires, whatever the permit count says.
    pub(super) deadline: std::time::Instant,
}

/// A connection a slot is holding warm, and how it is currently driven.
///
/// `O_NONBLOCK` and the cleared `SO_RCVTIMEO` are properties of the *file description*, not of the
/// handle, so a socket's mode is a property of the connection and cannot be inferred from anything
/// else. Tagging it is what lets a slot reuse one child's connection from either request path
/// without ever holding two, which is the difference between a pool that works on `php-cgi` and one
/// that stalls.
#[derive(Debug)]
pub(super) enum WarmClient {
    Blocking(Client),
    #[cfg(unix)]
    Awaited(AsyncClient),
}

impl WarmClient {
    /// Whether the connection can serve another request, in whatever mode it is in.
    pub(super) fn is_reusable(&self) -> bool {
        match self {
            WarmClient::Blocking(client) => client.is_reusable(),
            #[cfg(unix)]
            WarmClient::Awaited(client) => client.is_reusable(),
        }
    }

    /// Which client drives it. See [`Mode`].
    pub(super) fn mode(&self) -> Mode {
        match self {
            WarmClient::Blocking(_) => Mode::Blocking,
            #[cfg(unix)]
            WarmClient::Awaited(_) => Mode::Awaited,
        }
    }
}

impl Slot {
    pub(super) fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// The address this slot is bound to, reconstructed so a replacement can bind
    /// the same one.
    ///
    /// Derived from `endpoint` rather than stored separately, so a slot cannot
    /// hold two disagreeing notions of where it listens.
    pub(super) fn address(&self) -> SlotAddress {
        slot_address_of(&self.endpoint)
    }

    /// Take this slot's warm connection, if it is one this mode can drive.
    ///
    /// **The entry is *found*, not popped.** A slot can legitimately hold several connections in
    /// several modes: `children = n` is `n` children behind one address, `concurrency` is equally
    /// many permits, so a concurrent blocking request and an awaited one each leave a warm
    /// connection of their own. Popping the last entry would then drop a live connection whenever
    /// that entry happened to be the other mode — and forfeit the matching one that sat earlier in
    /// the list, which is the worst of both: a reconnect *and* a closed child.
    ///
    /// **A connection in the other mode is closed, not converted, and not kept.** A single
    /// `php-cgi -b` serves one *connection* and loops on it: it never accepts a second until the
    /// first closes, so an idle warm connection holds its child away from any new one. Measured three
    /// ways: one slot with one child hangs; the same slot with `children = 4` passes; `strace` shows
    /// the child serving the first connection and never accepting the second. So when there is no
    /// connection in `mode`, the ones in the other mode go before a new one is opened — which is also
    /// what keeps the slot at `concurrency` connections rather than one more.
    ///
    /// Closing costs a reconnect on the request that changes mode. That is the right trade — a
    /// deployment's traffic does not alternate paths per request (one front-end uses one), and a
    /// reconnect is a round trip where a second connection is a stall.
    pub(super) fn take_warm(&mut self, mode: Mode) -> Option<WarmClient> {
        self.clients.retain(WarmClient::is_reusable);
        match self.clients.iter().position(|warm| warm.mode() == mode) {
            Some(at) => Some(self.clients.swap_remove(at)),
            None => {
                // Nothing this mode can drive. Dropping them closes the sockets, which is what
                // hands the children back for the connection about to be opened.
                self.clients.clear();
                None
            }
        }
    }

    /// Put a streamed response's connection back and count the request that owned it.
    ///
    /// **Called from the reader thread or the pump task, after the last byte** — the one place that
    /// knows how the response ended and the only place that may count it. Both are the same two
    /// steps the buffered path takes inline, so a streamed response no longer costs a reconnect and
    /// is no longer invisible to `max_requests`.
    ///
    /// `served` is the counter handle the relay captured when the response started. If it is no
    /// longer this slot's, the slot was replaced while the body was being relayed and `warm` belongs
    /// to a process that is gone: it is dropped rather than handed to the replacement, and the
    /// request is not counted against a slot that did not serve it.
    ///
    /// **`recycle_due` rather than a replacement**, because this runs mid-unwind of a response:
    /// stopping a process tree here would block the thread that is still handing bytes to the
    /// front-end, and a pump task may not respawn anything at all. [`CgiPool::next_slot_index`]
    /// honours the flag before the slot is lent out again, which is the earliest moment a
    /// replacement is safe.
    pub(super) fn returned(
        &mut self,
        served: &Arc<AtomicU64>,
        max_requests: Option<u64>,
        warm: Option<WarmClient>,
    ) -> bool {
        if !Arc::ptr_eq(&self.served, served) {
            return false;
        }
        if let Some(warm) = warm {
            self.clients.push(warm);
        }
        let total = self.served.fetch_add(1, Ordering::Relaxed) + 1;
        if max_requests.is_some_and(|max| max > 0 && total >= max) {
            self.recycle_due = true;
        }
        true
    }
}

/// Which client drives a connection, and therefore which of the two can use it.
///
/// A connection's mode is a property of its *file description* — `O_NONBLOCK` and the cleared
/// `SO_RCVTIMEO` — so it cannot be inferred from anything else and has to be recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Blocking,
    #[cfg(unix)]
    Awaited,
}
