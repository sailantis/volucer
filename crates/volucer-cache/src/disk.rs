//! The disk driver's file format, mapping, directory lock and invalidation journal.
//!
//! # One file per variant
//!
//! An entry is written as a fixed header followed by the raw body. The in-memory index keeps the parsed
//! header and metadata; a hit only slices the mapped body out of the file, so no decoding happens on the
//! fast path. The file is written to a temporary name in the same directory and renamed into place, and it
//! is never rewritten after publication.
//!
//! # Names are derived from the key hash
//!
//! The directory is laid out as `root/xx/yy/<128-bit-fnv-hash>-<unique>.cache`, so a key can never name a
//! path and no directory grows without bound. The unique suffix lets a replacement be a new file rather
//! than an in-place overwrite, which is what makes Windows safe while an older mapping may still be alive.
//!
//! # One process per directory
//!
//! A `.lock` file is taken exclusively for the life of the process. Two Volucer processes sharing a
//! directory would each keep their own index and delete each other's files, so the second one fails
//! startup with the path named.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use hyper::header::{HeaderName, HeaderValue};
use memmap2::{Mmap, MmapOptions};

use crate::freshness::{Entry, EntryTiming};
use crate::key::{hex, PrimaryKey, UrlParts, UrlSelector, VariantKey};
use crate::value::{CachingMetadata, StoredResponse};
use crate::Store;

const MAGIC: &[u8; 8] = b"VOLUCD01";
const FORMAT_VERSION: u16 = 1;
/// The fixed prefix before the checksummed header: magic, version, header length, checksum.
const PREFIX_LEN: usize = 8 + 2 + 4 + 4;

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A read-only mapping that can remove its file when the last owner drops.
///
/// The mapping is held in an `Option` so `Drop` can unmap before removing the file: Windows refuses to
/// delete a mapped file, and Unix is happy either order. The file is removed only when `remove_on_drop` is
/// set by the store when the entry leaves the index, so a mapping still held by an in-flight response keeps
/// the file alive until that response is finished.
struct MappedFile {
    map: Option<Mmap>,
    path: PathBuf,
    remove_on_drop: Arc<AtomicBool>,
}

impl AsRef<[u8]> for MappedFile {
    fn as_ref(&self) -> &[u8] {
        self.map
            .as_ref()
            .expect("a mapped file is only ever read before it is dropped")
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        // Unmap first, then remove: Windows will not delete a mapped file.
        self.map.take();
        if self.remove_on_drop.swap(false, Ordering::AcqRel) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// One mapped file, with the flag the store sets when the entry is evicted.
#[derive(Clone)]
pub struct DiskMapping {
    /// Set when the entry leaves the in-memory index; the owning mapping removes the file on its drop.
    pub remove_on_drop: Arc<AtomicBool>,
    /// Set while the store itself is being dropped, so shutdown leaves files for the next start.
    pub keep_files: Arc<AtomicBool>,
    /// The file's path, for reporting and removal checks.
    pub path: PathBuf,
}

/// A parsed disk file, ready to become a [`Store`] slot.
pub struct LoadedEntry {
    pub key: VariantKey,
    pub entry: Entry,
    pub mapping: DiskMapping,
    pub file_len: usize,
}

/// Why one loaded file was not admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadSkip {
    /// The file is missing, corrupt, truncated or from another policy.
    Invalid,
    /// A purge record or floor epoch in the journal names this entry.
    Invalidated,
    /// The entry is past its last servable instant.
    Expired,
}

/// The directory's exclusive lock. Dropping it releases the lock and closes the file.
pub struct DirLock {
    file: File,
}

impl Drop for DirLock {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let fd = self.file.as_raw_fd();
            // SAFETY: fd is a valid descriptor owned by this `File`; `flock` does not retain it.
            unsafe {
                let _ = libc::flock(fd, libc::LOCK_UN);
            }
        }
        #[cfg(windows)]
        {
            #[allow(unused_imports)]
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
            use windows_sys::Win32::System::IO::OVERLAPPED;
            let handle = self.file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
            // SAFETY: handle is valid for the life of this `File`; the whole file is the range locked.
            unsafe {
                let mut overlapped: OVERLAPPED = std::mem::zeroed();
                let _ = UnlockFileEx(handle, 0, u32::MAX, u32::MAX, &mut overlapped);
            }
        }
    }
}

/// Take an exclusive, non-blocking lock on `root/.lock`, creating the directory if needed.
#[allow(unsafe_code)]
pub fn lock_directory(root: &Path) -> io::Result<DirLock> {
    fs::create_dir_all(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(root, fs::Permissions::from_mode(0o700));
    }
    let path = root.join(".lock");
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&path)?;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let fd = file.as_raw_fd();
        // SAFETY: fd is valid and owned by `file`; LOCK_NB makes this non-blocking.
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            return Err(io::Error::new(
                err.kind(),
                format!(
                    "cache directory {} is already in use by another process ({}); only one \
                     Volucer process may use one disk cache directory",
                    root.display(),
                    err
                ),
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;
        let handle = file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
        // SAFETY: handle is valid and owned by `file`; the whole file is the range locked.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            LockFileEx(
                handle,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            return Err(io::Error::new(
                err.kind(),
                format!(
                    "cache directory {} is already in use by another process ({}); only one \
                     Volucer process may use one disk cache directory",
                    root.display(),
                    err
                ),
            ));
        }
    }
    Ok(DirLock { file })
}

/// One invalidation record kept for entries loaded after a restart.
#[derive(Debug, Clone)]
pub enum JournalRecord {
    /// A compaction marker: the counter resumes at this epoch, and nothing is cleared by it.
    Floor(u64),
    /// An epoch that every entry older than it is refused against (a clear).
    Clear(u64),
    /// A hard purge or ban of an exact URL.
    HardUrl(UrlSelector, u64),
    /// A hard prefix ban.
    HardPrefix(String, u64),
    /// A hard tag ban.
    HardTags(Vec<String>, u64),
    /// A soft purge of an exact URL.
    SoftUrl(UrlSelector, u64),
    /// Every entry older than this is marked stale (`on_roll = "stale"`).
    StaleAll(u64),
}

