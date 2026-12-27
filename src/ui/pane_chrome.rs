//! C# pane frame (MainWindow.xaml LeftPane): header row ("left pane", N selected, new tab +, ☰ tab list, tree), tab row (UseTabs, × per tab,
//! right-click menu = new tab / close tab / close all other tabs), address bar below (ShowAddressBar: path segment buttons + ⌄ subfolders, ... type a path,
//! ▼ history, ↻ refresh, PathClickMode), NavigateAddressAsync (including "archive!/prefix").
//! Difference (HANDOFF): tabs do not keep separate histories (one history per pane). Path segments inside archives have no ⌄ subfolder button.
//! The "tree" button toggles the Rust folder tree area instead of the C# per-pane folder tree window (the folder tree window is on hold).
use super::*;
use ndr::folder_cache::ScanWork;
#[cfg(test)]
use std::fs;

fn pane_text(language: &compat::Language, key: &str, en: &str, ko: &str) -> String {
    language.text(
        key,
        if language.code.eq_ignore_ascii_case("ko") {
            ko
        } else {
            en
        },
    )
}

/// Extensions Rust opens as archive panes (same as open_current).
fn is_archive(path: &Path) -> bool {
    let extension = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    [
        "zip", "7z", "rar", "tar", "gz", "bz2", "xz", "iso", "cab", "lzh",
    ]
    .contains(&extension.as_str())
}

use super::ftp_pane::{self, RemoteTabState};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum CrumbPath {
    Local(PathBuf),
    Remote(String),
}
impl CrumbPath {
    fn capacity(&self) -> usize {
        match self {
            Self::Local(p) => p.capacity(),
            Self::Remote(p) => p.capacity(),
        }
    }
}
type CrumbKey = (CrumbPath, bool, bool, Option<usize>);
type CrumbOwner = std::sync::Weak<Mutex<Box<dyn ftp_pane::PaneFs>>>;

#[derive(Default)]
pub(super) struct CrumbListing {
    rows: Vec<(PathBuf, String)>,
    width: Mutex<Option<(egui::FontId, u32, f32)>>,
}
impl std::ops::Deref for CrumbListing {
    type Target = [(PathBuf, String)];
    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}
impl CrumbListing {
    fn new(rows: Vec<(PathBuf, String)>) -> Self {
        Self {
            rows,
            width: Default::default(),
        }
    }
    fn bytes(&self) -> usize {
        self.rows
            .capacity()
            .saturating_mul(std::mem::size_of::<(PathBuf, String)>())
            .saturating_add(
                self.rows
                    .iter()
                    .map(|(p, n)| p.capacity().saturating_add(n.capacity()))
                    .sum::<usize>(),
            )
    }
    pub(super) fn menu_width(&self, ui: &egui::Ui, font: &egui::FontId) -> f32 {
        let scale = ui.pixels_per_point().to_bits();
        let mut width = self.width.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((old_font, old_scale, value)) = width.as_ref() {
            if old_font == font && *old_scale == scale {
                return *value;
            }
        }
        let value = ui.fonts_mut(|f| {
            self.rows
                .iter()
                .map(|(_, h)| {
                    f.layout_no_wrap(h.clone(), font.clone(), Color32::BLACK)
                        .size()
                        .x
                })
                .fold(0.0f32, f32::max)
        });
        *width = Some((font.clone(), scale, value));
        value
    }
}
struct CrumbCacheEntry {
    rows: Arc<CrumbListing>,
    owner: Option<CrumbOwner>,
    bytes: usize,
    last_used: Instant,
}
struct CrumbRead {
    key: CrumbKey,
    owner: Option<CrumbOwner>,
    cancel: Arc<AtomicBool>,
    result: std::sync::mpsc::Receiver<Result<Vec<(PathBuf, String)>, String>>,
}
impl Drop for CrumbRead {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
#[derive(Default)]
pub(super) struct CrumbCache {
    entries: HashMap<CrumbKey, CrumbCacheEntry>,
    bytes: usize,
    // Local/UNC and remote protocols each own one bounded lane. Cancelled
    // calls retain their slot until the provider returns.
    pending: [Option<CrumbRead>; 2],
}
impl CrumbCache {
    const MAX_ENTRIES: usize = 64;
    const MAX_BYTES: usize = 8 * 1024 * 1024;
    fn cancel_lane(&mut self, lane: usize) {
        let slot = &mut self.pending[lane];
        if let Some(read) = slot.as_ref() {
            read.cancel.store(true, Ordering::Relaxed);
        }
        if slot.as_ref().is_some_and(|read| {
            !matches!(
                read.result.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            )
        }) {
            *slot = None;
        }
    }
    pub(super) fn cancel_read(&mut self) {
        for lane in 0..2 {
            self.cancel_lane(lane);
        }
        // Rendered local rows live for one popup. Reopening must validate
        // through the shared index on the worker, especially for WSL/UNC
        // providers that cannot supply a continuous change observation.
        let mut retired = 0usize;
        self.entries.retain(|key, entry| {
            let keep = !matches!(&key.0, CrumbPath::Local(_)) || key.1;
            if !keep {
                retired = retired.saturating_add(entry.bytes);
            }
            keep
        });
        self.bytes = self.bytes.saturating_sub(retired);
    }
    pub(super) fn reading(&self) -> bool {
        self.pending.iter().any(Option::is_some)
    }
    pub(super) fn clear(&mut self) {
        self.cancel_read();
        self.entries.clear();
        self.bytes = 0;
    }
    pub(super) fn invalidate_local_branch(&mut self, path: &Path) {
        ndr::folder_index::shared().invalidate(path);
        // A parent mutation may also retire cached descendants. Keep
        // other roots, remote sessions, and the drive-list cache intact.
        let affected = |key: &CrumbKey| matches!(&key.0,CrumbPath::Local(p) if !key.1&&(p==path||p.starts_with(path)));
        let mut retired = 0usize;
        self.entries.retain(|key, entry| {
            if affected(key) {
                retired = retired.saturating_add(entry.bytes);
                false
            } else {
                true
            }
        });
        self.bytes = self.bytes.saturating_sub(retired);
        if self.pending[0].as_ref().is_some_and(|r| affected(&r.key)) {
            self.cancel_lane(0);
        }
    }
    // Outer None means the lane is available for a new read; Some(None)
    // means a worker is still draining and the menu must remain pending.
    fn poll_existing(
        &mut self,
        lane: usize,
        key: &CrumbKey,
        owner: Option<&CrumbOwner>,
    ) -> Option<Option<Arc<CrumbListing>>> {
        use std::sync::mpsc::TryRecvError;
        self.cancel_lane(1 - lane);
        if let Some(read) = &self.pending[lane] {
            let same_owner = match (read.owner.as_ref(), owner) {
                (None, None) => true,
                (Some(a), Some(b)) => a.ptr_eq(b),
                _ => false,
            };
            let same = read.key == *key && same_owner && !read.cancel.load(Ordering::Relaxed);
            if !same {
                read.cancel.store(true, Ordering::Relaxed);
            }
            match read.result.try_recv() {
                Ok(result) => {
                    self.pending[lane] = None;
                    if same {
                        return Some(Some(match result {
                            Ok(rows) => self.insert(key.clone(), owner.cloned(), rows),
                            Err(_) => self.get(key, owner).unwrap_or_default(),
                        }));
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.pending[lane] = None;
                    if same {
                        return Some(Some(Arc::new(CrumbListing::default())));
                    }
                }
                Err(TryRecvError::Empty) => return Some(self.get(key, owner)),
            }
        }
        self.get(key, owner).map(Some)
    }
    fn poll_local(&mut self, key: CrumbKey, ctx: &egui::Context) -> Option<Arc<CrumbListing>> {
        self.poll_local_with(key, ctx, read_local_crumb_children)
    }
    fn poll_local_with(
        &mut self,
        key: CrumbKey,
        ctx: &egui::Context,
        read: fn(&Path, bool, bool, &AtomicBool) -> Result<Vec<(PathBuf, String)>, String>,
    ) -> Option<Arc<CrumbListing>> {
        if let Some(result) = self.poll_existing(0, &key, None) {
            return result;
        }
        let CrumbPath::Local(path) = &key.0 else {
            return Some(Arc::new(CrumbListing::default()));
        };
        let (path, drives, hidden) = (path.clone(), key.1, key.2);
        let (tx, result) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let ctx = ctx.clone();
        let worker = thread::Builder::new()
            .name("ndr-local-crumb".into())
            .spawn(move || {
                let rows = read(&path, drives, hidden, &stop);
                let _ = tx.send(rows);
                ctx.request_repaint();
            });
        if worker.is_err() {
            return Some(Arc::new(CrumbListing::default()));
        }
        self.pending[0] = Some(CrumbRead {
            key,
            owner: None,
            cancel,
            result,
        });
        None
    }
    fn poll_remote(
        &mut self,
        key: CrumbKey,
        remote: &ftp_pane::PaneRemote,
        ctx: &egui::Context,
    ) -> Option<Arc<CrumbListing>> {
        use std::sync::{TryLockError, mpsc};
        let owner = Arc::downgrade(&remote.fs);
        if let Some(result) = self.poll_existing(1, &key, Some(&owner)) {
            return result;
        }
        if remote.busy.load(Ordering::Acquire) {
            return Some(Arc::new(CrumbListing::default()));
        }
        let (tx, result) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let fs = remote.fs.clone();
        let busy = remote.busy.clone();
        let ctx = ctx.clone();
        // A remote path is protocol text, not a Windows filesystem path.
        // Backslashes in Unix folder names must survive unchanged.
        let CrumbPath::Remote(folder) = &key.0 else {
            return Some(Arc::new(CrumbListing::default()));
        };
        let folder = folder.clone();
        let worker = thread::Builder::new()
            .name("ndr-remote-crumb".into())
            .spawn(move || {
                let rows = (|| {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    let mut fs = loop {
                        if stop.load(Ordering::Relaxed) || busy.load(Ordering::Acquire) {
                            return Err("Operation cancelled".into());
                        }
                        match fs.try_lock() {
                            Ok(fs) => break fs,
                            Err(TryLockError::Poisoned(_)) => {
                                return Err("Network connection unavailable".into());
                            }
                            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                                thread::sleep(Duration::from_millis(20))
                            }
                            Err(TryLockError::WouldBlock) => {
                                return Err("Network connection busy".into());
                            }
                        }
                    };
                    if stop.load(Ordering::Relaxed) || busy.load(Ordering::Acquire) {
                        return Err("Operation cancelled".into());
                    }
                    let items = fs.list_menu_cancel(&folder, &stop)?;
                    drop(fs);
                    let mut children = Vec::new();
                    for entry in items.iter() {
                        if stop.load(Ordering::Relaxed) {
                            return Err("Operation cancelled".into());
                        }
                        // Preserve the original menu's hidden-folder policy.
                        if entry.is_dir
                            && entry.name != "."
                            && entry.name != ".."
                            && !entry.name.is_empty()
                            && !entry.name.contains('/')
                        {
                            children.push((
                                PathBuf::from(ftp_pane::join_remote(&folder, &entry.name)),
                                entry.name.clone(),
                            ));
                        }
                    }
                    children.sort_by_cached_key(|child| child.1.to_uppercase());
                    if stop.load(Ordering::Relaxed) {
                        return Err("Operation cancelled".into());
                    }
                    Ok(children)
                })();
                let _ = tx.send(rows);
                ctx.request_repaint();
            });
        if worker.is_err() {
            return Some(Arc::new(CrumbListing::default()));
        }
        self.pending[1] = Some(CrumbRead {
            key,
            owner: Some(owner),
            cancel,
            result,
        });
        None
    }
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub(super) fn prune_idle(&mut self, now: Instant) {
        ndr::folder_index::shared().prune(now);
        self.entries.retain(|_, entry| {
            let keep = entry.bytes <= Self::MAX_BYTES
                && now.saturating_duration_since(entry.last_used) < Duration::from_secs(120)
                && entry
                    .owner
                    .as_ref()
                    .is_none_or(|owner| owner.strong_count() != 0);
            if !keep {
                self.bytes = self.bytes.saturating_sub(entry.bytes);
            }
            keep
        });
    }
    fn get(&mut self, key: &CrumbKey, owner: Option<&CrumbOwner>) -> Option<Arc<CrumbListing>> {
        let entry = self.entries.get_mut(key)?;
        let matches = match (entry.owner.as_ref(), owner) {
            (None, None) => true,
            (Some(a), Some(b)) => a.ptr_eq(b),
            _ => false,
        };
        matches.then(|| {
            entry.last_used = Instant::now();
            entry.rows.clone()
        })
    }
    fn insert(
        &mut self,
        key: CrumbKey,
        owner: Option<CrumbOwner>,
        rows: Vec<(PathBuf, String)>,
    ) -> Arc<CrumbListing> {
        let rows = Arc::new(CrumbListing::new(rows));
        let bytes = rows
            .bytes()
            .saturating_add(key.0.capacity())
            .saturating_add(std::mem::size_of::<CrumbCacheEntry>());
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
        // Keep at most one oversized snapshot, rather than enumerating it
        // again on every paint. All other menu snapshots share a fixed cap.
        if self.entries.len() >= Self::MAX_ENTRIES
            || self.bytes.saturating_add(bytes) > Self::MAX_BYTES
        {
            self.clear();
        }
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            CrumbCacheEntry {
                rows: rows.clone(),
                owner,
                bytes,
                last_used: Instant::now(),
            },
        );
        rows
    }
}

fn read_local_crumb_children(
    path: &Path,
    drives: bool,
    hidden: bool,
    cancel: &AtomicBool,
) -> Result<Vec<(PathBuf, String)>, String> {
    let mut children = Vec::new();
    let check = || {
        if cancel.load(Ordering::Relaxed) {
            Err("Operation cancelled".to_owned())
        } else {
            Ok(())
        }
    };
    check()?;
    if drives {
        for root in native::drives() {
            check()?;
            let name = root
                .to_string_lossy()
                .trim_end_matches(['\\', '/'])
                .to_owned();
            let header = match native::volume_label(&root).filter(|l| !l.trim().is_empty()) {
                Some(label) => format!("{label} ({name})"),
                None => name,
            };
            children.push((root, header));
        }
    } else {
        let items = ndr::folder_index::shared().read(path, cancel, false)?;
        for item in items.iter() {
            check()?;
            if !item.is_dir || !item.visible(hidden) {
                continue;
            }
            children.push((
                path.join(&item.name),
                item.name.to_string_lossy().into_owned(),
            ));
        }
        children.sort_by_cached_key(|child| child.1.to_uppercase());
    }
    check()?;
    Ok(children)
}

#[test]
fn local_crumb_worker_is_bounded_and_discards_cancelled_reads() {
    static ENTERED: AtomicBool = AtomicBool::new(false);
    static RELEASE: AtomicBool = AtomicBool::new(false);
    fn delayed(
        path: &Path,
        _: bool,
        _: bool,
        _: &AtomicBool,
    ) -> Result<Vec<(PathBuf, String)>, String> {
        if path == Path::new("slow") {
            ENTERED.store(true, Ordering::Release);
            let deadline = Instant::now() + Duration::from_secs(4);
            while !RELEASE.load(Ordering::Acquire) {
                if Instant::now() > deadline {
                    return Err("fixture timeout".into());
                }
                thread::sleep(Duration::from_millis(2));
            }
        }
        Ok(vec![(
            path.to_path_buf(),
            path.to_string_lossy().into_owned(),
        )])
    }
    let ctx = egui::Context::default();
    let mut cache = CrumbCache::default();
    let a = (CrumbPath::Local("slow".into()), false, false, None);
    let b = (CrumbPath::Local("next".into()), false, false, None);
    let start = Instant::now();
    assert!(cache.poll_local_with(a.clone(), &ctx, delayed).is_none());
    assert!(start.elapsed() < Duration::from_millis(250));
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ENTERED.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(2));
    }
    cache.cancel_read();
    for _ in 0..100 {
        assert!(cache.poll_local_with(b.clone(), &ctx, delayed).is_none());
    }
    RELEASE.store(true, Ordering::Release);
    loop {
        if let Some(rows) = cache.poll_local_with(b.clone(), &ctx, delayed) {
            assert_eq!(rows[0].1, "next");
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(2));
    }
    assert!(cache.get(&a, None).is_none());
}

