#[cfg(unix)]
use crate::error::ServerError;
#[cfg(unix)]
use crate::pool::exchange::exchange_async;
use crate::pool::exchange::is_connection_error;
#[cfg(unix)]
use std::net::TcpListener;
#[cfg(unix)]
use std::time::Duration;
#[cfg(unix)]
use volucer_fcgi::{Endpoint, Request};

/// **An awaited exchange against a backend that never answers is bounded by its deadline.**
///
/// The blocking path's deadline is the socket's `SO_RCVTIMEO`, set by `Endpoint::connect`;
/// `prepare_for_async` **clears** it, because a pending operation against a receive timeout is
/// documented to panic. So on this path the configured deadline used to bound the *connect* and
/// nothing else, and a backend that accepted a connection and then said nothing held the exchange
/// future — and the slot's [`PermitGuard`] with it — for as long as it liked. With one slot that
/// shrinks the pool to nothing, one request at a time.
///
/// **Measured as "it returns at all".** A future that is not bounded never completes, so the
/// assertion is only that the call ends within a generous ceiling and reports a deadline, which
/// no amount of runner slowness can turn into a false pass or a false failure.
#[cfg(unix)]
#[test]
fn an_awaited_exchange_is_bounded_by_the_deadline() {
    use std::time::Instant;

    const TIMEOUT: Duration = Duration::from_millis(400);
    /// Well above the deadline and far below "never", which is what an unbounded future does.
    const CEILING: Duration = Duration::from_secs(10);

    // A backend that reads whatever arrives and never answers: the shape of a worker stuck in a
    // loop, which is what a deadline exists for.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a stalled backend");
    let address = listener.local_addr().expect("address");
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let Ok(clone) = stream.try_clone() else {
                return;
            };
            held.push(clone);
            let _ = std::io::copy(&mut stream, &mut std::io::sink());
        }
    });

    let runtime =
        crate::worker_pool::AsyncRuntime::start("deadline-test", 1).expect("a pool runtime");
    let endpoint = Endpoint::Tcp(address.to_string());
    let request = Request {
        params: vec![(b"REQUEST_METHOD".to_vec(), b"GET".to_vec())],
        body: Vec::new(),
        keep_conn: true,
        websocket: None,
    };

    let started = Instant::now();
    let outcome = runtime.handle().block_on(exchange_async(
        &runtime, &endpoint, &request, None, "stalled", TIMEOUT,
    ));
    let elapsed = started.elapsed();

    let err = outcome.expect_err("a backend that never answers must fail");
    assert!(
            elapsed < CEILING,
            "the exchange returned after {elapsed:?}, far past the {TIMEOUT:?} deadline it was \
             given: `client.request(...).await` is not bounded, so a backend that accepts a request \
             and never answers holds this future and the slot's permit indefinitely"
        );
    assert!(
        elapsed >= TIMEOUT,
        "the exchange must not give up early: {elapsed:?}"
    );
    // Named as the deadline it is, with the configured number in it: that sentence is what an
    // operator acts on.
    let message = err.to_string();
    assert!(
        message.contains("did not answer within")
            && message.contains(&TIMEOUT.as_millis().to_string()),
        "a deadline has to be reported as one, with the configured number in it: {message}"
    );
    assert!(
        match &err {
            ServerError::Worker { source, .. } => crate::backend::is_deadline_expired(source),
            other => panic!("expected a worker error, got {other:?}"),
        },
        "the error must be classified as a deadline so nothing retries it: {message}"
    );
}

#[test]
fn connection_errors_are_recognised_for_retry() {
    use volucer_fcgi::FcgiError;
    for kind in [
        std::io::ErrorKind::BrokenPipe,
        std::io::ErrorKind::ConnectionReset,
        std::io::ErrorKind::UnexpectedEof,
    ] {
        assert!(is_connection_error(&FcgiError::Io(std::io::Error::new(
            kind, "test"
        ))));
    }
    assert!(is_connection_error(&FcgiError::IncompleteResponse {
        request_id: 1,
        complete: true
    }));
    // A protocol-level refusal is not a connection problem.
    assert!(!is_connection_error(&FcgiError::BackendProtocolStatus {
        status: volucer_fcgi::ProtocolStatus::Overloaded
    }));
}