/// Replay one cache directory's invalidation journal from disk.
///
/// Returns the records still in force, the newest epoch any record states (the counter a restart
/// resumes at), and the newest `clear` epoch (entries older than it are dropped whatever their URL).
/// Read by the supervisor's shared-index scan and by [`DiskBacking::open`].
pub fn read_journal(root: &Path) -> (Vec<JournalRecord>, u64, u64) {
    let journal_path = root.join(".journal");
    let mut records = Vec::new();
    let mut epoch_floor = 0u64;
    let mut clear_floor = 0u64;
    let Ok(text) = fs::read_to_string(&journal_path) else {
        return (records, epoch_floor, clear_floor);
    };
    for line in text.lines() {
        let Some(record) = parse_journal_line(line) else {
            continue;
        };
        match &record {
            JournalRecord::Floor(epoch) => epoch_floor = epoch_floor.max(*epoch),
            JournalRecord::Clear(epoch) => {
                epoch_floor = epoch_floor.max(*epoch);
                clear_floor = clear_floor.max(*epoch);
                records.clear();
            }
            JournalRecord::HardUrl(_, epoch)
            | JournalRecord::HardPrefix(_, epoch)
            | JournalRecord::HardTags(_, epoch)
            | JournalRecord::SoftUrl(_, epoch)
            | JournalRecord::StaleAll(epoch) => epoch_floor = epoch_floor.max(*epoch),
        }
        records.push(record);
    }
    (records, epoch_floor, clear_floor)
}

/// The journal text after a scan: the floor epoch, plus every purge record that still names an
/// entry which remains on disk.
///
/// A record is only needed for files older than itself (`entry.epoch < record.epoch`). Once the
/// oldest remaining file is at or above a record's epoch, no file on disk can still be affected by
/// it — every later write is stamped at or above the floor — so the record can be dropped. That
/// keeps soft-purge records (whose files are left in place, with their original lifetime) across
/// restarts, without the journal growing for ever.
fn retained_journal_text(
    floor: u64,
    records: &[JournalRecord],
    oldest_remaining: Option<u64>,
) -> String {
    let mut text = format!("epoch {floor}\n");
    let Some(oldest) = oldest_remaining else {
        return text;
    };
    for record in records {
        let epoch = match record {
            JournalRecord::Floor(_) => continue,
            JournalRecord::Clear(epoch)
            | JournalRecord::HardUrl(_, epoch)
            | JournalRecord::HardPrefix(_, epoch)
            | JournalRecord::HardTags(_, epoch)
            | JournalRecord::SoftUrl(_, epoch)
            | JournalRecord::StaleAll(epoch) => *epoch,
        };
        if epoch > oldest {
            text.push_str(&journal_line(record));
        }
    }
    text
}

/// Compact one cache directory's journal down to the floor epoch and the records that still
/// affect a remaining file. See [`retained_journal_text`] for why.
pub fn compact_journal_at(
    root: &Path,
    floor: u64,
    oldest_remaining: Option<u64>,
) -> io::Result<()> {
    let journal_path = root.join(".journal");
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut journal = options.open(&journal_path)?;
    let records = load_records(&journal_path);
    let text = retained_journal_text(floor, &records, oldest_remaining);
    rewrite_journal(&mut journal, &text)
}

/// The records a journal file holds, for compaction by a caller that did not build a [`DiskBacking`].
fn load_records(journal_path: &Path) -> Vec<JournalRecord> {
    let Ok(text) = fs::read_to_string(journal_path) else {
        return Vec::new();
    };
    let mut records: Vec<JournalRecord> = text.lines().filter_map(parse_journal_line).collect();
    // A clear subsumes every earlier record, the same rule the in-memory journal applies.
    if let Some(clear_index) = records
        .iter()
        .rposition(|record| matches!(record, JournalRecord::Clear(_)))
    {
        records.drain(0..clear_index);
    }
    records
}

/// Append one record to a cache directory's journal with a single whole-line write.
///
/// The shared-index store appends from multiple worker processes; each append is one `write_all` on
/// an `O_APPEND` descriptor, so two workers' lines cannot interleave.
pub fn append_journal_at(root: &Path, record: &JournalRecord) -> io::Result<()> {
    let journal_path = root.join(".journal");
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut journal = options.open(&journal_path)?;
    let line = journal_line(record);
    journal.write_all(line.as_bytes())?;
    journal.flush()
}

/// The journal, its in-memory record list, and the disk backing a store uses.
pub struct DiskBacking {
    pub root: PathBuf,
    pub fingerprint: u64,
    _lock: DirLock,
    journal: Mutex<File>,
    records: Mutex<Vec<JournalRecord>>,
    /// The newest epoch any record states, so a restart resumes the counter instead of resetting it.
    epoch_floor: AtomicU64,
    /// The newest `clear` epoch; entries older than it are dropped whatever their URL.
    clear_floor: AtomicU64,
    pub write_failures: AtomicU64,
    pub corrupt_files: AtomicU64,
    /// True while the startup scan has not finished.
    pub loading: AtomicBool,
    pub loaded: AtomicU64,
}

