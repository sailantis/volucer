//! RFC 6455 §5: the frame format, the message reassembly and the control frames.
//!
//! # What is decided here, and the one place this crate is deliberately stricter than the RFC
//!
//! The RFC permits a server to accept an unmasked client frame ("if the server does not wish to
//! accept masked frames"—no, the reverse: §5.1 says the *client* MUST mask and the *server* MUST
//! close the connection if a frame is not masked). This crate follows the MUST. Masking exists so
//! that a frame injected by an intermediary that cannot compute a mask is not interpretable as a
//! frame, and a server that tolerated unmasked frames would restore exactly the cache-poisoning
//! shape the rule removes. The same reasoning appears in `volucer-upstream`'s upgrade module for the
//! `Connection` header: a MUST that exists for a security reason is not a lint.
//!
//! # Fragmentation
//!
//! A message is one `Text`/`Binary` frame followed by zero or more `Continuation` frames, optionally
//! interleaved with control frames (§5.4 forbids fragmenting a control frame and permits them
//! between fragments). Reassembly is a state machine in [`FrameReader`], not a buffer in a caller:
//! the two ways to get it wrong are to treat a `Continuation` with nothing to continue as a new
//! message, and to let an attacker open a fragment and never finish it.
//!
//! The bound that matters is on the *assembled* message, not on the frame. A peer sending
//! `max_message_bytes` in a million tiny fragments must be refused exactly as one sending a single
//! frame that large, which is why [`Limits::max_message_bytes`] is checked after every append.

use std::io;

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::{CloseCode, FrameError, FrameResult};

/// The largest payload a control frame may carry (RFC 6455 §5.5).
pub const MAX_CONTROL_PAYLOAD: usize = 125;

/// The bit that says a frame's payload is masked.
const MASK_BIT: u8 = 0x80;
/// The three reserved bits. Set without a negotiated extension, the frame is unreadable.
const RESERVED_BITS: u8 = 0x70;
/// The low four bits of byte 0, which carry the opcode.
const OPCODE_MASK: u8 = 0x0F;
/// The bit that says this frame is not the last of its message.
const FIN_BIT: u8 = 0x80;
/// The low seven bits of byte 1, which carry the length or a length marker.
const LEN_MASK: u8 = 0x7F;

/// A frame's opcode.
///
/// Modelled as an enum rather than a `u8` because the reserved data opcodes (`0x3`–`0x7`) and the
/// reserved control opcodes (`0xB`–`0xF`) are only legal with an extension this server never
/// negotiates, so a decoded value of `OpCode` is a value that may be acted on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpCode {
    /// `0x0` — a non-final fragment of a message whose first frame already arrived.
    Continuation,
    /// `0x1` — a UTF-8 text message.
    Text,
    /// `0x2` — arbitrary bytes.
    Binary,
    /// `0x8` — the close handshake.
    Close,
    /// `0x9` — a liveness probe the peer must answer.
    Ping,
    /// `0xA` — the answer to a ping. Also legal unsolicited, as a heartbeat.
    Pong,
}

impl OpCode {
    /// The numeric opcode, as it appears on the wire.
    pub fn as_u8(self) -> u8 {
        match self {
            OpCode::Continuation => 0x0,
            OpCode::Text => 0x1,
            OpCode::Binary => 0x2,
            OpCode::Close => 0x8,
            OpCode::Ping => 0x9,
            OpCode::Pong => 0xA,
        }
    }

    /// Decode an opcode, refusing the reserved ones.
    pub fn from_u8(byte: u8) -> FrameResult<OpCode> {
        match byte {
            0x0 => Ok(OpCode::Continuation),
            0x1 => Ok(OpCode::Text),
            0x2 => Ok(OpCode::Binary),
            0x8 => Ok(OpCode::Close),
            0x9 => Ok(OpCode::Ping),
            0xA => Ok(OpCode::Pong),
            opcode => Err(FrameError::UnknownOpcode { opcode }),
        }
    }

    /// Whether this is a control frame, which §5.5 makes unfragmented and at most 125 bytes.
    pub fn is_control(self) -> bool {
        matches!(self, OpCode::Close | OpCode::Ping | OpCode::Pong)
    }

    /// Whether this opcode starts a message.
    pub fn is_data(self) -> bool {
        matches!(self, OpCode::Text | OpCode::Binary)
    }
}

/// One frame, decoded. Control frames arrive whole; data frames arrive as their final message.
///
/// The payload is [`Bytes`] rather than `Vec<u8>` so that a fan-out to N connections is N
/// reference-count bumps rather than N copies: a 64 KiB message published to a thousand members is
/// 64 KiB once, not 64 MiB. A reader fills a `Vec` and converts once, and a `Bytes` can be sliced
/// without copying, which is what a per-connection offset would need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// A complete text message. UTF-8 has already been validated, so a value of this variant is
    /// text a handler may hand to an application without checking again.
    Text(Bytes),
    /// A complete binary message.
    Binary(Bytes),
    /// A ping, which the connection answers on the caller's behalf.
    Ping(Bytes),
    /// A pong, which is recorded and otherwise dropped.
    Pong(Bytes),
    /// A close frame, with the peer's code and reason when it gave them.
    ///
    /// A close frame with no payload is legal and means "closing, no reason" — which is why the code
    /// is an `Option` and not defaulted to `1005`. `1005` is the code a *local* API reports for "no
    /// code was present" and RFC 6455 §7.4.1 forbids sending it, so defaulting would make this
    /// server send a code it is not allowed to.
    Close { code: Option<u16>, reason: String },
}

