//! Original TfFolderTree (folder selection window, ClientWidth 657 × ClientHeight 627, created by FUN_00423e00, opened by FUN_0040ca90, FUN_0042473c ShowModal) and
//! the TNXFolderTreeView inside it (horizontal tree: a column per level, the first child on the same line to the right of the parent).
//! tbMainMenu (0,0 657×22: Folder, Tree, Favorites, Desktop, Documents, Pictures, Music, Videos, Find Folder), pTop (0,22 657×29: lAddress (3,7),
//! cbAddress (49,4 449×21), btnOk (511,4 70×22, Default), btnCancel (587,4 70×22)), pMain (0,51: pDrives (1,1 width 43), Shape1 (44), TreeView (45,1)),
//! bbFunctions (0,608 657×19).
//! Difference (HANDOFF): folder/drive icons are drawn shapes instead of the original ImageList. No drive-button images. Window size/position saving (TntFormClose) is not done yet.
use super::original_dialogs::{DialogKind, DialogResult};
use super::*;
use ndr::folder_snapshot::{self, CoverageSet, State as PersistentState};
use ndr::folder_tree::{self, ScanOptions, Tree};
use ndr::msgbox::MB_ICONASTERISK;
use std::fs;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc,
};

/// Folder tree palette roles: background, lines, text, selected row, opened folder, ancestor text.
#[derive(Clone, Copy, Debug)]
pub(super) struct TreeColors {
    pub back: Color32,
    pub line: Color32,
    pub fore: Color32,
    pub focused: Color32,
    pub opened: Color32,
    pub hint: Color32,
}

/// Scanning (TfTreeScan window): sends the tree when done. TreeViewBeforeScan 0x424950 opens TfTreeScan with the count at 0 and disables the tree,
/// TreeViewScan 0x424858 adds one per folder and shows the path (its cancel button sets the abort flag +0x390), TreeViewAfterScan 0x4249a4 closes it.
pub(super) struct TreeScan {
    pub cancel: Arc<AtomicBool>,
    pub count: Arc<AtomicUsize>,
    pub current: Arc<Mutex<String>>,
    receiver: mpsc::Receiver<TreeLoad>,
    part: Option<String>,
    then_path: Option<String>,
    preview_ready: bool,
    incremental_refresh: bool,
    initial_load: bool,
    work: Option<Box<dyn FnOnce() + Send>>,
}
impl TreeScan {
    fn launch(&mut self) {
        if self.work.is_none() || self.cancel.load(Ordering::Relaxed) {
            return;
        }
        let Some(slot) = ScanReader::acquire() else {
            return;
        };
        let work = self.work.take().unwrap();
        let _ = thread::Builder::new()
            .name("ndr-f10-scan".into())
            .spawn(move || {
                let _slot = slot;
                work();
            });
    }
}
impl Drop for TreeScan {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManualRefreshKind {
    Tree,
    Branch,
    Full,
}
impl ManualRefreshKind {
    fn shortcut(self) -> &'static str {
        match self {
            Self::Tree => "F5",
            Self::Branch => "F6",
            Self::Full => "Ctrl+F5",
        }
    }
    fn from_key(key: egui::Key, m: egui::Modifiers) -> Option<Self> {
        if m.shift {
            return None;
        }
        match (key, m.ctrl, m.alt) {
            (egui::Key::F5, false, false) | (egui::Key::F, false, true) => Some(Self::Tree),
            (egui::Key::F6, false, false) | (egui::Key::S, false, true) => Some(Self::Branch),
            (egui::Key::F5, true, false) => Some(Self::Full),
            _ => None,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManualRefreshOutcome {
    Done,
    Failed,
    Cancelled,
}
#[derive(Clone, Copy, Debug)]
struct ManualRefresh {
    kind: ManualRefreshKind,
    finished: Option<(ManualRefreshOutcome, Instant)>,
}

/// Coalesce whole-tree requests and the latest explicitly selected branch
/// independently. F6 may extend beyond the configured F5 depth.
#[derive(Default)]
struct RefreshQueue {
    tree: bool,
    branch: Option<String>,
}
impl RefreshQueue {
    fn push(&mut self, scope: Option<String>) {
        if let Some(branch) = scope {
            self.branch = Some(branch);
        } else {
            self.tree = true;
        }
    }
    fn pop(&mut self) -> Option<Option<String>> {
        if std::mem::take(&mut self.tree) {
            Some(None)
        } else {
            self.branch.take().map(Some)
        }
    }
    fn is_empty(&self) -> bool {
        !self.tree && self.branch.is_none()
    }
}

type Observations = HashMap<PathBuf, Instant>;

struct TreeLoad {
    tree: Tree,
    refresh_unchanged: bool,
    file: Option<PathBuf>,
    dirty: bool,
    cached: bool,
    preview: bool,
    observed: Observations,
    view: Option<(String, usize, f32, bool)>,
    parked: Option<ParkedRefresh>,
    partial: Option<CoverageSet>,
    persistent: PersistentState,
}

/// A bounded in-process cache. On-disk snapshots remain under the
/// profile cache directory and still include the actual volume serial.
pub(super) struct WarmTree {
    file: PathBuf,
    key: PathBuf,
    tree: Arc<Tree>,
    dirty: bool,
    saved: Option<Arc<AtomicBool>>,
    at: Instant,
    session: bool,
    bytes: usize,
    observed: Observations,
    view: (String, usize, f32),
    parked: Option<ParkedRefresh>,
    partial: Option<CoverageSet>,
    persistent: PersistentState,
    options: ScanOptions,
}
impl WarmTree {
    pub(super) fn expired(&self) -> bool {
        !self.session && self.at.elapsed() > PARKED_WATCH_AGE
    }
}
const WARM_TREE_BYTES: usize = 128 * 1024 * 1024;
const WARM_TOTAL_BYTES: usize = 160 * 1024 * 1024;
const WARM_TREE_COUNT: usize = 8;
const PARKED_WATCH_COUNT: usize = 2;
const PARKED_WATCH_AGE: Duration = Duration::from_secs(300);
const OBSERVATION_COUNT: usize = 512;

#[derive(Default)]
pub(super) struct WarmTrees {
    entries: Vec<WarmTree>,
}
impl WarmTrees {
    fn merge(&mut self, other: Self) {
        let mut entries = std::mem::take(&mut self.entries);
        entries.extend(other.entries);
        entries.sort_by_key(|tree| tree.at);
        for tree in entries {
            self.insert(tree);
        }
    }
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub(super) fn prune(&mut self) {
        self.entries.retain(|t| !t.expired());
        for tree in &mut self.entries {
            if let Some(parked) = &mut tree.parked {
                if parked
                    .monitor
                    .as_ref()
                    .is_some_and(|m| m.finished.load(Ordering::Acquire))
                {
                    // Retain already queued changes even if observation
                    // failed. Reopen must audit the visible working set.
                    parked.retire_monitor();
                }
            }
        }
    }
    fn insert(&mut self, tree: WarmTree) {
        self.prune();
        if tree.bytes > WARM_TREE_BYTES {
            return;
        }
        self.entries.retain(|t| t.key != tree.key);
        self.entries.push(tree);
        let mut watching = 0;
        for tree in self.entries.iter_mut().rev() {
            if let Some(parked) = &mut tree.parked {
                if parked.monitor.is_some() {
                    watching += 1;
                    if watching > PARKED_WATCH_COUNT {
                        parked.retire_monitor();
                    }
                }
            }
        }
        while self.entries.len() > WARM_TREE_COUNT
            || self.entries.iter().map(|t| t.bytes).sum::<usize>() > WARM_TOTAL_BYTES
        {
            self.entries.remove(0);
        }
    }
    fn matching_ancestor(
        &mut self,
        target: &Path,
        folder: &Path,
        options: &ScanOptions,
    ) -> Option<String> {
        self.prune();
        self.entries
            .iter()
            .filter_map(|snapshot| {
                let root = snapshot.tree.root?;
                let name = &snapshot.tree.items[root].name;
                let path = Path::new(name.as_ref());
                // Exact component containment, not a case-folded string
                // prefix. Never borrow an observation across UNC shares.
                (target.starts_with(path)
                    && snapshot.key == folder_tree::cache_file(folder, path, None, options))
                .then_some(name)
            })
            .max_by_key(|name| Path::new(name.as_ref()).components().count())
            .map(|name| name.to_string())
    }
    fn take(&mut self, key: &Path) -> Option<WarmTree> {
        self.prune();
        let index = self.entries.iter().position(|t| t.key == key)?;
        Some(self.entries.remove(index))
    }
    fn flush_unsaved(&mut self, writer: &TreeWriter, deadline: Instant) {
        // A full queue may have rejected the latest close/drive-switch
        // snapshot. Drain accepted writes before retrying retained data.
        if !writer.flush(deadline.saturating_duration_since(Instant::now())) {
            return;
        }
        let mut order: Vec<_> = (0..self.entries.len()).collect();
        order.sort_unstable_by_key(|&i| std::cmp::Reverse(self.entries[i].at));
        let mut seen = HashSet::new();
        for index in order {
            let snapshot = &mut self.entries[index];
            // Select the newest snapshot even when it was already saved.
            // Retrying an older same-file entry could otherwise overwrite it.
            if !seen.insert(snapshot.file.clone())
                || !snapshot.dirty
                || snapshot
                    .saved
                    .as_ref()
                    .is_some_and(|saved| saved.load(Ordering::Acquire))
            {
                continue;
            }
            if Instant::now() >= deadline {
                return;
            }
            let saved = snapshot
                .saved
                .get_or_insert_with(|| Arc::new(AtomicBool::new(false)))
                .clone();
            let Some(folder) = snapshot.file.parent().map(Path::to_path_buf) else {
                continue;
            };
            let job = TreeWrite {
                folder,
                file: snapshot.file.clone(),
                tree: Arc::clone(&snapshot.tree),
                saved: saved.clone(),
                bytes: snapshot.bytes,
                partial: snapshot.partial.clone(),
                options: snapshot.options.clone(),
                persistent: snapshot.persistent.clone(),
            };
            if Instant::now() >= deadline || !writer.enqueue(job) {
                return;
            }
            // One shared deadline covers every retry. Cache I/O remains
            // on the ordered worker, including the final shutdown write.
            if !writer.flush(deadline.saturating_duration_since(Instant::now())) {
                return;
            }
            if saved.load(Ordering::Acquire) {
                snapshot.dirty = false;
            }
        }
    }
}
fn observation_ttl(path: &Path) -> Duration {
    if native::direct_disk_hint(path) {
        return Duration::from_secs(5);
    }
    let text = path.to_string_lossy().to_ascii_lowercase();
    if text.starts_with(r"\\wsl.localhost\") || text.starts_with(r"\\wsl$\") {
        Duration::from_secs(30)
    } else {
        Duration::from_secs(60)
    }
}
fn fresh(observed: &Observations, path: &Path) -> bool {
    observed
        .get(path)
        .is_some_and(|at| at.elapsed() < observation_ttl(path))
}
fn observe(observed: &mut Observations, path: PathBuf, at: Instant) {
    observed.insert(path, at);
    if observed.len() > OBSERVATION_COUNT {
        while observed.len() > OBSERVATION_COUNT {
            let oldest = observed
                .iter()
                .min_by(|(ap, at), (bp, bt)| at.cmp(bt).then_with(|| ap.cmp(bp)))
                .map(|(p, _)| p.clone());
            if let Some(path) = oldest {
                observed.remove(&path);
            } else {
                break;
            }
        }
    }
}
fn restored_observations(state: &PersistentState, target: &Path, at: Instant) -> Observations {
    let mut observed = Observations::with_capacity(OBSERVATION_COUNT.min(state.stamps.len()));
    for path in target.ancestors().take(OBSERVATION_COUNT) {
        if state.stamps.contains_key(path) {
            observed.insert(path.to_owned(), at);
        }
    }
    for path in state.stamps.keys() {
        if observed.len() >= OBSERVATION_COUNT {
            break;
        }
        observed.entry(path.to_owned()).or_insert(at);
    }
    observed
}
struct BranchObservation {
    path: PathBuf,
    names: Vec<String>,
    at: Instant,
    stamp: Option<folder_snapshot::Stamp>,
}
struct PathValidation {
    cancel: Arc<AtomicBool>,
    receiver: mpsc::Receiver<Vec<BranchObservation>>,
    target: String,
    shown: String,
    priority: bool,
}
impl Drop for PathValidation {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
// Slow provider calls cannot be interrupted inside the kernel. Limit
// automatic one-shot readers even across closed/reopened F10 windows.
static SCAN_READERS: AtomicUsize = AtomicUsize::new(0);
struct ScanReader;
impl ScanReader {
    fn acquire() -> Option<Self> {
        SCAN_READERS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < 4).then_some(n + 1)
            })
            .ok()?;
        Some(Self)
    }
}
impl Drop for ScanReader {
    fn drop(&mut self) {
        SCAN_READERS.fetch_sub(1, Ordering::AcqRel);
    }
}
static AUTOMATIC_READERS: AtomicUsize = AtomicUsize::new(0);
struct AutomaticReader;
impl AutomaticReader {
    fn acquire() -> Option<Self> {
        AUTOMATIC_READERS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < 4).then_some(n + 1)
            })
            .ok()?;
        Some(Self)
    }
}
impl Drop for AutomaticReader {
    fn drop(&mut self) {
        AUTOMATIC_READERS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn path_queries(root: &Path, target: &Path, observed: &Observations) -> Vec<PathBuf> {
    let mut chain = Vec::new();
    for path in target.ancestors() {
        chain.push(path.to_owned());
        if path
            .to_string_lossy()
            .trim_end_matches('\\')
            .eq_ignore_ascii_case(root.to_string_lossy().trim_end_matches('\\'))
        {
            chain.reverse();
            chain.retain(|p| !fresh(observed, p));
            return chain;
        }
    }
    Vec::new()
}

/// One ordered bounded queue per app; partial and complete coverage share
/// the same writer so a slower earlier save cannot overwrite a newer one.
struct TreeWrite {
    folder: PathBuf,
    file: PathBuf,
    tree: Arc<Tree>,
    saved: Arc<AtomicBool>,
    bytes: usize,
    partial: Option<CoverageSet>,
    options: ScanOptions,
    persistent: PersistentState,
}
fn write_tree_cache(
    tree: &Tree,
    partial: Option<&CoverageSet>,
    persistent: &PersistentState,
    options: &ScanOptions,
    folder: &Path,
    file: &Path,
) -> bool {
    write_tree_cache_inner(tree, partial, persistent, options, folder, file, None)
}
fn write_tree_cache_inner(
    tree: &Tree,
    partial: Option<&CoverageSet>,
    persistent: &PersistentState,
    options: &ScanOptions,
    folder: &Path,
    file: &Path,
    encoder: Option<&mut folder_snapshot::SaveEncoder>,
) -> bool {
    let coverage = if let Some(encoder) = encoder {
        folder_snapshot::save_reusing(tree, partial, persistent, options, file, encoder)
    } else {
        folder_snapshot::save(tree, partial, persistent, options, file)
    }
    .is_ok();
    // Large v5 snapshots contain the complete topology. Rewriting the
    // redundant UTF-16 .xcd file would defeat changed-block persistence.
    // Retain any old legacy snapshot for compatibility until cache pruning.
    let complete = partial.is_some()
        || (coverage && folder_snapshot::uses_segmented(file))
        || (coverage && folder_tree::save_file(tree, file).is_ok());
    if complete && coverage {
        folder_tree::prune_cache(folder, file);
        folder_snapshot::prune(folder, &folder_snapshot::file(file));
    }
    complete && coverage
}
#[derive(Clone)]
pub(super) struct TreeWriter {
    tx: mpsc::SyncSender<TreeWrite>,
    pending: Arc<AtomicUsize>,
}
impl TreeWriter {
    pub(super) fn start() -> Option<Self> {
        let (tx, rx) = mpsc::sync_channel::<TreeWrite>(2);
        let pending = Arc::new(AtomicUsize::new(0));
        let worker_pending = pending.clone();
        thread::Builder::new()
            .name("ndr-f10-cache-writer".into())
            .spawn(move || {
                let mut encoder = folder_snapshot::SaveEncoder::default();
                while let Ok(job) = rx.recv() {
                    if write_tree_cache_inner(
                        &job.tree,
                        job.partial.as_ref(),
                        &job.persistent,
                        &job.options,
                        &job.folder,
                        &job.file,
                        Some(&mut encoder),
                    ) {
                        job.saved.store(true, Ordering::Release);
                    }
                    worker_pending.fetch_sub(job.bytes, Ordering::AcqRel);
                }
            })
            .ok()?;
        Some(Self { tx, pending })
    }
    fn flush(&self, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        while self.pending.load(Ordering::Acquire) > 0 {
            if Instant::now() >= until {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        true
    }
    fn enqueue(&self, mut job: TreeWrite) -> bool {
        job.bytes = job.bytes.max(1);
        let bytes = job.bytes;
        if self
            .pending
            .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                let total = old.checked_add(bytes)?;
                (old == 0 || total <= 32 * 1024 * 1024).then_some(total)
            })
            .is_err()
        {
            return false;
        }
        if self.tx.try_send(job).is_err() {
            self.pending.fetch_sub(bytes, Ordering::AcqRel);
            false
        } else {
            true
        }
    }
}

const AUTO_BRANCH_LIMIT: usize = 48;
const AUTO_DIRTY_LIMIT: usize = 256;
const AUTO_READ_BATCH: usize = 8;
const AUTO_DEBOUNCE: Duration = Duration::from_millis(120);
#[derive(Default)]
struct ChangeInbox {
    parents: HashSet<PathBuf>,
    resync: bool,
    wake_pending: bool,
}
impl ChangeInbox {
    fn add(&mut self, batch: ndr::listing_cache::TreeChanges) {
        use ndr::listing_cache::TreeChanges;
        if self.resync {
            return;
        }
        match batch {
            TreeChanges::Resync => self.resync = true,
            TreeChanges::Parents(parents) => {
                self.parents.extend(parents);
                if self.parents.len() > AUTO_DIRTY_LIMIT {
                    self.resync = true;
                }
            }
        }
        if self.resync {
            self.parents.clear();
        }
    }
}
// Watch handles have a separate global budget. Parked observers must
// never consume the slots for visible directory reads or path validation.
static MONITOR_READERS: AtomicUsize = AtomicUsize::new(0);
struct MonitorReader;
impl MonitorReader {
    fn acquire() -> Option<Self> {
        MONITOR_READERS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < PARKED_WATCH_COUNT + 1).then_some(n + 1)
            })
            .ok()?;
        Some(Self)
    }
}
impl Drop for MonitorReader {
    fn drop(&mut self) {
        MONITOR_READERS.fetch_sub(1, Ordering::AcqRel);
    }
}
struct BranchWatch {
    root: PathBuf,
    stop: Arc<AtomicBool>,
    inbox: Arc<Mutex<ChangeInbox>>,
    ready: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    parked_until: Arc<Mutex<Option<Instant>>>,
}
impl BranchWatch {
    fn take_changes(&self) -> Option<ChangeInbox> {
        self.inbox.lock().ok().map(|mut m| std::mem::take(&mut *m))
    }
    fn park(&self) -> bool {
        if !self.ready.load(Ordering::Acquire) || self.finished.load(Ordering::Acquire) {
            return false;
        }
        self.parked_until.lock().is_ok_and(|mut at| {
            *at = Some(Instant::now() + PARKED_WATCH_AGE);
            true
        })
    }
    fn resume(&self) -> bool {
        if !self.ready.load(Ordering::Acquire) || self.finished.load(Ordering::Acquire) {
            return false;
        }
        self.parked_until.lock().is_ok_and(|mut at| {
            if at.is_some_and(|at| at <= Instant::now()) {
                return false;
            }
            *at = None;
            true
        })
    }
}
impl Drop for BranchWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
struct ParkedRefresh {
    monitor: Option<BranchWatch>,
    dirty: std::collections::VecDeque<PathBuf>,
    resync: bool,
}
impl ParkedRefresh {
    fn drain_monitor(&mut self) {
        let Some(monitor) = self.monitor.as_ref() else {
            return;
        };
        let Some(batch) = monitor.take_changes() else {
            self.resync = true;
            return;
        };
        self.resync |= batch.resync;
        for relative in batch.parents {
            let path = monitor.root.join(relative);
            if self.dirty.contains(&path) {
                continue;
            }
            if self.dirty.len() >= AUTO_DIRTY_LIMIT {
                self.resync = true;
                break;
            }
            self.dirty.push_back(path);
        }
    }
    fn retire_monitor(&mut self) {
        if let Some(monitor) = self.monitor.as_ref() {
            monitor.stop.store(true, Ordering::Relaxed);
        }
        self.drain_monitor();
        self.monitor = None;
        self.resync = true;
    }
}
struct AutoRead {
    cancel: Arc<AtomicBool>,
    receiver: mpsc::Receiver<Vec<BranchObservation>>,
    paths: Vec<PathBuf>,
}
impl Drop for AutoRead {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
#[derive(Clone, Copy, Debug)]
struct BranchRetry {
    failures: u8,
    due: Option<Instant>,
}
#[derive(Default)]
struct AutoRefresh {
    monitor: Option<BranchWatch>,
    read: Option<AutoRead>,
    recursive: HashSet<PathBuf>,
    // Failed enumeration is not evidence of deletion. Retry individual
    // paths with bounded backoff instead of losing them until a full scan.
    retry: HashMap<PathBuf, BranchRetry>,
    finishing_complete: bool,
    // One bounded dirty queue, plus a replaceable viewport queue. Rapid
    // scrolling never queues a recursive disk traversal.
    dirty: std::collections::VecDeque<PathBuf>,
    visible: std::collections::VecDeque<PathBuf>,
    demand: Vec<PathBuf>,
    view: Option<(Option<usize>, usize, usize, usize, usize, usize)>,
    view_due: Option<Instant>,
    next_audit: Option<Instant>,
    next_read: Option<Instant>,
    watch_retry: Option<Instant>,
    continuous_warm: bool,
}
impl AutoRefresh {
    fn queue_dirty(&mut self, path: PathBuf) -> bool {
        if self.dirty.contains(&path) {
            return true;
        }
        if self.dirty.len() >= AUTO_DIRTY_LIMIT {
            // Retain already queued notifications and recursive work. An
            // overflow schedules a bounded working-view audit, not a full
            // scan and not the loss of every earlier pending change.
            self.visible = self.demand.iter().cloned().collect();
            self.view_due = Some(Instant::now() + AUTO_DEBOUNCE);
            self.next_audit = Some(Instant::now());
            if let Some(retry) = self.retry.get_mut(&path) {
                retry.due = Some(Instant::now() + Duration::from_secs(1));
            }
            return false;
        }
        self.dirty.push_back(path);
        true
    }
    fn note_failure(&mut self, path: PathBuf, now: Instant) -> bool {
        if self.retry.len() >= AUTO_DIRTY_LIMIT && !self.retry.contains_key(&path) {
            return false;
        }
        let entry = self.retry.entry(path).or_insert(BranchRetry {
            failures: 0,
            due: None,
        });
        entry.failures = entry.failures.saturating_add(1);
        let seconds = (1u64 << u32::from(entry.failures.saturating_sub(1).min(5))).min(30);
        entry.due = Some(now + Duration::from_secs(seconds));
        entry.failures == 1
    }
    fn due_retries(&self, now: Instant) -> Vec<PathBuf> {
        self.retry
            .iter()
            .filter(|(_, r)| r.due.is_some_and(|due| due <= now))
            .map(|(p, _)| p.clone())
            .collect()
    }
    fn next_retry(&self) -> Option<Instant> {
        self.retry.values().filter_map(|r| r.due).min()
    }
    fn cancel_read(&mut self) {
        if let Some(read) = self.read.take() {
            for path in &read.paths {
                self.queue_dirty(path.clone());
            }
        }
    }
    fn invalidate_view(&mut self) {
        self.view = None;
    }
    fn park(&mut self) -> ParkedRefresh {
        self.cancel_read();
        // A parked view retains pending paths, but reopens with a fresh
        // provider session rather than inheriting its retry delay.
        let mut overflow = false;
        for path in std::mem::take(&mut self.retry).into_keys() {
            overflow |= !self.queue_dirty(path);
        }
        let monitor = self.monitor.take();
        let dirty = std::mem::take(&mut self.dirty);
        let resync = monitor.is_none() || overflow;
        let mut parked = ParkedRefresh {
            monitor,
            dirty,
            resync,
        };
        if parked.monitor.as_ref().is_some_and(|m| !m.park()) {
            parked.retire_monitor();
        }
        parked
    }
    fn restore(&mut self, mut parked: ParkedRefresh, observed: &mut Observations) {
        if parked.monitor.as_ref().is_some_and(BranchWatch::resume) {
            parked.drain_monitor();
            self.monitor = parked.monitor.take();
            self.watch_retry = None;
        } else {
            parked.retire_monitor();
        }
        for path in parked.dirty {
            observed.remove(&path);
            self.queue_dirty(path);
        }
        self.continuous_warm = self.monitor.is_some() && !parked.resync;
        self.invalidate_view();
        if parked.resync {
            self.next_audit = Some(Instant::now());
        }
    }
    fn start_monitor(&mut self, root: &Path, ctx: &egui::Context) {
        let now = Instant::now();
        if self
            .monitor
            .as_ref()
            .is_some_and(|m| m.finished.load(Ordering::Acquire))
        {
            if let Some(monitor) = self.monitor.take() {
                if let Some(batch) = monitor.take_changes() {
                    for relative in batch.parents {
                        self.queue_dirty(monitor.root.join(relative));
                    }
                }
            }
            self.continuous_warm = false;
            self.watch_retry = Some(now + Duration::from_secs(30));
            self.next_audit = Some(now);
        }
        if self.monitor.is_some() || self.watch_retry.is_some_and(|at| now < at) {
            return;
        }
        // QueryDosDevice is a local namespace hint, not a remote round trip.
        // The worker still proves fixed-volume support and path safety.
        if !native::direct_disk_hint(root) {
            self.watch_retry = Some(now + Duration::from_secs(60));
            return;
        }
        let Some(slot) = MonitorReader::acquire() else {
            self.watch_retry = Some(now + Duration::from_secs(1));
            ctx.request_repaint_after(Duration::from_secs(1));
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        let inbox = Arc::new(Mutex::new(ChangeInbox::default()));
        let finished = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let (flag, mailbox, done, armed) =
            (stop.clone(), inbox.clone(), finished.clone(), ready.clone());
        let parked_until = Arc::new(Mutex::new(None::<Instant>));
        let parked = parked_until.clone();
        let root = root.to_owned();
        let owned_root = root.clone();
        let wake = ctx.clone();
        let worker = thread::Builder::new()
            .name("ndr-f10-subtree-watch".into())
            .spawn(move || {
                let _slot = slot;
                let identity = native::folder_size_identity(&root);
                if let Some(mut watch) = identity
                    .and_then(|_| ndr::listing_cache::TreeChangeWatch::open(&root))
                    .filter(|_| native::folder_size_identity(&root) == identity)
                {
                    // Arm before revalidating the view. Retain actual path
                    // events arriving during the initial scan, too.
                    armed.store(true, Ordering::Release);
                    wake.request_repaint();
                    let mut last_wake = Instant::now() - AUTO_DEBOUNCE;
                    let mut identity_check = Instant::now();
                    while !flag.load(Ordering::Relaxed) {
                        let until = parked.lock().ok().and_then(|at| *at);
                        if until.is_some_and(|at| at <= Instant::now()) {
                            break;
                        }
                        let Some(signalled) =
                            watch.wait_signalled(if until.is_some() { 500 } else { 150 })
                        else {
                            break;
                        };
                        if identity_check.elapsed() >= Duration::from_secs(30) {
                            if native::folder_size_identity(&root) != identity {
                                break;
                            }
                            identity_check = Instant::now();
                        }
                        if signalled {
                            match watch.poll() {
                                Ok(Some(batch)) => {
                                    if let Ok(mut m) = mailbox.lock() {
                                        m.add(batch);
                                    }
                                }
                                Ok(None) => {}
                                Err(()) => break,
                            }
                        }
                        let is_parked = parked.lock().is_ok_and(|at| at.is_some());
                        // A closed dialog receives no repaint requests or
                        // filesystem enumerations. An overflowed parked watch
                        // is no longer useful; fall back to the bounded audit.
                        if is_parked && mailbox.lock().is_ok_and(|m| m.resync) {
                            break;
                        }
                        if !is_parked && last_wake.elapsed() >= AUTO_DEBOUNCE {
                            let notify = mailbox.lock().is_ok_and(|mut m| {
                                if m.wake_pending || (!m.resync && m.parents.is_empty()) {
                                    return false;
                                }
                                m.wake_pending = true;
                                true
                            });
                            if notify {
                                wake.request_repaint();
                                last_wake = Instant::now();
                            }
                        }
                    }
                }
                armed.store(false, Ordering::Release);
                done.store(true, Ordering::Release);
                if parked.lock().is_ok_and(|at| at.is_none()) {
                    wake.request_repaint();
                }
            });
        if worker.is_ok() {
            self.monitor = Some(BranchWatch {
                root: owned_root,
                stop,
                inbox,
                ready,
                finished,
                parked_until,
            });
        } else {
            self.watch_retry = Some(now + Duration::from_secs(30));
        }
    }
}

enum AfterFullScan {
    /// Finish the unread portion of the tree's configured coverage.
    CompleteCoverage,
    Expand(String),
    ExpandAll,
    Levels(String, usize),
    Find,
}

pub(super) struct FolderTreeForm {
    pub tree: Tree,
    /// Current drive root ("C:\", +0x340).
    pub drive: String,
    /// pDrives buttons: (root, name).
    pub drives: Vec<(PathBuf, String)>,
    pub focused: Option<usize>,
    pub top_row: usize,
    pub scroll_x: f32,
    pub address: String,
    /// Quick-find text (+0x2f8).
    pub find: String,
    // Quick find owns a stable view until the user leaves it. A missing
    // prefix may complete lazy coverage once, after input becomes quiet.
    find_due: Option<Instant>,
    find_missing: bool,
    find_include_current: bool,
    find_attempted: bool,
    find_ime_base: Option<String>,
    find_work: Option<folder_tree::PrefixSearch>,
    /// The opened folder per drive (+0x348, red text).
    pub opened: Vec<String>,
    pub scan: Option<TreeScan>,
    queued_refresh: RefreshQueue,
    // Parent-owned feedback, including when the search overlay is open.
    manual_refresh: Option<ManualRefresh>,
    pub options: ScanOptions,
    pub column: f32,
    pub(super) font_size: f32,
    pub(super) font_style: u8,
    pub show_icon: bool,
    pub tree_folder: PathBuf,
    cache_file: Option<PathBuf>,
    warm: WarmTrees,
    observed: Observations,
    validation: Option<PathValidation>,
    retry_validation: Option<(String, String, bool)>,
    writer: Option<TreeWriter>,
    listing_cache: Option<Arc<ndr::listing_cache::ListingCache>>,
    auto: AutoRefresh,
    // None is a complete configured-depth tree; Some tracks exactly
    // enumerated parents in a demand-loaded tree. Item IDs remain stable
    // until a complete replacement (partial snapshots are not compacted).
    partial: Option<CoverageSet>,
    persistent: PersistentState,
    defer_cold_scan: bool,
    expand_on_open: bool,
    preserve_initial_view: bool,
    // A decoded disk snapshot may be shown before its filesystem audit.
    // It remains a presentation hint until reconciliation commits it.
    disk_hint: bool,
    restoring_disk: bool,
    pub(super) main_window: bool,
    after_full: Option<AfterFullScan>,
    pub(super) changed_branches: Vec<PathBuf>,
    wake: Option<egui::Context>,
    save_state: bool,
    reveal_focus: bool,
    pub dirty: bool,
    /// Keyboard focus on the list (tree). false when the path field is clicked.
    pub tree_focus: bool,
    pub first_frame: bool,
    /// Number of visible rows from the last frame (+0x2d8).
    pub rows_visible: usize,
    /// Tree root of the path (drive root, SystemHooks.tree_root). Tests use a fake root.
    pub root_of: fn(&str) -> String,
    /// pmFavorites (FUN_004259e0): non-empty favorite fields (index, name, path). Index 0~9 = Shift+F1~F10, 10~19 = Shift+Ctrl+F1~F10.
    pub favorites: Vec<(usize, String, String)>,
    /// The tbFavorites dropdown (F11) is open.
    pub favorites_open: bool,
    /// TfSearchFolder (Ctrl+F, tbSearchClick 0x42621c).
    pub search: Option<SearchFolder>,
    closed_name_index: Option<Arc<folder_tree::NameIndexJob>>,
    /// First visible drive; independent of the selected drive and local to
    /// this dialog rather than a context-wide persisted scroll offset.
    pub top_drive: usize,
    /// TNXFolderTreeView ImageList (+0x2f4): the shell folder icon (index 0) and the pDrives drive-button images (SHGetFileInfoW). Filled when the window is first drawn.
    pub folder_icon: Option<egui::TextureHandle>,
    pub drive_icons: Vec<Option<egui::TextureHandle>>,
}

/// Original TfSearchFolder layout; live filtering replaces a blocking
/// whole-tree search on the GUI thread. Work is scoped to this dialog.
#[derive(Clone, Debug)]
enum SearchCandidates {
    Tree(Option<usize>),
    Matches {
        ids: Vec<usize>,
        next: usize,
    },
    Indexed {
        index: Arc<folder_tree::NameIndex>,
        bucket: usize,
        next: usize,
    },
}
impl SearchCandidates {
    fn take(&mut self, tree: &Tree) -> Option<usize> {
        match self {
            Self::Tree(at) => {
                let i = (*at)?;
                *at = tree.next_any(i);
                Some(i)
            }
            Self::Matches { ids, next } => {
                let i = *ids.get(*next)?;
                *next += 1;
                Some(i)
            }
            Self::Indexed {
                index,
                bucket,
                next,
            } => {
                let i = index.candidate(*bucket, *next)?;
                *next += 1;
                Some(i)
            }
        }
    }
    fn exhausted(&self) -> bool {
        match self {
            Self::Tree(at) => at.is_none(),
            Self::Matches { ids, next } => *next >= ids.len(),
            Self::Indexed {
                index,
                bucket,
                next,
            } => *next >= index.candidate_count(*bucket),
        }
    }
}
#[derive(Clone, Debug)]
struct SearchWork {
    candidates: SearchCandidates,
    terms: Vec<String>,
    path_mode: bool,
    path: PathBuf,
    ancestors: Vec<usize>,
    previous_path_item: Option<usize>,
    ascii_lower: String,
}
impl SearchWork {
    fn write_path(&mut self, tree: &Tree, i: usize) {
        if self.path_mode && matches!(self.candidates, SearchCandidates::Tree(_)) {
            if let Some(previous) = self
                .previous_path_item
                .filter(|&previous| tree.next_any(previous) == Some(i))
            {
                let old = tree.items[previous].level;
                let new = tree.items[i].level;
                let mut reusable = true;
                if new <= old {
                    for _ in new..=old {
                        reusable &= self.path.pop();
                    }
                }
                if reusable {
                    self.path.push(tree.items[i].name.as_ref());
                    self.previous_path_item = Some(i);
                    return;
                }
            }
        }
        tree.write_full_path(i, &mut self.path, &mut self.ancestors);
        self.previous_path_item = Some(i);
    }
}
fn path_query(query: &str) -> bool {
    query.contains('\\') || query.split_whitespace().nth(1).is_some()
}
fn normalized_query(query: &str) -> String {
    query.trim().replace('/', "\\").to_lowercase()
}
const QUICK_FIND_SETTLE: Duration = Duration::from_millis(450);
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(80);
// Leave a margin for scheduling and result-row formatting. OS preemption
// can still exceed the wall-clock budget, so this is cooperative only.
const SEARCH_FRAME_BUDGET: Duration = Duration::from_micros(2400);
const SEARCH_FRAME_NODES: usize = 4096;
// The popup searches an immutable model. Bound elapsed time as before,
// but avoid imposing a 4096-item-per-refresh-rate ceiling on cheap names.
const SEARCH_DIALOG_NODES: usize = 32_768;
const SEARCH_DIALOG_BUDGET: Duration = Duration::from_millis(5);

#[derive(Clone, Debug, Default)]
pub(super) struct SearchFolder {
    pub query: String,
    pub results: Vec<String>,
    pub selected: Option<usize>,
    /// Scrolling the list must not change the item that Enter accepts.
    pub top_result: usize,
    pub list_focus: bool,
    pub first_frame: bool,
    active_query: String,
    work: Option<SearchWork>,
    due: Option<Instant>,
    matches: Vec<usize>,
    focus_when_ready: bool,
    model_changed: bool,
    name_index: Option<Arc<folder_tree::NameIndexJob>>,
}
impl SearchFolder {
    pub(super) fn with_query(query: String) -> Self {
        Self {
            query,
            ..Default::default()
        }
    }
    fn schedule(&mut self, tree: &Tree, now: Instant, immediate: bool) {
        let query = normalized_query(&self.query);
        let mut model_changed = std::mem::take(&mut self.model_changed);
        let stale = self
            .name_index
            .as_ref()
            .is_some_and(|job| !job.matches_model(tree));
        if stale {
            // Defensive admission: even if a caller replaced the model
            // without explicitly invalidating search, stale candidate IDs
            // must never survive the same-query early return.
            self.invalidate_model();
            self.model_changed = false;
            model_changed = true;
            let previous = self.name_index.take();
            if query.len() >= 3 && !path_query(&query) {
                self.name_index =
                    folder_tree::NameIndexJob::start_reusing(tree, previous.as_deref());
            }
        }
        if self.name_index.is_none() && query.len() >= 3 && !path_query(&query) {
            self.name_index = folder_tree::NameIndexJob::start_reusing(tree, None);
        }
        if query == self.active_query {
            if immediate {
                if self.work.is_some() {
                    self.due = Some(now);
                }
                self.focus_when_ready = true;
            }
            return;
        }
        let narrow = self.work.is_none()
            && !self.active_query.is_empty()
            && !path_query(&self.active_query)
            && !path_query(&query)
            && query.starts_with(&self.active_query);
        let old_matches = std::mem::take(&mut self.matches);
        self.results.clear();
        self.selected = None;
        self.top_result = 0;
        self.list_focus = false;
        self.active_query = query;
        self.focus_when_ready = immediate;
        if self.active_query.is_empty() {
            self.work = None;
            self.due = None;
            return;
        }
        let path_mode = path_query(&self.active_query);
        let terms = if path_mode {
            self.active_query
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        } else {
            vec![self.active_query.clone()]
        };
        let indexed = if path_mode || narrow {
            None
        } else {
            self.name_index
                .as_ref()
                .and_then(|job| job.ready(tree))
                .and_then(|index| {
                    let bucket = index.candidate_bucket(&self.active_query)?;
                    Some(SearchCandidates::Indexed {
                        index,
                        bucket,
                        next: 0,
                    })
                })
        };
        let candidates = if narrow {
            SearchCandidates::Matches {
                ids: old_matches,
                next: 0,
            }
        } else {
            indexed.unwrap_or(SearchCandidates::Tree(tree.root))
        };
        self.work = Some(SearchWork {
            candidates,
            terms,
            path_mode,
            path: PathBuf::new(),
            ancestors: Vec::new(),
            previous_path_item: None,
            ascii_lower: String::new(),
        });
        // A committed tree update is not a typing event. Reapply the
        // current query immediately, still using the bounded frame budget.
        self.due = Some(
            now + if immediate || model_changed {
                Duration::ZERO
            } else {
                SEARCH_DEBOUNCE
            },
        );
    }
    /// Incrementally search a stable tree. Bound both node count and
    /// elapsed time, checking the timer in small groups of nodes. Never
    /// keep a copy of the whole tree or perform filesystem I/O here.
    fn advance(&mut self, tree: &Tree, now: Instant, limit: usize, budget: Duration) -> usize {
        if self.due.is_some_and(|at| at > now) {
            return 0;
        }
        self.due = None;
        let Some(work) = self.work.as_mut() else {
            return 0;
        };
        let started = Instant::now();
        let mut visited = 0;
        while visited < limit {
            let Some(i) = work.candidates.take(tree) else {
                break;
            };
            visited += 1;
            if tree.is_live(i) {
                let name = &tree.items[i].name;
                let matched = if work.path_mode {
                    work.write_path(tree, i);
                    let full = work.path.to_string_lossy();
                    if full.is_ascii() {
                        work.ascii_lower.clear();
                        work.ascii_lower.push_str(&full);
                        work.ascii_lower.make_ascii_lowercase();
                        work.terms
                            .iter()
                            .all(|term| work.ascii_lower.contains(term))
                    } else {
                        // str::to_lowercase preserves context-sensitive Unicode casing.
                        let lower = full.to_lowercase();
                        work.terms.iter().all(|term| lower.contains(term))
                    }
                } else {
                    let needle = &work.terms[0];
                    if name.is_ascii() && needle.is_ascii() {
                        if !name.bytes().any(|b| b.is_ascii_uppercase()) {
                            name.contains(needle)
                        } else {
                            work.ascii_lower.clear();
                            work.ascii_lower.push_str(name);
                            work.ascii_lower.make_ascii_lowercase();
                            work.ascii_lower.contains(needle)
                        }
                    } else {
                        name.to_lowercase().contains(needle)
                    }
                };
                if matched {
                    self.matches.push(i);
                    if !work.path_mode {
                        work.write_path(tree, i);
                    }
                    self.results.push(work.path.to_string_lossy().into_owned());
                    if self.selected.is_none() {
                        self.selected = Some(0);
                    }
                }
            }
            if visited % 8 == 0 && started.elapsed() >= budget {
                break;
            }
        }
        if work.candidates.exhausted() {
            self.work = None;
        }
        visited
    }
    fn invalidate_model(&mut self) {
        // Node IDs and matches belong to the previous immutable model.
        // Keep the user's query, but never accept a stale row index.
        self.model_changed = true;
        // schedule() checks topology identity before reusing the index.
        self.active_query.clear();
        self.work = None;
        self.due = None;
        self.matches.clear();
        self.results.clear();
        self.selected = None;
        self.top_result = 0;
        self.list_focus = false;
    }
    fn pending(&self) -> bool {
        self.work.is_some()
    }
    /// Synchronous reference/diagnostic path used by layout fixtures.
    /// The interactive dialog always uses schedule + bounded advance.
    pub(super) fn run(&mut self, tree: &Tree) {
        self.active_query.clear();
        self.matches.clear();
        self.work = None;
        self.due = None;
        self.results.clear();
        self.selected = None;
        self.top_result = 0;
        self.list_focus = false;
        self.schedule(tree, Instant::now(), true);
        while self.pending() {
            self.advance(tree, Instant::now(), usize::MAX, Duration::MAX);
        }
        self.list_focus = !self.results.is_empty();
        self.focus_when_ready = false;
    }
}

/// Work the window hands off to App.
pub(super) enum FolderTreeAction {
    /// btnOkClick 0x424bf4 (cbAddress text)·TreeViewDblClick → FUN_00424a68(path).
    Accept(String),
    Cancel,
    /// miPropertiesClick 0x4253ac: ShowFileProperties(selected folder).
    Properties(String),
    /// miRenameClick 0x425e6c(F2, Alt+R).
    Rename,
    /// miCreateNewFolderClick 0x425b68(F7, Insert, Alt+K).
    NewFolder,
    /// FUN_004266ac: Del = delete immediately (no FOF_ALLOWUNDO), miDeleteClick(Alt+D, 0x426684) = recycle bin unless Shift is held.
    Delete {
        recycle: bool,
    },
    /// SpecialFolderClick·FUN_00425904(Ctrl+D/G/Q/S/O): Desktop, Documents, Pictures, Music, Videos.
    Special(&'static str),
    /// miShowHiddenFolderClick 0x4263e0: toggles the tshowhidden setting (+0x8c).
    ShowHidden(bool),
}

fn color_of(settings: &ndr::settings::Settings, key: &str) -> Color32 {
    let text = settings
        .flag("UseNexusFileColorMap", false)
        .then(|| {
            settings
                .values
                .get("NexusFileColorMapValues")
                .and_then(|m| m.get(key))
                .and_then(|v| v.as_str())
        })
        .flatten();
    let rgba = text
        .and_then(ndr::styles::parse_color)
        .or_else(|| {
            ndr::styles::theme_element_color(
                &settings.text("Theme", ndr::styles::DEFAULT_THEME),
                key,
            )
            .and_then(ndr::styles::parse_color)
        })
        .unwrap_or([0, 0, 0, 255]);
    Color32::from_rgb(rgba[0], rgba[1], rgba[2])
}

impl TreeColors {
    pub(super) fn read(settings: &ndr::settings::Settings) -> Self {
        let back = color_of(settings, "NXTBACK");
        let classic =
            ndr::styles::canonical_theme_name(&settings.text("Theme", ndr::styles::DEFAULT_THEME))
                == "Classic";
        let text = |key| {
            let c = color_of(settings, key);
            if classic {
                super::skin_pane::classic_text_color(c, back, 5.5)
            } else {
                c
            }
        };
        Self {
            back,
            line: color_of(settings, "NXTLINE"),
            fore: text("NXTFORE"),
            focused: text("NXTFOCUSED"),
            opened: text("NXTOPENED"),
            hint: text("NXTHINT"),
        }
    }
}

/// "C:\..." → "C:\".
pub(super) fn drive_root(path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    if chars.len() >= 2 && chars[1] == ':' {
        format!("{}:\\", chars[0].to_ascii_uppercase())
    } else {
        path.to_owned()
    }
}

impl FolderTreeForm {
    /// Original settings with NDR-owned cache storage in profile/cache/folder_tree.
    pub(super) fn new(
        settings: &ndr::settings::Settings,
        profile: &Path,
        drives: Vec<(PathBuf, String)>,
        opened: Vec<String>,
    ) -> Self {
        let mut excluded = settings.strings("FolderTreeExcludedPaths");
        if let Some(windows) = std::env::var_os("SystemRoot").map(PathBuf::from) {
            for name in ["winsxs", "assembly", "boot"] {
                excluded.push(windows.join(name).to_string_lossy().into_owned());
            }
        }
        let depth = settings
            .values
            .get("FolderTreeDepth")
            .and_then(|v| v.as_u64())
            .unwrap_or(10) as usize;
        Self {
            tree: Tree::default(),
            drive: String::new(),
            drives,
            focused: None,
            top_row: 0,
            scroll_x: 0.0,
            address: String::new(),
            find: String::new(),
            find_due: None,
            find_missing: false,
            find_include_current: true,
            find_attempted: false,
            find_ime_base: None,
            find_work: None,
            opened,
            scan: None,
            queued_refresh: RefreshQueue::default(),
            manual_refresh: None,
            options: ScanOptions {
                show_hidden: settings.flag("ShowHiddenFoldersInTree", false),
                excluded,
                max_level: Some(depth),
            },
            column: settings
                .values
                .get("FolderTreeItemWidth")
                .and_then(|v| v.as_f64())
                .unwrap_or(130.0) as f32,
            font_size: ndr::settings::font_layout_pixels(ndr::settings::tree_font_points(settings))
                as f32,
            font_style: (settings
                .values
                .get("FolderTreeFontStyle")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
                & 0x0F) as u8,
            show_icon: settings.flag("ShowFolderTreeIcons", true),
            tree_folder: profile.join("cache").join("folder_tree"),
            cache_file: None,
            warm: WarmTrees::default(),
            observed: Observations::new(),
            validation: None,
            retry_validation: None,
            writer: None,
            listing_cache: None,
            auto: AutoRefresh::default(),
            partial: None,
            persistent: PersistentState::default(),
            defer_cold_scan: true,
            expand_on_open: false,
            preserve_initial_view: false,
            disk_hint: false,
            restoring_disk: false,
            main_window: false,
            after_full: None,
            changed_branches: Vec::new(),
            wake: None,
            save_state: settings.flag("SaveFolderTreeState", false),
            reveal_focus: true,
            dirty: false,
            tree_focus: true,
            first_frame: true,
            rows_visible: 20,
            root_of: drive_root,
            favorites: vec![],
            favorites_open: false,
            search: None,
            closed_name_index: None,
            top_drive: 0,
            folder_icon: None,
            drive_icons: vec![],
        }
    }

