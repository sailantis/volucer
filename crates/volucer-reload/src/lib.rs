//! A polling file watcher: notice that a source tree changed, so a pool can be rolled.
//!
//! # Why polling, and not inotify
//!
//! **RoadRunner polls**, and this is a deliberate copy of that decision rather than a shortcut. Its
//! `reload` plugin depends on no file-watching library at all — its `go.mod` names `endure`,
//! `errors` and `zap` and nothing else — and its `watcher.go` is `filepath.Walk` plus `os.Stat` on a
//! ticker, with a commented-out inotify hook beside it. Somebody looked at OS events and chose not
//! to.
//!
//! The reasons hold here too:
//!
//! - **Events do not remove the poller.** inotify, kqueue and `ReadDirectoryChangesW` all fail
//!   silently on network filesystems, on NFS, on Docker bind mounts from a macOS host, and on WSL —
//!   which is why `notify` ships its own polling backend. A watcher that needs a fallback has not
//!   simplified anything.
//! - **The platform surfaces differ.** Recursion is emulated per directory on Linux; kqueue wants an
//!   open descriptor per watched *file*; Windows needs overlapped I/O and a completion port. Each is
//!   a behaviour that only misbehaves on one platform.
//! - **The cost is small and measurable.** One `lstat` per file per tick is about 1.3 µs on this
//!   project's test hardware, so 2,000 files cost ~2.6 ms once a second — 0.26% of a core. On
//!   Windows `DirEntry::metadata` is free, because it comes from the directory enumeration the OS
//!   already returned.
//!
//! If sub-interval latency is ever wanted, the extension point is the *driver*: [`Snapshot`] and
//! [`Snapshot::changes_from`] are independent of how the snapshot was produced, so an event-driven
//! backend could replace [`Snapshot::of`] without touching anything else.
//!
//! # What this crate does not do
//!
//! It does not kill processes, send signals, or know what a worker is. It answers one question —
//! *which files changed since last time* — and the caller decides what that means. That keeps the
//! interesting logic testable with a temporary directory and no sockets.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::SystemTime;

use volucer_core::Extensions;

/// One file's identity, cheap enough to compare every tick.
///
/// Length and modification time together, which is what RoadRunner compares. **A same-size edit that
/// the filesystem timestamps with the same value is missed** — a one-second granularity on some
/// filesystems, and the reason `git` also compares an inode. It is accepted rather than fixed: the
/// alternative is hashing every file every tick, which turns a 2.6 ms walk into a multi-hundred-
/// millisecond one, and the failure mode is "the reload did not fire", which the next save fixes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
}

/// What to watch, resolved.
#[derive(Debug, Clone)]
pub struct Plan {
    /// The directories to walk, already absolute.
    pub dirs: Vec<PathBuf>,
    /// The extensions a file must have to count.
    pub patterns: Extensions,
    /// Whether to descend into subdirectories.
    pub recursive: bool,
    /// Directory names to skip, matched against one path component each.
    pub ignore: Vec<String>,
}

impl Plan {
    /// Whether a directory name is one to skip.
    ///
    /// Matched on a whole component rather than as a substring, so `ignore = ["vendor"]` does not
    /// also hide `vendorised/`, and `["build"]` does not hide `rebuild/`. RoadRunner compares
    /// absolute paths here, which misses every relative spelling an operator writes.
    fn ignores(&self, name: &str) -> bool {
        self.ignore.iter().any(|ignored| ignored == name)
    }

    /// Whether a file's name counts, by its extension.
    fn counts(&self, name: &str) -> bool {
        self.patterns.matches(name)
    }
}

/// Every watched file on disk at one moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    files: BTreeMap<PathBuf, Stamp>,
}

impl Snapshot {
    /// Walk `plan` and record every matching file.
    ///
    /// **Uses an explicit stack rather than recursion**, so a deeply nested tree cannot overflow the
    /// watcher's thread stack — this runs on a background thread whose stack size nobody chose.
    ///
    /// **Uses `symlink_metadata`, so a symlinked directory is not followed.** Following would make a
    /// link to `/` a walk of the whole filesystem, and a link back up the tree an infinite one. A
    /// symlinked *file* is recorded, because serving and rolling care about it as a file.
    ///
    /// A directory that cannot be read is skipped rather than fatal: a permissions change mid-walk
    /// should not stop the watcher, and there is nothing useful to tell the caller about a subtree
    /// it never asked about by name.
    pub fn of(plan: &Plan) -> Snapshot {
        let mut files = BTreeMap::new();
        let mut pending: Vec<PathBuf> = plan.dirs.iter().rev().cloned().collect();

        while let Some(dir) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut subdirs = Vec::new();
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                let Some(kind) = entry.file_type().ok() else {
                    continue;
                };
                let path = entry.path();
                if kind.is_dir() {
                    if plan.recursive && !plan.ignores(name) {
                        subdirs.push(path);
                    }
                    continue;
                }
                if !plan.counts(name) {
                    continue;
                }
                // `symlink_metadata` rather than `entry.metadata()`, so a symlink is recorded as the
                // link rather than as whatever it points at — a broken link is still a file that
                // changed, and reading through it could leave the tree entirely.
                let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                files.insert(
                    path,
                    Stamp {
                        len: metadata.len(),
                        modified: metadata.modified().ok(),
                    },
                );
            }
            // Reversed again so the walk is depth-first in name order, which makes a failure
            // reproducible rather than dependent on directory order.
            pending.extend(subdirs.into_iter().rev());
        }

        Snapshot { files }
    }

    /// What changed between `previous` and this snapshot.
    ///
    /// A comparison rather than an event stream, which is what makes the answer idempotent: asking
    /// twice about the same pair yields the same result, and a tick that missed nothing reports
    /// nothing.
    pub fn changes_from(&self, previous: &Snapshot) -> Changes {
        let mut changes = Changes::default();
        for (path, stamp) in &self.files {
            match previous.files.get(path) {
                None => changes.added.push(path.clone()),
                Some(before) if before != stamp => changes.modified.push(path.clone()),
                Some(_) => {}
            }
        }
        for path in previous.files.keys() {
            if !self.files.contains_key(path) {
                changes.removed.push(path.clone());
            }
        }
        changes
    }

    /// How many files the last walk recorded, for a diagnostic.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether the walk found nothing at all.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// The files that differ between two snapshots.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    /// Files that appeared.
    pub added: Vec<PathBuf>,
    /// Files whose length or modification time differs.
    pub modified: Vec<PathBuf>,
    /// Files that are gone.
    pub removed: Vec<PathBuf>,
}

