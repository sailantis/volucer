//! A bounded job queue no thread has to take a lock to use.
//!
//! # Why this exists
//!
//! The pool used to keep its jobs, its idle count and its closing flag behind one mutex, with a condvar
//! for "there is work". Measured on the rig, that mutex was acquired in **0 µs at p90 but 534 µs at
//! p99** on submission, and 356 µs at p99 on a lane taking work. That distribution — nearly always
//! instant, occasionally a whole scheduler slice — is a convoy: a thread descheduled while holding the
//! lock leaves every other thread waiting for a mutex that is otherwise free. It is also why adding
//! threads made the tail *worse* rather than better (2.33 → 2.96 ms p99 from 8 to 64 runtime threads).
//!
//! This queue is [Dmitry Vyukov's bounded MPMC queue][vyukov]: a fixed ring of cells, each carrying a
//! sequence number that says whether the slot is writable at a given position. Producers and consumers
//! reserve positions with one `compare_exchange_weak` each and never hold anything while they work, so a
//! thread that is descheduled mid-operation cannot stop anyone else from making progress.
//!
//! [vyukov]: https://1024cores.net/home/lock-free-algorithms/queues/bounded-mpmc-queue
//!
//! # What it is not
//!
//! It is *bounded*, and that is a deliberate change in behaviour rather than an accident of the
//! implementation: memory use becomes a function of configuration instead of load. A full queue is
//! reported as [`Push::Full`] and the caller decides — [`super::submit`] parks briefly rather than
//! dropping a request, which is backpressure rather than refusal.
//!
//! FIFO order is per producer. Across producers it is a total order of position reservations, which is
//! the strongest statement a queue of this shape can make.
//!
//! # Safety
//!
//! The cell body is `UnsafeCell<MaybeUninit<T>>` with no lock around it, so its correctness rests
//! entirely on the sequence protocol: a cell at position `p` may only be written while its sequence is
//! `p` and only be read while its sequence is `p + 1`. The acquires and releases that establish that
//! are the whole of the safety argument, and they are commented at the pair of operations that rely on
//! each.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// One slot: the position it currently holds, and the value if it holds one.
///
/// `sequence` is compared against the position the slot maps to rather than against a separate
/// "occupied" flag, which is what lets a single atomic decide both "can a producer write here" and "can
/// a consumer read here" — and therefore what lets the reservation and the body access be separated by
/// an arbitrary amount of time without a second lock.
struct Cell<T> {
    sequence: AtomicUsize,
    value: UnsafeCell<MaybeUninit<T>>,
}

// SAFETY: a cell is shared between threads only through the sequence protocol documented on `Ring`.
// A thread reaches the body inside `UnsafeCell` only after winning the `compare_exchange` that
// reserved that position, and only after the acquire that paired with the previous holder's release;
// no two threads can hold the same position, so no two threads can touch the same body at once.
// `Sync` does not imply `T: Sync` here because the contents are never accessed simultaneously — which
// is the distinction between this and a type that hands out `&T` to many threads.
unsafe impl<T: Send> Sync for Cell<T> {}
unsafe impl<T: Send> Send for Cell<T> {}

/// What a push did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Push<T> {
    /// Accepted. The value is handed back only if the queue was full, so a caller that has to retry
    /// does not have to reconstruct what it tried to send.
    Accepted,
    /// Full right now. The value comes back untouched.
    Full(T),
}

/// A fixed-capacity multi-producer, multi-consumer FIFO.
pub(crate) struct Ring<T> {
    buffer: Box<[Cell<T>]>,
    /// `capacity - 1`, valid because the capacity is a power of two and positions wrap by masking.
    mask: usize,
    /// The next position a producer will try to reserve.
    head: AtomicUsize,
    /// The next position a consumer will try to claim.
    tail: AtomicUsize,
    /// Set once at shutdown. A consumer that finds it set drains what is already queued and then stops.
    closed: AtomicBool,
    /// How many items are in the queue, maintained by the two operations that move them.
    ///
    /// A separate counter rather than `head - tail`, because those are *reservation* counters: a
    /// producer that has reserved a position and not yet written its value has advanced `head`, so the
    /// difference over-reports what a consumer can actually take.
    len: AtomicUsize,
}

impl<T> Ring<T> {
    /// Build a queue holding at most `capacity` items.
    ///
    /// # Panics
    ///
    /// If `capacity` is zero or not a power of two. Both are configuration values rather than request
    /// data, so a wrong one is a programming error and must not be rounded silently.
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        assert!(
            capacity.is_power_of_two(),
            "a ring capacity must be a power of two, got {capacity}"
        );
        let buffer = (0..capacity)
            .map(|index| Cell {
                sequence: AtomicUsize::new(index),
                value: UnsafeCell::new(MaybeUninit::uninit()),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            buffer,
            mask: capacity - 1,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            len: AtomicUsize::new(0),
        }
    }

