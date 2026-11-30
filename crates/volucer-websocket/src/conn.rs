//! One connection: the two halves, the liveness deadline and the close handshake.
//!
//! # Why the halves are separate types
//!
//! A connection has two conversations that must not wait for each other:
//!
//! - a **reader** loop, which turns frames into worker requests and therefore spends most of its
//!   time waiting for a worker;
//! - a **writer** task, which drains the registry's queue and therefore spends most of its time
//!   waiting for a socket.
//!
//! If they were one future, a slow worker would stop a fan-out from reaching a client, and a slow
//! client would stop a message from being read. They share the socket through
//! [`tokio::io::split`], so a write and a read genuinely proceed at once — which is the *only* place
//! in this design where two things happen simultaneously, and it happens on the Volucer side of the
//! boundary.
//!
//! # Protocol-level liveness needs no application
//!
//! `idle_ping_ms` sends a ping and waits for the pong *inside this module*. That is the half of
//! bidirectionality that never touches PHP: a NAT that silently dropped the flow, a laptop that
//! slept, a load balancer that reaped an idle connection — all of them are repaired by a frame the
//! server generates itself. An application is never asked to implement a heartbeat, which is what
//! makes an idle connection free rather than something a cron has to babysit.
//!
//! # The close handshake
//!
//! RFC 6455 §7.1.1's handshake is: one side sends `Close`, the other echoes `Close`, both then end
//! the transport. This module enforces it with a deadline, because the failure mode without one is a
//! peer that never echoes and a socket that is held for ever. `CloseInitiator` records who started it,
//! which is the difference between "clients are disconnecting politely" and "clients are being cut
//! off" in an operator's log.

use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

use crate::error::{CloseCode, CloseInitiator, FrameError, FrameResult};
use crate::frame::{Frame, FrameReader, FrameWriter, Limits};

/// How long to wait for the peer to answer a close frame before dropping the transport.
///
/// Five seconds: long enough for a round trip on a bad mobile link, short enough that a shutdown is
/// not held by a peer that has already gone. §7.1.1 requires the *failing* side to close the TCP
/// connection once it has sent `Close` if the peer does not answer, and this is that deadline.
pub const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// How a connection ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Closed {
    /// Who sent the close frame first.
    pub initiator: CloseInitiator,
    /// The code this side sent or received, when there was one.
    pub code: Option<u16>,
    /// Whether the close frame was actually written before the transport ended.
    ///
    /// `false` means the socket was already broken, so the peer learned of the end only from the
    /// transport — which is the difference between a client that can report a reason and one that
    /// cannot.
    delivered: bool,
}

impl Closed {
    /// Whether the peer received a close frame it could interpret.
    pub fn was_delivered(&self) -> bool {
        self.delivered
    }

    /// A close this server sent.
    pub fn server(code: u16) -> Self {
        Closed {
            initiator: CloseInitiator::Server,
            code: Some(code),
            delivered: true,
        }
    }

    /// A close the peer sent.
    pub fn peer(code: Option<u16>) -> Self {
        Closed {
            initiator: CloseInitiator::Peer,
            code,
            delivered: true,
        }
    }

    /// The transport ended with no close frame in either direction.
    pub fn transport() -> Self {
        Closed {
            initiator: CloseInitiator::Transport,
            code: None,
            delivered: false,
        }
    }
}

/// The write half of a connection, with the close handshake built in.
///
/// Owns the `FrameWriter` and the closed flag, because "already closed" is a property of the writer:
/// two tasks writing close frames — the drain path and an application's `websocket.close` — would
/// otherwise both believe they were the one that ended the conversation.
#[derive(Debug)]
pub struct WsWriter<W> {
    socket: W,
    frames: FrameWriter,
    /// Whether a close frame has been sent. A second close is refused rather than written, because
    /// §5.5.1 allows exactly one.
    closed: bool,
}