impl Frame {
    /// Whether this frame ends the conversation.
    pub fn is_close(&self) -> bool {
        matches!(self, Frame::Close { .. })
    }

    /// The payload, so a caller can log or forward it without matching.
    pub fn payload(&self) -> &[u8] {
        match self {
            Frame::Text(payload)
            | Frame::Binary(payload)
            | Frame::Ping(payload)
            | Frame::Pong(payload) => payload,
            Frame::Close { .. } => &[],
        }
    }

    /// Whether the message is binary, for the `X-Volucer-Frame` header on a worker request.
    pub fn is_binary(&self) -> bool {
        matches!(self, Frame::Binary(_))
    }

    /// The same payload, shared rather than copied, when two connections must both receive it.
    pub fn share(&self) -> Bytes {
        match self {
            Frame::Text(payload)
            | Frame::Binary(payload)
            | Frame::Ping(payload)
            | Frame::Pong(payload) => payload.clone(),
            Frame::Close { .. } => Bytes::new(),
        }
    }
}

/// The bounds a connection enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The largest single frame's payload.
    pub max_frame_bytes: usize,
    /// The largest assembled message, across all of its fragments.
    pub max_message_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        // 1 MiB per frame and 4 MiB per message, which are the figures the plan's `[websockets]`
        // table defaults to. Stated as a `Default` so a caller that configures nothing still has a
        // bound — an unbounded message buffer is a remote memory-exhaustion primitive.
        Self {
            max_frame_bytes: 1024 * 1024,
            max_message_bytes: 4 * 1024 * 1024,
        }
    }
}

/// Reads frames from one side of a connection.
///
/// A struct rather than free functions because reassembly is state: the partially collected message,
/// its opcode, and how many bytes it has so far. That state is per connection and must not be
/// shared, which is what `&mut self` on every read enforces.
#[derive(Debug)]
pub struct FrameReader {
    limits: Limits,
    /// Whether every frame must arrive masked.
    ///
    /// `true` for a server, `false` for a client. It is a field rather than an assumption because the
    /// two are genuinely different readers: §5.1 says a *client* masks and a *server* refuses an
    /// unmasked frame, and both directions of a round trip have to be checkable. Nothing in production
    /// uses the client mode yet — the front-end only ever serves — which is why the constructor says
    /// so.
    expect_mask: bool,
    /// The message being reassembled, and the opcode of its first frame.
    partial: Option<(OpCode, Vec<u8>)>,
    /// Whether a `Close` frame has been seen, after which every further frame is a protocol error.
    closed: bool,
}

impl FrameReader {
    /// A reader for a server, which requires every frame to be masked.
    pub fn server(limits: Limits) -> Self {
        Self {
            limits,
            expect_mask: true,
            partial: None,
            closed: false,
        }
    }

    /// A reader for a client, which receives unmasked frames.
    ///
    /// Used by tests to read what this crate's server writer produced, and by nothing else. A client
    /// *did* receive a masked frame from a server, the server is broken; this reader does not complain
    /// because the masking is removed either way and a client's job is not to audit the server.
    pub fn client(limits: Limits) -> Self {
        Self {
            limits,
            expect_mask: false,
            partial: None,
            closed: false,
        }
    }

    /// The limits this reader enforces.
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Read the next message, or `None` at a clean end of stream.
    ///
    /// A clean end of stream — the peer closed the TCP connection without a close frame — is `None`
    /// rather than an error, because it is a common and unavoidable outcome: a browser tab closed, a
    /// network dropped. A caller treats it as a close with no code. An *unclean* end (a socket reset,
    /// a partial frame) is an [`FrameError::Io`], because a caller has to be able to tell the two
    /// apart to log them differently.
    ///
    /// A fragment that does not complete a message is absorbed here rather than reported, which is
    /// the difference between "a frame arrived" and "a message arrived": a caller that had to
    /// distinguish them would have to reimplement the state machine.
    pub async fn read<S>(&mut self, socket: &mut S) -> FrameResult<Option<Frame>>
    where
        S: AsyncRead + Unpin,
    {
        loop {
            match self.read_one(socket).await? {
                ReadOne::Eof => return Ok(None),
                ReadOne::Fragment => continue,
                ReadOne::Frame(frame) => {
                    if self.closed {
                        // §5.5.1: after a close frame, the peer must not send another frame. The
                        // close handshake has ended the conversation, so a frame after it is a
                        // protocol error rather than a message to deliver.
                        return Err(FrameError::BadFragmentation {
                            reason: "a frame arrived after the close frame".to_string(),
                        });
                    }
                    if frame.is_close() {
                        self.closed = true;
                    }
                    return Ok(Some(frame));
                }
            }
        }
    }