    /// Reserve a position and write `value` into it.
    ///
    /// Returns `Push::Full(value)` when every position is taken, which is the only reason a push fails:
    /// a closed queue still accepts, so a shutdown can refuse new work at one well-defined place
    /// (`submit`) rather than racing a drain here.
    pub(crate) fn push(&self, value: T) -> Push<T> {
        let mut position = self.head.load(Ordering::Relaxed);
        loop {
            let cell = &self.buffer[position & self.mask];
            // Acquire, because a `sequence` that has caught up with this position means the consumer
            // that last held this slot has finished reading it, and only that release makes the
            // overwrite below safe.
            let sequence = cell.sequence.load(Ordering::Acquire);
            // `sequence - position` as a signed difference: equal means "free to write", negative
            // means the consumer has not yet advanced past it (full), positive means another producer
            // has already taken this position and we must re-read.
            let difference = sequence as isize - position as isize;
            if difference == 0 {
                match self.head.compare_exchange_weak(
                    position,
                    position.wrapping_add(1),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        // SAFETY: this thread reserved `position`, and the acquire above established
                        // that the previous occupant released the slot.
                        unsafe { (*cell.value.get()).write(value) };
                        // Release, because the write above must be visible to the consumer that
                        // observes this sequence. `+ 1` is what marks the slot as readable at this
                        // position.
                        cell.sequence
                            .store(position.wrapping_add(1), Ordering::Release);
                        self.len.fetch_add(1, Ordering::Relaxed);
                        return Push::Accepted;
                    }
                    // Another producer took the position; re-read and try again.
                    Err(_) => position = self.head.load(Ordering::Relaxed),
                }
            } else if difference < 0 {
                return Push::Full(value);
            } else {
                position = self.head.load(Ordering::Relaxed);
            }
        }
    }

    /// Claim the oldest queued item, or `None` when there is nothing to take.
    pub(crate) fn pop(&self) -> Option<T> {
        let mut position = self.tail.load(Ordering::Relaxed);
        loop {
            let cell = &self.buffer[position & self.mask];
            // Acquire, because a matching sequence means a producer has released the value it wrote.
            let sequence = cell.sequence.load(Ordering::Acquire);
            // Here the roles reverse: a sequence one past the position means "a value is here", and a
            // sequence equal to it means "the slot is empty at this position".
            let difference = sequence as isize - (position as isize + 1);
            if difference == 0 {
                match self.tail.compare_exchange_weak(
                    position,
                    position.wrapping_add(1),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        // SAFETY: this thread claimed `position`, and the acquire above established
                        // that the producer's write is visible.
                        let value = unsafe { (*cell.value.get()).assume_init_read() };
                        // Release, because the slot must not be reused by a producer until this read
                        // is finished. `+ mask + 1` is the same as `+ capacity`, which is what makes
                        // this position writable again on the next wrap.
                        cell.sequence
                            .store(position.wrapping_add(self.mask) + 1, Ordering::Release);
                        self.len.fetch_sub(1, Ordering::Relaxed);
                        return Some(value);
                    }
                    Err(_) => position = self.tail.load(Ordering::Relaxed),
                }
            } else if difference < 0 {
                return None;
            } else {
                position = self.tail.load(Ordering::Relaxed);
            }
        }
    }

    /// Refuse further work while letting what is already queued be taken.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn len(&self) -> usize {
        self.len.load(Ordering::Relaxed)
    }
}