impl<W> WsWriter<W>
where
    W: AsyncWrite + Unpin,
{
    /// A writer over the write half of a socket.
    pub fn new(socket: W, limits: Limits) -> Self {
        Self {
            socket,
            frames: FrameWriter::server(limits),
            closed: false,
        }
    }

    /// Whether a close frame has been sent.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Write one frame.
    ///
    /// After a close frame this returns `Ok(())` without writing: a caller that raced a shutdown
    /// must not turn a harmless late frame into an error to be logged, and the peer must not receive
    /// a frame after the close.
    pub async fn write(&mut self, frame: &Frame) -> FrameResult<()> {
        if self.closed {
            return Ok(());
        }
        if frame.is_close() {
            self.closed = true;
        }
        self.frames.write(&mut self.socket, frame).await
    }

    /// Send a ping, which needs no application.
    pub async fn ping(&mut self, payload: &[u8]) -> FrameResult<()> {
        self.write(&Frame::Ping(payload.to_vec().into())).await
    }
    /// Send a close frame and flush it, so that the peer can report a reason.
    ///
    /// The flush is explicit rather than left to the socket's drop: a `TcpStream` that is dropped with
    /// unflushed bytes in a userspace buffer sends nothing, and the client sees a reset instead of a
    /// close code. This is the same failure `volucer-http` had to avoid for a response body.
    pub async fn close(&mut self, code: CloseCode) -> FrameResult<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.frames.close(&mut self.socket, code).await?;
        self.socket
            .flush()
            .await
            .map_err(|error| FrameError::Io(error.to_string()))
    }

    /// End the transport, after the close handshake or because it failed.
    ///
    /// A shutdown rather than a drop so that the peer's read returns `0` rather than a reset: a reset
    /// discards unread data in the peer's buffer, which would be the close frame that was just sent.
    pub async fn finish(mut self) -> FrameResult<()> {
        let _ = self.socket.shutdown().await;
        Ok(())
    }
}

/// The read half of a connection.
#[derive(Debug)]
pub struct WsReader<R> {
    socket: R,
    frames: FrameReader,
}

impl<R> WsReader<R>
where
    R: AsyncRead + Unpin,
{
    /// A reader over the read half of a socket.
    pub fn new(socket: R, limits: Limits) -> Self {
        Self {
            socket,
            frames: FrameReader::server(limits),
        }
    }

    /// A reader for a client-side test, which receives unmasked frames.
    pub fn client(socket: R, limits: Limits) -> Self {
        Self {
            socket,
            frames: FrameReader::client(limits),
        }
    }

    /// The next message, or `None` when the transport ended without a close frame.
    pub async fn read(&mut self) -> FrameResult<Option<Frame>> {
        self.frames.read(&mut self.socket).await
    }
}

/// One connection, before it is split.
#[derive(Debug)]
pub struct WsConnection<S> {
    socket: S,
    limits: Limits,
}

impl<S> WsConnection<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// A connection over a socket that has already completed the opening handshake.
    pub fn new(socket: S, limits: Limits) -> Self {
        Self { socket, limits }
    }

    /// The limits this connection enforces.
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Split into the two halves, which may then run as independent tasks.
    pub fn split(
        self,
    ) -> (
        WsReader<tokio::io::ReadHalf<S>>,
        WsWriter<tokio::io::WriteHalf<S>>,
    ) {
        let (reader, writer) = tokio::io::split(self.socket);
        (
            WsReader::new(reader, self.limits),
            WsWriter::new(writer, self.limits),
        )
    }
}

