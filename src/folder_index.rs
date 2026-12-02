//! Shared physical directory membership for F10, pane trees and breadcrumbs.
//! Shell display names and protocol sessions are deliberately not stored here.
//! Every reusable snapshot shares an uninterrupted volume-root observation;
//! NTFS file/parent IDs invalidate only affected membership when supported.
//! WSL, UNC and unobservable paths take the same strict fresh-read path.
use std::{
    collections::HashMap,
    ffi::OsString,
    fs,
    os::windows::fs::MetadataExt,
    path::{Component, Path, PathBuf, Prefix},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT,
};

const MAX_PARENTS: usize = 64;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_ROWS: usize = 100_000;
const MAX_AGE: Duration = Duration::from_secs(30);
type Identity = (u32, u64, u64, u64);
type Observer = Arc<Mutex<crate::listing_cache::FolderIndexWatch>>;
type ObserverKey = (PathBuf, (u32, u64, u64));
fn healthy(observer: &Observer) -> bool {
    observer.lock().is_ok_and(|mut watch| watch.healthy())
}
fn unchanged(observer: &Observer, ticket: &AtomicBool) -> bool {
    ticket.load(Ordering::Relaxed)
        && observer
            .lock()
            .is_ok_and(|mut watch| watch.unchanged(ticket))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Directory {
    pub name: OsString,
    pub attributes: u32,
    /// Preserve native FileType semantics for existing breadcrumb callers.
    pub is_dir: bool,
}
impl Directory {
    pub fn physical(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
    }
    pub fn visible(&self, show_hidden: bool) -> bool {
        show_hidden || self.attributes & FILE_ATTRIBUTE_HIDDEN == 0
    }
}
struct Snapshot {
    rows: Arc<[Directory]>,
    identity: Identity,
    watch: Observer,
    ticket: Arc<AtomicBool>,
    created: Instant,
    used: Instant,
    bytes: usize,
}
#[derive(Default)]
struct Store {
    entries: HashMap<PathBuf, Snapshot>,
    observers: HashMap<ObserverKey, Weak<Mutex<crate::listing_cache::FolderIndexWatch>>>,
    bytes: usize,
    epoch: u64,
}
#[derive(Default)]
pub struct FolderIndex {
    store: Mutex<Store>,
    hits: AtomicU64,
    reads: AtomicU64,
    observer_opens: AtomicU64,
    prune_pending: AtomicBool,
}
pub fn shared() -> &'static FolderIndex {
    static INDEX: OnceLock<FolderIndex> = OnceLock::new();
    INDEX.get_or_init(FolderIndex::default)
}

/// Normalize separators and redundant dots but never fold filename case.
/// Even local Windows directories can opt into case-sensitive names. UNC
/// provider names and WSL components must also keep their original identity.
fn key(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(d) => result.push(format!("{}:", (d as char).to_ascii_uppercase())),
                _ => result.push(prefix.as_os_str()),
            },
            Component::CurDir => {}
            _ => result.push(component.as_os_str()),
        }
    }
    Some(result)
}