#[test]
fn f10_branch_invalidation_keeps_unrelated_crumbs_and_remote_sessions() {
    let mut cache = CrumbCache::default();
    let rows = || vec![(PathBuf::from("child"), "child".into())];
    let local = |p: &str, hidden| (CrumbPath::Local(PathBuf::from(p)), false, hidden, None);
    let parent = local(r"C:\owned", false);
    let hidden = local(r"C:\owned", true);
    let child = local(r"C:\owned\sub", false);
    let sibling = local(r"C:\owned-other", false);
    let drive = (CrumbPath::Local(PathBuf::from(r"C:\")), true, false, None);
    let remote = (CrumbPath::Remote("/owned".into()), false, false, Some(0));
    for key in [&parent, &hidden, &child, &sibling, &drive, &remote] {
        cache.insert(key.clone(), None, rows());
    }
    cache.invalidate_local_branch(Path::new(r"C:\owned"));
    for key in [&parent, &hidden, &child] {
        assert!(cache.get(key, None).is_none());
    }
    for key in [&sibling, &drive, &remote] {
        assert!(cache.get(key, None).is_some());
    }
    assert_eq!(
        cache.bytes,
        cache.entries.values().map(|v| v.bytes).sum::<usize>()
    );
}

#[test]
fn crumb_cache_shares_large_rows_and_keeps_hidden_modes_and_owners_separate() {
    let mut cache = CrumbCache::default();
    let key = (
        CrumbPath::Local(PathBuf::from("folder")),
        false,
        false,
        None,
    );
    let rows = (0..20_000)
        .map(|i| (PathBuf::from(format!("folder/{i}")), format!("child-{i}")))
        .collect();
    let first = cache.insert(key.clone(), None, rows);
    for _ in 0..1000 {
        assert!(Arc::ptr_eq(&first, &cache.get(&key, None).unwrap()));
    }
    let hidden = (key.0.clone(), false, true, None);
    assert!(cache.get(&hidden, None).is_none());
    for i in 0..100 {
        cache.insert(
            (
                CrumbPath::Local(PathBuf::from(format!("item-{i}"))),
                false,
                false,
                None,
            ),
            None,
            vec![(PathBuf::from("name"), "n".into())],
        );
        assert!(cache.entries.len() <= CrumbCache::MAX_ENTRIES);
        assert!(cache.bytes <= CrumbCache::MAX_BYTES);
    }
    let large = cache.insert(
        key.clone(),
        None,
        vec![(PathBuf::from("huge"), "x".repeat(CrumbCache::MAX_BYTES + 1))],
    );
    assert_eq!(cache.entries.len(), 1);
    assert!(Arc::ptr_eq(&large, &cache.get(&key, None).unwrap()));
    cache.prune_idle(Instant::now());
    assert!(
        cache.is_empty(),
        "oversized snapshot is retired after closing"
    );
    cache.insert(key.clone(), None, vec![(PathBuf::from("name"), "n".into())]);
    cache.prune_idle(Instant::now() + Duration::from_secs(121));
    assert!(cache.is_empty(), "idle snapshots expire");
    cache.clear();
    assert_eq!(cache.bytes, 0);
    assert!(cache.get(&key, None).is_none());
    assert_eq!(
        first.len(),
        20_000,
        "a painting snapshot may outlive invalidation"
    );
}

#[test]
fn closing_local_and_wsl_crumbs_revalidates_next_popup_without_changing_active_rows() {
    let mut cache = CrumbCache::default();
    let remote = (CrumbPath::Remote("/kept".into()), false, false, Some(0));
    let drive = (CrumbPath::Local("C:\\".into()), true, false, None);
    cache.insert(
        remote.clone(),
        None,
        vec![("/kept".into(), "remote".into())],
    );
    cache.insert(drive.clone(), None, vec![("C:\\".into(), "drive".into())]);
    for path in [
        r"C:\owned\folder",
        r"\\wsl.localhost\Ubuntu\home\owned",
        r"\\server\share\owned",
    ] {
        let key = (CrumbPath::Local(path.into()), false, false, None);
        for _ in 0..3 {
            let active = cache.insert(
                key.clone(),
                None,
                vec![(PathBuf::from(path).join("child"), "child".into())],
            );
            for _ in 0..10 {
                assert!(Arc::ptr_eq(&active, &cache.get(&key, None).unwrap()));
            }
            cache.cancel_read();
            assert!(cache.get(&key, None).is_none());
            assert_eq!(active.len(), 1);
            assert!(cache.get(&remote, None).is_some());
            assert!(cache.get(&drive, None).is_some());
        }
    }
    assert_eq!(
        cache.bytes,
        cache.entries.values().map(|e| e.bytes).sum::<usize>()
    );
}

#[test]
fn shared_physical_membership_reaches_f10_shell_and_breadcrumbs() {
    let root =
        std::env::temp_dir().join(format!("ndr-shared-folder-surfaces-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            ndr::folder_index::shared().invalidate(&self.0);
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    for name in ["Alpha", "beta", "한글"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    fs::write(root.join("ordinary-file"), b"owned fixture").unwrap();
    let cancel = AtomicBool::new(false);
    let options = ndr::folder_tree::ScanOptions::default();
    let listing = ndr::listing_cache::ListingCache::default();
    let f10 = ndr::folder_tree::read_child_names(&root, &options, &cancel, Some(&listing)).unwrap();
    let crumbs = read_local_crumb_children(&root, false, false, &cancel).unwrap();
    let shell = ndr::shell_tree::children(&root, false);
    let names = |values: Vec<String>| {
        values
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(
        names(f10.clone()),
        names(crumbs.into_iter().map(|(_, n)| n).collect())
    );
    assert_eq!(
        names(f10),
        names(
            shell
                .into_iter()
                .map(|n| n.key.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        )
    );
    fs::rename(root.join("beta"), root.join("changed")).unwrap();
    ndr::folder_index::shared().invalidate(&root);
    let fresh = read_local_crumb_children(&root, false, false, &cancel).unwrap();
    assert!(fresh.iter().any(|(_, n)| n == "changed"));
    assert!(!fresh.iter().any(|(_, n)| n == "beta"));
}

impl Pane {
    pub(super) fn active_network_tab(&self) -> bool {
        self.tabs
            .get(self.tab)
            .and_then(|key| self.remote_tabs.get(key))
            .is_some_and(|slot| matches!(slot.state, RemoteTabState::Active))
    }

    pub(super) fn pending_network_tab(&self, tab: usize) -> bool {
        self.tabs
            .get(tab)
            .and_then(|key| self.remote_tabs.get(key))
            .is_some_and(ftp_pane::RemoteTab::connecting)
    }

    pub(super) fn persisted_local_tabs(&self) -> (String, Vec<String>, usize) {
        let mut tabs = Vec::new();
        let mut selected = None;
        let mut fallback = None;
        for (i, path) in self.tabs.iter().enumerate() {
            if self.remote_tabs.contains_key(path) {
                continue;
            }
            if i == self.tab {
                selected = Some(tabs.len());
            }
            if path == &self.path {
                fallback = Some(tabs.len());
            }
            tabs.push(path.to_string_lossy().into_owned());
        }
        if tabs.is_empty() {
            tabs.push(self.path.to_string_lossy().into_owned());
        }
        let selected = selected.or(fallback).unwrap_or(0);
        (tabs[selected].clone(), tabs, selected)
    }

    pub(super) fn network_tab_caption(&self, tab: usize, my_computer: &str) -> String {
        let path = &self.tabs[tab];
        if let Some(slot) = self.remote_tabs.get(path) {
            if slot.connecting() {
                format!("{} \u{2026}", slot.caption)
            } else {
                slot.caption.clone()
            }
        } else {
            tab_name(path, my_computer)
        }
    }

    pub(super) fn network_tab_tooltip(&self, tab: usize) -> String {
        let path = &self.tabs[tab];
        if let Some(slot) = self.remote_tabs.get(path) {
            if tab == self.tab {
                if let Some(remote) = &self.remote {
                    return remote.address();
                }
            }
            return slot.endpoint.clone();
        }
        path.to_string_lossy().into_owned()
    }
}

impl App {
    fn tab_switch_blocked(&mut self, index: usize) -> bool {
        if self.panes[index]
            .remote
            .as_ref()
            .is_some_and(|r| r.busy.load(Ordering::Acquire))
        {
            self.status = self.language_pack.text(
                "RES.FTP_CANNOTDISCONNECT",
                "Cannot be disconnected while any operation is working.",
            );
            return true;
        }
        false
    }

    /// Close a non-displayed slot; pending results are rejected by their
    /// opaque key. Never call close on a client shared by a different tab.
    pub(super) fn remove_inactive_network_tab(&mut self, index: usize, tab: usize) {
        let pane = &mut self.panes[index];
        if tab >= pane.tabs.len() || tab == pane.tab {
            return;
        }
        pane.tab_history.resize(pane.tabs.len(), Default::default());
        let key = pane.tabs.remove(tab);
        pane.tab_history.remove(tab);
        if let Some(slot) = pane.remote_tabs.remove(&key) {
            if let RemoteTabState::Parked { remote, .. } = slot.state {
                ftp_pane::close_later(remote);
            }
        }
        if pane.tab > tab {
            pane.tab -= 1;
        }
    }

    /// Called only after a successful local CloseOthers navigation.
    pub(super) fn discard_inactive_network_tabs(&mut self, index: usize) {
        let pane = &mut self.panes[index];
        debug_assert!(!pane.active_network_tab());
        for (_, slot) in std::mem::take(&mut pane.remote_tabs) {
            if let RemoteTabState::Parked { remote, .. } = slot.state {
                ftp_pane::close_later(remote);
            }
        }
    }

    /// Cross-mode switch without reconnecting. Invalidates old listing
    /// generations, stops the local watcher, and restores the saved client.
    /// Pending login tabs do not replace the usable file list.
    fn switch_network_tab(&mut self, index: usize, tab: usize) -> bool {
        if tab >= self.panes[index].tabs.len() {
            return false;
        }
        self.defer_network_tab_activation(index);
        if self.panes[index].tab == tab {
            return true;
        }
        let key = self.panes[index].tabs[tab].clone();
        if self.panes[index].pending_network_tab(tab) {
            if let Some(slot) = self.panes[index].remote_tabs.get_mut(&key) {
                slot.state = RemoteTabState::Connecting { activate: true };
                self.status = super::remote_window::net_template(
                    self.language_pack
                        .text("NDR.NET_FTP_CONNECTING", "Connecting to {host}\u{2026}"),
                    &[("host", &slot.caption)],
                );
            }
            self.active = index;
            return false;
        }
        if self.tab_switch_blocked(index) {
            return false;
        }
        self.discard_vault(index);
        if self.panes[index].vault.is_some() {
            return false;
        }
        self.cancel_local_navigation(index);
        let ctx = self.egui_ctx.clone();
        self.arm_folder_watch(index, None, &ctx);
        self.pending_focus[index] = None;
        self.typed_search[index] = TypedSearch::default();
        if self
            .pane_message
            .as_ref()
            .is_some_and(|(_, i, _)| *i == index)
        {
            self.pane_message = None;
        }
        let pane = &mut self.panes[index];
        pane.listing_cancel.store(true, Ordering::Relaxed);
        pane.generation = pane.generation.wrapping_add(1);
        pane.cancel_automatic_folder_jobs();
        pane.cancel_manual_folder_jobs();
        if let Some(remote) = pane.remote.take() {
            if let Ok(mut tree) = remote.tree.lock() {
                tree.cancel_pending();
            }
            let focus = pane.entries.get(pane.cursor).map(|e| e.name.clone());
            if let Some(slot) = pane.remote_tabs.get_mut(&pane.tabs[pane.tab]) {
                slot.endpoint = remote.address();
                slot.state = RemoteTabState::Parked {
                    remote,
                    log_height: pane.ftp_log_height,
                    focus,
                };
            } else {
                // Compatibility with legacy/directly injected panes.
                ftp_pane::close_later(remote);
            }
        }
        pane.tab_history.resize(pane.tabs.len(), Default::default());
        pane.tab_history[pane.tab] = (
            std::mem::take(&mut pane.back),
            std::mem::take(&mut pane.forward),
        );
        let (back, forward) = std::mem::take(&mut pane.tab_history[tab]);
        pane.back = back;
        pane.forward = forward;
        pane.tab = tab;
        pane.archive = None;
        pane.ftp_log_snapshot = None;
        pane.address_editing = false;
        pane.tree_label_click = None;
        pane.tree_edit = None;
        self.tree_focus = None;
        pane.entries.clear();
        pane.selected.clear();
        pane.cursor = 0;
        pane.anchor = 0;
        pane.listed = None;
        pane.error = None;
        pane.view = PaneView::default();
        pane.local_snapshot = None;
        pane.search_results = false;
        pane.entry_share_revision = None;
        pane.prepared_field_max = None;
        pane.summary = None;
        pane.descriptions.clear();
        pane.folder_sizes.clear();
        pane.folder_bytes.clear();
        pane.folder_hint_bytes.clear();
        pane.disk = None;
        pane.drive_infos.clear();
        pane.first_column = 0;
        pane.detail_x = 0.0;
        pane.advance_listing_revision();
        if let Some(slot) = pane.remote_tabs.get_mut(&key) {
            let RemoteTabState::Parked {
                remote,
                log_height,
                focus,
            } = std::mem::replace(&mut slot.state, RemoteTabState::Active)
            else {
                unreachable!("only a connected inactive network tab can be selected");
            };
            pane.path = slot.local_path.clone();
            pane.address = remote.address();
            pane.ftp_log_height = log_height;
            pane.remote = Some(remote);
            self.pending_focus[index] = focus;
        } else {
            pane.path = key;
            pane.address = pane.path.to_string_lossy().into_owned();
        }
        self.active = index;
        if self.panes[index].remote.is_some() {
            self.status = self.panes[index].address.clone();
            self.refresh_remote_navigation(index);
        } else {
            self.status.clear();
            // No synchronous UNC/provider probe when leaving a network tab.
            self.refresh(index);
        }
        true
    }

    /// Open a local location without consuming the live remote session.
    pub(super) fn open_local_tab(&mut self, index: usize, path: PathBuf) {
        if self.tab_switch_blocked(index) {
            return;
        }
        if self.request_tab_navigation(
            index,
            path.clone(),
            super::panes::LocalHistory::NewTab,
            None,
            None,
            false,
        ) {
            return;
        }
        // A locked vault cannot be replaced even by a new local tab.
        self.discard_vault(index);
        if self.panes[index].vault.is_some() {
            return;
        }
        let pane = &mut self.panes[index];
        pane.tab_history.resize(pane.tabs.len(), Default::default());
        pane.tabs.push(path);
        pane.tab_history.push(Default::default());
        self.select_tab(index, self.panes[index].tabs.len() - 1);
    }

    /// A connected tab can be closed even when it is the only tab; leave
    /// a usable local folder rather than an empty pane.
    fn close_network_aware_tab(&mut self, index: usize, tab: usize) {
        let pane = &self.panes[index];
        if tab >= pane.tabs.len() {
            return;
        }
        self.cancel_local_navigation(index);
        if tab != self.panes[index].tab {
            self.remove_inactive_network_tab(index, tab);
            return;
        }
        if self.tab_switch_blocked(index) {
            return;
        }
        let next = {
            let pane = &self.panes[index];
            (tab + 1..pane.tabs.len())
                .chain((0..tab).rev())
                .find(|&t| !pane.pending_network_tab(t))
        };
        let next = if let Some(next) = next {
            next
        } else {
            let pane = &mut self.panes[index];
            pane.tab_history.resize(pane.tabs.len(), Default::default());
            pane.tabs.push(pane.path.clone());
            pane.tab_history.push(Default::default());
            pane.tabs.len() - 1
        };
        let path = self.panes[index].tabs[next].clone();
        if self.request_tab_navigation(
            index,
            path.clone(),
            super::panes::LocalHistory::CloseTab(next),
            Some((next, path)),
            None,
            true,
        ) {
            return;
        }
        if self.switch_network_tab(index, next) {
            self.remove_inactive_network_tab(index, tab);
        }
    }

    fn close_other_network_aware_tabs(&mut self, index: usize, tab: usize) {
        if tab >= self.panes[index].tabs.len()
            || self.panes[index].pending_network_tab(tab)
            || self.tab_switch_blocked(index)
        {
            return;
        }
        self.cancel_local_navigation(index);
        let path = self.panes[index].tabs[tab].clone();
        if self.request_tab_navigation(
            index,
            path.clone(),
            super::panes::LocalHistory::CloseOthers(tab),
            Some((tab, path)),
            None,
            true,
        ) {
            return;
        }
        if !self.switch_network_tab(index, tab) {
            return;
        }
        for t in (0..self.panes[index].tabs.len()).rev() {
            if t != self.panes[index].tab {
                self.remove_inactive_network_tab(index, t);
            }
        }
    }

    /// Original pmTab (DFM): pmiCloseTab, pmiCloseAllTab, N02 ("-"), pmiNewTab. The two close items are enabled only with two or more tabs, like C#.
    /// The original tab row (FUN_0048a534) disables the two close items when no tab is under the pointer (None).
    pub(super) fn tab_actions(
        &self,
        ui: &mut egui::Ui,
        index: usize,
        tab: Option<usize>,
    ) -> Option<String> {
        let menu = |key: &str, fallback: &str| {
            self.language_pack
                .text(&format!("formMain.Menu.{key}"), fallback)
        };
        let ko = self.language == "ko";
        let under = tab.is_some();
        let tab = tab.unwrap_or(self.panes[index].tab);
        let several = self.panes[index].tabs.len() > 1 && under;
        let closeable = under && (several || self.panes[index].active_network_tab());
        let mut chosen = None;
        if ui
            .add_enabled(
                closeable,
                egui::Button::new(menu(
                    "pmiCloseTab",
                    if ko { "탭 닫기" } else { "Close Tab" },
                )),
            )
            .clicked()
        {
            chosen = Some(format!("closeTab:{tab}"));
        }
        if ui
            .add_enabled(
                several && !self.panes[index].pending_network_tab(tab),
                egui::Button::new(pane_text(
                    &self.language_pack,
                    "NDR.UI_PANE_CLOSE_OTHER_TABS",
                    "Close other tabs",
                    "다른 탭 모두 닫기",
                )),
            )
            .clicked()
        {
            chosen = Some(format!("closeOthers:{tab}"));
        }
        ui.separator();
        if ui
            .button(menu("pmiNewTab", if ko { "새 탭" } else { "New Tab" }))
            .clicked()
        {
            chosen = Some(format!("newTabFrom:{tab}"));
        }
        if chosen.is_some() {
            ui.close();
        }
        chosen
    }

    /// Tab commands (C# PaneState per tab: each tab keeps its own back/forward history).
    pub(super) fn tab_command(&mut self, index: usize, command: &str, ctx: &egui::Context) {
        let number = |prefix: &str| {
            command
                .strip_prefix(prefix)
                .and_then(|n| n.parse::<usize>().ok())
        };
        if let Some(t) = number("tab:") {
            return self.select_tab(index, t);
        }
        if let Some(t) = number("newTabFrom:") {
            if self.tab_switch_blocked(index) {
                return;
            }
            if self.panes[index].vault.is_some() {
                self.discard_vault(index);
                if self.panes[index].vault.is_some() {
                    return;
                }
            }
            // C# AddTab(side, state): a new tab with that tab's location (empty history).
            let path = self.new_tab_location(index, t);
            if self.request_tab_navigation(
                index,
                path.clone(),
                super::panes::LocalHistory::NewTab,
                None,
                None,
                true,
            ) {
                return;
            }
            let pane = &mut self.panes[index];
            pane.tab_history.resize(pane.tabs.len(), Default::default());
            pane.tabs.push(path);
            pane.tab_history.push(Default::default());
            let last = pane.tabs.len() - 1;
            return self.select_tab(index, last);
        }
        if let Some(t) = number("closeTab:") {
            if !self.panes[index].remote_tabs.is_empty() {
                return self.close_network_aware_tab(index, t);
            }
            // Original pmiCloseTabClick (0x442578) -> FUN_00442414, the × button TNXTabSet.CloseTabClick (0x7d17c8): after deleting a tab, TabsChanged (0x7d161c)
            // keeps TabIndex at the same number clamped to [0, count - 1]. So closing a tab before the current one shifted the mark to the next tab;
            // closing from the menu switched to that tab (OnChange), while closing with × only moved the mark and left the pane as is (mark and pane out of sync).
            // Fixed: NDR keeps the current tab when an earlier tab closes. Closing the current tab goes to the tab with the same number (or the last) like the original.
            // FUN_0048a3dc (tab removal): with one tab nothing happens; otherwise the tab row stays visible only while more than one tab
            // will remain (Visible = count > 2 before removal), then the tab object is freed and removed.
            self.cancel_local_navigation(index);
            let pane = &self.panes[index];
            if pane.tabs.len() <= 1 || t >= pane.tabs.len() {
                return;
            }
            if pane.tab == t {
                let next = if t + 1 < pane.tabs.len() {
                    t + 1
                } else {
                    t - 1
                };
                let path = pane.tabs[next].clone();
                if self.request_tab_navigation(
                    index,
                    path.clone(),
                    super::panes::LocalHistory::CloseTab(next),
                    Some((next, path.clone())),
                    None,
                    true,
                ) {
                    return;
                }
            }
            let pane = &mut self.panes[index];
            pane.tab_history.resize(pane.tabs.len(), Default::default());
            let selected = pane.tab == t;
            if !selected {
                // Keep the current tab's history and remove only the closed tab.
                pane.tabs.remove(t);
                pane.tab_history.remove(t);
                if pane.tab > t {
                    pane.tab -= 1;
                }
                return;
            }
            pane.tabs.remove(t);
            pane.tab_history.remove(t);
            let next = t.min(pane.tabs.len() - 1);
            let (back, forward) = std::mem::take(&mut pane.tab_history[next]);
            pane.back = back;
            pane.forward = forward;
            pane.tab = next;
            return self.show_tab(index);
        }
        if let Some(t) = number("closeOthers:") {
            if !self.panes[index].remote_tabs.is_empty() {
                return self.close_other_network_aware_tabs(index, t);
            }
            // Original pmiCloseAllTabClick (0x4425d8): the tab under the popup point (IndexOfTabAt) is kept with its object, every other tab
            // object is freed, the list is cleared and the kept tab added again (TabIndex 0), and the tab row stays visible only with 2+ tabs.
            self.cancel_local_navigation(index);
            let pane = &self.panes[index];
            if pane.tabs.len() <= 1 || t >= pane.tabs.len() {
                return;
            }
            let path = pane.tabs[t].clone();
            if self.request_tab_navigation(
                index,
                path.clone(),
                super::panes::LocalHistory::CloseOthers(t),
                Some((t, path.clone())),
                None,
                true,
            ) {
                return;
            }
            let pane = &mut self.panes[index];
            pane.tab_history.resize(pane.tabs.len(), Default::default());
            let current = pane.tab;
            pane.tab_history[current] = (
                std::mem::take(&mut pane.back),
                std::mem::take(&mut pane.forward),
            );
            let keep = pane.tabs[t].clone();
            let (back, forward) = std::mem::take(&mut pane.tab_history[t]);
            pane.tabs = vec![keep];
            pane.tab_history = vec![Default::default()];
            pane.back = back;
            pane.forward = forward;
            pane.tab = 0;
            return self.show_tab(index);
        }
        self.dispatch(command, ctx);
    }

    /// Original mipOpenInNewTabClick (0x4453b4): with tabs on (+0xf3) and a local pane (FUN_00481948 == 0), appends a tab ("%s|%s") for the parent of the current folder
    /// (PathRemoveFileSpecW) when the focused item is "..", otherwise current folder\name, and switches to it (SetTabIndex -> FUN_00489d20).
    /// Nothing happens with tabs off or in archive/FTP panes. Fixed: previously it created the tab and then opened the item, so with tabs off it
    /// opened in the current tab, and files were run (the original goes to the file's folder and puts the cursor on it).
    pub(super) fn open_in_new_tab(&mut self, index: usize) {
        if !self.settings.flag("UseTabs", true) {
            return;
        }
        let pane = &self.panes[index];
        if pane.archive.is_some() || pane.remote.is_some() || pane.loading {
            return;
        }
        let Some(entry) = pane.entries.get(pane.cursor) else {
            return;
        };
        let path = if entry.is_parent() {
            pane.path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| pane.path.clone())
        } else {
            entry.path.to_path_buf()
        };
        let (target, focus) = if entry.is_dir {
            (path.clone(), None)
        } else {
            (
                path.parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| pane.path.clone()),
                Some(entry.name.clone()),
            )
        };
        if self.request_tab_navigation(
            index,
            target,
            super::panes::LocalHistory::NewTab,
            None,
            focus,
            false,
        ) {
            return;
        }
        let pane = &mut self.panes[index];
        pane.tab_history.resize(pane.tabs.len(), Default::default());
        pane.tabs.push(path);
        pane.tab_history.push(Default::default());
        let last = pane.tabs.len() - 1;
        self.select_tab(index, last);
    }

    /// Location of a new tab. Original miNewTabClick (0x4420f4) and pmiNewTabClick (0x44229c) create a "c:\\\tc:\\" (0x8ede2a) tab in FTP mode (2) (switching to it disconnects FTP).
    pub(super) fn new_tab_location(&self, index: usize, tab: usize) -> PathBuf {
        let pane = &self.panes[index];
        if pane.remote.is_some()
            || pane
                .tabs
                .get(tab)
                .is_some_and(|p| pane.remote_tabs.contains_key(p))
        {
            return PathBuf::from("c:\\");
        }
        pane.tabs
            .get(tab)
            .cloned()
            .unwrap_or_else(|| pane.path.clone())
    }

    pub(super) fn select_tab(&mut self, index: usize, tab: usize) {
        self.cancel_list_find_for(index);
        let pane = &self.panes[index];
        if tab >= pane.tabs.len() {
            return;
        }
        if pane.tab == tab {
            self.cancel_local_navigation(index);
            self.defer_network_tab_activation(index);
            return;
        }
        self.cancel_large_sort(index);
        self.close_crumb_menu(index);
        let pane = &self.panes[index];
        if pane.active_network_tab() || pane.remote_tabs.contains_key(&pane.tabs[tab]) {
            self.switch_network_tab(index, tab);
            return;
        }
        self.defer_network_tab_activation(index);
        let pane = &self.panes[index];
        let path = pane.tabs[tab].clone();
        if self.request_tab_navigation(
            index,
            path.clone(),
            super::panes::LocalHistory::SelectTab(tab),
            Some((tab, path.clone())),
            None,
            true,
        ) {
            return;
        }
        let pane = &mut self.panes[index];
        pane.tab_history.resize(pane.tabs.len(), Default::default());
        let old = pane.tab.min(pane.tabs.len() - 1);
        pane.tab_history[old] = (
            std::mem::take(&mut pane.back),
            std::mem::take(&mut pane.forward),
        );
        let (back, forward) = std::mem::take(&mut pane.tab_history[tab]);
        pane.back = back;
        pane.forward = forward;
        pane.tab = tab;
        self.show_tab(index);
    }

    /// Opens the chosen tab's location (without adding to history). Original FUN_00489d20 (tab switch): an existing location goes to the folder (for a file, its folder with the cursor
    /// on the file); otherwise an existing parent; if none exists, the tab is removed. Fixed: previously it tried to open missing locations as is and read the same location twice.
    fn show_tab(&mut self, index: usize) {
        self.discard_vault(index);
        if self.panes[index].vault.is_some() {
            return;
        }
        let pane = &mut self.panes[index];
        let Some(path) = pane.tabs.get(pane.tab).cloned() else {
            return;
        };
        pane.archive = None;
        self.active = index;
        let special = super::panes::is_drives(&path)
            || path.to_string_lossy().starts_with("ftp://")
            || path.to_string_lossy().starts_with("ftps://")
            || path.to_string_lossy().starts_with("sftp://");
        let mut target = path.clone();
        if !special {
            while !target.exists() {
                match target.parent() {
                    Some(parent) if parent != target && !parent.as_os_str().is_empty() => {
                        target = parent.to_path_buf()
                    }
                    _ => break,
                }
            }
            if !target.exists() {
                let tab = self.panes[index].tab;
                if self.panes[index].tabs.len() > 1 {
                    let ctx = egui::Context::default();
                    return self.tab_command(index, &format!("closeTab:{tab}"), &ctx);
                }
            } else if target.is_file() {
                self.pending_focus[index] =
                    target.file_name().map(|n| n.to_string_lossy().into_owned());
                target = target.parent().map(Path::to_path_buf).unwrap_or(target);
            }
        }
        if target == self.panes[index].path {
            self.refresh(index);
        } else {
            self.navigate(index, target, false);
        }
    }

    /// C# address bar (ShowAddressBar).
    pub(super) fn address_bar(&mut self, ui: &mut egui::Ui, index: usize, ctx: &egui::Context) {
        if !self.settings.flag("ShowAddressBar", true) {
            return;
        }
        let mode = self
            .settings
            .values
            .get("PathClickMode")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        ui.add_space(5.0);
        let rect =
            egui::Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), 26.0));
        let background = ui.interact(
            rect,
            egui::Id::new(("ndr-address-bar", index)),
            egui::Sense::click(),
        );
        let mut action: Option<AddressAction> = None;
        ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
            if self.panes[index].address_editing {
                let id = egui::Id::new(("ndr-address", index));
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.panes[index].address)
                        .id(id)
                        .font(egui::FontId::proportional(11.0))
                        .desired_width(f32::INFINITY),
                );
                if response.lost_focus() {
                    action = Some(if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        AddressAction::Go
                    } else {
                        AddressAction::EndEdit
                    });
                } else if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    action = Some(AddressAction::EndEdit);
                }
                return;
            }
            egui::Frame::group(ui.style())
                .corner_radius(5.0)
                .inner_margin(egui::Margin::symmetric(2, 1))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button("↻")
                                .on_hover_text(pane_text(
                                    &self.language_pack,
                                    "NDR.UI_PANE_REFRESH_FOLDER",
                                    "Refresh the current folder",
                                    "현재 폴더 새로 고침",
                                ))
                                .clicked()
                            {
                                action = Some(AddressAction::Refresh);
                            }
                            let history = !self.panes[index].back.is_empty()
                                || !self.panes[index].forward.is_empty();
                            let button = ui
                                .add_enabled(history, egui::Button::new("▼").small())
                                .on_hover_text(pane_text(
                                    &self.language_pack,
                                    "RES.FUNC_SHOWPATHHISTORY",
                                    "Path history",
                                    "경로 기록",
                                ));
                            if button.clicked() {
                                action = Some(AddressAction::History(button.rect.left_bottom()));
                            }
                            if ui
                                .small_button("…")
                                .on_hover_text(pane_text(
                                    &self.language_pack,
                                    "NDR.UI_PANE_TYPE_PATH",
                                    "Type a path",
                                    "경로 직접 입력",
                                ))
                                .clicked()
                            {
                                action = Some(AddressAction::BeginEdit);
                            }
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    egui::ScrollArea::horizontal()
                                        .id_salt(("ndr-crumbs", index))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 1.0;
                                                if let Some(chosen) = self.crumbs(ui, index) {
                                                    action = Some(chosen);
                                                }
                                            });
                                        });
                                },
                            );
                        });
                    });
                });
        });
        ui.add_space(4.0);
        // Original pmAddressBar: right-clicking the address bar (including over path segments) shows copy/edit address and the favorites menu.
        let right_click = ui
            .input(|i| {
                i.pointer
                    .secondary_clicked()
                    .then(|| i.pointer.interact_pos())
                    .flatten()
            })
            .filter(|p| rect.contains(*p));
        if let Some(position) = right_click.filter(|_| !self.panes[index].address_editing) {
            return self.show_address_bar_menu(index, position);
        }
        // PathClickMode 1: clicking outside the buttons, 2: clicking anywhere (including segment buttons) shows the favorites menu.
        let favorites = match (mode, &action) {
            (2, Some(AddressAction::Navigate(_))) => true,
            (1 | 2, None) => background.clicked(),
            _ => false,
        };
        if favorites && !self.panes[index].address_editing {
            self.active = index;
            return self.show_favorites_menu();
        }
        let Some(action) = action else { return };
        self.active = index;
        match action {
            AddressAction::Refresh => self.refresh_explicit(index),
            AddressAction::History(position) => self.show_history_menu(index, Some(position)),
            AddressAction::BeginEdit => self.begin_address_edit(index, ctx),
            AddressAction::EndEdit => self.end_address_edit(index),
            AddressAction::Go => {
                let text = self.panes[index].address.clone();
                self.end_address_edit(index);
                self.navigate_address(index, &text);
            }
            AddressAction::Navigate(target) => self.go_crumb(index, target),
        }
    }

    pub(super) fn end_address_edit(&mut self, index: usize) {
        let pane = &mut self.panes[index];
        pane.address_editing = false;
        pane.address = if let Some(vault) = &pane.vault {
            vault.virtual_path().to_string_lossy().into_owned()
        } else if let Some(location) = &pane.archive {
            format!("{}!/{}", location.file.display(), location.prefix)
        } else if let Some(remote) = &pane.remote {
            remote.address()
        } else {
            pane.path.to_string_lossy().into_owned()
        };
    }

    /// C# RenderPathBreadcrumb: "archive name › folder..." for archives, otherwise "root › folder..." (current folder bold). Each local segment has ⌄ (subfolders, the drive list at a drive root).
    fn crumbs(&mut self, ui: &mut egui::Ui, index: usize) -> Option<AddressAction> {
        let mut chosen = None;
        let current = ui.visuals().strong_text_color();
        let normal = ui.visuals().text_color();
        let separator = |ui: &mut egui::Ui| {
            ui.label(RichText::new("›").weak());
        };
        let crumb = |ui: &mut egui::Ui, label: &str, is_current: bool| {
            let text =
                RichText::new(label)
                    .size(11.0)
                    .color(if is_current { current } else { normal });
            ui.add(
                egui::Button::new(if is_current {
                    text.strong()
                        .family(egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into()))
                } else {
                    text
                })
                .frame(false),
            )
            .clicked()
        };
        if self.panes[index].vault.is_some() {
            let segments = self.crumb_segments(index);
            let count = segments.len();
            for (depth, segment) in segments.into_iter().enumerate() {
                if depth > 0 {
                    separator(ui);
                }
                if crumb(ui, &segment.label, depth + 1 == count) {
                    chosen = Some(AddressAction::Navigate(segment.target));
                }
            }
            return chosen;
        }
        if let Some(remote) = self.panes[index].remote.clone() {
            // Original FUN_0048aa30 (FTP mode): "/%s%s" path. The host segment = root.
            let parts: Vec<&str> = remote.path.split('/').filter(|p| !p.is_empty()).collect();
            if crumb(ui, &remote.endpoint(), parts.is_empty()) {
                chosen = Some(AddressAction::Navigate(CrumbTarget::Remote("/".into())));
            }
            let mut path = String::new();
            for (i, part) in parts.iter().enumerate() {
                separator(ui);
                path.push('/');
                path.push_str(part);
                if crumb(ui, part, i + 1 == parts.len()) {
                    chosen = Some(AddressAction::Navigate(CrumbTarget::Remote(path.clone())));
                }
            }
            return chosen;
        }
        if let Some(location) = self.panes[index].archive.clone() {
            let parts: Vec<&str> = location
                .prefix
                .split('/')
                .filter(|p| !p.is_empty())
                .collect();
            let name = location
                .file
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            // Original FUN_0048aa30 (archive mode): TNXPathLabel.SetPath(PathCombine(archive file, inner path)), shown from the folder containing the archive.
            // Clicking that folder segment leaves the archive and goes to that folder.
            let full =
                std::path::absolute(&location.file).unwrap_or_else(|_| location.file.clone());
            let mut folders: Vec<PathBuf> = full
                .parent()
                .map(|p| p.ancestors().map(Path::to_path_buf).collect())
                .unwrap_or_default();
            folders.reverse();
            for (i, folder) in folders.iter().enumerate() {
                let label = if i == 0 {
                    folder.to_string_lossy().into_owned()
                } else {
                    folder
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                };
                if crumb(ui, &label, false) {
                    chosen = Some(AddressAction::Navigate(CrumbTarget::Local(folder.clone())));
                }
                separator(ui);
            }
            if crumb(ui, &name, parts.is_empty()) {
                chosen = Some(AddressAction::Navigate(CrumbTarget::Archive(String::new())));
            }
            let mut prefix = String::new();
            for (i, part) in parts.iter().enumerate() {
                separator(ui);
                prefix += part;
                prefix.push('/');
                if crumb(ui, part, i + 1 == parts.len()) {
                    chosen = Some(AddressAction::Navigate(CrumbTarget::Archive(
                        prefix.clone(),
                    )));
                }
            }
            return chosen;
        }
        // C#: "::drives::" is one "My PC" segment (clicking rereads).
        if super::panes::is_drives(&self.panes[index].path) {
            let label = self.language_pack.text("RES.MYCOMPUTER", "My Computer");
            if crumb(ui, &label, true) {
                chosen = Some(AddressAction::Navigate(CrumbTarget::Local(PathBuf::from(
                    super::remote_window::DRIVES,
                ))));
            }
            return chosen;
        }
        let full = std::path::absolute(&self.panes[index].path)
            .unwrap_or_else(|_| self.panes[index].path.clone());
        let mut components = full.ancestors().map(Path::to_path_buf).collect::<Vec<_>>();
        components.reverse();
        let count = components.len();
        for (i, path) in components.into_iter().enumerate() {
            if i > 0 {
                separator(ui);
            }
            let label = if i == 0 {
                path.to_string_lossy().into_owned()
            } else {
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            };
            if crumb(ui, &label, i + 1 == count) {
                chosen = Some(AddressAction::Navigate(CrumbTarget::Local(path.clone())));
            }
            let drive_root =
                i == 0 && count == 1 && label.len() == 3 && label.as_bytes()[1] == b':';
            let tip = pane_text(
                &self.language_pack,
                "NDR.UI_PANE_SUBFOLDERS",
                "Subfolders",
                "하위 폴더",
            );
            ui.menu_button(RichText::new("▼").size(10.0).weak(), |ui| {
                let Some(children) = self.poll_crumb_children(index, &path, drive_root) else {
                    ui.spinner();
                    return;
                };
                if children.is_empty() {
                    ui.add_enabled(
                        false,
                        egui::Button::new(pane_text(
                            &self.language_pack,
                            "NDR.UI_PANE_NO_SUBFOLDERS",
                            "No subfolders",
                            "하위 폴더 없음",
                        )),
                    );
                }
                let row_height = ui.spacing().interact_size.y;
                egui::ScrollArea::vertical().max_height(400.0).show_rows(
                    ui,
                    row_height,
                    children.len(),
                    |ui, range| {
                        for (child, header) in &children[range] {
                            if ui.button(header).clicked() {
                                chosen = Some(AddressAction::Navigate(CrumbTarget::Local(
                                    child.clone(),
                                )));
                                ui.close();
                            }
                        }
                    },
                );
            })
            .response
            .on_hover_text(tip);
        }
        chosen
    }

    /// C# ShowLocalPathMenu: subfolders (hidden ones only when hidden items show), or the drive list ("name (C:)") at a drive root. Read once while open.
    /// Original FUN_0048c548 by pane kind (FUN_00481948): local = drives or FindFirstFileW subfolders; FTP = the leading ▼ adds nothing and
    /// ">" asks the enumerator for the remote folder's subfolders (FUN_0045c948, body 0x45c94e: hourglass cursor; FTP changes to the folder,
    /// lists with "AList" and keeps entries that are not files, then returns to the pane folder; SFTP SetCurrentDir + ListDir keeps type 2,
    /// then TStringList Sorted); archive = nothing. An empty list shows no menu. Fixed: "." and ".." from servers that list them are dropped.
    pub(super) fn close_crumb_menu(&mut self, index: usize) {
        if self
            .skin_crumb_menu
            .as_ref()
            .is_some_and(|(pane, ..)| *pane == index)
        {
            self.skin_crumb_menu = None;
            self.crumb_cache.cancel_read();
        }
    }
    pub(super) fn poll_crumb_children(
        &mut self,
        index: usize,
        path: &Path,
        drives: bool,
    ) -> Option<Arc<CrumbListing>> {
        let pane = &self.panes[index];
        if let Some(remote) = pane.remote.as_ref() {
            if drives || pane.archive.is_some() {
                self.crumb_cache.cancel_read();
                return Some(Arc::new(CrumbListing::default()));
            }
            let key = (
                CrumbPath::Remote(path.to_string_lossy().into_owned()),
                drives,
                pane.show_hidden,
                Some(index),
            );
            return self.crumb_cache.poll_remote(key, remote, &self.egui_ctx);
        }
        if pane.archive.is_some() {
            self.crumb_cache.cancel_read();
            return Some(Arc::new(CrumbListing::default()));
        }
        let key = (
            CrumbPath::Local(path.to_path_buf()),
            drives,
            pane.show_hidden,
            None,
        );
        self.crumb_cache.poll_local(key, &self.egui_ctx)
    }

    // Tests wait for exactly the same asynchronous path used by the UI.
    #[cfg(test)]
    pub(super) fn crumb_children(
        &mut self,
        index: usize,
        path: &Path,
        drives: bool,
    ) -> Arc<CrumbListing> {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(rows) = self.poll_crumb_children(index, path, drives) {
                return rows;
            }
            assert!(Instant::now() < end, "breadcrumb read timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub(super) fn go_crumb(&mut self, index: usize, target: CrumbTarget) {
        match target {
            CrumbTarget::Local(path) => {
                self.panes[index].archive = None;
                self.navigate(index, path, true);
            }
            CrumbTarget::Archive(prefix) => {
                if let Some(location) = self.panes[index].archive.as_mut() {
                    location.prefix = prefix;
                }
                self.refresh(index);
            }
            CrumbTarget::Remote(path) => {
                if let Some(remote) = self.panes[index].remote.as_mut() {
                    remote.path = path;
                    let address = remote.address();
                    self.panes[index].address = address;
                }
                self.refresh_remote_navigation(index);
            }
            CrumbTarget::Vault {
                file,
                depth,
                folder,
            } => {
                // The captured folder ID must belong to the active session.
                if let Some(vault) = self.panes[index]
                    .vault
                    .as_mut()
                    .filter(|v| v.file == file && v.stack.get(depth).is_some_and(|s| s.0 == folder))
                {
                    vault.stack.truncate(depth + 1);
                    self.refresh_vault(index);
                }
            }
        }
    }

    /// Original address field Enter (FUN_0048cb30): text starting with "http://" opens in the default program (ShellExecute "open"), "ftp://" starts that pane's
    /// FTP quick connect (FUN_0043e9f8 -> TfFTPQuickConnect, host field = text), anything else goes to that folder (FUN_00459968). Case-insensitive.
    /// Fixed: the original treated "https://" as a folder name and could not go there. Now it opens like "http://".
    pub(super) fn original_address_enter(&mut self, index: usize, text: &str) {
        let value = text.trim();
        let lower = value.to_lowercase();
        self.active = index;
        if lower.starts_with("http://") || lower.starts_with("https://") {
            if let Err(error) = (self.shell_runner)(Path::new(value), "", Path::new("")) {
                self.status = error;
            }
            return;
        }
        if lower.starts_with("ftp://")
            || lower.starts_with("ftps://")
            || lower.starts_with("sftp://")
        {
            return self.ftp_quick_connect(value.to_owned());
        }
        self.navigate_address(index, value);
    }

    /// C# NavigateAddressAsync + ResolveLocalNavigationPath: environment variables, "~", relative paths (from the current folder), "archive!/prefix".
    /// A missing folder warns "go to folder".
    pub(super) fn navigate_address(&mut self, index: usize, address: &str) {
        let raw = address.trim().trim_matches('"');
        if self.navigate_vault_address(index, raw) {
            return;
        }
        let value = native::expand_environment(raw);
        let base = match &self.panes[index].archive {
            Some(location) => location
                .file
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default(),
            None => self.panes[index].path.clone(),
        };
        let resolve = |text: &str| -> PathBuf {
            // Original TNXFileSystemEnumerator::SetPath 0x45a10c: a relative path (or "..") is entered from the pane folder with
            // SetCurrentDirectoryW and read back with GetCurrentDirectoryW; std::path::absolute (GetFullPathNameW) gives the same full path.
            let home = PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default());
            let path = if text == "~" {
                home
            } else if let Some(rest) = text.strip_prefix("~\\").or_else(|| text.strip_prefix("~/"))
            {
                home.join(rest)
            } else {
                PathBuf::from(text)
            };
            let joined = if path.is_absolute() {
                path
            } else {
                base.join(path)
            };
            std::path::absolute(&joined).unwrap_or(joined)
        };
        if let Some(at) = value.find("!/") {
            let archive = resolve(value[..at].trim().trim_matches('"'));
            if archive.is_file() && is_archive(&archive) {
                let prefix = value[at + 2..]
                    .replace('\\', "/")
                    .trim_matches('/')
                    .to_owned();
                if self.panes[index].active_network_tab() {
                    let Some(parent) = archive.parent().map(Path::to_path_buf) else {
                        return;
                    };
                    self.open_local_tab(index, parent);
                    if self.panes[index].remote.is_some() {
                        return;
                    }
                }
                let pane = &mut self.panes[index];
                pane.archive = Some(ArchiveLocation {
                    file: archive,
                    prefix: if prefix.is_empty() {
                        prefix
                    } else {
                        format!("{prefix}/")
                    },
                    password: String::new(),
                });
                self.active = index;
                return self.refresh(index);
            }
        }
        let path = resolve(&value);
        if self.panes[index].active_network_tab() {
            self.active = index;
            return self.open_local_tab(index, path);
        }
        if self.committed_local_pane(index) {
            self.active = index;
            self.navigate(index, path, true);
            return;
        }
        let ko = self.language == "ko";
        // C# NavigateLocalAsync: a UNC share requiring credentials shows the Windows connect window; cancel stops, failure reports an error.
        if !path.is_dir() {
            let code = (self.system.network_path_error)(&path);
            if matches!(code, 5 | 65 | 86 | 1326) {
                let connection = (self.system.connect_share)(&path.to_string_lossy());
                if connection == 1223 {
                    return;
                }
                if connection != 0 {
                    let message = native::win32_message(connection);
                    let fallback = if ko {
                        "네트워크 공유 인증에 실패했습니다. Windows 오류 {0}: {1}"
                    } else {
                        "Network share authentication failed. Windows error {0}: {1}"
                    };
                    let text = super::file_commands::operation_format(
                        &self.language_pack,
                        "NDR.UI_PANE_SHARE_AUTH_FAILED",
                        fallback,
                        &[&connection, &message],
                    );
                    let title = pane_text(
                        &self.language_pack,
                        "NDR.UI_PANE_GO_TO_FOLDER",
                        "Go to folder",
                        "폴더 이동",
                    );
                    return self.system_box(
                        &title,
                        &text,
                        ndr::msgbox::MB_OK | ndr::msgbox::MB_ICONEXCLAMATION,
                        |_, _, _| {},
                    );
                }
            }
        }
        if !path.is_dir() {
            let title = pane_text(
                &self.language_pack,
                "NDR.UI_PANE_GO_TO_FOLDER",
                "Go to folder",
                "폴더 이동",
            );
            let fallback = if ko {
                "폴더를 찾을 수 없습니다: {0}"
            } else {
                "The folder was not found: {0}"
            };
            let text = super::file_commands::operation_format(
                &self.language_pack,
                "NDR.UI_PANE_FOLDER_NOT_FOUND",
                fallback,
                &[&path.display()],
            );
            return self.system_box(
                &title,
                &text,
                ndr::msgbox::MB_OK | ndr::msgbox::MB_ICONEXCLAMATION,
                |_, _, _| {},
            );
        }
        self.panes[index].archive = None;
        self.active = index;
        self.navigate(index, path, true);
    }
}