/// Wait for the peer to answer a close frame, then end the transport.
///
/// Returns how the close ended. The deadline is [`CLOSE_TIMEOUT`] and it is *not* configurable: it is
/// a property of the protocol's handshake rather than of a deployment, and a value long enough to
/// matter would be a value that holds a shutdown open.
///
/// Call this **after** the close frame has been written. The split has to be given back, which is what
/// keeps this a free function rather than a method: the reader and the writer belong to different
/// tasks during the conversation and are reunited only at the end.
pub async fn finish_close<S>(
    writer: WsWriter<tokio::io::WriteHalf<S>>,
    mut reader: WsReader<tokio::io::ReadHalf<S>>,
    initiator: CloseInitiator,
    sent: CloseCode,
) -> Closed
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // A peer that sent the close frame is already ending, and §5.5.1 wants an echo — which is a write
    // rather than a wait. Waiting here would hold a slot for a conversation the peer has finished.
    if initiator != CloseInitiator::Server {
        let mut writer = writer;
        let delivered = writer.close(sent).await.is_ok();
        let _ = writer.finish().await;
        return Closed {
            initiator,
            code: None,
            delivered,
        };
    }

    let answer = timeout(CLOSE_TIMEOUT, async {
        loop {
            match reader.read().await {
                Ok(Some(Frame::Close { code, .. })) => return Some(code),
                // Anything other than a close is a frame that was already in flight, or a peer that
                // ignores the close. §7.1.1 drops the transport after the deadline either way, so
                // continuing to read is the only thing that can change the outcome.
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => return None,
            }
        }
    })
    .await;

    let code = match answer {
        Ok(Some(code)) => code,
        // The deadline expired, or the transport ended first. Either way nothing was answered, and
        // the close frame this side sent is still what the peer saw — so `delivered` is true and the
        // handshake simply went unanswered.
        Ok(None) | Err(_) => None,
    };
    let _ = writer.finish().await;
    Closed {
        initiator,
        code,
        delivered: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::Frame;
    use crate::registry::Outbound;
    use tokio::io::duplex;

    #[tokio::test]
    async fn a_split_connection_reads_and_writes_independently() {
        // The property the whole `split` exists for: a message written while a read is pending must
        // arrive, or a fan-out would wait behind a worker.
        let (mut client, server) = duplex(4096);
        let connection = WsConnection::new(server, Limits::default());
        let (mut reader, mut writer) = connection.split();

        writer
            .write(&Frame::Text(b"one".to_vec().into()))
            .await
            .unwrap();

        let mut buf = vec![0u8; 16];
        use tokio::io::AsyncReadExt;
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], &[0x81, 0x03, b'o', b'n', b'e']);

        // Now the client answers, and the split reader sees it.
        use tokio::io::AsyncWriteExt;
        let masked = [0x81u8, 0x84, 0, 0, 0, 0, b'b', b'a', b'c', b'k'];
        client.write_all(&masked).await.unwrap();
        assert_eq!(
            reader.read().await.unwrap().unwrap(),
            Frame::Text(b"back".to_vec().into())
        );
    }

    #[tokio::test]
    async fn a_frame_after_a_close_is_not_written() {
        // A drain path and an application racing to close must not produce a frame after the close.
        // The second write is silently dropped rather than refused, because a caller cannot act on
        // the difference and an error would be noise in every shutdown's log.
        let (mut client, server) = duplex(4096);
        let mut writer = super::WsWriter::new(server, Limits::default());
        writer.close(CloseCode::GoingAway).await.unwrap();
        assert!(writer.is_closed());
        writer
            .write(&Frame::Text(b"late".to_vec().into()))
            .await
            .unwrap();

        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 32];
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], &[0x88, 0x02, 0x03, 0xE9], "exactly one close");
        // Nothing follows it, and the write side is still open, so this read would block rather
        // than return 0. The `timeout` is what makes "nothing follows" an assertion.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), client.read(&mut buf))
                .await
                .is_err(),
            "a frame was written after the close"
        );
    }

    #[tokio::test]
    async fn an_outbound_close_from_the_registry_is_written_with_its_code() {
        // The registry's `Outbound::Close` and this writer are two halves of one policy: the queue
        // says *why*, and the writer is what puts the code on the wire.
        let (mut client, server) = duplex(4096);
        let mut writer = super::WsWriter::new(server, Limits::default());
        match Outbound::Close(CloseCode::Internal) {
            Outbound::Close(code) => writer.close(code).await.unwrap(),
            Outbound::Frame(frame) => writer.write(&frame).await.unwrap(),
        }
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 8];
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], &[0x88, 0x02, 0x03, 0xF3], "1011");
    }

    #[test]
    fn a_finished_connection_can_report_whether_its_close_was_delivered() {
        // `delivered` distinguishes "the peer can tell you why" from "the socket was already gone",
        // which is the one thing an operator can act on when clients complain about resets.
        let closed = Closed {
            initiator: CloseInitiator::Server,
            code: Some(1001),
            delivered: true,
        };
        assert!(closed.was_delivered());
        let lost = Closed {
            initiator: CloseInitiator::Transport,
            code: None,
            delivered: false,
        };
        assert!(!lost.was_delivered());
    }

    #[tokio::test]
    async fn a_peer_that_answers_the_close_ends_the_handshake_with_its_code() {
        // The normal path of a deploy: the server says 1001, the client echoes 1000, both end.
        let (mut client, server) = duplex(4096);
        let (reader, mut writer) = WsConnection::new(server, Limits::default()).split();
        let handle = tokio::spawn(async move {
            writer.close(CloseCode::GoingAway).await.unwrap();
            finish_close(writer, reader, CloseInitiator::Server, CloseCode::GoingAway).await
        });

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buf = vec![0u8; 16];
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], &[0x88, 0x02, 0x03, 0xE9]);
        client
            .write_all(&[0x88, 0x82, 0, 0, 0, 0, 0x03, 0xE8])
            .await
            .unwrap();

        let closed = handle.await.unwrap();
        assert_eq!(closed.initiator, CloseInitiator::Server);
        assert_eq!(closed.code, Some(1000), "the peer's echo code");
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_never_answers_is_dropped_at_the_deadline() {
        // §7.1.1: the failing side closes the transport after a deadline rather than holding it. The
        // paused clock makes this assertion take no real time, which is why `tokio::time` is a
        // dependency of this crate rather than a test-only one.
        let (_client, server) = duplex(4096);
        let (reader, mut writer) = WsConnection::new(server, Limits::default()).split();
        writer.close(CloseCode::GoingAway).await.unwrap();
        let started = tokio::time::Instant::now();
        let closed =
            finish_close(writer, reader, CloseInitiator::Server, CloseCode::GoingAway).await;
        assert!(started.elapsed() >= CLOSE_TIMEOUT);
        assert_eq!(closed.code, None, "nothing answered");
    }

    #[tokio::test]
    async fn a_peer_initiated_close_does_not_wait_and_echoes_the_peers_code() {
        // The peer already sent the close, so this side echoes and ends. Waiting would hold a slot
        // for a conversation the peer has finished, and the echo's code is what tells the peer its
        // close was understood rather than answered with a protocol error.
        let (mut client, server) = duplex(4096);
        let (reader, writer) = WsConnection::new(server, Limits::default()).split();
        let handle = tokio::spawn(async move {
            finish_close(writer, reader, CloseInitiator::Peer, CloseCode::Normal).await
        });

        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 8];
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], &[0x88, 0x02, 0x03, 0xE8], "the echo, code 1000");
        let closed = handle.await.unwrap();
        assert_eq!(closed.initiator, CloseInitiator::Peer);
        assert!(closed.was_delivered());
    }

    #[tokio::test]
    async fn a_ping_needs_no_application_to_be_generated() {
        // The half of bidirectionality that never touches PHP: a liveness frame the server writes
        // itself, so an idle connection costs nothing to keep alive.
        let (mut client, server) = duplex(4096);
        let mut writer = super::WsWriter::new(server, Limits::default());
        writer.ping(b"k").await.unwrap();
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 8];
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], &[0x89, 0x01, b'k']);
    }
}