impl std::fmt::Debug for DiskBacking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskBacking")
            .field("root", &self.root)
            .field("loading", &self.loading.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl DiskBacking {
    /// Open the directory, take its lock, replay the journal, and open it for appending.
    pub fn open(root: &Path, fingerprint: u64) -> io::Result<Arc<Self>> {
        let lock = lock_directory(root)?;
        let journal_path = root.join(".journal");
        let mut records = Vec::new();
        let mut epoch_floor = 0u64;
        let mut clear_floor = 0u64;
        let mut existing = String::new();
        if let Ok(text) = fs::read_to_string(&journal_path) {
            existing = text.clone();
            for line in text.lines() {
                let Some(record) = parse_journal_line(line) else {
                    continue;
                };
                match &record {
                    JournalRecord::Floor(epoch) => epoch_floor = epoch_floor.max(*epoch),
                    JournalRecord::Clear(epoch) => {
                        epoch_floor = epoch_floor.max(*epoch);
                        clear_floor = clear_floor.max(*epoch);
                        records.clear();
                    }
                    JournalRecord::HardUrl(_, epoch)
                    | JournalRecord::HardPrefix(_, epoch)
                    | JournalRecord::HardTags(_, epoch)
                    | JournalRecord::SoftUrl(_, epoch)
                    | JournalRecord::StaleAll(epoch) => epoch_floor = epoch_floor.max(*epoch),
                }
                records.push(record);
            }
        }
        let mut options = OpenOptions::new();
        // Read + write rather than append: Windows refuses `set_len` on a handle opened for append, and
        // compaction truncates the journal. Writes seek to the end first.
        options.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let journal = options.open(&journal_path)?;
        if existing.is_empty() && !records.is_empty() {
            let _ = journal.set_len(0);
        }
        Ok(Arc::new(DiskBacking {
            root: root.to_path_buf(),
            fingerprint,
            _lock: lock,
            journal: Mutex::new(journal),
            records: Mutex::new(records),
            epoch_floor: AtomicU64::new(epoch_floor),
            clear_floor: AtomicU64::new(clear_floor),
            write_failures: AtomicU64::new(0),
            corrupt_files: AtomicU64::new(0),
            loading: AtomicBool::new(true),
            loaded: AtomicU64::new(0),
        }))
    }

    /// The newest epoch the journal states, so a restart does not reset the invalidation counter.
    pub fn restored_epoch(&self) -> u64 {
        self.epoch_floor.load(Ordering::Acquire)
    }

    /// The newest `clear` epoch; entries older than it are dropped whatever their URL.
    pub fn clear_floor(&self) -> u64 {
        self.clear_floor.load(Ordering::Acquire)
    }

    /// The records a scan must apply to each loaded entry.
    pub fn records(&self) -> Vec<JournalRecord> {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Append one record to the journal and its in-memory list.
    pub fn record(&self, record: JournalRecord) {
        let epoch = match &record {
            JournalRecord::Floor(epoch)
            | JournalRecord::Clear(epoch)
            | JournalRecord::HardUrl(_, epoch)
            | JournalRecord::HardPrefix(_, epoch)
            | JournalRecord::HardTags(_, epoch)
            | JournalRecord::SoftUrl(_, epoch)
            | JournalRecord::StaleAll(epoch) => *epoch,
        };
        {
            let mut records = self
                .records
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let JournalRecord::Clear(_) = record {
                records.clear();
                self.epoch_floor.fetch_max(epoch, Ordering::AcqRel);
                self.clear_floor.fetch_max(epoch, Ordering::AcqRel);
                // A clear subsumes every earlier record; rewrite the journal to just the clear.
                let mut journal = self
                    .journal
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let line = format!("clear {epoch}\n");
                if rewrite_journal(&mut journal, &line).is_err() {
                    self.write_failures.fetch_add(1, Ordering::Relaxed);
                }
                records.push(record);
                return;
            }
            records.push(record.clone());
        }
        self.epoch_floor.fetch_max(epoch, Ordering::AcqRel);
        let line = journal_line(&record);
        let mut journal = self
            .journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if append_journal(&mut journal, &line).is_err() {
            self.write_failures.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Rewrite the journal after a scan has applied every record to loaded entries: the floor
    /// epoch, plus the records that still name a file remaining on disk (see
    /// [`retained_journal_text`]).
    pub fn compact_journal(&self, oldest_remaining: Option<u64>) {
        let floor = self.epoch_floor.load(Ordering::Acquire);
        let text = {
            let records = self
                .records
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            retained_journal_text(floor, &records, oldest_remaining)
        };
        let mut journal = self
            .journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = rewrite_journal(&mut journal, &text);
    }

    /// Start the background scan over this directory.
    pub fn start_scan(self: &Arc<Self>, store: Weak<Store>) {
        let backing = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("volucer-cache-load".to_string())
            .spawn(move || {
                backing.scan(store);
            });
        if spawned.is_err() {
            self.loading.store(false, Ordering::Release);
        }
    }

    fn scan(self: &Arc<Self>, store: Weak<Store>) {
        let oldest_remaining;
        loop {
            let Some(store) = store.upgrade() else {
                self.loading.store(false, Ordering::Release);
                return;
            };
            let start_generation = store.invalidation();
            let records = self.records();
            let floor = self.clear_floor.load(Ordering::Acquire);
            let mut restart = false;
            let mut oldest: Option<u64> = None;
            let mut files = Vec::new();
            collect_files(&self.root, &mut files);
            for path in files {
                if store.invalidation() != start_generation {
                    restart = true;
                    break;
                }
                match self.load_file(&path, &records, floor, &store, start_generation) {
                    Ok((admitted, epoch)) => {
                        if admitted {
                            self.loaded.fetch_add(1, Ordering::Relaxed);
                        }
                        if let Some(epoch) = epoch {
                            oldest = Some(oldest.map_or(epoch, |known| known.min(epoch)));
                        }
                    }
                    Err(_) => restart = true,
                }
            }
            if restart {
                // A purge or clear landed while this scan was running. The in-memory store already
                // applied it to entries admitted so far; scan again for the rest, against the updated
                // journal and a fresh generation.
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            oldest_remaining = oldest;
            break;
        }
        self.compact_journal(oldest_remaining);
        self.loading.store(false, Ordering::Release);
    }

    /// Load one file, returning whether it was newly admitted and, if it remains on disk (an
    /// admitted entry, an already-loaded one, or a file that could not be removed), its epoch.
    fn load_file(
        &self,
        path: &Path,
        records: &[JournalRecord],
        floor: u64,
        store: &Arc<Store>,
        start_generation: u64,
    ) -> Result<(bool, Option<u64>), ()> {
        let loaded = match read_entry(path, self.fingerprint) {
            Ok(entry) => entry,
            Err(LoadError::Invalid) => {
                // A file may have been admitted by an earlier pass of this scan (a restart due to a
                // concurrent purge), in which case it must not be deleted as corrupt.
                if store.is_loaded_path(path) {
                    return Ok((false, None));
                }
                self.corrupt_files.fetch_add(1, Ordering::Relaxed);
                let _ = fs::remove_file(path);
                return Ok((false, None));
            }
            Err(LoadError::Expired) => {
                if !store.is_loaded_path(path) {
                    let _ = fs::remove_file(path);
                }
                return Ok((false, None));
            }
            Err(LoadError::Io) => return Ok((false, None)),
        };
        let epoch = loaded.entry.epoch;
        if store.is_loaded_path(path) {
            // Admitted by an earlier pass of this scan; it still counts as a remaining file so
            // its epoch keeps the purge records that name it.
            return Ok((false, Some(epoch)));
        }
        let url = loaded.key.primary().url();
        match journal_decision(records, floor, &loaded.entry, url) {
            JournalDecision::Drop => {
                // Unmap before deleting (Windows refuses to delete a mapped file); the mapping
                // removes the file when this local `loaded` is dropped.
                loaded.mapping.remove_on_drop.store(true, Ordering::Release);
                drop(loaded);
                // If the delete still failed, the file is on disk and the purge record must be
                // kept for the next restart rather than compacted away.
                if path.exists() {
                    Ok((false, Some(epoch)))
                } else {
                    Ok((false, None))
                }
            }
            JournalDecision::Stale => {
                let mut entry = loaded.entry;
                let now = Instant::now();
                entry.lifetime = Duration::ZERO;
                entry.timing.stored_at = now;
                entry.timing.purged_at = Some(now);
                let stale = entry
                    .metadata
                    .stale_while_revalidate
                    .unwrap_or_default()
                    .max(entry.metadata.stale_if_error.unwrap_or_default());
                if stale.is_zero() {
                    let _ = fs::remove_file(path);
                    return Ok((false, None));
                }
                store
                    .admit_loaded(
                        loaded.key,
                        entry,
                        loaded.mapping,
                        loaded.file_len,
                        start_generation,
                        Some(now.checked_add(stale).unwrap_or(now)),
                    )
                    .map(|admitted| (admitted, admitted.then_some(epoch)))
            }
            JournalDecision::Keep => store
                .admit_loaded(
                    loaded.key,
                    loaded.entry,
                    loaded.mapping,
                    loaded.file_len,
                    start_generation,
                    None,
                )
                .map(|admitted| (admitted, admitted.then_some(epoch))),
        }
    }
}

pub(crate) enum LoadError {
    Invalid,
    Expired,
    Io,
}

pub(crate) enum JournalDecision {
    Keep,
    Stale,
    Drop,
}

pub(crate) fn journal_decision(
    records: &[JournalRecord],
    floor: u64,
    entry: &Entry,
    url: &UrlParts,
) -> JournalDecision {
    // `floor` is the newest clear, not the newest purge: a purge names a selector and is matched
    // below, whereas a clear drops everything that existed when it ran.
    if entry.epoch < floor {
        return JournalDecision::Drop;
    }
    let mut decision = JournalDecision::Keep;
    for record in records {
        match record {
            JournalRecord::Floor(_) => {}
            JournalRecord::Clear(epoch) => {
                if entry.epoch < *epoch {
                    return JournalDecision::Drop;
                }
            }
            JournalRecord::HardUrl(selector, epoch) if entry.epoch < *epoch => {
                if url.matches(selector) {
                    return JournalDecision::Drop;
                }
            }
            JournalRecord::HardPrefix(prefix, epoch) if entry.epoch < *epoch => {
                if url.path.starts_with(prefix) {
                    return JournalDecision::Drop;
                }
            }
            JournalRecord::HardTags(tags, epoch) if entry.epoch < *epoch => {
                if entry
                    .metadata
                    .tags
                    .iter()
                    .any(|tag| tags.iter().any(|banned| banned == tag))
                {
                    return JournalDecision::Drop;
                }
            }
            JournalRecord::SoftUrl(selector, epoch) if entry.epoch < *epoch => {
                if url.matches(selector) {
                    decision = JournalDecision::Stale;
                }
            }
            JournalRecord::StaleAll(epoch) if entry.epoch < *epoch => {
                decision = JournalDecision::Stale;
            }
            _ => {}
        }
    }
    decision
}

/// Read and parse one file into a mapped entry.
#[allow(unsafe_code)]
fn read_entry(path: &Path, expected_fingerprint: u64) -> Result<LoadedEntry, LoadError> {
    let file = File::open(path).map_err(|_| LoadError::Io)?;
    let file_len = file.metadata().map_err(|_| LoadError::Io)?.len() as usize;
    if file_len < PREFIX_LEN {
        return Err(LoadError::Invalid);
    }
    // SAFETY: the file is opened read-only and never modified while mapped; a cache directory is owned
    // and exclusively locked by this process. The mapping stays alive inside the `Bytes` owner.
    let map = unsafe { MmapOptions::new().map(&file) }.map_err(|_| LoadError::Invalid)?;
    let bytes = &map[..];
    let header = parse_header(bytes, expected_fingerprint)?;
    let remove_on_drop = Arc::new(AtomicBool::new(false));
    let owner = MappedFile {
        map: Some(map),
        path: path.to_path_buf(),
        remove_on_drop: Arc::clone(&remove_on_drop),
    };
    let all = Bytes::from_owner(owner);
    let body = all.slice(header.body_offset..header.body_offset + header.body_len);
    let now = Instant::now();
    let now_wall = SystemTime::now();
    let age_offset = now_wall
        .duration_since(header.stored_wall)
        .unwrap_or(Duration::ZERO);
    let stale = header
        .metadata
        .stale_while_revalidate
        .unwrap_or_default()
        .max(header.metadata.stale_if_error.unwrap_or_default());
    let lifetime = header.lifetime;
    if age_offset > lifetime.saturating_add(stale) {
        return Err(LoadError::Expired);
    }
    let entry = Entry {
        response: StoredResponse {
            status: header.status,
            headers: header.headers,
            body,
        },
        timing: EntryTiming {
            stored_at: now,
            stored_wall: header.stored_wall,
            date: header.date,
            age_offset,
            purged_at: None,
        },
        metadata: header.metadata,
        lifetime,
        tags: header.tags,
        epoch: header.epoch,
    };
    Ok(LoadedEntry {
        key: header.key,
        entry,
        mapping: DiskMapping {
            remove_on_drop,
            keep_files: Arc::new(AtomicBool::new(false)),
            path: path.to_path_buf(),
        },
        file_len,
    })
}

pub(crate) struct ParsedHeader {
    pub(crate) key: VariantKey,
    pub(crate) status: u16,
    pub(crate) headers: Vec<(HeaderName, HeaderValue)>,
    pub(crate) metadata: CachingMetadata,
    pub(crate) tags: Vec<String>,
    pub(crate) stored_wall: SystemTime,
    pub(crate) date: SystemTime,
    pub(crate) lifetime: Duration,
    pub(crate) epoch: u64,
    pub(crate) body_len: usize,
    pub(crate) body_offset: usize,
}

fn parse_header(bytes: &[u8], expected_fingerprint: u64) -> Result<ParsedHeader, LoadError> {
    let mut r = Reader::new(bytes);
    let magic = r.take(8).map_err(|_| LoadError::Invalid)?;
    if magic != MAGIC {
        return Err(LoadError::Invalid);
    }
    let version = r.u16().map_err(|_| LoadError::Invalid)?;
    if version != FORMAT_VERSION {
        return Err(LoadError::Invalid);
    }
    let header_len = r.u32().map_err(|_| LoadError::Invalid)? as usize;
    let checksum = r.u32().map_err(|_| LoadError::Invalid)?;
    if PREFIX_LEN + header_len > bytes.len() {
        return Err(LoadError::Invalid);
    }
    let header = &bytes[PREFIX_LEN..PREFIX_LEN + header_len];
    if fnv1a32(header) != checksum {
        return Err(LoadError::Invalid);
    }
    let mut r = Reader::new(header);
    let fingerprint = r.u64().map_err(|_| LoadError::Invalid)?;
    if fingerprint != expected_fingerprint {
        return Err(LoadError::Invalid);
    }
    let stored_wall = read_system_time(&mut r)?;
    let date = read_system_time(&mut r)?;
    let lifetime = read_duration(&mut r)?;
    let swr = read_opt_duration(&mut r)?;
    let sie = read_opt_duration(&mut r)?;
    let epoch = r.u64().map_err(|_| LoadError::Invalid)?;
    let status = r.u16().map_err(|_| LoadError::Invalid)?;
    let body_len = r.u64().map_err(|_| LoadError::Invalid)? as usize;
    if PREFIX_LEN + header_len + body_len != bytes.len() {
        return Err(LoadError::Invalid);
    }
    let primary_bytes = r.bytes().map_err(|_| LoadError::Invalid)?.to_vec();
    let variant_bytes = r.bytes().map_err(|_| LoadError::Invalid)?.to_vec();
    let scheme = r.string().map_err(|_| LoadError::Invalid)?;
    let host = r.string().map_err(|_| LoadError::Invalid)?;
    let path = r.string().map_err(|_| LoadError::Invalid)?;
    let query = r.string().map_err(|_| LoadError::Invalid)?;
    let header_count = r.u32().map_err(|_| LoadError::Invalid)? as usize;
    let mut headers = Vec::with_capacity(header_count.min(64));
    for _ in 0..header_count {
        let name = r.bytes().map_err(|_| LoadError::Invalid)?;
        let value = r.bytes().map_err(|_| LoadError::Invalid)?;
        let name = HeaderName::from_bytes(name).map_err(|_| LoadError::Invalid)?;
        let value = HeaderValue::from_bytes(value).map_err(|_| LoadError::Invalid)?;
        headers.push((name, value));
    }
    let vary_count = r.u32().map_err(|_| LoadError::Invalid)? as usize;
    let mut vary = Vec::with_capacity(vary_count.min(32));
    for _ in 0..vary_count {
        vary.push(r.string().map_err(|_| LoadError::Invalid)?);
    }
    let tag_count = r.u32().map_err(|_| LoadError::Invalid)? as usize;
    let mut tags = Vec::with_capacity(tag_count.min(CachingMetadata::MAX_TAGS));
    for _ in 0..tag_count {
        tags.push(r.string().map_err(|_| LoadError::Invalid)?);
    }
    if r.remaining() != 0 {
        return Err(LoadError::Invalid);
    }
    let mut metadata = CachingMetadata::parse(&headers, stored_wall, false);
    metadata.vary = vary;
    metadata.tags = tags.clone();
    metadata.stale_while_revalidate = swr;
    metadata.stale_if_error = sie;
    let url = UrlParts {
        scheme,
        host,
        path,
        query,
    };
    let primary = PrimaryKey::from_persisted(primary_bytes, url);
    let key = VariantKey::from_persisted(primary, variant_bytes);
    Ok(ParsedHeader {
        key,
        status,
        headers,
        metadata,
        tags,
        stored_wall,
        date,
        lifetime,
        epoch,
        body_len,
        body_offset: PREFIX_LEN + header_len,
    })
}

/// One entry decoded from the same header+body blob encoding the disk driver writes.
///
/// The shared store keeps its entries in this encoding too — one contiguous `[header][body]` span
/// in the shared mapping — so a hit decodes with the same parser a disk hit uses and the two cannot
/// disagree about what an entry means.
#[cfg(target_os = "linux")]
pub(crate) struct DecodedBlob {
    pub key: VariantKey,
    pub status: u16,
    pub headers: Vec<(HeaderName, HeaderValue)>,
    pub metadata: CachingMetadata,
    pub tags: Vec<String>,
    pub stored_wall: SystemTime,
    pub date: SystemTime,
    pub lifetime: Duration,
    pub epoch: u64,
    pub body_offset: usize,
    pub body_len: usize,
}

/// Decode one `[header][body]` blob, or `None` when it is corrupt or from another policy.
#[cfg(target_os = "linux")]
pub(crate) fn decode_blob(bytes: &[u8], expected_fingerprint: u64) -> Option<DecodedBlob> {
    let parsed = parse_header(bytes, expected_fingerprint).ok()?;
    Some(DecodedBlob {
        key: parsed.key,
        status: parsed.status,
        headers: parsed.headers,
        metadata: parsed.metadata,
        tags: parsed.tags,
        stored_wall: parsed.stored_wall,
        date: parsed.date,
        lifetime: parsed.lifetime,
        epoch: parsed.epoch,
        body_offset: parsed.body_offset,
        body_len: parsed.body_len,
    })
}

/// The header bytes for one entry. The body follows unchanged.
pub fn encode_header(entry: &Entry, key: &VariantKey, fingerprint: u64) -> Vec<u8> {
    let mut header = Vec::with_capacity(256);
    put_u64(&mut header, fingerprint);
    put_system_time(&mut header, entry.timing.stored_wall);
    put_system_time(&mut header, entry.timing.date);
    put_duration(&mut header, entry.lifetime);
    put_opt_duration(&mut header, entry.metadata.stale_while_revalidate);
    put_opt_duration(&mut header, entry.metadata.stale_if_error);
    put_u64(&mut header, entry.epoch);
    put_u16(&mut header, entry.response.status);
    put_u64(&mut header, entry.response.body.len() as u64);
    let primary = key.primary();
    put_bytes(&mut header, primary.as_bytes());
    put_bytes(&mut header, key.as_bytes());
    put_str(&mut header, &primary.url().scheme);
    put_str(&mut header, &primary.url().host);
    put_str(&mut header, &primary.url().path);
    put_str(&mut header, &primary.url().query);
    put_u32(&mut header, entry.response.headers.len() as u32);
    for (name, value) in &entry.response.headers {
        put_bytes(&mut header, name.as_str().as_bytes());
        put_bytes(&mut header, value.as_bytes());
    }
    put_u32(&mut header, entry.metadata.vary.len() as u32);
    for field in &entry.metadata.vary {
        put_str(&mut header, field);
    }
    put_u32(&mut header, entry.tags.len() as u32);
    for tag in &entry.tags {
        put_str(&mut header, tag);
    }
    let checksum = fnv1a32(&header);
    let mut out = Vec::with_capacity(PREFIX_LEN + header.len());
    out.extend_from_slice(MAGIC);
    put_u16(&mut out, FORMAT_VERSION);
    put_u32(&mut out, header.len() as u32);
    put_u32(&mut out, checksum);
    out.extend_from_slice(&header);
    out
}

/// The disk file a fill should write: the temp path, then the final unique path.
pub struct WritePlan {
    pub directory: PathBuf,
    pub temporary: PathBuf,
    pub final_path: PathBuf,
}

/// Choose a unique path for a new revision of `key`.
pub fn plan_write(root: &Path, key: &[u8]) -> io::Result<WritePlan> {
    let digest = key_digest(key);
    let text = hex128(digest);
    let directory = root.join(&text[0..2]).join(&text[2..4]);
    fs::create_dir_all(&directory)?;
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let pid = std::process::id();
    let name = format!("{text}-{pid:x}-{nanos:x}-{sequence:x}.cache");
    let final_path = directory.join(&name);
    let temporary = directory.join(format!("{name}.tmp"));
    Ok(WritePlan {
        directory,
        temporary,
        final_path,
    })
}

/// Write the header and body to the temporary path and rename it into place.
pub fn write_entry(plan: &WritePlan, header: &[u8], body: &[u8]) -> io::Result<u64> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&plan.temporary)?;
    let result = (|| -> io::Result<u64> {
        file.write_all(header)?;
        file.write_all(body)?;
        file.flush()?;
        let len = (header.len() + body.len()) as u64;
        drop(file);
        fs::rename(&plan.temporary, &plan.final_path)?;
        Ok(len)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&plan.temporary);
    }
    result
}

/// Map a published cache file read-only and parse it into a [`ParsedHeader`] and its body bytes.
///
/// Shared by the shared-index store's hits and by the supervisor's startup scan, which only needs
/// the header and must not keep the mapping alive past the scan.
#[allow(unsafe_code)]
#[cfg(target_os = "linux")]
pub(crate) fn map_file(
    path: &Path,
    expected_fingerprint: u64,
) -> std::result::Result<(ParsedHeader, Bytes, DiskMapping), LoadError> {
    let file = File::open(path).map_err(|_| LoadError::Io)?;
    let file_len = file.metadata().map_err(|_| LoadError::Io)?.len() as usize;
    if file_len < PREFIX_LEN {
        return Err(LoadError::Invalid);
    }
    // SAFETY: the file was published by a rename and is never mutated afterwards; the mapping stays
    // alive inside the `Bytes` owner.
    let map = unsafe { MmapOptions::new().map(&file) }.map_err(|_| LoadError::Invalid)?;
    let header = parse_header(&map, expected_fingerprint)?;
    let remove_on_drop = Arc::new(AtomicBool::new(false));
    let owner = MappedFile {
        map: Some(map),
        path: path.to_path_buf(),
        remove_on_drop: Arc::clone(&remove_on_drop),
    };
    let all = Bytes::from_owner(owner);
    let body = all.slice(header.body_offset..header.body_offset + header.body_len);
    Ok((
        header,
        body,
        DiskMapping {
            remove_on_drop,
            keep_files: Arc::new(AtomicBool::new(false)),
            path: path.to_path_buf(),
        },
    ))
}

/// The relative path a cache file was published at, from a [`WritePlan`]: `xx/yy/<name>.cache`.
#[cfg(target_os = "linux")]
pub fn relative_path(plan: &WritePlan, root: &Path) -> Option<PathBuf> {
    plan.final_path
        .strip_prefix(root)
        .ok()
        .map(Path::to_path_buf)
}

/// Reject a relative file name that could walk out of its cache directory.
///
/// The index is shared memory that a killed worker could leave half-written, so a filename read back
/// out of it is never trusted as a path: only `xx/yy/<name>.cache` with no `.`/`..` component is
/// resolved under `root`.
pub fn under_root(root: &Path, relative: &str) -> Option<PathBuf> {
    let candidate = Path::new(relative);
    if candidate.is_absolute() {
        return None;
    }
    let mut parts = 0usize;
    for component in candidate.components() {
        match component {
            std::path::Component::Normal(part) => {
                if part.to_str().is_none_or(|text| text.is_empty()) {
                    return None;
                }
                parts += 1;
            }
            _ => return None,
        }
    }
    (parts == 3).then(|| root.join(candidate))
}

/// Everything a startup scan needs to admit one existing file into a fresh shared region.
#[cfg(target_os = "linux")]
pub(crate) struct ScannedEntry {
    pub header: ParsedHeader,
    pub file_len: usize,
}

/// Parse one cache file for the supervisor's startup scan, without keeping its mapping.
#[allow(unsafe_code)]
#[cfg(target_os = "linux")]
pub(crate) fn scan_file(
    path: &Path,
    expected_fingerprint: u64,
) -> std::result::Result<ScannedEntry, LoadError> {
    let file = File::open(path).map_err(|_| LoadError::Io)?;
    let file_len = file.metadata().map_err(|_| LoadError::Io)?.len() as usize;
    if file_len < PREFIX_LEN {
        return Err(LoadError::Invalid);
    }
    // SAFETY: the cache directory is locked for the deployment's lifetime while the scan runs; the
    // mapping is dropped when this function returns.
    let map = unsafe { MmapOptions::new().map(&file) }.map_err(|_| LoadError::Invalid)?;
    let header = parse_header(&map, expected_fingerprint)?;
    let now_wall = SystemTime::now();
    let age_offset = now_wall
        .duration_since(header.stored_wall)
        .unwrap_or(Duration::ZERO);
    let stale = header
        .metadata
        .stale_while_revalidate
        .unwrap_or_default()
        .max(header.metadata.stale_if_error.unwrap_or_default());
    if age_offset > header.lifetime.saturating_add(stale) {
        return Err(LoadError::Expired);
    }
    Ok(ScannedEntry { header, file_len })
}

/// Why a file read back for a shared-index hit was not usable.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadMiss {
    /// The file is gone (unlinked by a removal) or unreadable.
    Missing,
    /// The file failed validation: corrupt header, wrong policy, or truncated.
    Invalid,
    /// The entry is past its last servable instant.
    Expired,
}

/// Map one file for a shared-index hit and verify it is servable at `now_wall`.
///
/// The body `Bytes` handed to the caller is a slice of the mapping's owner, so a hit serves the page
/// cache zero-copy. Expiry is the caller's call (the shared index keeps its own monotonic `dead_at`),
/// but a file whose age already exceeds its lifetime plus stale window can never be served and is
/// reported as [`ReadMiss::Expired`] so the caller can drop its index entry.
#[cfg(target_os = "linux")]
pub(crate) fn map_hit(
    path: &Path,
    expected_fingerprint: u64,
    now_wall: SystemTime,
) -> std::result::Result<(ParsedHeader, Bytes, DiskMapping), ReadMiss> {
    let mapped = match map_file(path, expected_fingerprint) {
        Ok(mapped) => mapped,
        Err(LoadError::Invalid) => return Err(ReadMiss::Invalid),
        Err(LoadError::Expired) => return Err(ReadMiss::Expired),
        Err(LoadError::Io) => return Err(ReadMiss::Missing),
    };
    let (header, body, mapping) = mapped;
    let age_offset = now_wall
        .duration_since(header.stored_wall)
        .unwrap_or(Duration::ZERO);
    let stale = header
        .metadata
        .stale_while_revalidate
        .unwrap_or_default()
        .max(header.metadata.stale_if_error.unwrap_or_default());
    if age_offset > header.lifetime.saturating_add(stale) {
        return Err(ReadMiss::Expired);
    }
    Ok((header, body, mapping))
}

/// Map the freshly written file and return the body bytes, keeping the mapping alive in their owner.
#[allow(unsafe_code)]
pub fn map_written(
    path: &Path,
    body_offset: usize,
    body_len: usize,
) -> io::Result<(Bytes, DiskMapping)> {
    let file = File::open(path)?;
    // SAFETY: the file was just written by this process and is never mutated after publication; the
    // mapping stays alive inside the `Bytes` owner.
    let map = unsafe { MmapOptions::new().map(&file)? };
    let remove_on_drop = Arc::new(AtomicBool::new(false));
    let owner = MappedFile {
        map: Some(map),
        path: path.to_path_buf(),
        remove_on_drop: Arc::clone(&remove_on_drop),
    };
    let bytes = Bytes::from_owner(owner);
    let body = bytes.slice(body_offset..body_offset + body_len);
    Ok((
        body,
        DiskMapping {
            remove_on_drop,
            keep_files: Arc::new(AtomicBool::new(false)),
            path: path.to_path_buf(),
        },
    ))
}

fn append_journal(journal: &mut File, line: &str) -> io::Result<()> {
    use std::io::Seek;
    journal.seek(std::io::SeekFrom::End(0))?;
    journal.write_all(line.as_bytes())?;
    journal.flush()
}

fn rewrite_journal(journal: &mut File, line: &str) -> io::Result<()> {
    use std::io::Seek;
    journal.set_len(0)?;
    journal.seek(std::io::SeekFrom::Start(0))?;
    journal.write_all(line.as_bytes())?;
    journal.flush()
}

pub(crate) fn collect_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_files(&path, out);
        } else if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext == "cache")
        {
            out.push(path);
        }
    }
}