/// Current access is checked on the worker for every hit. A cached folder
/// identity cannot grant access after ACL changes or a volume replacement.
fn identity(path: &Path) -> Option<Identity> {
    if !crate::listing_cache::supported_local_path(path) {
        return None;
    }
    // The shared optional native path proves current LIST/READ access and
    // rejects every reparse component in pathname queries. Unsupported or
    // ambiguous paths keep the full physical-chain plus read-only handle path.
    crate::folder_snapshot::current_directory_identity(path)
}
fn cancelled(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Operation cancelled".into())
    } else {
        Ok(())
    }
}
fn enumerate(path: &Path, cancel: &AtomicBool) -> Result<Arc<[Directory]>, String> {
    let mut rows = Vec::new();
    for item in fs::read_dir(path).map_err(|e| e.to_string())? {
        cancelled(cancel)?;
        let item = item.map_err(|e| e.to_string())?;
        let metadata = item.metadata().map_err(|e| e.to_string())?;
        // Metadata on DirEntry reports the entry's reparse attributes.
        // Keep links in membership for shell/breadcrumb callers; F10
        // explicitly filters them before walking physical directories.
        if metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY == 0 {
            continue;
        }
        let is_dir = item.file_type().map_err(|e| e.to_string())?.is_dir();
        rows.push(Directory {
            name: item.file_name(),
            attributes: metadata.file_attributes(),
            is_dir,
        });
    }
    cancelled(cancel)?;
    Ok(rows.into())
}
/// Strict fresh membership for a recursive scan that already validates the
/// physical parent and its identity before and after this call. Such a scan
/// owns its durable proof; opening a volume observer and filling the small
/// interactive cache for every visited parent would only duplicate that work.
/// This function supplies no physical-path or identity proof of its own.
pub(crate) fn read_fresh_uncached(
    path: &Path,
    cancel: &AtomicBool,
) -> Result<Arc<[Directory]>, String> {
    cancelled(cancel)?;
    enumerate(path, cancel)
}
impl FolderIndex {
    fn observer(&self, path: &Path) -> Option<Observer> {
        let root = crate::listing_cache::FolderIndexWatch::volume_root(path)?;
        let root_identity = crate::native::folder_size_identity(&root)?;
        let key = (root.clone(), root_identity);
        let prior = self
            .store
            .lock()
            .ok()?
            .observers
            .get(&key)
            .and_then(Weak::upgrade);
        if let Some(prior) = prior
            && healthy(&prior)
        {
            return Some(prior);
        }
        let watch = Arc::new(Mutex::new(crate::listing_cache::FolderIndexWatch::open(
            &root,
        )?));
        self.observer_opens.fetch_add(1, Ordering::Relaxed);
        if !healthy(&watch) || crate::native::folder_size_identity(&root) != Some(root_identity) {
            return None;
        }
        let selected = {
            let mut store = self.store.lock().ok()?;
            store
                .observers
                .retain(|_, observer| observer.strong_count() != 0);
            if let Some(prior) = store
                .observers
                .get(&key)
                .and_then(Weak::upgrade)
                .filter(healthy)
            {
                prior
            } else {
                if store.observers.len() < MAX_PARENTS {
                    store.observers.insert(key, Arc::downgrade(&watch));
                }
                watch.clone()
            }
        };
        // Dropping a duplicate observation never occurs under the store lock.
        Some(selected)
    }
    fn current(&self, path: &Path, key: &Path, cancel: &AtomicBool) -> Option<Arc<[Directory]>> {
        let (rows, expected) = {
            let store = self.store.lock().ok()?;
            let entry = store.entries.get(key)?;
            if entry.created.elapsed() >= MAX_AGE || !unchanged(&entry.watch, &entry.ticket) {
                return None;
            }
            (entry.rows.clone(), entry.identity)
        };
        if cancel.load(Ordering::Relaxed) || identity(path) != Some(expected) {
            return None;
        }
        let mut store = self.store.lock().ok()?;
        let entry = store.entries.get_mut(key)?;
        if entry.identity != expected
            || !Arc::ptr_eq(&entry.rows, &rows)
            || entry.created.elapsed() >= MAX_AGE
            || !unchanged(&entry.watch, &entry.ticket)
            || cancel.load(Ordering::Relaxed)
        {
            return None;
        }
        entry.used = Instant::now();
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some(rows)
    }

