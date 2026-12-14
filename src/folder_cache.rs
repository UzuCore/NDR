//! Bounded automatic folder-size acceleration. No per-file persistent index:
//! disk records are fixed-size path hashes and last verified totals; live
//! subtree checkpoints own a bounded number of change notification handles.
use crate::{
    cache,
    native::{self, FolderSizeWatch},
    tools::{
        FolderEntryProbe, FolderScanMonitor, FolderSizeSummary,
        folder_size_summary_known_directory, folder_size_summary_known_directory_monitored,
    },
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAGIC: &[u8; 8] = b"NDRFSZ01";
const RECORD_BYTES: usize = 68;
pub const DISK_RECORD_LIMIT: usize = 4096;
pub const DISK_MAX_BYTES: usize = 12 + DISK_RECORD_LIMIT * RECORD_BYTES + 32;
const _: () = assert!(
    DISK_MAX_BYTES * 2 < 600 * 1024,
    "snapshot plus staging bound"
);
const DISK_AGE: u64 = 30 * 24 * 3600;
const TOUCH_AGE: u64 = 24 * 3600;
pub const FULL_AUDIT_AGE: Duration = Duration::from_secs(600);
pub const CHECKPOINT_LIMIT: usize = 256;
const CHECKPOINTS_PER_SCAN: usize = 32;
const CHECKPOINT_DEPTH: usize = 2;
const MIN_CHECKPOINT_ITEMS: u64 = 128;
const CHECKPOINT_IDLE: Duration = Duration::from_secs(180);
#[derive(Clone, Copy)]
struct ScanPolicy {
    budget: usize,
    depth: usize,
    min_items: u64,
}
impl ScanPolicy {
    fn for_media(media: native::FolderSizeMedia) -> Self {
        match media {
            native::FolderSizeMedia::Fast => Self {
                budget: CHECKPOINTS_PER_SCAN,
                depth: CHECKPOINT_DEPTH,
                min_items: MIN_CHECKPOINT_ITEMS,
            },
            native::FolderSizeMedia::Seek | native::FolderSizeMedia::External => Self {
                budget: 16,
                depth: 1,
                min_items: MIN_CHECKPOINT_ITEMS,
            },
            native::FolderSizeMedia::Unknown => Self {
                budget: 24,
                depth: 2,
                min_items: MIN_CHECKPOINT_ITEMS,
            },
        }
    }
}
type Key = [u8; 32];
type Identity = (u32, u64, u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Record {
    identity: Identity,
    bytes: u64,
    seen: u64,
}
type Records = HashMap<Key, Record>;

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn key(path: &Path) -> Key {
    // Exact UTF-16 preserves case-sensitive Windows directories and avoids
    // a plaintext filename/path inventory on disk.
    let mut hash = Sha256::new();
    let mut block = [0u8; 256];
    let mut used = 0;
    for word in path.as_os_str().encode_wide() {
        block[used..used + 2].copy_from_slice(&word.to_le_bytes());
        used += 2;
        if used == block.len() {
            hash.update(block);
            used = 0;
        }
    }
    hash.update(&block[..used]);
    hash.finalize().into()
}
fn live(record: &Record, now: u64) -> bool {
    record.seen <= now && now - record.seen <= DISK_AGE
}
fn trim(records: &mut Records, now: u64) {
    records.retain(|_, r| live(r, now));
    if records.len() > DISK_RECORD_LIMIT {
        let mut order: Vec<_> = records.iter().map(|(k, r)| (*k, r.seen)).collect();
        // Partition only: the eviction set is exactly the same as sorting
        // by (age, key), without paying to order the surviving records.
        let evict = records.len() - (DISK_RECORD_LIMIT - 256);
        order.select_nth_unstable_by_key(evict, |&(k, seen)| (seen, k));
        for (k, _) in order.into_iter().take(evict) {
            records.remove(&k);
        }
    }
}
fn encode(records: &Records) -> Vec<u8> {
    debug_assert!(records.len() <= DISK_RECORD_LIMIT);
    let mut out = Vec::with_capacity(12 + records.len() * RECORD_BYTES + 32);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(records.len() as u32).to_le_bytes());
    let mut ordered: Vec<_> = records.iter().collect();
    ordered.sort_unstable_by_key(|(k, _)| **k);
    for (k, r) in ordered {
        out.extend_from_slice(k);
        out.extend_from_slice(&r.identity.0.to_le_bytes());
        for n in [r.identity.1, r.identity.2, r.bytes, r.seen] {
            out.extend_from_slice(&n.to_le_bytes());
        }
    }
    let hash = Sha256::digest(&out);
    out.extend_from_slice(&hash);
    out
}
fn decode(data: &[u8], now: u64) -> Option<Records> {
    if data.len() < 44 || data.len() > DISK_MAX_BYTES || &data[..8] != MAGIC {
        return None;
    }
    let count = u32::from_le_bytes(data[8..12].try_into().ok()?) as usize;
    if count > DISK_RECORD_LIMIT || data.len() != 12 + count * RECORD_BYTES + 32 {
        return None;
    }
    let end = data.len() - 32;
    if Sha256::digest(&data[..end])[..] != data[end..] {
        return None;
    }
    let mut out = Records::with_capacity(count);
    for row in data[12..end].as_chunks::<RECORD_BYTES>().0 {
        let k = row[..32].try_into().ok()?;
        let u64_at = |i: usize| u64::from_le_bytes(row[i..i + 8].try_into().unwrap());
        let record = Record {
            identity: (
                u32::from_le_bytes(row[32..36].try_into().ok()?),
                u64_at(36),
                u64_at(44),
            ),
            bytes: u64_at(52),
            seen: u64_at(60),
        };
        if live(&record, now) {
            out.insert(k, record);
        }
    }
    Some(out)
}
fn read_records(path: &Path) -> Records {
    if crate::fsops::ensure_plain_path(path).is_err() {
        return Records::new();
    }
    let Ok(file) = fs::File::open(path) else {
        return Records::new();
    };
    let Ok(meta) = file.metadata() else {
        return Records::new();
    };
    if !meta.is_file() || meta.len() > DISK_MAX_BYTES as u64 {
        return Records::new();
    }
    let mut data = Vec::with_capacity(meta.len() as usize);
    if file
        .take(DISK_MAX_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .is_err()
    {
        return Records::new();
    }
    decode(&data, now_seconds()).unwrap_or_default()
}

/// Immutable copy of a cache record. Identity verification can perform
/// filesystem I/O without holding the shared disk-cache mutex.
#[derive(Clone, Copy)]
pub struct DiskHint(Record);
impl DiskHint {
    pub fn validated(self, path: &Path) -> Option<u64> {
        (live(&self.0, now_seconds())
            && native::folder_size_identity(path) == Some(self.0.identity))
        .then_some(self.0.bytes)
    }
}

/// Shared by the low-priority folder workers. Cache failure never
/// prevents calculation. A fixed staging name is protected by an exclusive
/// Windows file handle; concurrent instances merge rather than overwrite.
pub struct DiskStore {
    root: PathBuf,
    records: Records,
    dirty: Records,
    enabled: bool,
}
impl DiskStore {
    pub fn open(profile: &Path, enabled: bool) -> Self {
        let root = profile.join("cache");
        let records = if enabled {
            read_records(&root.join("folder_sizes.db"))
        } else {
            Records::new()
        };
        Self {
            root,
            records,
            dirty: Records::new(),
            enabled,
        }
    }
    pub fn candidate_hint(&self, path: &Path) -> Option<DiskHint> {
        if !self.enabled || self.records.is_empty() {
            return None;
        }
        self.records
            .get(&key(path))
            .filter(|r| live(r, now_seconds()))
            .copied()
            .map(DiskHint)
    }
    pub fn hint(&self, path: &Path) -> Option<u64> {
        // The prior process cannot prove descendants are unchanged.
        // A matching identity supplies presentation-only last-known bytes.
        self.candidate_hint(path)?.validated(path)
    }
    pub fn record(&mut self, path: &Path, watch: &FolderSizeWatch, bytes: u64) {
        if !self.enabled {
            return;
        }
        let k = key(path);
        let now = now_seconds();
        let identity = watch.identity();
        if self.records.get(&k).is_some_and(|r| {
            r.identity == identity && r.bytes == bytes && live(r, now) && now - r.seen < TOUCH_AGE
        }) {
            return;
        }
        let record = Record {
            identity,
            bytes,
            seen: now,
        };
        self.records.insert(k, record);
        self.dirty.insert(k, record);
        if self.records.len() > DISK_RECORD_LIMIT {
            trim(&mut self.records, now);
        }
        if self.dirty.len() > DISK_RECORD_LIMIT {
            trim(&mut self.dirty, now);
        }
    }
    pub fn dirty(&self) -> bool {
        !self.dirty.is_empty()
    }
    pub fn flush(&mut self) -> Result<(), String> {
        self.flush_impl(true)
    }
    fn flush_impl(&mut self, skip_unchanged: bool) -> Result<(), String> {
        if !self.dirty() {
            return Ok(());
        }
        cache::prepare(&self.root)?;
        let db = self.root.join("folder_sizes.db");
        let lock = self.root.join("folder_sizes.lock");
        let temp = self.root.join("folder_sizes.tmp");
        for path in [&db, &lock, &temp] {
            crate::fsops::ensure_plain_path(path)?;
        }
        let _guard = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(&lock)
            .map_err(|e| e.to_string())?;
        let mut merged = read_records(&db);
        let previous_len = merged.len();
        let mut changed = false;
        for (&k, &r) in &self.dirty {
            if merged
                .get(&k)
                .is_none_or(|old| *old != r && old.seen <= r.seen)
            {
                merged.insert(k, r);
                changed = true;
            }
        }
        trim(&mut merged, now_seconds());
        // Another instance may already have flushed these exact records,
        // or newer observations. Keep the merge under the exclusive lock,
        // but avoid serializing and syncing an identical snapshot.
        if skip_unchanged && !changed && merged.len() == previous_len {
            self.records = merged;
            self.dirty.clear();
            return Ok(());
        }
        let payload = encode(&merged);
        // Never truncate a pre-existing file (it could be a hard link).
        match fs::remove_file(&temp) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| e.to_string())?;
        file.write_all(&payload)
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())?;
        drop(file);
        // Windows atomic replacement on the same filesystem.
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        let from: Vec<u16> = temp.as_os_str().encode_wide().chain(Some(0)).collect();
        let to: Vec<u16> = db.as_os_str().encode_wide().chain(Some(0)).collect();
        if unsafe {
            MoveFileExW(
                from.as_ptr(),
                to.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error().to_string());
        }
        self.records = merged;
        self.dirty.clear();
        Ok(())
    }
}