    /// Persist exact versioned coverage inside the profile cache.
    #[cfg(test)]
    pub(super) fn save(&mut self) {
        if self.tree.is_empty() || !self.dirty || self.scan.is_some() {
            return;
        }
        let Some(file) = self.cache_file.as_ref() else {
            return;
        };
        if write_tree_cache(
            &self.tree,
            self.partial.as_ref(),
            &self.persistent,
            &self.options,
            &self.tree_folder,
            file,
        ) {
            self.dirty = false;
        }
    }

    fn warm_key(&self) -> PathBuf {
        folder_tree::cache_file(
            &self.tree_folder,
            Path::new(&self.drive),
            None,
            &self.options,
        )
    }
    fn make_warm(
        &mut self,
        saved: Option<Arc<AtomicBool>>,
        tree: Arc<Tree>,
        bytes: usize,
    ) -> Option<WarmTree> {
        let file = self.cache_file.clone()?;
        let parked = self.auto.park();
        self.auto = AutoRefresh::default();
        Some(WarmTree {
            file,
            key: self.warm_key(),
            tree,
            dirty: self.dirty,
            saved,
            at: Instant::now(),
            session: self.main_window,
            bytes,
            observed: std::mem::take(&mut self.observed),
            view: (self.address.clone(), self.top_row, self.scroll_x),
            parked: Some(parked),
            partial: self.partial.take(),
            persistent: std::mem::take(&mut self.persistent),
            options: self.options.clone(),
        })
    }
    #[cfg(test)]
    pub(super) fn take_warm(&mut self) -> Option<WarmTree> {
        let bytes = self
            .tree
            .estimated_bytes()
            .saturating_add(self.persistent.estimated_bytes())
            .saturating_add(
                self.partial
                    .as_ref()
                    .map_or(0, CoverageSet::estimated_bytes),
            );
        if self.scan.is_some()
            || self.tree.is_empty()
            || bytes > WARM_TREE_BYTES
            || self.cache_file.is_none()
        {
            return None;
        }
        let tree = Arc::new(std::mem::take(&mut self.tree));
        self.make_warm(None, tree, bytes)
    }

    /// Preserve the last complete snapshot when a refresh is cancelled.
    /// All cache writes are ordered and remain inside the NDR profile.
    pub(super) fn finish_tree(&mut self) -> Option<WarmTree> {
        self.clear_quick_find();
        self.cancel_validation();
        self.scan = None;
        self.queued_refresh = RefreshQueue::default();
        self.manual_refresh = None;
        self.after_full = None;
        if self.tree.is_empty() || self.cache_file.is_none() {
            self.auto = AutoRefresh::default();
            return None;
        }
        let file = self.cache_file.clone()?;
        let bytes = self
            .tree
            .estimated_bytes()
            .saturating_add(self.persistent.estimated_bytes())
            .saturating_add(
                self.partial
                    .as_ref()
                    .map_or(0, CoverageSet::estimated_bytes),
            );
        let tree = Arc::new(std::mem::take(&mut self.tree));
        let saved = Arc::new(AtomicBool::new(!self.dirty));
        if self.dirty {
            if let Some(writer) = self.writer.as_ref() {
                writer.enqueue(TreeWrite {
                    folder: self.tree_folder.clone(),
                    file: file.clone(),
                    tree: Arc::clone(&tree),
                    saved: saved.clone(),
                    bytes,
                    partial: self.partial.clone(),
                    options: self.options.clone(),
                    persistent: self.persistent.clone(),
                });
            } else if write_tree_cache(
                &tree,
                self.partial.as_ref(),
                &self.persistent,
                &self.options,
                &self.tree_folder,
                &file,
            ) {
                saved.store(true, Ordering::Release);
            }
        }
        if bytes > WARM_TREE_BYTES {
            self.auto = AutoRefresh::default();
            return None;
        }
        self.make_warm(Some(saved), tree, bytes)
    }
    fn stash_tree(&mut self) {
        if let Some(snapshot) = self.finish_tree() {
            self.warm.insert(snapshot);
        }
        self.observed.clear();
    }
    pub(super) fn finish_cache(&mut self) -> WarmTrees {
        self.stash_tree();
        std::mem::take(&mut self.warm)
    }

    /// Shell icon of the current drive.
    fn drive_icon(&self) -> Option<&egui::TextureHandle> {
        let n = self.drives.iter().position(|(r, _)| {
            (self.root_of)(&r.to_string_lossy()).eq_ignore_ascii_case(&self.drive)
        })?;
        self.drive_icons.get(n)?.as_ref()
    }

    fn opened_path(&self) -> Option<String> {
        self.opened
            .iter()
            .find(|p| (self.root_of)(p).eq_ignore_ascii_case(&self.drive))
            .cloned()
    }

    /// Load a matching warm/disk snapshot on the worker, or scan the drive.
    pub(super) fn set_drive(&mut self, root: &str) {
        self.set_drive_to(root, None);
    }
    fn set_drive_to(&mut self, root: &str, then_path: Option<String>) {
        let root = (self.root_of)(root);
        let candidate = Path::new(&root);
        let missing_letter = root.len() == 3
            && root.as_bytes()[1] == b':'
            && root.as_bytes()[2] == b'\\'
            && !self.drives.is_empty()
            && !self
                .drives
                .iter()
                .any(|(p, _)| p.to_string_lossy().eq_ignore_ascii_case(&root))
            && !native::direct_disk_hint(candidate);
        if root.eq_ignore_ascii_case(&self.drive)
            || root.is_empty()
            || missing_letter
            || (!candidate.is_absolute() && !candidate.is_dir())
        {
            return;
        }
        self.stash_tree();
        self.closed_name_index = None;
        self.drive = root.clone();
        self.preserve_initial_view = false;
        self.disk_hint = false;
        self.restoring_disk = false;
        // A keyboard/favorite drive change should reveal its drive button
        // on the next frame. The caller clamps this to the viewport.
        if let Some(i) = self
            .drives
            .iter()
            .position(|(p, _)| (self.root_of)(&p.to_string_lossy()).eq_ignore_ascii_case(&root))
        {
            self.top_drive = i;
        }
        self.tree = Tree::default();
        self.focused = None;
        self.top_row = 0;
        self.scroll_x = 0.0;
        self.clear_quick_find();
        self.cache_file = None;
        self.partial = None;
        self.persistent = PersistentState::default();
        self.dirty = false;
        let requested = then_path.or_else(|| self.opened_path());
        if self.main_window {
            self.address = requested.clone().unwrap_or_else(|| root.clone());
        }
        self.start_scan_cached(None, requested, true);
    }

    /// Refresh 0x7e9d94(part None) / PartRefresh 0x7ea044·SetPath scan (part Some): shows the TfTreeScan window and scans on a separate thread.
    fn start_scan(&mut self, part: Option<String>, then_path: Option<String>) {
        self.start_scan_cached(part, then_path, false);
    }