/// C# TabName: folder name (the path when none). "::drives::" uses the original MYCOMPUTER text.
pub(super) fn tab_name(path: &Path, my_computer: &str) -> String {
    if super::panes::is_drives(path) {
        return my_computer.to_owned();
    }
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

pub(super) enum CrumbTarget {
    Local(PathBuf),
    Archive(String),
    Vault {
        file: PathBuf,
        depth: usize,
        folder: i64,
    },
    /// Remote folder of the pane FTP mode.
    Remote(String),
}

enum AddressAction {
    Refresh,
    History(egui::Pos2),
    BeginEdit,
    EndEdit,
    Go,
    Navigate(CrumbTarget),
}

impl App {
    /// C# BuildContextMenu (list right-click menu): menu texts use [formMain] Menu.mip.../mi... keys, enabled and disabled on open by the same conditions as C#.
    pub(super) fn list_context_menu(
        &self,
        ui: &mut egui::Ui,
        index: usize,
    ) -> Option<&'static str> {
        let items = self.list_menu_items(index);
        self.draw_list_menu(ui, items, self.panes[index].remote.is_some())
    }

    /// pmMain items (text, command, enabled). None is a separator (leading, trailing and doubled separators removed).
    pub(super) fn list_menu_items(
        &self,
        index: usize,
    ) -> Vec<Option<(String, &'static str, bool)>> {
        let pane = &self.panes[index];
        if pane.remote.is_some() {
            return self.ftp_list_menu_items(index);
        }
        if pane.archive.is_some() {
            return self.archive_list_menu_items(index);
        }
        let state = self.menu_state_for(index);
        let enabled = |id| state.item(id).1;
        let local = pane.archive.is_none();
        let focused = (!pane.loading)
            .then(|| pane.entries.get(pane.cursor))
            .flatten();
        let focused_file = focused.is_some_and(|e| !e.is_dir && !e.drive);
        let new_tab = local
            && focused.is_some_and(|e| e.is_dir && !e.drive)
            && !super::panes::is_drives(&pane.path);
        let explorer = enabled("explorerMenu");
        // Original text (with &): & is removed when drawing, and a letter typed while the menu is open (menu_letter) picks the item with that access letter.
        let text = |key: &str, fallback: &str| {
            self.language_pack
                .raw(&format!("formMain.Menu.{key}"))
                .unwrap_or_else(|| fallback.to_owned())
        };
        type Item<'a> = Option<(String, &'static str, bool)>;
        // NDR context-menu order: Explorer menu | open in new tab | open with, view, edit | copy, cut, paste |
        // copy to, move to | delete, rename, attributes/time, description | add to archive, auto extract | properties.
        let mut items: Vec<Item> = Vec::new();
        if explorer {
            items.push(Some((
                text("mipExplorerMenu", "탐색기 메뉴"),
                "explorerMenu",
                true,
            )));
            items.push(None);
        }
        // None is a separator in this list, so the new tab item is added only when present.
        if new_tab {
            items.push(Some((
                text("mipOpenInNewTab", "새 탭에서 열기"),
                "openInNewTab",
                enabled("openInNewTab"),
            )));
        }
        items.extend([None]);
        if focused_file {
            items.extend([
                Some((
                    text("mipOpenWith", "다른 프로그램으로 열기…"),
                    "openWith",
                    enabled("openWith"),
                )),
                Some((
                    text("mipView", "파일 보기"),
                    "textView",
                    enabled("textView"),
                )),
                Some((
                    text("mipEdit", "파일 편집"),
                    "textEdit",
                    enabled("textEdit"),
                )),
                None,
            ]);
        }
        items.extend([
            Some((text("mipEditCopy", "복사"), "copy", enabled("copy"))),
            Some((text("mipEditCut", "잘라내기"), "cut", enabled("cut"))),
            Some((text("mipEditPaste", "붙여넣기"), "paste", enabled("paste"))),
            None,
            Some((
                text("mipCopyTo", "복사 위치…"),
                "copyToFolder",
                enabled("copyToFolder"),
            )),
            Some((
                text("mipMoveTo", "이동 위치…"),
                "moveToFolder",
                enabled("moveToFolder"),
            )),
        ]);

        items.extend([
            None,
            Some((
                text("mipDelete", "삭제"),
                "deleteRecycle",
                enabled("deleteRecycle"),
            )),
            Some((text("mipRename", "이름 변경…"), "rename", enabled("rename"))),
            Some((
                text("mipChangeAttr", "속성/시간 변경…"),
                "attributes",
                enabled("attributes"),
            )),
            Some((
                text("mipDescription", "설명 추가/편집…"),
                "description",
                enabled("description"),
            )),
            None,
            Some((
                text("mipAddToArchive", "압축 파일에 추가…"),
                "archiveAdd",
                enabled("archiveAdd"),
            )),
            Some((
                text("mipCompressEach", "Compress by each file/folder name"),
                "compressEach",
                enabled("compressEach"),
            )),
            Some((
                text("mipArcExtractAuto", "Smart extract"),
                "extractAuto",
                enabled("extractAuto"),
            )),
            Some((
                text("mipExtractEach", "Extract to each archive name"),
                "extractEach",
                enabled("extractEach"),
            )),
            None,
            Some((
                text("mipProperties", "속성"),
                "properties",
                enabled("properties"),
            )),
        ]);

        // Like VCL menus (AutoLineReduction = maAutomatic), leading, trailing and doubled separators are not drawn.
        let mut reduced: Vec<Item> = Vec::new();
        for item in items {
            if item.is_none() && reduced.last().is_none_or(Option::is_none) {
                continue;
            }
            reduced.push(item);
        }
        while reduced.last().is_some_and(Option::is_none) {
            reduced.pop();
        }
        reduced
    }

    fn archive_list_menu_items(&self, index: usize) -> Vec<Option<(String, &'static str, bool)>> {
        let state = self.menu_state_for(index);
        let item = |key: &str, fallback: &str, id: &'static str| {
            Some((
                self.language_pack
                    .raw(&format!("formMain.Menu.{key}"))
                    .unwrap_or_else(|| fallback.to_owned()),
                id,
                state.item(id).1,
            ))
        };
        vec![
            item("miOpen", "Open", "open"),
            item("mipOpenWith", "Open with...", "openWith"),
            item("mipView", "View file", "textView"),
            item("mipEdit", "Edit file", "textEdit"),
            None,
            item("mipEditCopy", "Copy", "copy"),
            item("mipEditCut", "Cut", "cut"),
            item("mipEditPaste", "Paste", "paste"),
            None,
            item("mipCopyTo", "Copy to...", "copyToFolder"),
            item("mipMoveTo", "Move to...", "moveToFolder"),
            None,
            item("miNewFolder", "New folder", "newFolder"),
            item("miCreateEmptyFile", "Create a blank file...", "newEmpty"),
            item("mipRename", "Rename", "rename"),
            item("mipDelete", "Delete", "deleteRecycle"),
            None,
            item("miCopyFileName", "Copy file name", "copyName"),
            item("miCopyFullPath", "Copy full path", "copyFullPath"),
            None,
            item("mipAddToArchive", "Add to archive...", "archiveAdd"),
            item(
                "mipCompressEach",
                "Compress by each file/folder name",
                "compressEach",
            ),
            item("mipArcExtractAuto", "Smart extract", "extractAuto"),
            item(
                "mipExtractEach",
                "Extract to each archive name",
                "extractEach",
            ),
            Some((
                self.language_pack
                    .text("NDR.OP_ARCHIVE_ARCHIVE_PROPERTIES", "Archive properties"),
                "archiveProperties",
                state.item("archiveProperties").1,
            )),
            item("miRefresh", "Refresh", "refresh"),
        ]
    }

    /// Remote paths are not Windows files. Only expose commands which
    /// have a real remote implementation, even when Explorer-menu mode
    /// is enabled for local panels.
    fn ftp_list_menu_items(&self, index: usize) -> Vec<Option<(String, &'static str, bool)>> {
        let state = self.menu_state_for(index);
        let enabled = |id| state.item(id).1;
        let text = |key: &str, fallback: &str| self.language_pack.text(key, fallback);
        vec![
            Some((
                text("formMain.Menu.miOpen", "Open"),
                "open",
                enabled("open"),
            )),
            Some((
                text("formMain.Menu.miFTPGet", "Download selected items"),
                "ftpDownload",
                enabled("ftpDownload"),
            )),
            Some((
                text(
                    if index == 0 {
                        "RES.FUNC_COPYTORIGHT"
                    } else {
                        "RES.FUNC_COPYTOLEFT"
                    },
                    "Copy to the other pane",
                ),
                "copyToOther",
                enabled("copyToOther"),
            )),
            None,
            Some((
                text("formMain.Menu.miFTPPut", "Upload selected items"),
                "ftpUpload",
                enabled("ftpUpload"),
            )),
            Some((
                text("NDR.NET_SELECT_FILES_TO_UPLOAD", "Select files to upload"),
                "ftpUploadFiles",
                enabled("ftpUploadFiles"),
            )),
            Some((
                text(
                    "NDR.NET_SELECT_A_FOLDER_TO_UPLOAD",
                    "Select a folder to upload",
                ),
                "ftpUploadFolder",
                enabled("ftpUploadFolder"),
            )),
            Some((
                text("formMain.Menu.mipEditPaste", "Paste"),
                "paste",
                enabled("paste"),
            )),
            None,
            Some((
                text("formMain.Menu.miNewFolder", "New folder"),
                "newFolder",
                enabled("newFolder"),
            )),
            Some((
                text("formMain.Menu.mipRename", "Rename"),
                "rename",
                enabled("rename"),
            )),
            Some((
                text("formMain.Menu.mipDelete", "Delete"),
                "deletePermanent",
                enabled("deletePermanent"),
            )),
            Some((
                text("NDR.NET_REMOTE_PERMISSIONS", "Remote permissions"),
                "attributes",
                enabled("attributes"),
            )),
            None,
            Some((
                text("formMain.Menu.miCopyFileName", "Copy file name"),
                "copyName",
                enabled("copyName"),
            )),
            Some((
                text("formMain.Menu.miCopyFullPath", "Copy full path"),
                "copyFullPath",
                enabled("copyFullPath"),
            )),
            Some((
                text("formMain.Menu.miCopyPath", "Copy folder path"),
                "copyPathOnly",
                enabled("copyPathOnly"),
            )),
            Some((
                text("formMain.Menu.mipProperties", "Properties"),
                "properties",
                enabled("properties"),
            )),
            None,
            Some((
                text("NDR.NET_REFRESH_REMOTE_FOLDER", "Refresh remote folder"),
                "refresh",
                enabled("refresh"),
            )),
            Some((
                text("formMain.Menu.miFTPDisconnect", "Disconnect"),
                "ftpDisconnect",
                enabled("ftpDisconnect"),
            )),
        ]
    }

    /// Context-only actions must not borrow an unrelated keyboard binding.
    /// For a remote panel both Delete commands use the remote delete route.
    pub(super) fn list_menu_shortcut(
        command: &str,
        remote: bool,
        shortcuts: &compat::ShortcutMap,
    ) -> String {
        if command == "deletePermanent" && remote {
            return shortcuts.effective_menu_text("miDelete");
        }
        Self::menu_shortcut_text(command, shortcuts)
    }
    fn draw_list_menu(
        &self,
        ui: &mut egui::Ui,
        items: Vec<Option<(String, &'static str, bool)>>,
        remote: bool,
    ) -> Option<&'static str> {
        let shortcuts = self.shortcut_map();
        let mut chosen = None;
        let mut gap = super::skin_pane::MenuGap::new(ui, "list");
        let mut commands = Vec::new();
        for item in items {
            match item {
                None => {
                    ui.separator();
                }
                Some((label, command, enabled)) => {
                    let (label, access) = super::favorites_dialog::access_key(&label);
                    let response = ui.add_enabled(
                        enabled,
                        egui::Button::new(label)
                            .shortcut_text(Self::list_menu_shortcut(command, remote, &shortcuts)),
                    );
                    let key = egui::Id::new(command);
                    gap.row(&response, key, enabled);
                    if enabled {
                        commands.push((key, command));
                    }
                    let letter_hit = enabled
                        && chosen.is_none()
                        && self.note_menu_target(access.map(|c| c.to_ascii_lowercase()), &response);
                    if enabled && (response.clicked() || letter_hit) {
                        chosen = Some(command);
                    }
                }
            }
        }
        if let Some(id) = gap.finish(ui, true, chosen.is_some()) {
            chosen = commands
                .into_iter()
                .find(|(key, _)| *key == id)
                .map(|(_, command)| command);
        }
        if chosen.is_some() {
            ui.close();
        }
        chosen
    }

    /// Revalidate visible cached totals without clearing their display.
    /// A clean recursive watch needs no filesystem enumeration, even after
    /// the fallback TTL has elapsed. Manual totals are unaffected.
    /// Painting and admission are separate: a full first-column queue
    /// must not prevent another visible column from replaying its sizes.
    fn observe_visible_folder_size(&mut self, index: usize, row: usize) -> bool {
        if !self.settings.flag(
            if index == 0 {
                "LeftAutoFolderSize"
            } else {
                "RightAutoFolderSize"
            },
            false,
        ) {
            return false;
        }
        let pane = &mut self.panes[index];
        if pane.vault.is_some() || pane.remote.is_some() || pane.archive.is_some() {
            return false;
        }
        let Some(entry) = pane
            .entries
            .get(row)
            .filter(|e| e.is_dir && !e.drive && !e.is_parent() && e.attributes & 0x410 == 0x10)
        else {
            return false;
        };
        // Encrypted containers have a virtual directory attribute in the
        // display Entry. The ordinary folder path must not scan them.
        if entry
            .path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("ndr"))
            && entry
                .path
                .file_name()
                .is_some_and(|n| n.to_string_lossy() != entry.name)
        {
            return false;
        }
        let owned_path = entry.path.to_path_buf();
        let path = &owned_path;
        pane.folder_auto_visible.insert(path.clone());
        if pane.loading || pane.error.is_some() {
            return false;
        }
        let local = *pane
            .folder_auto_volume
            .get_or_insert_with(|| cfg!(test) && native::folder_size_local_volume(&pane.path));
        if !local {
            return false;
        }
        if path.parent() != Some(pane.path.as_path())
            && native::disk_capacity_root(path) != native::disk_capacity_root(&pane.path)
        {
            return false;
        }
        // Always restore a known display before checking cooldown, busy
        // state or pending tokens. This is also the very first paint after
        // navigation. No filesystem access or recursive scan is required.
        if self.folder_mutation_dirty.contains(path) {
            // A known obsolete total must not be displayed as current.
            // Ordinary notification-only checks keep the last value.
        } else if let Some(observation) = self.folder_size_cache.get_mut(path) {
            observation.last_used = Instant::now();
            let bytes = observation.bytes;
            let no_value = !pane.folder_sizes.get(path).is_some_and(Option::is_some);
            let newer = pane.folder_bytes.get(path) != Some(&bytes) && observation.current();
            if no_value || newer {
                let text = ndr::parity::size_to_str(
                    bytes,
                    &self.settings.text("SizeUnit", "Auto"),
                    self.settings.flag("UseThousandsSeparator", true),
                );
                pane.folder_auto_paths.insert(path.clone());
                pane.folder_hint_bytes.remove(path);
                pane.folder_bytes.insert(path.clone(), bytes);
                pane.folder_sizes.insert(path.clone(), Some(text));
            }
        } else if !self.folder_hint_disabled
            && !pane.folder_sizes.get(path).is_some_and(Option::is_some)
        {
            if let Some((bytes, at)) = self.folder_size_hints.get_mut(path) {
                *at = Instant::now();
                pane.folder_auto_paths.insert(path.clone());
                pane.folder_hint_bytes.insert(path.clone(), *bytes);
                pane.folder_sizes.insert(
                    path.clone(),
                    Some(ndr::parity::size_to_str(
                        *bytes,
                        &self.settings.text("SizeUnit", "Auto"),
                        self.settings.flag("UseThousandsSeparator", true),
                    )),
                );
            }
        }
        !pane.folder_auto_pending.contains_key(path)
            && !pane.folder_manual_pending.contains_key(path)
            && !pane
                .folder_auto_times
                .get(path)
                .is_some_and(|time| *time > Instant::now())
    }
    /// rank is visual row-major order even when rendering fills columns
    /// top-to-bottom. A separate admission pass sees both complete panes.
    pub(super) fn note_visible_folder_size(&mut self, index: usize, row: usize, rank: usize) {
        if self.observe_visible_folder_size(index, row) {
            let pane = &mut self.panes[index];
            pane.folder_auto_candidates
                .push((pane.generation, rank, row));
        }
    }
    #[cfg(test)]
    pub(super) fn queue_folder_size(&mut self, index: usize, row: usize) {
        self.sync_folder_size_activity();
        if self.observe_visible_folder_size(index, row) {
            self.enqueue_folder_size_job(index, row, true);
        }
    }
    pub(super) fn insert_folder_hint(
        hints: &mut HashMap<PathBuf, (u64, Instant)>,
        path: PathBuf,
        bytes: u64,
    ) {
        if hints.len() >= 2048 && !hints.contains_key(&path) {
            if let Some(old) = hints
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(p, _)| p.clone())
            {
                hints.remove(&old);
            }
        }
        hints.insert(path, (bytes, Instant::now()));
    }
    pub(super) fn remember_folder_hint(&mut self, path: PathBuf, bytes: u64) {
        Self::insert_folder_hint(&mut self.folder_size_hints, path, bytes);
    }
    /// A prior-session cache hint is much cheaper than a recursive scan.
    /// Warm every visible column independently of the 25-scan admission
    /// cap. At most one short-lived batch is active; no idle worker or
    /// additional persistent database. An absent hint is retried no more
    /// than once per 30 seconds.
    fn warm_visible_folder_hints(&mut self) {
        if cfg!(test) || self.folder_hint_pending || self.folder_hint_disabled {
            return;
        }
        let now = Instant::now();
        let mut paths = Vec::new();
        let mut seen = HashSet::new();
        for pane in &self.panes {
            if pane.loading
                || pane.error.is_some()
                || pane.folder_auto_volume != Some(true)
                || pane.vault.is_some()
                || pane.remote.is_some()
                || pane.archive.is_some()
            {
                continue;
            }
            for path in &pane.folder_auto_visible {
                if paths.len() >= 256 {
                    break;
                }
                if pane.folder_sizes.get(path).is_some_and(Option::is_some)
                    || self.folder_size_cache.contains_key(path)
                    || self.folder_size_hints.contains_key(path)
                    || self.folder_mutation_dirty.contains(path)
                    || self.folder_hint_checked.get(path).is_some_and(|at| {
                        now.saturating_duration_since(*at) < Duration::from_secs(30)
                    })
                    || !seen.insert(path)
                {
                    continue;
                }
                paths.push(path.clone());
            }
        }
        if paths.is_empty() {
            return;
        }
        // Prune expired attempts only before starting a new disk batch,
        // instead of scanning up to 2048 keys on every frame.
        self.folder_hint_checked
            .retain(|_, at| now.saturating_duration_since(*at) < Duration::from_secs(30));
        if self.folder_hint_checked.len() + paths.len() > 2048 {
            let count = self.folder_hint_checked.len() + paths.len() - 2048;
            let mut oldest: Vec<_> = self
                .folder_hint_checked
                .iter()
                .map(|(p, t)| (p, *t))
                .collect();
            if count < oldest.len() {
                oldest.select_nth_unstable_by_key(count, |(_, t)| *t);
            }
            // Clone only the bounded set of keys that must be removed.
            let retired: Vec<_> = oldest
                .into_iter()
                .take(count)
                .map(|(p, _)| p.clone())
                .collect();
            for p in retired {
                self.folder_hint_checked.remove(&p);
            }
        }
        for path in &paths {
            self.folder_hint_checked.insert(path.clone(), now);
        }
        let profile = self.profile.clone();
        let tx = self.async_tx.clone();
        let stop = self.folder_size_shutdown.clone();
        let epoch = self.folder_hint_epoch;
        let stats = self.folder_worker_stats.clone();
        let repaint = self.egui_ctx.clone();
        let spawned = thread::Builder::new()
            .name("ndr-folder-hint-batch".into())
            .spawn(move || {
                unsafe {
                    use windows_sys::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
                    };
                    SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
                }
                let hints = {
                    let mut store = stats.disk.lock().unwrap_or_else(|e| e.into_inner());
                    let disk = store
                        .get_or_insert_with(|| ndr::folder_cache::DiskStore::open(&profile, true));
                    paths
                        .into_iter()
                        .filter_map(|p| disk.candidate_hint(&p).map(|hint| (p, hint)))
                        .collect::<Vec<_>>()
                };
                let mut values = Vec::new();
                for (path, hint) in hints {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Some(bytes) = hint.validated(&path) {
                        values.push((path, bytes));
                    }
                }
                // Retire the pending token promptly even if no hints matched.
                // Idle panes no longer need to wait for the safety heartbeat.
                if tx
                    .send(AsyncResult::FolderHintBatch { epoch, values })
                    .is_ok()
                {
                    repaint.request_repaint();
                }
            });
        self.folder_hint_pending = spawned.is_ok();
    }
    pub(super) fn admit_visible_folder_sizes(&mut self) {
        // A never-measured row wins over recurring checks. Equal urgency
        // is interleaved across columns and panes rather than favoring
        // whichever column/pane is drawn first.
        let mut candidates = Vec::new();
        for index in 0..2 {
            let pane = &mut self.panes[index];
            for (generation, rank, row) in pane.folder_auto_candidates.drain(..) {
                if generation != pane.generation {
                    continue;
                }
                if let Some(e) = pane.entries.get(row) {
                    let measured = pane
                        .folder_sizes
                        .get(e.path.as_path().as_ref())
                        .is_some_and(Option::is_some);
                    candidates.push((
                        !self
                            .folder_mutation_dirty
                            .contains(e.path.as_path().as_ref()),
                        measured,
                        rank,
                        (index + 2 - self.folder_schedule_turn) % 2,
                        index,
                        row,
                    ));
                }
            }
        }
        candidates.sort_unstable();
        self.folder_schedule_turn ^= 1;
        // enqueue handles the 48 queued/25 per-pane cap, a clean cached
        // observation, foreground activity and duplicate tokens. In the
        // next frame unmeasured rows still rank ahead of measured rows.
        for (_, _, _, _, index, row) in candidates {
            self.enqueue_folder_size_job(index, row, true);
        }
    }

    /// Keep only pending scans for rows painted during this frame. The worker
    /// checks each job's token between directory entries, so even an ongoing
    /// large off-screen scan yields to the newly visible rows.
    pub(super) fn finish_visible_folder_size_frame(&mut self, ctx: &egui::Context) {
        let mut cancelled = false;
        for pane in &mut self.panes {
            pane.folder_auto_pending.retain(|path, token| {
                if pane.loading || pane.folder_auto_visible.contains(path) {
                    return true;
                }
                token.store(true, Ordering::Relaxed);
                if !pane.folder_sizes.get(path).is_some_and(Option::is_some) {
                    pane.folder_auto_paths.remove(path);
                    pane.folder_sizes.remove(path);
                    pane.folder_auto_times.remove(path);
                    pane.folder_auto_backoff.remove(path);
                }
                cancelled = true;
                false
            });
            // At this point the *entire* visible set is known. Evicting
            // inside a row's paint can drop the next visible row before
            // it is added to that set (and recreate marker/size flicker).
            const MAX_PANE_TOTALS: usize = 512;
            let excess = pane.folder_auto_paths.len().saturating_sub(MAX_PANE_TOTALS);
            if excess > 0 {
                let mut evictable: Vec<_> = pane
                    .folder_auto_paths
                    .iter()
                    .filter(|p| {
                        !pane.folder_auto_pending.contains_key(*p)
                            && !pane.folder_manual_pending.contains_key(*p)
                            && !pane.folder_auto_visible.contains(*p)
                    })
                    .collect();
                if excess < evictable.len() {
                    evictable
                        .select_nth_unstable_by_key(excess, |p| pane.folder_auto_times.get(*p));
                }
                let evict: Vec<_> = evictable.into_iter().take(excess).cloned().collect();
                for path in evict {
                    pane.folder_auto_times.remove(&path);
                    pane.folder_auto_backoff.remove(&path);
                    pane.folder_auto_paths.remove(&path);
                    pane.folder_sizes.remove(&path);
                    pane.folder_bytes.remove(&path);
                    pane.folder_hint_bytes.remove(&path);
                }
            }
        }
        if cancelled {
            self.folder_size_queue
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|j| !j.cancel.load(Ordering::Relaxed));
        }
        self.warm_visible_folder_hints();
        self.admit_visible_folder_sizes();
        // One deadline per frame, not one repaint request per visible row.
        // Align stable observations onto shared ticks to prevent dozens of
        // slightly offset timers from keeping a large folder list animated.
        let now = Instant::now();
        let next = self
            .panes
            .iter()
            .flat_map(|pane| {
                pane.folder_auto_visible
                    .iter()
                    .filter(|path| {
                        !pane.folder_auto_pending.contains_key(*path)
                            && !pane.folder_manual_pending.contains_key(*path)
                    })
                    .filter_map(|path| pane.folder_auto_times.get(path).copied())
            })
            .filter(|due| *due > now)
            .min();
        if let Some(due) = next {
            ctx.request_repaint_after(
                due.saturating_duration_since(now)
                    .max(Duration::from_millis(25)),
            );
        }
        if cancelled {
            ctx.request_repaint();
        }
    }

    pub(super) fn record_folder_size_time(&mut self, index: usize, path: &Path, time: Instant) {
        let pane = &mut self.panes[index];
        pane.folder_auto_backoff.remove(path);
        pane.folder_auto_times.insert(path.to_path_buf(), time);
    }

    /// Coalesce the periodic checks of all visible rows. A notification may
    /// be observed slightly before or after the nominal interval, but
    /// directory identity audits still run on the low-priority worker.
    pub(super) fn folder_check_deadline(&self, interval: Duration) -> Instant {
        coalesced_folder_deadline(self.started, Instant::now(), interval)
    }

    pub(super) fn clear_automatic_folder_sizes(&mut self, index: usize) {
        self.folder_refresh_requested.clear();
        let pane = &mut self.panes[index];
        pane.cancel_automatic_folder_jobs();
        for path in pane.folder_auto_paths.drain() {
            pane.folder_sizes.remove(&path);
            pane.folder_bytes.remove(&path);
            pane.folder_hint_bytes.remove(&path);
        }
        // Toggling the presentation option does not change the volume.
        // Preserve the worker-provided classification until navigation.
        if pane.vault.is_some() {
            pane.folder_auto_volume = None;
        }
        if self.folder_size_workers {
            let (queue, _, _) = &*self.folder_size_queue;
            queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|j| !j.cancel.load(Ordering::Relaxed));
        }
    }

    pub(super) fn sync_folder_size_activity(&mut self) {
        let busy = self.job.as_ref().is_some_and(|j| !j.finished)
            || self.background_jobs.iter().any(|j| !j.finished)
            || self.external_copy_scope.is_some()
            || self.vault_transfer.is_some()
            || self.disk_copy_active()
            || self.panes.iter().any(|p| {
                p.remote
                    .as_ref()
                    .is_some_and(|r| r.busy.load(Ordering::Relaxed))
            })
            || self.original_dialogs.iter().any(|d| {
                matches!(
                    &d.kind,
                    super::original_dialogs::DialogKind::RemoteTransfer(_)
                )
            });
        if busy && !self.folder_auto_busy {
            self.folder_size_recent_reset
                .fetch_add(1, Ordering::Relaxed);
            // A scan interrupted by a write could otherwise combine sizes
            // measured before and after the write. Restart it when idle.
            for pane in &mut self.panes {
                pane.cancel_automatic_folder_jobs();
            }
            self.folder_size_queue
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|job| !job.cancel.load(Ordering::Relaxed));
            for observation in self.folder_size_cache.values_mut() {
                if observation.watch.is_none() {
                    observation.invalidate_verification();
                }
            }
        }
        if !busy && self.folder_auto_busy {
            self.folder_size_recent_reset
                .fetch_add(1, Ordering::Relaxed);
            // Notification-free volumes might have changed after the last
            // verification. Revalidate as soon as foreground I/O ends.
            for pane in &mut self.panes {
                pane.folder_auto_times.clear();
                pane.folder_auto_backoff.clear();
            }
            for observation in self.folder_size_cache.values_mut() {
                if observation.watch.is_none() {
                    observation.invalidate_verification();
                }
            }
            self.egui_ctx.request_repaint();
        }
        self.folder_auto_busy = busy;
    }

    /// Known mutations invalidate affected paths, including incomplete and
    /// cancelled operations. If a notification is unavailable or missing,
    /// force a full audit rather than treating a silent handle as proof.
    pub(super) fn invalidate_folder_mutations(&mut self, scope: &FolderMutationScope) {
        if scope.all {
            ndr::folder_index::shared().clear();
        } else {
            for path in &scope.roots {
                ndr::folder_index::shared().invalidate(path);
            }
        }
        self.folder_size_recent_reset
            .fetch_add(1, Ordering::Relaxed);
        self.folder_size_cache.retain(|path, _observation| {
            if scope.affects(path) {
                self.folder_mutation_dirty.insert(path.clone());
                // A known obsolete total must not reappear when its
                // dirty-history entry is evicted or another alias scans.
                false
            } else {
                true
            }
        });
        self.folder_hint_epoch = self.folder_hint_epoch.wrapping_add(1);
        self.folder_size_hints.retain(|path, _| {
            if scope.affects(path) {
                self.folder_mutation_dirty.insert(path.clone());
                false
            } else {
                true
            }
        });
        for root in &scope.roots {
            // Suppress persisted hints for ancestors revisited later.
            self.folder_mutation_dirty.extend(
                root.ancestors()
                    .filter(|p| p.parent().is_some())
                    .take(257)
                    .map(Path::to_path_buf),
            );
        }
        for pane in &mut self.panes {
            pane.folder_auto_times
                .retain(|path, _| !scope.affects(path));
            pane.folder_auto_backoff
                .retain(|path| pane.folder_auto_times.contains_key(path));
            for pending in [
                &mut pane.folder_auto_pending,
                &mut pane.folder_manual_pending,
            ] {
                pending.retain(|path, token| {
                    if scope.affects(path) {
                        self.folder_mutation_dirty.insert(path.clone());
                        token.store(true, Ordering::Relaxed);
                        false
                    } else {
                        true
                    }
                });
            }
            pane.folder_sizes.retain(|path, _| {
                if scope.affects(path) {
                    self.folder_mutation_dirty.insert(path.clone());
                    false
                } else {
                    true
                }
            });
            pane.folder_bytes.retain(|path, _| !scope.affects(path));
            pane.folder_hint_bytes
                .retain(|path, _| !scope.affects(path));
        }
        // A mutation may have been issued through an extended-length
        // path while the user's next tab uses ordinary DOS spelling.
        // Mark both spellings, but clear each only after its own scan.
        // Do not fold filename case: NTFS can contain case-sensitive
        // folders, and persisted size hints use exact UTF-16 names.
        let aliases: Vec<_> = self
            .folder_mutation_dirty
            .iter()
            .filter(|path| scope.affects(path))
            .filter_map(|path| alternate_disk_spelling(path))
            .collect();
        self.folder_mutation_dirty.extend(aliases);
        const MAX_DIRTY: usize = 8192;
        if scope.all || self.folder_mutation_dirty.len() > MAX_DIRTY {
            // A broad mutation or an evicted dirty path can invalidate
            // a disk snapshot for a directory not currently displayed.
            // Fall back to real scans for the rest of this session.
            self.folder_hint_disabled = true;
            self.folder_size_hints.clear();
            for pane in &mut self.panes {
                for (path, _) in pane.folder_hint_bytes.drain() {
                    if !pane.folder_bytes.contains_key(&path) {
                        pane.folder_sizes.remove(&path);
                    }
                }
            }
        }
        if self.folder_mutation_dirty.len() > MAX_DIRTY {
            let excess = self.folder_mutation_dirty.len() - MAX_DIRTY;
            let retired: Vec<_> = self
                .folder_mutation_dirty
                .iter()
                .filter(|path| {
                    !self.folder_size_cache.contains_key(*path)
                        && !self.panes.iter().any(|p| {
                            p.folder_auto_paths.contains(*path)
                                || p.folder_auto_visible.contains(*path)
                        })
                })
                .take(excess)
                .cloned()
                .collect();
            for path in retired {
                self.folder_mutation_dirty.remove(&path);
            }
        }
        let (queue, signal, _) = &*self.folder_size_queue;
        queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|job| !job.cancel.load(Ordering::Relaxed));
        signal.notify_all();
        self.egui_ctx.request_repaint();
    }

    /// A fixed budget bounds path memory and notification handles. Keep
    /// completed totals when retiring watches, and never evict a live scan.
    pub(super) fn prune_folder_observations(&mut self) {
        const MAX_WATCHES: usize = 128;
        const WATCH_IDLE: Duration = Duration::from_secs(180);
        let mut active = 0usize;
        for observation in self.folder_size_cache.values_mut() {
            if observation.watch.is_some() {
                if observation.last_used.elapsed() >= WATCH_IDLE {
                    observation.watch = None;
                    observation.invalidate_verification();
                } else {
                    active += 1;
                }
            }
        }
        if active > MAX_WATCHES {
            let visible = &self.panes;
            let mut oldest: Vec<_> = self
                .folder_size_cache
                .iter_mut()
                .filter(|(_, o)| o.watch.is_some())
                .map(|(path, o)| {
                    (
                        visible.iter().any(|p| p.folder_auto_visible.contains(path)),
                        o,
                    )
                })
                .collect();
            let count = (active - MAX_WATCHES + 15).min(oldest.len());
            if count < oldest.len() {
                oldest.select_nth_unstable_by_key(count, |(visible, o)| (*visible, o.last_used));
            }
            // Evict old/off-screen watches first; retain their byte totals.
            for (_, o) in oldest.into_iter().take(count) {
                o.watch = None;
                o.invalidate_verification();
            }
        }
    }

    pub(super) fn cache_folder_size(
        &mut self,
        path: PathBuf,
        bytes: u64,
        watch: Option<Arc<native::FolderSizeWatch>>,
        audit_at: Instant,
        media: native::FolderSizeMedia,
    ) {
        // Display totals are small; notification handles are limited
        // separately to 128. Retain more last-known values for scrolling
        // and switching tabs without reintroducing a large I/O cache.
        const MAX_CACHED: usize = 2048;
        if self.folder_size_cache.len() >= MAX_CACHED && !self.folder_size_cache.contains_key(&path)
        {
            let visible = &self.panes;
            // Retire a small batch of old, offscreen totals at the cap.
            // Never evict an additional visible row merely to make room.
            let mut candidates: Vec<_> = self
                .folder_size_cache
                .iter()
                .filter(|(p, _)| {
                    !visible
                        .iter()
                        .any(|pane| pane.folder_auto_visible.contains(*p))
                })
                .map(|(p, o)| (p, o.last_used))
                .collect();
            let count = candidates.len().min(64);
            if count < candidates.len() {
                candidates.select_nth_unstable_by_key(count, |(_, at)| *at);
            }
            let mut retired: Vec<_> = candidates
                .into_iter()
                .take(count)
                .map(|(p, _)| p.clone())
                .collect();
            if retired.is_empty() {
                retired.extend(
                    self.folder_size_cache
                        .iter()
                        .min_by_key(|(_, o)| o.last_used)
                        .map(|(p, _)| p.clone()),
                );
            }
            for old in retired {
                self.folder_size_cache.remove(&old);
            }
        }
        let now = Instant::now();
        let new_watch = watch.as_ref().is_some_and(|w| {
            self.folder_size_cache
                .get(&path)
                .and_then(|o| o.watch.as_ref())
                .is_none_or(|old| !Arc::ptr_eq(old, w))
        });
        self.folder_size_cache.insert(
            path,
            FolderSizeObservation {
                bytes,
                observed_at: now,
                last_used: now,
                watch,
                audit_at,
                media,
            },
        );
        if new_watch && self.folder_size_cache.len() > 128 {
            self.prune_folder_observations();
        }
    }

    /// Counts a folder row's size separately (shared by the automatic display and the original miCalculateSelectedFolderSizeClick).
    pub(super) fn enqueue_folder_size(&mut self, index: usize, row: usize) {
        // Manual work must not wait for a huge automatic scan. Preserve
        // completed totals and all other manual requests.
        for pane in &mut self.panes {
            for (path, token) in pane.folder_auto_pending.drain() {
                token.store(true, Ordering::Relaxed);
                pane.folder_auto_visible.remove(&path);
                if !pane.folder_sizes.get(&path).is_some_and(Option::is_some) {
                    pane.folder_auto_paths.remove(&path);
                    pane.folder_sizes.remove(&path);
                    pane.folder_auto_times.remove(&path);
                    pane.folder_auto_backoff.remove(&path);
                }
            }
        }
        let (queue, _, _) = &*self.folder_size_queue;
        queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|job| !job.cancel.load(Ordering::Relaxed));
        self.enqueue_folder_size_job(index, row, false);
    }

    fn enqueue_folder_size_job(&mut self, index: usize, row: usize, automatic: bool) {
        let can_use_filesystem = self.vault_has_filesystem(index);
        let epoch = self.started;
        let pane = &mut self.panes[index];
        if !can_use_filesystem
            || pane.loading
            || pane.error.is_some()
            || pane.archive.is_some()
            || pane.remote.is_some()
        {
            return;
        }
        let Some(entry) = pane
            .entries
            .get(row)
            .filter(|e| e.is_dir && !e.drive && !e.is_parent())
        else {
            return;
        };
        if pane
            .folder_manual_pending
            .contains_key(entry.path.as_path().as_ref())
            || automatic
                && pane
                    .folder_auto_pending
                    .contains_key(entry.path.as_path().as_ref())
        {
            return;
        }
        if entry
            .path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ndr"))
            && entry.attributes & 0x10 == 0
        {
            return; // The encrypted container is already a file on disk.
        }
        let mut prior = None;
        let urgent = self
            .folder_refresh_requested
            .contains(entry.path.as_path().as_ref())
            || self
                .folder_mutation_dirty
                .contains(entry.path.as_path().as_ref())
            || (self.folder_hint_disabled
                && !self
                    .folder_size_cache
                    .contains_key(entry.path.as_path().as_ref()));
        if automatic {
            // No automatic enumeration of encrypted virtual folders,
            // reparse points, UNC shares, or mapped network drives.
            if pane.vault.is_some() || entry.attributes & 0x400 != 0 {
                return;
            }
            let local = *pane
                .folder_auto_volume
                .get_or_insert_with(|| cfg!(test) && native::folder_size_local_volume(&pane.path));
            if !local {
                return;
            }
            if !urgent
                && let Some(observation) = self
                    .folder_size_cache
                    .get_mut(entry.path.as_path().as_ref())
            {
                let bytes = observation.bytes;
                observation.last_used = Instant::now();
                // Last-known-good display is independent of freshness.
                // A dirty/expired/retired watch must never blank a size
                // when the row returns after scrolling or navigation.
                if !pane
                    .folder_sizes
                    .get(entry.path.as_path().as_ref())
                    .is_some_and(Option::is_some)
                {
                    let text = ndr::parity::size_to_str(
                        bytes,
                        &self.settings.text("SizeUnit", "Auto"),
                        self.settings.flag("UseThousandsSeparator", true),
                    );
                    pane.folder_auto_paths.insert(entry.path.to_path_buf());
                    pane.folder_hint_bytes.remove(entry.path.as_path().as_ref());
                    pane.folder_bytes.insert(entry.path.to_path_buf(), bytes);
                    pane.folder_sizes
                        .insert(entry.path.to_path_buf(), Some(text));
                }
                if observation.current() {
                    if pane.folder_bytes.get(entry.path.as_path().as_ref()) != Some(&bytes) {
                        let text = ndr::parity::size_to_str(
                            bytes,
                            &self.settings.text("SizeUnit", "Auto"),
                            self.settings.flag("UseThousandsSeparator", true),
                        );
                        pane.folder_auto_paths.insert(entry.path.to_path_buf());
                        pane.folder_bytes.insert(entry.path.to_path_buf(), bytes);
                        pane.folder_sizes
                            .insert(entry.path.to_path_buf(), Some(text));
                    }
                    pane.folder_auto_paths.insert(entry.path.to_path_buf());
                    pane.folder_hint_bytes.remove(entry.path.as_path().as_ref());
                    let path = entry.path.to_path_buf();
                    let interval = if observation.watch.is_some() {
                        observation.media.check_interval()
                    } else {
                        observation.media.verify_interval()
                    };
                    let deadline = coalesced_folder_deadline(epoch, Instant::now(), interval);
                    // Foreground I/O may change a cached folder immediately
                    // after this replay. Do not arm a new cooldown during
                    // that busy period: the first idle paint must recheck.
                    if !self.folder_auto_busy {
                        self.record_folder_size_time(index, &path, deadline);
                    }
                    return;
                }
                if let Some(watch) = observation.watch.as_ref() {
                    prior = Some((
                        observation.bytes,
                        watch.clone(),
                        observation.audit_at,
                        observation.media,
                    ));
                }
            }
        }
        if automatic && self.folder_auto_busy {
            return;
        }
        let (queue, signal, _) = &*self.folder_size_queue;
        let mut jobs = queue.lock().unwrap_or_else(|e| e.into_inner());
        // At most 48 waiting jobs plus one running scan. A fast scroll
        // cannot create an unbounded backlog of expensive I/O.
        if automatic && (jobs.len() >= 48 || pane.folder_auto_pending.len() >= 25) {
            return;
        }
        // Do not replace a known total with the folder marker while waiting.
        pane.folder_sizes
            .entry(entry.path.to_path_buf())
            .or_insert(None);
        let cancel = Arc::new(AtomicBool::new(false));
        if automatic {
            pane.folder_auto_requests += 1;
            pane.folder_auto_paths.insert(entry.path.to_path_buf());
            pane.folder_auto_visible.insert(entry.path.to_path_buf());
            pane.folder_auto_pending
                .insert(entry.path.to_path_buf(), cancel.clone());
        } else {
            pane.folder_manual_pending
                .insert(entry.path.to_path_buf(), cancel.clone());
        }
        let hint_needed = automatic
            && !self.folder_hint_disabled
            && !urgent
            && !pane
                .folder_sizes
                .get(entry.path.as_path().as_ref())
                .is_some_and(Option::is_some);
        let job = FolderSizeJob {
            bulk_only: !automatic,
            urgent,
            hint_needed,
            pane: index,
            path: entry.path.to_path_buf(),
            cancel,
            automatic,
            track: automatic
                || pane.vault.is_none()
                    && pane.remote.is_none()
                    && pane.archive.is_none()
                    && entry.attributes & 0x400 == 0
                    && pane.folder_auto_volume.unwrap_or_else(|| {
                        cfg!(test) && native::folder_size_local_volume(&pane.path)
                    })
                    && native::disk_capacity_root(&entry.path.as_path())
                        == native::disk_capacity_root(&pane.path)
                    && self.settings.flag(
                        if index == 0 {
                            "LeftAutoFolderSize"
                        } else {
                            "RightAutoFolderSize"
                        },
                        false,
                    ),
            prior,
        };
        if automatic {
            jobs.push_back(job);
        } else {
            jobs.push_front(job);
        }
        drop(jobs);
        signal.notify_all();
        if !self.folder_size_workers {
            self.folder_size_workers = true;
            self.start_folder_lane(false);
        }
        // Unit tests can deliberately set folder_size_workers without
        // spawning a worker in order to inspect a deterministic queue.
        if automatic && !self.folder_size_helper_started && !self.folder_size_done.is_empty() {
            self.folder_size_helper_started = self.start_folder_lane(true);
        }
    }
    fn start_folder_lane(&mut self, quick: bool) -> bool {
        if self.folder_size_owner.is_none() {
            self.folder_size_owner = Some(FolderWorkerOwner {
                shared: self.folder_size_queue.clone(),
                shutdown: self.folder_size_shutdown.clone(),
            });
        }
        let shared = self.folder_size_queue.clone();
        let tx = self.async_tx.clone();
        let ctx = self.egui_ctx.clone();
        let profile = self.profile.clone();
        let shutdown = self.folder_size_shutdown.clone();
        let purge = self.folder_size_purge.clone();
        let recent_reset = self.folder_size_recent_reset.clone();
        let stats = self.folder_worker_stats.clone();
        let (done, finished) = mpsc::channel();
        let name = if quick {
            "ndr-folder-short"
        } else {
            "ndr-folder-full"
        };
        if thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                folder_size_worker(
                    shared,
                    tx,
                    ctx,
                    profile,
                    shutdown,
                    purge,
                    recent_reset,
                    stats,
                    quick,
                );
                let _ = done.send(());
            })
            .is_ok()
        {
            self.folder_size_done.push(finished);
            true
        } else {
            // If the optional short lane cannot start, the normal lane
            // still drains all work. If the full lane cannot start, retire
            // its tokens and allow the next frame to retry.
            if !quick {
                self.folder_size_workers = false;
                for pane in &mut self.panes {
                    pane.cancel_automatic_folder_jobs();
                    pane.cancel_manual_folder_jobs();
                }
                self.folder_size_queue
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
            }
            false
        }
    }
}