struct Checkpoint {
    watch: FolderSizeWatch,
    summary: FolderSizeSummary,
    measured: Instant,
    used: Instant,
}
#[derive(Default, Clone, Copy, Debug)]
pub struct ScanWork {
    /// For interrupted scans, the number of records examined before
    /// abandoning the attempt, not a completed file/folder total.
    pub visited: u64,
    pub reused: u64,
    pub root_stable: bool,
    pub interrupted: bool,
}

/// At most 256 useful branches globally and 32 new watches per root scan.
/// Cache only directory totals (not every file); small and very deep branches
/// use the existing streaming enumerator. A periodic full audit bounds the
/// impact of notifications missed through alternate hard-link paths.
#[derive(Default)]
pub struct ScanEngine {
    checkpoints: HashMap<PathBuf, Checkpoint>,
}
impl ScanEngine {
    pub fn scan(
        &mut self,
        path: &Path,
        cancel: &AtomicBool,
        force_full: bool,
        root_watch: &FolderSizeWatch,
    ) -> Option<(FolderSizeSummary, ScanWork)> {
        self.scan_for_media(
            path,
            cancel,
            force_full,
            root_watch,
            native::FolderSizeMedia::Fast,
        )
    }
    /// Small, cold local folders may complete on a separate bounded
    /// lane while the normal worker is enumerating a huge subtree. The
    /// root proof and hardlink validation are identical to a full scan.
    /// No child checkpoints, partial totals or additional disk format.
    pub fn quick_scan(
        path: &Path,
        cancel: &AtomicBool,
        root_watch: &FolderSizeWatch,
        limit: usize,
        budget: Duration,
    ) -> Option<(FolderSizeSummary, ScanWork)> {
        let summary = crate::tools::folder_size_summary_bounded(
            path,
            cancel,
            limit,
            Instant::now() + budget,
        )?;
        let mut work = ScanWork {
            visited: summary.files + summary.folders,
            reused: 0,
            root_stable: !cancel.load(Ordering::Relaxed) && root_watch.matches_path(path),
            interrupted: false,
        };
        if summary.errors.is_empty() && work.root_stable {
            root_watch.remember_links(&summary.links, summary.link_overflow);
            if !summary.link_overflow && !root_watch.reusable(path) {
                work.root_stable = false;
            }
        }
        Some((summary, work))
    }
    /// On NTFS, querying a stale hard-link filename can refresh its index
    /// and signal FILE_NOTIFY_CHANGE_SIZE during our own read. Never reset
    /// or trust that signalled watch. A small scan may be repeated once,
    /// under a fresh watch on the same object and the original time budget.
    /// Large/unstable/error results retain the normal deferred retry path.
    pub fn retry_link_observation(
        path: &Path,
        cancel: &AtomicBool,
        watch: &mut std::sync::Arc<FolderSizeWatch>,
        initial: (FolderSizeSummary, ScanWork),
        limit: usize,
        deadline: Instant,
    ) -> (FolderSizeSummary, ScanWork) {
        let (summary, work) = &initial;
        if work.root_stable
            || work.interrupted
            || !summary.errors.is_empty()
            || summary.links.is_empty()
            || summary.link_overflow
            || work.visited > limit as u64
            || cancel.load(Ordering::Relaxed)
            || Instant::now() >= deadline
        {
            return initial;
        }
        let Some(fresh) = FolderSizeWatch::open(path) else {
            return initial;
        };
        if fresh.identity() != watch.identity() {
            return initial;
        }
        let Some((next, mut next_work)) = Self::quick_scan(
            path,
            cancel,
            &fresh,
            limit,
            deadline.saturating_duration_since(Instant::now()),
        ) else {
            return initial;
        };
        if !next_work.root_stable || !next.errors.is_empty() || next.link_overflow {
            return initial;
        }
        next_work.visited = next_work.visited.saturating_add(work.visited);
        *watch = std::sync::Arc::new(fresh);
        (next, next_work)
    }
    /// A child measured while scanning its parent is already a complete
    /// proof. Opening that child as a new visible root need not rescan it.
    /// Return the original measurement time, never renew the audit age.
    pub fn reuse_checkpoint(
        &mut self,
        path: &Path,
        cancel: &AtomicBool,
        root_watch: &FolderSizeWatch,
    ) -> Option<(FolderSizeSummary, Instant)> {
        let previous = self.checkpoints.get_mut(path)?;
        if cancel.load(Ordering::Relaxed)
            || previous.measured.elapsed() >= FULL_AUDIT_AGE
            || previous.watch.identity() != root_watch.identity()
            || !previous.watch.reusable(path)
        {
            return None;
        }
        root_watch.remember_links(&previous.summary.links, previous.summary.link_overflow);
        if !root_watch.reusable(path)
            || !previous.watch.unchanged()
            || cancel.load(Ordering::Relaxed)
        {
            return None;
        }
        previous.used = Instant::now();
        Some((previous.summary.clone(), previous.measured))
    }
    pub fn prune_idle(&mut self) {
        let now = Instant::now();
        self.checkpoints.retain(|_, c| {
            now.saturating_duration_since(c.used) < CHECKPOINT_IDLE
                && now.saturating_duration_since(c.measured) < FULL_AUDIT_AGE
                && c.watch.unchanged()
        });
    }
    pub fn scan_for_media(
        &mut self,
        path: &Path,
        cancel: &AtomicBool,
        force_full: bool,
        root_watch: &FolderSizeWatch,
        media: native::FolderSizeMedia,
    ) -> Option<(FolderSizeSummary, ScanWork)> {
        self.scan_for_media_inner(path, cancel, force_full, root_watch, media, false)
    }

    /// Automatic work can yield once a large observation has already
    /// lost its proof. Manual scans and small alias-retry scans must
    /// continue to use the original complete enumeration.
    pub fn scan_automatic_for_media(
        &mut self,
        path: &Path,
        cancel: &AtomicBool,
        force_full: bool,
        root_watch: &FolderSizeWatch,
        media: native::FolderSizeMedia,
    ) -> Option<(FolderSizeSummary, ScanWork)> {
        self.scan_for_media_inner(path, cancel, force_full, root_watch, media, true)
    }