    fn start_scan_cached(
        &mut self,
        part: Option<String>,
        then_path: Option<String>,
        load_cached: bool,
    ) {
        self.clear_quick_find();
        let keep_live = self.main_window
            && !load_cached
            && part.is_none()
            && self.cache_file.is_some()
            && !self.tree.is_empty()
            && !self.disk_hint
            && self
                .manual_refresh
                .is_some_and(|r| r.kind == ManualRefreshKind::Full && r.finished.is_none());
        self.restoring_disk = self.disk_hint && part.is_none();
        self.after_full = None;
        if !keep_live {
            if let Some(search) = self.search.as_mut() {
                search.invalidate_model();
            }
        }
        if keep_live {
            // Preserve the armed notification inbox during a forced audit.
            self.auto.cancel_read();
        } else {
            self.auto = AutoRefresh::default();
        }
        self.cancel_validation();
        self.queued_refresh = RefreshQueue::default();
        if let Some(old) = self.scan.take() {
            old.cancel.store(true, Ordering::Relaxed);
        }
        self.observed.clear();
        let cancel = Arc::new(AtomicBool::new(false));
        let count = Arc::new(AtomicUsize::new(0));
        let current = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = mpsc::sync_channel(1);
        let (flag, counter, shown) = (cancel.clone(), count.clone(), current.clone());
        let mut options = self.options.clone();
        let root = PathBuf::from(&self.drive);
        let target = part.clone();
        let cache_folder = self.tree_folder.clone();
        let refresh_path = then_path.clone();
        let save_state = self.save_state;
        let early_main = self.main_window && load_cached && part.is_none();
        let expand_initial = load_cached && part.is_none() && self.expand_on_open && !save_state;
        let defer_cold = self.defer_cold_scan;
        let warm = if load_cached && part.is_none() {
            let key = self.warm_key();
            self.warm.take(&key)
        } else {
            None
        };
        let wake = self.wake.clone();
        let listing_cache = self.listing_cache.clone();
        if part.is_some() {
            // PartRefresh: +0x360 = 0 (no depth limit).
            options.max_level = None;
        }
        let work = Box::new(move || {
            let mut last_update = Instant::now() - Duration::from_millis(100);
            let mut progress = |path: &Path| {
                counter.fetch_add(1, Ordering::Relaxed);
                if last_update.elapsed() >= Duration::from_millis(50) {
                    if let Ok(mut text) = shown.try_lock() {
                        *text = path.to_string_lossy().into_owned();
                        last_update = Instant::now();
                    }
                }
            };
            if flag.load(Ordering::Relaxed) {
                return;
            }
            let result = match target {
                None => {
                    let serial = ndr::native::volume_serial(&root);
                    let file = folder_tree::cache_file(&cache_folder, &root, serial, &options);
                    let memory = warm.filter(|m| {
                        !m.expired()
                            && m.file == file
                            && !flag.load(Ordering::Relaxed)
                            && m.persistent
                                .matches_root(&root, m.at.elapsed() > PARKED_WATCH_AGE)
                    });
                    let from_memory = memory.is_some();
                    let session_view = memory.as_ref().is_some_and(|m| m.session);
                    let disk_first = early_main
                        && !from_memory
                        && native::direct_disk_hint(&root)
                        && folder_snapshot::has_file(&file);
                    // Only a cold open or a non-local provider needs the
                    // small verified path preview. A valid local disk cache
                    // is shown as a whole before enumerating directories.
                    let mut early = if early_main && !from_memory && !disk_first {
                        let selected = refresh_path.as_deref().map(Path::new).unwrap_or(&root);
                        let mut state = PersistentState::begin(&root, &flag);
                        folder_snapshot::preview_fresh(
                            &root,
                            selected,
                            &options,
                            &flag,
                            &mut state,
                            &mut progress,
                        )
                        .filter(|(_, known)| !known.is_empty())
                        .map(|(mut tree, known)| {
                            if expand_initial {
                                tree.expand_all();
                            }
                            (tree, known, state)
                        })
                    } else {
                        None
                    };
                    if let Some((tree, known, state)) = &early {
                        let selected = refresh_path.as_deref().map(Path::new).unwrap_or(&root);
                        let observed = restored_observations(state, selected, Instant::now());
                        if tx
                            .send(TreeLoad {
                                tree: tree.clone(),
                                refresh_unchanged: false,
                                file: None,
                                dirty: false,
                                cached: false,
                                preview: true,
                                observed,
                                view: None,
                                parked: None,
                                partial: Some(known.clone()),
                                persistent: state.clone(),
                            })
                            .is_err()
                        {
                            return;
                        }
                        if let Some(ctx) = &wake {
                            ctx.request_repaint();
                        }
                    }
                    if flag.load(Ordering::Relaxed) {
                        return;
                    }
                    let loaded = if let Some(m) = memory {
                        Some((
                            Arc::try_unwrap(m.tree).unwrap_or_else(|tree| (*tree).clone()),
                            m.dirty && !m.saved.as_ref().is_some_and(|s| s.load(Ordering::Acquire)),
                            m.observed,
                            Some((
                                m.view.0,
                                m.view.1,
                                m.view.2,
                                m.at.elapsed() > PARKED_WATCH_AGE,
                            )),
                            m.parked,
                            m.partial,
                            m.persistent,
                        ))
                    } else {
                        if load_cached {
                            // A generation-bound offset index can render the
                            // current path before decoding unrelated branches.
                            // It has exactly the existing disk-hint safety
                            // status; never persist or authorize I/O from it.
                            if disk_first {
                                let target =
                                    refresh_path.as_deref().map(Path::new).unwrap_or(&root);
                                if let Some(tree) = folder_snapshot::cached_path_preview(
                                    &file, &root, target, &options, &flag,
                                ) {
                                    if tx
                                        .send(TreeLoad {
                                            tree,
                                            refresh_unchanged: false,
                                            file: None,
                                            dirty: false,
                                            cached: true,
                                            preview: true,
                                            observed: Observations::new(),
                                            view: None,
                                            parked: None,
                                            partial: None,
                                            persistent: PersistentState::default(),
                                        })
                                        .is_err()
                                    {
                                        return;
                                    }
                                    if let Some(ctx) = &wake {
                                        ctx.request_repaint();
                                    }
                                }
                            }
                            // Publish the structurally checked local snapshot
                            // immediately. Only reconciled coverage is saved.
                            if let Some(restored) = folder_snapshot::load_with_hint_progress(
                                &file,
                                &root,
                                &options,
                                &flag,
                                &mut |hint| {
                                    if !disk_first || flag.load(Ordering::Relaxed) {
                                        return;
                                    }
                                    let mut tree = hint.clone();
                                    if expand_initial {
                                        tree.expand_all();
                                    }
                                    if tx
                                        .send(TreeLoad {
                                            tree,
                                            refresh_unchanged: false,
                                            file: None,
                                            dirty: false,
                                            cached: true,
                                            preview: true,
                                            observed: Observations::new(),
                                            view: None,
                                            parked: None,
                                            partial: None,
                                            persistent: PersistentState::default(),
                                        })
                                        .is_err()
                                    {
                                        flag.store(true, Ordering::Relaxed);
                                    }
                                    if let Some(ctx) = &wake {
                                        ctx.request_repaint();
                                    }
                                },
                                &mut progress,
                            ) {
                                let target =
                                    refresh_path.as_deref().map(Path::new).unwrap_or(&root);
                                let observed =
                                    restored_observations(&restored.state, target, Instant::now());
                                Some((
                                    restored.tree,
                                    true,
                                    observed,
                                    None,
                                    None,
                                    restored.partial,
                                    restored.state,
                                ))
                            } else {
                                // A rejected newer snapshot must never resurrect an older
                                // complete cache. Legacy data migrates as unverified coverage.
                                if folder_snapshot::has_snapshot(&file) {
                                    None
                                } else {
                                    folder_tree::load_file(&file).and_then(|mut tree| {
                                        let mut partial = Some(
                                            (0..tree.items.len())
                                                .filter(|&i| {
                                                    tree.is_live(i)
                                                        && options.max_level.is_none_or(|d| {
                                                            d == 0 || tree.items[i].level < d
                                                        })
                                                })
                                                .collect(),
                                        );
                                        let mut persistent = PersistentState::begin(&root, &flag);
                                        let stats = folder_snapshot::reconcile(
                                            &mut tree,
                                            &mut partial,
                                            &mut persistent,
                                            &root,
                                            &options,
                                            &flag,
                                        )?;
                                        // Legacy cache files cannot prove whether they were
                                        // created by an elevated reader. Never adopt an
                                        // unreadable branch from such a cache.
                                        if stats.unreadable != 0 {
                                            return None;
                                        }
                                        Some((
                                            tree,
                                            true,
                                            Observations::new(),
                                            None,
                                            None,
                                            partial,
                                            persistent,
                                        ))
                                    })
                                }
                            }
                        } else {
                            None
                        }
                    };
                    let loaded = loaded.filter(|(t, ..)| {
                        t.root.is_some_and(|i| {
                            t.items[i].level == 0
                                && t.items[i].name.trim_end_matches('\\').eq_ignore_ascii_case(
                                    root.to_string_lossy().trim_end_matches('\\'),
                                )
                        })
                    });
                    let mut last_checkpoint = Instant::now();
                    let mut checkpoint_count = 0usize;
                    let mut checkpoint =
                        |tree: &Tree, known: &CoverageSet, state: &PersistentState| {
                            if flag.load(Ordering::Relaxed)
                                || known.len().saturating_sub(checkpoint_count)
                                    < (checkpoint_count / 8).max(2048)
                                || last_checkpoint.elapsed() < Duration::from_secs(2)
                            {
                                return;
                            }
                            last_checkpoint = Instant::now();
                            checkpoint_count = known.len();
                            // Clone at geometric growth intervals only; at most
                            // one queued preview is retained by the receiver.
                            let mut snapshot = tree.clone();
                            snapshot.assign_rows();
                            if expand_initial {
                                snapshot.expand_all();
                            }
                            if tx
                                .try_send(TreeLoad {
                                    tree: snapshot,
                                    refresh_unchanged: false,
                                    file: Some(file.clone()),
                                    dirty: true,
                                    cached: false,
                                    preview: true,
                                    observed: Observations::new(),
                                    view: None,
                                    parked: None,
                                    partial: Some(known.clone()),
                                    persistent: state.clone(),
                                })
                                .is_ok()
                            {
                                if let Some(ctx) = &wake {
                                    ctx.request_repaint();
                                }
                            }
                        };
                    if let Some((
                        mut tree,
                        mut dirty,
                        observed,
                        view,
                        parked,
                        mut partial,
                        mut persistent,
                    )) = loaded
                    {
                        // F10 owns coverage independently of whether its
                        // rows are expanded or a folder-search popup exists.
                        // SaveFolderTreeState must not keep a restored index
                        // permanently partial.
                        if (early_main || expand_initial) && partial.is_some() && !from_memory {
                            // Disk coverage is already reconciled. Warm partial
                            // coverage is resumed after publishing the model.
                            if let Some(mut known) = partial.take() {
                                if expand_initial {
                                    tree.expand_all();
                                }
                                // Preserve a verified preview if the user
                                // cancels while the remainder is discovered.
                                if tx
                                    .send(TreeLoad {
                                        tree: tree.clone(),
                                        refresh_unchanged: false,
                                        file: Some(file.clone()),
                                        dirty: true,
                                        cached: false,
                                        preview: true,
                                        observed: observed.clone(),
                                        view: None,
                                        parked: None,
                                        partial: Some(known.clone()),
                                        persistent: persistent.clone(),
                                    })
                                    .is_err()
                                {
                                    return;
                                }
                                if let Some(ctx) = &wake {
                                    ctx.request_repaint();
                                }
                                if folder_snapshot::complete_coverage_with_checkpoint(
                                    &mut tree,
                                    &mut known,
                                    &mut persistent,
                                    &root,
                                    &options,
                                    &flag,
                                    &mut progress,
                                    &mut checkpoint,
                                )
                                .is_none()
                                {
                                    return;
                                }
                                dirty = true;
                            }
                        }
                        if from_memory && early_main && session_view {
                            // Session reopen is not an Expand All command.
                            // The UI resumes a partial index after publishing
                            // this model and preserves its existing viewport.
                        } else if expand_initial && partial.is_none() {
                            dirty |= tree.expand_all();
                        } else if !save_state {
                            let mut changed = false;
                            for i in 0..tree.items.len() {
                                let expanded = tree.items[i].level <= 3
                                    && partial.as_ref().is_none_or(|set| set.contains(&i));
                                changed |= tree.items.set_expanded(i, expanded);
                            }
                            if changed {
                                tree.assign_rows();
                            }
                        }
                        if partial.is_none() {
                            tree.compact_retired();
                        }
                        // Demand-loaded picker coverage can remain partial;
                        // the F10 main window has finished its own coverage.
                        TreeLoad {
                            tree,
                            refresh_unchanged: false,
                            file: Some(file),
                            dirty,
                            cached: true,
                            preview: false,
                            observed,
                            view: if save_state || (early_main && session_view) {
                                view
                            } else {
                                None
                            },
                            parked,
                            partial,
                            persistent,
                        }
                    } else if load_cached && defer_cold {
                        let target = refresh_path.as_deref().map(Path::new).unwrap_or(&root);
                        let at = Instant::now();
                        let mut persistent = PersistentState::begin(&root, &flag);
                        let (tree, known) = folder_snapshot::preview(
                            &root,
                            target,
                            &options,
                            &flag,
                            &mut persistent,
                        )
                        .unwrap_or_else(|| {
                            let mut tree = Tree::with_root(&root.to_string_lossy());
                            tree.assign_rows();
                            (tree, CoverageSet::new())
                        });
                        let mut observed = Observations::new();
                        for i in known.iter() {
                            observe(&mut observed, PathBuf::from(tree.full_path(i)), at);
                        }
                        TreeLoad {
                            tree,
                            refresh_unchanged: false,
                            file: Some(file),
                            dirty: !known.is_empty(),
                            cached: false,
                            preview: false,
                            observed,
                            view: None,
                            parked: None,
                            partial: Some(known),
                            persistent,
                        }
                    } else if expand_initial {
                        let target = refresh_path.as_deref().map(Path::new).unwrap_or(&root);
                        let already_shown = early.is_some();
                        let (mut tree, mut known, mut persistent) = if let Some(seed) = early.take()
                        {
                            seed
                        } else {
                            let mut state = PersistentState::begin(&root, &flag);
                            let (tree, known) = folder_snapshot::preview(
                                &root, target, &options, &flag, &mut state,
                            )
                            .unwrap_or_else(|| {
                                let mut tree = Tree::with_root(&root.to_string_lossy());
                                tree.assign_rows();
                                (tree, CoverageSet::new())
                            });
                            (tree, known, state)
                        };
                        if !known.is_empty() && !already_shown {
                            let observed =
                                restored_observations(&persistent, target, Instant::now());
                            if tx
                                .send(TreeLoad {
                                    tree: tree.clone(),
                                    refresh_unchanged: false,
                                    file: Some(file.clone()),
                                    dirty: true,
                                    cached: false,
                                    preview: true,
                                    observed,
                                    view: None,
                                    parked: None,
                                    partial: Some(known.clone()),
                                    persistent: persistent.clone(),
                                })
                                .is_err()
                            {
                                return;
                            }
                            if let Some(ctx) = &wake {
                                ctx.request_repaint();
                            }
                        }
                        if folder_snapshot::complete_coverage_with_checkpoint(
                            &mut tree,
                            &mut known,
                            &mut persistent,
                            &root,
                            &options,
                            &flag,
                            &mut progress,
                            &mut checkpoint,
                        )
                        .is_none()
                        {
                            return;
                        }
                        tree.expand_all();
                        TreeLoad {
                            tree,
                            refresh_unchanged: false,
                            file: Some(file),
                            dirty: true,
                            cached: false,
                            preview: false,
                            observed: Observations::new(),
                            view: None,
                            parked: None,
                            partial: None,
                            persistent,
                        }
                    } else {
                        if load_cached && early.is_none() {
                            let target = refresh_path.as_deref().map(Path::new).unwrap_or(&root);
                            if let Some(tree) = folder_tree::preview_path(
                                &root,
                                target,
                                &options,
                                &flag,
                                listing_cache.as_deref(),
                            ) {
                                if tx
                                    .send(TreeLoad {
                                        tree,
                                        refresh_unchanged: false,
                                        file: None,
                                        dirty: false,
                                        cached: false,
                                        preview: true,
                                        observed: Observations::new(),
                                        view: None,
                                        parked: None,
                                        partial: None,
                                        persistent: PersistentState::default(),
                                    })
                                    .is_err()
                                {
                                    return;
                                }
                                if let Some(ctx) = &wake {
                                    ctx.request_repaint();
                                }
                            }
                        }
                        let built = if expand_initial {
                            folder_snapshot::build_fresh_expanded(
                                &root,
                                &options,
                                &flag,
                                &mut progress,
                            )
                        } else {
                            folder_snapshot::build_fresh(&root, &options, &flag, &mut progress)
                        };
                        let Some((mut tree, persistent)) = built else {
                            return;
                        };
                        if let Some(path) = refresh_path.as_deref() {
                            // A complete scan already enumerated the chosen
                            // branch, unless it lies outside the depth limit.
                            let covered = tree.find_path(path).is_some_and(|i| {
                                options
                                    .max_level
                                    .is_none_or(|d| d == 0 || tree.items[i].level < d)
                            });
                            if !covered {
                                tree.refresh_path_with_cache(
                                    &root,
                                    Path::new(path),
                                    &options,
                                    &flag,
                                    listing_cache.as_deref(),
                                );
                            }
                        }
                        TreeLoad {
                            tree,
                            refresh_unchanged: false,
                            file: Some(file),
                            dirty: true,
                            cached: false,
                            preview: false,
                            observed: Observations::new(),
                            view: None,
                            parked: None,
                            partial: None,
                            persistent,
                        }
                    }
                }
                Some(path) => {
                    let Some((mut tree, persistent)) = folder_snapshot::build_fresh(
                        Path::new(&path),
                        &options,
                        &flag,
                        &mut progress,
                    ) else {
                        return;
                    };
                    if let Some(root) = tree.root {
                        tree.items[root].name = Path::new(&path)
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or(path)
                            .into();
                    }
                    TreeLoad {
                        tree,
                        refresh_unchanged: false,
                        file: None,
                        dirty: true,
                        cached: false,
                        preview: false,
                        observed: Observations::new(),
                        view: None,
                        parked: None,
                        partial: None,
                        persistent,
                    }
                }
            };
            if !flag.load(Ordering::Relaxed) {
                let _ = tx.send(result);
            }
            if let Some(ctx) = wake {
                ctx.request_repaint();
            }
        });
        let initial_load = load_cached && part.is_none();
        let keep_hint = self.disk_hint && part.is_none() && !self.tree.is_empty();
        let mut scan = TreeScan {
            cancel,
            count,
            current,
            receiver: rx,
            part,
            then_path,
            preview_ready: keep_hint || keep_live,
            incremental_refresh: false,
            initial_load,
            work: Some(work),
        };
        scan.launch();
        self.scan = Some(scan);
    }

    /// F5 refreshes verified coverage, not the entire drive. Keep the live
    /// model interactive and commit the worker's copy only on success.
    fn refresh_incremental(&mut self) {
        self.refresh_scope(None);
    }

    /// A single entry point for keyboard, menu, and search-overlay refresh.
    /// Capture the requested branch before an initial scan finishes.
    fn request_manual_refresh(&mut self, kind: ManualRefreshKind) {
        self.manual_refresh = Some(ManualRefresh {
            kind,
            finished: None,
        });
        self.clear_quick_find();
        let target = self
            .focused
            .filter(|&i| self.tree.is_live(i))
            .map(|i| self.tree.full_path(i))
            .or_else(|| self.scan.as_ref().and_then(|s| s.then_path.clone()))
            .or_else(|| self.opened_path())
            .or_else(|| (!self.drive.is_empty()).then(|| self.drive.clone()));
        match kind {
            ManualRefreshKind::Tree => self.refresh_incremental(),
            ManualRefreshKind::Branch => {
                if let Some(path) = target {
                    self.refresh_scope(Some(path));
                }
            }
            ManualRefreshKind::Full => self.start_scan(None, target),
        }
        if self.scan.is_none() && self.queued_refresh.is_empty() {
            self.finish_manual_refresh(ManualRefreshOutcome::Failed);
        }
        if let Some(ctx) = &self.wake {
            ctx.request_repaint();
        }
    }

    fn finish_manual_refresh(&mut self, outcome: ManualRefreshOutcome) {
        if let Some(refresh) = self
            .manual_refresh
            .as_mut()
            .filter(|r| r.finished.is_none())
        {
            refresh.finished = Some((outcome, Instant::now()));
        }
    }

    fn refresh_scope(&mut self, scope: Option<String>) {
        self.clear_quick_find();
        if self.scan.is_some() {
            self.queued_refresh.push(scope);
            return;
        }
        // A warm restore can start another worker before queued requests
        // are dispatched. Never discard those requests during restoration.
        if self.disk_hint || self.tree.is_empty() {
            let selected = self
                .focused
                .filter(|&i| self.tree.is_live(i))
                .map(|i| self.tree.full_path(i))
                .or_else(|| scope.clone())
                .or_else(|| self.opened_path());
            let pending = std::mem::take(&mut self.queued_refresh);
            self.start_scan_cached(None, selected, true);
            self.queued_refresh = pending;
            if scope.is_some() {
                self.queued_refresh.push(scope);
            }
            return;
        }
        // A manual F5 on a previously incomplete F10 index refreshes
        // its committed coverage first, then resumes only unread branches.
        // A scoped F6 and a small folder picker keep their lazy scope.
        self.after_full = (self.main_window && scope.is_none() && self.partial.is_some())
            .then_some(AfterFullScan::CompleteCoverage);
        self.cancel_validation();
        self.auto.cancel_read();
        let root = PathBuf::from(&self.drive);
        let options = self.options.clone();
        let mut tree = self.tree.clone();
        let mut partial = self.partial.clone();
        let mut persistent = self.persistent.clone();
        let mut previous_observed = if scope.is_some() {
            self.observed.clone()
        } else {
            Observations::new()
        };
        let then_path = self.focused.map(|i| self.tree.full_path(i));
        let target = then_path.clone();
        let cache_folder = self.tree_folder.clone();
        let wake = self.wake.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        let current = Arc::new(Mutex::new(String::new()));
        let shown = current.clone();
        let (tx, rx) = mpsc::channel();
        let work = Box::new(move || {
            let mut last = Instant::now() - Duration::from_secs(1);
            let mut progress = |path: &Path| {
                counter.fetch_add(1, Ordering::Relaxed);
                if last.elapsed() >= Duration::from_millis(50) {
                    if let Ok(mut text) = shown.try_lock() {
                        *text = path.to_string_lossy().into_owned();
                        last = Instant::now();
                    }
                }
            };
            let was_partial = partial.is_some();
            let stats = if let Some(scope) = scope.as_deref() {
                folder_snapshot::refresh_subtree(
                    &mut tree,
                    &mut partial,
                    &mut persistent,
                    &root,
                    Path::new(scope),
                    &options,
                    &flag,
                    &mut progress,
                )
            } else {
                folder_snapshot::refresh(
                    &mut tree,
                    &mut partial,
                    &mut persistent,
                    &root,
                    &options,
                    &flag,
                    &mut progress,
                )
            };
            let refresh_unchanged = stats.is_some_and(|s| s.changed == 0);
            if stats.is_none() {
                // A failed branch refresh must never silently turn into a
                // drive-wide scan or graft an unverified subtree.
                if flag.load(Ordering::Relaxed) || scope.is_some() {
                    if let Some(ctx) = wake.as_ref() {
                        ctx.request_repaint();
                    }
                    return;
                }
                // Invalid root/proof bounds cannot authorize reuse. A lazy
                // view falls back to a fresh ancestor preview, not a drive scan.
                if was_partial {
                    let mut state = PersistentState::begin(&root, &flag);
                    let target = target.as_deref().map(Path::new).unwrap_or(&root);
                    let Some((fresh, known)) = folder_snapshot::preview_fresh(
                        &root,
                        target,
                        &options,
                        &flag,
                        &mut state,
                        &mut progress,
                    ) else {
                        return;
                    };
                    if !fresh.root.is_some_and(|i| known.contains(&i)) {
                        return;
                    }
                    tree = fresh;
                    partial = Some(known);
                    persistent = state;
                } else {
                    let Some((fresh, state)) =
                        folder_snapshot::build_fresh(&root, &options, &flag, &mut progress)
                    else {
                        return;
                    };
                    tree = fresh;
                    partial = None;
                    persistent = state;
                }
            }
            if !flag.load(Ordering::Relaxed) {
                let file = folder_tree::cache_file(
                    &cache_folder,
                    &root,
                    native::volume_serial(&root),
                    &options,
                );
                // Only bounded recent observations are retained. The watcher
                // stays armed and any intervening notifications remain queued.
                let now = Instant::now();
                let mut observed = std::mem::take(&mut previous_observed);
                let scope_item = scope.as_ref().and_then(|p| tree.find_path(p));
                if let Some(scope) = scope.as_ref() {
                    observed.retain(|p, _| !p.starts_with(Path::new(scope)));
                }
                let mut at = scope_item.or(tree.root);
                while let Some(i) = at {
                    if observed.len() >= OBSERVATION_COUNT {
                        break;
                    }
                    if partial.as_ref().map_or_else(
                        || {
                            options
                                .max_level
                                .is_none_or(|d| d == 0 || tree.items[i].level < d)
                        },
                        |known| known.contains(&i),
                    ) {
                        observe(&mut observed, PathBuf::from(tree.full_path(i)), now);
                    }
                    at = tree.next_visible(i);
                    if let Some(start) = scope_item {
                        at = at.filter(|&n| tree.items[n].level > tree.items[start].level);
                    }
                }
                let _ = tx.send(TreeLoad {
                    tree,
                    refresh_unchanged,
                    file: Some(file),
                    dirty: true,
                    cached: false,
                    preview: false,
                    observed,
                    view: None,
                    parked: None,
                    partial,
                    persistent,
                });
            }
            if let Some(ctx) = wake {
                ctx.request_repaint();
            }
        });
        let mut scan = TreeScan {
            cancel,
            count,
            current,
            receiver: rx,
            part: None,
            then_path,
            preview_ready: true,
            incremental_refresh: true,
            initial_load: false,
            work: Some(work),
        };
        scan.launch();
        self.scan = Some(scan);
    }

    /// If the scan finished, insert it into the tree. Returns true when done.
    pub(super) fn poll_scan(&mut self) -> bool {
        let changed = self.poll_scan_inner();
        if self.scan.is_none() {
            if let Some(scope) = self.queued_refresh.pop() {
                self.refresh_scope(scope);
                if self.scan.is_none() {
                    self.finish_manual_refresh(ManualRefreshOutcome::Failed);
                }
                return true;
            }
            if changed {
                self.finish_manual_refresh(ManualRefreshOutcome::Done);
            }
        }
        changed
    }

    fn poll_scan_inner(&mut self) -> bool {
        if self
            .scan
            .as_ref()
            .is_some_and(|s| s.preview_ready && !s.cancel.load(Ordering::Relaxed))
            && self.find_active()
            && !self.find_settled(Instant::now())
        {
            return false;
        }
        if self
            .scan
            .as_ref()
            .is_some_and(|s| s.cancel.load(Ordering::Relaxed))
        {
            self.scan = None;
            self.queued_refresh = RefreshQueue::default();
            self.after_full = None;
            self.finish_manual_refresh(ManualRefreshOutcome::Cancelled);
            if self.tree.is_empty() {
                self.tree = Tree::with_root(&self.drive);
                self.tree.assign_rows();
                self.partial = Some(CoverageSet::new());
                self.focus(self.tree.root, 0);
            }
            return true;
        }
        let Some(scan) = &mut self.scan else {
            return false;
        };
        scan.launch();
        let TreeLoad {
            tree: mut result,
            refresh_unchanged,
            file,
            dirty,
            cached,
            preview,
            observed,
            view,
            parked,
            partial,
            persistent,
        } = match scan.receiver.try_recv() {
            Ok(value) => value,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.scan = None;
                self.after_full = None;
                // Do not retry a failed disk-hint reconciliation forever.
                // No scoped request can safely use that unverified model.
                if self.disk_hint {
                    self.queued_refresh = RefreshQueue::default();
                }
                // A later queued request must survive an earlier failed scan.
                if self.queued_refresh.is_empty() {
                    self.finish_manual_refresh(ManualRefreshOutcome::Failed);
                }
                if self.tree.is_empty() {
                    self.tree = Tree::with_root(&self.drive);
                    self.tree.assign_rows();
                    self.partial = Some(CoverageSet::new());
                    self.focus(self.tree.root, 0);
                }
                return true;
            }
        };
        if preview {
            if scan.cancel.load(Ordering::Relaxed) {
                self.scan = None;
                self.queued_refresh = RefreshQueue::default();
                self.finish_manual_refresh(ManualRefreshOutcome::Cancelled);
                return true;
            }
            if cached && !(self.main_window && scan.initial_load) {
                return true;
            } // Ordinary pickers retain verified-only previews.
            let target = scan.then_path.clone();
            // An intermediate index checkpoint may not yet include the
            // independently verified selected path. Keep that live preview
            // until the full worker supplies a model containing it.
            if scan.preview_ready
                && !self.disk_hint
                && target.as_deref().is_some_and(|p| {
                    p == self.address
                        && self.tree.find_path(p).is_some()
                        && result.find_path(p).is_none()
                })
            {
                return true;
            }
            let pending = self.validation.take().filter(|v| v.priority && !cached);
            let retry = self
                .retry_validation
                .take()
                .filter(|(_, _, priority)| *priority && !cached);
            if let Some(search) = self.search.as_mut() {
                search.invalidate_model();
            }
            let previous_view = scan.preview_ready.then(|| {
                let anchor = self
                    .tree
                    .row_starts
                    .get(self.top_row)
                    .map(|&i| self.tree.full_path(i));
                (anchor, self.scroll_x, self.reveal_focus)
            });
            if previous_view.is_some() {
                result.inherit_expansion(&self.tree);
            }
            self.tree = result;
            self.disk_hint = cached;
            if cached {
                self.restoring_disk = true;
                self.preserve_initial_view = true;
            }
            // Only previews with explicit verified coverage can be saved.
            // Old path-only previews have no file or proof and stay unknown.
            self.cache_file = file;
            self.partial = if cached {
                None
            } else {
                partial.or_else(|| Some(CoverageSet::new()))
            };
            self.persistent = persistent;
            self.observed = observed;
            self.dirty |= dirty;
            let selected = target
                .as_deref()
                .and_then(|p| {
                    Path::new(p)
                        .ancestors()
                        .find_map(|p| self.tree.find_path(&p.to_string_lossy()))
                })
                .or(self.tree.root);
            self.focus(selected, 1);
            if let Some((anchor, x, reveal)) = previous_view {
                if let Some(i) = anchor
                    .as_deref()
                    .and_then(|path| self.tree.find_path(path))
                    .filter(|&i| self.tree.is_visible(i))
                {
                    self.top_row = self.tree.items[i].row.min(
                        self.tree
                            .row_starts
                            .len()
                            .saturating_sub(self.rows_visible.max(1)),
                    );
                }
                self.scroll_x = x;
                self.reveal_focus = reveal;
            }
            let scan = self.scan.as_mut().unwrap();
            scan.preview_ready = true;
            // Do not replace the user's pending target with the root if
            // a progressive checkpoint does not include that target yet.
            scan.then_path = target;
            self.validation = pending.map(|mut v| {
                v.shown = self.address.clone();
                v
            });
            self.retry_validation =
                retry.map(|(p, _, priority)| (p, self.address.clone(), priority));
            return true;
        }
        let mut scan = self.scan.take().expect("scan");
        let preserving_disk_view = scan.initial_load && self.main_window && self.restoring_disk;
        let preserving_forced_view = self.main_window
            && scan.preview_ready
            && !scan.initial_load
            && !scan.incremental_refresh
            && scan.part.is_none()
            && self.after_full.is_none();
        let same_visible_model = (preserving_disk_view || preserving_forced_view)
            && scan.part.is_none()
            && scan.preview_ready
            && self.tree.same_membership(&result);
        if (scan.incremental_refresh && refresh_unchanged || same_visible_model)
            && !scan.cancel.load(Ordering::Relaxed)
        {
            // No membership changes: keep the live tree allocation, its
            // exact expansion/selection and viewport, including edits made
            // while the worker was validating the snapshot.
            self.cache_file = file;
            self.disk_hint = false;
            self.restoring_disk = false;
            self.observed = observed;
            self.partial = partial;
            self.persistent = persistent;
            self.dirty |= dirty;
            self.auto.invalidate_view();
            if let Some(target) = scan.then_path.take() {
                if self
                    .focused
                    .is_none_or(|i| self.tree.full_path(i) != target)
                {
                    if let Some(i) = self.tree.find_path(&target) {
                        self.focus(Some(i), 1);
                    } else if !preserving_disk_view && !self.find_active() {
                        self.start_validation(target);
                    }
                }
            }
            if let Some(action) = self.after_full.take() {
                self.continue_full_action(action);
            } else {
                self.recheck_quick_find();
            }
            return true;
        }
        let refresh_view =
            (scan.incremental_refresh || preserving_disk_view || preserving_forced_view)
                .then_some((self.top_row, self.reveal_focus));
        let prior_reveal = self.reveal_focus;
        let preview_view = if scan.preview_ready {
            let anchor = self
                .tree
                .row_starts
                .get(self.top_row)
                .map(|&i| self.tree.full_path(i));
            let selected = self.focused.map(|i| self.tree.full_path(i));
            // An explicit full search/expand overrides preview expansion.
            // Do not collapse worker-prepared rows and rebuild them again.
            let expand = partial.is_none()
                && ((scan.initial_load
                    && self.expand_on_open
                    && !self.save_state
                    && !self.preserve_initial_view)
                    || matches!(self.after_full, Some(AfterFullScan::ExpandAll)));
            if !(expand
                || scan.initial_load
                    && self.save_state
                    && cached
                    && self.cache_file.is_none()
                    && !self.preserve_initial_view)
            {
                result.inherit_expansion(&self.tree);
            }
            Some((anchor, selected, self.address.clone(), self.scroll_x))
        } else {
            None
        };
        // Cancellation never replaces a valid tree or publishes partial data.
        if scan.cancel.load(Ordering::Relaxed) {
            self.after_full = None;
            self.queued_refresh = RefreshQueue::default();
            self.finish_manual_refresh(ManualRefreshOutcome::Cancelled);
            if self.tree.is_empty() {
                self.tree = Tree::with_root(&self.drive);
                self.tree.assign_rows();
                self.partial = Some(CoverageSet::new());
                self.focus(self.tree.root, 0);
            }
            return true;
        }
        if let Some(search) = self.search.as_mut() {
            search.invalidate_model();
        }
        match scan.part.take() {
            None => {
                self.tree = result;
                self.disk_hint = false;
                self.restoring_disk = false;
                self.cache_file = file;
                self.observed = observed;
                self.partial = partial;
                self.persistent = persistent;
                if let Some(parked) = parked {
                    self.auto.restore(parked, &mut self.observed);
                }
                if self.tree.is_empty() {
                    self.tree = Tree::with_root(&self.drive);
                }
            }
            Some(path) => {
                for (path, stamp) in persistent.stamps {
                    self.persistent.record(path, Some(stamp));
                }
                // Refresh(item) 0x7ea140: remove the item and graft the scanned tree under its parent.
                if let Some(item) = self
                    .tree
                    .find_path(&path)
                    .filter(|i| Some(*i) != self.tree.root)
                {
                    let parent = self.tree.items[item].parent;
                    self.tree.remove(item);
                    if let (Some(parent), false) = (parent, result.is_empty()) {
                        if let Some(added) = self.tree.graft(parent, &result) {
                            self.tree.items.set_expanded(added, true);
                            if let Some(known) = &mut self.partial {
                                let mut at = Some(added);
                                let level = self.tree.items[added].level;
                                while let Some(i) = at {
                                    known.insert(i);
                                    at = self
                                        .tree
                                        .next_any(i)
                                        .filter(|&n| self.tree.items[n].level > level);
                                }
                            }
                            self.tree.assign_rows();
                        }
                    }
                } else if let (Some(root), false) = (self.tree.root, result.is_empty()) {
                    self.tree.graft(root, &result);
                }
            }
        }
        self.dirty |= dirty;
        let requested = scan.then_path.take();
        let pending_target = requested.clone();
        if let (Some((old_top, reveal)), Some((anchor, selected, address, x))) =
            (refresh_view, preview_view.as_ref())
        {
            let wanted = requested.as_deref().or(selected.as_deref());
            let exact = wanted.and_then(|path| self.tree.find_path(path));
            let nearest = exact
                .or_else(|| {
                    wanted.and_then(|path| {
                        Path::new(path)
                            .ancestors()
                            .skip(1)
                            .find_map(|p| self.tree.find_path(&p.to_string_lossy()))
                    })
                })
                .or(self.tree.root);
            self.focus(nearest, 1);
            // A typed address and a user selection made during the refresh
            // take priority over the originally captured selection.
            if selected.as_ref().is_some_and(|p| p != address) {
                self.address = address.clone();
            }
            self.top_row = anchor
                .as_ref()
                .and_then(|p| self.tree.find_path(p))
                .filter(|&i| self.tree.is_visible(i))
                .map_or(old_top, |i| self.tree.items[i].row)
                .min(
                    self.tree
                        .row_starts
                        .len()
                        .saturating_sub(self.rows_visible.max(1)),
                );
            self.scroll_x = *x;
            self.reveal_focus = reveal;
            self.auto.invalidate_view();
            if !preserving_disk_view
                && exact.is_none()
                && !self.find_active()
                && requested
                    .as_ref()
                    .is_some_and(|p| Some(p) != selected.as_ref())
            {
                self.start_validation(requested.unwrap());
            }
            if let Some(action) = self.after_full.take() {
                self.continue_full_action(action);
            } else {
                self.recheck_quick_find();
            }
            return true;
        }
        if let Some(item) = requested
            .as_ref()
            .and_then(|path| self.tree.find_path(path))
        {
            self.focus(Some(item), 1);
        } else {
            self.focus(self.tree.root, 0);
        }
        let resume_warm = self.main_window && view.is_some();
        let resume_audit = view.as_ref().is_some_and(|(_, _, _, audit)| *audit);
        if resume_warm {
            self.preserve_initial_view = true;
        }
        if let Some((address, top, x, _)) = view {
            if self.address.eq_ignore_ascii_case(&address) {
                self.top_row = top.min(
                    self.tree
                        .row_starts
                        .len()
                        .saturating_sub(self.rows_visible.max(1)),
                );
                self.scroll_x = x.max(0.0);
                self.reveal_focus = false;
            }
        }
        if let Some((anchor, selected, address, x)) = preview_view {
            if let Some(row) = anchor
                .as_ref()
                .and_then(|p| self.tree.find_path(p))
                .filter(|&i| self.tree.is_visible(i))
            {
                self.top_row = self.tree.items[row].row.min(
                    self.tree
                        .row_starts
                        .len()
                        .saturating_sub(self.rows_visible.max(1)),
                );
            }
            self.scroll_x = x;
            if selected.as_ref().is_some_and(|p| p != &address) {
                self.address = address;
            }
        }
        if !self.find_active()
            && (cached
                || pending_target
                    .as_ref()
                    .is_some_and(|p| self.tree.find_path(p).is_none()))
        {
            let target = requested.unwrap_or_else(|| self.address.clone());
            self.start_validation(target);
        }
        if self.find_active() && self.selected_matches_find() {
            self.reveal_focus = prior_reveal;
        }
        if let Some(action) = self.after_full.take() {
            self.continue_full_action(action);
        } else if resume_warm && (self.partial.is_some() || resume_audit) {
            self.refresh_incremental();
            if let Some(next) = self.scan.as_mut() {
                next.initial_load = true;
            }
        } else if scan.initial_load
            && self.expand_on_open
            && !self.save_state
            && !self.preserve_initial_view
        {
            if self.partial.is_some() {
                self.request_full(AfterFullScan::ExpandAll);
                if let Some(next) = self.scan.as_mut() {
                    next.initial_load = true;
                }
            } else {
                self.expand_all(true);
            }
        } else {
            self.recheck_quick_find();
        }
        true
    }

