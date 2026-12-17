//! A `hyper::rt::Timer` whose sleeping future is lazy and whose clock is cached.
//!
//! # Why the sleeps are lazy
//!
//! `hyper`'s HTTP/1 connection creates a `header_read_timeout` future on every request head it
//! starts reading, and drops it as soon as the head is complete:
//!
//! ```text
//! if !h1_header_read_timeout_running {
//!     let deadline = timer.now() + header_read_timeout;
//!     self.state.h1_header_read_timeout_fut = Some(timer.sleep_until(deadline));
//! }
//! ... parse succeeds ...
//! self.state.h1_header_read_timeout_fut = None;
//! ```
//!
//! `TokioTimer::sleep_until` constructs a `tokio::time::Sleep` eagerly, and while that does not
//! register with the timer wheel until it is polled, it still allocates and reads the clock. The
//! common case — a request whose head is already in the read buffer — never polls the future at
//! all, so all of that is construction and drop. A lazy future that creates the `tokio::time::Sleep`
//! only on its first poll makes the never-polled case a plain boxed deadline and no timer work.
//!
//! # Why the clock is cached
//!
//! `timer.now()` is called once per request head by hyper's header-read timeout, and again by
//! `hyper-util`'s connection pool on every checkout and return. Both only compare deadlines that
//! are seconds away (15 s here, 90 s for the pool), so a clock that advances on a coarse ticker
//! and is read as an atomic is indistinguishable from `Instant::now()` for their purposes, and
//! avoids a kernel clocksource read on a host where that is expensive.
//!
//! The ticker is one detached thread for the whole process, started on first use. The epoch is
//! process start, so the cached value is a plain monotonic offset added to the start instant.

use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use hyper::rt::{Sleep, Timer};

/// How often the cached clock advances. `header_read_timeout` is 15 s and the pool idle timeout is
/// 90 s, so a millisecond of skew is irrelevant to both.
const TICK: Duration = Duration::from_millis(1);

struct Clock {
    start: Instant,
    /// Nanoseconds since `start`, published by the ticker.
    now: std::sync::atomic::AtomicU64,
}

static CLOCK: OnceLock<Clock> = OnceLock::new();

fn clock() -> &'static Clock {
    CLOCK.get_or_init(|| {
        let start = Instant::now();
        let clock = Clock {
            start,
            now: std::sync::atomic::AtomicU64::new(0),
        };
        // `start` is moved in rather than read back through `CLOCK`: this closure has not published
        // the `OnceLock` yet, so a ticker that looked the clock up here could see `None` and exit.
        let _ = std::thread::Builder::new()
            .name("volucer-clock".to_string())
            .spawn(move || loop {
                std::thread::sleep(TICK);
                if let Some(clock) = CLOCK.get() {
                    clock.now.store(
                        start.elapsed().as_nanos() as u64,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
            });
        clock
    })
}

/// A cached monotonic instant.
fn now() -> Instant {
    let clock = clock();
    let nanos = clock.now.load(std::sync::atomic::Ordering::Relaxed);
    clock.start + Duration::from_nanos(nanos)
}

/// The process-wide timer, cloned into every connection and pool.
#[derive(Clone, Copy, Debug, Default)]
pub struct FastTimer;

/// The timer to hand to hyper and to `hyper-util`'s pool.
pub fn timer() -> FastTimer {
    FastTimer
}

impl Timer for FastTimer {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Sleep>> {
        self.sleep_until(now() + duration)
    }

    fn sleep_until(&self, deadline: Instant) -> Pin<Box<dyn Sleep>> {
        Box::pin(LazySleep {
            deadline,
            inner: None,
        })
    }

    fn now(&self) -> Instant {
        now()
    }

    fn reset(&self, sleep: &mut Pin<Box<dyn Sleep>>, new_deadline: Instant) {
        if let Some(sleep) = sleep.as_mut().downcast_mut_pin::<LazySleep>() {
            sleep.reset(new_deadline);
        } else {
            *sleep = self.sleep_until(new_deadline);
        }
    }
}

/// A deadline that only becomes a `tokio` timer when something actually waits on it.
struct LazySleep {
    deadline: Instant,
    inner: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl LazySleep {
    fn reset(mut self: Pin<&mut Self>, deadline: Instant) {
        self.deadline = deadline;
        // A `Sleep` already created has registered a wheel entry for the old deadline; dropping it
        // cancels that, and the next poll makes a fresh one. Reusing it through `Sleep::reset`
        // would need the runtime's timer handle even when the future is never polled again.
        self.inner = None;
    }
}

impl Future for LazySleep {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // `LazySleep` is `Unpin`: both fields are.
        let this = self.as_mut().get_mut();
        let sleep = this
            .inner
            .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(this.deadline.into())));
        sleep.as_mut().poll(cx)
    }
}

impl Sleep for LazySleep {}