/// A stable 128-bit FNV-1a digest of a key, used only for the file name.
fn key_digest(key: &[u8]) -> u128 {
    const OFFSET_A: u64 = 0xcbf2_9ce4_8422_2325;
    const OFFSET_B: u64 = 0x9e37_79b9_7f4a_7c15;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut a = OFFSET_A;
    let mut b = OFFSET_B ^ key.len() as u64;
    for byte in key {
        a ^= u64::from(*byte);
        a = a.wrapping_mul(PRIME);
        b ^= u64::from(*byte).wrapping_add(0x9e37);
        b = b.wrapping_mul(PRIME).rotate_left(7);
    }
    b ^= b >> 32;
    b = b.wrapping_mul(PRIME);
    b ^= b >> 29;
    (u128::from(a) << 64) | u128::from(b)
}

fn hex128(value: u128) -> String {
    let mut out = String::with_capacity(32);
    for shift in (0..32).rev() {
        let nibble = ((value >> (shift * 4)) & 0xf) as u8;
        out.push(char::from(if nibble < 10 {
            b'0' + nibble
        } else {
            b'a' + nibble - 10
        }));
    }
    out
}

fn fnv1a32(bytes: &[u8]) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for byte in bytes {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u32(out, bytes.len() as u32);
    out.extend_from_slice(bytes);
}
fn put_str(out: &mut Vec<u8>, text: &str) {
    put_bytes(out, text.as_bytes());
}
fn put_system_time(out: &mut Vec<u8>, time: SystemTime) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => {
            put_u64(out, duration.as_secs());
            put_u32(out, duration.subsec_nanos());
        }
        Err(err) => {
            put_u64(out, 0);
            put_u32(out, 0);
            let _ = err;
        }
    }
}
fn put_duration(out: &mut Vec<u8>, duration: Duration) {
    put_u64(out, duration.as_secs());
    put_u32(out, duration.subsec_nanos());
}
fn put_opt_duration(out: &mut Vec<u8>, duration: Option<Duration>) {
    match duration {
        Some(duration) => {
            out.push(1);
            put_duration(out, duration);
        }
        None => out.push(0),
    }
}