    fn scan_for_media_inner(
        &mut self,
        path: &Path,
        cancel: &AtomicBool,
        force_full: bool,
        root_watch: &FolderSizeWatch,
        media: native::FolderSizeMedia,
        interrupt_invalidated: bool,
    ) -> Option<(FolderSizeSummary, ScanWork)> {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let policy = ScanPolicy::for_media(media);
        if force_full {
            // A full audit must also retire descendant observations it
            // may not revisit separately because of the checkpoint limit.
            self.checkpoints.retain(|p, _| !p.starts_with(path));
        }
        let mut staged = Vec::new();
        let mut work = ScanWork::default();
        let mut oldest = Instant::now();
        let mut monitor = interrupt_invalidated.then(|| FolderScanMonitor::new(root_watch));
        let result = self.branch(
            path,
            0,
            false,
            &mut staged,
            cancel,
            force_full,
            &mut work,
            policy,
            native::folder_size_local_volume(path),
            &mut oldest,
            &mut monitor,
        );
        let summary = match result {
            Some(summary) => summary,
            None if !cancel.load(Ordering::Relaxed)
                && monitor.as_ref().is_some_and(|m| m.interrupted) =>
            {
                // Discard every partial total and staged child proof.
                // Deliver an explicit failed observation so the UI
                // retires the pending token and applies a real cooldown.
                work.visited = monitor.as_ref().unwrap().examined;
                work.interrupted = true;
                return Some((FolderSizeSummary::default(), work));
            }
            None => return None,
        };
        // The root watch was armed BEFORE enumeration. This lets us arm
        // child watches only AFTER finding useful branches, with no
        // unmonitored gap: discard all staged checkpoints on root changes.
        work.root_stable = !cancel.load(Ordering::Relaxed) && root_watch.matches_path(path);
        if summary.errors.is_empty() && work.root_stable {
            root_watch.remember_links(&summary.links, summary.link_overflow);
            // Verify the known aliases once more before publishing. An
            // overflow is still a valid complete scan, but is not reusable.
            if !summary.link_overflow && !root_watch.reusable(path) {
                work.root_stable = false;
            }
            if work.root_stable {
                self.insert_batch(staged);
            }
        }
        Some((summary, work))
    }
    #[cfg(test)]
    fn insert(&mut self, path: PathBuf, checkpoint: Checkpoint) {
        self.insert_batch([(path, checkpoint)]);
    }
    /// One partition for an entire scan instead of a full-map minimum
    /// search for each new watch. Only evicted path keys are cloned.
    fn insert_batch(&mut self, staged: impl IntoIterator<Item = (PathBuf, Checkpoint)>) {
        self.checkpoints.extend(staged);
        let excess = self.checkpoints.len().saturating_sub(CHECKPOINT_LIMIT);
        if excess == 0 {
            return;
        }
        let mut order: Vec<_> = self
            .checkpoints
            .iter()
            .map(|(path, c)| (c.used, path))
            .collect();
        order.select_nth_unstable(excess);
        let evicted: Vec<_> = order
            .into_iter()
            .take(excess)
            .map(|(_, p)| p.clone())
            .collect();
        for p in evicted {
            self.checkpoints.remove(&p);
        }
    }
    fn branch(
        &mut self,
        path: &Path,
        depth: usize,
        known_directory: bool,
        staged: &mut Vec<(PathBuf, Checkpoint)>,
        cancel: &AtomicBool,
        force_full: bool,
        work: &mut ScanWork,
        policy: ScanPolicy,
        verify: bool,
        oldest: &mut Instant,
        monitor: &mut Option<FolderScanMonitor<'_>>,
    ) -> Option<FolderSizeSummary> {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if depth > 0 && !force_full {
            if let Some(previous) = self.checkpoints.get_mut(path) {
                if let Some(monitor) = monitor.as_mut() {
                    // Revalidating a prior alias may itself signal the
                    // root's watch, even when the checkpoint is rejected.
                    monitor.observe_aliases(&previous.summary);
                }
                if previous.measured.elapsed() < FULL_AUDIT_AGE && previous.watch.reusable(path) {
                    previous.used = Instant::now();
                    *oldest = (*oldest).min(previous.measured);
                    work.reused += 1;
                    return Some(previous.summary.clone());
                }
            }
            self.checkpoints.remove(path);
        }
        let eligible = depth > 0
            && depth <= policy.depth
            && staged.len() < policy.budget
            && path.as_os_str().len() <= 2048;
        let started = Instant::now();
        // Root and checkpoint candidates can split at their immediate child
        // directories. Everything else uses the original iterative scan.
        let summary = if depth > 0 && (!eligible || depth == policy.depth) {
            let summary = if let Some(monitor) = monitor.as_mut() {
                folder_size_summary_known_directory_monitored(path, cancel, verify, Some(monitor))
            } else {
                folder_size_summary_known_directory(path, cancel, verify)
            }?;
            work.visited += summary.files + summary.folders;
            summary
        } else {
            let mut summary = FolderSizeSummary::default();
            let error = |s: &mut FolderSizeSummary, p: &Path, e: std::io::Error| {
                if s.errors.len() < 100 {
                    s.errors.push(format!("{}: {e}", p.display()));
                }
            };
            let exact = match crate::fsops::literal_io_path(path) {
                Ok(path) => path,
                Err(e) => {
                    error(&mut summary, path, e);
                    return Some(summary);
                }
            };
            {
                let meta = match fs::symlink_metadata(&exact) {
                    Ok(m) => m,
                    Err(e) => {
                        error(&mut summary, path, e);
                        return Some(summary);
                    }
                };
                if meta.file_attributes() & 0x400 != 0 || known_directory && !meta.is_dir() {
                    if known_directory {
                        error(
                            &mut summary,
                            path,
                            std::io::Error::other("Directory identity changed"),
                        );
                    }
                    return Some(summary);
                }
                if !meta.is_dir() {
                    work.visited += 1;
                    summary.add_file(path, meta.len(), verify, &mut Vec::new());
                    return Some(summary);
                }
            }
            work.visited += 1;
            summary.folders = 1;
            let entries = match fs::read_dir(&exact) {
                Ok(e) => e,
                Err(e) => {
                    error(&mut summary, path, e);
                    return Some(summary);
                }
            };
            let mut files = FolderEntryProbe::new(path, verify);
            for entry in entries {
                if cancel.load(Ordering::Relaxed)
                    || !monitor.as_mut().is_none_or(FolderScanMonitor::visit)
                {
                    return None;
                }
                let entry = match entry {
                    Ok(e) => e,
                    Err(e) => {
                        error(&mut summary, path, e);
                        break;
                    }
                };
                let meta = match entry.metadata() {
                    Ok(m) => m,
                    Err(e) => {
                        error(&mut summary, &entry.path(), e);
                        continue;
                    }
                };
                if meta.file_attributes() & 0x400 != 0 {
                    continue;
                }
                if meta.is_dir() {
                    let child = self.branch(
                        &path.join(entry.file_name()),
                        depth + 1,
                        true,
                        staged,
                        cancel,
                        force_full,
                        work,
                        policy,
                        verify,
                        oldest,
                        monitor,
                    )?;
                    summary.merge(child);
                } else {
                    work.visited += 1;
                    files.add(&entry, meta.len(), &mut summary);
                    if let Some(monitor) = monitor.as_mut() {
                        monitor.observe_aliases(&summary);
                    }
                }
            }
            summary
        };
        if eligible
            && staged.len() < policy.budget
            && summary.errors.is_empty()
            && summary.files + summary.folders >= policy.min_items
            && !cancel.load(Ordering::Relaxed)
        {
            // Avoid opening a redundant outer watch when its children
            // already cover nearly all of its enumeration work.
            let child_items = staged
                .iter()
                .filter(|(p, _)| p.parent() == Some(path))
                .map(|(_, c)| c.summary.files + c.summary.folders)
                .sum::<u64>();
            if child_items < (summary.files + summary.folders).saturating_mul(9) / 10
                && let Some(watch) = FolderSizeWatch::open(path)
                && watch.unchanged()
            {
                watch.remember_links(&summary.links, summary.link_overflow);
                if !summary.link_overflow && watch.reusable(path) {
                    staged.push((
                        path.to_path_buf(),
                        Checkpoint {
                            watch,
                            summary: summary.clone(),
                            measured: started.min(*oldest),
                            used: Instant::now(),
                        },
                    ));
                }
            }
        }
        Some(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::folder_size_summary;
    fn fixture(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "ndr-folder-cache-{}-{}-{label}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }
    fn wait_changed(watch: &FolderSizeWatch) {
        let end = Instant::now() + Duration::from_secs(10);
        while watch.unchanged() {
            assert!(Instant::now() < end, "subtree change not signalled");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    #[test]
    fn interrupted_automatic_scan_discards_partial_proofs_but_manual_and_quiet_scans_complete() {
        struct Owned(PathBuf);
        impl Drop for Owned {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = fixture("interrupted-automatic");
        let _owned = Owned(root.clone());
        let leaf = root.join("deep/leaf");
        fs::create_dir_all(&leaf).unwrap();
        for i in 0..5000 {
            fs::write(leaf.join(format!("file-{i:05}.bin")), b"payload").unwrap();
        }
        let marker = leaf.join("marker");
        fs::write(&marker, b"x").unwrap();
        let cancel = AtomicBool::new(false);
        let media = native::FolderSizeMedia::Fast;
        for path in [&root, &leaf] {
            let mut engine = ScanEngine::default();
            let watch = FolderSizeWatch::open(path).unwrap();
            let bytes = fs::metadata(&marker).unwrap().len() as usize + 1;
            fs::write(&marker, vec![3u8; bytes]).unwrap();
            wait_changed(&watch);
            let (summary, work) = engine
                .scan_automatic_for_media(path, &cancel, true, &watch, media)
                .unwrap();
            assert!(work.interrupted && !work.root_stable);
            assert_eq!(work.visited, 4096);
            assert_eq!(summary, FolderSizeSummary::default());
            assert!(engine.checkpoints.is_empty());
            let (manual, manual_work) = engine
                .scan_for_media(path, &cancel, true, &watch, media)
                .unwrap();
            assert!(!manual_work.interrupted && !manual_work.root_stable);
            assert_eq!(manual.files, 5001);
            assert_eq!(manual.total_bytes, 5000 * 7 + bytes as u64);
            let fresh = FolderSizeWatch::open(path).unwrap();
            let (quiet, work) = engine
                .scan_automatic_for_media(path, &cancel, true, &fresh, media)
                .unwrap();
            assert!(work.root_stable && !work.interrupted);
            assert_eq!(quiet, manual);
            cancel.store(true, Ordering::Relaxed);
            assert!(
                engine
                    .scan_automatic_for_media(path, &cancel, true, &fresh, media)
                    .is_none()
            );
            cancel.store(false, Ordering::Relaxed);
        }
        // A linked filename may signal the root watch through our own
        // authoritative metadata query. Once an alias is observed, finish
        // that pass so a huge linked tree can reconcile all its aliases.
        let early: Vec<_> = fs::read_dir(&leaf)
            .unwrap()
            .take(native::FOLDER_LINK_LIMIT + 16)
            .map(|e| e.unwrap().path())
            .collect();
        let aliases = root.join("outside-aliases");
        fs::create_dir(&aliases).unwrap();
        for (i, path) in early.iter().enumerate() {
            fs::hard_link(path, aliases.join(format!("link-{i}"))).unwrap();
        }
        let watch = FolderSizeWatch::open(&leaf).unwrap();
        let bytes = fs::metadata(&marker).unwrap().len() as usize + 1;
        fs::write(&marker, vec![4u8; bytes]).unwrap();
        wait_changed(&watch);
        let (summary, work) = ScanEngine::default()
            .scan_automatic_for_media(&leaf, &cancel, true, &watch, media)
            .unwrap();
        assert!(!work.interrupted && !work.root_stable);
        assert_eq!(summary.files, 5001);
        assert_eq!(summary.total_bytes, 5000 * 7 + bytes as u64);
        assert!(summary.link_overflow);
    }

    #[test]
    #[ignore = "actual stable and invalidated NTFS full scan A/B"]
    fn interrupted_automatic_scan_actual_ab() {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
        fn cpu_ms() -> f64 {
            let (mut c, mut e, mut k, mut u) = (
                FILETIME::default(),
                FILETIME::default(),
                FILETIME::default(),
                FILETIME::default(),
            );
            assert_ne!(
                unsafe { GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u) },
                0
            );
            let ticks =
                |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
            (ticks(k) + ticks(u)) as f64 / 10_000.0
        }
        struct Owned(PathBuf);
        impl Drop for Owned {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = fixture("interrupt-ab");
        let _owned = Owned(root.clone());
        let leaf = root.join("deep/leaf");
        fs::create_dir_all(&leaf).unwrap();
        const FILES: u64 = 65_536;
        for i in 0..FILES {
            fs::write(leaf.join(format!("file-{i:06}.bin")), b"payload").unwrap();
        }
        let marker = leaf.join("marker");
        fs::write(&marker, b"x").unwrap();
        let cancel = AtomicBool::new(false);
        let media = native::FolderSizeMedia::Fast;
        for changed in [false, true] {
            let mut samples = [Vec::new(), Vec::new()];
            for round in 0..6 {
                for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let mut engine = ScanEngine::default();
                    let watch = FolderSizeWatch::open(&root).unwrap();
                    if changed {
                        let len = fs::metadata(&marker).unwrap().len();
                        fs::write(&marker, if len == 2 { &b"abc"[..] } else { &b"ab"[..] })
                            .unwrap();
                        wait_changed(&watch);
                    }
                    let expected = FILES * 7 + fs::metadata(&marker).unwrap().len();
                    let start = Instant::now();
                    let cpu = cpu_ms();
                    let (summary, work) = if mode == 0 {
                        engine.scan_for_media(&root, &cancel, true, &watch, media)
                    } else {
                        engine.scan_automatic_for_media(&root, &cancel, true, &watch, media)
                    }
                    .unwrap();
                    let cpu = cpu_ms() - cpu;
                    let ms = start.elapsed().as_secs_f64() * 1000.0;
                    if changed && mode == 1 {
                        assert!(work.interrupted && !work.root_stable);
                        assert_eq!(work.visited, 4096);
                        assert_eq!(summary, FolderSizeSummary::default());
                        assert!(engine.checkpoints.is_empty());
                    } else {
                        assert!(!work.interrupted);
                        assert_eq!(work.root_stable, !changed);
                        assert_eq!(summary.files, FILES + 1);
                        assert_eq!(summary.total_bytes, expected);
                        assert!(summary.errors.is_empty());
                    }
                    if round > 0 {
                        samples[mode].push((ms, cpu));
                    }
                    println!(
                        "INTERRUPT_SCAN_AB changed={changed} mode={mode} round={round} wall_ms={ms:.3} cpu_ms={cpu:.3} examined={}",
                        work.visited
                    );
                }
            }
            let mut wall = [0.0; 2];
            let mut cpu = [0.0; 2];
            for i in 0..2 {
                samples[i].sort_by(|a, b| a.0.total_cmp(&b.0));
                wall[i] = samples[i][2].0;
                samples[i].sort_by(|a, b| a.1.total_cmp(&b.1));
                cpu[i] = samples[i][2].1;
            }
            println!(
                "INTERRUPT_SCAN_MEDIAN changed={changed} old_ms={:.3} new_ms={:.3} old_cpu_ms={:.3} new_cpu_ms={:.3}",
                wall[0], wall[1], cpu[0], cpu[1]
            );
        }
        let watch = FolderSizeWatch::open(&root).unwrap();
        let (summary, work) = ScanEngine::default()
            .scan_automatic_for_media(&root, &cancel, true, &watch, media)
            .unwrap();
        assert!(work.root_stable && !work.interrupted);
        assert_eq!(
            summary.total_bytes,
            FILES * 7 + fs::metadata(&marker).unwrap().len()
        );
    }
    #[test]
    fn literal_ntfs_names_have_exact_folder_sizes_and_watch_identities() {
        struct Owned(PathBuf);
        impl Drop for Owned {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = fixture("literal-names");
        let mut exact = std::ffi::OsString::from(r"\\?\");
        exact.push(root.as_os_str());
        let owned = Owned(PathBuf::from(exact));
        let exact = &owned.0;
        fs::create_dir(root.join("folder")).unwrap();
        fs::create_dir(exact.join("folder.")).unwrap();
        fs::write(root.join("folder").join("ordinary.bin"), [1; 1200]).unwrap();
        fs::write(exact.join("folder.").join("nul"), [2; 54]).unwrap();
        fs::write(exact.join("folder.").join("tail."), [3; 17]).unwrap();
        fs::write(exact.join("folder.").join("tail "), [4; 19]).unwrap();
        fs::write(exact.join("folder.").join("tail"), [5; 23]).unwrap();
        let cancel = AtomicBool::new(false);
        let special = root.join("folder.");
        let ordinary = root.join("folder");
        let want = 54 + 17 + 19 + 23;
        let total = folder_size_summary(std::slice::from_ref(&special), &cancel).unwrap();
        assert!(total.errors.is_empty(), "{total:?}");
        assert_eq!(
            total.total_bytes, want,
            "special directory must not alias the ordinary sibling"
        );
        assert_eq!(total.files, 4);
        assert!(
            crate::fsops::ensure_plain_path(&special).is_err(),
            "unconverted mutation guard must not authorize the ordinary sibling"
        );
        let rows = crate::fsops::list_dir(&special, true).unwrap();
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().any(|e| e.name == "nul" && e.size == 54));
        let cache = crate::listing_cache::ListingCache::default();
        for _ in 0..2 {
            let rows = cache.read(&special, true, true, true, &cancel).unwrap();
            assert_eq!(rows.len(), 4);
            assert_eq!(rows.iter().map(|e| e.size).sum::<u64>(), want);
            assert!(rows.iter().any(|e| e.name == "nul" && e.size == 54));
        }
        let found = crate::tools::search_advanced(
            &crate::tools::SearchCriteria {
                roots: vec![root.clone()],
                recursive: true,
                name_patterns: "nul".into(),
                include_files: true,
                include_folders: false,
                content: String::from_utf8(vec![2; 3]).unwrap(),
                match_case: true,
                ..Default::default()
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, special.join("nul"));
        assert_eq!(found[0].size, 54);
        let single = folder_size_summary(&[special.join("nul")], &cancel).unwrap();
        assert_eq!((single.files, single.total_bytes), (1, 54));
        assert!(single.errors.is_empty());
        let watch = FolderSizeWatch::open(&special).unwrap();
        let ordinary_watch = FolderSizeWatch::open(&ordinary).unwrap();
        assert_ne!(watch.identity(), ordinary_watch.identity());
        assert!(watch.matches_path(&exact.join("folder.")));
        let quick =
            ScanEngine::quick_scan(&special, &cancel, &watch, 32, Duration::from_secs(2)).unwrap();
        assert!(
            quick.1.root_stable && quick.0.errors.is_empty(),
            "{:?}",
            quick.0
        );
        assert_eq!(quick.0.total_bytes, want);
        let mut engine = ScanEngine::default();
        let (summary, work) = engine.scan(&special, &cancel, true, &watch).unwrap();
        assert!(work.root_stable && summary.errors.is_empty(), "{summary:?}");
        assert_eq!(summary.total_bytes, want);
        let all = folder_size_summary(std::slice::from_ref(&root), &cancel).unwrap();
        assert!(all.errors.is_empty(), "{all:?}");
        assert_eq!((all.files, all.total_bytes), (5, 1200 + want));
        assert_eq!(all.folders, 3);
        assert!(native::folder_paths_related(
            &special,
            &exact.join("folder.").join("nul")
        ));
        assert!(!native::folder_paths_related(
            &ordinary,
            &exact.join("folder.").join("nul")
        ));
        fs::remove_file(exact.join("folder.").join("nul")).unwrap();
        wait_changed(&watch);
        assert!(ordinary_watch.unchanged());
        assert!(!watch.reusable(&special));
        let fresh = folder_size_summary(std::slice::from_ref(&special), &cancel).unwrap();
        assert!(fresh.errors.is_empty(), "{fresh:?}");
        assert_eq!(fresh.total_bytes, want - 54);
        drop((watch, ordinary_watch, engine));
        drop(owned);
        assert!(!root.exists());
    }

    #[test]
    fn bounded_scan_never_returns_partial_totals_and_keeps_exact_link_proof() {
        let base = fixture("bounded-quick");
        let small = base.join("small");
        let large = base.join("large");
        fs::create_dir(&small).unwrap();
        fs::create_dir(&large).unwrap();
        let source = base.join("source.bin");
        fs::write(&source, [1u8; 12]).unwrap();
        fs::hard_link(&source, small.join("alias.bin")).unwrap();
        fs::write(&source, vec![2u8; 4096]).unwrap();
        for i in 0..80 {
            fs::write(large.join(format!("{i}.bin")), [0u8; 1]).unwrap();
        }
        let cancel = AtomicBool::new(false);
        let mut watch = std::sync::Arc::new(FolderSizeWatch::open(&small).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        let first =
            ScanEngine::quick_scan(&small, &cancel, &watch, 16, Duration::from_secs(5)).unwrap();
        let original = watch.clone();
        let invalidated = !first.1.root_stable;
        let (summary, work) =
            ScanEngine::retry_link_observation(&small, &cancel, &mut watch, first, 16, deadline);
        if invalidated {
            assert!(!original.unchanged());
            assert!(!std::sync::Arc::ptr_eq(&original, &watch));
        }
        assert!(work.root_stable && summary.errors.is_empty());
        assert_eq!(summary.total_bytes, 4096);
        fs::write(&source, vec![3u8; 8192]).unwrap();
        assert!(!watch.reusable(&small));
        let large_watch = FolderSizeWatch::open(&large).unwrap();
        assert!(
            ScanEngine::quick_scan(&large, &cancel, &large_watch, 16, Duration::from_secs(5))
                .is_none()
        );
        assert!(
            ScanEngine::quick_scan(&large, &cancel, &large_watch, 1000, Duration::ZERO).is_none()
        );
        cancel.store(true, Ordering::Relaxed);
        assert!(
            ScanEngine::quick_scan(&small, &cancel, &watch, 16, Duration::from_secs(5)).is_none()
        );
        drop((watch, original, large_watch));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn prefix_probe_preserves_authoritative_totals_unicode_and_failed_entries() {
        let base = fixture("prefix-verified");
        let root = base.join("root");
        fs::create_dir(&root).unwrap();
        let outside = base.join("source.bin");
        fs::write(&outside, [0u8; 17]).unwrap();
        let mut expected = 0;
        for i in 0..4100 {
            let path = root.join(format!("{i}-\u{d55c}\u{ae00}.bin"));
            let n = (i % 13) as u64;
            fs::write(&path, vec![1u8; n as usize]).unwrap();
            expected += n;
        }
        let alias = root.join("alias.bin");
        fs::hard_link(&outside, &alias).unwrap();
        fs::write(&outside, vec![2u8; 65536]).unwrap();
        let cancel = AtomicBool::new(false);
        let summary = folder_size_summary(std::slice::from_ref(&root), &cancel).unwrap();
        assert_eq!(summary.files, 4101);
        assert_eq!(summary.total_bytes, expected + 65536);
        assert!(summary.errors.is_empty());
        assert_eq!(summary.links.len(), 1);
        // Probe a real enumeration record after its file was deleted.
        let path = root.join("gone.bin");
        fs::write(&path, b"123").unwrap();
        let entry = fs::read_dir(&root)
            .unwrap()
            .map(Result::unwrap)
            .find(|e| e.path() == path)
            .unwrap();
        fs::remove_file(&path).unwrap();
        let mut probe = FolderEntryProbe::new(&root, true);
        let mut failed = FolderSizeSummary::default();
        probe.add(&entry, 3, &mut failed);
        assert_eq!(failed.total_bytes, 0);
        assert_eq!(failed.files, 0);
        assert_eq!(failed.errors.len(), 1);
        cancel.store(true, Ordering::Relaxed);
        assert!(folder_size_summary(&[root], &cancel).is_none());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn descendant_checkpoint_reuse_preserves_age_and_rejects_changed_identity() {
        let root = fixture("child-promotion");
        let child = root.join("child");
        fs::create_dir(&child).unwrap();
        for i in 0..144 {
            fs::write(child.join(format!("{i}.bin")), [1u8; 8]).unwrap();
        }
        let cancel = AtomicBool::new(false);
        let mut engine = ScanEngine::default();
        let watch = FolderSizeWatch::open(&root).unwrap();
        engine.scan(&root, &cancel, true, &watch).unwrap();
        let measured = engine.checkpoints[&child].measured;
        let child_watch = FolderSizeWatch::open(&child).unwrap();
        let (result, audit) = engine
            .reuse_checkpoint(&child, &cancel, &child_watch)
            .unwrap();
        assert_eq!(result.total_bytes, 1152);
        assert_eq!(audit, measured);
        fs::write(child.join("0.bin"), [2u8; 16]).unwrap();
        wait_changed(&engine.checkpoints[&child].watch);
        assert!(
            engine
                .reuse_checkpoint(&child, &cancel, &FolderSizeWatch::open(&child).unwrap())
                .is_none()
        );
        drop((watch, child_watch, engine));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn verified_totals_count_actual_cross_directory_hardlinks_and_probe_changes() {
        let base = fixture("hardlink-logical");
        let root = base.join("root");
        let branch = root.join("branch");
        let other = base.join("other");
        fs::create_dir_all(&branch).unwrap();
        fs::create_dir_all(&other).unwrap();
        let a = other.join("original.bin");
        let b = branch.join("alias.bin");
        fs::write(&a, vec![1; 100]).unwrap();
        fs::hard_link(&a, &b).unwrap();
        fs::write(&a, vec![2; 32768]).unwrap();
        for i in 0..160 {
            fs::write(branch.join(format!("{i}.bin")), [1u8; 10]).unwrap();
        }
        let cancel = AtomicBool::new(false);
        let mut engine = ScanEngine::default();
        let mut watch = std::sync::Arc::new(FolderSizeWatch::open(&root).unwrap());
        let initial = engine.scan(&root, &cancel, true, &watch).unwrap();
        let (first, work) = ScanEngine::retry_link_observation(
            &root,
            &cancel,
            &mut watch,
            initial,
            1024,
            Instant::now() + Duration::from_secs(5),
        );
        assert!(work.root_stable && first.errors.is_empty());
        assert_eq!(first.total_bytes, 34368);
        assert_eq!(first.links.len(), 1);
        assert_eq!(
            folder_size_summary(std::slice::from_ref(&root), &cancel)
                .unwrap()
                .total_bytes,
            34368
        );
        assert!(watch.reusable(&root));
        fs::write(&a, vec![3; 65536]).unwrap();
        assert!(
            !watch.reusable(&root),
            "external writes must invalidate known alias proof"
        );
        let new_watch = FolderSizeWatch::open(&root).unwrap();
        let (next, work) = engine.scan(&root, &cancel, false, &new_watch).unwrap();
        assert!(work.root_stable && next.errors.is_empty());
        assert_eq!(next.total_bytes, 67136);
        assert!(new_watch.reusable(&root));
        drop((watch, new_watch, engine));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn batch641_link_retry_never_accepts_replaced_root_or_cancelled_scan() {
        let base = fixture("retry-identity");
        let root = base.join("root");
        fs::create_dir(&root).unwrap();
        let source = base.join("source");
        fs::write(&source, [1u8; 8]).unwrap();
        fs::hard_link(&source, root.join("alias")).unwrap();
        let cancel = AtomicBool::new(false);
        let mut watch = std::sync::Arc::new(FolderSizeWatch::open(&root).unwrap());
        let (summary, mut work) =
            ScanEngine::quick_scan(&root, &cancel, &watch, 16, Duration::from_secs(5)).unwrap();
        assert_eq!(summary.links.len(), 1);
        fs::rename(&root, base.join("old")).unwrap();
        fs::create_dir(&root).unwrap();
        work.root_stable = false;
        let original = watch.clone();
        let initial = ScanEngine::retry_link_observation(
            &root,
            &cancel,
            &mut watch,
            (summary, work),
            16,
            Instant::now() + Duration::from_secs(5),
        );
        assert!(!initial.1.root_stable);
        assert!(std::sync::Arc::ptr_eq(&watch, &original));
        cancel.store(true, Ordering::Relaxed);
        let result = ScanEngine::retry_link_observation(
            &root,
            &cancel,
            &mut watch,
            initial,
            16,
            Instant::now() + Duration::from_secs(5),
        );
        assert!(!result.1.root_stable);
        assert!(std::sync::Arc::ptr_eq(&watch, &original));
        drop((watch, original));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn expanded_alias_proof_checks_every_name_and_merges_child_checkpoints() {
        let base = fixture("moderate-hardlinks");
        struct Owned(PathBuf);
        impl Drop for Owned {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _owned = Owned(base.clone());
        let root = base.join("root");
        let child = root.join("child");
        fs::create_dir_all(&child).unwrap();
        let cancel = AtomicBool::new(false);
        let mut outside = Vec::new();
        for i in 0..48 {
            let path = base.join(format!("source-{i:02}.bin"));
            fs::write(&path, [1u8; 23]).unwrap();
            fs::hard_link(
                &path,
                if i % 2 == 0 { &root } else { &child }.join(format!("link-{i:02}.bin")),
            )
            .unwrap();
            outside.push(path);
        }
        for i in 0..140 {
            fs::write(child.join(format!("normal-{i:03}.bin")), b"123").unwrap();
        }
        let watch = FolderSizeWatch::open(&root).unwrap();
        let (summary, work) = ScanEngine::default()
            .scan(&root, &cancel, true, &watch)
            .unwrap();
        assert_eq!(summary.total_bytes, 48 * 23 + 140 * 3);
        assert_eq!(summary.files, 188);
        assert_eq!(summary.links.len(), 48);
        assert!(!summary.link_overflow && work.root_stable);
        assert!(watch.reusable(&root));
        // The last alias exceeds the old 16-name cap. A write via that
        // external name must invalidate the otherwise quiet subtree.
        fs::write(&outside[47], [2u8; 111]).unwrap();
        assert!(!watch.reusable(&root));
        let exact = folder_size_summary(std::slice::from_ref(&root), &cancel).unwrap();
        assert_eq!(exact.total_bytes, summary.total_bytes - 23 + 111);
        assert_eq!(exact.files, summary.files);
        let fresh = FolderSizeWatch::open(&root).unwrap();
        let (again, work) = ScanEngine::default()
            .scan(&root, &cancel, true, &fresh)
            .unwrap();
        assert_eq!(
            (again.total_bytes, again.files, again.folders),
            (exact.total_bytes, exact.files, exact.folders)
        );
        assert!(again.errors.is_empty() && exact.errors.is_empty());
        let mut left = again.links.clone();
        let mut right = exact.links.clone();
        left.sort_by(|a, b| a.path.cmp(&b.path));
        right.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(left, right);
        assert!(work.root_stable && fresh.reusable(&root));
        drop((watch, fresh));
    }

    #[test]
    #[ignore = "actual repeated verified alias-heavy folder scan A/B"]
    fn expanded_alias_proof_actual_ab() {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
        fn cpu_ms() -> f64 {
            let (mut c, mut e, mut k, mut u) = (
                FILETIME::default(),
                FILETIME::default(),
                FILETIME::default(),
                FILETIME::default(),
            );
            assert_ne!(
                unsafe { GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u) },
                0
            );
            let ticks =
                |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
            (ticks(k) + ticks(u)) as f64 / 10000.0
        }
        let base = fixture("moderate-links-ab");
        struct Owned(PathBuf);
        impl Drop for Owned {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _owned = Owned(base.clone());
        let root = base.join("root");
        fs::create_dir(&root).unwrap();
        for i in 0..32768 {
            fs::write(root.join(format!("normal-{i:06}.bin")), [3u8; 9]).unwrap();
        }
        for i in 0..48 {
            let outside = base.join(format!("source-{i:03}.bin"));
            fs::write(&outside, [1u8; 23]).unwrap();
            fs::hard_link(outside, root.join(format!("alias-{i:03}.bin"))).unwrap();
        }
        let cancel = AtomicBool::new(false);
        let watch = FolderSizeWatch::open(&root).unwrap();
        let (reference, work) = ScanEngine::default()
            .scan(&root, &cancel, true, &watch)
            .unwrap();
        assert!(work.root_stable && !reference.link_overflow && watch.reusable(&root));
        assert_eq!(reference.files, 32768 + 48);
        assert_eq!(reference.total_bytes, 32768 * 9 + 48 * 23);
        let legacy = FolderSizeWatch::open(&root).unwrap();
        legacy.remember_links(&reference.links[..16], true);
        assert!(!legacy.reusable(&root));
        let mut samples = [Vec::new(), Vec::new()];
        for round in 0..7 {
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let t = Instant::now();
                let cpu = cpu_ms();
                let visited = if mode == 0 {
                    assert!(!legacy.reusable(&root));
                    let new_watch = FolderSizeWatch::open(&root).unwrap();
                    let (actual, work) = ScanEngine::default()
                        .scan(&root, &cancel, true, &new_watch)
                        .unwrap();
                    assert_eq!(actual.total_bytes, reference.total_bytes);
                    assert_eq!(actual.files, reference.files);
                    assert!(work.root_stable);
                    work.visited
                } else {
                    assert!(watch.reusable(&root));
                    0
                };
                let elapsed = t.elapsed().as_secs_f64() * 1000.0;
                let cpu = cpu_ms() - cpu;
                if round > 0 {
                    samples[mode].push((elapsed, cpu));
                }
                eprintln!(
                    "ALIAS_PROOF_AB round={round} mode={mode} wall_ms={elapsed:.3} cpu_ms={cpu:.3} visited={visited}"
                );
            }
        }
        for (mode, s) in samples.iter_mut().enumerate() {
            s.sort_by(|a, b| a.0.total_cmp(&b.0));
            let wall = s[3].0;
            s.sort_by(|a, b| a.1.total_cmp(&b.1));
            eprintln!(
                "ALIAS_PROOF_MEDIAN mode={mode} wall_ms={wall:.3} cpu_ms={:.3}",
                s[3].1
            );
        }
    }

    #[test]
    fn known_alias_probe_overflow_is_bounded_and_cannot_be_reused() {
        let base = fixture("many-hardlinks");
        let root = base.join("root");
        fs::create_dir(&root).unwrap();
        let a = base.join("source.bin");
        fs::write(&a, [0; 123]).unwrap();
        let count = native::FOLDER_LINK_LIMIT + 24;
        for i in 0..count {
            fs::hard_link(&a, root.join(format!("alias-{i}"))).unwrap();
        }
        let cancel = AtomicBool::new(false);
        let mut engine = ScanEngine::default();
        let watch = FolderSizeWatch::open(&root).unwrap();
        let (summary, work) = engine.scan(&root, &cancel, true, &watch).unwrap();
        assert!(work.root_stable && summary.errors.is_empty());
        assert_eq!(summary.total_bytes, count as u64 * 123);
        assert!(summary.link_overflow);
        assert_eq!(summary.links.len(), native::FOLDER_LINK_LIMIT);
        assert!(!watch.reusable(&root));
        drop((watch, engine));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn folder_size_overflow_is_reported_instead_of_wrapping() {
        let mut summary = FolderSizeSummary::default();
        summary.add_bytes(u64::MAX - 1);
        summary.add_bytes(2);
        assert_eq!(summary.total_bytes, u64::MAX);
        assert!(!summary.errors.is_empty());
    }

    #[test]
    fn batch1341_partition_eviction_preserves_exact_age_key_order() {
        let now = now_seconds();
        let mut records = Records::new();
        for i in 0..DISK_RECORD_LIMIT + 333 {
            records.insert(
                Sha256::digest(i.to_le_bytes()).into(),
                Record {
                    identity: (1, i as u64, 2),
                    bytes: i as u64,
                    seen: now - (i % 7) as u64,
                },
            );
        }
        let mut expected = records.clone();
        let mut order: Vec<_> = expected.iter().map(|(k, r)| (*k, r.seen)).collect();
        order.sort_unstable_by_key(|&(k, seen)| (seen, k));
        for (k, _) in order
            .into_iter()
            .take(expected.len() - (DISK_RECORD_LIMIT - 256))
        {
            expected.remove(&k);
        }
        trim(&mut records, now);
        assert_eq!(records, expected);
        assert_eq!(encode(&records), encode(&expected));
    }
    #[test]
    fn fixed_records_are_bounded_checksummed_and_expire() {
        let now = now_seconds();
        let mut records = Records::new();
        for i in 0..DISK_RECORD_LIMIT + 1000 {
            let k = Sha256::digest(i.to_le_bytes()).into();
            records.insert(
                k,
                Record {
                    identity: (1, i as u64, 2),
                    bytes: i as u64 * 17,
                    seen: now - (i % 500) as u64,
                },
            );
        }
        trim(&mut records, now);
        assert!(records.len() <= DISK_RECORD_LIMIT);
        let data = encode(&records);
        assert!(data.len() <= DISK_MAX_BYTES);
        assert_eq!(decode(&data, now).unwrap(), records);
        assert!(decode(&data[..data.len() - 1], now).is_none());
        let mut corrupt = data.clone();
        corrupt[24] ^= 1;
        assert!(decode(&corrupt, now).is_none());
        assert!(decode(&data, now + DISK_AGE + 1).unwrap().is_empty());
        assert!(decode(&data, now - 1000).unwrap().is_empty());
        let mut too_large = data;
        too_large.resize(DISK_MAX_BYTES + 1, 0);
        assert!(decode(&too_large, now).is_none());
    }
    #[test]
    fn redundant_cache_flush_keeps_newer_record_and_original_file_identity() {
        let profile = fixture("identical-disk-flush");
        struct Owned(PathBuf);
        impl Drop for Owned {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _owned = Owned(profile.clone());
        let mut first = DiskStore::open(&profile, true);
        let mut second = DiskStore::open(&profile, true);
        let k = [7u8; 32];
        let current = Record {
            identity: (1, 2, 3),
            bytes: 456,
            seen: now_seconds(),
        };
        first.dirty.insert(k, current);
        first.flush().unwrap();
        let db = profile.join("cache/folder_sizes.db");
        let before = crate::listing_cache::folder_file_stat(&db, &mut Vec::new())
            .unwrap()
            .0;
        let content = fs::read(&db).unwrap();
        for r in [
            current,
            Record {
                bytes: 99,
                seen: current.seen - 1,
                ..current
            },
        ] {
            second.dirty.insert(k, r);
            second.flush().unwrap();
            assert!(!second.dirty());
            assert_eq!(second.records.get(&k), Some(&current));
            assert_eq!(
                crate::listing_cache::folder_file_stat(&db, &mut Vec::new())
                    .unwrap()
                    .0,
                before
            );
            assert_eq!(fs::read(&db).unwrap(), content);
            assert!(!profile.join("cache/folder_sizes.tmp").exists());
        }
        // Equal timestamp but changed content keeps the old merge rules.
        let replacement = Record {
            bytes: 987,
            ..current
        };
        second.dirty.insert(k, replacement);
        second.flush().unwrap();
        assert_eq!(read_records(&db).get(&k), Some(&replacement));
        assert_ne!(
            crate::listing_cache::folder_file_stat(&db, &mut Vec::new())
                .unwrap()
                .0,
            before
        );
    }

    #[test]
    #[ignore = "actual 4096-record redundant persisted cache flush A/B"]
    fn redundant_cache_flush_actual_ab() {
        let profile = fixture("identical-disk-ab");
        struct Owned(PathBuf);
        impl Drop for Owned {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _owned = Owned(profile.clone());
        let mut store = DiskStore::open(&profile, true);
        let now = now_seconds();
        let records: Records = (0..DISK_RECORD_LIMIT)
            .map(|i| {
                let mut key = [0; 32];
                key[..8].copy_from_slice(&(i as u64).to_le_bytes());
                (
                    key,
                    Record {
                        identity: (1, i as u64, 2),
                        bytes: i as u64 * 17,
                        seen: now,
                    },
                )
            })
            .collect();
        store.dirty = records.clone();
        store.flush().unwrap();
        let db = profile.join("cache/folder_sizes.db");
        let bytes = fs::metadata(&db).unwrap().len();
        let mut samples = [Vec::new(), Vec::new()];
        for round in 0..7 {
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                store.dirty = records.clone();
                let old = crate::listing_cache::folder_file_stat(&db, &mut Vec::new())
                    .unwrap()
                    .0;
                let t = Instant::now();
                store.flush_impl(mode == 1).unwrap();
                let elapsed = t.elapsed().as_secs_f64() * 1000.0;
                let current = crate::listing_cache::folder_file_stat(&db, &mut Vec::new())
                    .unwrap()
                    .0;
                assert_eq!(old == current, mode == 1);
                assert_eq!(store.records, records);
                assert!(!store.dirty());
                assert_eq!(read_records(&db), records);
                if round > 0 {
                    samples[mode].push(elapsed);
                }
                eprintln!(
                    "DISK_NOOP_AB mode={mode} round={round} ms={elapsed:.3} payload_rewritten={}",
                    if mode == 0 { bytes } else { 0 }
                );
            }
        }
        samples.iter_mut().for_each(|s| s.sort_by(f64::total_cmp));
        eprintln!(
            "DISK_NOOP_MEDIAN old_ms={:.3} new_ms={:.3} payload_bytes={bytes}",
            (samples[0][2] + samples[0][3]) / 2.0,
            (samples[1][2] + samples[1][3]) / 2.0
        );
    }

    #[test]
    fn persistence_merges_instances_and_checks_identity_before_hint() {
        let profile = fixture("disk");
        let a = profile.join("a");
        let b = profile.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let wa = FolderSizeWatch::open(&a).unwrap();
        let wb = FolderSizeWatch::open(&b).unwrap();
        let mut one = DiskStore::open(&profile, true);
        let mut two = DiskStore::open(&profile, true);
        one.record(&a, &wa, 4096);
        two.record(&b, &wb, 2048);
        one.flush().unwrap();
        two.flush().unwrap();
        let mut reopened = DiskStore::open(&profile, true);
        assert_eq!(reopened.hint(&a), Some(4096));
        assert_eq!(reopened.hint(&b), Some(2048));
        reopened.record(&a, &wa, 4096);
        assert!(
            !reopened.dirty(),
            "unchanged daily total must not rewrite disk"
        );
        // Replacement at the same path is not a valid startup hint.
        fs::rename(&a, profile.join("old-a")).unwrap();
        fs::create_dir(&a).unwrap();
        assert_eq!(reopened.hint(&a), None);
        // A crashed staging file must not overwrite a hard-linked target.
        let sentinel = profile.join("sentinel");
        fs::write(&sentinel, b"preserve me").unwrap();
        fs::hard_link(&sentinel, profile.join("cache/folder_sizes.tmp")).unwrap();
        reopened.record(&b, &wb, 8192);
        reopened.flush().unwrap();
        assert_eq!(fs::read(&sentinel).unwrap(), b"preserve me");
        assert_eq!(DiskStore::open(&profile, true).hint(&b), Some(8192));
        // Locked cache is non-fatal, and dirty data survives for a retry.
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(profile.join("cache/folder_sizes.lock"))
            .unwrap();
        reopened.record(&b, &wb, 16384);
        assert!(reopened.flush().is_err() && reopened.dirty());
        drop(lock);
        reopened.flush().unwrap();
        let db = profile.join("cache/folder_sizes.db");
        fs::write(&db, b"corrupt").unwrap();
        assert_eq!(DiskStore::open(&profile, true).hint(&b), None);
        drop((wa, wb, one, two, reopened));
        fs::remove_dir_all(profile).unwrap();
    }
    #[test]
    fn incremental_scan_reuses_only_clean_branches_and_audit_is_full() {
        let root = fixture("incremental");
        for i in 0..8 {
            let d = root.join(format!("branch-{i}"));
            fs::create_dir_all(&d).unwrap();
            for j in 0..128 {
                fs::write(d.join(format!("{j}.bin")), [1u8; 64]).unwrap();
            }
        }
        let cancel = AtomicBool::new(false);
        let mut engine = ScanEngine::default();
        let (first, first_work) = engine
            .scan(&root, &cancel, true, &FolderSizeWatch::open(&root).unwrap())
            .unwrap();
        assert_eq!(
            first,
            folder_size_summary(std::slice::from_ref(&root), &cancel).unwrap()
        );
        assert_eq!(first_work.reused, 0);
        assert_eq!(first_work.visited, 1033);
        let changed = root.join("branch-3");
        fs::write(changed.join("17.bin"), [2u8; 512]).unwrap();
        wait_changed(&engine.checkpoints[&changed].watch);
        let (next, work) = engine
            .scan(
                &root,
                &cancel,
                false,
                &FolderSizeWatch::open(&root).unwrap(),
            )
            .unwrap();
        assert_eq!(
            next,
            folder_size_summary(std::slice::from_ref(&root), &cancel).unwrap()
        );
        assert_eq!(next.total_bytes, first.total_bytes + 448);
        assert_eq!(work.reused, 7);
        assert_eq!(work.visited, 130);
        println!(
            "incremental visited {} -> {}, reused {}",
            first_work.visited, work.visited, work.reused
        );
        // New/deleted/replaced branches and deep changes cannot carry over
        // a total from a stale directory object.
        fs::remove_file(changed.join("1.bin")).unwrap();
        wait_changed(&engine.checkpoints[&changed].watch);
        fs::rename(root.join("branch-2"), root.join("moved")).unwrap();
        fs::create_dir(root.join("branch-2")).unwrap();
        fs::write(root.join("branch-2/new"), b"new").unwrap();
        let (next, _) = engine
            .scan(
                &root,
                &cancel,
                false,
                &FolderSizeWatch::open(&root).unwrap(),
            )
            .unwrap();
        assert_eq!(
            next,
            folder_size_summary(std::slice::from_ref(&root), &cancel).unwrap()
        );
        let (audit, audit_work) = engine
            .scan(&root, &cancel, true, &FolderSizeWatch::open(&root).unwrap())
            .unwrap();
        assert_eq!(audit, next);
        assert_eq!(audit_work.reused, 0);
        cancel.store(true, Ordering::Relaxed);
        assert!(
            engine
                .scan(
                    &root,
                    &cancel,
                    false,
                    &FolderSizeWatch::open(&root).unwrap()
                )
                .is_none()
        );
        drop(engine);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn batch7861_checkpoint_batch_keeps_newest_watches_and_cancel_preserves_cache() {
        let root = fixture("batch-eviction");
        let now = Instant::now();
        let mut engine = ScanEngine::default();
        let staged = (0..CHECKPOINT_LIMIT + 32)
            .map(|i| {
                (
                    root.join(format!("{i:04}")),
                    Checkpoint {
                        watch: FolderSizeWatch::open(&root).unwrap(),
                        summary: FolderSizeSummary::default(),
                        measured: now,
                        used: now - Duration::from_millis((CHECKPOINT_LIMIT + 32 - i) as u64),
                    },
                )
            })
            .collect::<Vec<_>>();
        engine.insert_batch(staged);
        assert_eq!(engine.checkpoints.len(), CHECKPOINT_LIMIT);
        for i in 0..CHECKPOINT_LIMIT + 32 {
            assert_eq!(
                engine
                    .checkpoints
                    .contains_key(&root.join(format!("{i:04}"))),
                i >= 32
            );
        }
        let stop = AtomicBool::new(true);
        assert!(
            engine
                .scan(&root, &stop, true, &FolderSizeWatch::open(&root).unwrap())
                .is_none()
        );
        assert_eq!(engine.checkpoints.len(), CHECKPOINT_LIMIT);
        drop(engine);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn checkpoint_count_stays_bounded() {
        let root = fixture("handles");
        let mut engine = ScanEngine::default();
        for i in 0..CHECKPOINT_LIMIT + 25 {
            let watch = FolderSizeWatch::open(&root).unwrap();
            engine.insert(
                root.join(i.to_string()),
                Checkpoint {
                    watch,
                    summary: FolderSizeSummary::default(),
                    measured: Instant::now(),
                    used: Instant::now(),
                },
            );
        }
        assert_eq!(engine.checkpoints.len(), CHECKPOINT_LIMIT);
        drop(engine);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn delta_move_delete_rename_and_idle_retirement_match_full_scan() {
        let root = fixture("mutation-matrix");
        let left = root.join("left");
        let right = root.join("right");
        let other = root.join("other");
        for d in [&left, &right, &other] {
            fs::create_dir_all(d).unwrap();
            for j in 0..140 {
                fs::write(d.join(format!("{j}.bin")), [1u8; 32]).unwrap();
            }
        }
        let stop = AtomicBool::new(false);
        let mut engine = ScanEngine::default();
        let initial = FolderSizeWatch::open(&root).unwrap();
        let (first, work) = engine.scan(&root, &stop, true, &initial).unwrap();
        assert!(work.root_stable);
        assert_eq!(engine.checkpoints.len(), 3);
        fs::rename(left.join("0.bin"), right.join("moved.bin")).unwrap();
        fs::rename(left.join("1.bin"), left.join("renamed.bin")).unwrap();
        fs::remove_file(right.join("2.bin")).unwrap();
        fs::write(right.join("3.bin"), [3u8; 128]).unwrap();
        fs::write(left.join("new.bin"), [4u8; 16]).unwrap();
        wait_changed(&engine.checkpoints[&left].watch);
        wait_changed(&engine.checkpoints[&right].watch);
        let (next, work) = engine
            .scan(&root, &stop, false, &FolderSizeWatch::open(&root).unwrap())
            .unwrap();
        assert!(work.root_stable);
        assert_eq!(work.reused, 1);
        assert_eq!(next.total_bytes, first.total_bytes - 32 + 96 + 16);
        assert_eq!(
            next,
            folder_size_summary(std::slice::from_ref(&root), &stop).unwrap()
        );
        engine.checkpoints.get_mut(&other).unwrap().used = Instant::now() - CHECKPOINT_IDLE;
        engine.prune_idle();
        assert!(!engine.checkpoints.contains_key(&other));
        drop((engine, initial));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn small_and_redundant_subtrees_do_not_allocate_extra_watches() {
        let root = fixture("adaptive-watches");
        let large = root.join("outer/inner");
        fs::create_dir_all(&large).unwrap();
        for j in 0..160 {
            fs::write(large.join(format!("{j}.bin")), b"x").unwrap();
        }
        for j in 0..40 {
            let small = root.join(format!("small-{j}"));
            fs::create_dir_all(&small).unwrap();
            fs::write(small.join("x"), b"x").unwrap();
        }
        let mut engine = ScanEngine::default();
        let stop = AtomicBool::new(false);
        let root_watch = FolderSizeWatch::open(&root).unwrap();
        let (summary, _) = engine
            .scan_for_media(
                &root,
                &stop,
                true,
                &root_watch,
                native::FolderSizeMedia::Fast,
            )
            .unwrap();
        assert_eq!(
            summary,
            folder_size_summary(std::slice::from_ref(&root), &stop).unwrap()
        );
        assert_eq!(engine.checkpoints.len(), 1);
        assert!(engine.checkpoints.contains_key(&large));
        let (summary, _) = engine
            .scan_for_media(
                &root,
                &stop,
                true,
                &root_watch,
                native::FolderSizeMedia::Seek,
            )
            .unwrap();
        assert_eq!(
            summary,
            folder_size_summary(std::slice::from_ref(&root), &stop).unwrap()
        );
        assert_eq!(engine.checkpoints.len(), 1);
        assert!(engine.checkpoints.contains_key(&root.join("outer")));
        drop((root_watch, engine));
        fs::remove_dir_all(root).unwrap();
    }
}