/// A large scan of an actively changing directory may never produce an
/// exact observation. Repeating that scan immediately only consumes I/O
/// and delays other visible folders. Retain the last proved total and
/// leave a real quiet interval after expensive unsuccessful attempts.
/// Explicit mutations clear the existing per-row deadline, and manual
/// calculation bypasses it. Stable and cheap results keep their cadence.
pub(super) fn expensive_folder_retry(
    complete: bool,
    stable: bool,
    elapsed: Duration,
    work: ScanWork,
) -> bool {
    work.interrupted
        || ((!complete || !stable)
            && (work.visited >= 16_384 || elapsed >= Duration::from_millis(500)))
}

pub(super) fn automatic_folder_result_deadline(
    epoch: Instant,
    now: Instant,
    media: native::FolderSizeMedia,
    complete: bool,
    stable: bool,
    elapsed: Duration,
    work: ScanWork,
) -> Instant {
    let interval = if !complete {
        media.verify_interval()
    } else if !stable {
        media.check_interval() * 2
    } else {
        media.check_interval()
    };
    if expensive_folder_retry(complete, stable, elapsed, work) {
        // Keep the quiet interval bounded: a huge folder that keeps changing
        // during every scan must still refresh within half a minute, while
        // ordinary small unstable folders keep the verify-interval floor.
        let quiet = elapsed.saturating_mul(4).min(Duration::from_secs(30));
        // Do not align this retry to a common tick: the first tick could
        // be only 150ms away, defeating the minimum recovery period.
        now + interval.max(media.verify_interval()).max(quiet)
    } else {
        coalesced_folder_deadline(epoch, now, interval)
    }
}