    /// Read one frame, reassembling data frames into whole messages.
    async fn read_one<S>(&mut self, socket: &mut S) -> FrameResult<ReadOne>
    where
        S: AsyncRead + Unpin,
    {
        let mut header = [0u8; 2];
        match socket.read_exact(&mut header).await {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(ReadOne::Eof),
            Err(error) => return Err(FrameError::Io(error.to_string())),
        }

        let fin = header[0] & FIN_BIT != 0;
        if header[0] & RESERVED_BITS != 0 {
            return Err(FrameError::ReservedBits);
        }
        let opcode = OpCode::from_u8(header[0] & OPCODE_MASK)?;
        let masked = header[1] & MASK_BIT != 0;
        let short_len = (header[1] & LEN_MASK) as u64;

        if opcode.is_control() {
            if !fin {
                return Err(FrameError::BadControlFrame {
                    reason: "it was fragmented".to_string(),
                });
            }
            if short_len > MAX_CONTROL_PAYLOAD as u64 {
                // Extended lengths are forbidden for control frames, so `short_len` of 126 or 127 is
                // itself the violation rather than an encoding to decode.
                return Err(FrameError::BadControlFrame {
                    reason: format!(
                        "it declared {short_len} bytes, and the limit is {MAX_CONTROL_PAYLOAD}"
                    ),
                });
            }
        }

        // §5.1: every frame from a client is masked, and a server that accepted an unmasked one would
        // restore exactly the cache-poisoning shape the rule removes. The check is skipped only for a
        // client-mode reader, which is what reads this crate's own server output.
        if self.expect_mask && !masked {
            return Err(FrameError::Unmasked);
        }

        let declared = match short_len {
            126 => {
                let mut bytes = [0u8; 2];
                socket
                    .read_exact(&mut bytes)
                    .await
                    .map_err(|error| FrameError::Io(error.to_string()))?;
                u64::from(u16::from_be_bytes(bytes))
            }
            127 => {
                let mut bytes = [0u8; 8];
                socket
                    .read_exact(&mut bytes)
                    .await
                    .map_err(|error| FrameError::Io(error.to_string()))?;
                let value = u64::from_be_bytes(bytes);
                if value & (1 << 63) != 0 {
                    // §5.2 requires the most significant bit of a 64-bit length to be zero.
                    return Err(FrameError::LengthOverflow { declared: value });
                }
                value
            }
            len => len,
        };

        if opcode.is_control() && declared > MAX_CONTROL_PAYLOAD as u64 {
            return Err(FrameError::BadControlFrame {
                reason: format!(
                    "it declared {declared} bytes, and the limit is {MAX_CONTROL_PAYLOAD}"
                ),
            });
        }

        if declared > self.limits.max_frame_bytes as u64 {
            return Err(FrameError::TooLarge {
                limit_name: "max_frame_bytes",
                limit: self.limits.max_frame_bytes,
                got: declared,
            });
        }

        let pending = self.partial.as_ref().map_or(0, |(_, bytes)| bytes.len());
        let total = pending as u64 + declared;
        if total > self.limits.max_message_bytes as u64 {
            return Err(FrameError::TooLarge {
                limit_name: "max_message_bytes",
                limit: self.limits.max_message_bytes,
                got: total,
            });
        }

        let mask = if masked {
            let mut mask = [0u8; 4];
            socket
                .read_exact(&mut mask)
                .await
                .map_err(|error| FrameError::Io(error.to_string()))?;
            mask
        } else {
            [0u8; 4]
        };

        let mut payload = vec![0u8; declared as usize];
        socket
            .read_exact(&mut payload)
            .await
            .map_err(|error| FrameError::Io(error.to_string()))?;
        if masked {
            unmask(&mut payload, mask);
        }

        match opcode {
            OpCode::Ping => Ok(ReadOne::Frame(Frame::Ping(Bytes::from(payload)))),
            OpCode::Pong => Ok(ReadOne::Frame(Frame::Pong(Bytes::from(payload)))),
            OpCode::Close => Ok(ReadOne::Frame(parse_close(payload)?)),
            OpCode::Continuation => {
                let Some((opcode, mut message)) = self.partial.take() else {
                    return Err(FrameError::BadFragmentation {
                        reason: "a continuation frame arrived with no message to continue"
                            .to_string(),
                    });
                };
                message.extend_from_slice(&payload);
                if fin {
                    finish(opcode, message).map(ReadOne::Frame)
                } else {
                    self.partial = Some((opcode, message));
                    Ok(ReadOne::Fragment)
                }
            }
            OpCode::Text | OpCode::Binary => {
                if self.partial.is_some() {
                    return Err(FrameError::BadFragmentation {
                        reason: format!(
                            "a {:?} frame arrived while a fragmented message was still open",
                            opcode
                        ),
                    });
                }
                if fin {
                    finish(opcode, payload).map(ReadOne::Frame)
                } else {
                    self.partial = Some((opcode, payload));
                    Ok(ReadOne::Fragment)
                }
            }
        }
    }
}