    fn continue_full_action(&mut self, action: AfterFullScan) {
        if matches!(&action, AfterFullScan::CompleteCoverage) && self.partial.is_some() {
            // Only a successful tree refresh reaches this continuation.
            // Its existing proofs were just checked, so finish unread
            // parents without another whole-model reconciliation.
            self.request_full(action);
        } else {
            self.finish_full_action(action);
        }
    }

    fn request_full(&mut self, action: AfterFullScan) {
        if self.disk_hint && self.scan.is_none() {
            self.start_scan_cached(None, self.opened_path(), true);
            return;
        }
        let quick = matches!(&action, AfterFullScan::Find);
        let missing_only = matches!(&action, AfterFullScan::CompleteCoverage);
        if !quick {
            self.clear_quick_find();
        }
        if matches!(&action, AfterFullScan::Levels(_, 0)) {
            self.finish_full_action(action);
            return;
        }
        if self.partial.is_none() {
            self.finish_full_action(action);
            return;
        }
        if self.scan.is_some() {
            return;
        }
        self.cancel_validation();
        // Keep the change inbox/watch armed during coverage discovery;
        // dirtiness must survive worker completion and cancellation.
        if quick || missing_only {
            self.auto.cancel_read();
        } else {
            self.auto = AutoRefresh::default();
        }
        let root = PathBuf::from(&self.drive);
        let (scope, level_limit) = match &action {
            AfterFullScan::Expand(path) => (PathBuf::from(path), None),
            AfterFullScan::Levels(path, levels) => {
                let level = self
                    .tree
                    .find_path(path)
                    .map(|i| self.tree.items[i].level.saturating_add(*levels));
                (PathBuf::from(path), level)
            }
            _ => (root.clone(), None),
        };
        let whole = scope == root && level_limit.is_none();
        let expand_result = matches!(&action, AfterFullScan::ExpandAll);
        let mut tree = self.tree.clone();
        let mut partial = self.partial.clone();
        let mut persistent = self.persistent.clone();
        let mut options = self.options.clone();
        let original_options = options.clone();
        if let Some(level) = level_limit {
            options.max_level = Some(
                options
                    .max_level
                    .filter(|&d| d > 0)
                    .map_or(level, |d| d.min(level)),
            );
        }
        let file = self.cache_file.clone();
        let then_path = self.focused.map(|i| self.tree.full_path(i));
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        let current = Arc::new(Mutex::new(String::new()));
        let shown = current.clone();
        let wake = self.wake.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let work = Box::new(move || {
            let mut last = Instant::now() - Duration::from_secs(1);
            let mut progress = |path: &Path| {
                counter.fetch_add(1, Ordering::Relaxed);
                if last.elapsed() >= Duration::from_millis(50) {
                    if let Ok(mut text) = shown.try_lock() {
                        *text = path.to_string_lossy().into_owned();
                        last = Instant::now();
                    }
                }
            };
            // Tree-owned completion starts from the freshly committed
            // coverage. Ordinary tree expansion retains its stricter audit.
            if !missing_only
                && folder_snapshot::reconcile(
                    &mut tree,
                    &mut partial,
                    &mut persistent,
                    &root,
                    &original_options,
                    &flag,
                )
                .is_none()
            {
                if flag.load(Ordering::Relaxed) {
                    return;
                }
                // Persistent proof limits must not disable an explicit
                // tree expansion on a larger tree. Keep the cancelable fresh path.
                let Some((fresh, state)) =
                    folder_snapshot::build_fresh(&root, &original_options, &flag, &mut progress)
                else {
                    return;
                };
                tree = fresh;
                persistent = state;
                partial = None;
            }
            if !whole || partial.is_some() {
                let mut known = partial.take().unwrap_or_else(|| {
                    (0..tree.items.len()).filter(|&i| tree.is_live(i)).collect()
                });
                let extended = if whole && (expand_result || missing_only) {
                    let mut last = Instant::now();
                    let mut previous = known.len();
                    folder_snapshot::complete_coverage_with_checkpoint(
                        &mut tree,
                        &mut known,
                        &mut persistent,
                        &root,
                        &options,
                        &flag,
                        &mut progress,
                        &mut |tree, known, state| {
                            if known.len().saturating_sub(previous) < (previous / 8).max(2048)
                                || last.elapsed() < Duration::from_secs(2)
                            {
                                return;
                            }
                            previous = known.len();
                            last = Instant::now();
                            let mut snapshot = tree.clone();
                            snapshot.assign_rows();
                            if expand_result {
                                snapshot.expand_all();
                            }
                            if tx
                                .try_send(TreeLoad {
                                    tree: snapshot,
                                    refresh_unchanged: false,
                                    file: file.clone(),
                                    dirty: true,
                                    cached: false,
                                    preview: true,
                                    observed: Observations::new(),
                                    view: None,
                                    parked: None,
                                    partial: Some(known.clone()),
                                    persistent: state.clone(),
                                })
                                .is_ok()
                            {
                                if let Some(ctx) = &wake {
                                    ctx.request_repaint();
                                }
                            }
                        },
                    )
                } else {
                    folder_snapshot::extend(
                        &mut tree,
                        &mut known,
                        &mut persistent,
                        &scope,
                        &options,
                        &flag,
                        &mut progress,
                    )
                };
                if extended.is_none() {
                    return;
                }
                let complete = whole
                    || (0..tree.items.len()).all(|i| {
                        !tree.is_live(i)
                            || original_options
                                .max_level
                                .is_some_and(|d| d != 0 && tree.items[i].level >= d)
                            || known.contains(&i)
                    });
                partial = (!complete).then_some(known);
            }
            if expand_result && partial.is_none() {
                tree.expand_all();
            }
            if !flag.load(Ordering::Relaxed) {
                let _ = tx.send(TreeLoad {
                    tree,
                    refresh_unchanged: false,
                    file,
                    dirty: true,
                    cached: false,
                    preview: false,
                    observed: Observations::new(),
                    view: None,
                    parked: None,
                    partial,
                    persistent,
                });
            }
            if let Some(ctx) = wake {
                ctx.request_repaint();
            }
        });
        let mut scan = TreeScan {
            cancel,
            count,
            current,
            receiver: rx,
            part: None,
            then_path,
            preview_ready: true,
            incremental_refresh: false,
            initial_load: false,
            work: Some(work),
        };
        scan.launch();
        self.scan = Some(scan);
        self.after_full = Some(action);
    }
    fn finish_full_action(&mut self, action: AfterFullScan) {
        match action {
            AfterFullScan::CompleteCoverage => {} // Coverage was published into the shared tree.
            AfterFullScan::Expand(path) => {
                if let Some(i) = self.tree.find_path(&path) {
                    self.tree.set_expanded(i, true, true);
                    self.dirty = true;
                    self.auto.invalidate_view();
                }
            }
            AfterFullScan::ExpandAll => self.expand_all(true),
            AfterFullScan::Levels(path, levels) => {
                if let Some(i) = self.tree.find_path(&path) {
                    self.apply_levels(i, levels);
                }
            }
            AfterFullScan::Find => {
                // Search only the current prefix, never the stale text
                // captured by the worker. A later successful match keeps
                // its selected item, rather than jumping to a second one.
                self.recheck_quick_find();
                self.auto.invalidate_view();
            }
        }
    }
    fn open_search(&mut self) {
        self.clear_quick_find();
        self.favorites_open = false;
        if self.search.is_none() {
            // A changed model can still reuse the older index's unchanged pages.
            let name_index = self.closed_name_index.take();
            self.search = Some(SearchFolder {
                first_frame: true,
                name_index,
                ..Default::default()
            });
        }
        // Opening/searching never starts a filesystem worker, changes tree
        // expansion, or replaces an already queued full-tree action.
    }
    fn cancel_tree_scan(&mut self) {
        self.scan = None;
        self.queued_refresh = RefreshQueue::default();
        self.finish_manual_refresh(ManualRefreshOutcome::Cancelled);
        self.after_full = None;
        self.cancel_validation();
        if self.tree.is_empty() {
            self.tree = Tree::with_root(&self.drive);
            self.tree.assign_rows();
            self.partial = Some(CoverageSet::new());
            self.focus(self.tree.root, 0);
        }
    }
    fn select_search_result(&mut self, path: &str) {
        if self.scan.is_some() {
            self.close_search();
            self.set_path(path);
            // A verified live selection is already usable. A decoded hint
            // instead gets its own bounded, fresh ancestor validation.
            if self
                .scan
                .as_ref()
                .is_some_and(|s| s.initial_load && s.then_path.as_deref() == Some(path))
                && self.tree.find_path(path).is_none()
                && self.validation.is_none()
                && self.retry_validation.is_none()
            {
                self.start_validation_mode(path.to_owned(), true);
            }
        } else {
            self.close_search();
            self.set_path(path);
        }
    }
    fn close_search(&mut self) {
        // A read-only popup owns no filesystem scan. Existing F5/expansion
        // or explicitly requested coverage work may finish independently.
        if let Some(search) = self.search.take() {
            self.closed_name_index = search
                .name_index
                .filter(|job| job.matches_model(&self.tree));
        }
    }
    fn unknown_children(&self, i: usize) -> bool {
        self.partial
            .as_ref()
            .is_some_and(|known| !known.contains(&i))
            && self.tree.is_live(i)
            && self.tree.items[i].level < 99
            && self
                .options
                .max_level
                .is_none_or(|d| d == 0 || self.tree.items[i].level < d)
    }
    fn expandable(&self, i: usize) -> bool {
        self.tree.items[i].child.is_some() || self.unknown_children(i)
    }
    fn reconcile_observed(&mut self, parent: usize, names: Vec<String>) -> Option<(bool, bool)> {
        let before = self.tree.items.len();
        let updated = self.tree.reconcile_children(parent, names)?;
        if self.partial.is_none()
            && (before..self.tree.items.len()).any(|i| {
                self.options
                    .max_level
                    .is_none_or(|d| d == 0 || self.tree.items[i].level < d)
            })
        {
            self.partial = Some(
                (0..before)
                    .filter(|&i| {
                        self.tree.is_live(i)
                            && self
                                .options
                                .max_level
                                .is_none_or(|d| d == 0 || self.tree.items[i].level < d)
                    })
                    .collect(),
            );
        }
        let discovered = if let Some(known) = &mut self.partial {
            // Newly discovered siblings are not recursively scheduled.
            // Their own direct child lists are read on demand.
            for i in before..self.tree.items.len() {
                self.tree.items.set_expanded(i, false);
            }
            known.insert(parent)
        } else {
            false
        };
        Some((updated, discovered))
    }

    fn cancel_validation(&mut self) {
        self.validation = None;
        self.retry_validation = None;
    }
    fn start_validation(&mut self, target: String) {
        self.start_validation_mode(target, false);
    }
    fn start_validation_mode(&mut self, target: String, priority: bool) {
        // The entire cached local model is already being audited. Navigation
        // within it must not launch an additional per-folder read.
        if self.disk_hint || (self.restoring_disk && self.scan.is_some()) {
            return;
        }
        self.cancel_validation();
        self.auto.cancel_read();
        let root = PathBuf::from(&self.drive);
        let target_path = Path::new(&target);
        // A newly typed or newly created path may not exist in the
        // cached model yet. Its nearest known ancestor must be checked
        // even if that ancestor's last observation is still fresh.
        if self.tree.find_path(&target).is_none() {
            if let Some(parent) = target_path
                .ancestors()
                .skip(1)
                .find(|p| self.tree.find_path(&p.to_string_lossy()).is_some())
            {
                self.observed.remove(parent);
            }
        }
        // A cached search candidate is only a hint. Verify the entire
        // ancestor chain using fresh ordinary directory access, independent
        // of the full scan and without borrowing any unverified cache nodes.
        let empty = Observations::new();
        let paths = path_queries(
            &root,
            target_path,
            if priority { &empty } else { &self.observed },
        );
        if paths.is_empty() || (priority && paths.len() > 100) {
            return;
        }
        let Some(slot) = AutomaticReader::acquire() else {
            self.retry_validation = Some((target, self.address.clone(), priority));
            if let Some(ctx) = &self.wake {
                ctx.request_repaint_after(Duration::from_millis(250));
            }
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let options = self.options.clone();
        let wake = self.wake.clone();
        if thread::Builder::new()
            .name("ndr-f10-path-check".into())
            .spawn(move || {
                let _slot = slot;
                let mut results = Vec::with_capacity(paths.len());
                for (index, path) in paths.iter().enumerate() {
                    if flag.load(Ordering::Relaxed) {
                        return;
                    }
                    let Some((names, stamp)) =
                        folder_snapshot::read_branch(path, &options, &flag, priority)
                    else {
                        break;
                    };
                    if priority
                        && paths.get(index + 1).is_some_and(|next| {
                            let name = next
                                .file_name()
                                .map(|n| n.to_string_lossy())
                                .unwrap_or_default();
                            !names.iter().any(|n| {
                                n == name.as_ref() || n.to_lowercase() == name.to_lowercase()
                            })
                        })
                    {
                        break;
                    }
                    results.push(BranchObservation {
                        path: path.clone(),
                        names,
                        at: Instant::now(),
                        stamp,
                    });
                }
                if !flag.load(Ordering::Relaxed) {
                    let _ = tx.send(results);
                }
                if let Some(ctx) = wake {
                    ctx.request_repaint();
                }
            })
            .is_ok()
        {
            self.validation = Some(PathValidation {
                cancel,
                receiver: rx,
                target,
                shown: self.address.clone(),
                priority,
            });
        }
    }
    fn poll_validation(&mut self) -> bool {
        if self.find_active() {
            return false;
        }
        if self.validation.is_none() {
            if let Some((target, shown, priority)) = self.retry_validation.take() {
                if shown == self.address {
                    self.start_validation_mode(target, priority);
                }
            }
        }
        let Some(validation) = &self.validation else {
            return false;
        };
        if validation.shown != self.address {
            self.cancel_validation();
            return false;
        }
        let observations = match validation.receiver.try_recv() {
            Ok(items) => items,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.cancel_validation();
                return false;
            }
        };
        let validation = self.validation.take().unwrap();
        if validation.cancel.load(Ordering::Relaxed) {
            return false;
        }
        let priority = validation.priority;
        if priority {
            // No partial success can authorize the candidate. The final
            // directory itself must have been opened and listed, and every
            // ancestor must have reported its child in the filtered listing.
            if self.scan.as_ref().and_then(|s| s.then_path.as_deref())
                != Some(validation.target.as_str())
                || !observations
                    .last()
                    .is_some_and(|o| o.path == Path::new(&validation.target))
            {
                return false;
            }
            if self.tree.is_empty() {
                self.tree = Tree::with_root(&self.drive);
                self.tree.assign_rows();
                self.partial = Some(CoverageSet::new());
                self.persistent = PersistentState::default();
            }
        }
        let selected = self.focused.map(|i| self.tree.full_path(i));
        let anchor = self.tree.row_starts.get(self.top_row).copied();
        let mut changed = false;
        let mut geometry_from: Option<usize> = None;
        for observation in observations {
            if let Some(parent) = self.tree.find_path(&observation.path.to_string_lossy()) {
                let affected_row = (self.tree.items[parent].expanded
                    && self.tree.is_visible(parent))
                .then_some(self.tree.items[parent].row);
                if let Some((updated, discovered)) =
                    self.reconcile_observed(parent, observation.names)
                {
                    observe(&mut self.observed, observation.path.clone(), observation.at);
                    let proof_changed = self
                        .persistent
                        .record(observation.path.clone(), observation.stamp);
                    self.dirty |= proof_changed || updated || discovered;
                    changed |= updated || discovered;
                    if updated {
                        if let Some(row) = affected_row {
                            geometry_from = Some(geometry_from.map_or(row, |old| old.min(row)));
                        }
                        self.changed_branches.push(observation.path);
                    }
                }
            }
        }
        if changed {
            self.dirty = true;
            if let Some(row) = geometry_from {
                self.tree.assign_rows_from(row);
            }
            if let Some(anchor) =
                anchor.filter(|&i| self.tree.is_live(i) && self.tree.is_visible(i))
            {
                self.top_row = self.tree.items[anchor].row;
            }
        }
        if let Some(item) = self.tree.find_path(&validation.target) {
            if priority {
                if let Some(scan) = self.scan.as_mut() {
                    scan.preview_ready = true;
                }
                self.focus(Some(item), 1);
                self.tree_focus = true;
                // Keep the full scan in flight but allow Enter immediately.
                // No incomplete path-only tree may overwrite the disk cache.
                return true;
            }
            if self.focused != Some(item) {
                self.focus(Some(item), 1);
            }
        } else if self.focused.is_some_and(|i| !self.tree.is_live(i)) {
            let nearest = selected
                .as_deref()
                .and_then(|path| {
                    Path::new(path)
                        .ancestors()
                        .find_map(|p| self.tree.find_path(&p.to_string_lossy()))
                })
                .or(self.tree.root);
            self.focus(nearest, 1);
        }
        self.top_row = self.top_row.min(
            self.tree
                .row_starts
                .len()
                .saturating_sub(self.rows_visible.max(1)),
        );
        changed
    }

