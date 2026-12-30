# The volucer worker protocol

**Version 1.** This document is the specification; `crates/volucer-worker` is its reference
implementation, and the tests in that crate (plus `tests/wire_format.rs`) pin it byte for byte.
**Four** implementations exist, and each pins the same frozen bytes rather than its own:
the Rust reference, [`sailantis/volucer-php-sdk`](https://github.com/sailantis/volucer-php-sdk),
[`sailantis/volucer-python-sdk`](https://github.com/sailantis/volucer-python-sdk) and
[`sailantis/volucer-ruby-sdk`](https://github.com/sailantis/volucer-ruby-sdk). Each lives in
its own repository because its package manager needs a manifest at the root, and a release of
each links back to this document at a pinned commit, so the versions can be compared.

The document is written from the PHP end because that is the one whose adapters need the most
explanation — `$_SERVER`, sessions, `Set-Cookie`. The parts that are *not* PHP's business are
still protocol, and the two non-PHP SDKs are what found them: the RSS answer is not the same
in any of the three languages, and each says so rather than quietly reporting a different
number under the same field name.

## Why this exists at all

Worker mode boots a PHP application once and serves many requests from it. That needs a channel
the child can talk back on, and neither of the obvious candidates works:

- **FastCGI cannot carry it.** FastCGI is server-driven and half-duplex: the worker can only
  answer the request it was handed. It has no way to push a log line, a metric, or a "recycle me"
  notice, and worker mode is exactly the case where the worker needs to talk first.
- **goridge is a framing codec, not a protocol.** Adopting its 12-byte header saves the easy
  part while importing a versioning commitment to its wire format; adopting its semantics means
  becoming a RoadRunner clone.

So volucer models the same proven header shape and owns a message set.

## Transport

The channel is the child process's **stdin/stdout pipe** by default. That is portable, needs no
port per worker, and cannot exhaust sockets. `stderr` is *not* part of the protocol: it is free for
the worker to write to, and the supervisor drains it so the pipe buffer cannot fill and block the
child.

```
  volucer ──HELLO/REQUEST/CONTROL/PING/CALL──►  php worker  (stdin)
            ◄─HELLO_ACK/RESPONSE/BODY/RETURN ──  … ──LOG/METRIC/EVENT─  (stdout)
```

`transport = "socket"` moves the same frames onto a socket, because on Windows PHP's stream layer
takes ~8 ms median to return from a blocking read on a *pipe* and ~0.09 ms on a *socket*.
**Nothing in this document changes** — the frames, the handshake and the ordering are
identical; only the file descriptor they travel on differs.

The server picks the socket and tells the worker where it is, in `VOLUCER_WORKER_SOCKET`. That
variable carries either form, and the SDK decides from the prefix:

| value | transport |
| --- | --- |
| `127.0.0.1:34567` | loopback TCP, an ephemeral port the server bound |
| `unix:/run/volucer/worker.0.sock` | a unix socket, from the backend's `socket` key |

The `unix:` prefix is the same one the server's configuration uses for `external`, `attach` and
`spawn_cgi`, so it is one convention rather than a fourth. A unix socket is the Linux/macOS
recommendation when this transport is wanted at all: it removes the loopback hop, needs no port,
and has no Nagle/delayed-ACK interaction to disable.

A worker that ignores the variable reads `php://stdin`, which the socket transport has set to
end-of-file, and exits during its handshake. That is a **startup** failure and the server reports
it as one, naming `connect()` (or `transport = "pipe"`) as the fix — but it is worth knowing that
this is the failure a pinned, older SDK produces.

A **named pipe** is deliberately not offered here, unlike `spawn_cgi`'s `socket`: the protocol
needs the connection as a reader and a writer at once, and a Windows pipe's `OVERLAPPED` state is
per connection, so it cannot be duplicated into two halves.

The protocol is **symmetric**: the same codec reads what it wrote, so the PHP SDK mirrors this
document rather than inverting it.

## Frame format

Every frame is a 16-byte header followed by exactly `payload_len` payload bytes.

```
offset  size  field
0       4     payload_len        payload bytes, excluding this header
4       1     protocol_version   must be 1
5       1     message_type       1..=18, see below
6       2     flags              see below
8       4     request_id         0 = unsolicited / control
12      4     crc32c(payload)    CRC-32C, see below
```

All multi-byte integers are **little-endian**. Both ends are little-endian in practice
(x86-64, arm64) and the fields are read with fixed-size loads rather than byte-by-byte
accumulators; a big-endian host would lose a memcpy, never correctness.

The reference frame, in bytes, for `REQUEST` with `request_id = 1`, `payload_len = 2`:

```
02 00 00 00   payload_len = 2
01            protocol_version = 1
03            message_type = REQUEST
00 00         flags = 0
01 00 00 00   request_id = 1
aa d0 7b 29   crc32c("{}") = 0x297BD0AA
7b 7d         payload = "{}"
```

`HELLO` is the one frame whose payload is not the caller's: see [Handshake](#handshake-once-at-boot)
for the exact bytes it carries.

### Payload limits

| Limit | Value | Why |
| --- | --- | --- |
| `MAX_PAYLOAD_LEN` | 64 MiB | A corrupt `payload_len` must not make the reader allocate 4 GiB. Far above any legitimate frame, because bodies are chunked. |
| `MAX_BODY_CHUNK` | 64 KiB | Bounds the memory a single frame can demand and keeps a chunk far from the sanity limit. |

A frame declaring more than `MAX_PAYLOAD_LEN` is rejected **before** allocating.

## Message types

The numbering is part of the protocol. These values must never be reordered or reused.

| # | Name | Direction | Correlated | Carries |
| --- | --- | --- | --- | --- |
| 1 | `HELLO` | server → worker | no | Protocol version, for the handshake |
| 2 | `HELLO_ACK` | worker → server | no | `protocol_version`, `php_version`, `sapi`, `pid`, `runtime`, `no_checksum`, `stream_request_body`, `answers_ping`, `boot_id` (see below) |
| 3 | `REQUEST` | server → worker | yes | Request metadata (JSON). `remote_user` is present only when the server authenticated the request; `client_cert` (`{ subject, cn }`) only when a TLS listener verified a client certificate. The body follows in `BODY` frames. `body_len` is absent when the frame carries `STREAMED`, which is only sent to a worker that set `stream_request_body` in its `HELLO_ACK` |
| 4 | `RESPONSE` | worker → server | yes | Response head: `status`, `headers`, `body_len`. `body_len` is authoritative unless the frame carries `STREAMED`, which declares no length |
| 5 | `BODY` | either direction | yes | Raw bytes of the request or response body |
| 6 | `EVENT` | worker → server | no | Application-level telemetry. Currently traced and dropped |
| 7 | `LOG` | worker → server | no | One log record: `level`, `message`, `request_id` |
| 8 | `METRIC` | worker → server | no | One sample: `name`, `value`, `unit` |
| 9 | `CONTROL` | server → worker | no | `drain`, `shutdown`, `reload` or `report` |
| 10 | `CONTROL_ACK` | worker → server | no | Acknowledgement of a `CONTROL` |
| 11 | `END` | worker → server | yes | Terminal status: `app_status`, `peak_memory_bytes`, `duration_us`, `keep_alive` |
| 12 | `PING` | either direction | no | Keep-alive probe |
| 13 | `PONG` | either direction | no | Answer to `PING` |
| 14 | `ERROR` | either direction | no | `message`, `request_id`, `recoverable` |
| 15 | `CALL` | server → worker | yes | `method`, JSON params. A call to the *application*, asked while a request is in flight |
| 16 | `RETURN` | worker → server | yes | `ok`, and a JSON result or an error |
| 17 | `JOB` | server → worker | yes | `pipeline`, `id`, `task`, `headers`, `attempts`, `body_len`. The payload follows in `BODY` frames |
| 18 | `ACK` | worker → server | yes | `outcome` (`ack`, `requeue`, `reject`) and an optional `reason` |

An unknown type number is rejected rather than skipped: skipping it would silently misalign the
reader from the sender's expectations.

### Which types each side may receive

A worker handles `HELLO`, `REQUEST`, `JOB`, `PING`, `CONTROL` and `RETURN`, and acts on each. A worker
**originates** `CALL`, `ACK` and never receives one. It does not handle `RESPONSE`, `BODY`, `END`,
`HELLO_ACK`, `CONTROL_ACK`, `PONG` or `ERROR` — a server sending any of those is a protocol error,
and both the Rust codec and the PHP SDK refuse them rather than guessing. `LOG`, `METRIC` and `EVENT`
are absorbed and ignored wherever they appear, because a peer echoing telemetry back must not derail
the loop.

The server is the mirror image, and the asymmetry is the part that is easy to get backwards: it
**originates** `REQUEST`, `JOB`, `HELLO`, `CONTROL` and `PING`, **answers** `CALL` with a `RETURN`,
and treats a `CALL` arriving *at* it as a protocol error. The one sentence to remember is that a call
travels from the side that has a question to the side that has the answer, and in this protocol the
application is the side with the questions.

### Calls, and why they share this channel

A `CALL` is the **worker** asking the server for something — `kv.get`, `lock.acquire`, a metric the
server owns the registry for — and it travels on this channel rather than a socket of its own, for
two reasons: the channel is already open, and a second one would make the worker's liveness ambiguous
(closing this channel is the whole shutdown mechanism, see *Shutdown*).

The direction is forced rather than chosen. The server already has a complete way to ask a worker for
work, which is `REQUEST`; what it has no way to do is *answer* one. A call is the application reaching
for something the server holds, so the worker is the side that originates it and the server is the
side that answers — and the worker's own answer to its work remains the response.

The rule the server follows is one sentence: **while a request is in flight, a frame that is not part
of the response is a call.** `CONTROL`, `PING`, `LOG`, `METRIC` and `EVENT` already behaved that way;
`CALL` is another arm of the same dispatch on the server, where it is served rather than sent. Calls
must be answered even when they cannot be served — a `RETURN` carrying an error, never a dropped
frame — because dropping one leaves the worker blocked on a read that will not return until the
request's deadline kills it.

**A worker may only call while a request is in flight.** The server has one reader per worker, on the
lifetime exchange thread, and it is parked on `recv()` *between* requests — so a call made when the
worker is idle has no reader to answer it and would block until the request deadline. Both sides
enforce this: the SDK raises rather than hanging, and the server refuses a `CALL` whose id is not in
the call range it allocated.

In the other direction, work *arriving* for a worker (a job, a gRPC message) is a second *exchange*,
not a call, and is deliberately not part of this mechanism.

### Jobs, and why they are not requests

```
server  ──JOB (id, pipeline, task, headers, body_len)──►  worker
        ──BODY (id, chunk)*─────────────────────────────►
        ◄─ACK (id, outcome, reason?)────────────────────────
```

A job is a **separate exchange with its own frame type**, and the reason is the one thing a consumer
and a request handler must not share: **per-request state reset.** A worker serving HTTP requests is
expected to reset what the last request left behind — the SDK's adapters do it, and the CGI environment
they rebuild is what makes an application written for PHP-FPM work unchanged. A consumer is expected to
do the *opposite*: boot once, keep its connection pool, its container, its warm caches, and handle job
after job without re-running the bootstrap.

That difference cannot be expressed by a flag on `REQUEST` without making "is this a request or a job?"
a question each implementation answers for itself, which is how one of them gets it wrong. It is one
frame type, so a worker decides from the header before it touches any state.

`ACK` is the terminal frame and the only place in this protocol where a payload **decides something the
server does** rather than something it reports. The `outcome` field is one of three:

| `outcome` | The queue does | Why |
| --- | --- | --- |
| `ack` | Settles the reservation | The job is done |
| `requeue` | Negatively acknowledges, so the job is handed out again | Not done, and it should be retried |
| `reject` | **Settles the reservation without recording a failure** | Not done, and it must not come back |

`reject` is the arm worth reading twice. Nacking it would bring the job back for ever, and the server
imposes no retry count, no backoff and no dead-lettering — those stay the application's, because only
the application knows what a retry means for its own job. What makes the policy writable is that the
driver increments `attempts` on every
reservation, so an application that wants "give up after three" reads the number it is given rather than
keeping a counter of its own.

The frame also carries `peak_memory_bytes`, `keep_alive` and `duration_us`, which is a job's substitute
for the `END` a request has. Without them `[jobs.pool] memory_limit` and `max_jobs` would be settings
that parse and are read by nothing.

A job's `BODY` frames are raw bytes and are **not** parsed, exactly as a request's are not: the payload
belongs to the application, the server never serializes it, and the `body_len` in the head is what lets
a consumer size its read before a byte arrives.

The reservation is deliberately **not** the job id. The server holds the reservation and sends only the
job; `ACK` correlates by the frame's `request_id`, which is the same mechanism every other exchange in
this protocol uses. That is what keeps a worker whose lease expired from acknowledging the job that has
since been handed to somebody else — the server checks its own reservation, which the worker never saw.

### Correlation

`request_id` is meaningful for `REQUEST`, `RESPONSE`, `BODY`, `END`, `CALL`, `RETURN`, `JOB` and `ACK`.
Every other type is unsolicited and **must** carry `request_id = 0`.

Request ids are allocated by the server, start at **1**, and increment per request. **`0` is
reserved** and never used as a request id, so a correlation bug is visible instead of silently
matching. The counter wraps at `u32::MAX` back to 1, skipping 0. Requests are never multiplexed: a
worker serves one request at a time, so a demux table would buy nothing.

**Call ids are allocated downward from `u32::MAX`**, so the two ranges meet only after four billion
requests and a mix-up between a call and a request is a visible correlation failure rather than a
silent match — the same reasoning that reserved 0.

## Body framing

A body is zero or more `BODY` frames in the direction of travel, all sharing the request's id.
Two invariants apply, and a reader must enforce both:

1. **`body_len` is authoritative.** `REQUEST` declares the request body length in `body_len`;
   `RESPONSE` declares the response body length the same way. The receiver knows how much to
   expect before the first byte arrives, and a short body is *detected* rather than hanging.
2. **The last `BODY` frame carries `LAST`.** A cheap second check that catches a stream that has
   desynchronised in a way the length alone would not.

A body of zero length sends **no** `BODY` frames at all.

Both rules have a **streamed** exception, and it is opt-in in each direction. A response may omit
its length (below), and a request may arrive with none either — see
[A request whose length is not known](#a-request-whose-length-is-not-known). The exception is never
implied by a missing value; it is always a flag, because a zero `body_len` is a real and common
answer.

### A request whose length is not known

The mirror of a streamed response, and the reason `max_body` no longer has to be the size of
the machine.

A client that sends `Transfer-Encoding: chunked` — or simply has not finished sending when the
server starts reading — has no total to state, so the server cannot put one in the `REQUEST` head.
It therefore:

- **omits `body_len` from the head entirely** rather than sending `0`, because `0` already means
  "correctly empty" and a reader that confused the two would wait for frames that never come;
- sets `STREAMED` on the `REQUEST` frame, which is the only signal that the length is unknown;
- forwards each `BODY` frame as the client produces it, with **`LAST` as the only end signal**.

```
──REQUEST (id, method, uri, headers)───────────►   flags: STREAMED, no body_len
──BODY (id, <first bytes>)──────────────────────►
──BODY (id, <more bytes>)───────────────────────►
──BODY (id, "")─────────────────────────────────►   flags: LAST   ← the terminator
```

An empty streamed body still ends with an empty `LAST` frame. A reader that waited for a non-empty
one would hang until the pool killed the worker.

**Only a worker that asked for it is ever sent one.** The `HELLO_ACK` field `stream_request_body`
is the worker's answer, and a server that streamed to a worker which did not set it would break
every SDK that predates the field: such an SDK reads an absent `body_len` as `0`, concludes there is
nothing to read, and then takes the first `BODY` frame for the *response* to its own request. One
missing key would desynchronise every request, which is why the party that has to cope is the one
that advertises. A server that does not offer it — because it has not been upgraded, or because the
body was small enough to buffer — sends `body_len` as it always did.

**A CGI backend is never streamed to.** `php-cgi` and `php-fpm` read `CONTENT_LENGTH` from the
environment before touching `STDIN`, so a body of unknown length is not something they can be given.
Those backends keep the buffered path, unchanged.

### A response whose length is not known

A worker that generates its body as it goes — a CSV export, an SSE feed — cannot declare a
length. It sets `STREAMED` on its `RESPONSE` frame and declares `body_len: 0`:

```
◄─RESPONSE (id, status, headers, body_len = 0)   flags: STREAMED
◄─BODY (id, chunk)                                flags: —
◄─BODY (id, chunk)                                flags: —
◄─BODY (id, chunk)                                flags: LAST
◄─END (id, app_status, …)
```

For such a response:

- **`body_len` is not authoritative**, and must be `0`. A `STREAMED` frame that also declares a
  non-zero length is malformed: the sender and the reader disagree about the body's end signal,
  and resolving it by preferring either one produces a truncated body or a frame read as payload.
- **`LAST` is the only end signal.** `END` without a preceding `LAST` is a **truncation** and must
  be reported as one, not accepted as a short body. This is the invariant that replaces the length
  check, and it is the reason a streamed response can still be detected as incomplete.
- **`STREAMED` is a flag rather than "a zero `body_len` means unknown".** `body_len: 0` with the
  flag clear is a correctly empty body — a `204`, a `HEAD` — and a reader that took every zero as
  "stream me bytes" would consume the next request's frames as this response's body. The same
  reasoning the `NO_CHECKSUM` flag documents: a value that already means something cannot also
  mean "absent".

A server that asked for a stream but is answered with a declared length reads it as an ordinary
buffered response. Which shape a response takes belongs to the worker, so a worker may serve both
kinds and a client never has to know in advance which it will get.

**The reverse also holds: a server that asked for nothing may be answered with a stream.** A worker
does not know which front-end is behind it, and the FastCGI one relays whole records rather than a
`hyper` body — so a `STREAMED` head to a buffered request is legal, and the server reads it in full
and answers with it. What changes is only the end signal: `LAST` is checked instead of the length.
Refusing would make one deployment's front-end decide whether an application's response is legal.

What the server does with a stream is a **policy**, not a protocol rule, and it is the same policy
the FastCGI backends obey (`Relay`):

| Head | What happens |
| --- | --- |
| 2xx, no `Content-Length`, no `X-Sendfile` | Relayed: head to the client first, then each chunk as it arrives |
| Anything else | Collected whole and answered as an ordinary response |

So a non-2xx, an `X-Sendfile` instruction or a measured body behaves exactly as it did before
streaming existed, and `stream_threshold = "0"` turns the whole feature off. **A streamed
response is never compressed** and never carries a `Content-Length` — both need the whole body,
which is the thing that does not exist yet.

A worker that streams is expected to forward each chunk as it is produced. **A buffered runtime can
still stream** — it just emits one `BODY` frame, which is correct rather than wasteful — so
`STREAMED` is a statement about the body's *length*, never a promise of many frames.

Bodies are never JSON. Base64 inside JSON inflates an upload by a third and makes the runtime do
work per byte on the hot path, so bytes travel as bytes.

## Flags

| Bit | Name | Meaning |
| --- | --- | --- |
| `0x0001` | `COMPRESSED` | Reserved. No codec is negotiated in v1, so a frame carrying this bit is **rejected** rather than misread |
| `0x0002` | `CHUNKED` | The payload is one chunk of a larger logical message |
| `0x0004` | `LAST` | This is the last chunk of a logical message |
| `0x0008` | `ERROR` | The sender is reporting a failure |
| `0x0010` | `NO_CHECKSUM` | The `crc32c` field is **not** a checksum and must not be verified. Only legal once the handshake has agreed to it |
| `0x0020` | `STREAMED` | The body's length is not declared, and `LAST` is its only end signal. On `RESPONSE` (a generated body) or `REQUEST` (a body still arriving from the client). See [Body framing](#body-framing) |

`NO_CHECKSUM` is a **flag rather than a zero checksum**, and the reason is that zero is already
a real checksum: `crc32c("") == 0`, which every empty-payload frame carries. Using the value
itself as the sentinel would make a correctly-checksummed `HELLO` or `END` indistinguishable from
an unchecked frame, and would let corruption of the checksum field — the one field whose value
must never decide whether it is verified — silently disable the check. The field is still
written, as zero, so the header stays 16 bytes.

## Checksum

The header carries **CRC-32C (Castagnoli)**: polynomial `0x82F6_3B78`, reflected, initial and
final value `!0`. This is the "crc32c" algorithm, *not* the "crc32b" one that zlib and PHP's
plain `crc32()` use.

The check value is the standard one:

```
crc32c("123456789") == 0xE3069283
crc32c("")          == 0x00000000
```

The same value is what `hash('crc32c', '123456789')` produces in PHP, which is why the PHP SDK can
use the built-in hash rather than reimplementing the polynomial.

The checksum detects truncated and garbled frames. A mismatch means framing has already
desynchronised, so the stream is unrecoverable and the worker must be discarded.

### Turning it off

The checksum walks every payload byte, so on a 12 KB page it costs about as much as 12 KB of
`memcpy` — which is to say, on a request that spends most of its time inside the application, not
much. It is nevertheless the largest single item on the *framing* path, and it is the one part of
the protocol that is pure overhead when the transport is a pipe between two processes on one
machine. So it is optional, and negotiated:

- The server may set `no_checksum: true` in its `HELLO`, which is an **offer**. If it does not,
  nothing changes: the worker keeps checksumming and the server keeps verifying.
- The worker **answers** with `no_checksum` in its `HELLO_ACK`, `true` only if it understood the
  field and agrees to the offer. An SDK that predates the field omits it, which decodes as
  `false`, and the pair stays checked.
- Only when both said `true` does either end stop hashing — the server after reading the ack, the
  worker after sending it. Every frame from then on carries `NO_CHECKSUM` and a zero checksum
  field.

Three properties are deliberate:

1. **The handshake is always checksummed.** The agreement is carried *in* frames, so the frames
   that carry it must themselves be verified; otherwise a corrupt `HELLO_ACK` could claim
   agreement that was never given. The `HELLO` and `HELLO_ACK` are therefore written with real
   checksums even when both ends are about to stop computing them.
2. **A sender cannot turn the check off by itself.** A frame claiming `NO_CHECKSUM` on an end
   that never agreed is a protocol violation, not a quiet acceptance, and is refused as such. The
   flag is the writer's claim; believing it is the reader's decision.
3. **A frame that says it is checksummed still is.** The policy relaxes the check only for frames
   that opt out, so a mixed stream is verified wherever it can be.

What is lost is exactly what the checksum detects on unchecked frames: a bit-flip in the payload
of a frame that declared no checksum is not detected, and the corrupt bytes are passed to the
application or the client. On a pipe between two processes on one machine that is a remote
possibility — and a deliberate trade, not an oversight.

## Exchange sequences

### Handshake, once at boot

```
server  ──HELLO (version)──────────────────►  worker
        ◄─HELLO_ACK (version, php, sapi, pid)─
```

The worker's `protocol_version` is checked **here**, at boot, not on the first request: a
mismatched SDK is a configuration problem and should look like one.

`runtime` identifies the implementation and the **build** it is running, as
`volucer-worker-php/7c6945f`. The build is not the protocol version: the protocol is `1` and moves only
when the wire format does, while the build names one particular checkout or release of the SDK. A server
that does not care about the field ignores it, since it is a free-form string; a server that does can
report which SDK build a worker is running without shelling into the host.

A worker reports `unknown` when nothing can tell it what it is — a bare `php worker.php` with no Composer
around it. That is a diagnostic gap, not an error, and a server must not treat it as one.

The field is deliberately reused rather than added. A new field would be a change to the wire
format and would require a protocol version bump — a breaking change to discover a string that
the message already had room for.

### `stream_request_body`, and why the worker decides

`request_timeout` bounds a *worker*, and a body still arriving from the client is not the
worker's time. So the server offers to forward the body as it arrives instead of buffering it, and
the worker answers with `stream_request_body: true` in its `HELLO_ACK` when it can read a body of
unknown length.

**The capability is advertised by the worker, not offered by the server**, and the direction
matters. An SDK that predates the field decodes it as `false`, keeps receiving `body_len` in every
`REQUEST`, and behaves exactly as it did. A server that streamed anyway would send a head with no
`body_len`, which that SDK reads as `0` — it would conclude there is nothing to read and then take
the first `BODY` frame for the *response* to its own request, desynchronising every subsequent
request. The party that has to cope is the party that advertises.

A pool answers "yes" only when **every** slot agreed, because a body can only be drained once: a
caller that fell back to buffering after half the body had gone to a worker that turned out not to
understand it would have nothing left to send.

### `answers_ping`, and the one field a server must not test by trying

A worker that can answer a `PING` says so in its `HELLO_ACK`. The server pings only then, and
`idle_ping` does nothing until some worker has claimed it — see *Health* below for the whole
argument.

This is the one capability where a probe is not merely wasteful but destructive: an unknown frame
type is a protocol error, not something a worker may skip, so a server that sent a `PING` to find out
would kill the worker it asked. An SDK that predates the field decodes it as `false` and is simply
never pinged, which is exactly what it did before the field existed.

### `boot_id`, and how a deploy becomes observable

A worker reports which **master boot** it inherited, as unix milliseconds, in `boot_id`. `0` means
unknown — an SDK that predates the field.

The field exists because of what a deploy actually changes. An attached or forked worker is a copy
of its master: it inherits the loaded classes and the OPcache segment, so a replacement child runs
**the same code** as the one it replaced. Restarting children therefore deploys nothing, and `pid`
cannot tell you whether anything happened — a pid turns over on every recycle, including recycles
that loaded no new code at all.

`boot_id` is *ordered* rather than opaque, and that is what makes a half-finished hand-over
describable instead of guessable:

- a slot whose value **changed** since the last sweep is running a new master;
- a slot whose value is **lower than the highest in its own pool** has not migrated yet, and the
  pool is mid-hand-over;
- a slot reporting `0` cannot be judged, and is reported as unknown rather than as the oldest.

All three answers come from one comparable number, which is why this is a timestamp and not a uuid:
a uuid would say "different" but never "older".

**Absent means unknown, and unknown is not zero.** Treating `0` as a boot time would make every
worker on an older SDK look like the oldest in the pool, so a deployment that had never been
restarted would read as one that had. The direction is the same one `stream_request_body` and
`answers_ping` follow: the party that has to cope is the party that advertises.

### Serving a request

```
server  ──REQUEST (id, metadata, body_len)─►  worker
        ──BODY (id, chunk)*────────────────►
        ◄─RESPONSE (id, status, headers, body_len)─
        ◄─BODY (id, chunk)*, last flagged LAST─────
        ◄─END (id, app_status, rss, duration)──────
```

When the body is streamed, the `REQUEST` carries no `body_len` and sets `STREAMED`, and the frames
follow as the client produces them:

```
server  ──REQUEST (id, metadata)─►  worker      flags: STREAMED
        ──BODY (id, chunk)*──────►
        ──BODY (id, "")──────────►              flags: LAST
        ◄─RESPONSE …───────────────────────────
```

`app_status` in `END` is the **application's** exit status and is **not** the HTTP status. A
worker that throws can report `app_status = 1` while the response head still carries
`status = 500`. Conflating the two is how a protocol ends up unable to express a failed request
that produced a valid error page.

`END` also carries `peak_memory_bytes`, so the supervisor can recycle a worker on an RSS
threshold — the same idea as RoadRunner's `max_worker_memory` — and `keep_alive`. A worker that
handled a fatal error reports `keep_alive = false` and is replaced instead of reused.

### What a form body is, and what the server does not do with it

`body_len` in `REQUEST` is authoritative: the server frames exactly that many bytes and the worker
reads exactly that many. **The server does not parse the body.** It never looks at `Content-Type`,
never splits a boundary and never writes a file — which is what keeps this a transport rather than a
second PHP.

A worker's SDK therefore receives a multipart body as opaque `BODY` frames, and parses them itself if
it wants `$_POST` and `$_FILES`. The PHP SDK does, incrementally: it consumes each frame as it
arrives and writes a file part straight to its temporary file, so peak memory is the largest text
field rather than the body. That is a property of the SDK, not of the protocol, and another
language's SDK is free to hand the same frames to a framework that parses them.

Two consequences are worth stating because they are easy to get wrong when writing an SDK:

- **`body_len` lets a worker decide *before* reading a byte.** There is no "the body has ended" signal
  other than the length being reached, and a `BODY` flagged `LAST` before it means the framing and
  the declared length disagree — which is worth failing on, because the rest of the stream cannot be
  trusted after that.
- **Nothing tells the worker how big the upload is *allowed* to be.** The server enforces
  `server.max_body` by refusing the request with a 413 before a `REQUEST` frame is ever
  written, so a worker never sees an oversized body. A worker's own `upload_max_filesize` and
  `post_max_size` are a second, narrower limit it applies to what it did receive.

### gRPC calls, over the same exchange

A gRPC call is delivered as an ordinary `REQUEST`, and this is a decision rather than a shortcut:
**the server never parses a gRPC message**, so a call is a request whose
body happens to be length-delimited framed messages instead of a form. Reusing `REQUEST` is what
makes that true rather than merely claimed — there is no second exchange to teach about framing, and
the one-request-in-flight invariant is untouched, because a gRPC call *is* the request in flight.

What tells the two apart is `content-type`, on **both** sides, and this is the one convention that has
to be shared: a worker identifies a call by the media type of the request it just read, exactly as the
server did before delivering it. `HELLO_ACK`'s `runtime` field is where a worker says which protocol
implementation it is, which is what makes a mixed deployment diagnosable.

```
server  ──REQUEST (content-type: application/grpc+proto, body = framed messages)─►  worker
        ◄─RESPONSE (status = 200, headers: grpc-status, [grpc-message], body_len)──
        ◄─BODY (the application's framed reply), LAST──────────────────────────────
        ◄─END──────────────────────────────────────────────────────────────────────
```

Three things about that are protocol rather than application:

- **The status is `200`, and the outcome is a header.** gRPC reports every outcome in the *trailer
  section*, so the server moves `grpc-status` and `grpc-message` out of the `RESPONSE` head and into the
  trailers it constructs. The worker protocol has no trailer concept and does not need one: this is the
  only place a header becomes something else, and it is stated here because a reader of this document
  who expects the header verbatim would be right about every other field.
- **A missing `grpc-status` is not success.** The server reports `INTERNAL`, because gRPC defines an
  absent status as a protocol error and the alternative reading is that a failed call succeeded.
- **`UNIMPLEMENTED` (12) is a normal answer, not an error.** A method the application does not
  implement is one it is entitled to refuse, and the worker says so by naming that status rather than
  by failing the request. `RESPONSE`'s `status` field is still `200` — the HTTP status is not where a
  gRPC outcome lives, and putting a non-200 there is a bug the server reports as `INTERNAL` rather than
  forwarding.

`peak_memory_bytes` is **per request, not per process**, and the protocol says so because the two
behave differently. PHP's `memory_get_peak_usage(true)` is a high-water mark that begins at
process start and never falls, so reporting it raw would mean a worker that peaked once — during
bootstrap, or during one large request — reports a figure above the configured limit on *every*
request thereafter, and is recycled after each one. The SDK reads the figure and then calls
`memory_reset_peak_usage()` (PHP 8.2+, the supported floor; below it the function is absent and the
figure stays monotonic, which is the old behaviour rather than a failure), so the number describes
the request that just finished. A worker implementation that does not reset is free to report a cumulative
figure — the server acts on whatever it is told — but it will be recycled more eagerly.

### Control

```
server  ──CONTROL (drain|shutdown|reload|report)─►  worker
        ◄─CONTROL_ACK──────────────────────────────
```

### Health

```
either  ──PING──►  other
        ◄─PONG───
```

`PING` is unsolicited — it carries no request id — so it can never be confused with a response, and
it is legal in a quiet window on an otherwise idle connection.

**Only a worker that advertises `answers_ping` in its `HELLO_ACK` is ever pinged.** The rule and its
direction are the same as `stream_request_body`'s, and the reason is sharper: a worker that does not
understand `PING` does not ignore it. Skipping an unknown frame would silently misalign its reader,
so the correct behaviour — and the one every SDK here implements — is to treat it as a protocol
error and exit. A server that discovered the capability by sending one would therefore kill every
worker it asked, learn the answer by destroying the pool, and repeat that on every idle period. The
party that has to cope is the party that advertises.

#### Why the server pings at all

A worker's read can carry a deadline — PHP's `default_socket_timeout` is 60 s and is captured when
the stream is created, and any runtime may set its own. A deadline that lands on an **idle** read
returns the same thing as the peer closing the channel, and an SDK that does not ask which it was
ends the worker. Measured on one that did not: a pool left quiet past the deadline lost every slot
at the first request after the gap.

`idle_ping` on a backend is the server-side defence, and it is **off by default** (`0` means
never) because it is only correct for a worker that answers. The fix belongs in the SDK — a worker
should ask whether an empty read was a timeout — and is the better answer; this is what protects a
deployment whose worker has not taken it.

A sweep pings only slots a request is not holding, and only ones that have been idle since the
previous sweep. A `PONG` that does not arrive switches the keepalive **off for the whole pool** and
logs it once: from the failure alone a worker that is hung and one that cannot speak `PING` are
indistinguishable, so the safe response is to stop pinging and leave the workers exactly as they
were rather than to replace them every period.

### A call, while a request is in flight

```
server  ──CALL (method, params)────────────────────►  worker
        ◄─RETURN (ok, result | error)────────────────
```

A `CALL` may only arrive **during** a request, because that is when a worker is reading: between
requests the server's exchange thread is parked on its work channel and nothing drains the pipe.
A worker answers with `RETURN` in both cases, including when it cannot serve the method — a dropped
call leaves the server waiting until its deadline, and a deadline is a kill.

`CALL` and `RETURN` are correlated, and their ids come from the opposite end of the range to
request ids, so a call mistaken for a request is a visible correlation failure.

### What a call's params carry

The `name` is `"<namespace>.<verb>"` — `"lock.acquire"`, `"workers.list"` — with one exception that
matters to anyone writing a client: a **`kv` call is three-part**, `"kv.<storage>.<verb>"`, because
the deployment chooses the storage names and the store is a capability rather than a setting. A
client that builds `"kv.get"` gets a refusal naming the storages it may actually reach.

`params` is an object, and **bytes in it are base64**. Which fields those are is decided by the
namespace, because the JSON codec cannot carry a byte above `0x7f` and an application that caches
a compressed blob, locks on a hashed resource name or queues a serialized job has such bytes
constantly:

| Method | Field | Encoding |
|---|---|---|
| `kv.<storage>.get` / `.set` / `.setIfAbsent` / `.has` / `.delete` / `.ttl` | `key` | base64 |
| `kv.<storage>.set` / `.setIfAbsent` | `value` | base64 |
| `kv.<storage>.getMultiple` | `keys` | a list of base64 strings |
| `kv.<storage>.getMultiple` | the answer's `values` | a list of base64 strings, **positional** and the same length as `keys`, with `null` for a miss |
| `kv.<storage>.setMultiple` | `values` | an object, base64 key → base64 value |
| `kv.<storage>.setMultiple` | `ttl` | a whole number of **seconds** |
| `jobs.push` | `payload` | base64, optional |
| `lock.acquire` / `.release` / … | `resource` | plain text — a lock's name is a name, not bytes |
| `lock.*` | `ttl`, `wait` | whole numbers of **microseconds** |

Everything else is ordinary JSON. A plain-text value where base64 is expected is not reliably
caught: `"greeting"` is well-formed base64 and decodes to six bytes of noise, so a client that
forgot to encode looks like a client storing a strange key rather than a client with a bug. `"a"`
is refused, because its length is not a multiple of four — which is the mistake a test that only
pins framing will make, and the one reason this table exists.

The two `ttl` units differ and are worth stating twice: a KV TTL is **seconds**, a lock lease and
wait are **microseconds**. Copying one into the other produces a lock held for a month or a cache
entry that expires before the response is written.

A lock's `resource` is plain text and is the one string here that is a *name*, so it is read as one.
Everything else that a client thinks of as a string but the server treats as bytes goes through
base64.

Results are **objects** rather than bare values — `{"value": …}`, `{"present": true}`,
`{"acquired": false, "id": null}` — so a field can be added without breaking a client reading the
one it already knows. A client must not treat "the field is absent" as "the operation failed":
`acquired: false` is a *successful* `lock.acquire`, because contention is an answer and not an
error.

### A call over `[rpc]`, for an application that has no channel

Everything above describes a call travelling on a worker's channel. A **FastCGI application has no
channel**: it exists for the duration of one request, the server drives it, and it can only answer
the frame it was handed. The same namespaces are therefore also served on a socket the application
*dials* — `[rpc]` in the configuration — and the frames are identical, so a codec written for one
transport speaks the other unchanged.

Three things differ, and each is a consequence of the process being recreated per request:

- **There is no handshake.** `HELLO`/`HELLO_ACK` would be paid for on every request of a process
  that lives for one. Version, checksum policy and identity are therefore settled per connection by
  the frames themselves, and every frame is checksummed because nothing negotiated it away.
- **Each `CALL` carries a `token`.** One listener serves every backend that grants services, so
  "who is calling?" has no answer in the topology the way it does for a worker's own channel. The
  token is the answer, it travels in the call (`Call::token`), and it is judged per call — which is
  also why a grant withdrawn by a reload takes effect on the next call rather than at the next
  reconnect. A call with no token, and a call with a token no backend was issued, are *different*
  refusals: the first is a backend granted nothing, the second is an application reading the wrong
  variable, and they are fixed in different files.
- **A call may fail before it is sent.** A deployment that granted a backend nothing hands it no
  address at all, so the client has a failure mode a worker never has and must report it as its
  own rather than as the server's.

The listener accepts `CALL` and `PING` and nothing else. Any other frame type is answered with a
`RETURN` naming it rather than dropped, for the reason a worker answers a call it cannot serve: a
caller waiting for an answer that never arrives is a request hanging until the runtime kills it.

**The deadline is the client's.** `[rpc].call_timeout` (default `"10s"`) governs how long the
server will spend *writing* an answer; it does not bound how long a caller waits for a
`lock.acquire` that was asked to wait. A client therefore needs a read deadline of its own, and it
should be at least as long as the longest wait it intends to request.

### Telemetry, at any time

`LOG`, `METRIC` and `EVENT` may arrive **during** any of the above, always with `request_id = 0`.
A reader must absorb them rather than fail the exchange: a log line arriving in the middle of a
response is normal, not a protocol error. Records seen while a request is in flight are also
attached to that request's response.

An unreadable `LOG` or `METRIC` payload is logged and dropped; it is never worth failing a
request over. An unreadable payload on a correlated frame *is* an error.

`ERROR` carries `recoverable`. A recoverable error is a warning and the exchange continues; a
non-recoverable one fails the request but leaves the stream aligned and usable.

## Stream ends

- A stream that ends **before the first byte of a header** is a clean close.
- A stream that ends **part-way through a header or payload** is an error. Treating it as a clean
  close would hide a truncated frame.

## Errors and their consequences

The distinction that matters is between a *framing* failure and a *message* failure.

| | Fatal (stream is unusable) | Not fatal (stream stays usable) |
| --- | --- | --- |
| | unsupported version, unknown message type, unexpected message type, truncated frame or header, checksum mismatch, invalid UTF-8, invalid JSON, payload too large, I/O error, closed, timeout | wrong request id, remote (application) error |

A wrong request id or a remote error leaves the stream aligned, so the worker is worth keeping.
Everything else means the reader can no longer trust its position in the stream.

## Two rules that prevent the classic bugs

1. **Worker stdout *is* the protocol channel.** The SDK must rebind PHP's own output — `echo`,
   warnings, notices — away from stdout, or application output corrupts the framing. The SDK
   **captures** rather than bans it: `ob_start()` per request collects `echo` and template
   output (and turns it into the response body when the handler returns null), `ini_set('display_errors', 'stderr')`
   sends warnings to stderr, and `emitLog`/`emitMetric` are the supported way to speak outside a
   request. See `src/Worker.php` in `sailantis/volucer-php-sdk`.

   **A consumer captures too, and forwards what it captured as a `LOG`.** The rule is the same rule —
   an unbuffered write to stdout lands inside a frame whatever the worker is doing — and only the
   destination differs: a job has no response body for the bytes to become, so they go to the server's
   log instead of to a client. A consumer that skipped the capture because "there is no response" would
   be a consumer that corrupts its own stream the first time somebody left a `var_dump` in.
2. **Graceful shutdown by construction.** Closing the child's stdin makes the worker's read
   return EOF and `waitRequest()` return `false`; the worker exits on its own. Only after a grace
   period does the supervisor kill it. There is no signal to catch and no flag to poll, which is
   why the server never has to ask twice.

Both rules are implemented in the PHP SDK (`sailantis/volucer-php-sdk`) and tested against a
real PHP process by `crates/volucer-worker/tests/php_worker.rs`, which drives a live
`php worker.php` over pipes.

## The SAPI services a worker has to supply itself

A worker is not a SAPI, so the things PHP normally does before the script runs are missing. Two are
obvious and the SDK handles them — the request body must not be read from `php://input`, and
`$_POST`/`$_COOKIE` are not populated. The third is easy to miss and is recorded here because the
server side cannot detect it:

**Sessions are half a CGI service.** PHP starts a session from the request's `Cookie` header and
writes the cookie naming it into the response headers. Over a pipe neither happens, so a worker that
wants sessions must read the id in and write the `Set-Cookie` out itself.

The half that is easy to get wrong is the second one. A worker's SAPI does not deliver headers at
all — under `cli`, `header()`, `setcookie()` and `headers_list()` are all no-ops — so the cookie has
to be built by the adapter and carried to the client on the response. PHP's own attempt is not
merely redundant, it is invisible, which makes the failure silent: the session is created, the
worker logs nothing, and the id never reaches the client.

The session id also has to be reset between requests. `session_id()` outlives the request in a
long-lived process, so a client arriving with no cookie would otherwise inherit the previous
client's session from the process rather than from its own request.

**The SDK implements this, and an adapter should not reimplement it.** `Volucer\Session` in
`sailantis/volucer-worker` does both halves: `begin($request)` before the application runs, then
`applyTo($response)` to end the request and put the `Set-Cookie` on the result. The two are fused
into one call on purpose — reading the id after ending the session yields `''`, so a caller that
does them in the wrong order drops the cookie *silently*, which is precisely the failure this
section is about. An adapter whose response is not a `Volucer\Response` (PSR-7, a framework's own
object) takes `cookie()` and ends with `end()` instead.

It is a worker-only concern. Under a normal SAPI, `session_start()` already does all of it.

Nothing in this section is PHP-specific in *shape* — another runtime's SDK faces the same two
halves. Python and Ruby sidestep it entirely, because their frameworks emit `Set-Cookie` as an
ordinary response header and the SDKs carry response headers; the problem exists here because a
SAPI is missing, not because the protocol is.

## The server's side of the contract

Everything above is the wire format. This section is the policy the server applies on top of it,
because a worker cannot enforce any of it and an application author needs to know what to expect —
`crates/volucer-server/src/worker_pool/` is the implementation.

**When a worker is replaced.** A worker is not replaced because it failed a request; it is
replaced on exactly three signals, all of which come from the worker itself or from
configuration:

| Signal | Meaning |
| --- | --- |
| `keep_alive = false` in `END` | The application asked to be recycled (`Worker::recycle()`) |
| `keep_alive = false` in `ACK` | The same, for a consumer |
| `max_requests` reached | The configured request count for one worker |
| `max_jobs` reached | The configured **job** count for one consumer — the same threshold under the name that is true for a jobs pool |
| `peak_memory_bytes` above `memory_limit` | The worker's own report of its peak RSS for the request just finished, or for the job just handled |

The replacement is invisible to the request that triggered it: the response is returned, and the
next request lands on a freshly booted worker. The pool's size does not change — `pick_slot`
replaces a worker that died in place rather than shrinking.

**When a worker is discarded.** A fatal protocol failure (see the table above) means the stream
can no longer be trusted, so the worker is killed and replaced rather than reused. A wrong
request id or a remote error does not: those leave the stream aligned.

**A failed request is not retried.** This is the one place the worker backend deliberately differs
from the FastCGI backends, and it is a correctness point rather than a simplification. There, a
transport error proves the request never reached the application, so replaying it is safe. Here a
failure can happen *after* the application ran and produced side effects, and a frame the server
did not finish reading is not evidence that nothing happened. Replaying a `POST` because its
response was malformed would make the application run twice, so the error is reported instead.

**Every wait has a deadline, and the deadline is a kill.** A pipe read has no portable timeout, so
each exchange runs on a thread the pool is free to stop waiting on; the worker is killed to make
the pending read return. That is also why a recycled worker's pipes are not reused after a
timeout — the reader may still be inside a read.

**A job's deadline kills too, and that asymmetry with a call is not an oversight.** A `JOB` exchange has
a response to lose in exactly the way a request does — the consumer is either running the job or it is
not — so a missed deadline is the same evidence a request's is: the consumer is gone or wedged, and it is
replaced. The difference from a request is what happens to the *work*: the reservation outlives the
consumer, so the job is handed out again when its lease expires rather than being lost. That is why the
lease has to be longer than a job takes, and why it is the one setting `volucer.example.toml` warns
about.

**A call outlives a request, so a call's timeout is not a kill.** A `CALL` runs on the same
exchange thread as the request that is in flight, which means the request's deadline covers it —
and the pool's answer to a missed deadline is to kill the worker. For a request that is correct:
the response is lost and the application may have run it, so the worker is discarded rather than
reused (above). For a call it is not, because a call has no response to lose in that sense and does
have *state* to lose: a worker killed inside `lock.acquire` leaves the server unable to say whether
the lock was taken, and that is the ambiguity the lock API already refuses to paper over. So a call
carries its own deadline, enforced **inside** the handler rather than by the exchange thread, and a
call that runs out of time is reported as a failed call with unknown state and the worker is kept.
The request it was serving then fails on its own deadline if the delay was enough to matter, which
is the correct division: the request's deadline governs the *request*, not the calls made during
it.

**Recycling and telemetry.** `LOG` and `METRIC` records that arrive while a request is in flight
are attached to that request's response *and* kept on the channel, so a caller can see either the
per-request view or everything the worker has ever said. The server renders a request's records
into the response's `stderr`, which a front-end already forwards to its own error log.

**Shutdown.** The server sends `CONTROL drain`, then closes the worker's stdin. The `CONTROL_ACK`
is not awaited: the frame is already in the pipe buffer when the pipe closes, so the worker sees
both signals in order. If the worker has not exited after a grace period it is killed, and a
lifecycle guard (a job object on Windows, a process group on Unix) reaps anything left if the
server itself dies.

## Versioning

`protocol_version` is `1`. The reader rejects any other value rather than guessing, so a future
version is an explicit negotiation rather than a silent misinterpretation.

Payloads are **JSON** in version 1, behind a codec boundary in both implementations. The header,
checksum and framing are payload-agnostic by construction, so a future msgpack codec (if
profiling ever justifies one) changes no framing. Bodies are the exception and are always raw
bytes.

Field names in the JSON payloads are part of the protocol: the SDK implements the same objects, so
renaming a field is a protocol change. **Adding an optional field is not** — a reader that does not
know it ignores it, which is why `HelloAck::runtime` and the call metadata can be added without a
version bump.

`CALL` and `RETURN` were added as types 15 and 16 in the same way: a new *number* in an existing
range, not a new framing. `JOB` and `ACK` followed as 17 and 18. That was only safe because nothing was
released — an SDK that does not
know a type number refuses it as fatal rather than skipping it (see *Errors and their
consequences*), so adding a type after a release would have required upgrading every worker before
the server that talks to it. The rule for the future is therefore: with deployed workers, a new
type number needs the handshake to advertise it and the server to send only what a worker has
agreed to.