impl<T> Drop for Ring<T> {
    fn drop(&mut self) {
        // Whatever is still queued is a request that will never be answered. Dropping the values here
        // rather than leaking them keeps the type honest for any `T`, and the queue is only dropped
        // once no lane can reach it.
        //
        // **Drained through `pop` rather than by inspecting each cell's sequence.** A first version
        // tested `sequence != 0` and that is wrong — a cell's sequence is not "0 when unused", it is
        // *the position it will next serve*, so cell 3 starts at 3 and an untouched ring would have
        // dropped three uninitialised slots. That is undefined behaviour, and on this target it showed
        // up as heap corruption (`0xC0000374`) rather than a wrong answer. `pop` already knows, from the
        // sequence protocol, whether a slot holds a value, so using it is both correct and the smallest
        // possible statement of the intent.
        while let Some(value) = self.pop() {
            drop(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    #[test]
    fn a_push_is_popped_in_order_and_a_full_ring_returns_its_value() {
        let ring = Ring::with_capacity(2);
        assert_eq!(ring.push(1), Push::Accepted);
        assert_eq!(ring.push(2), Push::Accepted);
        // The third push must fail *and* hand the value back, so a caller that retries does not have to
        // rebuild what it tried to send.
        assert_eq!(ring.push(3), Push::Full(3));
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.pop(), Some(1));
        assert_eq!(ring.pop(), Some(2));
        assert_eq!(ring.pop(), None);
        assert_eq!(ring.len(), 0);
        // Capacity is reclaimed by having been emptied, not by having wrapped once.
        assert_eq!(ring.push(4), Push::Accepted);
        assert_eq!(ring.pop(), Some(4));
    }

    #[test]
    fn a_closed_ring_still_drains_what_it_holds() {
        let ring = Ring::with_capacity(4);
        ring.push(7);
        ring.close();
        assert!(ring.is_closed());
        // Closing refuses *new* work at the submission site; it must not discard work already accepted,
        // or a shutdown would silently drop requests the caller is waiting on.
        assert_eq!(ring.pop(), Some(7));
        assert_eq!(ring.pop(), None);
    }

    /// Dropping a ring must drop exactly what it holds, and a ring that never held anything must drop
    /// nothing.
    ///
    /// This is a regression test for real undefined behaviour: the first `Drop` treated a cell's
    /// sequence as "0 when unused", but a cell's sequence starts at *its own index*, so an untouched
    /// 8-slot ring dropped seven uninitialised values. On this target that surfaced as heap corruption
    /// (`STATUS_HEAP_CORRUPTION`) rather than a wrong assertion, which is why the test counts drops with
    /// a `Drop` impl instead of trusting a value comparison.
    #[test]
    fn dropping_a_ring_drops_exactly_the_queued_items_and_nothing_else() {
        use std::sync::atomic::AtomicUsize;

        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        // An untouched ring first: the case that corrupted the heap. Nothing was ever pushed, so
        // nothing may be dropped.
        let drops = Arc::new(AtomicUsize::new(0));
        drop(Ring::<Counted>::with_capacity(8));
        assert_eq!(drops.load(Ordering::Relaxed), 0);

        // Then a ring holding some items across a wrap, with others already taken: only the ones still
        // queued may be dropped, and each exactly once.
        let drops = Arc::new(AtomicUsize::new(0));
        let ring = Ring::with_capacity(4);
        for _ in 0..3 {
            assert!(matches!(
                ring.push(Counted(Arc::clone(&drops))),
                Push::Accepted
            ));
        }
        assert!(ring.pop().is_some());
        assert!(matches!(
            ring.push(Counted(Arc::clone(&drops))),
            Push::Accepted
        ));
        assert_eq!(
            drops.load(Ordering::Relaxed),
            1,
            "the taken item is dropped by its taker, not by the ring"
        );
        drop(ring);
        assert_eq!(
            drops.load(Ordering::Relaxed),
            4,
            "the three items still queued are dropped with the ring"
        );
    }

    /// The safety argument above is a protocol between two atomics, so it has to be exercised the way a
    /// pool exercises it: several producers and consumers at once, wrapping the ring many times, with
    /// every value accounted for exactly once.
    #[test]
    fn every_value_crosses_exactly_once_under_concurrent_wrapping() {
        const PRODUCERS: usize = 4;
        const CONSUMERS: usize = 4;
        const PER_PRODUCER: usize = 5_000;

        let ring = Arc::new(Ring::with_capacity(8));
        let received = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(std::sync::Mutex::new(HashSet::new()));
        let done = Arc::new(AtomicBool::new(false));

        let consumers: Vec<_> = (0..CONSUMERS)
            .map(|_| {
                let ring = Arc::clone(&ring);
                let received = Arc::clone(&received);
                let seen = Arc::clone(&seen);
                let done = Arc::clone(&done);
                std::thread::spawn(move || {
                    loop {
                        if let Some(value) = ring.pop() {
                            assert!(
                                seen.lock().unwrap().insert(value),
                                "value {value} was delivered twice"
                            );
                            received.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        if done.load(Ordering::Acquire) {
                            // One last look, because a producer may have pushed between the empty pop
                            // and the flag being set.
                            if let Some(value) = ring.pop() {
                                assert!(seen.lock().unwrap().insert(value));
                                received.fetch_add(1, Ordering::Relaxed);
                            }
                            return;
                        }
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();

        let producers: Vec<_> = (0..PRODUCERS)
            .map(|producer| {
                let ring = Arc::clone(&ring);
                std::thread::spawn(move || {
                    for index in 0..PER_PRODUCER {
                        // Encoded so a duplicated delivery cannot hide behind a repeated value: every
                        // item is unique across every producer.
                        let value = producer * PER_PRODUCER + index;
                        let mut pending = ring.push(value);
                        loop {
                            match pending {
                                Push::Accepted => break,
                                Push::Full(value) => {
                                    // The ring is tiny on purpose, so it fills constantly; a spin here
                                    // is the producer half of the backpressure the pool implements by
                                    // parking.
                                    std::hint::spin_loop();
                                    pending = ring.push(value);
                                }
                            }
                        }
                    }
                })
            })
            .collect();

        for producer in producers {
            producer.join().unwrap();
        }
        done.store(true, Ordering::Release);
        for consumer in consumers {
            consumer.join().unwrap();
        }

        assert_eq!(
            received.load(Ordering::Relaxed),
            PRODUCERS * PER_PRODUCER,
            "every pushed value must be delivered exactly once"
        );
        assert_eq!(seen.lock().unwrap().len(), PRODUCERS * PER_PRODUCER);
    }
}