    fn auto_visible_paths(&self) -> Vec<PathBuf> {
        let mut ids = Vec::with_capacity(AUTO_BRANCH_LIMIT);
        let mut add = |i: usize| {
            if ids.len() < AUTO_BRANCH_LIMIT && self.tree.is_live(i) && !ids.contains(&i) {
                ids.push(i);
            }
        };
        // Root and the selected chain are the high priority paths. The
        // parent of a selected directory is what reports its removal.
        if let Some(root) = self.tree.root {
            add(root);
        }
        let mut at = self.focused.filter(|&i| self.tree.is_live(i));
        while let Some(i) = at {
            add(i);
            at = self.tree.items[i].parent;
        }
        let mut at = self.tree.row_starts.get(self.top_row).copied();
        let max_row = self.top_row.saturating_add(self.rows_visible.max(1));
        while let Some(i) = at {
            let item = &self.tree.items[i];
            if item.row > max_row {
                break;
            }
            if let Some(parent) = item.parent {
                add(parent);
            }
            if item.expanded
                && self
                    .options
                    .max_level
                    .is_none_or(|d| d == 0 || item.level < d)
            {
                add(i);
            }
            at = self.tree.next_from_visible(i);
        }
        ids.into_iter()
            .map(|i| PathBuf::from(self.tree.full_path(i)))
            .collect()
    }
    fn auto_parent(&self, path: &Path) -> Option<usize> {
        let item = self.tree.find_path(&path.to_string_lossy())?;
        // Never redirect a stale result into a replacement branch with
        // a different name. Path equality ignores a trailing separator.
        (self.tree.is_live(item) && Path::new(&self.tree.full_path(item)) == path).then_some(item)
    }
    fn apply_auto_observations(&mut self, observations: Vec<BranchObservation>) -> bool {
        let selected = self.focused.filter(|&i| self.tree.is_live(i));
        let selected_path = selected.map(|i| self.tree.full_path(i));
        let follows_selection = selected_path.as_ref().is_some_and(|p| p == &self.address);
        let anchor = self.tree.row_starts.get(self.top_row).copied();
        let mut changed = false;
        let mut geometry_from: Option<usize> = None;
        for observation in observations {
            if self
                .observed
                .get(&observation.path)
                .is_some_and(|at| *at > observation.at)
            {
                continue;
            }
            let Some(parent) = self.auto_parent(&observation.path) else {
                continue;
            };
            let affected_row = (self.tree.items[parent].expanded && self.tree.is_visible(parent))
                .then_some(self.tree.items[parent].row);
            let before = self.tree.items.len();
            let was_complete = self.partial.is_none();
            let queued_recursive = self.auto.recursive.remove(&observation.path);
            let recursive = was_complete || self.auto.finishing_complete || queued_recursive;
            let Some((updated, discovered)) = self.reconcile_observed(parent, observation.names)
            else {
                continue;
            };
            if was_complete && self.partial.is_some() {
                self.auto.finishing_complete = true;
            }
            observe(&mut self.observed, observation.path.clone(), observation.at);
            let proof_changed = self
                .persistent
                .record(observation.path.clone(), observation.stamp);
            self.dirty |= proof_changed || updated || discovered;
            changed |= updated || discovered;
            if updated {
                if let Some(row) = affected_row {
                    geometry_from = Some(geometry_from.map_or(row, |old| old.min(row)));
                }
                self.changed_branches.push(observation.path);
                // A moved-in directory can already contain descendants.
                // Discover just those new branches, in bounded batches,
                // within the configured tree depth.
                for i in before..self.tree.items.len() {
                    let item = &self.tree.items[i];
                    if recursive
                        && item.parent == Some(parent)
                        && self
                            .options
                            .max_level
                            .is_none_or(|d| d == 0 || item.level < d)
                    {
                        let path = PathBuf::from(self.tree.full_path(i));
                        if self.auto.recursive.len() < AUTO_DIRTY_LIMIT
                            && self.auto.queue_dirty(path.clone())
                        {
                            self.auto.recursive.insert(path);
                        }
                    }
                }
            }
        }
        if changed {
            if let Some(search) = self.search.as_mut() {
                search.invalidate_model();
            }
            self.dirty = true;
            if let Some(row) = geometry_from {
                self.tree.assign_rows_from(row);
            }
            self.auto.invalidate_view();
            if let Some(anchor) =
                anchor.filter(|&i| self.tree.is_live(i) && self.tree.is_visible(i))
            {
                self.top_row = self.tree.items[anchor].row;
            }
            if let Some(i) = selected {
                if self.tree.is_live(i) {
                    if follows_selection {
                        self.address = self.tree.full_path(i);
                    }
                } else {
                    let typed = (!follows_selection).then(|| self.address.clone());
                    let nearest = selected_path
                        .as_deref()
                        .and_then(|p| {
                            Path::new(p)
                                .ancestors()
                                .skip(1)
                                .find_map(|p| self.auto_parent(p))
                        })
                        .or(self.tree.root);
                    self.focus(nearest, 1);
                    if let Some(typed) = typed {
                        self.address = typed;
                    }
                }
            }
            self.top_row = self.top_row.min(
                self.tree
                    .row_starts
                    .len()
                    .saturating_sub(self.rows_visible.max(1)),
            );
        }
        if self.auto.finishing_complete
            && self.auto.recursive.is_empty()
            && self.auto.dirty.is_empty()
        {
            if self.partial.as_ref().is_some_and(|known| {
                (0..self.tree.items.len()).all(|i| {
                    !self.tree.is_live(i)
                        || self
                            .options
                            .max_level
                            .is_some_and(|d| d != 0 && self.tree.items[i].level >= d)
                        || known.contains(&i)
                })
            }) {
                self.partial = None;
            }
            self.auto.finishing_complete = false;
        }
        changed
    }
    fn finish_auto_read(
        &mut self,
        paths: Vec<PathBuf>,
        mut observations: Vec<BranchObservation>,
        now: Instant,
    ) -> bool {
        // If a parent changed while the worker was running, do not briefly
        // publish an obsolete child's listing (including a same-name replacement).
        let superseded: HashSet<_> = paths
            .iter()
            .filter(|p| self.auto.dirty.iter().any(|new| p.starts_with(new)))
            .cloned()
            .collect();
        observations.retain(|o| !superseded.contains(&o.path));
        let successful: HashSet<_> = observations.iter().map(|o| o.path.clone()).collect();
        for path in paths {
            if superseded.contains(&path) {
                self.auto.queue_dirty(path);
                continue;
            }
            if successful.contains(&path) {
                self.auto.retry.remove(&path);
                continue;
            }
            if self.auto_parent(&path).is_none() {
                self.auto.retry.remove(&path);
                self.auto.recursive.remove(&path);
                continue;
            }
            let first = self.auto.note_failure(path.clone(), now);
            // The parent's complete observation, not an error from the
            // child, decides whether the child was actually removed.
            if first {
                if let Some(parent) = path.parent().filter(|p| self.auto_parent(p).is_some()) {
                    if !successful.contains(parent) && !self.auto.retry.contains_key(parent) {
                        self.auto.queue_dirty(parent.to_owned());
                    }
                }
            }
        }
        let changed = self.apply_auto_observations(observations);
        if changed {
            let stale: Vec<_> = self
                .auto
                .recursive
                .iter()
                .filter(|p| self.auto_parent(p).is_none())
                .cloned()
                .collect();
            for path in stale {
                self.auto.recursive.remove(&path);
                self.auto.retry.remove(&path);
            }
        }
        changed
    }
    fn update_branch(&mut self, ctx: &egui::Context) {
        if self.wake.is_none() || self.drive.is_empty() {
            return;
        }
        let root = PathBuf::from(&self.drive);
        self.auto.start_monitor(&root, ctx);
        if self.find_active() {
            self.auto.cancel_read();
            return;
        }
        // Notifications collected during a complete scan or a path check
        // remain queued. Never apply older observations over newer ones.
        if self.disk_hint
            || self.scan.is_some()
            || self.validation.is_some()
            || self.retry_validation.is_some()
        {
            return;
        }
        if self.tree.root.is_none() {
            return;
        }
        // Do not start the cached-view verification before the local
        // notification handle is armed, otherwise a change can slip
        // between verification and watcher registration.
        if self.auto.monitor.as_ref().is_some_and(|m| {
            !m.ready.load(Ordering::Acquire) && !m.finished.load(Ordering::Acquire)
        }) {
            ctx.request_repaint_after(AUTO_DEBOUNCE);
            return;
        }
        let now = Instant::now();
        let batch = self
            .auto
            .monitor
            .as_ref()
            .and_then(|m| m.inbox.lock().ok().map(|mut m| std::mem::take(&mut *m)));
        if let Some(batch) = batch {
            if batch.resync {
                self.auto.continuous_warm = false;
                self.auto.cancel_read();
                self.auto.invalidate_view();
                self.auto.next_audit = Some(now);
            } else {
                let mut parents: Vec<_> = batch.parents.into_iter().collect();
                parents.sort_unstable_by(|a, b| {
                    a.components()
                        .count()
                        .cmp(&b.components().count())
                        .then_with(|| a.cmp(b))
                });
                for relative in parents {
                    let path = root.join(relative);
                    if self.auto_parent(&path).is_some() {
                        // Expire earlier observations even if an older
                        // worker is still running. A subsequent read is
                        // queued after that worker drains.
                        self.observed.remove(&path);
                        self.auto.retry.remove(&path);
                        if !self.auto.queue_dirty(path) {
                            self.auto.cancel_read();
                        }
                    }
                }
            }
        }
        if let Some(read) = self.auto.read.as_ref() {
            match read.receiver.try_recv() {
                Ok(observations) => {
                    let read = self.auto.read.take().unwrap();
                    if self.finish_auto_read(read.paths.clone(), observations, now) {
                        ctx.request_repaint();
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    let read = self.auto.read.take().unwrap();
                    self.finish_auto_read(read.paths.clone(), Vec::new(), now);
                }
                Err(mpsc::TryRecvError::Empty) => return,
            }
        }
        for path in self.auto.due_retries(now) {
            if self.auto_parent(&path).is_none() {
                self.auto.retry.remove(&path);
                self.auto.recursive.remove(&path);
                continue;
            }
            let queued = self.auto.queue_dirty(path.clone());
            if let Some(retry) = self.auto.retry.get_mut(&path) {
                retry.due = if queued {
                    None
                } else {
                    Some(now + Duration::from_secs(1))
                };
            }
        }
        if let Some(due) = self.auto.next_retry() {
            ctx.request_repaint_after(due.saturating_duration_since(now));
        }
        let view = (
            self.focused,
            self.top_row,
            self.rows_visible,
            self.tree.row_starts.len(),
            self.tree.items.len(),
            self.tree.max_level,
        );
        if self.auto.view != Some(view) {
            let demand = self.auto_visible_paths();
            let initial = self.auto.demand.is_empty();
            let force_initial = initial && !self.auto.continuous_warm;
            self.auto.visible = demand
                .iter()
                .filter(|p| {
                    force_initial
                        || self.auto.visible.contains(p)
                        || (!self.auto.demand.contains(p) && !fresh(&self.observed, p))
                })
                .cloned()
                .collect();
            self.auto.continuous_warm = false;
            self.auto.demand = demand;
            self.auto.view = Some(view);
            self.auto.view_due = Some(now + AUTO_DEBOUNCE);
        }
        // Directory-name notification does not cover attribute/permission
        // changes. A slow bounded audit also covers lost notifications and
        // providers without a local notification handle.
        let interval = if self
            .auto
            .monitor
            .as_ref()
            .is_some_and(|m| m.ready.load(Ordering::Acquire))
        {
            Duration::from_secs(120)
        } else if observation_ttl(&root) == Duration::from_secs(30) {
            Duration::from_secs(30)
        } else {
            Duration::from_secs(60)
        };
        let due = *self.auto.next_audit.get_or_insert(now + interval);
        if due <= now {
            self.auto.visible = self.auto.demand.iter().cloned().collect();
            self.auto.view_due = Some(now + AUTO_DEBOUNCE);
            self.auto.next_audit = Some(now + interval);
        }
        if let Some(at) = self.auto.next_audit {
            ctx.request_repaint_after(at.saturating_duration_since(now));
        }
        if let Some(at) = self
            .auto
            .watch_retry
            .filter(|_| self.auto.monitor.is_none())
        {
            ctx.request_repaint_after(at.saturating_duration_since(now));
        }
        if let Some(at) = self.auto.next_read.filter(|at| *at > now) {
            ctx.request_repaint_after(at - now);
            return;
        }
        let visible_ready = self.auto.view_due.is_none_or(|at| at <= now);
        if !visible_ready {
            if let Some(at) = self.auto.view_due {
                ctx.request_repaint_after(at.saturating_duration_since(now));
            }
        }
        if self.auto.dirty.is_empty() && (!visible_ready || self.auto.visible.is_empty()) {
            return;
        }
        let Some(slot) = AutomaticReader::acquire() else {
            ctx.request_repaint_after(Duration::from_millis(250));
            return;
        };
        let mut work = Vec::with_capacity(AUTO_READ_BATCH);
        while work.len() < AUTO_READ_BATCH {
            let next = self.auto.dirty.pop_front().map(|p| (p, true)).or_else(|| {
                if visible_ready {
                    self.auto.visible.pop_front().map(|p| (p, false))
                } else {
                    None
                }
            });
            let Some((path, dirty)) = next else {
                break;
            };
            if self.auto_parent(&path).is_none() {
                self.auto.retry.remove(&path);
                self.auto.recursive.remove(&path);
                continue;
            }
            if (dirty
                || self
                    .auto
                    .retry
                    .get(&path)
                    .is_none_or(|r| r.due.is_none_or(|due| due <= now)))
                && !work.iter().any(|(p, _)| p == &path)
            {
                work.push((path, dirty));
            }
        }
        if work.is_empty() {
            return;
        }
        work.sort_by_key(|(p, _)| p.components().count());
        let paths: Vec<_> = work.iter().map(|(p, _)| p.clone()).collect();
        self.auto.visible.retain(|p| !paths.contains(p));
        self.auto.dirty.retain(|p| !paths.contains(p));
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let options = self.options.clone();
        let wake = ctx.clone();
        let worker = thread::Builder::new()
            .name("ndr-f10-auto-refresh".into())
            .spawn(move || {
                let _slot = slot;
                let mut observations = Vec::with_capacity(work.len());
                for (path, dirty) in work {
                    if flag.load(Ordering::Relaxed) {
                        return;
                    }
                    let at = Instant::now();
                    // A signalled branch always gets a fresh physical read.
                    // Ordinary viewport demand can reuse the main listing's
                    // exact identity/access/revision-checked observation.
                    // Remote and unsupported providers fall back to fresh I/O.
                    if let Some((names, stamp)) =
                        folder_snapshot::read_branch(&path, &options, &flag, dirty)
                    {
                        observations.push(BranchObservation {
                            path,
                            names,
                            at,
                            stamp,
                        });
                    }
                }
                if !flag.load(Ordering::Relaxed) {
                    let _ = tx.send(observations);
                    wake.request_repaint();
                }
            });
        if worker.is_ok() {
            self.auto.read = Some(AutoRead {
                cancel,
                receiver: rx,
                paths,
            });
            self.auto.next_read = Some(now + AUTO_DEBOUNCE);
        } else {
            for path in paths {
                self.auto.queue_dirty(path);
            }
            self.auto.next_read = Some(now + Duration::from_secs(1));
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    /// SetPath 0x7e91dc: if the folder exists, switch to its drive and, if it is in the tree, select it. Otherwise scan from the nearest ancestor present in the tree, graft, then select it.
    pub(super) fn set_path(&mut self, path: &str) {
        self.clear_quick_find();
        let path = path.trim_end_matches('\\');
        let path = if path.len() == 2 && path.ends_with(':') {
            format!("{path}\\")
        } else {
            path.to_owned()
        };
        let candidate = Path::new(&path);
        if path.is_empty() || (!candidate.is_absolute() && !candidate.is_dir()) {
            return;
        }
        let root = if !self.drive.is_empty() && candidate.starts_with(Path::new(&self.drive)) {
            self.drive.clone()
        } else {
            let default = (self.root_of)(&path);
            if native::direct_disk_hint(candidate) {
                default
            } else {
                self.warm
                    .matching_ancestor(candidate, &self.tree_folder, &self.options)
                    .unwrap_or(default)
            }
        };
        if !root.eq_ignore_ascii_case(&self.drive) {
            self.set_drive_to(&root, Some(path.clone()));
            if let Some(scan) = self.scan.as_mut() {
                scan.then_path = Some(path);
                return;
            }
        }
        if let Some(scan) = self.scan.as_mut() {
            scan.then_path = Some(path.clone());
            let prioritize = scan.initial_load && self.main_window;
            if scan.preview_ready {
                if let Some(item) = self.tree.find_path(&path) {
                    self.focus(Some(item), 1);
                    return;
                }
            }
            if prioritize {
                self.start_validation_mode(path, true);
            }
            return;
        }
        if let Some(item) = self.tree.find_path(&path) {
            if self
                .tree
                .full_path(item)
                .trim_end_matches('\\')
                .eq_ignore_ascii_case(path.trim_end_matches('\\'))
            {
                return self.focus(Some(item), 1);
            }
        }
        // An absent cached path needs only its ancestor chain and direct
        // children, not an unbounded recursive scan of the nearest
        // ancestor. Explicit F6 retains the full subtree scan.
        self.start_validation(path);
    }

    /// SetFocused 0x7e77a8 + AlignFocused(mode): expand so it is visible, align the row (0 top, 1 center, 2 bottom), and set the path field (TreeViewChange) to that path.
    pub(super) fn focus(&mut self, item: Option<usize>, mode: u8) {
        let Some(item) = item else { return };
        if self.focused != Some(item) {
            self.cancel_validation();
        }
        if !self.tree.is_visible(item) {
            self.tree.make_visible(item);
        }
        self.focused = Some(item);
        self.align(mode);
        self.address = self.tree.full_path(item);
        if let Some(scan) = self.scan.as_mut().filter(|s| s.preview_ready) {
            scan.then_path = Some(self.address.clone());
        }
    }

    /// AlignFocused 0x7e6390.
    fn align(&mut self, mode: u8) {
        let Some(item) = self.focused else { return };
        let row = self.tree.items[item].row;
        let visible = self.rows_visible.max(1);
        self.top_row = match mode {
            0 => row,
            1 if row < self.top_row => row,
            1 if row >= self.top_row.saturating_add(visible) => row + 1 - visible,
            1 => self.top_row,
            _ if row >= visible => row + 1 - visible,
            _ => 0,
        };
        self.top_row = self
            .top_row
            .min(self.tree.row_starts.len().saturating_sub(visible));
        self.reveal_focus = true;
    }

    fn after_move(&mut self, before: Option<usize>) {
        if let Some(item) = self.focused {
            if self.focused != before {
                self.cancel_validation();
                self.address = self.tree.full_path(item);
                if let Some(scan) = self.scan.as_mut().filter(|s| s.preview_ready) {
                    scan.then_path = Some(self.address.clone());
                }
                self.clear_quick_find();
                self.reveal_focus = true;
            }
        }
    }

    /// ArrowKey 0x7e7c3c(+ KeyDown 0x7e8284: 0x21~0x28 and '\' when Alt is not held).
    pub(super) fn arrow_key(&mut self, key: egui::Key, shift: bool, ctrl: bool) {
        self.clear_quick_find();
        let (Some(focused), Some(root)) = (self.focused, self.tree.root) else {
            return;
        };
        let visible = self.rows_visible.max(1);
        let tree = &self.tree;
        let row_of = |i: usize| tree.items[i].row;
        let last = tree.last.unwrap_or(root);
        // If the selected row is off-screen, just center it.
        if row_of(focused) < self.top_row || row_of(focused) >= self.top_row + visible {
            self.align(1);
            return;
        }
        let item = &tree.items[focused];
        let mut target = focused;
        let mut mode = None;
        match key {
            egui::Key::ArrowLeft => {
                if shift && self.expandable(focused) && item.expanded && focused != root {
                    self.expand(focused, false, false);
                    return;
                }
                if focused != root {
                    target = if ctrl {
                        tree.prev_visible(focused).unwrap_or(root)
                    } else {
                        item.parent.unwrap_or(root)
                    };
                    if row_of(target) < self.top_row {
                        mode = Some(0);
                    }
                }
            }
            egui::Key::ArrowRight => {
                if shift && !item.expanded && self.expandable(focused) {
                    self.expand(focused, true, false);
                    return;
                }
                if focused != last {
                    if let Some(next) = tree.next_visible(focused) {
                        target = next;
                        if row_of(next) >= self.top_row + visible {
                            mode = Some(2);
                        }
                    }
                }
            }
            egui::Key::ArrowUp => {
                if focused != root {
                    if shift {
                        if let Some(before) = tree.before(focused) {
                            target = before;
                        }
                    } else {
                        let level = item.level;
                        let mut at = tree.prev_visible(focused);
                        while let Some(i) = at {
                            if tree.items[i].level == level {
                                break;
                            }
                            at = tree.prev_visible(i);
                        }
                        target = at.or(item.parent).unwrap_or(root);
                    }
                    if row_of(target) < self.top_row {
                        mode = Some(0);
                    }
                }
            }
            egui::Key::ArrowDown => {
                if focused != last {
                    if shift {
                        if let Some(next) = item.next {
                            target = next;
                        }
                    } else {
                        let level = item.level;
                        let mut at = tree.next_visible(focused);
                        while let Some(i) = at {
                            if tree.items[i].level == level {
                                break;
                            }
                            at = tree.next_visible(i);
                        }
                        target = at.or_else(|| tree.next_visible(focused)).unwrap_or(focused);
                    }
                    if row_of(target) >= self.top_row + visible {
                        mode = Some(2);
                    }
                }
            }
            egui::Key::PageUp => {
                if focused != root {
                    let top = tree.row_starts.get(self.top_row).copied().unwrap_or(root);
                    if focused == top {
                        let mut at = focused;
                        while at != root && row_of(top).saturating_sub(row_of(at)) != visible {
                            match tree.prev_visible(at) {
                                Some(p) => at = p,
                                None => break,
                            }
                        }
                        target = at;
                    } else {
                        target = top;
                    }
                    mode = Some(0);
                }
            }
            egui::Key::PageDown => {
                if focused != last {
                    let goal = if self.top_row + visible - 1 == row_of(focused) {
                        self.top_row + visible * 2 - 1
                    } else {
                        self.top_row + visible - 1
                    };
                    let mut at = focused;
                    while at != last && row_of(at) != goal {
                        match tree.next_visible(at) {
                            Some(n) => at = n,
                            None => break,
                        }
                    }
                    target = at;
                    mode = Some(2);
                }
            }
            egui::Key::End => {
                if focused != last {
                    target = last;
                    mode = Some(2);
                }
            }
            egui::Key::Home | egui::Key::Backslash => {
                if focused != root {
                    target = root;
                    mode = Some(0);
                }
            }
            _ => return,
        }
        let before = self.focused;
        self.focused = Some(target);
        if let Some(mode) = mode {
            self.align(mode);
        }
        self.after_move(before);
    }

    fn find_active(&self) -> bool {
        !self.find.is_empty() || self.find_ime_base.is_some()
    }
    fn find_scan(&self) -> bool {
        matches!(self.after_full, Some(AfterFullScan::Find))
    }
    fn find_settled(&self, now: Instant) -> bool {
        self.find_ime_base.is_none() && self.find_due.is_none_or(|due| due <= now)
    }
    fn clear_quick_find(&mut self) {
        let active = self.find_active() || self.find_due.is_some() || self.find_scan();
        self.find.clear();
        self.find_due = None;
        self.find_missing = false;
        self.find_attempted = false;
        self.find_include_current = true;
        self.find_ime_base = None;
        self.find_work = None;
        if self.find_scan() {
            self.scan = None;
            self.after_full = None;
        }
        if active {
            self.auto.invalidate_view();
            if let Some(ctx) = &self.wake {
                ctx.request_repaint();
            }
        }
    }
    /// Search the committed in-memory tree, without filesystem reads or
    /// scheduling another scan. All edits in one input frame use one lookup.
    fn find_cached(&mut self, include_current: bool) {
        self.find_work = None;
        self.find_missing = false;
        if self.find.is_empty() {
            return;
        }
        let Some(from) = self
            .focused
            .filter(|&i| self.tree.is_live(i))
            .or(self.tree.root)
        else {
            self.find_missing = true;
            return;
        };
        // The same selected match needs neither another traversal nor
        // address reconstruction, scrolling or path allocation.
        if include_current && self.selected_matches_find() {
            if self.tree.items[from].row < self.top_row
                || self.tree.items[from].row
                    >= self.top_row.saturating_add(self.rows_visible.max(1))
            {
                self.align(1);
            }
            return;
        }
        self.find_work = Some(folder_tree::PrefixSearch::new(
            &self.tree,
            from,
            &self.find,
            include_current,
        ));
        self.advance_find_work();
    }
    fn advance_find_work(&mut self) {
        let Some(work) = self.find_work.as_mut() else {
            return;
        };
        match work.advance(&self.tree, SEARCH_FRAME_NODES, SEARCH_FRAME_BUDGET) {
            folder_tree::PrefixResult::Pending => {}
            folder_tree::PrefixResult::Found(item) => {
                self.find_work = None;
                self.find_missing = false;
                if self.focused != Some(item) {
                    self.focus(Some(item), 1);
                }
            }
            folder_tree::PrefixResult::Missing => {
                self.find_work = None;
                self.find_missing = true;
            }
        }
    }
    fn selected_matches_find(&self) -> bool {
        self.find.is_empty()
            || self
                .focused
                .filter(|&i| self.tree.is_live(i) && Some(i) != self.tree.root)
                .is_some_and(|i| {
                    self.tree.items[i]
                        .name
                        .to_lowercase()
                        .starts_with(&self.find.to_lowercase())
                })
    }
    fn recheck_quick_find(&mut self) {
        if self.find_active()
            && (self.find_work.is_some() || self.find_missing || !self.selected_matches_find())
        {
            self.find_cached(self.find_include_current);
        }
    }
    /// Original prefix search and Find Next. Automatic changes are queued,
    /// not applied, for the entire query (including pauses between keys).
    pub(super) fn quick_search(&mut self, include_current: bool) {
        if !self.find_active() {
            self.clear_quick_find();
            return;
        }
        self.cancel_validation();
        self.auto.cancel_read();
        self.find_due = Some(Instant::now() + QUICK_FIND_SETTLE);
        self.find_include_current = include_current;
        self.find_cached(include_current);
    }
    fn advance_quick_find(&mut self, ctx: &egui::Context, now: Instant) {
        if !self.find_active() {
            return;
        }
        if self.find_work.is_some() {
            self.advance_find_work();
            if self.find_work.is_some() {
                ctx.request_repaint();
                return;
            }
        }
        if self.find_ime_base.is_some() {
            return;
        }
        if let Some(due) = self.find_due.filter(|due| *due > now) {
            ctx.request_repaint_after(due - now);
            return;
        }
        if self.find_missing
            && self.partial.is_some()
            && self.scan.is_none()
            && !self.find_attempted
        {
            self.find_attempted = true;
            self.request_full(AfterFullScan::Find);
            ctx.request_repaint();
        }
    }
    fn quick_find_event(event: &egui::Event) -> bool {
        match event {
            egui::Event::Text(text) => text.chars().any(Self::find_char),
            egui::Event::Key {
                key: egui::Key::Backspace,
                pressed: true,
                modifiers,
                ..
            } => !modifiers.alt && !modifiers.ctrl,
            egui::Event::Ime(
                egui::ImeEvent::Preedit(_) | egui::ImeEvent::Commit(_) | egui::ImeEvent::Disabled,
            ) => true,
            _ => false,
        }
    }
    fn find_char(c: char) -> bool {
        !c.is_control() && !"\\/:*?\"<>|".contains(c)
    }
    fn apply_find_events(&mut self, events: &[egui::Event]) {
        let mut changed = false;
        let mut echoes =
            super::ime_input::CommitEchoes::new(events.iter().filter_map(|event| match event {
                egui::Event::Ime(ime) => Some(ime),
                _ => None,
            }));
        let composing = self.find_ime_base.is_some()
            || events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Ime(egui::ImeEvent::Preedit(_) | egui::ImeEvent::Commit(_))
                )
            });
        for (event_index, event) in events.iter().enumerate() {
            match event {
                egui::Event::Text(text)
                    if !echoes.consume(text) && self.find_ime_base.is_none() =>
                {
                    for c in text.chars().filter(|c| Self::find_char(*c)) {
                        self.find.push(c);
                        changed = true;
                    }
                }
                egui::Event::Key {
                    key: egui::Key::Backspace,
                    pressed: true,
                    modifiers,
                    ..
                } if !composing && !modifiers.alt && !modifiers.ctrl => {
                    changed |= self.find.pop().is_some();
                }
                egui::Event::Ime(egui::ImeEvent::Preedit(text)) => {
                    if !text.is_empty() || self.find_ime_base.is_some() {
                        let base = self.find_ime_base.get_or_insert_with(|| self.find.clone());
                        self.find = base
                            .chars()
                            .chain(text.chars().filter(|c| Self::find_char(*c)))
                            .collect();
                        changed = true;
                    }
                }
                egui::Event::Ime(egui::ImeEvent::Commit(text)) => {
                    if let Some(base) = self.find_ime_base.take() {
                        self.find = base;
                    }
                    self.find
                        .extend(text.chars().filter(|c| Self::find_char(*c)));
                    changed = true;
                }
                egui::Event::Ime(egui::ImeEvent::Disabled)
                    if !super::ime_input::commit_follows(&events[event_index + 1..]) =>
                {
                    if let Some(base) = self.find_ime_base.take() {
                        self.find = base;
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        if changed {
            self.quick_search(true);
        }
    }
    /// Right-aligned quick-find feedback in the toolbar immediately below
    /// the close button. The rectangle excludes every clickable menu item.
    fn paint_find_indicator(&self, ui: &egui::Ui, rect: egui::Rect) {
        if self.find.is_empty() || rect.width() < 8.0 {
            return;
        }
        let font = egui::FontId::proportional(super::BASE_TEXT_SIZE);
        let shown = self.find.to_ascii_uppercase();
        let galley = ui
            .painter()
            .layout_no_wrap(shown, font, ui.visuals().text_color());
        ui.painter().with_clip_rect(rect).galley(
            egui::pos2(
                rect.right() - galley.size().x,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            ui.visuals().text_color(),
        );
    }

    /// Use the already reserved toolbar gap. Never insert a progress row
    /// into the live tree for an explicit refresh (which shifts its scroll).
    fn paint_refresh_feedback(
        &mut self,
        ui: &egui::Ui,
        rect: egui::Rect,
        language: &compat::Language,
        input: bool,
    ) {
        let Some(refresh) = self.manual_refresh else {
            return;
        };
        let now = Instant::now();
        let active = refresh.finished.is_none();
        let (detail, symbol) = match refresh.finished {
            None => (
                language.text("formTreeScan.Form.Caption", "Reading folders"),
                "...",
            ),
            Some((outcome, at)) => {
                let remaining =
                    Duration::from_secs(3).saturating_sub(now.saturating_duration_since(at));
                if remaining.is_zero() {
                    self.manual_refresh = None;
                    return;
                }
                ui.ctx().request_repaint_after(remaining);
                match outcome {
                    ManualRefreshOutcome::Done => (
                        language.text("NDR.OP_TRANSFER_DONE", "Operation completed"),
                        "OK",
                    ),
                    ManualRefreshOutcome::Failed => (
                        language.text("NDR.OP_TRANSFER_OPERATION_FAILED", "Operation failed"),
                        "!",
                    ),
                    ManualRefreshOutcome::Cancelled => {
                        (language.text("NDR.NET_FTP_CANCELLED", "Cancelled"), "-")
                    }
                }
            }
        };
        if rect.width() < 16.0 {
            return;
        }
        let font = egui::FontId::proportional(super::BASE_TEXT_SIZE);
        let count = self
            .scan
            .as_ref()
            .filter(|_| active)
            .map(|s| s.count.load(Ordering::Relaxed))
            .unwrap_or(0);
        let description = if count > 0 {
            format!("{}: {detail} {count}", refresh.kind.shortcut())
        } else {
            format!("{}: {detail}", refresh.kind.shortcut())
        };
        let short = format!("{} {symbol}", refresh.kind.shortcut());
        let color = ui.visuals().text_color();
        let painter = ui.painter().with_clip_rect(rect);
        let full = painter.layout_no_wrap(description.clone(), font.clone(), color);
        let galley = if full.size().x <= rect.width() {
            full
        } else {
            painter.layout_no_wrap(short, font, color)
        };
        let shown = egui::Rect::from_min_size(
            egui::pos2(
                (rect.right() - galley.size().x).max(rect.left()),
                rect.center().y - galley.size().y * 0.5,
            ),
            egui::vec2(galley.size().x.min(rect.width()), galley.size().y),
        );
        painter.galley(shown.min, galley, color);
        let response = ui.interact(
            shown.expand(2.0).intersect(rect),
            egui::Id::new("ndr-tree-manual-refresh-feedback"),
            if active && input {
                egui::Sense::click()
            } else {
                egui::Sense::hover()
            },
        );
        let tooltip = if active {
            format!(
                "{description} / {}",
                language.text("formTreeScan.Caption.btnCancel", "Cancel")
            )
        } else {
            description
        };
        if response.on_hover_text(tooltip).clicked() && active && input {
            self.cancel_tree_scan();
            ui.ctx().request_repaint();
        }
    }

    /// Expand/Collapse (+ recursive) 0x7e4544/0x7e4498 — OneLevelExpandClick 0x42543c·RecurseExpandClick 0x42548c (Tag 1 = expand, 0 = collapse, on the
    /// selected item)·numpad +/−. If collapsing hides the selected item,
    /// select that item (MouseDown's HasAsParent).
    pub(super) fn expand(&mut self, item: usize, expanded: bool, recurse: bool) {
        self.clear_quick_find();
        if self.main_window && self.scan.as_ref().is_some_and(|scan| scan.initial_load) {
            self.preserve_initial_view = true;
        }
        if !self.tree.is_live(item) {
            return;
        }
        if expanded && recurse && self.partial.is_some() {
            self.request_full(AfterFullScan::Expand(self.tree.full_path(item)));
            return;
        }
        if expanded && !(self.restoring_disk && self.scan.is_some()) {
            self.auto
                .queue_dirty(PathBuf::from(self.tree.full_path(item)));
        }
        if let Some(ctx) = &self.wake {
            ctx.request_repaint();
        }
        self.auto.invalidate_view();
        self.tree.set_expanded(item, expanded, recurse);
        if let Some(focused) = self.focused {
            if !expanded && self.tree.has_as_parent(focused, item) {
                self.focus(Some(item), 1);
            }
        }
        self.dirty = true;
    }

    /// TreeExpandClick 0x4254f0: if there are three or more items, recursively expand or collapse each child of the root. When collapsing, select the root; when expanding, center it.
    pub(super) fn expand_all(&mut self, expanded: bool) {
        self.clear_quick_find();
        if self.main_window && self.scan.as_ref().is_some_and(|scan| scan.initial_load) {
            self.preserve_initial_view = true;
        }
        if expanded && self.partial.is_some() {
            self.request_full(AfterFullScan::ExpandAll);
            return;
        }
        let Some(root) = self.tree.root else { return };
        let changed = if expanded {
            self.tree.expand_all()
        } else {
            self.tree.set_children_expanded(root, false);
            true
        };
        if changed {
            self.auto.invalidate_view();
            self.dirty = true;
        }
        if expanded {
            self.align(1)
        } else {
            self.focus(Some(root), 0)
        }
    }

    /// LevelExpandClick 0x425604: for the selected item and its descendants, expand those shallower than (selected level + n) and collapse the rest.
    pub(super) fn expand_levels(&mut self, levels: usize) {
        self.clear_quick_find();
        self.auto.invalidate_view();
        let Some(focused) = self.focused else { return };
        if self.partial.is_some() {
            self.request_full(AfterFullScan::Levels(self.tree.full_path(focused), levels));
            return;
        }
        self.apply_levels(focused, levels);
    }

    fn apply_levels(&mut self, item: usize, levels: usize) {
        let selected = self.focused.filter(|&i| self.tree.is_live(i));
        let typed = selected
            .filter(|&i| self.tree.full_path(i) != self.address)
            .map(|_| self.address.clone());
        let base = self.tree.items[item].level;
        let end = base.saturating_add(levels);
        let mut at = Some(item);
        while let Some(i) = at {
            self.tree
                .items
                .set_expanded(i, self.tree.items[i].level < end);
            at = self
                .tree
                .next_any(i)
                .filter(|n| self.tree.items[*n].level > base);
        }
        self.tree.assign_rows();
        // A deferred command still applies to its original branch, while
        // a newer user selection stays put. If the requested collapse hides
        // that selection, use its closest visible ancestor and retain any
        // path the user is currently editing.
        if let Some(selected) = selected.filter(|&i| !self.tree.is_visible(i)) {
            let mut visible = self.tree.items[selected].parent;
            while let Some(i) = visible {
                if self.tree.is_visible(i) {
                    break;
                }
                visible = self.tree.items[i].parent;
            }
            self.focus(visible.or(self.tree.root), 1);
            if let Some(address) = typed {
                self.address = address;
            }
        }
        self.top_row = self.top_row.min(
            self.tree
                .row_starts
                .len()
                .saturating_sub(self.rows_visible.max(1)),
        );
        self.auto.invalidate_view();
        self.dirty = true;
    }

    /// Legacy synchronous behavior retained for the parity fixture only.
    #[cfg(test)]
    fn remove_item(&mut self, i: usize) {
        if self
            .focused
            .is_some_and(|f| f == i || self.tree.has_as_parent(f, i))
        {
            self.focused = self.tree.items[i].parent;
        }
        self.tree.remove(i);
        self.dirty = true;
    }

    /// miShowHiddenFolderClick 0x4263e0 → SetShowHiddenFolder 0x7ea8b0: when turned off, remove hidden folders (and their descendants) from the tree;
    /// when turned on, RefreshFirstLevel 0x7e99e0 (reread the level just under the root, dropping missing folders and adding new ones).
    #[cfg(test)]
    pub(super) fn set_show_hidden(&mut self, on: bool) {
        if self.options.show_hidden == on {
            return;
        }
        self.options.show_hidden = on;
        self.cache_file = None;
        let Some(root) = self.tree.root else { return };
        if on {
            let names = folder_tree::child_folder_names(
                Path::new(&self.tree.full_path(root)),
                &self.options,
            );
            let children: Vec<usize> = self.tree.children(root).collect();
            for child in children {
                let gone = !Path::new(&self.tree.full_path(child)).is_dir()
                    || !names
                        .iter()
                        .any(|n| n.eq_ignore_ascii_case(&self.tree.items[child].name));
                if gone {
                    self.remove_item(child);
                }
            }
            for name in &names {
                if !self
                    .tree
                    .children(root)
                    .any(|c| self.tree.items[c].name.eq_ignore_ascii_case(name))
                {
                    self.tree.add_child(root, name);
                    self.dirty = true;
                }
            }
        } else {
            let mut at = self.tree.next_any(root);
            while let Some(i) = at {
                if !folder_tree::is_hidden_folder(Path::new(&self.tree.full_path(i))) {
                    at = self.tree.next_any(i);
                    continue;
                }
                // The next item after skipping the descendants of the item being removed.
                let mut next = self.tree.next_any(i);
                while let Some(n) = next.filter(|&n| self.tree.has_as_parent(n, i)) {
                    next = self.tree.next_any(n);
                }
                self.remove_item(i);
                at = next;
            }
        }
        self.tree.assign_rows();
        let focused = self.focused.or(self.tree.root);
        self.focus(focused, 1);
    }
}

impl Drop for FolderTreeForm {
    fn drop(&mut self) {
        if let Some(scan) = &self.scan {
            scan.cancel.store(true, Ordering::Relaxed);
        }
    }
}

const ROW_HEIGHT: f32 = 17.0;

/// Drawing metrics (CalculateParams 0x7e61e4): row height (+0x2c4), column width (+0x2d0), name column (+0x2c8 = column − 12), root column (+0x2cc = root name + 0x24, empty name 0x32).
struct Metrics {
    row: f32,
    column: f32,
    name: f32,
    root: f32,
}

fn text_width(ui: &egui::Ui, text: &str, font: &egui::FontId) -> f32 {
    ui.painter()
        .layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE)
        .size()
        .x
}

/// FUN_007e6544: truncate to the characters that fit within `max` and replace the last character with '~'.
fn fit_with_tilde(ui: &egui::Ui, text: &str, max: f32, font: &egui::FontId) -> String {
    // Keep the legacy scalar-prefix fit rule without allocating a
    // Vec<char> and an intermediate String for each width probe.
    let mut fit = 0;
    let mut before_last = 0;
    for end in text
        .char_indices()
        .skip(1)
        .map(|(i, _)| i)
        .chain(std::iter::once(text.len()))
        .filter(|&i| i != 0)
    {
        if text_width(ui, &text[..end], font) > max {
            break;
        }
        before_last = fit;
        fit = end;
    }
    if fit == 0 {
        return "~".into();
    }
    let mut out = String::with_capacity(before_last + 1);
    out.push_str(&text[..before_last]);
    out.push('~');
    out
}

fn item_x(form: &FolderTreeForm, metrics: &Metrics, item: usize) -> f32 {
    let level = form.tree.items[item].level;
    if Some(item) == form.tree.root {
        -form.scroll_x
    } else {
        (level as f32 - 1.0) * metrics.column + metrics.root - form.scroll_x
    }
}

/// A 16×16 folder drawn in place of the original image (ImageList index 0).
fn draw_folder_icon(painter: &egui::Painter, at: egui::Pos2, selected: bool) {
    let body = egui::Rect::from_min_size(at + egui::vec2(1.0, 4.0), egui::vec2(14.0, 10.0));
    let tab = egui::Rect::from_min_size(at + egui::vec2(1.0, 2.0), egui::vec2(6.0, 3.0));
    let fill = if selected {
        Color32::from_rgb(0xF0, 0xC8, 0x50)
    } else {
        Color32::from_rgb(0xE8, 0xBE, 0x48)
    };
    painter.rect_filled(tab, 1.0, fill);
    painter.rect_filled(body, 1.0, fill);
    painter.rect_stroke(
        body,
        1.0,
        egui::Stroke::new(1.0_f32, Color32::from_rgb(0xB0, 0x88, 0x20)),
        egui::StrokeKind::Inside,
    );
}

fn draw_drive_icon(painter: &egui::Painter, at: egui::Pos2) {
    let body = egui::Rect::from_min_size(at + egui::vec2(1.0, 5.0), egui::vec2(14.0, 7.0));
    painter.rect_filled(body, 1.0, Color32::from_rgb(0xC8, 0xC8, 0xC8));
    painter.rect_stroke(
        body,
        1.0,
        egui::Stroke::new(1.0_f32, Color32::from_rgb(0x70, 0x70, 0x70)),
        egui::StrokeKind::Inside,
    );
    painter.rect_filled(
        egui::Rect::from_min_size(at + egui::vec2(11.0, 9.0), egui::vec2(2.0, 1.0)),
        0.0,
        Color32::from_rgb(0x30, 0xC0, 0x30),
    );
}

/// TNXFolderTreeView Paint 0x7e7224 + DrawItem 0x7e6590.
fn paint_tree(
    ui: &egui::Ui,
    rect: egui::Rect,
    form: &FolderTreeForm,
    colors: &TreeColors,
    root_label: &str,
    metrics: &Metrics,
    font: &egui::FontId,
) {
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, 0.0, colors.back);
    let Some(root) = form.tree.root else { return };
    // Background text: drive name (100) top-right + volume name (30), in a color between the background and line colors.
    let mark = colors.back.lerp_to_gamma(colors.line, 0.25);
    let drive_text = form.tree.items[root].name.trim_end_matches('\\').to_owned();
    let big = egui::FontId::proportional(110.0_f32.min(rect.height() * 0.7).max(20.0));
    let galley = painter.layout_no_wrap(drive_text, big, mark);
    let drive_height = galley.size().y;
    painter.galley(
        egui::pos2(rect.right() - galley.size().x - 20.0, rect.top() + 6.0),
        galley,
        mark,
    );
    if !root_label.is_empty() {
        let label = painter.layout_no_wrap(
            root_label.to_owned(),
            egui::FontId::proportional(36.0_f32.min(rect.height() * 0.2).max(10.0)),
            mark,
        );
        painter.galley(
            egui::pos2(
                rect.right() - label.size().x - 20.0,
                rect.top() + drive_height + 6.0,
            ),
            label,
            mark,
        );
    }
    let line = egui::Stroke::new(1.0_f32, colors.line);
    let at = |x: f32, y: f32| rect.min + egui::vec2(x, y);
    let y_of = |i: usize| (form.tree.items[i].row as f32 - form.top_row as f32) * metrics.row;
    let half = (metrics.row / 2.0).floor();
    let Some(&top) = form.tree.row_starts.get(form.top_row) else {
        return;
    };
    // Ancestor-sibling line descending from above the top row.
    let mut ancestor = top;
    while form.tree.items[ancestor].level > 1 {
        let Some(parent) = form.tree.items[ancestor].parent else {
            break;
        };
        ancestor = parent;
        if let Some(next) = form.tree.items[ancestor].next {
            let next_row = form.tree.items[next].row;
            if form.tree.items[top].row < next_row {
                let x = item_x(form, metrics, ancestor) - 8.0;
                let end = ((next_row - form.tree.items[top].row) as f32 * metrics.row + half)
                    .min(rect.height());
                painter.line_segment([at(x, 0.0), at(x, end)], line);
            }
        }
    }
    let mut cursor = Some(top);
    while let Some(i) = cursor {
        if form.tree.items[i].row > form.top_row + form.rows_visible + 1 {
            break;
        }
        let x = item_x(form, metrics, i);
        if x <= rect.width() + 12.0 || form.focused == Some(i) {
            draw_item(
                ui,
                &painter,
                rect,
                form,
                colors,
                metrics,
                font,
                i,
                x,
                y_of(i),
            );
        }
        cursor = form.tree.next_from_visible(i);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_item(
    ui: &egui::Ui,
    painter: &egui::Painter,
    rect: egui::Rect,
    form: &FolderTreeForm,
    colors: &TreeColors,
    metrics: &Metrics,
    font: &egui::FontId,
    i: usize,
    x: f32,
    y: f32,
) {
    let tree = &form.tree;
    let item = &tree.items[i];
    let is_root = Some(i) == tree.root;
    let at = |dx: f32, dy: f32| rect.min + egui::vec2(dx, dy);
    let half = (metrics.row / 2.0).floor();
    let line = egui::Stroke::new(1.0_f32, colors.line);
    if !is_root {
        if !tree.is_first_child(i) {
            painter.line_segment([at(x - 8.0, y + half), at(x - 8.0, y)], line);
        }
        let reach = if !form.expandable(i) && tree.is_first_child(i) {
            5.0
        } else {
            0.0
        };
        painter.line_segment([at(x - 1.0, y + half), at(x - 8.0 - reach, y + half)], line);
        if let Some(next) = item.next {
            let end = (tree.items[next].row as f32 - item.row as f32) * metrics.row + y + 1.0;
            painter.line_segment([at(x - 8.0, y + half), at(x - 8.0, end)], line);
        }
        if form.expandable(i) {
            // 9×9 button (+0x308 collapsed "+", +0x310 expanded "−").
            let top = ((metrics.row - 9.0) / 2.0).floor();
            let button = egui::Rect::from_min_size(at(x - 12.0, y + top), egui::vec2(9.0, 9.0));
            painter.rect_filled(button, 0.0, colors.back);
            painter.rect_stroke(
                button,
                0.0,
                egui::Stroke::new(1.0_f32, colors.line),
                egui::StrokeKind::Inside,
            );
            let c = button.center();
            painter.line_segment(
                [egui::pos2(c.x - 2.0, c.y), egui::pos2(c.x + 2.5, c.y)],
                egui::Stroke::new(1.0_f32, colors.fore),
            );
            if !item.expanded {
                painter.line_segment(
                    [egui::pos2(c.x, c.y - 2.0), egui::pos2(c.x, c.y + 2.5)],
                    egui::Stroke::new(1.0_f32, colors.fore),
                );
            }
        }
    }
    let mut text = std::borrow::Cow::Borrowed(item.name.as_ref());
    let mut width = text_width(ui, &text, font);
    if item.child.is_some() && item.expanded {
        if !is_root {
            painter.line_segment(
                [at(x + 24.0, y + half), at(x + metrics.name, y + half)],
                line,
            );
        }
        let max = metrics.name - (if form.show_icon { 16.0 } else { 0.0 } + 8.0);
        if max < width {
            text = std::borrow::Cow::Owned(fit_with_tilde(ui, &text, max, font));
            width = max;
        }
    }
    let icon_shift = if form.show_icon { 18.0 } else { 2.0 };
    let mut text_rect = egui::Rect::from_min_max(
        at(x + icon_shift, y + 1.0),
        at(x + icon_shift + width + 1.0, y + metrics.row - 1.0),
    );
    let icon_top = ((metrics.row - 16.0) / 2.0).floor();
    let full = tree.full_path(i);
    let opened = form.opened.iter().any(|p| {
        p.trim_end_matches('\\')
            .eq_ignore_ascii_case(full.trim_end_matches('\\'))
    });
    let full_uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
    if form.show_icon {
        if is_root {
            match form.drive_icon() {
                Some(icon) => {
                    painter.image(
                        icon.id(),
                        egui::Rect::from_min_size(
                            at(x + 2.0, y + icon_top),
                            egui::vec2(16.0, 16.0),
                        ),
                        full_uv,
                        Color32::WHITE,
                    );
                }
                None => draw_drive_icon(painter, at(x + 2.0, y + icon_top)),
            }
        } else {
            match &form.folder_icon {
                Some(icon) => {
                    painter.image(
                        icon.id(),
                        egui::Rect::from_min_size(at(x, y + icon_top), egui::vec2(16.0, 16.0)),
                        full_uv,
                        Color32::WHITE,
                    );
                }
                None => draw_folder_icon(painter, at(x, y + icon_top), form.focused == Some(i)),
            }
        }
    }
    if is_root {
        text_rect = text_rect.translate(egui::vec2(2.0, 0.0));
    }
    if form.focused == Some(i) {
        // Selected row: background (NXTOPENED if an opened folder, otherwise NXTFOCUSED) + text (NXTBACK) + dark border.
        let fill = if opened {
            colors.opened
        } else {
            colors.focused
        };
        painter.rect_filled(text_rect, 0.0, fill);
        let selected_fore = super::skin_pane::readable_color(colors.back, fill, 4.5);
        let drawn = painter.text(
            text_rect.left_center(),
            egui::Align2::LEFT_CENTER,
            text.as_ref(),
            font.clone(),
            selected_fore,
        );
        super::tree_text_effects(painter, drawn, selected_fore, form.font_style);
        let frame = Color32::from_rgb(
            fill.r().saturating_sub(0x46),
            fill.g().saturating_sub(0x46),
            fill.b().saturating_sub(0x46),
        );
        painter.rect_stroke(
            text_rect.expand2(egui::vec2(1.0, 1.0)),
            0.0,
            egui::Stroke::new(1.0_f32, frame),
            egui::StrokeKind::Inside,
        );
        // Ancestor names not shown on this row are drawn in their columns (NXTHINT) — so the selected row reads like a path.
        let mut ancestor = i;
        while tree.items[ancestor].level > 0 {
            let Some(parent) = tree.items[ancestor].parent else {
                break;
            };
            ancestor = parent;
            if tree.items[ancestor].row == item.row {
                continue;
            }
            let ax = item_x(form, metrics, ancestor);
            let is_top = Some(ancestor) == tree.root;
            if !is_top && form.show_icon {
                match &form.folder_icon {
                    Some(icon) => {
                        painter.image(
                            icon.id(),
                            egui::Rect::from_min_size(at(ax, y + icon_top), egui::vec2(16.0, 16.0)),
                            full_uv,
                            Color32::WHITE.gamma_multiply(0.6),
                        );
                    }
                    None => draw_folder_icon(painter, at(ax, y + icon_top), false),
                }
            }
            let left =
                ax + if form.show_icon { 16.0 } else { 0.0 } + if is_top { 2.0 } else { 0.0 };
            let right = if is_top {
                ax + metrics.root - 16.0
            } else {
                ax + metrics.name - 6.0
            };
            let clip = egui::Rect::from_min_max(
                at(left, y + 1.0),
                at(right.max(left), y + metrics.row - 1.0),
            );
            let clipped = painter.with_clip_rect(clip.intersect(rect));
            let drawn = clipped.text(
                clip.left_center(),
                egui::Align2::LEFT_CENTER,
                &tree.items[ancestor].name,
                font.clone(),
                colors.hint,
            );
            super::tree_text_effects(&clipped, drawn, colors.hint, form.font_style);
        }
    } else {
        let color = if opened { colors.opened } else { colors.fore };
        let drawn = painter.text(
            text_rect.left_center(),
            egui::Align2::LEFT_CENTER,
            text.as_ref(),
            font.clone(),
            color,
        );
        super::tree_text_effects(painter, drawn, color, form.font_style);
    }
}

/// GetItemAt 0x7e8e84 / GetButtonAt 0x7e8de4: follow the first-child chain starting from the leftmost item of the clicked row.
fn hit(
    ui: &egui::Ui,
    form: &FolderTreeForm,
    metrics: &Metrics,
    font: &egui::FontId,
    local: egui::Vec2,
) -> (Option<usize>, Option<usize>) {
    let row = (local.y / metrics.row).floor() as isize + form.top_row as isize;
    if row < 0 {
        return (None, None);
    }
    let Some(&start) = form.tree.row_starts.get(row as usize) else {
        return (None, None);
    };
    let (px, mut item_hit, mut button_hit) = (local.x, None, None);
    let mut at = Some(start);
    while let Some(i) = at {
        if form.tree.items[i].row != row as usize {
            break;
        }
        let x = item_x(form, metrics, i);
        let item = &form.tree.items[i];
        if Some(i) == form.tree.root && form.scroll_x == 0.0 && row == 0 && px > 5.0 && px < 32.0 {
            item_hit = Some(i);
            break;
        }
        let width = text_width(ui, &item.name, font);
        let end = if item.child.is_some() && item.expanded && width > metrics.name {
            x + metrics.name
        } else {
            x + width + 19.0
        };
        if px >= x && px <= end {
            item_hit = Some(i);
            break;
        }
        if Some(i) != form.tree.root && form.expandable(i) && px >= x - 12.0 && px <= x - 3.0 {
            button_hit = Some(i);
        }
        at = item.child.filter(|_| item.expanded);
    }
    (item_hit, button_hit)
}

/// The number for F1~F10.
fn function_number(key: egui::Key) -> Option<usize> {
    use egui::Key::*;
    [F1, F2, F3, F4, F5, F6, F7, F8, F9, F10]
        .iter()
        .position(|k| *k == key)
        .map(|i| i + 1)
}

/// TNXButtonBar bbFunctions: "F2=이름 바꾸기;…" cells (HeadColor blue = key, text = function).
fn function_bar(ui: &mut egui::Ui, rect: egui::Rect, items: &[(String, String)]) -> Option<usize> {
    let mut clicked = None;
    if items.is_empty() {
        return None;
    }
    let width = rect.width() / items.len() as f32;
    let font = egui::FontId::proportional(12.0);
    for (n, (key, caption)) in items.iter().enumerate() {
        let cell = egui::Rect::from_min_size(
            rect.min + egui::vec2(width * n as f32, 0.0),
            egui::vec2(width, rect.height()),
        );
        let response = ui.interact(
            cell,
            egui::Id::new(("ndr-tree-funcbar", n)),
            egui::Sense::click(),
        );
        let caption_color = if response.hovered() {
            Color32::RED
        } else {
            ui.visuals().text_color()
        };
        let key_galley = ui.painter().layout_no_wrap(
            key.clone(),
            font.clone(),
            Color32::from_rgb(0x40, 0x60, 0xFF),
        );
        let key_width = key_galley.size().x;
        ui.painter().galley(
            cell.left_center() + egui::vec2(4.0, -key_galley.size().y / 2.0),
            key_galley,
            Color32::BLUE,
        );
        ui.painter().with_clip_rect(cell).text(
            cell.left_center() + egui::vec2(8.0 + key_width, 0.0),
            egui::Align2::LEFT_CENTER,
            caption,
            font.clone(),
            caption_color,
        );
        if response.clicked() {
            clicked = Some(n);
        }
    }
    clicked
}

/// Shared bounded scrollbar for the drive and result lists. Scroll offset is
/// not selection; wheel, track clicks and thumb drags only move the view.
fn scroll_list_top(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    id: egui::Id,
    top: &mut usize,
    count: usize,
    visible: usize,
    step: usize,
    input: bool,
    background: Color32,
) -> usize {
    let max = count.saturating_sub(visible);
    *top = (*top).min(max);
    if max == 0 {
        return *top;
    }
    if input && ui.rect_contains_pointer(rect) {
        let wheel = ui.input(|i| i.raw_scroll_delta.y);
        if wheel != 0.0 {
            *top = if wheel > 0.0 {
                top.saturating_sub(step)
            } else {
                top.saturating_add(step).min(max)
            };
        }
    }
    let track = egui::Rect::from_min_max(
        egui::pos2(rect.right() - 7.0, rect.top() + 1.0),
        rect.max - egui::vec2(1.0, 1.0),
    );
    let thumb_height = (track.height() * visible as f32 / count as f32)
        .max(12.0)
        .min(track.height());
    let travel = (track.height() - thumb_height).max(1.0);
    let response = ui.interact(
        track,
        id,
        if input {
            egui::Sense::click_and_drag()
        } else {
            egui::Sense::hover()
        },
    );
    if input && (response.clicked() || response.dragged() || response.drag_started()) {
        if let Some(p) = response.interact_pointer_pos() {
            // Click a track position or drag the thumb to it; clamp to the
            // last complete page instead of allowing empty trailing space.
            let fraction = ((p.y - track.top() - thumb_height * 0.5) / travel).clamp(0.0, 1.0);
            *top = (fraction * max as f32).round() as usize;
        }
    }
    let thumb = egui::Rect::from_min_size(
        track.min + egui::vec2(0.0, travel * *top as f32 / max as f32),
        egui::vec2(track.width(), thumb_height),
    );
    let painter = ui.painter().with_clip_rect(rect);
    let (track_color, thumb_color, _) = super::views::tree_scroll_colors(background);
    painter.rect_filled(track, 2.0, track_color);
    painter.rect_filled(
        thumb,
        2.0,
        if response.hovered() || response.dragged() {
            super::views::tree_glyph_color(background, false)
        } else {
            thumb_color
        },
    );
    *top
}

/// The original TfFolderTree window. Returned actions are handled by App. Tree navigation inside the window is handled here.
fn tree_command_enabled(form: &FolderTreeForm, command: &str) -> bool {
    if form.disk_hint
        && matches!(
            command,
            "rename" | "newFolder" | "delete" | "deletePermanent"
        )
    {
        return false;
    }
    form.scan.is_none()
        || form.find_scan()
        || matches!(
            command,
            "close"
                | "treeRefresh"
                | "treeRefreshFull"
                | "subRefresh"
                | "expand"
                | "collapse"
                | "findNext"
                | "properties"
                | "showHidden"
                | "collapseTree"
                | "collapseRecursive"
        )
}

pub(super) fn folder_tree_ui(
    ui: &mut egui::Ui,
    form: &mut FolderTreeForm,
    language: &compat::Language,
    colors: &TreeColors,
    size: egui::Vec2,
    input: bool,
    icons: &[Option<egui::TextureHandle>],
) -> Option<FolderTreeAction> {
    let text = |key: &str, fallback: &str| {
        language
            .raw(&format!("formFolderTree.{key}"))
            .unwrap_or_else(|| fallback.to_owned())
    };
    let plain =
        |key: &str, fallback: &str| super::favorites_dialog::access_key(&text(key, fallback)).0;
    let mut action = None;
    let quick_input = input
        && form.search.is_none()
        && form.tree_focus
        && !form.favorites_open
        && ui.input(|i| i.events.iter().any(FolderTreeForm::quick_find_event));
    let quick_pause = quick_input || form.find_active();
    if input && form.search.is_none() {
        if !quick_pause && form.poll_validation() {
            ui.ctx().request_repaint();
        }
    } else {
        form.cancel_validation();
    }
    // Never let a ready worker replace the tree before the first/new key
    // in this frame is processed. Cold modal scans must still complete.
    if (!quick_input || form.scan.as_ref().is_some_and(|s| !s.preview_ready)) && form.poll_scan() {
        ui.ctx().request_repaint();
    }
    if !cfg!(test) && input && !quick_input {
        form.update_branch(ui.ctx());
    }
    if form.scan.is_some()
        || form.validation.is_some()
        || form.retry_validation.is_some()
        || !form.queued_refresh.is_empty()
    {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(100));
    }
    let preparing = form
        .scan
        .as_ref()
        .is_some_and(|s| s.preview_ready && !s.initial_load)
        && !form.find_scan();
    let initial_progress = form.main_window && form.scan.as_ref().is_some_and(|s| s.initial_load);
    // Index work belongs to the tree. Even with the search overlay open,
    // show progress in the parent strip rather than a second status row.
    // Once the disk view is visible, its background audit must not resize
    // the tree or introduce a blocking/path-specific scan indicator.
    let background_restore =
        form.restoring_disk && form.scan.as_ref().is_some_and(|s| s.preview_ready);
    let manual_live = form.scan.as_ref().is_some_and(|s| s.preview_ready)
        && form.manual_refresh.is_some_and(|r| r.finished.is_none());
    let show_progress = !background_restore
        && !manual_live
        && (preparing || initial_progress || form.search.is_some() && form.scan.is_some());
    let scanning = form.scan.as_ref().is_some_and(|s| !s.preview_ready);
    let (area, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let at = |x: f32, y: f32, w: f32, h: f32| {
        egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h))
    };
    let (w, h) = (size.x, size.y);
    let menu_font = egui::FontId::proportional(12.0);
    let folder_w = text_width(ui, &plain("ToolButton.tbFolder", "Fold&er"), &menu_font) + 14.0;
    let tree_w = text_width(ui, &plain("ToolButton.tbTree", "&Tree"), &menu_font) + 14.0;
    let favorites_w = text_width(
        ui,
        &plain("ToolButton.tbFavorites", "Fa&vorites"),
        &menu_font,
    ) + 22.0;
    let search_w = text_width(ui, &plain("ToolButton.tbSearch", "Find Folder"), &menu_font) + 14.0;
    let desktop_end = 344.0
        + ((6.0 + folder_w + tree_w).max(82.0) + favorites_w + 8.0 - 166.0).max(0.0)
        + search_w;
    let actions = [
        plain("Caption.btnOk", "OK"),
        plain("Caption.btnCancel", "Cancel"),
    ];
    let action_font = egui::TextStyle::Button.resolve(ui.style());
    // Keep the original header row, but reserve the actual localized
    // button width before sizing the address field. A 70px wrapped button
    // could push the final letter of e.g. "Abbrechen" under the tree.
    let header_bw = actions
        .iter()
        .map(|label| {
            text_width(ui, label, &action_font) + 2.0 * ui.spacing().button_padding.x + 4.0
        })
        .fold(70.0_f32, f32::max)
        .ceil();
    let compact = w < 657.0 || h < 400.0 || desktop_end + 96.0 > w || 2.0 * header_bw + 179.0 > w;
    let body_top = if compact { 76.0 } else { 51.0 };
    let bw = if compact { (w - 14.0) / 2.0 } else { header_bw };
    let bh = if compact {
        super::original_dialogs::compact_button_height(ui, &actions, bw)
    } else {
        22.0
    };
    let tree_available = input && form.search.is_none() && !scanning;
    let tree_input = tree_available && !form.favorites_open;
    // Individual commands are still guarded by tree_command_enabled.
    // Keep refresh menu and function bar usable during a live audit.
    let full_tree_input = tree_input;
    let visuals = ui.visuals().clone();
    // tbMainMenu: menu buttons (text).
    let mut x = 2.0;
    // Compact menu captions occupy only their measured share of the first
    // row. Leave a stable query area at its right, even when not typing.
    let compact_menu_width = ((w - 100.0) / 2.0).max(40.0);
    let mut menu_action: Option<&'static str> = None;
    for (key, fallback, id) in [
        ("ToolButton.tbFolder", "Fold&er", "folder"),
        ("ToolButton.tbTree", "&Tree", "tree"),
    ] {
        let caption = plain(key, fallback);
        let width = if compact {
            (text_width(ui, &caption, &menu_font) + 14.0).min(compact_menu_width)
        } else {
            text_width(ui, &caption, &menu_font) + 14.0
        };
        let button_rect = at(x, 1.0, width, 20.0);
        let response = {
            // max_rect alone is not a widget size constraint in egui.
            // The Fluent form minimum height previously extended this
            // menu into the next row. Use an exact, clipped hit rectangle.
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt(("f10-menu", id))
                    .max_rect(button_rect),
            );
            child.set_clip_rect(child.clip_rect().intersect(button_rect));
            child.spacing_mut().interact_size.y = 18.0;
            child.spacing_mut().button_padding = egui::vec2(4.0, 1.0);
            child
                .add_enabled_ui(full_tree_input, |ui| {
                    ui.put(
                        button_rect,
                        super::dialog_focus::Button::new(
                            RichText::new(&caption).font(menu_font.clone()),
                        )
                        .truncate(),
                    )
                })
                .inner
                .on_hover_text(&caption)
        };
        debug_assert!(response.rect.bottom() <= button_rect.bottom() + 0.5);
        egui::Popup::menu(&response)
            .style(egui::containers::menu::menu_style)
            .show(|ui| {
                // DFM items (ShortCut shown as text on the right, like VCL). "@levels" = miLevelExpand submenu, "@hidden" = miShowHiddenFolder (checkmark).
                let items: &[(&str, &str, &str, &str)] = if id == "folder" {
                    &[
                        ("Menu.miDelete", "&D. Delete", "delete", "Alt+D"),
                        ("Menu.miRename", "&R. Rename", "rename", "Alt+R"),
                        (
                            "Menu.miCreateNewFolder",
                            "&F. New Folder",
                            "newFolder",
                            "Alt+K",
                        ),
                        ("-", "", "", ""),
                        (
                            "Menu.miProperties",
                            "&E. Properties",
                            "properties",
                            "Alt+Enter",
                        ),
                        ("-", "", "", ""),
                        ("Menu.miClose", "&C. Close", "close", ""),
                    ]
                } else {
                    &[
                        ("Menu.miExpand", "&E. Expand", "expand", "Shift+Right"),
                        ("Menu.miCollapse", "&C. Collapse", "collapse", "Shift+Left"),
                        ("-", "", "", ""),
                        (
                            "Menu.miExpandRecursive",
                            "&X. Expand All Subfolders",
                            "expandRecursive",
                            "Ctrl+Right",
                        ),
                        (
                            "Menu.miCollapseRecursive",
                            "&A. Collapse All Subfolders",
                            "collapseRecursive",
                            "Ctrl+Left",
                        ),
                        ("-", "", "", ""),
                        (
                            "Menu.miExpandTree",
                            "&T. Expand All",
                            "expandTree",
                            "Ctrl+Alt+Right",
                        ),
                        (
                            "Menu.miCollapseTree",
                            "&P. Collapse All",
                            "collapseTree",
                            "Ctrl+Alt+Left",
                        ),
                        ("-", "", "", ""),
                        ("Menu.miLevelExpand", "&V. Expand by Level", "@levels", ""),
                        ("-", "", "", ""),
                        (
                            "Menu.miSubRefresh",
                            "&S. Refresh Subfolders",
                            "subRefresh",
                            "F6 / Alt+S",
                        ),
                        (
                            "Menu.miTreeRefresh",
                            "&F. Refresh tree",
                            "treeRefresh",
                            "F5 / Alt+F",
                        ),
                        (
                            "Menu.miTreeRefreshFull",
                            "Force full rescan",
                            "treeRefreshFull",
                            "Ctrl+F5",
                        ),
                        ("-", "", "", ""),
                        (
                            "Menu.miShowHiddenFolder",
                            "&H. Show Hidden Folders",
                            "@hidden",
                            "",
                        ),
                        ("Menu.miFindNext", "&N. Find Next", "findNext", "Ctrl+L"),
                    ]
                };
                let mut choices = super::skin_pane::MenuChoices::new(ui, id);
                for (key, fallback, command, shortcut) in items {
                    match *command {
                        "" => {
                            ui.separator();
                        }
                        "@levels" => {
                            let opened = ui.menu_button(plain(key, fallback), |ui| {
                                let mut levels =
                                    super::skin_pane::MenuChoices::new(ui, "folder-tree-levels");
                                for n in 1..=5usize {
                                    let label = plain(
                                        &format!("Menu.miLevelExpand{n}"),
                                        &format!("&{n} Level"),
                                    );
                                    let response = ui.add_enabled(
                                        tree_command_enabled(form, "level1"),
                                        super::dialog_focus::Button::new(label)
                                            .shortcut_text(format!("Alt+{n}")),
                                    );
                                    levels.item(
                                        &response,
                                        ["level1", "level2", "level3", "level4", "level5"][n - 1],
                                        response.clicked(),
                                    );
                                }
                                if let Some(command) = levels.finish(ui) {
                                    menu_action = Some(command);
                                }
                            });
                            choices.block(&opened.response);
                        }
                        "@hidden" => {
                            // miTreeClick 0x426668: on opening the menu, miShowHiddenFolder.Checked = tshowhidden.
                            let response = super::skin_pane::menu_check_button(
                                ui,
                                true,
                                form.options.show_hidden,
                                false,
                                egui::Button::new(plain(key, fallback)),
                            );
                            choices.item(&response, "showHidden", response.clicked());
                        }
                        _ => {
                            let response = ui.add_enabled(
                                tree_command_enabled(form, command),
                                egui::Button::new(plain(key, fallback)).shortcut_text(*shortcut),
                            );
                            choices.item(&response, *command, response.clicked());
                        }
                    }
                }
                if let Some(command) = choices.finish(ui) {
                    if menu_action.is_none() {
                        menu_action = Some(command);
                    }
                }
            });
        x += width + 2.0;
    }
    // tbFavorites(82, DropdownMenu pmFavorites, Hint F11).
    let favorites_caption = plain("ToolButton.tbFavorites", "Fa&vorites");
    // If the text is wider than the original positions (82·166·344), push it right by that much.
    let favorites_left = x.max(82.0);
    let favorites_button = if compact {
        at(2.0, 22.0, (w - 8.0) / 2.0, 22.0)
    } else {
        at(
            favorites_left,
            0.0,
            text_width(ui, &favorites_caption, &menu_font) + 22.0,
            22.0,
        )
    };
    let shift = (favorites_button.right() - area.min.x + 8.0 - 166.0).max(0.0);
    let favorites_response = ui
        .interact(
            favorites_button,
            egui::Id::new("ndr-tree-favorites"),
            egui::Sense::click(),
        )
        .on_hover_text("F11");
    if favorites_response.hovered() || form.favorites_open {
        ui.painter()
            .rect_filled(favorites_button, 2.0, visuals.widgets.hovered.weak_bg_fill);
    }
    ui.painter().text(
        favorites_button.left_center() + egui::vec2(6.0, 0.0),
        egui::Align2::LEFT_CENTER,
        format!("{favorites_caption} ▼"),
        menu_font.clone(),
        visuals.text_color(),
    );
    if favorites_response.clicked() && tree_available {
        form.favorites_open = !form.favorites_open;
    }
    // tbSearch(344, Hint Ctrl+F): tbSearchClick.
    let search_caption = plain("ToolButton.tbSearch", "Find Folder");
    let search_button = if compact {
        at(w / 2.0 + 2.0, 22.0, (w - 8.0) / 2.0, 22.0)
    } else {
        at(
            344.0 + shift,
            0.0,
            text_width(ui, &search_caption, &menu_font) + 14.0,
            22.0,
        )
    };
    let search_response = ui
        .interact(
            search_button,
            egui::Id::new("ndr-tree-search"),
            egui::Sense::click(),
        )
        .on_hover_text("Ctrl+F");
    if search_response.hovered() {
        ui.painter()
            .rect_filled(search_button, 2.0, visuals.widgets.hovered.weak_bg_fill);
    }
    ui.painter().text(
        search_button.center(),
        egui::Align2::CENTER_CENTER,
        &search_caption,
        menu_font.clone(),
        visuals.text_color(),
    );
    let mut open_search =
        search_response.clicked() && input && form.search.is_none() && !form.favorites_open;
    // tbDesktop·tbMyDoc·tbMyPic·tbMyMusic·tbMyVideo (Left 166~302, 34 spacing): SpecialFolderClick.
    let special = [
        ("Hint.tbDesktop", "Desktop (Ctrl+D)", "desktop"),
        ("Hint.tbMyDoc", "Documents (Ctrl+G)", "documents"),
        ("Hint.tbMyPic", "Pictures (Ctrl+Q)", "pictures"),
        ("Hint.tbMyMusic", "Music (Ctrl+S)", "music"),
        ("Hint.tbMyVideo", "Videos (Ctrl+O)", "videos"),
    ];
    let mut special_click = None;
    for (n, (key, fallback, id)) in special.iter().enumerate() {
        let button = if compact {
            at(2.0 + n as f32 * 34.0, 44.0, 30.0, 22.0)
        } else {
            at(166.0 + shift + 34.0 * n as f32, 0.0, 30.0, 22.0)
        };
        let response = ui
            .interact(
                button,
                egui::Id::new(("ndr-tree-special", n)),
                egui::Sense::click(),
            )
            .on_hover_text(text(key, fallback));
        if response.hovered() {
            ui.painter()
                .rect_filled(button, 2.0, visuals.widgets.hovered.weak_bg_fill);
        }
        match icons.get(n).cloned().flatten() {
            Some(texture) => {
                ui.painter().image(
                    texture.id(),
                    egui::Rect::from_center_size(button.center(), egui::vec2(18.0, 18.0)),
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            None => {
                ui.painter().text(
                    button.center(),
                    egui::Align2::CENTER_CENTER,
                    text(key, fallback)
                        .chars()
                        .next()
                        .unwrap_or('?')
                        .to_string(),
                    egui::FontId::proportional(12.0),
                    visuals.text_color(),
                );
            }
        }
        if response.clicked() && tree_input {
            special_click = Some(*id);
        }
    }
    ui.painter().hline(
        area.min.x..=area.max.x,
        area.min.y + if compact { 66.0 } else { 22.0 },
        visuals.widgets.noninteractive.bg_stroke,
    );
    // pTop: path field and buttons.
    let address_caption = plain("Caption.lAddress", "Path:");
    let address_left = (text_width(ui, &address_caption, &menu_font) + 16.0)
        .max(49.0)
        .min(if compact {
            w * 0.60
        } else {
            w - 2.0 * bw - 130.0
        });
    let address_top = if compact { 67.0 } else { 26.0 };
    let address_label_rect = at(3.0, address_top + 3.0, address_left - 6.0, 16.0);
    // Use exactly the measured font; a differently sized default Label
    // font previously elided even short translations.
    let address_response = ui.interact(
        address_label_rect,
        ui.id().with("tree-address-label"),
        egui::Sense::hover(),
    );
    ui.painter().with_clip_rect(address_label_rect).text(
        address_label_rect.left_center(),
        egui::Align2::LEFT_CENTER,
        &address_caption,
        menu_font.clone(),
        visuals.text_color(),
    );
    address_response.on_hover_text(address_caption);
    let address_id = egui::Id::new("ndr-folder-tree-address");
    let address = ui
        .add_enabled_ui(tree_input, |ui| {
            ui.put(
                at(
                    address_left,
                    address_top,
                    if compact {
                        w - address_left - 3.0
                    } else {
                        (w - address_left - 2.0 * bw - 19.0).max(80.0)
                    },
                    21.0,
                ),
                super::form_widgets::text_edit(&mut form.address).id(address_id),
            )
        })
        .inner;
    if address.clicked() || address.has_focus() {
        form.clear_quick_find();
        form.tree_focus = false;
    }
    let address_enter = address.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    let ok = ui
        .add_enabled_ui(tree_input, |ui| {
            ui.put(
                if compact {
                    at(4.0, h - bh - 3.0, bw, bh)
                } else {
                    at(w - 2.0 * bw - 6.0, 26.0, bw, 22.0)
                },
                super::dialog_focus::Button::new(
                    RichText::new(&actions[0]).font(action_font.clone()),
                )
                .truncate(),
            )
        })
        .inner
        .on_hover_text(&actions[0])
        .clicked();
    let cancel = ui
        .add_enabled_ui(tree_input || initial_progress && input, |ui| {
            ui.put(
                if compact {
                    at(w - bw - 4.0, h - bh - 3.0, bw, bh)
                } else {
                    at(w - bw, 26.0, bw, 22.0)
                },
                super::dialog_focus::Button::new(RichText::new(&actions[1]).font(action_font))
                    .truncate(),
            )
        })
        .inner
        .on_hover_text(&actions[1])
        .clicked();
    // pMain.
    let top = if compact { body_top + 15.0 } else { body_top };
    let progress_height = if show_progress { 24.0 } else { 0.0 };
    let main = at(
        0.0,
        top,
        w,
        (h - top - if compact { bh + 7.0 } else { 19.0 } - progress_height).max(22.0),
    );
    ui.painter().rect_stroke(
        main,
        0.0,
        visuals.widgets.noninteractive.bg_stroke,
        egui::StrokeKind::Inside,
    );
    let drives_rect = egui::Rect::from_min_size(
        main.min + egui::vec2(1.0, 1.0),
        egui::vec2(43.0, main.height() - 2.0),
    );
    // pDrivesPaint 0x426800: white → F0F0F0 background.
    let drive_back = colors
        .back
        .lerp_to_gamma(super::views::tree_glyph_color(colors.back, false), 0.06);
    let (_, _, drive_edge) = super::views::tree_scroll_colors(colors.back);
    ui.painter().rect_filled(drives_rect, 0.0, drive_back);
    ui.painter().vline(
        drives_rect.right() + 0.5,
        drives_rect.y_range(),
        egui::Stroke::new(1.0_f32, drive_edge),
    );
    let mut picked_drive = None;
    let drive_count = form.drives.len();
    let visible_drives = ((drives_rect.height() / 26.0).floor() as usize).max(1);
    let first_drive = scroll_list_top(
        ui,
        drives_rect,
        ui.id().with("ndr-tree-drive-scroll"),
        &mut form.top_drive,
        drive_count,
        visible_drives,
        1,
        tree_input && !form.favorites_open,
        drive_back,
    );
    for (n, (root, _)) in form
        .drives
        .iter()
        .enumerate()
        .skip(first_drive)
        .take(visible_drives)
    {
        let caption = root.to_string_lossy().trim_end_matches('\\').to_owned();
        let button = egui::Rect::from_min_size(
            drives_rect.min + egui::vec2(1.0, 26.0 * (n - first_drive) as f32),
            egui::vec2(
                if drive_count > visible_drives {
                    34.0
                } else {
                    41.0
                },
                24.0,
            ),
        )
        .intersect(drives_rect);
        let down = (form.root_of)(&root.to_string_lossy()).eq_ignore_ascii_case(&form.drive);
        let response = ui
            .interact(
                button,
                egui::Id::new(("ndr-tree-drive", n)),
                egui::Sense::click(),
            )
            .on_hover_text(format!("{}  {}", root.display(), form.drives[n].1));
        let fill = if down {
            colors.focused
        } else if response.hovered() {
            drive_back.lerp_to_gamma(colors.focused, 0.20)
        } else {
            drive_back
        };
        let drive_fore = super::views::tree_glyph_color(fill, true);
        if down || response.hovered() {
            ui.painter().rect(
                button,
                2.0,
                fill,
                egui::Stroke::new(1.0_f32, colors.focused),
                egui::StrokeKind::Inside,
            );
        }
        // FUN_00424ec4: each button has text (drive) and a 16×16 shell icon.
        match form.drive_icons.get(n).cloned().flatten() {
            Some(icon) => {
                let icon_size = if drive_count > visible_drives {
                    12.0
                } else {
                    16.0
                };
                let icon_rect = egui::Rect::from_min_size(
                    egui::pos2(
                        button.left()
                            + if drive_count > visible_drives {
                                1.0
                            } else {
                                3.0
                            },
                        button.center().y - icon_size / 2.0,
                    ),
                    egui::vec2(icon_size, icon_size),
                );
                ui.painter().image(
                    icon.id(),
                    icon_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
                ui.painter().with_clip_rect(button).text(
                    egui::pos2(icon_rect.right() + 2.0, button.center().y),
                    egui::Align2::LEFT_CENTER,
                    caption,
                    egui::FontId::proportional(11.0),
                    drive_fore,
                );
            }
            None => {
                ui.painter().with_clip_rect(button).text(
                    button.center(),
                    egui::Align2::CENTER_CENTER,
                    caption,
                    egui::FontId::proportional(12.0),
                    drive_fore,
                );
            }
        }
        if response.clicked() && tree_input {
            picked_drive = Some(root.to_string_lossy().into_owned());
        }
    }
    let tree_rect = egui::Rect::from_min_max(
        egui::pos2(drives_rect.right() + 1.0, main.top() + 1.0),
        main.max - egui::vec2(1.0, 1.0),
    );
    let font = egui::FontId::new(
        form.font_size,
        egui::FontFamily::Name(super::TREE_FONT_FAMILY.into()),
    );
    let root_name = form
        .tree
        .root
        .map(|r| form.tree.items[r].name.to_string())
        .unwrap_or_default();
    let root_width = text_width(ui, &root_name, &font);
    let row = (ui.fonts_mut(|fonts| fonts.row_height(&font)).ceil() + 2.0).max(ROW_HEIGHT);
    let metrics = Metrics {
        row,
        column: form.column.max(40.0),
        name: form.column.max(40.0) - 12.0,
        root: if root_name.is_empty() {
            50.0
        } else {
            root_width + 36.0
        },
    };
    form.rows_visible = ((tree_rect.height() / metrics.row).floor() as usize).max(1);
    form.top_row = form
        .top_row
        .min(form.tree.row_starts.len().saturating_sub(form.rows_visible));
    if std::mem::take(&mut form.reveal_focus) {
        if let Some(i) = form.focused {
            let item = &form.tree.items[i];
            if item.row < form.top_row {
                form.top_row = item.row;
            } else if item.row >= form.top_row + form.rows_visible {
                form.top_row = item.row + 1 - form.rows_visible;
            }
            let left = item_x(form, &metrics, i) + form.scroll_x;
            let width = (text_width(ui, &item.name, &font) + 24.0).min(tree_rect.width());
            form.scroll_x = super::views::tree_reveal_axis(
                form.scroll_x,
                tree_rect.width(),
                left.max(0.0),
                width,
            );
        }
    }
    let max_x = (metrics.root + metrics.column * form.tree.max_level as f32 + metrics.column
        - tree_rect.width())
    .max(0.0);
    form.scroll_x = form.scroll_x.clamp(0.0, max_x);
    let root_label = form
        .drives
        .iter()
        .find(|(r, _)| (form.root_of)(&r.to_string_lossy()).eq_ignore_ascii_case(&form.drive))
        .map(|(_, l)| l.clone())
        .unwrap_or_default();
    paint_tree(ui, tree_rect, form, colors, &root_label, &metrics, &font);
    let tree_response = ui.interact(
        tree_rect,
        egui::Id::new("ndr-folder-tree-view"),
        egui::Sense::click(),
    );
    if tree_input {
        if tree_response.clicked()
            || tree_response.double_clicked()
            || tree_response.secondary_clicked()
        {
            form.clear_quick_find();
            form.tree_focus = true;
            ui.memory_mut(|m| m.surrender_focus(address_id));
            if let Some(pos) = tree_response.interact_pointer_pos() {
                let (item, button) = hit(ui, form, &metrics, &font, pos - tree_rect.min);
                if let Some(item) = item {
                    let before = form.focused;
                    form.focused = Some(item);
                    if form.tree.items[item].row > form.top_row + form.rows_visible - 1 {
                        form.align(2);
                    }
                    form.after_move(before);
                    form.reveal_focus = false;
                    // TreeViewDblClick 0x4249d4: the item under the cursor (GetItemAt) is accepted with its full path (FUN_00424a68).
                    if tree_response.double_clicked() {
                        action = Some(FolderTreeAction::Accept(form.tree.full_path(item)));
                    }
                } else if let Some(button) = button {
                    let expanded = form.tree.items[button].expanded;
                    form.expand(button, !expanded, false);
                }
            }
        }
        let scroll = ui.input(|i| i.raw_scroll_delta);
        if tree_response.hovered() && scroll != egui::Vec2::ZERO {
            if scroll.y.abs() >= scroll.x.abs() {
                let rows = form.tree.row_starts.len().saturating_sub(form.rows_visible);
                let step = if scroll.y > 0.0 { -3isize } else { 3 };
                form.top_row = (form.top_row as isize + step).clamp(0, rows as isize) as usize;
            } else {
                form.scroll_x = (form.scroll_x - scroll.x).clamp(0.0, max_x);
            }
        }
    }
    // bbFunctions.
    let entries: Vec<(String, String)> = text(
        "ButtonBar.bbFunctions",
        "F2=Rename;F3=Find Next;F5=Refresh;F6=Refresh Subfolders;F7=New Folder;F9=Properties",
    )
    .split(';')
    .filter_map(|p| p.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned())))
    .collect();
    let bar = at(0.0, h - 19.0, w, 19.0);
    // On narrow screens the menu entries and keyboard shortcuts remain
    // available; the fixed OK/Cancel footer replaces the cramped F-key bar.
    let bar_click = if compact {
        None
    } else {
        function_bar(ui, bar, &entries).filter(|_| full_tree_input)
    };
    // TfTreeScan(547×102): lPath(8,19 531, path elided), lCount(8,43), btnCancel(244,70 75×25).
    let mut scan_cancel = false;
    if let Some(scan) = form.scan.as_ref().filter(|_| show_progress) {
        let rect = egui::Rect::from_min_size(main.left_bottom(), egui::vec2(w, progress_height));
        let caption = plain("Caption.btnCancel", "Cancel");
        let cancel_width = (text_width(ui, &caption, &menu_font) + 20.0).min(w * 0.45);
        let button = egui::Rect::from_min_size(
            rect.right_top() - egui::vec2(cancel_width + 3.0, -2.0),
            egui::vec2(cancel_width, 20.0),
        );
        let status = language
            .raw("formTreeScan.Form.Caption")
            .unwrap_or_else(|| "Scanning...".into());
        ui.painter()
            .with_clip_rect(egui::Rect::from_min_max(
                rect.min,
                egui::pos2(button.left() - 3.0, rect.bottom()),
            ))
            .text(
                rect.left_center() + egui::vec2(6.0, 0.0),
                egui::Align2::LEFT_CENTER,
                {
                    let count = scan.count.load(Ordering::Relaxed);
                    let current = scan
                        .current
                        .try_lock()
                        .ok()
                        .filter(|p| !p.is_empty())
                        .map(|p| p.clone())
                        .unwrap_or_else(|| form.drive.clone());
                    let caption = if count > 0 {
                        format!("{status} {count} - {current}")
                    } else {
                        format!("{status} - {current}")
                    };
                    super::original_dialogs::path_ellipsis(
                        ui,
                        &caption,
                        (button.left() - rect.left() - 12.0).max(20.0),
                        &menu_font,
                    )
                },
                menu_font.clone(),
                visuals.text_color(),
            );
        let search_covers_button = form.search.is_some()
            && egui::Rect::from_center_size(
                if compact {
                    area.center()
                } else {
                    tree_rect.center()
                },
                egui::vec2(545.0_f32.min(w - 8.0), 250.0_f32.min(h - 8.0)),
            )
            .intersects(button);
        if ui
            .add_enabled_ui(input && !search_covers_button, |ui| {
                ui.put(button, super::dialog_focus::Button::new(caption))
            })
            .inner
            .clicked()
        {
            scan_cancel = true;
        }
    }
    if let Some(scan) = form.scan.as_ref().filter(|s| {
        !show_progress
            && !s.preview_ready
            && form.search.is_none()
            && (!s.initial_load || s.count.load(Ordering::Relaxed) > 0)
    }) {
        let sw = 547.0_f32.min(w - 8.0);
        let window = egui::Rect::from_center_size(
            if compact {
                area.center()
            } else {
                tree_rect.center()
            },
            egui::vec2(sw, 128.0),
        );
        ui.painter().rect(
            window,
            2.0,
            visuals.window_fill(),
            visuals.window_stroke(),
            egui::StrokeKind::Inside,
        );
        let caption = language
            .raw("formTreeScan.Form.Caption")
            .unwrap_or_else(|| "Scanning...".into());
        ui.painter().text(
            window.left_top() + egui::vec2(8.0, 5.0),
            egui::Align2::LEFT_TOP,
            caption,
            egui::FontId::proportional(13.0),
            visuals.strong_text_color(),
        );
        let body =
            egui::Rect::from_min_size(window.min + egui::vec2(0.0, 26.0), egui::vec2(sw, 102.0));
        let current = scan
            .current
            .try_lock()
            .map(|c| c.clone())
            .unwrap_or_default();
        let shown = super::original_dialogs::path_ellipsis(ui, &current, sw - 16.0, &font);
        ui.painter().text(
            body.min + egui::vec2(8.0, 19.0),
            egui::Align2::LEFT_TOP,
            shown,
            font.clone(),
            visuals.text_color(),
        );
        let count = scan.count.load(Ordering::Relaxed);
        if count > 0 {
            ui.painter().text(
                body.min + egui::vec2(8.0, 43.0),
                egui::Align2::LEFT_TOP,
                count.to_string(),
                font.clone(),
                visuals.text_color(),
            );
        }
        let cancel_caption = super::favorites_dialog::access_key(
            &language
                .raw("formTreeScan.Caption.btnCancel")
                .unwrap_or_else(|| "Cancel".into()),
        )
        .0;
        let cancel_width = if compact {
            (super::original_dialogs::caption_width(ui, &cancel_caption) + 16.0)
                .clamp(75.0, sw - 16.0)
        } else {
            75.0
        };
        if ui
            .put(
                egui::Rect::from_min_size(
                    body.min + egui::vec2((sw - cancel_width) / 2.0, 70.0),
                    egui::vec2(cancel_width, 25.0),
                ),
                super::dialog_focus::Button::new(cancel_caption),
            )
            .clicked()
        {
            scan_cancel = true;
        }
    }
    // Keys (window KeyPreview → TntFormShortCut 0x425704 → TreeViewKeyDown 0x424c54 → ArrowKey).
    let mut keys: Vec<(egui::Key, egui::Modifiers)> = vec![];
    let mut find_events = Vec::new();
    if input {
        ui.input(|i| {
            for event in &i.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    repeat,
                    modifiers,
                    ..
                } = event
                {
                    if !*repeat || ManualRefreshKind::from_key(*key, *modifiers).is_none() {
                        keys.push((*key, *modifiers));
                    }
                }
                if FolderTreeForm::quick_find_event(event) {
                    find_events.push(event.clone());
                }
            }
        });
    }
    // Refresh keys are dialog-wide commands, not tree row or text input.
    // Extract once before any early return for a search or initial scan.
    let manual_key = keys
        .iter()
        .rev()
        .find_map(|&(key, m)| ManualRefreshKind::from_key(key, m));
    keys.retain(|&(key, m)| ManualRefreshKind::from_key(key, m).is_none());
    let feedback_rect = egui::Rect::from_min_max(
        egui::pos2(
            if compact {
                area.left() + x + 6.0
            } else {
                search_button.right() + 8.0
            },
            area.top(),
        ),
        egui::pos2(area.right() - 8.0, area.top() + 22.0),
    );
    // pmFavorites: name and shortcut (on the right). Selecting one calls FUN_00425b54 = SetPath(path).
    let mut picked_favorite = None;
    if form.favorites_open {
        let menu = egui::Area::new(egui::Id::new("ndr-tree-favorites-menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(favorites_button.left_bottom())
            .show(ui.ctx(), |ui| {
                egui::Frame::menu(ui.style()).show(ui, |ui| {
                    ui.set_min_width(220.0_f32.min(w - 12.0));
                    ui.set_max_width((w - 12.0).min(420.0));
                    if form.favorites.is_empty() {
                        ui.add_enabled(false, super::dialog_focus::Button::new("-"));
                    }
                    egui::ScrollArea::vertical()
                        .max_height((h - 60.0).max(48.0))
                        .show(ui, |ui| {
                            let mut choices =
                                super::skin_pane::MenuChoices::new(ui, "folder-tree-favorites");
                            for (slot, name, path) in &form.favorites {
                                let gesture = if *slot < 10 {
                                    format!("Shift+F{}", slot + 1)
                                } else {
                                    format!("Shift+Ctrl+F{}", slot - 9)
                                };
                                let response = ui.add(
                                    super::dialog_focus::Button::new(
                                        super::favorites_dialog::access_key(name).0,
                                    )
                                    .shortcut_text(gesture)
                                    .wrap(),
                                );
                                choices.item(&response, (*slot, path.as_str()), response.clicked());
                            }
                            if let Some((_, path)) = choices.finish(ui) {
                                picked_favorite = Some(path.to_owned());
                            }
                        });
                });
            });
        let outside = ui.input(|i| i.pointer.any_pressed())
            && !menu.response.contains_pointer()
            && !favorites_response.contains_pointer();
        if picked_favorite.is_some() || outside {
            form.favorites_open = false;
        }
    }
    // TfSearchFolder window (on top of the tree window).
    let mut search_accept = None;
    let index_pending = form.scan.is_some();
    let search_model = &form.tree;
    if let Some(search) = form.search.as_mut() {
        let sw = 545.0_f32.min(w - 8.0);
        let sh = 250.0_f32.min(h - 8.0);
        let window = egui::Rect::from_center_size(
            if compact {
                area.center()
            } else {
                tree_rect.center()
            },
            egui::vec2(sw, sh),
        );
        ui.painter().rect(
            window,
            2.0,
            visuals.window_fill(),
            visuals.window_stroke(),
            egui::StrokeKind::Inside,
        );
        let caption = language
            .raw("formSearchFolder.Form.Caption")
            .unwrap_or_else(|| "Search Folder".into());
        let title_rect = egui::Rect::from_min_size(
            window.min + egui::vec2(8.0, 4.0),
            egui::vec2(sw - 40.0, 19.0),
        );
        super::original_dialogs::put_left(
            ui,
            title_rect,
            egui::Label::new(caption.clone()).truncate(),
        )
        .on_hover_text(caption);
        let close_search = super::popup_close_button(
            ui,
            Some(egui::Rect::from_min_size(
                window.right_top() + egui::vec2(-26.0, 3.0),
                egui::vec2(22.0, 18.0),
            )),
        )
        .clicked()
            && input;
        let body = egui::Rect::from_min_size(
            window.min + egui::vec2(0.0, 24.0),
            egui::vec2(sw, sh - 24.0),
        );
        let put = |x: f32, y: f32, w: f32, h: f32| {
            egui::Rect::from_min_size(body.min + egui::vec2(x, y), egui::vec2(w, h))
        };
        let edit_id = egui::Id::new("ndr-tree-search-text");
        let search_label = super::favorites_dialog::access_key(
            &language
                .raw("formSearchFolder.Caption.btnSearch")
                .unwrap_or_else(|| "Search".into()),
        )
        .0;
        let search_bw = (super::original_dialogs::caption_width(ui, &search_label) + 16.0)
            .clamp(75.0, sw * 0.52);
        let search_bh = super::original_dialogs::compact_button_height(
            ui,
            std::slice::from_ref(&search_label),
            search_bw,
        )
        .max(25.0);
        let edit = ui.put(
            put(4.0, 8.0, (sw - search_bw - 16.0).max(40.0), 21.0),
            super::form_widgets::text_edit(&mut search.query).id(edit_id),
        );
        if search.first_frame {
            edit.request_focus();
            search.first_frame = false;
        }
        if edit.has_focus() {
            search.list_focus = false;
        }
        // List keys only when the list has focus from the start of this frame (so the list does not re-receive the Enter that ran the search or the ↓ that moved focus to it).
        let list_keys = search.list_focus && !edit.has_focus() && !edit.lost_focus();
        let mut run = ui
            .put(
                put(sw - search_bw - 8.0, 6.0, search_bw, search_bh),
                super::dialog_focus::Button::new(search_label).wrap(),
            )
            .clicked();
        // cbSearchKeyPress 0x4523bc: Enter = search. cbSearchKeyDown 0x452bcc: ↓ = move to the list.
        if edit.has_focus() || edit.lost_focus() {
            if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                run = true;
            }
            if ui.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
                search.list_focus = true;
                ui.memory_mut(|m| m.surrender_focus(edit_id));
                if search.selected.is_none() && !search.results.is_empty() {
                    search.selected = Some(0);
                }
            }
        }
        if input {
            let now = Instant::now();
            let requested = run || search.focus_when_ready;
            search.schedule(search_model, now, requested);
            search.advance(search_model, now, SEARCH_DIALOG_NODES, SEARCH_DIALOG_BUDGET);
            if search.focus_when_ready {
                if !search.results.is_empty() {
                    search.list_focus = true;
                    search.focus_when_ready = false;
                    ui.memory_mut(|m| m.surrender_focus(edit_id));
                } else if !search.pending() && !index_pending {
                    search.focus_when_ready = false;
                    edit.request_focus();
                }
            }
            if search.pending() {
                let delay = search.due.map_or(Duration::ZERO, |at| {
                    at.saturating_duration_since(Instant::now())
                });
                ui.ctx().request_repaint_after(delay);
            }
        }
        // lbResultDrawItem 0x452660: row height = text height + 6, parent folder (gray) + name (black); the selected row is light text on a dark background.
        let list_top = (search_bh + 12.0).max(37.0);
        let list = put(
            4.0,
            list_top,
            sw - 12.0,
            (body.height() - list_top - 8.0).max(19.0),
        );
        let (_, _, edge) = super::views::tree_scroll_colors(colors.back);
        ui.painter().rect(
            list,
            0.0,
            colors.back,
            egui::Stroke::new(1.0_f32, edge),
            egui::StrokeKind::Inside,
        );
        let row_height = 19.0;
        let list_response = ui.interact(
            list,
            egui::Id::new("ndr-tree-search-list"),
            egui::Sense::click(),
        );
        let visible = (((list.height() - 2.0) / row_height) as usize).max(1);
        let first = scroll_list_top(
            ui,
            list,
            ui.id().with("ndr-tree-search-scroll"),
            &mut search.top_result,
            search.results.len(),
            visible,
            3,
            input,
            colors.back,
        );
        let list_body = if search.results.len() > visible {
            egui::Rect::from_min_max(list.min, egui::pos2(list.right() - 8.0, list.bottom()))
        } else {
            list
        };
        let painter = ui.painter().with_clip_rect(list_body.shrink(1.0));
        for (n, path) in search.results.iter().enumerate().skip(first) {
            let top = list.top() + 1.0 + (n - first) as f32 * row_height;
            if n >= first + visible {
                break;
            }
            let row = egui::Rect::from_min_size(
                egui::pos2(list.left() + 1.0, top),
                egui::vec2(list_body.width() - 2.0, row_height),
            );
            let selected = search.selected == Some(n);
            if selected {
                painter.rect_filled(row, 0.0, colors.focused);
            }
            let (folder, name) = match path.trim_end_matches('\\').rfind('\\') {
                Some(i) => (&path[..=i], &path[i + 1..]),
                None => ("", path.as_str()),
            };
            let background = if selected {
                colors.focused
            } else {
                colors.back
            };
            let strong = super::views::tree_glyph_color(background, true);
            let dim = strong.lerp_to_gamma(background, 0.24);
            let name_width = text_width(ui, name, &font);
            let folder = super::original_dialogs::path_ellipsis(
                ui,
                folder,
                (row.width() - name_width - 18.0).max(0.0),
                &font,
            );
            let drawn = painter.text(
                row.left_center() + egui::vec2(4.0, 0.0),
                egui::Align2::LEFT_CENTER,
                folder,
                font.clone(),
                dim,
            );
            painter.text(
                egui::pos2(drawn.right() + 2.0, row.center().y),
                egui::Align2::LEFT_CENTER,
                name,
                font.clone(),
                strong,
            );
        }
        if let Some(pos) = list_response.interact_pointer_pos().filter(|p| {
            list_body.contains(*p) && (list_response.clicked() || list_response.double_clicked())
        }) {
            let n = first + ((pos.y - list.top() - 1.0) / row_height).floor().max(0.0) as usize;
            if n < search.results.len() && n < first + visible {
                search.selected = Some(n);
                search.list_focus = true;
                ui.memory_mut(|m| m.surrender_focus(edit_id));
                if list_response.double_clicked() {
                    search_accept = Some(search.results[n].clone());
                }
            }
        }
        // lbResultKeyDown 0x4523d8: Enter = close with that path, ↑↓ to move.
        if list_keys {
            let old_selected = search.selected;
            for (key, _) in &keys {
                match key {
                    egui::Key::ArrowDown => {
                        search.selected = search
                            .selected
                            .map(|s| (s + 1).min(search.results.len().saturating_sub(1)))
                            .or(Some(0))
                            .filter(|_| !search.results.is_empty())
                    }
                    egui::Key::ArrowUp => {
                        search.selected = search.selected.map(|s| s.saturating_sub(1))
                    }
                    egui::Key::Home => search.selected = (!search.results.is_empty()).then_some(0),
                    egui::Key::End => search.selected = search.results.len().checked_sub(1),
                    egui::Key::PageUp => {
                        search.selected = search.selected.map(|s| s.saturating_sub(visible))
                    }
                    egui::Key::PageDown => {
                        search.selected = search
                            .selected
                            .map(|s| (s + visible).min(search.results.len().saturating_sub(1)))
                    }
                    egui::Key::Enter => {
                        if let Some(s) = search.selected {
                            search_accept = search.results.get(s).cloned();
                        }
                    }
                    _ => {}
                }
            }
            if old_selected != search.selected {
                if let Some(s) = search.selected {
                    if s < search.top_result {
                        search.top_result = s;
                    } else if s >= search.top_result + visible {
                        search.top_result = s + 1 - visible;
                    }
                }
            }
        }
        // FormKeyDown 0x4523a0: Esc = close.
        let close = close_search || keys.iter().any(|(k, _)| *k == egui::Key::Escape);
        if let Some(path) = search_accept {
            form.select_search_result(&path);
        } else if close {
            form.close_search();
        } else if scan_cancel {
            form.cancel_tree_scan();
            ui.ctx().request_repaint();
        } else if let Some(kind) = manual_key {
            // Search owns only its query, never a second filesystem scan.
            form.request_manual_refresh(kind);
            ui.ctx().request_repaint();
        }
        form.paint_refresh_feedback(ui, feedback_rect, language, input);
        return None;
    }
    if scanning {
        if cancel && input {
            return Some(FolderTreeAction::Cancel);
        }
        if form.main_window && keys.iter().any(|(k, _)| *k == egui::Key::Escape) {
            return Some(FolderTreeAction::Cancel);
        }
        if open_search
            || keys
                .iter()
                .any(|(k, m)| *k == egui::Key::F && m.ctrl && !m.alt)
        {
            form.open_search();
            return None;
        }
        if scan_cancel || keys.iter().any(|(k, _)| *k == egui::Key::Escape) {
            form.cancel_tree_scan();
        } else if let Some(kind) = manual_key {
            form.request_manual_refresh(kind);
            ui.ctx().request_repaint();
        }
        form.paint_refresh_feedback(ui, feedback_rect, language, input);
        return None;
    }
    if scan_cancel {
        form.cancel_tree_scan();
    }
    if let Some(drive) = picked_drive {
        form.set_drive(&drive);
    }
    if let Some(path) = picked_favorite {
        form.set_path(&path);
    }
    let tree_keys = input
        && form.tree_focus
        && !address.has_focus()
        && !form.favorites_open
        && !egui::Popup::is_any_open(ui.ctx());
    let ime_frame = tree_keys
        && (form.find_ime_base.is_some()
            || find_events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Ime(egui::ImeEvent::Preedit(_) | egui::ImeEvent::Commit(_))
                )
            }));
    if tree_keys {
        // Like the main file list, keep native IME available without
        // focusing a text edit (which would steal tree navigation keys).
        let cursor = egui::Rect::from_min_size(
            egui::pos2(area.right() - 12.0, area.top()),
            egui::vec2(1.0, 16.0),
        );
        ui.ctx().output_mut(|o| {
            o.ime = Some(egui::output::IMEOutput {
                rect: area,
                cursor_rect: cursor,
            })
        });
    }
    let mut accept_tree = false;
    for (key, m) in keys {
        if ime_frame
            && matches!(
                key,
                egui::Key::Enter
                    | egui::Key::Escape
                    | egui::Key::Backspace
                    | egui::Key::ArrowLeft
                    | egui::Key::ArrowRight
                    | egui::Key::ArrowUp
                    | egui::Key::ArrowDown
            )
        {
            continue;
        }

        let plain_key = !m.alt && !m.ctrl;
        match key {
            egui::Key::Escape if form.favorites_open => form.favorites_open = false,
            // cbAddressKeyDown 0x426540: Esc in the address box is ModalResult 2 (cancel), the same as Esc in the tree.
            egui::Key::Escape => action = Some(FolderTreeAction::Cancel),
            // TntFormShortCut 0x425704: F11 = pmFavorites below tbFavorites, Ctrl+F = tbSearchClick.
            egui::Key::F11 if plain_key && !m.shift => form.favorites_open = !form.favorites_open,
            egui::Key::F if m.ctrl && !m.alt => open_search = true,
            // pmFavorites shortcuts (FUN_004259e0): Shift+F1~F10 = indexes 0~9, Shift+Ctrl+F1~F10 = indexes 10~19.
            k if m.shift && !m.alt && function_number(k).is_some() => {
                let n = function_number(k).unwrap_or(1) - 1 + if m.ctrl { 10 } else { 0 };
                if let Some((_, _, path)) = form
                    .favorites
                    .iter()
                    .find(|(slot, _, _)| *slot == n)
                    .cloned()
                {
                    form.set_path(&path);
                }
            }
            egui::Key::Enter if !m.alt => accept_tree = true,
            egui::Key::Enter if m.alt => menu_action = Some("properties"),
            egui::Key::D if m.alt && !m.ctrl => {
                menu_action = Some(if m.shift { "deletePermanent" } else { "delete" })
            }
            egui::Key::R if m.alt && !m.ctrl => menu_action = Some("rename"),
            egui::Key::K if m.alt && !m.ctrl => menu_action = Some("newFolder"),
            egui::Key::D | egui::Key::G | egui::Key::Q | egui::Key::S | egui::Key::O
                if m.ctrl && !m.alt =>
            {
                special_click = Some(match key {
                    egui::Key::D => "desktop",
                    egui::Key::G => "documents",
                    egui::Key::Q => "pictures",
                    egui::Key::S => "music",
                    _ => "videos",
                });
            }
            egui::Key::F9 => menu_action = Some("properties"),
            egui::Key::F3 if plain_key => menu_action = Some("findNext"),
            egui::Key::L if m.ctrl && !m.alt => menu_action = Some("findNext"),
            egui::Key::Num1
            | egui::Key::Num2
            | egui::Key::Num3
            | egui::Key::Num4
            | egui::Key::Num5
                if m.alt && !m.ctrl =>
            {
                let n = match key {
                    egui::Key::Num1 => "level1",
                    egui::Key::Num2 => "level2",
                    egui::Key::Num3 => "level3",
                    egui::Key::Num4 => "level4",
                    _ => "level5",
                };
                menu_action = Some(n);
            }
            // Alt+`: focus the path field and select all.
            egui::Key::Backtick if m.alt => {
                ui.memory_mut(|mem| mem.request_focus(address_id));
                form.clear_quick_find();
                form.tree_focus = false;
                find_events.clear();
            }
            _ if !tree_keys => {}
            egui::Key::ArrowRight | egui::Key::ArrowLeft if m.ctrl && m.alt => {
                menu_action = Some(if key == egui::Key::ArrowRight {
                    "expandTree"
                } else {
                    "collapseTree"
                })
            }
            egui::Key::ArrowRight | egui::Key::ArrowLeft if m.ctrl && !m.alt && !m.shift => {
                menu_action = Some(if key == egui::Key::ArrowRight {
                    "expandRecursive"
                } else {
                    "collapseRecursive"
                })
            }
            egui::Key::ArrowLeft
            | egui::Key::ArrowRight
            | egui::Key::ArrowUp
            | egui::Key::ArrowDown
            | egui::Key::PageUp
            | egui::Key::PageDown
            | egui::Key::Home
            | egui::Key::End
            | egui::Key::Backslash
                if !m.alt =>
            {
                form.arrow_key(key, m.shift, m.ctrl)
            }
            egui::Key::F2 if plain_key && !m.shift => menu_action = Some("rename"),
            egui::Key::F7 | egui::Key::Insert if plain_key && !m.shift => {
                menu_action = Some("newFolder")
            }
            egui::Key::Delete if plain_key => menu_action = Some("deletePermanent"),
            egui::Key::Plus if plain_key => menu_action = Some("expand"),
            egui::Key::Minus if plain_key => menu_action = Some("collapse"),
            // Shift+letter: that drive (SetDrive("%C:\")).
            k if !ime_frame
                && m.shift
                && !m.ctrl
                && !m.alt
                && k.name().len() == 1
                && k.name().chars().all(|c| c.is_ascii_alphabetic()) =>
            {
                form.set_drive(&format!("{}:\\", k.name()));
                find_events.clear();
            }
            _ => {}
        }
    }
    if tree_keys && form.tree_focus && !form.favorites_open {
        form.apply_find_events(&find_events);
    }
    if accept_tree && (!tree_keys || (form.find_work.is_none() && form.selected_matches_find())) {
        action = Some(FolderTreeAction::Accept(form.address.clone()));
    }
    if open_search {
        form.open_search();
    }
    if let Some(kind) = manual_key {
        menu_action = Some(match kind {
            ManualRefreshKind::Tree => "treeRefresh",
            ManualRefreshKind::Branch => "subRefresh",
            ManualRefreshKind::Full => "treeRefreshFull",
        });
    }
    if let Some(n) = bar_click {
        // bbFunctionsClick 0x4258a0: 0 rename, 1 find next, 2 incremental refresh, 3 part refresh, 4 new folder, 5 properties.
        menu_action = match n {
            0 => Some("rename"),
            1 => Some("findNext"),
            2 => Some("treeRefresh"),
            3 => Some("subRefresh"),
            4 => Some("newFolder"),
            5 => Some("properties"),
            _ => None,
        };
    }
    if let Some(id) = special_click {
        form.clear_quick_find();
        action = Some(FolderTreeAction::Special(id));
    }
    if let Some(command) = menu_action.filter(|c| tree_command_enabled(form, c)) {
        if command != "findNext" {
            form.clear_quick_find();
        }
        let focused = form.focused;
        match command {
            "properties" => {
                if let Some(item) = focused {
                    action = Some(FolderTreeAction::Properties(form.tree.full_path(item)));
                }
            }
            "close" => action = Some(FolderTreeAction::Cancel),
            "rename" => action = Some(FolderTreeAction::Rename),
            "newFolder" => action = Some(FolderTreeAction::NewFolder),
            "delete" => action = Some(FolderTreeAction::Delete { recycle: true }),
            "deletePermanent" => action = Some(FolderTreeAction::Delete { recycle: false }),
            "expand" | "collapse" | "expandRecursive" | "collapseRecursive" => {
                if let Some(item) = focused {
                    form.expand(
                        item,
                        command.starts_with("expand"),
                        command.ends_with("Recursive"),
                    );
                }
            }
            "expandTree" => form.expand_all(true),
            "collapseTree" => form.expand_all(false),
            "level1" | "level2" | "level3" | "level4" | "level5" => {
                form.expand_levels(command[5..].parse().unwrap_or(1))
            }
            "findNext" => form.quick_search(false),
            "showHidden" => {
                let on = !form.options.show_hidden;
                let then = form
                    .focused
                    .map(|i| form.tree.full_path(i))
                    .or_else(|| form.scan.as_ref().and_then(|s| s.then_path.clone()));
                form.stash_tree();
                form.options.show_hidden = on;
                form.tree = Tree::default();
                form.focused = None;
                form.cache_file = None;
                form.disk_hint = false;
                form.restoring_disk = false;
                form.preserve_initial_view = false;
                form.partial = None;
                form.dirty = false;
                form.start_scan_cached(None, then, true);
                action = Some(FolderTreeAction::ShowHidden(on));
            }
            "treeRefresh" => form.request_manual_refresh(ManualRefreshKind::Tree),
            "treeRefreshFull" => form.request_manual_refresh(ManualRefreshKind::Full),
            "subRefresh" => form.request_manual_refresh(ManualRefreshKind::Branch),
            _ => {}
        }
    }
    if ok || address_enter {
        action = Some(FolderTreeAction::Accept(form.address.clone()));
    }
    if cancel {
        action = Some(FolderTreeAction::Cancel);
    }
    if input && action.is_none() && form.search.is_none() {
        form.advance_quick_find(ui.ctx(), Instant::now());
    }
    // Draw feedback after dispatch in the same frame. Quick-find typing
    // takes priority over a completed notification (not a running job).
    if form.find.is_empty() {
        form.paint_refresh_feedback(ui, feedback_rect, language, input);
    } else if feedback_rect.width() > 0.0 {
        // The user resumed quick-find; retain its normal feedback. A
        // manual refresh continues independently and expires normally.
        form.paint_find_indicator(ui, feedback_rect);
        if form.manual_refresh.is_some_and(|r| {
            r.finished
                .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(3))
        }) {
            form.manual_refresh = None;
        }
    }
    form.first_frame = false;
    action
}