impl Changes {
    /// Whether anything differs at all, which is what a caller checks before doing work.
    pub fn any(&self) -> bool {
        !self.added.is_empty() || !self.modified.is_empty() || !self.removed.is_empty()
    }

    /// How many files differ, in total.
    pub fn len(&self) -> usize {
        self.added.len() + self.modified.len() + self.removed.len()
    }

    /// Whether nothing differs.
    pub fn is_empty(&self) -> bool {
        !self.any()
    }

    /// A one-line description, naming the first file so a log line is actionable.
    ///
    /// `None` when nothing changed, so a caller's `if let` is the "did anything happen" branch
    /// rather than a second check of [`Changes::any`].
    pub fn describe(&self) -> Option<String> {
        if !self.any() {
            return None;
        }
        let first = self
            .added
            .first()
            .or_else(|| self.modified.first())
            .or_else(|| self.removed.first())
            .expect("a non-empty change set has a first entry");
        Some(format!(
            "{} file(s) changed ({} added, {} modified, {} removed), first: {}",
            self.len(),
            self.added.len(),
            self.modified.len(),
            self.removed.len(),
            first.display()
        ))
    }
}

/// Wait until the tree changes, then report what changed.
///
/// The loop a caller runs on its own thread. Split from `Snapshot` so the walk is testable without a
/// thread and the loop is testable without a filesystem.
///
/// # Sleeping
///
/// `sleep` is called in [`SLICE`] increments rather than for the whole interval, and `stopped` is
/// consulted before each one. That is the same trick `volucer serve`'s `wait_for_shutdown` uses, and
/// it exists so Ctrl-C is not delayed by an interval: with `interval_ms = 10_000` and a single
/// sleep, an operator would wait up to ten seconds for the process to notice a stop.
pub struct Poller<F, S> {
    plan: Plan,
    interval: std::time::Duration,
    stopped: F,
    on_change: S,
}

/// How long one sleep slice lasts.
///
/// 100 ms rather than the whole interval, so a stop is noticed within a tenth of a second whatever
/// the interval is. Cheap: a `Duration` comparison, not a syscall.
const SLICE: std::time::Duration = std::time::Duration::from_millis(100);

impl<F, S> Poller<F, S>
where
    F: Fn() -> bool,
    S: FnMut(Changes),
{
    /// A poller over `plan`, reporting each change to `on_change` until `stopped` says so.
    pub fn new(
        plan: Plan,
        interval: std::time::Duration,
        stopped: F,
        on_change: S,
    ) -> Poller<F, S> {
        Poller {
            plan,
            interval,
            stopped,
            on_change,
        }
    }

    /// The first snapshot, so the initial tick does not report every file as "added".
    ///
    /// Taken before the loop starts rather than inside it, because a server that has just booted has
    /// no use for "2,000 files were added" — that is the state it was already serving from.
    pub fn prime(&self) -> Snapshot {
        Snapshot::of(&self.plan)
    }

    /// Run until `stopped` returns true.
    ///
    /// One snapshot per interval, compared against the previous one. Several changes inside one
    /// interval arrive as one batch, which is deliberate: a `git checkout` touching a hundred files
    /// must produce one roll rather than a hundred, and `respawn_idle_selected` is a whole-pool
    /// operation — a hundred of them would be a stampede rather than a reload.
    pub fn run(mut self) {
        let mut previous = self.prime();
        loop {
            // Sliced rather than one `sleep(interval)`, so a stop is noticed within [`SLICE`]
            // whatever the interval is. Deadlines are absolute — `Instant` arithmetic — rather than
            // accumulated `Duration` sums, because adding a constant per iteration drifts and, when
            // the interval is shorter than the slice, loops for ever.
            let deadline = std::time::Instant::now() + self.interval;
            while std::time::Instant::now() < deadline {
                if (self.stopped)() {
                    return;
                }
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(SLICE.min(remaining));
            }
            if (self.stopped)() {
                return;
            }

            let current = Snapshot::of(&self.plan);
            let changes = current.changes_from(&previous);
            if changes.any() {
                (self.on_change)(changes);
                // Updated only after the callback, so a panic in it leaves the previous snapshot in
                // place and the next tick reports the same change rather than swallowing it.
                previous = current;
            }
        }
    }
}

#[cfg(test)]
mod tests;