fn read_system_time(r: &mut Reader<'_>) -> Result<SystemTime, LoadError> {
    let secs = r.u64().map_err(|_| LoadError::Invalid)?;
    let nanos = r.u32().map_err(|_| LoadError::Invalid)?;
    if nanos >= 1_000_000_000 {
        return Err(LoadError::Invalid);
    }
    Ok(UNIX_EPOCH + Duration::new(secs, nanos))
}
fn read_duration(r: &mut Reader<'_>) -> Result<Duration, LoadError> {
    let secs = r.u64().map_err(|_| LoadError::Invalid)?;
    let nanos = r.u32().map_err(|_| LoadError::Invalid)?;
    if nanos >= 1_000_000_000 {
        return Err(LoadError::Invalid);
    }
    Ok(Duration::new(secs, nanos))
}
fn read_opt_duration(r: &mut Reader<'_>) -> Result<Option<Duration>, LoadError> {
    let present = r.u8().map_err(|_| LoadError::Invalid)?;
    match present {
        0 => Ok(None),
        1 => Ok(Some(read_duration(r)?)),
        _ => Err(LoadError::Invalid),
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}
impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Reader { bytes, position: 0 }
    }
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.position)
    }
    fn take(&mut self, len: usize) -> Result<&'a [u8], ()> {
        let end = self.position.checked_add(len).ok_or(())?;
        if end > self.bytes.len() {
            return Err(());
        }
        let slice = &self.bytes[self.position..end];
        self.position = end;
        Ok(slice)
    }
    fn u8(&mut self) -> Result<u8, ()> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, ()> {
        Ok(u16::from_le_bytes(
            self.take(2)?.try_into().map_err(|_| ())?,
        ))
    }
    fn u32(&mut self) -> Result<u32, ()> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().map_err(|_| ())?,
        ))
    }
    fn u64(&mut self) -> Result<u64, ()> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().map_err(|_| ())?,
        ))
    }
    fn bytes(&mut self) -> Result<&'a [u8], ()> {
        let len = self.u32()? as usize;
        self.take(len)
    }
    fn string(&mut self) -> Result<String, ()> {
        let bytes = self.bytes()?;
        String::from_utf8(bytes.to_vec()).map_err(|_| ())
    }
}