    /// Blocking work belongs on callers' existing bounded worker lanes.
    /// A forced refresh bypasses all snapshots, including still-armed ones.
    /// Errors and cancellation never overwrite a previous complete snapshot.
    pub fn read(
        &self,
        path: &Path,
        cancel: &AtomicBool,
        fresh: bool,
    ) -> Result<Arc<[Directory]>, String> {
        cancelled(cancel)?;
        let cache_key = key(path);
        if !fresh
            && let Some(rows) = cache_key
                .as_deref()
                .and_then(|key| self.current(path, key, cancel))
        {
            return Ok(rows);
        }
        let epoch = self
            .store
            .lock()
            .map_err(|_| "Folder index unavailable")?
            .epoch;
        let observed = identity(path).and_then(|id| {
            let watch = self.observer(path)?;
            let ticket = watch.lock().ok()?.register(id.1)?;
            Some((id, watch, ticket))
        });
        self.reads.fetch_add(1, Ordering::Relaxed);
        let rows = enumerate(path, cancel)?;
        if let (Some(cache_key), Some((expected, watch, ticket))) = (cache_key, observed)
            && rows.len() <= MAX_ROWS
            && !cancel.load(Ordering::Relaxed)
            && unchanged(&watch, &ticket)
            && identity(path) == Some(expected)
        {
            // Charge the shared watch to every snapshot conservatively;
            // accounting remains bounded even during observer rollover.
            let bytes = std::mem::size_of::<Snapshot>()
                + cache_key.capacity()
                + crate::listing_cache::FolderIndexWatch::allocated_bytes()
                + 2 * std::mem::size_of::<usize>()
                + std::mem::size_of::<AtomicBool>()
                + rows.len() * std::mem::size_of::<Directory>()
                + rows.iter().map(|r| r.name.capacity()).sum::<usize>();
            if bytes <= MAX_BYTES {
                let now = Instant::now();
                self.put(
                    cache_key,
                    Snapshot {
                        rows: rows.clone(),
                        identity: expected,
                        watch,
                        ticket,
                        created: now,
                        used: now,
                        bytes,
                    },
                    epoch,
                );
            }
        }
        cancelled(cancel)?;
        Ok(rows)
    }
    fn put(&self, key: PathBuf, snapshot: Snapshot, epoch: u64) {
        let mut retired = Vec::new();
        if let Ok(mut store) = self.store.lock() {
            if store.epoch != epoch || !unchanged(&snapshot.watch, &snapshot.ticket) {
                return;
            }
            for (_, old) in store
                .entries
                .extract_if(|_, s| s.created.elapsed() >= MAX_AGE)
            {
                retired.push(old);
            }
            let removed: usize = retired.iter().map(|s| s.bytes).sum();
            store.bytes = store.bytes.saturating_sub(removed);
            if let Some(old) = store.entries.remove(&key) {
                store.bytes = store.bytes.saturating_sub(old.bytes);
                retired.push(old);
            }
            while store.entries.len() >= MAX_PARENTS
                || store.bytes.saturating_add(snapshot.bytes) > MAX_BYTES
            {
                let Some(oldest) = store
                    .entries
                    .iter()
                    .min_by_key(|(_, s)| s.used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                if let Some(old) = store.entries.remove(&oldest) {
                    store.bytes = store.bytes.saturating_sub(old.bytes);
                    retired.push(old);
                }
            }
            store.bytes += snapshot.bytes;
            store.entries.insert(key, snapshot);
        }
        // Closing outstanding kernel reads can wait; do it outside the lock.
        drop(retired);
    }
    pub fn invalidate(&self, path: &Path) {
        let Some(path) = key(path) else {
            return;
        };
        let mut retired = Vec::new();
        if let Ok(mut store) = self.store.lock() {
            store.epoch = store.epoch.wrapping_add(1);
            for (_, old) in store
                .entries
                .extract_if(|p, _| p == &path || p.starts_with(&path) || path.starts_with(p))
            {
                retired.push(old);
            }
            store.bytes = store
                .bytes
                .saturating_sub(retired.iter().map(|s| s.bytes).sum::<usize>());
        }
        drop(retired);
    }
    pub fn clear(&self) {
        let retired = if let Ok(mut store) = self.store.lock() {
            store.epoch = store.epoch.wrapping_add(1);
            store.bytes = 0;
            store.observers.clear();
            std::mem::take(&mut store.entries)
        } else {
            return;
        };
        drop(retired);
    }
    /// A nonblocking idle-scheduling hint. The cache can retain physical
    /// observations even when the main panel has no shell/tree cache.
    pub fn has_retained_snapshots(&self) -> bool {
        self.store.try_lock().map_or(true, |store| {
            !store.entries.is_empty()
                || store
                    .observers
                    .values()
                    .any(|watch| watch.strong_count() == 0)
        })
    }
    /// Closing a retired observer may wait for cancellation of an
    /// overlapped kernel read. Keep it off the UI thread and coalesce idle
    /// maintenance; a worker blocked on the provider cannot spawn others.
    pub fn schedule_prune(&'static self, now: Instant) {
        if !self.has_retained_snapshots() || self.prune_pending.swap(true, Ordering::AcqRel) {
            return;
        }
        if std::thread::Builder::new()
            .name("ndr-folder-idle-prune".into())
            .spawn(move || {
                struct Reset<'a>(&'a AtomicBool);
                impl Drop for Reset<'_> {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _reset = Reset(&self.prune_pending);
                self.prune(now);
            })
            .is_err()
        {
            self.prune_pending.store(false, Ordering::Release);
        }
    }
    pub fn prune(&self, now: Instant) {
        let mut retired = Vec::new();
        if let Ok(mut store) = self.store.lock() {
            for (_, old) in store
                .entries
                .extract_if(|_, s| now.saturating_duration_since(s.created) >= MAX_AGE)
            {
                retired.push(old);
            }
            store.bytes = store
                .bytes
                .saturating_sub(retired.iter().map(|s| s.bytes).sum::<usize>());
        }
        drop(retired);
        if let Ok(mut store) = self.store.try_lock() {
            store.observers.retain(|_, watch| watch.strong_count() != 0);
        }
    }
    pub fn report(&self) -> serde_json::Value {
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        serde_json::json!({"parents":store.entries.len(),"bytes":store.bytes,
            "hits":self.hits.load(Ordering::Relaxed),"reads":self.reads.load(Ordering::Relaxed),
            "observers":store.observers.values().filter(|watch|watch.strong_count()!=0).count(),
            "observer_opens":self.observer_opens.load(Ordering::Relaxed)})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "ndr-folder-index-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn identity_normalization_preserves_provider_and_filename_case() {
        assert_eq!(
            key(Path::new("c:/Alpha/./Beta/")),
            key(Path::new("C:\\Alpha\\Beta"))
        );
        assert_ne!(key(Path::new("C:\\Alpha")), key(Path::new("C:\\alpha")));
        assert_ne!(
            key(Path::new(r"\\wsl.localhost\Ubuntu\home\User")),
            key(Path::new(r"\\wsl.localhost\Ubuntu\home\user"))
        );
        assert_ne!(
            key(Path::new(r"\\server\share\User")),
            key(Path::new(r"\\server\share\user"))
        );
        assert!(key(Path::new(r"C:\one\..\two")).is_none());
    }
    #[test]
    fn shared_rows_keep_hidden_and_reparse_policy_at_each_consumer() {
        let rows = [
            Directory {
                name: "plain".into(),
                attributes: 0x10,
                is_dir: true,
            },
            Directory {
                name: "hidden".into(),
                attributes: 0x12,
                is_dir: true,
            },
            Directory {
                name: "link".into(),
                attributes: 0x410,
                is_dir: false,
            },
        ];
        assert_eq!(
            rows.iter()
                .filter(|r| r.physical() && r.visible(false))
                .count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|r| r.physical() && r.visible(true))
                .count(),
            2
        );
        assert_eq!(rows.iter().filter(|r| r.visible(false)).count(), 2);
    }
    #[test]
    fn idle_prune_retires_expired_rows_and_dead_observers() {
        let fixture = Fixture::new();
        let index = FolderIndex::default();
        let cancel = AtomicBool::new(false);
        fs::create_dir(fixture.0.join("child")).unwrap();
        assert!(!index.has_retained_snapshots());
        index.read(&fixture.0, &cancel, false).unwrap();
        // On an unsupported provider no reusable observer is created.
        let before = index.has_retained_snapshots();
        if before {
            assert!(index.report()["parents"].as_u64().unwrap() > 0);
            assert!(!index.store.lock().unwrap().observers.is_empty());
        }
        index.prune(Instant::now() + MAX_AGE + Duration::from_secs(1));
        assert!(!index.has_retained_snapshots());
        assert_eq!(index.report()["bytes"].as_u64(), Some(0));
        assert!(index.store.lock().unwrap().observers.is_empty());
        // An invalidation can retire the last row without pruning the
        // corresponding weak observer. It still needs idle maintenance.
        index.read(&fixture.0, &cancel, false).unwrap();
        index.invalidate(&fixture.0);
        {
            let store = index.store.lock().unwrap();
            assert!(store.entries.is_empty());
            if !store.observers.is_empty() {
                assert!(
                    store
                        .observers
                        .values()
                        .all(|watch| watch.strong_count() == 0)
                );
            }
        }
        if !index.store.lock().unwrap().observers.is_empty() {
            assert!(index.has_retained_snapshots());
        }
        index.prune(Instant::now());
        assert!(!index.has_retained_snapshots());
        let _guard = index.store.lock().unwrap();
        assert!(
            index.has_retained_snapshots(),
            "busy cache schedules another idle pass without blocking"
        );
    }

    #[test]
    fn direct_snapshot_reuses_only_current_identity_and_complete_reads() {
        let fixture = Fixture::new();
        let index = FolderIndex::default();
        let cancel = AtomicBool::new(false);
        fs::create_dir(fixture.0.join("first")).unwrap();
        fs::write(fixture.0.join("file"), b"fixture").unwrap();
        let first = index.read(&fixture.0, &cancel, false).unwrap();
        assert_eq!(first.len(), 1);
        let second = index.read(&fixture.0, &cancel, false).unwrap();
        assert_eq!(
            first, second,
            "unrelated volume changes may safely force a new read"
        );
        fs::rename(fixture.0.join("first"), fixture.0.join("renamed")).unwrap();
        let third = index.read(&fixture.0, &cancel, false).unwrap();
        assert_eq!(third[0].name, "renamed");
        cancel.store(true, Ordering::Relaxed);
        assert!(index.read(&fixture.0, &cancel, true).is_err());
        cancel.store(false, Ordering::Relaxed);
        index
            .read(&fixture.0.join("renamed"), &cancel, false)
            .unwrap();
        let moved = fixture.0.with_extension("moved");
        fs::rename(&fixture.0, &moved).expect(
            "retained root and descendant snapshots must not block external ancestor rename",
        );
        assert!(index.read(&fixture.0, &cancel, false).is_err());
        fs::create_dir(&fixture.0).unwrap();
        fs::create_dir(fixture.0.join("replacement")).unwrap();
        let replacement = index.read(&fixture.0, &cancel, false).unwrap();
        assert_eq!(replacement[0].name, "replacement");
        fs::remove_dir_all(moved).unwrap();
    }
    #[test]
    fn parent_budget_and_expiry_release_observation_handles() {
        let fixture = Fixture::new();
        let index = FolderIndex::default();
        let cancel = AtomicBool::new(false);
        for n in 0..MAX_PARENTS + 4 {
            let path = fixture.0.join(n.to_string());
            fs::create_dir(&path).unwrap();
            index.read(&path, &cancel, false).unwrap();
            let store = index.store.lock().unwrap();
            assert!(store.entries.len() <= MAX_PARENTS);
            assert!(store.bytes <= MAX_BYTES);
        }
        index.prune(Instant::now() + MAX_AGE);
        let store = index.store.lock().unwrap();
        assert!(store.entries.is_empty());
        assert_eq!(store.bytes, 0);
    }

    #[test]
    fn child_attribute_change_invalidates_shared_membership() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
        let fixture = Fixture::new();
        let index = FolderIndex::default();
        let cancel = AtomicBool::new(false);
        let child = fixture.0.join("child");
        fs::create_dir(&child).unwrap();
        let first = index.read(&fixture.0, &cancel, false).unwrap();
        assert!(first[0].visible(false));
        let path = child
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let old = fs::metadata(&child).unwrap().file_attributes();
        assert_ne!(
            unsafe { SetFileAttributesW(path.as_ptr(), old | FILE_ATTRIBUTE_HIDDEN) },
            0
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let next = index.read(&fixture.0, &cancel, false).unwrap();
            if !next[0].visible(false) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "child-only attributes must invalidate the parent list"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_ne!(unsafe { SetFileAttributesW(path.as_ptr(), old) }, 0);
    }

    #[test]
    #[ignore = "owned shared-index churn and handle-lifetime stress; run alone for process metrics"]
    fn shared_directory_index_churn_and_handles() {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
        fn handles() -> u32 {
            let mut count = 0;
            assert_ne!(
                unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) },
                0
            );
            count
        }
        let fixture = Fixture::new();
        let cancel = AtomicBool::new(false);
        let paths = (0..32)
            .map(|n| fixture.0.join(format!("cached-{n:02}")))
            .collect::<Vec<_>>();
        for path in &paths {
            fs::create_dir(path).unwrap();
            fs::create_dir(path.join("child")).unwrap();
        }
        let noise = fixture.0.join("unrelated");
        fs::create_dir(&noise).unwrap();
        let before = handles();
        let index = FolderIndex::default();
        let start = Instant::now();
        for path in &paths {
            assert_eq!(index.read(path, &cancel, false).unwrap().len(), 1);
        }
        let selective = index
            .store
            .lock()
            .unwrap()
            .entries
            .values()
            .next()
            .is_some_and(|entry| entry.watch.lock().unwrap().selective());
        let mut peak = handles();
        for round in 0..96 {
            let changed = noise.join(format!("event-{round}"));
            fs::create_dir(&changed).unwrap();
            let renamed = noise.join(format!("moved-{round}"));
            fs::rename(&changed, &renamed).unwrap();
            fs::remove_dir(&renamed).unwrap();
            for path in &paths {
                let rows = index.read(path, &cancel, false).unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].name, "child");
            }
            peak = peak.max(handles());
        }
        let report = index.report();
        let live = handles();
        index.clear();
        assert_eq!(index.report()["parents"], 0);
        assert_eq!(index.report()["bytes"], 0);
        assert_eq!(index.report()["observers"], 0);
        let after = handles();
        assert!(
            peak <= before + 8,
            "bounded observer handles: before={before} peak={peak}"
        );
        assert!(
            after <= before + 2,
            "cleared observer handles: before={before} after={after}"
        );
        eprintln!(
            "shared_index_churn rounds=96 reads=3072 parents=32 selective={selective} elapsed_ms={:.3} handles_before={before} handles_live={live} handles_peak={peak} handles_after={after} report={report}",
            start.elapsed().as_secs_f64() * 1000.0
        );
    }

    #[test]
    #[ignore = "owned directory fixture and paired shared-index I/O benchmark"]
    fn shared_directory_index_owned_benchmark() {
        let fixture = Fixture::new();
        let index = FolderIndex::default();
        let cancel = AtomicBool::new(false);
        for n in 0..512 {
            fs::create_dir(fixture.0.join(format!("directory-{n:04}"))).unwrap();
        }
        for n in 0..2048 {
            fs::write(fixture.0.join(format!("file-{n:04}")), b"owned").unwrap();
        }
        let first = index.read(&fixture.0, &cancel, false).unwrap();
        assert_eq!(first.len(), 512);
        let mut fresh = Vec::new();
        let mut warm = Vec::new();
        for _ in 0..9 {
            let start = Instant::now();
            let rows = index.read(&fixture.0, &cancel, true).unwrap();
            fresh.push(start.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(rows, first);
            let start = Instant::now();
            let rows = index.read(&fixture.0, &cancel, false).unwrap();
            warm.push(start.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(rows, first);
        }
        fresh.sort_by(f64::total_cmp);
        warm.sort_by(f64::total_cmp);
        eprintln!(
            "shared_directory_index owned dirs=512 files=2048 pairs=9 fresh_median_ms={:.3} warm_median_ms={:.3} report={}",
            fresh[4],
            warm[4],
            index.report()
        );
    }

    #[test]
    fn invalidation_retires_related_paths_and_preserves_other_roots() {
        let a = Fixture::new();
        let b = Fixture::new();
        let index = FolderIndex::default();
        let cancel = AtomicBool::new(false);
        fs::create_dir(a.0.join("child")).unwrap();
        index.read(&a.0, &cancel, false).unwrap();
        index.read(&a.0.join("child"), &cancel, false).unwrap();
        let b_rows = index.read(&b.0, &cancel, false).unwrap();
        index.invalidate(&a.0.join("child"));
        let store = index.store.lock().unwrap();
        assert!(!store.entries.contains_key(&key(&a.0).unwrap()));
        assert!(
            !store
                .entries
                .contains_key(&key(&a.0.join("child")).unwrap())
        );
        drop(store);
        let b_next = index.read(&b.0, &cancel, false).unwrap();
        assert_eq!(
            b_rows, b_next,
            "unrelated volume changes may safely force a new read"
        );
    }
}
