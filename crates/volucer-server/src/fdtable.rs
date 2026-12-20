//! The process's open-file table, and the stall that comes from growing it late.
//!
//! Linux sizes a process's descriptor table by the highest descriptor it has needed, starting at
//! 64. When a process with more than one thread opens a descriptor past that, `expand_files()`
//! calls `synchronize_rcu()` before it can retire the old table — and the system call that needed
//! the descriptor waits for a full RCU grace period. For the HTTP front-end that system call is
//! `accept4`, on the thread that accepts connections, so the wait shows up as a latency stall on
//! every connection behind it.
//!
//! Measured on the benchmark host (12 cores, kernel 6.8, `wrk -t12 -c384 /items-fast`): a freshly
//! started `embedded_prefork` deployment with 8 workers showed a p99 of 80–300 ms in 8 of 8 rounds,
//! against 10–15 ms once the table was grown first. The kernel stack of the stalling thread was
//! `accept4 -> get_unused_fd_flags -> alloc_fd -> expand_files -> synchronize_rcu -> __wait_rcu_gp`.
//! The workers all crossed the boundary within milliseconds of each other — they start with the
//! same ~20 descriptors open and the load is spread evenly — so the whole deployment stalled
//! together rather than one worker.
//!
//! Growing the table while the process is still single-threaded pays no grace period: there is
//! one thread to wait for and it is not in a read-side section, so `synchronize_rcu` returns at
//! once (measured: 0.01 ms). `fcntl(F_DUPFD)` at the target size makes the kernel allocate the
//! table in one call; closing the descriptor afterwards leaves the table at its new size for the
//! life of the process.
//!
//! **A forked child does not inherit the widened size.** `dup_fd` sizes the child's table from
//! the descriptors it actually has open, so a worker that inherits a 1024-entry table with
//! nothing above 20 open starts at 64 again — which is why the `embedded_prefork` worker calls
//! [`widen`] itself, after the fork and before the runtime's threads exist.

#[cfg(unix)]
use std::os::fd::AsRawFd;

/// The smallest table worth pre-allocating for a server: enough for a few hundred concurrent
/// connections plus listeners, logs and backend sockets.
#[cfg(unix)]
const MIN_DESCRIPTORS: usize = 1024;

/// Descriptors beyond `max_connections` that the table should still have room for — listeners,
/// log files, backend sockets, the event loop and whatever the process opened before serving.
#[cfg(unix)]
const HEADROOM: usize = 64;

/// Ceiling for the unlimited (`max_connections = 0`) case, so "unlimited" does not mean "allocate
/// the table the kernel would allow regardless of how large that is".
#[cfg(unix)]
const MAX_PREALLOCATED: usize = 65536;

/// Grow this process's descriptor table so the connection burst cannot make the kernel do it.
///
/// `max_connections` is the deployment's connection ceiling (`0` for unlimited), the same value
/// the listener admits against. The table is grown to the next power of two above
/// `max_connections + 64`, never below [`MIN_DESCRIPTORS`] and never past the soft
/// `RLIMIT_NOFILE`. The kernel's own growth is in powers of two too, so the target is the size a
/// fully loaded server would have reached anyway — paid once, single-threaded, instead of as an
/// RCU grace period on the first request that needs it.
///
/// **Call this before the process has a second thread.** With threads already running the call is
/// still harmless, but the grace period it was meant to avoid may already apply.
///
/// Returns the number of descriptors the table can hold afterwards, or `None` when the platform
/// or the limits do not allow it to be grown. Best effort: a failure leaves the process working,
/// just with the late-growth stall it would have had otherwise.
#[cfg(unix)]
pub fn widen(max_connections: usize) -> Option<usize> {
    let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
    // SAFETY: `getrlimit` writes one `rlimit` to a valid pointer.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return None;
    }
    let ceiling = (limit.rlim_cur as usize).min(MAX_PREALLOCATED);
    let wanted = if max_connections == 0 {
        ceiling
    } else {
        // Clamped before `next_power_of_two`, which would overflow on a limit near `usize::MAX`.
        max_connections
            .saturating_add(HEADROOM)
            .max(MIN_DESCRIPTORS)
            .min(ceiling)
            .next_power_of_two()
            .min(ceiling)
    };
    if wanted < 2 {
        return None;
    }
    // The descriptor index is one less than the table size, and the kernel grows the table to
    // hold the index `F_DUPFD` returns.
    let target = (wanted - 1) as libc::c_int;
    let null = std::fs::File::open("/dev/null").ok()?;
    // SAFETY: `null` owns a valid descriptor for the duration of the call; `F_DUPFD` takes an
    // integer and returns a descriptor this process then owns.
    let high = unsafe { libc::fcntl(null.as_raw_fd(), libc::F_DUPFD, target) };
    if high < 0 {
        return None;
    }
    // Closing the high descriptor leaves the widened table in place for the life of the process;
    // only a later fork sizes a child's table from what is open again.
    // SAFETY: `high` is a descriptor this call just created.
    unsafe { libc::close(high) };
    Some(wanted)
}

#[cfg(not(unix))]
pub fn widen(_max_connections: usize) -> Option<usize> {
    None
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn fd_table_size() -> usize {
        let status = std::fs::read_to_string("/proc/self/status").expect("/proc/self/status");
        status
            .lines()
            .find_map(|line| line.strip_prefix("FDSize:"))
            .and_then(|value| value.trim().parse().ok())
            .expect("FDSize is in /proc/self/status")
    }

    /// The kernel's table really does grow to the requested size, and stays there after the high
    /// descriptor is closed — which is the whole mechanism the fix relies on. Asserted against
    /// `/proc/self/status` rather than a constant because the starting size is the kernel's, not
    /// ours (the test binary itself may already have grown it).
    ///
    /// Also checks the clamp: a request larger than `RLIMIT_NOFILE` must not turn into a failed
    /// descriptor, and the function reports what it could actually reserve. One test rather than
    /// two because both touch the process-wide descriptor table and a test binary's tests share
    /// one process.
    #[test]
    fn widening_grows_the_kernels_descriptor_table_and_respects_the_soft_limit() {
        let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        let ceiling = (limit.rlim_cur as usize).min(MAX_PREALLOCATED);

        let before = fd_table_size();
        let target = (before.next_power_of_two() * 2).min(ceiling);
        let outcome = widen(target.saturating_sub(HEADROOM));
        if target > before {
            let now = outcome.expect("widening within RLIMIT_NOFILE failed");
            assert!(
                now >= target,
                "widen returned {now}, expected at least {target}"
            );
            assert!(
                fd_table_size() >= now,
                "the kernel reports {} descriptors after widening to {now}",
                fd_table_size()
            );
        }

        let clamped = widen(usize::MAX / 2).expect("widening to the ceiling failed");
        assert!(
            clamped <= ceiling && clamped <= MAX_PREALLOCATED,
            "widen returned {clamped}, above the ceiling {ceiling}"
        );
    }
}