fn escape(text: &str) -> String {
    hex(text.as_bytes())
}
fn unescape(text: &str) -> Option<String> {
    if text.is_empty() {
        return Some(String::new());
    }
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    for index in (0..bytes.len()).step_by(2) {
        let high = (bytes[index] as char).to_digit(16)? as u8;
        let low = (bytes[index + 1] as char).to_digit(16)? as u8;
        out.push((high << 4) | low);
    }
    String::from_utf8(out).ok()
}
fn opt_escape(value: Option<&str>) -> String {
    match value {
        Some(text) => escape(text),
        None => "-".to_string(),
    }
}
fn opt_unescape(text: &str) -> Option<Option<String>> {
    if text == "-" {
        Some(None)
    } else {
        Some(Some(unescape(text)?))
    }
}

pub(crate) fn journal_line(record: &JournalRecord) -> String {
    match record {
        JournalRecord::Floor(epoch) => format!("epoch {epoch}\n"),
        JournalRecord::Clear(epoch) => format!("clear {epoch}\n"),
        JournalRecord::HardUrl(selector, epoch) => format!(
            "hard {} {} {} {} {epoch}\n",
            opt_escape(selector.scheme.as_deref()),
            opt_escape(selector.host.as_deref()),
            escape(&selector.path),
            opt_escape(selector.query.as_deref())
        ),
        JournalRecord::HardPrefix(prefix, epoch) => format!("prefix {} {epoch}\n", escape(prefix)),
        JournalRecord::HardTags(tags, epoch) => {
            let joined: Vec<String> = tags.iter().map(|tag| escape(tag)).collect();
            format!("tags {} {epoch}\n", joined.join(","))
        }
        JournalRecord::SoftUrl(selector, epoch) => format!(
            "soft {} {} {} {} {epoch}\n",
            opt_escape(selector.scheme.as_deref()),
            opt_escape(selector.host.as_deref()),
            escape(&selector.path),
            opt_escape(selector.query.as_deref())
        ),
        JournalRecord::StaleAll(epoch) => format!("staleall {epoch}\n"),
    }
}

