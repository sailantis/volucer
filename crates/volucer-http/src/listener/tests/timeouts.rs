use super::*;

/// A stream that never accepts a written byte.
struct Stalled;

impl tokio::io::AsyncRead for Stalled {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        _: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Pending
    }
}

impl tokio::io::AsyncWrite for Stalled {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        _: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Pending
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Pending
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// A stream that accepts one byte after `delay` on each write.
struct SlowWriter {
    delay: Duration,
    sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
}

impl tokio::io::AsyncRead for SlowWriter {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        _: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Pending
    }
}

impl tokio::io::AsyncWrite for SlowWriter {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if buf.is_empty() {
            return std::task::Poll::Ready(Ok(0));
        }
        let this = self.as_mut().get_mut();
        let delay = this.delay;
        let sleep = this
            .sleep
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(delay)));
        match std::future::Future::poll(sleep.as_mut(), cx) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(()) => {
                this.sleep = None;
                std::task::Poll::Ready(Ok(1))
            }
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// A stream that accepts every write immediately.
struct FastWriter;

impl tokio::io::AsyncRead for FastWriter {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        _: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Pending
    }
}

impl tokio::io::AsyncWrite for FastWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// A write that cannot make progress fails with `TimedOut` instead of parking for ever.
#[tokio::test]
async fn a_write_that_makes_no_progress_times_out() {
    use tokio::io::AsyncWriteExt;

    let mut io = TimeoutIo::new(Stalled, Duration::from_millis(20));
    let err = io
        .write_all(b"hello")
        .await
        .expect_err("the stalled write must time out");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
}

/// A flush that cannot make progress is bounded by the same timeout.
#[tokio::test]
async fn a_flush_that_makes_no_progress_times_out() {
    use tokio::io::AsyncWriteExt;

    let mut io = TimeoutIo::new(Stalled, Duration::from_millis(20));
    let err = io
        .flush()
        .await
        .expect_err("the stalled flush must time out");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
}

/// Each completed write resets the timer: a slow stream whose total time exceeds the timeout
/// still succeeds when every individual wait is under it.
#[tokio::test]
async fn every_completed_write_resets_the_send_timer() {
    use tokio::io::AsyncWriteExt;

    let mut io = TimeoutIo::new(
        SlowWriter {
            delay: Duration::from_millis(30),
            sleep: None,
        },
        Duration::from_millis(50),
    );
    // Two bytes at 30 ms each is ~60 ms in total, against a 50 ms timeout: only a single stalled
    // write is bounded, so each successful byte must let the second one start with a fresh timer.
    io.write_all(b"ab")
        .await
        .expect("each write completes within the timeout");
}

/// No timer runs while nothing is being written: a connection that idles between responses is
/// not closed by `send_timeout`.
#[tokio::test]
async fn idle_time_does_not_count_towards_the_send_timeout() {
    use tokio::io::AsyncWriteExt;

    let mut io = TimeoutIo::new(FastWriter, Duration::from_millis(30));
    io.write_all(b"a").await.expect("an immediate write");
    tokio::time::sleep(Duration::from_millis(80)).await;
    io.write_all(b"b")
        .await
        .expect("no timer runs while nothing is being written");
}

/// The per-IP counter admits up to the limit, refuses the next, keeps other addresses separate,
/// and frees exactly one slot per guard.
#[test]
fn the_per_ip_counter_admits_to_the_limit_and_counts_down_on_drop() {
    let ip: std::net::IpAddr = "192.0.2.1".parse().expect("an address");
    let other: std::net::IpAddr = "192.0.2.2".parse().expect("an address");
    let connections = Arc::new(PeerConnections::new());

    let first = connections
        .acquire(ip, 2)
        .expect("the first connection is under the limit");
    let second = connections
        .acquire(ip, 2)
        .expect("the second connection is under the limit");
    assert!(
        connections.acquire(ip, 2).is_none(),
        "the third connection from one address must be refused at a limit of two"
    );
    assert_eq!(connections.count(ip), 2);

    let elsewhere = connections
        .acquire(other, 2)
        .expect("another address has its own count");
    assert_eq!(connections.count(other), 1);

    drop(first);
    assert_eq!(connections.count(ip), 1);
    let third = connections
        .acquire(ip, 2)
        .expect("a freed slot is reusable");

    drop(second);
    drop(third);
    assert_eq!(
        connections.count(ip),
        0,
        "the entry is removed when its count reaches zero"
    );
    drop(elsewhere);
}