/// One step of a connection's read loop.
///
/// Three outcomes rather than `Option<Frame>`, because "a fragment arrived" and "the stream ended"
/// are opposite facts that an `Option` cannot tell apart — and the first version of this reader
/// used `None` for both, which made a fragmented message look like a closed socket.
#[derive(Debug)]
enum ReadOne {
    /// A complete message or control frame.
    Frame(Frame),
    /// A fragment was absorbed; the message is not complete yet.
    Fragment,
    /// The peer closed the transport without a close frame.
    Eof,
}

/// Finish a message: validate text and wrap it in its opcode.
fn finish(opcode: OpCode, message: Vec<u8>) -> FrameResult<Frame> {
    match opcode {
        OpCode::Text => match std::str::from_utf8(&message) {
            Ok(_) => Ok(Frame::Text(Bytes::from(message))),
            Err(error) => Err(FrameError::InvalidUtf8 {
                reason: format!("a text message is not UTF-8: {error}"),
            }),
        },
        OpCode::Binary => Ok(Frame::Binary(Bytes::from(message))),
        // Only reachable through a bug: `finish` is called with the opcode of a message's first
        // frame, and that is always `Text` or `Binary`.
        other => Err(FrameError::BadFragmentation {
            reason: format!("a message's first frame had opcode {other:?}"),
        }),
    }
}

/// A close frame's code and reason.
fn parse_close(payload: Vec<u8>) -> FrameResult<Frame> {
    match payload.len() {
        // §5.5.1: a close frame with no body is legal and means "no code, no reason".
        0 => Ok(Frame::Close {
            code: None,
            reason: String::new(),
        }),
        // A single byte of a code is malformed: the code is two bytes or there is no code.
        1 => Err(FrameError::BadControlFrame {
            reason: "a close frame carried one byte, and a code is two".to_string(),
        }),
        _ => {
            let code = u16::from_be_bytes([payload[0], payload[1]]);
            // RFC 6455 §7.4.1: codes below 1000, 1004-1006, 1015, 1016-2999 and 5000+ are not
            // permitted on the wire (1005 is reserved for "no code", which is the 0-byte form).
            if !matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999) {
                return Err(FrameError::BadControlFrame {
                    reason: format!("close code {code} is not permitted by RFC 6455 §7.4.1"),
                });
            }
            let reason = match std::str::from_utf8(&payload[2..]) {
                Ok(text) => text.to_string(),
                Err(error) => {
                    return Err(FrameError::InvalidUtf8 {
                        reason: format!("a close frame's reason is not UTF-8: {error}"),
                    })
                }
            };
            Ok(Frame::Close {
                code: Some(code),
                reason,
            })
        }
    }
}

/// XOR a payload with its mask, in place.
fn unmask(payload: &mut [u8], mask: [u8; 4]) {
    for (i, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask[i & 3];
    }
}

/// Writes frames to one side of a connection.
///
/// Separate from [`FrameReader`] because the two halves are used from different tasks: the reader by
/// the loop that turns messages into worker requests, the writer by whatever produces a frame. A
/// single struct behind a lock would serialize them for no benefit, and a `split` of the socket is
/// what makes them independent.
#[derive(Debug)]
pub struct FrameWriter {
    limits: Limits,
    /// Mask frames written to a *client*, which a server never does — kept as a field so a test that
    /// acts as a server can be written against the same writer a client would need.
    mask: Option<[u8; 4]>,
}

impl FrameWriter {
    /// A writer for the server side, which never masks.
    pub fn server(limits: Limits) -> Self {
        Self { limits, mask: None }
    }

    /// A writer for a client, which must mask every frame. Only tests need this.
    pub fn client(limits: Limits, mask: [u8; 4]) -> Self {
        Self {
            limits,
            mask: Some(mask),
        }
    }

    /// The limits this writer enforces.
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Write one message or control frame.
    ///
    /// Unfragmented always: fragmentation is a *reader's* requirement (an intermediary may reassemble),
    /// and a sender that fragments gains nothing but a second way to be wrong. A message larger than
    /// `max_frame_bytes` is refused rather than split, which says the configuration disagrees with
    /// the application instead of hiding it.
    pub async fn write<S>(&mut self, socket: &mut S, frame: &Frame) -> FrameResult<()>
    where
        S: AsyncWrite + Unpin,
    {
        match frame {
            Frame::Text(payload) | Frame::Binary(payload) => {
                let opcode = if matches!(frame, Frame::Text(_)) {
                    OpCode::Text
                } else {
                    OpCode::Binary
                };
                self.write_frame(socket, opcode, payload).await
            }
            Frame::Ping(payload) => self.write_frame(socket, OpCode::Ping, payload).await,
            Frame::Pong(payload) => self.write_frame(socket, OpCode::Pong, payload).await,
            Frame::Close { code, reason } => {
                let mut payload = Vec::with_capacity(2 + reason.len());
                if let Some(code) = code {
                    payload.extend_from_slice(&code.to_be_bytes());
                    payload.extend_from_slice(reason.as_bytes());
                }
                self.write_frame(socket, OpCode::Close, &payload).await
            }
        }
    }