fn coalesced_folder_deadline(epoch: Instant, now: Instant, interval: Duration) -> Instant {
    let period = interval.as_millis().max(1) as u64;
    let elapsed = now.saturating_duration_since(epoch).as_millis() as u64;
    // Minimum lead avoids an immediate repaint when a batch completes
    // a few milliseconds before the common tick.
    let next = ((elapsed.saturating_add(150) / period) + 1).saturating_mul(period);
    epoch + Duration::from_millis(next)
}

#[test]
fn expensive_folder_retry_uses_a_real_bounded_quiet_interval() {
    use native::FolderSizeMedia::{External, Fast};
    let epoch = Instant::now();
    let now = epoch + Duration::from_millis(14_800);
    let work = |visited| ScanWork {
        visited,
        ..Default::default()
    };
    for (complete, stable) in [(true, true), (true, false), (false, true), (false, false)] {
        let original = if !complete {
            Fast.verify_interval()
        } else if !stable {
            Fast.check_interval() * 2
        } else {
            Fast.check_interval()
        };
        assert_eq!(
            automatic_folder_result_deadline(
                epoch,
                now,
                Fast,
                complete,
                stable,
                Duration::from_millis(10),
                work(128)
            ),
            coalesced_folder_deadline(epoch, now, original)
        );
    }
    assert_eq!(
        automatic_folder_result_deadline(
            epoch,
            now,
            Fast,
            true,
            false,
            Duration::from_millis(20),
            work(16_384)
        ),
        now + Duration::from_secs(15)
    );
    assert_eq!(
        automatic_folder_result_deadline(
            epoch,
            now,
            Fast,
            false,
            false,
            Duration::from_secs(9),
            work(100)
        ),
        now + Duration::from_secs(30)
    );
    assert_eq!(
        automatic_folder_result_deadline(
            epoch,
            now,
            External,
            true,
            false,
            Duration::from_secs(1),
            work(1)
        ),
        now + Duration::from_secs(30)
    );
    assert_eq!(
        automatic_folder_result_deadline(
            epoch,
            now,
            Fast,
            true,
            false,
            Duration::from_secs(900),
            work(1)
        ),
        now + Duration::from_secs(30)
    );
    assert_eq!(
        automatic_folder_result_deadline(
            epoch,
            now,
            Fast,
            true,
            true,
            Duration::from_secs(900),
            work(u64::MAX)
        ),
        coalesced_folder_deadline(epoch, now, Fast.check_interval())
    );
    assert_eq!(
        automatic_folder_result_deadline(
            epoch,
            now,
            Fast,
            false,
            false,
            Duration::from_millis(15),
            ScanWork {
                visited: 4096,
                interrupted: true,
                ..Default::default()
            }
        ),
        now + Duration::from_secs(15)
    );
}