impl App {
    /// Closing the main tree hides its indexing work, rather than throwing
    /// away a live verified preview and starting the same scan next time.
    /// Small destination pickers keep their existing bounded-cache behavior.
    pub(super) fn close_folder_tree(&mut self, mut form: Box<FolderTreeForm>) {
        form.clear_quick_find();
        form.cancel_validation();
        form.close_search();
        form.favorites_open = false;
        if form.main_window
            && form
                .scan
                .as_ref()
                .is_some_and(|s| !s.cancel.load(Ordering::Relaxed))
        {
            if let Some(mut previous) = self.parked_f10.take() {
                self.folder_browse_cache.merge(previous.finish_cache());
            }
            self.parked_f10 = Some(form);
        } else {
            self.folder_browse_cache.merge(form.finish_cache());
        }
    }

    pub(super) fn poll_parked_f10(&mut self, ctx: &egui::Context) {
        let Some(form) = self.parked_f10.as_mut() else {
            return;
        };
        form.poll_validation();
        form.poll_scan();
        if form.scan.is_some() || form.validation.is_some() || form.retry_validation.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        } else if let Some(mut form) = self.parked_f10.take() {
            self.folder_browse_cache.merge(form.finish_cache());
        }
    }

    /// Original FUN_0040ca90(result, initial path, title): create TfFolderTree, call SetPath(initial path), then ShowModal. The selected path (None if canceled).
    /// Normal process exit also persists a still-open F10 dialog. Bound
    /// the drain; a slow cache device must not prevent application exit.
    pub(super) fn flush_folder_tree_cache(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(3);
        if let Some(mut form) = self.parked_f10.take() {
            self.folder_browse_cache.merge(form.finish_cache());
        }
        for dialog in &mut self.original_dialogs {
            if let DialogKind::FolderTree(form) = &mut dialog.kind {
                self.folder_browse_cache
                    .entries
                    .extend(form.finish_cache().entries);
            }
        }
        if let Some(writer) = &self.folder_tree_writer {
            self.folder_browse_cache.flush_unsaved(writer, deadline);
        }
    }

    pub(super) fn folder_tree_dialog(
        &mut self,
        initial: &Path,
        caption: Option<String>,
        on_result: impl FnOnce(&mut App, Option<PathBuf>, &egui::Context) + 'static,
    ) {
        self.folder_tree_dialog_mode(initial, caption, false, on_result);
    }

    pub(super) fn folder_tree_main_dialog(
        &mut self,
        initial: &Path,
        on_result: impl FnOnce(&mut App, Option<PathBuf>, &egui::Context) + 'static,
    ) {
        self.folder_tree_dialog_mode(initial, None, true, on_result);
    }

    fn folder_tree_dialog_mode(
        &mut self,
        initial: &Path,
        caption: Option<String>,
        main_window: bool,
        on_result: impl FnOnce(&mut App, Option<PathBuf>, &egui::Context) + 'static,
    ) {
        let drives: Vec<(PathBuf, String)> = if cfg!(test) {
            (self.system.ready_drives)()
                .into_iter()
                .map(|root| {
                    let label = ndr::native::drive_name(&root);
                    (root, label)
                })
                .collect()
        } else {
            let mut items: Vec<_> = super::panes::cached_drive_items(
                &self.drive_list,
                native::ready_drive_items,
                Some(self.egui_ctx.clone()),
            )
            .into_iter()
            .filter_map(|(root, info)| info.map(|(name, _, _)| (root, name)))
            .collect();
            let root = PathBuf::from((self.system.tree_root)(&initial.to_string_lossy()));
            if !items.iter().any(|(p, _)| p == &root) {
                items.push((root, String::new()));
            }
            items
        };
        let mut opened = vec![initial.to_string_lossy().into_owned()];
        for pane in &self.panes {
            let path = pane.path.to_string_lossy().into_owned();
            if !opened.iter().any(|p| {
                (self.system.tree_root)(p).eq_ignore_ascii_case(&(self.system.tree_root)(&path))
            }) {
                opened.push(path);
            }
        }
        let mut form = FolderTreeForm::new(&self.settings, &self.profile, drives, opened);
        let mut resumed = false;
        if main_window {
            if let Some(mut parked) = self.parked_f10.take() {
                let root = (self.system.tree_root)(&initial.to_string_lossy());
                if parked.drive.eq_ignore_ascii_case(&root)
                    && parked.tree_folder == form.tree_folder
                    && parked.options.show_hidden == form.options.show_hidden
                    && parked.options.max_level == form.options.max_level
                    && parked.options.excluded == form.options.excluded
                {
                    if parked.drives != form.drives {
                        parked.drive_icons.clear();
                    }
                    parked.drives = std::mem::take(&mut form.drives);
                    parked.opened = std::mem::take(&mut form.opened);
                    parked.column = form.column;
                    parked.font_size = form.font_size;
                    parked.font_style = form.font_style;
                    parked.show_icon = form.show_icon;
                    parked.save_state = form.save_state;
                    parked.first_frame = true;
                    parked.tree_focus = true;
                    form = *parked;
                    resumed = true;
                } else {
                    self.folder_browse_cache.merge(parked.finish_cache());
                }
            }
        }
        form.root_of = self.system.tree_root;
        // First visit builds the browse index; subsequent visits preserve
        // its expansion and reuse the in-flight or completed model.
        form.main_window = main_window;
        form.expand_on_open = main_window;
        form.defer_cold_scan = !main_window;
        form.warm
            .merge(std::mem::take(&mut self.folder_browse_cache));
        if !cfg!(test) {
            if self.folder_tree_writer.is_none() {
                self.folder_tree_writer = TreeWriter::start();
            }
            form.listing_cache = Some(self.listing_cache.clone());
        }
        form.writer = self.folder_tree_writer.clone();
        form.wake = Some(self.egui_ctx.clone());
        // FUN_004259e0: only non-empty slots (slots that have both a name and a path).
        let names = self.settings.strings("FavoriteNames");
        form.favorites = self
            .settings
            .strings("Favorites")
            .into_iter()
            .enumerate()
            .take(20)
            .filter_map(|(i, path)| {
                names
                    .get(i)
                    .filter(|n| !n.is_empty() && !path.is_empty())
                    .map(|n| (i, n.clone(), path))
            })
            .collect();
        let initial = initial.to_string_lossy();
        let same_path = |p: &str| {
            p.trim_end_matches('\\')
                .eq_ignore_ascii_case(initial.trim_end_matches('\\'))
        };
        if !resumed
            || !(form
                .scan
                .as_ref()
                .and_then(|scan| scan.then_path.as_deref())
                .is_some_and(same_path)
                || form
                    .focused
                    .is_some_and(|i| same_path(&form.tree.full_path(i))))
        {
            form.set_path(&initial);
        }
        let title = caption.unwrap_or_else(|| {
            super::favorites_dialog::access_key(
                &self
                    .language_pack
                    .text("formFolderTree.Form.Caption", "Folder Tree"),
            )
            .0
        });
        self.push_original_dialog(
            title,
            DialogKind::FolderTree(Box::new(form)),
            move |app, result, ctx| {
                let DialogResult::FolderTree(path) = result else {
                    return;
                };
                on_result(app, path, ctx)
            },
        );
    }

    pub(super) fn update_folder_tree_drives(
        &mut self,
        items: &[(PathBuf, Option<super::panes::DriveInfo>)],
    ) {
        for dialog in &mut self.original_dialogs {
            if let DialogKind::FolderTree(form) = &mut dialog.kind {
                let mut drives: Vec<_> = items
                    .iter()
                    .filter_map(|(p, i)| i.as_ref().map(|(name, _, _)| (p.clone(), name.clone())))
                    .collect();
                let current = PathBuf::from(&form.drive);
                if !form.drive.is_empty() && !drives.iter().any(|(p, _)| p == &current) {
                    drives.push((current, String::new()));
                }
                if form.drives != drives {
                    form.drives = drives;
                    form.drive_icons.clear();
                    if let Some(i) = form
                        .drives
                        .iter()
                        .position(|(p, _)| p.to_string_lossy().eq_ignore_ascii_case(&form.drive))
                    {
                        form.top_drive = i;
                    }
                }
            }
        }
    }

    /// The folder tree window at the top (or below the input box).
    fn folder_tree_form(&mut self) -> Option<&mut FolderTreeForm> {
        self.original_dialogs
            .iter_mut()
            .rev()
            .find_map(|d| match &mut d.kind {
                DialogKind::FolderTree(form) => Some(&mut **form),
                _ => None,
            })
    }

    /// miCreateNewFolderClick 0x425b68: if a folder is selected, TfGetText(TITLE_NEWFOLDER, MSG_NEWFOLDER, today's short date) → if OK and not empty,
    /// CreateDirectoryW(selected folder\name). On failure, an error box (FUN_0040c31c); on success, add it to the tree (FUN_007e4904) and select that item.
    fn folder_tree_new_folder(&mut self) {
        let Some(form) = self.folder_tree_form() else {
            return;
        };
        let Some(item) = form.focused else { return };
        let directory = form.tree.full_path(item);
        if form.scan.is_some() {
            return;
        }
        form.cancel_validation();
        form.auto = AutoRefresh::default();
        form.observed.clear();
        let title = self
            .language_pack
            .text("RES.TITLE_NEWFOLDER", "Create a new folder");
        let message = self.language_pack.text(
            "RES.MSG_NEWFOLDER",
            "Create a new folder. Type a folder name to be created.",
        );
        self.prompt(
            &title,
            &message,
            &ndr::names::new_folder_default_name(),
            None,
            false,
            move |app, value, _| {
                let Some(name) = value.filter(|v| !v.is_empty()) else {
                    return;
                };
                let path = ndr::names::combine_typed_name(&directory, &name);
                if !app.mutation_paths_available(&[PathBuf::from(&path)]) {
                    return;
                }
                let error = ndr::names::create_directory(&path);
                if error != 0 {
                    return app.show_name_operation_error(error, false, |_, _, _| {});
                }
                if let Some(form) = app.folder_tree_form() {
                    if let Some(added) = form
                        .tree
                        .add_child(item, &ndr::names::find_file_name(&path))
                    {
                        form.tree.assign_rows();
                        form.dirty = true;
                        form.focus(Some(added), 1);
                    }
                }
            },
        );
    }

    /// miRenameClick 0x425e6c: if not the root, TfGetText(RENAME, MSG_RENAME(name, 1, 1), name) → if OK and not empty, MoveFileW(path, parent\new name).
    /// On failure, an error box; on success, rename (SetName), save the tree, and update the path field.
    fn folder_tree_rename(&mut self) {
        let Some(form) = self.folder_tree_form() else {
            return;
        };
        let Some(item) = form.focused.filter(|i| form.tree.items[*i].level != 0) else {
            return;
        };
        let (name, old) = (
            form.tree.items[item].name.to_string(),
            form.tree.full_path(item),
        );
        if form.scan.is_some() {
            return;
        }
        form.cancel_validation();
        form.auto = AutoRefresh::default();
        form.observed.clear();
        let title = self.language_pack.text("RES.RENAME", "Rename");
        let message = self.language_pack.text("RES.MSG_RENAME", "Type a new file name.(\\/:*?\"<>| characters cannot be used.)\n\n<b><c0000FF>%s</c></b> <c666666>(%d / %d)</c>");
        let message = ndr::markup::substitute(&message, &[&name, "1", "1"]);
        self.prompt(
            &title,
            &message,
            &name,
            None,
            false,
            move |app, value, _| {
                let Some(new) = value.filter(|v| !v.is_empty()) else {
                    return;
                };
                let parent = Path::new(&old)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let target = ndr::names::combine_typed_name(&parent, &new);
                if !app.mutation_paths_available(&[PathBuf::from(&old), PathBuf::from(&target)]) {
                    return;
                }
                let error = ndr::names::move_file(&old, &target);
                if error != 0 {
                    return app.show_name_operation_error(error, false, |_, _, _| {});
                }
                if let Some(form) = app.folder_tree_form() {
                    form.tree.items[item].name = new.into();
                    form.dirty = true;
                    form.address = form.tree.full_path(item);
                }
            },
        );
    }

    /// FUN_004266ac: if the selected folder is not the drive root, SHFileOperationW(FO_DELETE, FOF_ALLOWUNDO when recycling). On success, if the folder is gone,
    /// remove it from the tree (FUN_007e4a24: if the selected item was inside the deleted folder, select the next sibling, or the parent if none).
    fn folder_tree_delete(&mut self, recycle: bool) {
        let shell_delete = self.system.shell_delete;
        let Some(form) = self.folder_tree_form() else {
            return;
        };
        let Some(item) = form.focused else { return };
        let path = form.tree.full_path(item);
        if Some(item) == form.tree.root || Path::new(&path).parent().is_none() {
            return;
        }
        if form.scan.is_some() {
            return;
        }
        form.cancel_validation();
        form.auto = AutoRefresh::default();
        form.observed.clear();
        // Network paths never call the shell with an unverified undo hint.
        if fsops::is_network_delete_path(Path::new(&path)) {
            let target = PathBuf::from(path);
            self.request_delete_paths(vec![target.clone()], recycle, Some(target));
            return;
        }
        if !self.mutation_paths_available(&[PathBuf::from(&path)]) {
            return;
        }
        if shell_delete(Path::new(&path), recycle) == 0 && !Path::new(&path).exists() {
            let Some(form) = self.folder_tree_form() else {
                return;
            };
            let next = form.tree.items[item].next.or(form.tree.items[item].parent);
            form.tree.remove(item);
            form.dirty = true;
            form.focus(next.or(form.tree.root), 1);
        }
    }

    pub(super) fn folder_tree_delete_checked(&mut self, path: &Path, gone: bool) {
        let Some(form) = self.folder_tree_form() else {
            return;
        };
        form.cancel_validation();
        form.auto = AutoRefresh::default();
        form.observed.clear();
        let shown = path.to_string_lossy();
        let Some(item) = form
            .tree
            .find_path(&shown)
            .filter(|i| Some(*i) != form.tree.root && form.tree.full_path(*i) == shown)
        else {
            return;
        };
        if gone {
            let next = form.tree.items[item].next.or(form.tree.items[item].parent);
            form.tree.remove(item);
            form.dirty = true;
            form.focus(next.or(form.tree.root), 1);
        } else {
            // Partial deletion or an error: refresh only that subtree on the
            // existing tree worker, retaining the selection if it survives.
            form.start_scan(Some(shown.to_string()), Some(shown.to_string()));
        }
    }

    /// Network providers may take seconds to answer metadata queries.
    /// Share the destination dialog's bounded probe slots and never close
    /// a different dialog or accept an address edited while a probe ran.
    fn check_tree_destination(&mut self, path: String, ctx: &egui::Context) {
        let Some(dialog) = self.original_dialogs.last() else {
            return;
        };
        let DialogKind::FolderTree(form) = &dialog.kind else {
            return;
        };
        let serial = dialog.serial;
        let shown = form.address.clone();
        if self.destination_checks.contains(&serial) {
            return;
        }
        if path.is_empty() || native::direct_disk_hint(Path::new(&path)) {
            let result = check_directory(Path::new(&path));
            self.finish_tree_destination(path, result, ctx);
            return;
        }
        if self.destination_checks.len() >= 4 {
            self.status = self.language_pack.text(
                "NDR.OP_JOB_FINISH_FIRST",
                "Finish the current operation first.",
            );
            return;
        }
        self.destination_checks.insert(serial);
        self.status = self.language_pack.text("RES.CALCULATING", "Calculating...");
        let tx = self.async_tx.clone();
        if let Err(error) = thread::Builder::new()
            .name("ndr-tree-destination".into())
            .spawn(move || {
                let result = check_directory(Path::new(&path));
                let _ = tx.send(AsyncResult::TreeDestinationChecked {
                    serial,
                    shown,
                    path,
                    result,
                });
            })
        {
            self.destination_checks.remove(&serial);
            self.status = error.to_string();
        }
    }

    pub(super) fn tree_destination_checked(
        &mut self,
        serial: u64,
        shown: String,
        path: String,
        result: DirectoryCheck,
        ctx: &egui::Context,
    ) {
        if !self.destination_checks.remove(&serial) {
            return;
        }
        let current = self.original_dialogs.last().is_some_and(|d| {
            d.serial == serial
                && matches!(&d.kind,DialogKind::FolderTree(form) if form.address==shown)
        });
        if current {
            self.finish_tree_destination(path, result, ctx);
        }
    }

    fn finish_tree_destination(
        &mut self,
        path: String,
        result: DirectoryCheck,
        ctx: &egui::Context,
    ) {
        if result == DirectoryCheck::Directory {
            self.answer_dialog(DialogResult::FolderTree(Some(PathBuf::from(path))), ctx);
            return;
        }
        // A network/access failure is not proof of disappearance. Even for
        // confirmed absence, never remove an unrelated focused tree node.
        if result == DirectoryCheck::Missing
            && !path.is_empty()
            && native::direct_disk_hint(Path::new(&path))
        {
            if let Some(DialogKind::FolderTree(form)) =
                self.original_dialogs.last_mut().map(|d| &mut d.kind)
            {
                if let Some(item) = form.focused.filter(|i| {
                    Some(*i) != form.tree.root
                        && fsops::operation_path_key(Path::new(&form.tree.full_path(*i)))
                            == fsops::operation_path_key(Path::new(&path))
                }) {
                    let parent = form.tree.items[item].parent;
                    form.tree.remove(item);
                    form.dirty = true;
                    form.focus(parent.or(form.tree.root), 1);
                }
            }
        }
        let text = self
            .language_pack
            .text("RES.TREE_INVALIDPATH", "Invalid Path");
        self.message_box("", "", &text, MB_ICONASTERISK, |_, _, _| {});
    }

    /// The action returned by the window.
    pub(super) fn folder_tree_action(&mut self, action: FolderTreeAction, ctx: &egui::Context) {
        match action {
            FolderTreeAction::Cancel => {
                // TntFormClose 0x42643c: save the tree and close.
                self.answer_dialog(DialogResult::FolderTree(None), ctx);
            }
            FolderTreeAction::Properties(path) => {
                let _ = (self.system.run_verb)(Path::new(&path), "properties");
            }
            FolderTreeAction::ShowHidden(on) => {
                self.settings.set_flag("ShowHiddenFoldersInTree", on);
                self.save();
            }
            FolderTreeAction::Special(id) => {
                // FUN_00425904: SetPath to the folder from FUN_0040db88(number).
                // SetPath already validates direct local paths. Remote
                // candidates are resolved by its background tree scan.
                if let Some(path) = self.special_folder_candidate(id) {
                    if let Some(form) = self.folder_tree_form() {
                        form.set_path(&path.to_string_lossy());
                    }
                }
            }
            FolderTreeAction::NewFolder => self.folder_tree_new_folder(),
            FolderTreeAction::Rename => self.folder_tree_rename(),
            FolderTreeAction::Delete { recycle } => self.folder_tree_delete(recycle),
            FolderTreeAction::Accept(path) => self.check_tree_destination(path, ctx),
        }
    }
}

/// Distinguish a missing path from inaccessible network metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DirectoryCheck {
    Directory,
    Missing,
    Unavailable,
}

fn check_directory(path: &Path) -> DirectoryCheck {
    if path.as_os_str().is_empty() {
        return DirectoryCheck::Missing;
    }
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => DirectoryCheck::Directory,
        Ok(_) => DirectoryCheck::Missing,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            DirectoryCheck::Missing
        }
        Err(_) => DirectoryCheck::Unavailable,
    }
}

#[cfg(test)]
mod tests;