fn parse_journal_line(line: &str) -> Option<JournalRecord> {
    let parts: Vec<&str> = line.split(' ').collect();
    match parts.first().copied()? {
        "epoch" => Some(JournalRecord::Floor(parts.get(1)?.parse().ok()?)),
        "clear" => Some(JournalRecord::Clear(parts.get(1)?.parse().ok()?)),
        "staleall" => Some(JournalRecord::StaleAll(parts.get(1)?.parse().ok()?)),
        "prefix" => Some(JournalRecord::HardPrefix(
            unescape(parts.get(1)?)?,
            parts.get(2)?.parse().ok()?,
        )),
        "tags" => {
            let tags: Vec<String> = parts
                .get(1)?
                .split(',')
                .filter(|item| !item.is_empty())
                .map(unescape)
                .collect::<Option<Vec<_>>>()?;
            Some(JournalRecord::HardTags(tags, parts.get(2)?.parse().ok()?))
        }
        "hard" | "soft" => {
            let selector = UrlSelector {
                scheme: opt_unescape(parts.get(1)?)?,
                host: opt_unescape(parts.get(2)?)?,
                path: unescape(parts.get(3)?)?,
                query: opt_unescape(parts.get(4)?)?,
            };
            let epoch = parts.get(5)?.parse().ok()?;
            if parts[0] == "hard" {
                Some(JournalRecord::HardUrl(selector, epoch))
            } else {
                Some(JournalRecord::SoftUrl(selector, epoch))
            }
        }
        _ => None,
    }
}
