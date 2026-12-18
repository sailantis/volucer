use crate::pool::slot::{Mode, Slot, WarmClient};
use std::net::TcpListener;
use std::process::Command;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
use volucer_fcgi::AsyncClient;
use volucer_fcgi::{Client, Endpoint, Request};

/// Take the connection the requested mode can drive, **wherever it is in the list**.
///
/// A slot with `children = n` holds up to `n` connections and each is tagged with the mode of
/// the request that left it, so a mixed list is the ordinary case rather than a curiosity: one
/// blocking request and one awaited request leave `[Blocking, Awaited]`. Popping the last entry
/// and checking its mode would discard a live connection — closing its child — and report
/// nothing available even though a usable one sat in front of it, which is a reconnect *and* a
/// closed child on every alternation.
///
/// **Both orders are asserted**, because "search" and "pop" agree on the order where the wanted
/// connection happens to be last. Only the other order distinguishes them, so it is the one that
/// fails against the old `pop()`.
///
/// The connections are real: a scripted FastCGI server on loopback answers one request each, so
/// both entries are `is_reusable()` — which is a precondition of the list surviving
/// `take_warm`'s `retain`, and therefore part of what is being tested rather than scaffolding.
#[cfg(unix)]
#[test]
fn take_warm_finds_a_matching_connection_anywhere_in_the_list() {
    use volucer_fcgi::{read_record, write_records, EndRequest, RecordType, REQUEST_ID};

    /// One connection's worth of server: read a request, answer it, keep the connection open.
    ///
    /// Reads until the `PARAMS` and `STDIN` terminators rather than a fixed number of records:
    /// the count depends on how the parameters happen to be split, and an empty body means the
    /// `STDIN` terminator follows `PARAMS` immediately. Counting a fixed number is how this
    /// fixture hung the first time it ran — see `append_records` for the shape it must match.
    fn serve_one(mut stream: volucer_fcgi::Stream) {
        let (mut params_done, mut stdin_done) = (false, false);
        while !(params_done && stdin_done) {
            match read_record(&mut stream) {
                Ok(Some(record)) => {
                    // A terminator is an empty record of a stream type; there is no LAST flag
                    // in this protocol, so emptiness *is* the signal.
                    let terminator = record.content.is_empty();
                    match record.header.record_type {
                        RecordType::Params => params_done |= terminator,
                        RecordType::Stdin => stdin_done |= terminator,
                        _ => {}
                    }
                }
                _ => return,
            }
        }
        let body = b"Status: 200 OK\r\nContent-Type: text/plain\r\n\r\nWARM";
        if write_records(&mut stream, RecordType::Stdout, REQUEST_ID, body, true).is_err() {
            return;
        }
        let end = EndRequest::complete();
        let _ = write_records(
            &mut stream,
            RecordType::EndRequest,
            REQUEST_ID,
            &end.encode(),
            false,
        );
        // Held open so the client's view of the connection stays valid.
        std::thread::sleep(Duration::from_secs(5));
    }

    /// A listener that answers exactly `count` connections, one thread each.
    ///
    /// A thread per connection rather than a loop, because a warm connection is *held open*:
    /// a serial accept loop would make the second connection wait for the first to be dropped,
    /// and building a two-connection fixture would then deadlock against itself.
    fn scripted_server(count: usize) -> (Endpoint, Vec<std::thread::JoinHandle<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a scripted FastCGI server");
        let address = listener.local_addr().expect("address");
        let mut handles = Vec::with_capacity(count);
        for _ in 0..count {
            let listener = listener
                .try_clone()
                .expect("clone the scripted server's listener");
            handles.push(std::thread::spawn(move || {
                if let Ok((stream, _)) = listener.accept() {
                    serve_one(volucer_fcgi::Stream::Tcp(stream));
                }
            }));
        }
        (Endpoint::Tcp(address.to_string()), handles)
    }

    fn a_request() -> Request {
        Request {
            params: vec![(b"REQUEST_METHOD".to_vec(), b"GET".to_vec())],
            body: Vec::new(),
            keep_conn: true,
            websocket: None,
        }
    }

    /// A warm blocking client: one request answered with keep-alive, which is what makes
    /// `is_reusable()` true.
    fn warm_blocking(endpoint: &Endpoint) -> WarmClient {
        let mut client = Client::connect(endpoint, Some(Duration::from_secs(5)))
            .expect("connect a blocking client");
        client
            .request(&a_request())
            .expect("the scripted server answers");
        assert!(client.is_reusable(), "the connection must be warm");
        WarmClient::Blocking(client)
    }

    /// The same, on the runtime's client.
    fn warm_awaited(runtime: &tokio::runtime::Runtime, endpoint: &Endpoint) -> WarmClient {
        let mut client = {
            let _inside = runtime.enter();
            let stream = endpoint
                .connect(Some(Duration::from_secs(5)))
                .expect("connect a blocking socket");
            let adopted = volucer_fcgi::adopt(&stream).expect("adopt the socket");
            AsyncClient::from_stream(adopted)
        };
        runtime
            .block_on(client.request(&a_request()))
            .expect("the scripted server answers");
        assert!(client.is_reusable(), "the connection must be warm");
        WarmClient::Awaited(client)
    }

    fn slot_with(clients: Vec<WarmClient>) -> Slot {
        Slot {
            child: Command::new("true").spawn().expect("a harmless child"),
            // A TCP endpoint names no slot, and this fixture never replaces one.
            index: 0,
            endpoint: Endpoint::Tcp("127.0.0.1:1".to_string()),
            served: Arc::new(AtomicU64::new(0)),
            clients,
            recycle_due: false,
            replacing: false,
            generation: 0,
            retiring: Vec::new(),
        }
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a throwaway runtime");

    // The wanted entry is **not** last. A `pop()` would look at the awaited one, refuse it, and
    // drop it — closing a live child's connection — while leaving the blocking one unused.
    let (endpoint, server) = scripted_server(2);
    let awaited = warm_awaited(&runtime, &endpoint);
    let blocking = warm_blocking(&endpoint);
    let mut mixed = slot_with(vec![blocking, awaited]);
    let taken = mixed.take_warm(Mode::Blocking);
    assert!(
        taken.is_some(),
        "a blocking connection earlier in the list must be found"
    );
    assert!(matches!(taken, Some(WarmClient::Blocking(_))));
    assert_eq!(mixed.clients.len(), 1, "only the taken entry is removed");
    assert_eq!(
        mixed.clients[0].mode(),
        Mode::Awaited,
        "the unrelated connection is left alone, not closed"
    );

    // And the same shape asked for the other mode takes the other entry, so each mode gets its
    // own connection — which is exactly what a slot with two children is entitled to keep.
    let (endpoint, server2) = scripted_server(2);
    let awaited = warm_awaited(&runtime, &endpoint);
    let blocking = warm_blocking(&endpoint);
    let mut mixed = slot_with(vec![blocking, awaited]);
    let taken = mixed.take_warm(Mode::Awaited);
    assert!(matches!(taken, Some(WarmClient::Awaited(_))));
    assert_eq!(mixed.clients.len(), 1);
    assert_eq!(mixed.clients[0].mode(), Mode::Blocking);

    // Nothing in the wanted mode: every connection goes, which is what clears the way for the
    // one about to be opened. Leaving them would hold their children away from it.
    let (endpoint, server3) = scripted_server(1);
    let mut only_blocking = slot_with(vec![warm_blocking(&endpoint)]);
    assert!(
        only_blocking.take_warm(Mode::Awaited).is_none(),
        "a blocking connection cannot serve an awaited request"
    );
    assert!(
        only_blocking.clients.is_empty(),
        "the other mode's connections must be closed, or they hold their children away from \
             the connection about to be opened"
    );

    // The scripted servers exit when their client side is dropped; the handles are not joined
    // because each one deliberately holds its connection open for longer than the test runs.
    drop((mixed, only_blocking));
    let _ = (server, server2, server3);
}