#[test]
#[ignore = "actual owned large-directory unstable scan and scheduling A/B"]
fn expensive_folder_retry_actual_scan_ab() {
    use ndr::folder_cache::ScanEngine;
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    fn cpu_ms() -> f64 {
        let (mut created, mut exit, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        assert_ne!(
            unsafe {
                GetThreadTimes(
                    GetCurrentThread(),
                    &mut created,
                    &mut exit,
                    &mut kernel,
                    &mut user,
                )
            },
            0
        );
        let ticks = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
        (ticks(kernel) + ticks(user)) as f64 / 10_000.0
    }
    struct Owned(PathBuf);
    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let path = std::env::temp_dir().join(format!(
        "ndr-expensive-retry-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&path).unwrap();
    let _owned = Owned(path.clone());
    const FILES: u64 = 16_384;
    for i in 0..FILES {
        fs::write(path.join(format!("file-{i:05}.bin")), b"fixture").unwrap();
    }
    let marker = path.join("marker");
    fs::write(&marker, b"x").unwrap();
    let cancel = AtomicBool::new(false);
    let media = native::FolderSizeMedia::Fast;
    for adaptive in [false, true, true, false] {
        let start = Instant::now();
        let end = start + Duration::from_secs(9);
        let cpu = cpu_ms();
        let mut attempts = 0;
        let mut visited = 0;
        let mut marker_size = fs::metadata(&marker).unwrap().len();
        let mut engine = ScanEngine::default();
        loop {
            let watch = native::FolderSizeWatch::open(&path).unwrap();
            // Model a real mutation AFTER arming the root proof and
            // BEFORE reading it, as on an active workspace.
            marker_size = if marker_size == 2 { 3 } else { 2 };
            fs::write(&marker, vec![1u8; marker_size as usize]).unwrap();
            let before = Instant::now();
            let (summary, work) = engine
                .scan_for_media(&path, &cancel, true, &watch, media)
                .unwrap();
            let elapsed = before.elapsed();
            assert!(summary.errors.is_empty());
            assert!(
                !work.root_stable,
                "a changed root must not publish an exact total"
            );
            assert_eq!(summary.files, FILES + 1);
            assert_eq!(summary.total_bytes, FILES * 7 + marker_size);
            visited += work.visited;
            attempts += 1;
            let now = Instant::now();
            let due = if adaptive {
                automatic_folder_result_deadline(start, now, media, true, false, elapsed, work)
            } else {
                coalesced_folder_deadline(start, now, media.check_interval() * 2)
            };
            if due >= end {
                thread::sleep(end.saturating_duration_since(now));
                break;
            }
            thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        let worker_cpu = cpu_ms() - cpu;
        // A newly quiet directory must still produce an exact total.
        let watch = native::FolderSizeWatch::open(&path).unwrap();
        let (summary, work) = engine
            .scan_for_media(&path, &cancel, true, &watch, media)
            .unwrap();
        assert!(work.root_stable && summary.errors.is_empty());
        assert_eq!(summary.total_bytes, FILES * 7 + marker_size);
        eprintln!(
            "EXPENSIVE_FOLDER_RETRY_AB adaptive={adaptive} attempts={attempts} visited={visited} cpu_ms={worker_cpu:.3}"
        );
        if adaptive {
            assert_eq!(attempts, 1);
        }
    }
}

#[test]
fn folder_deadlines_share_ticks_and_have_minimum_lead() {
    let epoch = Instant::now();
    let interval = Duration::from_secs(1);
    for ms in [10, 100, 400, 700, 849] {
        assert_eq!(
            coalesced_folder_deadline(epoch, epoch + Duration::from_millis(ms), interval),
            epoch + interval
        );
    }
    assert_eq!(
        coalesced_folder_deadline(epoch, epoch + Duration::from_millis(900), interval),
        epoch + interval * 2
    );
    assert_eq!(
        coalesced_folder_deadline(epoch, epoch + Duration::from_millis(1300), interval * 2),
        epoch + interval * 2
    );
}

#[cfg(test)]
pub(super) const FOLDER_SIZE_TTL: Duration = Duration::from_secs(15);

/// A capped set of known operation roots. A very large selection is
/// conservatively reduced to parent folders; only an exceptional selection
/// spanning many different parents needs broad invalidation.
#[derive(Default)]
pub(super) struct FolderMutationScope {
    roots: Vec<PathBuf>,
    all: bool,
}
impl FolderMutationScope {
    pub(super) fn external_transfer(sources: &[PathBuf], destination: &Path, moving: bool) -> Self {
        // External handlers may rename on collision; invalidate the whole
        // destination, not only the expected leaf names.
        let mut scope = Self {
            roots: vec![destination.to_path_buf()],
            all: false,
        };
        if moving {
            for source in sources {
                let root = source.parent().unwrap_or(source);
                if !scope.roots.iter().any(|p| p == root) {
                    if scope.roots.len() == 64 {
                        return Self {
                            roots: Vec::new(),
                            all: true,
                        };
                    }
                    scope.roots.push(root.to_owned());
                }
            }
        }
        scope
    }
    pub(super) fn from_operation(op: &Operation) -> Self {
        let mut scope = Self::default();
        let mut add = |path: &Path| {
            if scope.all {
                return;
            }
            if !scope.roots.iter().any(|p| p == path) {
                if scope.roots.len() == 64 {
                    scope.roots.clear();
                    scope.all = true;
                } else {
                    scope.roots.push(path.to_path_buf());
                }
            }
        };
        let add_sources = |add: &mut dyn FnMut(&Path), sources: &[PathBuf]| {
            for path in sources {
                add(if sources.len() > 32 {
                    path.parent().unwrap_or(path)
                } else {
                    path
                });
            }
        };
        match op {
            Operation::Copy {
                sources,
                destination,
                move_files,
            } => {
                if sources.len() > 32 {
                    add(destination);
                } else {
                    for source in sources {
                        add(&destination.join(source.file_name().unwrap_or_default()));
                    }
                }
                if *move_files {
                    add_sources(&mut add, sources);
                }
            }
            Operation::Delete { sources, .. }
            | Operation::DeleteSkipping { sources, .. }
            | Operation::Shred { sources } => add_sources(&mut add, sources),
            Operation::Mkdir { path } => add(path),
            Operation::Rename {
                source,
                destination,
            } => {
                add(source);
                add(destination);
            }
        }
        scope
    }
    pub(super) fn affects(&self, path: &Path) -> bool {
        self.all
            || self
                .roots
                .iter()
                .any(|root| native::folder_paths_related(root, path))
    }
}

fn alternate_disk_spelling(path: &Path) -> Option<PathBuf> {
    use std::path::{Component, Prefix};
    if !path.is_absolute() {
        return None;
    }
    let mut parts = path.components();
    let Component::Prefix(prefix) = parts.next()? else {
        return None;
    };
    let mut alternate = match prefix.kind() {
        Prefix::Disk(letter) => PathBuf::from(format!(r"\\?\{}:\", letter as char)),
        Prefix::VerbatimDisk(letter) => PathBuf::from(format!(r"{}:\", letter as char)),
        _ => return None,
    };
    for part in parts {
        match part {
            Component::RootDir => {}
            Component::Normal(name) => alternate.push(name),
            _ => return None,
        }
    }
    Some(alternate)
}

pub(super) struct FolderSizeObservation {
    pub(super) bytes: u64,
    pub(super) observed_at: Instant,
    last_used: Instant,
    pub(super) watch: Option<Arc<native::FolderSizeWatch>>,
    pub(super) audit_at: Instant,
    pub(super) media: native::FolderSizeMedia,
}

impl FolderSizeObservation {
    fn current(&self) -> bool {
        self.observed_at.elapsed() < self.media.verify_interval()
            && self.audit_at.elapsed() < ndr::folder_cache::FULL_AUDIT_AGE
            && self.watch.as_ref().is_none_or(|watch| watch.unchanged())
    }

    pub(super) fn invalidate_verification(&mut self) {
        self.observed_at = Instant::now() - self.media.verify_interval();
    }
}

pub(super) struct FolderSizeJob {
    bulk_only: bool,
    urgent: bool,
    pane: usize,
    pub(super) path: PathBuf,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) automatic: bool,
    track: bool,
    prior: Option<(
        u64,
        Arc<native::FolderSizeWatch>,
        Instant,
        native::FolderSizeMedia,
    )>,
    hint_needed: bool,
}

pub(super) type FolderSizeQueue = Arc<(
    Mutex<std::collections::VecDeque<FolderSizeJob>>,
    std::sync::Condvar,
    Mutex<HashMap<PathBuf, (bool, Arc<AtomicBool>)>>,
)>;
use std::sync::atomic::AtomicU64;

/// The UI owns this guard; workers own only its shared resources. This
/// handles both ordinary window exit and App destruction without on_exit.
/// Do not infer ownership from Arc counts: two workers plus reservations
/// hold their own references even after the UI no longer exists.
pub(super) struct FolderWorkerOwner {
    shared: FolderSizeQueue,
    shutdown: Arc<AtomicBool>,
}
impl Drop for FolderWorkerOwner {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let mut queue = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        for job in queue.iter() {
            job.cancel.store(true, Ordering::Relaxed);
        }
        queue.clear();
        for (_, cancel) in self
            .shared
            .2
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            cancel.store(true, Ordering::Relaxed);
        }
        self.shared.1.notify_all();
    }
}

#[derive(Default)]
pub(super) struct FolderWorkerStats {
    quick_completed: AtomicU64,
    quick_deferred: AtomicU64,
    full_scans: AtomicU64,
    shared_results: AtomicU64,
    peak_active: AtomicU64,
    quick_while_full: AtomicU64,
    // Both lanes use one bounded disk cache. Otherwise two delayed
    // flushes within the same second could publish an older total.
    disk: Mutex<Option<ndr::folder_cache::DiskStore>>,
    recent: Mutex<RecentFolderProofs>,
}
struct SharedFolderRecent {
    path: PathBuf,
    bytes: u64,
    watch: Arc<native::FolderSizeWatch>,
    audit_at: Instant,
    media: native::FolderSizeMedia,
    at: Instant,
    purge: u64,
    reset: u64,
}
// A short bounded handoff history prevents a burst of visible sibling
// results from overwriting the one proof another pane is about to request.
// Reuse still checks the path identity, known links and original audit age.
const RECENT_FOLDER_LIMIT: usize = 8;
const RECENT_FOLDER_AGE: Duration = Duration::from_secs(3);
#[derive(Default)]
struct RecentFolderProofs {
    items: std::collections::VecDeque<SharedFolderRecent>,
}
impl RecentFolderProofs {
    fn prune(&mut self, purge: u64, reset: u64) {
        self.items.retain(|r| {
            r.purge == purge
                && r.reset == reset
                && r.at.elapsed() < RECENT_FOLDER_AGE
                && r.watch.unchanged()
        });
    }
    fn remember(&mut self, proof: SharedFolderRecent) {
        self.prune(proof.purge, proof.reset);
        self.items.retain(|r| r.path != proof.path);
        if self.items.len() >= RECENT_FOLDER_LIMIT {
            self.items.pop_front();
        }
        self.items.push_back(proof);
    }
    fn find(&self, path: &Path, purge: u64, reset: u64) -> Option<&SharedFolderRecent> {
        self.items.iter().rev().find(|r| {
            r.path == path
                && r.purge == purge
                && r.reset == reset
                && r.at.elapsed() < RECENT_FOLDER_AGE
                && r.watch.unchanged()
        })
    }
}
#[test]
fn recent_folder_proofs_are_bounded_and_discard_changed_or_expired_paths() {
    let root = std::env::temp_dir().join(format!(
        "ndr-recent-proof-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let mut recent = RecentFolderProofs::default();
    let paths: Vec<_> = (0..10).map(|i| root.join(i.to_string())).collect();
    for path in &paths {
        fs::create_dir(path).unwrap();
    }
    let now = Instant::now();
    for (i, path) in paths.iter().enumerate() {
        let watch = Arc::new(native::FolderSizeWatch::open(path).unwrap());
        recent.remember(SharedFolderRecent {
            path: path.clone(),
            bytes: i as u64,
            watch,
            audit_at: now,
            media: native::FolderSizeMedia::Fast,
            at: now,
            purge: 1,
            reset: 2,
        });
    }
    assert_eq!(recent.items.len(), RECENT_FOLDER_LIMIT);
    assert!(recent.find(&paths[0], 1, 2).is_none());
    assert_eq!(recent.find(&paths[2], 1, 2).unwrap().bytes, 2);
    assert!(recent.find(&paths[2], 1, 3).is_none());
    assert_eq!(recent.find(&paths[9], 1, 2).unwrap().audit_at, now);
    recent.items.front_mut().unwrap().at = now - RECENT_FOLDER_AGE;
    recent.prune(1, 2);
    assert!(recent.find(&paths[2], 1, 2).is_none());
    fs::write(paths[3].join("changed"), b"new").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while recent.find(&paths[3], 1, 2).is_some() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    recent.prune(1, 2);
    assert!(recent.items.iter().all(|r| r.path != paths[3]));
    recent.prune(1, 3);
    assert!(recent.items.is_empty());
    drop(recent);
    fs::remove_dir_all(root).unwrap();
}
impl FolderWorkerStats {
    pub(super) fn report(&self) -> serde_json::Value {
        serde_json::json!({"quickCompleted":self.quick_completed.load(Ordering::Relaxed),
            "quickDeferred":self.quick_deferred.load(Ordering::Relaxed),
            "fullScans":self.full_scans.load(Ordering::Relaxed),
            "sharedResults":self.shared_results.load(Ordering::Relaxed),
            "peakActive":self.peak_active.load(Ordering::Relaxed),
            "quickWhileFull":self.quick_while_full.load(Ordering::Relaxed)})
    }
}
/// The queue lock precedes the active-map lock everywhere. Keep a path
/// reserved until its result has been posted and queued aliases coalesced.
struct ActiveFolderJob {
    shared: FolderSizeQueue,
    path: PathBuf,
}
impl Drop for ActiveFolderJob {
    fn drop(&mut self) {
        let _queue = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        self.shared
            .2
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.path);
        self.shared.1.notify_all();
    }
}
fn select_folder_job(
    jobs: &std::collections::VecDeque<FolderSizeJob>,
    active: &HashMap<PathBuf, (bool, Arc<AtomicBool>)>,
    quick: bool,
) -> Option<usize> {
    if quick
        && (active.values().any(|(automatic, _)| !*automatic)
            || jobs
                .iter()
                .any(|j| !j.automatic && !j.cancel.load(Ordering::Relaxed)))
    {
        return None;
    }
    // Build deferred-path exclusions once instead of searching the queue
    // for each short-lane candidate. Borrow the paths; do not clone them.
    let deferred: HashSet<&Path> = if quick {
        jobs.iter()
            .filter(|j| j.bulk_only && !j.cancel.load(Ordering::Relaxed))
            .map(|j| j.path.as_path())
            .collect()
    } else {
        HashSet::new()
    };
    jobs.iter()
        .enumerate()
        .filter(|(_, j)| {
            !j.cancel.load(Ordering::Relaxed)
                && !active.contains_key(&j.path)
                && (!quick || j.automatic && !j.bulk_only && !deferred.contains(j.path.as_path()))
        })
        .min_by_key(|(_, j)| (j.automatic, !j.urgent))
        .map(|(index, _)| index)
}
fn defer_folder_job(
    queue: &Mutex<std::collections::VecDeque<FolderSizeJob>>,
    mut job: FolderSizeJob,
    stats: &FolderWorkerStats,
) {
    if job.cancel.load(Ordering::Relaxed) {
        return;
    }
    let mut jobs = queue.lock().unwrap_or_else(|e| e.into_inner());
    if job.cancel.load(Ordering::Relaxed) {
        return;
    }
    for other in jobs
        .iter_mut()
        .filter(|j| j.automatic && j.path == job.path)
    {
        other.bulk_only = true;
    }
    job.bulk_only = true;
    job.hint_needed = false;
    jobs.push_back(job);
    stats.quick_deferred.fetch_add(1, Ordering::Relaxed);
}

/// Satisfy queued automatic observations of the same folder with one
/// completed scan. Explicit, incomplete or cancelled work is independent.
fn take_matching_automatic_jobs(
    queue: &mut std::collections::VecDeque<FolderSizeJob>,
    completed: &FolderSizeJob,
    complete: bool,
) -> Vec<FolderSizeJob> {
    let mut matching = Vec::new();
    if complete && completed.automatic && !completed.cancel.load(Ordering::Relaxed) {
        // Stable linear partition instead of repeated middle removals.
        for _ in 0..queue.len() {
            let job = queue.pop_front().expect("original queue length");
            if job.automatic
                && !job.cancel.load(Ordering::Relaxed)
                && (job.path == completed.path
                    || ndr::fsops::same_wsl_unc_location(&job.path, &completed.path))
            {
                matching.push(job);
            } else {
                queue.push_back(job);
            }
        }
    }
    matching
}

#[test]
fn matching_folder_size_jobs_only_reuse_complete_live_automatic_results() {
    let job = |pane, path: &str, automatic: bool, cancelled| FolderSizeJob {
        bulk_only: !automatic,
        urgent: false,
        pane,
        path: PathBuf::from(path),
        cancel: Arc::new(AtomicBool::new(cancelled)),
        automatic,
        track: automatic,
        prior: None,
        hint_needed: false,
    };
    let mut queue = std::collections::VecDeque::from([
        job(1, "same", true, false),
        job(1, "same", false, false),
        job(1, "same", true, true),
        job(1, "other", true, false),
    ]);
    let first = job(0, "same", true, false);
    assert!(take_matching_automatic_jobs(&mut queue, &first, false).is_empty());
    assert!(
        take_matching_automatic_jobs(&mut queue, &job(0, "same", false, false), true).is_empty()
    );
    assert!(take_matching_automatic_jobs(&mut queue, &job(0, "same", true, true), true).is_empty());
    let matches = take_matching_automatic_jobs(&mut queue, &first, true);
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].pane, 1);
    assert_eq!(queue.len(), 3);
    assert!(!queue[0].automatic);
    assert!(queue[1].cancel.load(Ordering::Relaxed));
    assert_eq!(queue[2].path, PathBuf::from("other"));
    let first = job(0, r"\\wsl$\Ubuntu\tmp\Case", true, false);
    let mut queue = std::collections::VecDeque::from([
        job(1, r"\\wsl.localhost\ubuntu\tmp\Case", true, false),
        job(1, r"\\wsl.localhost\Ubuntu\tmp\case", true, false),
        job(1, r"\\wsl.localhost\Ubuntu\tmp\Case", false, false),
    ]);
    assert_eq!(
        take_matching_automatic_jobs(&mut queue, &first, true).len(),
        1
    );
    assert_eq!(queue.len(), 2);
    assert!(queue[0].path.ends_with("case"));
}

#[test]
fn short_lane_skips_active_aliases_deferred_jobs_and_manual_work() {
    let job = |path: &str, automatic, bulk_only| FolderSizeJob {
        urgent: false,
        pane: 0,
        path: path.into(),
        cancel: Arc::new(AtomicBool::new(false)),
        automatic,
        track: automatic,
        prior: None,
        hint_needed: false,
        bulk_only,
    };
    let mut jobs = std::collections::VecDeque::from([
        job("big", true, true),
        job("big", true, false),
        job("busy", true, false),
        job("small", true, false),
    ]);
    let mut active = HashMap::from([(
        PathBuf::from("busy"),
        (true, Arc::new(AtomicBool::new(false))),
    )]);
    assert_eq!(select_folder_job(&jobs, &active, true), Some(3));
    assert_eq!(select_folder_job(&jobs, &active, false), Some(0));
    active.insert(
        PathBuf::from("big"),
        (true, Arc::new(AtomicBool::new(false))),
    );
    assert_eq!(select_folder_job(&jobs, &active, false), Some(3));
    jobs.push_front(job("manual", false, true));
    assert_eq!(select_folder_job(&jobs, &active, true), None);
    assert_eq!(select_folder_job(&jobs, &active, false), Some(0));
    active.insert(
        PathBuf::from("manual"),
        (false, Arc::new(AtomicBool::new(false))),
    );
    jobs.pop_front();
    assert_eq!(select_folder_job(&jobs, &active, true), None);
}

fn folder_size_worker(
    shared: FolderSizeQueue,
    tx: WakeSender<AsyncResult>,
    ctx: egui::Context,
    profile: PathBuf,
    shutdown: Arc<AtomicBool>,
    purge: Arc<AtomicU64>,
    recent_reset: Arc<AtomicU64>,
    stats: Arc<FolderWorkerStats>,
    quick: bool,
) {
    use ndr::folder_cache::{DiskStore, FULL_AUDIT_AGE, ScanEngine, ScanWork};
    let mut engine = ScanEngine::default();
    let mut last_flush = Instant::now();
    let mut media_by_parent: HashMap<PathBuf, (native::FolderSizeMedia, Instant)> = HashMap::new();
    // Keep interactive foreground I/O responsive even while a scan is active.
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
        };
        SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
    let (queue, signal, active) = &*shared;
    let mut purge_seen = purge.load(Ordering::Relaxed);
    let mut reset_seen = recent_reset.load(Ordering::Relaxed);
    loop {
        if shutdown.load(Ordering::Relaxed) {
            if let Some(store) = stats
                .disk
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
            {
                let _ = store.flush();
            }
            return;
        }
        let new_purge = purge.load(Ordering::Relaxed);
        let new_reset = recent_reset.load(Ordering::Relaxed);
        if new_purge != purge_seen {
            engine = ScanEngine::default();
            purge_seen = new_purge;
        }
        if new_reset != reset_seen {
            reset_seen = new_reset;
        }
        {
            let mut recent = stats.recent.lock().unwrap_or_else(|e| e.into_inner());
            recent.prune(purge_seen, reset_seen);
        }
        if last_flush.elapsed() >= Duration::from_secs(10) {
            if let Some(store) = stats
                .disk
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
            {
                let _ = store.flush();
            }
            engine.prune_idle();
            media_by_parent.retain(|_, (_, when)| when.elapsed() < Duration::from_secs(60));
            last_flush = Instant::now();
        }
        let (mut job, _active_job) = {
            let mut jobs = queue.lock().unwrap_or_else(|e| e.into_inner());
            if shutdown.load(Ordering::Relaxed) {
                drop(jobs);
                continue;
            }
            jobs.retain(|j| !j.cancel.load(Ordering::Relaxed));
            let mut running = active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(index) = select_folder_job(&jobs, &running, quick) {
                let job = jobs.remove(index).expect("selected queue position");
                running.insert(job.path.clone(), (job.automatic, job.cancel.clone()));
                stats
                    .peak_active
                    .fetch_max(running.len() as u64, Ordering::Relaxed);
                let guard = ActiveFolderJob {
                    shared: shared.clone(),
                    path: job.path.clone(),
                };
                (job, guard)
            } else {
                drop(running);
                let wait = Duration::from_secs(10)
                    .saturating_sub(last_flush.elapsed())
                    .max(Duration::from_millis(100));
                let wait = if !stats
                    .recent
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .items
                    .is_empty()
                {
                    wait.min(RECENT_FOLDER_AGE)
                } else {
                    wait
                };
                drop(
                    signal
                        .wait_timeout(jobs, wait)
                        .unwrap_or_else(|e| e.into_inner()),
                );
                continue;
            }
        };
        if job.cancel.load(Ordering::Relaxed) {
            continue;
        }
        if job.automatic {
            // Warm all queued visible rows before a potentially huge scan.
            // Only metadata-validated prior-session totals are published.
            // They are last-known display values, not new measurements.
            let mut hints = Vec::new();
            let mut add_hint = |j: &FolderSizeJob| {
                if j.automatic && j.hint_needed && !j.cancel.load(Ordering::Relaxed) {
                    hints.push((j.pane, j.path.clone(), j.cancel.clone()));
                }
            };
            add_hint(&job);
            {
                let mut jobs = queue.lock().unwrap_or_else(|e| e.into_inner());
                // Do not perform dozens of metadata probes ahead of
                // the first visible calculation on a slow drive.
                for j in jobs
                    .iter_mut()
                    .filter(|j| j.automatic && j.hint_needed)
                    .take(7)
                {
                    add_hint(j);
                    j.hint_needed = false;
                }
            }
            let hints = {
                let mut store = stats.disk.lock().unwrap_or_else(|e| e.into_inner());
                let disk = store.get_or_insert_with(|| DiskStore::open(&profile, !cfg!(test)));
                hints
                    .into_iter()
                    .filter_map(|(pane, path, cancel)| {
                        disk.candidate_hint(&path)
                            .map(|hint| (pane, path, cancel, hint))
                    })
                    .collect::<Vec<_>>()
            };
            let mut hinted = false;
            for (pane, path, cancel, hint) in hints {
                if !cancel.load(Ordering::Relaxed) {
                    if let Some(bytes) = hint.validated(&path) {
                        if tx
                            .send(AsyncResult::FolderSizeHint {
                                pane,
                                path,
                                bytes,
                                cancel,
                            })
                            .is_ok()
                        {
                            hinted = true;
                        }
                    }
                }
            }
            if hinted {
                ctx.request_repaint();
            }
            // A second-pane job can arrive just after the worker posted
            // its first result, but before the UI applied that result.
            // Share a bounded recent observation rather than scan twice.
            if job.prior.is_none() && !job.urgent {
                let recent = stats.recent.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(r) = recent.find(&job.path, purge_seen, reset_seen) {
                    job.prior = Some((r.bytes, r.watch.clone(), r.audit_at, r.media));
                }
            }
        }
        let attempt_started = Instant::now();
        let force_full = job.urgent
            || job
                .prior
                .as_ref()
                .is_none_or(|(_, _, audit_at, _)| audit_at.elapsed() >= FULL_AUDIT_AGE);
        let (bytes, complete, watch, mut stable, scanned, work, audit_at, media) =
            if let Some((bytes, watch, audit_at, media)) = job
                .prior
                .as_ref()
                .filter(|(_, watch, _, _)| !force_full && watch.reusable(&job.path))
            {
                (
                    *bytes,
                    true,
                    Some(watch.clone()),
                    true,
                    false,
                    ScanWork::default(),
                    *audit_at,
                    *media,
                )
            } else {
                let media = if !job.automatic {
                    native::FolderSizeMedia::Unknown
                } else if let Some((_, _, _, media)) = &job.prior {
                    *media
                } else {
                    let parent = job.path.parent().unwrap_or(&job.path);
                    if let Some((media, _)) = media_by_parent.get(parent) {
                        *media
                    } else {
                        if media_by_parent.len() >= 32 {
                            if let Some(old) = media_by_parent
                                .iter()
                                .min_by_key(|(_, (_, at))| *at)
                                .map(|(p, _)| p.clone())
                            {
                                media_by_parent.remove(&old);
                            }
                        }
                        let media = native::folder_size_media(parent);
                        media_by_parent.insert(parent.to_path_buf(), (media, Instant::now()));
                        media
                    }
                };
                if quick && (media != native::FolderSizeMedia::Fast || job.prior.is_some()) {
                    defer_folder_job(queue, job, &stats);
                    continue;
                }
                let mut watch = if job.track {
                    native::FolderSizeWatch::open(&job.path).map(Arc::new)
                } else {
                    None
                };
                let identity = if watch.is_none() && job.track {
                    native::folder_size_identity(&job.path)
                } else {
                    None
                };
                let promoted = if !quick && job.automatic && job.prior.is_none() && !job.urgent {
                    watch
                        .as_ref()
                        .and_then(|w| engine.reuse_checkpoint(&job.path, &job.cancel, w))
                } else {
                    None
                };
                let mut promoted_audit = None;
                let quick_deadline = Instant::now() + Duration::from_millis(60);
                let (summary, work) = if let Some((summary, measured)) = promoted {
                    promoted_audit = Some(measured);
                    (
                        summary,
                        ScanWork {
                            visited: 0,
                            reused: 1,
                            root_stable: true,
                            interrupted: false,
                        },
                    )
                } else if quick {
                    let result = watch.as_ref().and_then(|w| {
                        ScanEngine::quick_scan(
                            &job.path,
                            &job.cancel,
                            w,
                            256,
                            quick_deadline.saturating_duration_since(Instant::now()),
                        )
                    });
                    let Some(result) = result else {
                        defer_folder_job(queue, job, &stats);
                        continue;
                    };
                    stats.quick_completed.fetch_add(1, Ordering::Relaxed);
                    result
                } else if let Some(watch) = &watch {
                    let Some(result) = (if job.automatic {
                        engine.scan_automatic_for_media(
                            &job.path,
                            &job.cancel,
                            force_full,
                            watch,
                            media,
                        )
                    } else {
                        engine.scan_for_media(&job.path, &job.cancel, force_full, watch, media)
                    }) else {
                        continue;
                    };
                    stats.full_scans.fetch_add(1, Ordering::Relaxed);
                    result
                } else {
                    let Some(summary) = ndr::tools::folder_size_summary(
                        std::slice::from_ref(&job.path),
                        &job.cancel,
                    ) else {
                        continue;
                    };
                    stats.full_scans.fetch_add(1, Ordering::Relaxed);
                    let work = ScanWork {
                        visited: summary.files + summary.folders,
                        reused: 0,
                        root_stable: true,
                        interrupted: false,
                    };
                    (summary, work)
                };
                let (summary, work) = if let Some(w) = watch
                    .as_mut()
                    .filter(|_| job.automatic && media == native::FolderSizeMedia::Fast)
                {
                    let (limit, deadline) = if quick {
                        (256, quick_deadline)
                    } else {
                        (1024, Instant::now() + Duration::from_millis(60))
                    };
                    ScanEngine::retry_link_observation(
                        &job.path,
                        &job.cancel,
                        w,
                        (summary, work),
                        limit,
                        deadline,
                    )
                } else {
                    (summary, work)
                };
                // The scan engine already validated the root identity after
                // enumeration and before committing child checkpoints.
                let stable = work.root_stable
                    && watch
                        .as_ref()
                        .is_none_or(|watch| watch.matches_path(&job.path))
                    && identity
                        .is_none_or(|id| native::folder_size_identity(&job.path) == Some(id));
                let audit_at = promoted_audit.unwrap_or_else(|| {
                    if force_full {
                        Instant::now()
                    } else {
                        job.prior.as_ref().unwrap().2
                    }
                });
                (
                    summary.total_bytes,
                    summary.errors.is_empty() && !work.interrupted,
                    watch,
                    stable,
                    promoted_audit.is_none(),
                    work,
                    audit_at,
                    media,
                )
            };
        let elapsed = attempt_started.elapsed();
        if job.cancel.load(Ordering::Relaxed) {
            continue;
        }
        if job.track
            && (purge.load(Ordering::Relaxed) != purge_seen
                || recent_reset.load(Ordering::Relaxed) != reset_seen)
        {
            stable = false; // a mutation raced the scan or its reuse proof
        }
        if quick
            && scanned
            && complete
            && stable
            && active.lock().unwrap_or_else(|e| e.into_inner()).len() > 1
        {
            stats.quick_while_full.fetch_add(1, Ordering::Relaxed);
        }
        if job.track && complete && stable {
            if let Some(watch) = &watch {
                stats
                    .recent
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remember(SharedFolderRecent {
                        path: job.path.clone(),
                        bytes,
                        watch: watch.clone(),
                        audit_at,
                        media,
                        at: Instant::now(),
                        purge: purge_seen,
                        reset: reset_seen,
                    });
                if scanned {
                    stats
                        .disk
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_or_insert_with(|| DiskStore::open(&profile, !cfg!(test)))
                        .record(&job.path, watch, bytes);
                }
            }
        } else if !job.automatic {
            stats
                .recent
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .items
                .clear();
        }
        let job_automatic = job.automatic;
        let matches = take_matching_automatic_jobs(
            &mut queue.lock().unwrap_or_else(|e| e.into_inner()),
            &job,
            complete && stable,
        );
        stats
            .shared_results
            .fetch_add(matches.len() as u64, Ordering::Relaxed);
        for job in std::iter::once(job).chain(matches) {
            if job.cancel.load(Ordering::Relaxed) {
                continue;
            }
            // Carry raw bytes only; render with the current settings.
            if tx
                .send(AsyncResult::FolderSizeRow {
                    pane: job.pane,
                    path: job.path,
                    bytes,
                    automatic: job.automatic,
                    complete,
                    watch: watch.clone(),
                    stable,
                    scanned,
                    work,
                    elapsed,
                    audit_at,
                    media,
                    cancel: job.cancel,
                })
                .is_err()
            {
                return;
            }
        }
        // Unchanged metadata-only results need to retire their pending
        // tokens, but do not need an immediate separate frame per folder.
        if scanned || !complete || !stable || !job_automatic {
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }
}