    /// Write a close frame with a code and no reason, which is what every internal refusal is.
    pub async fn close<S>(&mut self, socket: &mut S, code: CloseCode) -> FrameResult<()>
    where
        S: AsyncWrite + Unpin,
    {
        self.write(
            socket,
            &Frame::Close {
                code: Some(code.as_u16()),
                reason: String::new(),
            },
        )
        .await
    }

    /// Write one frame with the given opcode.
    async fn write_frame<S>(
        &mut self,
        socket: &mut S,
        opcode: OpCode,
        payload: &[u8],
    ) -> FrameResult<()>
    where
        S: AsyncWrite + Unpin,
    {
        if opcode.is_control() && payload.len() > MAX_CONTROL_PAYLOAD {
            return Err(FrameError::BadControlFrame {
                reason: format!(
                    "{} bytes cannot be sent in a control frame, whose limit is {MAX_CONTROL_PAYLOAD}",
                    payload.len()
                ),
            });
        }
        if payload.len() > self.limits.max_frame_bytes {
            return Err(FrameError::TooLarge {
                limit_name: "max_frame_bytes",
                limit: self.limits.max_frame_bytes,
                got: payload.len() as u64,
            });
        }

        let mut out = Vec::with_capacity(payload.len() + 14);
        out.push(FIN_BIT | opcode.as_u8());
        let mask_bit = if self.mask.is_some() { MASK_BIT } else { 0 };
        match payload.len() {
            len if len < 126 => out.push(mask_bit | len as u8),
            len if len <= 0xFFFF => {
                out.push(mask_bit | 126);
                out.extend_from_slice(&(len as u16).to_be_bytes());
            }
            len => {
                out.push(mask_bit | 127);
                out.extend_from_slice(&(len as u64).to_be_bytes());
            }
        }

        match self.mask {
            None => out.extend_from_slice(payload),
            Some(mask) => {
                out.extend_from_slice(&mask);
                let start = out.len();
                out.extend_from_slice(payload);
                let end = out.len();
                unmask(&mut out[start..end], mask);
            }
        }

        socket
            .write_all(&out)
            .await
            .map_err(|error| FrameError::Io(error.to_string()))?;
        socket
            .flush()
            .await
            .map_err(|error| FrameError::Io(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames RFC 6455 §5.7 prints, decoded and re-encoded. A single-byte text message and a
    /// 256-byte binary one, because those are the two length encodings the header can choose between
    /// and the ones a hand-rolled encoder gets wrong.
    const RFC_TEXT: &[u8] = &[
        0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58,
    ];
    /// `0x82` = FIN + binary, `0xFE` = masked + "a `u16` length follows", then 256.
    const RFC_BINARY_HEAD: &[u8] = &[0x82, 0xFE, 0x01, 0x00];

    fn limits() -> Limits {
        Limits::default()
    }

    /// A text frame, for the assertions. `Bytes::from` on a `&'static [u8]` is the shortest way to
    /// write the expected value without a `Vec`.
    fn text(payload: impl Into<Bytes>) -> Frame {
        Frame::Text(payload.into())
    }

    /// A binary frame, for the assertions.
    fn binary(payload: impl Into<Bytes>) -> Frame {
        Frame::Binary(payload.into())
    }

    #[tokio::test]
    async fn the_rfcs_masked_hello_decodes_to_hello() {
        // §5.7: "a single-frame masked text message" whose payload is `Hello`, masked with 0x37fa213d.
        let socket = RFC_TEXT;
        let frame = FrameReader::server(limits())
            .read(&mut &socket[..])
            .await
            .expect("the RFC's own bytes")
            .expect("a frame");
        assert_eq!(frame, text("Hello"));
    }

    #[tokio::test]
    async fn a_256_byte_binary_message_uses_the_two_byte_length() {
        // The other §5.7 vector: 256 bytes needs `0x7E` and a `u16` length. A writer that used the
        // 64-bit form here would be legal and would agree with no other implementation's byte count.
        let mut socket = Vec::new();
        socket.extend_from_slice(RFC_BINARY_HEAD);
        let mask = [0u8; 4];
        socket.extend_from_slice(&mask);
        socket.extend_from_slice(&[0x41; 256]);
        let frame = FrameReader::server(limits())
            .read(&mut socket.as_slice())
            .await
            .expect("the RFC's own length encoding")
            .expect("a frame");
        assert_eq!(frame, binary(vec![0x41; 256]));
    }

    #[tokio::test]
    async fn a_fragmented_message_arrives_whole_and_only_once() {
        // §5.7's fragmented message: `Hel` (FIN 0, TEXT), `lo` (FIN 1, CONT). The reader must not
        // report the first fragment as a message, and must not lose the opcode of the first.
        let mut socket = Vec::new();
        // fin=0, text, masked, len 3
        socket.extend_from_slice(&[0x01, 0x83]);
        socket.extend_from_slice(&[0, 0, 0, 0]);
        socket.extend_from_slice(b"Hel");
        // fin=1, continuation, masked, len 2
        socket.extend_from_slice(&[0x80, 0x82]);
        socket.extend_from_slice(&[0, 0, 0, 0]);
        socket.extend_from_slice(b"lo");

        let mut reader = FrameReader::server(limits());
        let mut socket = socket.as_slice();
        let frame = reader.read(&mut socket).await.unwrap().unwrap();
        assert_eq!(frame, text("Hello"));
        assert!(reader.read(&mut socket).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_control_frame_may_arrive_between_fragments() {
        // §5.4: "control frames MAY be injected in the middle of a fragmented message". A reader
        // that dropped the partial message on seeing any other opcode would lose the client's data.
        let mut socket = Vec::new();
        socket.extend_from_slice(&[0x01, 0x81, 0, 0, 0, 0]);
        socket.extend_from_slice(b"A");
        // A masked ping carrying one byte, between the two halves of the message.
        socket.extend_from_slice(&[0x89, 0x81, 0, 0, 0, 0]);
        socket.extend_from_slice(b"P");
        socket.extend_from_slice(&[0x80, 0x81, 0, 0, 0, 0]);
        socket.extend_from_slice(b"B");

        let mut reader = FrameReader::server(limits());
        let mut socket = socket.as_slice();
        assert_eq!(
            reader.read(&mut socket).await.unwrap().unwrap(),
            Frame::Ping("P".into())
        );
        assert_eq!(reader.read(&mut socket).await.unwrap().unwrap(), text("AB"));
    }

    #[tokio::test]
    async fn an_unmasked_client_frame_is_refused_with_the_protocol_close_code() {
        let socket = [0x81u8, 0x05, b'H', b'e', b'l', b'l', b'o'];
        let error = FrameReader::server(limits())
            .read(&mut socket.as_slice())
            .await
            .unwrap_err();
        assert_eq!(error, FrameError::Unmasked);
        assert_eq!(error.close_code(), CloseCode::Protocol);
    }

    #[tokio::test]
    async fn a_reserved_bit_with_no_extension_is_refused() {
        // RSV1 on a text frame. An extension the peer believes it negotiated changes what the
        // payload means; reading it anyway is reading a different protocol.
        let socket = [0xC1u8, 0x80, 0, 0, 0, 0];
        let error = FrameReader::server(limits())
            .read(&mut socket.as_slice())
            .await
            .unwrap_err();
        assert_eq!(error, FrameError::ReservedBits);
    }

    #[tokio::test]
    async fn the_reserved_opcodes_are_refused_by_number() {
        for opcode in [0x3u8, 0x7, 0xB, 0xF] {
            let socket = [0x80 | opcode, 0x80, 0, 0, 0, 0];
            let error = FrameReader::server(limits())
                .read(&mut socket.as_slice())
                .await
                .unwrap_err();
            assert_eq!(error, FrameError::UnknownOpcode { opcode }, "{opcode:#04x}");
        }
    }

    #[tokio::test]
    async fn a_fragmented_control_frame_is_refused() {
        // §5.5: "control frames MUST NOT be fragmented".
        let socket = [0x09u8, 0x80, 0, 0, 0, 0];
        let error = FrameReader::server(limits())
            .read(&mut socket.as_slice())
            .await
            .unwrap_err();
        assert!(
            matches!(error, FrameError::BadControlFrame { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_control_frame_over_125_bytes_is_refused() {
        // The length marker itself is the violation: `126` means "a `u16` follows", which a control
        // frame may not use, so the reader refuses before decoding the length.
        let socket = [0x89u8, 0xFE, 0x01, 0x00];
        let error = FrameReader::server(limits())
            .read(&mut socket.as_slice())
            .await
            .unwrap_err();
        assert!(
            matches!(error, FrameError::BadControlFrame { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_frame_over_the_configured_limit_is_refused_before_its_payload_is_read() {
        // The refusal must happen from the *header*, so that a peer declaring 2 GiB does not make the
        // server allocate 2 GiB to discover it cannot. The socket below holds only a header.
        let mut socket = vec![0x82u8, 0xFF];
        socket.extend_from_slice(&(5u64 * 1024 * 1024).to_be_bytes());
        let error = FrameReader::server(Limits {
            max_frame_bytes: 1024,
            max_message_bytes: 1 << 20,
        })
        .read(&mut socket.as_slice())
        .await
        .unwrap_err();
        assert_eq!(
            error,
            FrameError::TooLarge {
                limit_name: "max_frame_bytes",
                limit: 1024,
                got: 5 * 1024 * 1024,
            }
        );
        assert_eq!(error.close_code(), CloseCode::TooBig);
    }

    #[tokio::test]
    async fn many_small_fragments_are_bounded_by_the_message_limit_not_the_frame_limit() {
        // The attack a frame-only limit permits: a million one-byte fragments, each legal. The
        // refusal has to come from the accumulated length, and it has to come *before* the bytes are
        // buffered.
        let mut socket = Vec::new();
        socket.extend_from_slice(&[0x01, 0x81, 0, 0, 0, 0]);
        socket.extend_from_slice(b"A");
        for _ in 0..8 {
            socket.extend_from_slice(&[0x00, 0x81, 0, 0, 0, 0]);
            socket.extend_from_slice(b"B");
        }
        // Nine bytes so far; cap the message at five.
        let error = FrameReader::server(Limits {
            max_frame_bytes: 1024,
            max_message_bytes: 5,
        })
        .read(&mut socket.as_slice())
        .await
        .unwrap_err();
        assert!(
            matches!(
                error,
                FrameError::TooLarge {
                    limit_name: "max_message_bytes",
                    limit: 5,
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_text_message_that_is_not_utf8_is_refused_with_1007() {
        let mut socket = vec![0x81u8, 0x82, 0, 0, 0, 0];
        socket.extend_from_slice(&[0xC3, 0x28]); // an invalid two-byte sequence
        let error = FrameReader::server(limits())
            .read(&mut socket.as_slice())
            .await
            .unwrap_err();
        assert!(matches!(error, FrameError::InvalidUtf8 { .. }), "{error:?}");
        assert_eq!(error.close_code(), CloseCode::InvalidPayload);
    }

    #[tokio::test]
    async fn a_binary_message_can_carry_the_same_bytes_as_an_invalid_text_message() {
        // The reason UTF-8 is checked by opcode rather than by content: these two frames differ in
        // one bit and only one of them is a violation.
        let mut socket = vec![0x82u8, 0x82, 0, 0, 0, 0];
        socket.extend_from_slice(&[0xC3, 0x28]);
        let frame = FrameReader::server(limits())
            .read(&mut socket.as_slice())
            .await;
        assert_eq!(
            frame.unwrap().unwrap(),
            Frame::Binary(bytes::Bytes::from(vec![0xC3, 0x28]))
        );
    }

    #[tokio::test]
    async fn a_continuation_with_nothing_to_continue_is_refused() {
        let socket = [0x80u8, 0x81, 0, 0, 0, 0, b'x'];
        let error = FrameReader::server(limits())
            .read(&mut socket.as_slice())
            .await
            .unwrap_err();
        assert!(
            matches!(error, FrameError::BadFragmentation { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_new_message_starting_mid_fragment_is_refused() {
        // The client opened a message and never finished it, then started another. Accepting this
        // would silently discard the first message's bytes, which is worse than refusing.
        let mut socket = Vec::new();
        socket.extend_from_slice(&[0x01, 0x81, 0, 0, 0, 0]);
        socket.extend_from_slice(b"A");
        socket.extend_from_slice(&[0x81, 0x81, 0, 0, 0, 0]);
        socket.extend_from_slice(b"B");
        let error = FrameReader::server(limits())
            .read(&mut socket.as_slice())
            .await
            .unwrap_err();
        assert!(
            matches!(error, FrameError::BadFragmentation { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_close_frame_with_no_code_is_not_given_one() {
        // §5.5.1 permits an empty close frame, and §7.4.1 forbids sending `1005`. A reader that
        // defaulted the code to 1005 would make this server echo a code it may not send.
        let socket = [0x88u8, 0x80, 0, 0, 0, 0];
        let frame = FrameReader::server(limits())
            .read(&mut socket.as_slice())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            frame,
            Frame::Close {
                code: None,
                reason: String::new()
            }
        );
    }

    #[tokio::test]
    async fn a_close_frame_carries_its_code_and_reason() {
        let mut socket = vec![0x88u8, 0x85, 0, 0, 0, 0];
        socket.extend_from_slice(&[0x03, 0xE8]); // 1000
        socket.extend_from_slice(b"bye");
        let frame = FrameReader::server(limits())
            .read(&mut socket.as_slice())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            frame,
            Frame::Close {
                code: Some(1000),
                reason: "bye".to_string()
            }
        );
    }

    #[tokio::test]
    async fn a_close_frame_with_a_reserved_code_is_a_protocol_error() {
        for code in [999u16, 1004, 1005, 1006, 1015, 2999, 5000] {
            let mut socket = vec![0x88u8, 0x82, 0, 0, 0, 0];
            socket.extend_from_slice(&code.to_be_bytes());
            let error = FrameReader::server(limits())
                .read(&mut socket.as_slice())
                .await
                .expect_err("a reserved close code must be refused");
            assert_eq!(
                error.close_code(),
                CloseCode::Protocol,
                "close code {code} is a protocol error"
            );
        }
    }

    #[tokio::test]
    async fn a_frame_after_the_close_frame_is_refused() {
        let mut socket = vec![0x88u8, 0x80, 0, 0, 0, 0];
        socket.extend_from_slice(&[0x81, 0x81, 0, 0, 0, 0]);
        socket.extend_from_slice(b"x");
        let mut reader = FrameReader::server(limits());
        let mut socket = socket.as_slice();
        assert!(reader.read(&mut socket).await.unwrap().unwrap().is_close());
        let error = reader.read(&mut socket).await.unwrap_err();
        assert!(
            matches!(error, FrameError::BadFragmentation { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_bodyless_end_of_stream_is_a_close_rather_than_an_error() {
        let mut socket: &[u8] = &[];
        assert!(FrameReader::server(limits())
            .read(&mut socket)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn every_length_encoding_round_trips_through_writer_and_reader() {
        // 125/126 and 65535/65536 are the two places a length encoding changes, so both boundaries
        // are exercised from below and above.
        for len in [0usize, 1, 125, 126, 127, 65_535, 65_536] {
            let mut socket = Vec::new();
            let mut writer = FrameWriter::server(Limits {
                max_frame_bytes: 1 << 20,
                max_message_bytes: 1 << 21,
            });
            writer
                .write(
                    &mut socket,
                    &Frame::Binary(bytes::Bytes::from(vec![0x5A; len])),
                )
                .await
                .unwrap();
            let mut reader = FrameReader::client(Limits {
                max_frame_bytes: 1 << 20,
                max_message_bytes: 1 << 21,
            });
            let frame = reader.read(&mut socket.as_slice()).await.unwrap().unwrap();
            assert_eq!(
                frame,
                Frame::Binary(bytes::Bytes::from(vec![0x5A; len])),
                "length {len}"
            );
        }
    }

    #[tokio::test]
    async fn a_client_writer_masks_and_the_server_reader_accepts_it() {
        let mask = [0x37, 0xfa, 0x21, 0x3d];
        let mut socket = Vec::new();
        FrameWriter::client(Limits::default(), mask)
            .write(
                &mut socket,
                &Frame::Text(bytes::Bytes::from_static(b"Hello")),
            )
            .await
            .unwrap();
        assert_eq!(
            socket, RFC_TEXT,
            "a mask of 0x37fa213d over \"Hello\" is the RFC's own frame"
        );
        let frame = FrameReader::server(Limits::default())
            .read(&mut socket.as_slice())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame, Frame::Text(bytes::Bytes::from_static(b"Hello")));
    }

    #[tokio::test]
    async fn a_server_writer_never_sets_the_mask_bit() {
        // A server that masked its frames would produce bytes no browser accepts, and the failure
        // would look like a client bug. The second byte's top bit is the whole assertion.
        let mut socket = Vec::new();
        FrameWriter::server(Limits::default())
            .write(&mut socket, &Frame::Text(bytes::Bytes::from_static(b"hi")))
            .await
            .unwrap();
        assert_eq!(socket[1] & MASK_BIT, 0);
        assert_eq!(socket, [0x81, 0x02, b'h', b'i']);
    }

    #[tokio::test]
    async fn a_close_writer_sends_the_code_but_no_reason_when_there_is_none() {
        let mut socket = Vec::new();
        FrameWriter::server(Limits::default())
            .close(&mut socket, CloseCode::GoingAway)
            .await
            .unwrap();
        assert_eq!(socket, [0x88, 0x02, 0x03, 0xE9]);
    }

    #[tokio::test]
    async fn a_message_over_the_frame_limit_is_refused_rather_than_split() {
        let mut socket = Vec::new();
        let error = FrameWriter::server(Limits {
            max_frame_bytes: 4,
            max_message_bytes: 1 << 20,
        })
        .write(&mut socket, &Frame::Binary(bytes::Bytes::from(vec![0; 5])))
        .await
        .unwrap_err();
        assert!(matches!(error, FrameError::TooLarge { .. }), "{error:?}");
        assert!(socket.is_empty(), "nothing was written");
    }

    #[test]
    fn the_opcode_round_trip_and_the_control_predicate_agree() {
        for opcode in [
            OpCode::Continuation,
            OpCode::Text,
            OpCode::Binary,
            OpCode::Close,
            OpCode::Ping,
            OpCode::Pong,
        ] {
            assert_eq!(OpCode::from_u8(opcode.as_u8()).unwrap(), opcode);
        }
        assert!(
            OpCode::Close.is_control() && OpCode::Ping.is_control() && OpCode::Pong.is_control()
        );
        assert!(!OpCode::Text.is_control() && !OpCode::Binary.is_control());
        assert!(OpCode::Text.is_data() && OpCode::Binary.is_data());
        assert!(!OpCode::Continuation.is_data());
    }
}
