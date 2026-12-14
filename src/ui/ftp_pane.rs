//! The original in-pane FTP mode (TfMain pmConnect).
//! - Site connection (the miFTPConnect submenu, where FUN_00440734 builds the "&1. name" … lines and FUN_0043e720 → FUN_004408f8) and
//!   quick connect (miFTPQuickConnectClick 0x43ee20 → FUN_0043e9f8: TfFTPQuickConnect, SFTP when port 22, "add to site list").
//!   Connecting switches the current pane to FTP mode (FUN_00481948 == 2).
//! - Disconnect (miFTPDisconnectClick 0x43e8d4 → FUN_00440d24: FTP_CANNOTDISCONNECT if transferring, otherwise disconnect and go to a local folder).
//! - Download (miFTPGetClick 0x4412f8: if the pane is FTP, choose an FTP_GET destination → FUN_0043f800) and
//!   upload (miFTPPutClick 0x441168: one pane must be FTP and the other local, otherwise FTP_PUTCRITERIA → FUN_0043feb0).
//!   Transferring again while a transfer is in progress gives FTPENGINE_BUSY.
//! - Copy to the other pane (FUN_0042d518·FUN_0042d910): local→FTP uploads, FTP→local downloads (no destination prompt).
//! - New folder in an FTP pane (miNewFolderClick 0x432378 → FUN_0045d0b4), rename (miRenameClick 0x4351cc → TfRename, FUN_0045d214),
//!   delete (miDeleteClick 0x431c04 → FUN_0042c734: always a delete confirmation (no recycle bin) → FUN_0045de18).
use super::combo_focus::ComboRowUi as _;
use super::dialog_focus::ButtonUi as _;
use super::original_dialogs::{DeleteWarningChoice, DeleteWarningMode, DialogKind, DialogResult};
use super::remote_window::{
    PermissionAction, PermissionForm, SiteProfile, load_sites, parent_path, prepare_host,
    store_sites,
};
use super::*;
use ndr::msgbox::{MB_ICONEXCLAMATION, MB_OK};
use ndr::remote::{Client, Config, RemoteEntry, TransferProgress};

/// Original FUN_0048d7ac: log pane initial height 0x3c, TSplitter MinSize 0x1e (+0x1f8), splitter bar height (TSplitter default 3).
pub(super) const FTP_LOG_HEIGHT: f32 = 60.0;
const FTP_LOG_MIN: f32 = 30.0;
const FTP_SPLITTER_HEIGHT: f32 = 3.0;

/// A clipboard upload may be a move. Keep archive origin separately from the
/// extracted CF_HDROP staging paths; never delete on a skipped/failed upload.
#[derive(Clone)]
pub(super) struct PasteUpload {
    pub moving: bool,
    pub archive: Option<ArchiveClipboard>,
    pub sequence: u32,
}

/// Original FTP queue (FUN_00467f0c): folder items are not asked about; if absent they are created, and if present they are reused (folder vs folder = merge).
/// A file with the same name is asked about via TfFileExists (FUN_00467764: shows the remote size and time, and btnResume when the transfer can be resumed).
/// Fix: previously folders vs folders were also asked, the remote size and time were empty so the resume button was unusable, and renaming appended " (1)" without asking.
pub(super) fn ask_remote_conflict(
    events: &Sender<Event>,
    cancel: &AtomicBool,
    source: &str,
    destination: &str,
    info: &ndr::remote::ConflictInfo,
) -> ConflictChoice {
    if info.rename_origin.is_none() && info.remote.is_dir && info.local_dir {
        return ConflictChoice::Overwrite;
    }
    let modified = info
        .remote
        .modified
        .and_then(|s| u64::try_from(s).ok())
        .and_then(|s| std::time::UNIX_EPOCH.checked_add(Duration::from_secs(s)));
    let remote =
        fsops::ConflictSide::virtual_item(info.remote.is_dir, Some(info.remote.size), modified);
    let choice = loop {
        if cancel.load(Ordering::Relaxed) {
            break ConflictChoice::Cancel;
        }
        let local = fsops::ConflictSide::read(Path::new(if info.remote_is_source {
            destination
        } else {
            source
        }));
        let snapshot = if info.remote_is_source {
            fsops::ConflictSnapshot {
                source: remote,
                destination: local,
                remote: true,
            }
        } else {
            fsops::ConflictSnapshot {
                source: local,
                destination: remote,
                remote: true,
            }
        };
        let choice = if info.rename_origin.is_some() {
            ConflictChoice::Rename
        } else {
            super::commands::ask_conflict_snapshot(
                events,
                cancel,
                Path::new(source),
                Path::new(destination),
                info.can_resume,
                snapshot,
            )
        };
        if choice != ConflictChoice::Rename {
            break choice;
        }
        // Original FUN_00467658 (0x10 rename): ask for the destination name via an input dialog. On OK, retry with that name; on Cancel, ask the same name again.
        let name = destination
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(destination)
            .to_owned();
        let (tx, rx) = mpsc::channel();
        let event = match info.rename_origin {
            Some(original) => Event::RenameTargetRetry {
                name: original.to_owned(),
                occupied: name,
                reply: tx,
            },
            None => Event::RenameTarget { name, reply: tx },
        };
        if events.send(event).is_err() {
            break ConflictChoice::Cancel;
        }
        let answer = loop {
            if cancel.load(Ordering::Relaxed) {
                break Err(());
            }
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(answer) => break Ok(answer),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => break Err(()),
            }
        };
        match answer {
            Err(()) => break ConflictChoice::Cancel,
            Ok(Some(new)) if !new.trim().is_empty() && !new.contains(['/', '\\']) => {
                *info.new_name.borrow_mut() = Some(new);
                break ConflictChoice::Rename;
            }
            Ok(_) if info.rename_origin.is_some() => break ConflictChoice::Skip,
            Ok(_) => continue,
        }
    };
    choice
}

/// Remote operations used by a pane's FTP mode (replaced with a fake in tests).
pub(super) trait PaneFs: Send {
    fn pwd(&mut self) -> Result<String, String>;
    fn change_directory(
        &mut self,
        current: &str,
        path: &str,
    ) -> Result<(String, Option<String>), String>;
    fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, String>;
    // Only panel navigation may reuse a short-lived browsing snapshot.
    // File operations and explicit refresh must use authoritative queries.
    fn list_browse(&mut self, path: &str, _reuse: bool) -> Result<Arc<[RemoteEntry]>, String> {
        self.list(path).map(Arc::from)
    }
    fn list_browse_cancel(
        &mut self,
        path: &str,
        reuse: bool,
        cancel: &AtomicBool,
    ) -> Result<Arc<[RemoteEntry]>, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err("Operation cancelled".into());
        }
        self.list_browse(path, reuse)
    }
    fn list_menu_cancel(
        &mut self,
        path: &str,
        cancel: &AtomicBool,
    ) -> Result<Arc<[RemoteEntry]>, String> {
        self.list_browse_cancel(path, false, cancel)
    }
    fn browse_epoch(&self) -> u64 {
        0
    }
    fn prune_browse_cache(&mut self, _now: Instant) {}
    // Update logging context without fabricating a protocol exchange.
    fn set_browse_context(&mut self, _path: &str) {}
    fn download(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        resolve: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        progress: &mut dyn FnMut(TransferProgress),
    ) -> Result<(), String>;
    fn upload(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        resolve: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        progress: &mut dyn FnMut(TransferProgress),
    ) -> Result<(), String>;
    fn upload_for_move(
        &mut self,
        _local: &Path,
        _remote: &str,
        _cancel: &AtomicBool,
        _resolve: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        _progress: &mut dyn FnMut(TransferProgress),
        _proofs: &mut ndr::remote::UploadedSources,
    ) -> Result<(), String> {
        Err("This upload backend cannot verify source removal; use Copy instead".into())
    }
    /// Original FTP engine FUN_0045d0b4 (new folder), FUN_0045d214 (rename), FUN_0045de18 (delete folder/file list).
    fn mkdir(&mut self, path: &str) -> Result<(), String>;
    fn rename(&mut self, from: &str, to: &str) -> Result<(), String>;
    fn delete(&mut self, path: &str, is_dir: bool, cancel: &AtomicBool) -> Result<(), String>;
    /// Original FUN_0045e274 (path, permissions): FTP SITE CHMOD.
    fn chmod(&mut self, path: &str, mode: u32) -> Result<(), String>;
    /// Original FUN_0082a178 (SendCmd, any response code): a single FTP control command.
    fn command(&mut self, command: &str) -> Result<String, String>;
    fn close(&mut self);
}

impl PaneFs for Client {
    fn pwd(&mut self) -> Result<String, String> {
        Client::pwd(self)
    }
    fn change_directory(
        &mut self,
        current: &str,
        path: &str,
    ) -> Result<(String, Option<String>), String> {
        Client::change_directory(self, current, path)
    }
    fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        Client::list(self, path)
    }
    fn list_browse_cancel(
        &mut self,
        path: &str,
        _reuse: bool,
        cancel: &AtomicBool,
    ) -> Result<Arc<[RemoteEntry]>, String> {
        self.list_for_browse(path, cancel).map(Arc::from)
    }
    fn browse_epoch(&self) -> u64 {
        Client::browse_epoch(self)
    }
    fn download(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        resolve: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        progress: &mut dyn FnMut(TransferProgress),
    ) -> Result<(), String> {
        self.download_tree_with_conflicts(remote, local, cancel, resolve, progress)
    }
    fn upload(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        resolve: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        progress: &mut dyn FnMut(TransferProgress),
    ) -> Result<(), String> {
        self.upload_tree_with_conflicts(local, remote, cancel, resolve, progress)
    }
    fn upload_for_move(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        resolve: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        progress: &mut dyn FnMut(TransferProgress),
        proofs: &mut ndr::remote::UploadedSources,
    ) -> Result<(), String> {
        self.upload_tree_for_move(local, remote, cancel, resolve, progress, proofs)
    }
    fn mkdir(&mut self, path: &str) -> Result<(), String> {
        Client::mkdir(self, path)
    }
    fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        Client::rename(self, from, to)
    }
    fn delete(&mut self, path: &str, is_dir: bool, cancel: &AtomicBool) -> Result<(), String> {
        if is_dir {
            self.delete_tree(path, cancel)
        } else {
            Client::delete(self, path, false)
        }
    }
    fn chmod(&mut self, path: &str, mode: u32) -> Result<(), String> {
        Client::chmod(self, path, mode)
    }
    fn command(&mut self, command: &str) -> Result<String, String> {
        self.disable_browse_reconnect();
        Client::command(self, command)
    }
    fn close(&mut self) {
        let _ = Client::close(self);
    }
}

/// The real connection (RemoteHooks.pane_connect default).
pub(super) fn connect_client(config: &Config) -> Result<Box<dyn PaneFs>, String> {
    Client::connect_for_browse(config).map(|client| Box::new(client) as Box<dyn PaneFs>)
}

/// Original FTP engine +0x74 (log pane): record the control lines this connection sends and receives into the log.
/// The prefix on sent lines (original engine +0x1c) is the current remote folder learned from PWD·CWD.
pub(super) struct LoggedFs {
    pub inner: Box<dyn PaneFs>,
    pub log: Arc<Mutex<ndr::remote::ProtocolLog>>,
}

impl LoggedFs {
    fn run<R>(&mut self, f: impl FnOnce(&mut dyn PaneFs) -> R) -> R {
        let log = self.log.clone();
        let inner = self.inner.as_mut();
        ndr::remote::with_protocol_log(Some(&log), || f(inner))
    }
    fn set_prefix(&self, path: &str) {
        if let Ok(mut log) = self.log.lock() {
            log.prefix = path.to_owned();
        }
    }
}

impl PaneFs for LoggedFs {
    fn pwd(&mut self) -> Result<String, String> {
        let result = self.run(|fs| fs.pwd());
        if let Ok(path) = &result {
            self.set_prefix(path);
        }
        result
    }
    fn change_directory(
        &mut self,
        current: &str,
        path: &str,
    ) -> Result<(String, Option<String>), String> {
        let result = self.run(|fs| fs.change_directory(current, path));
        if let Ok((path, _)) = &result {
            self.set_prefix(path);
        }
        result
    }
    fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        // The original does CWD (engine +0x1c) into that folder before listing. NDR lists by path directly, so it uses that folder as the prefix.
        self.set_prefix(path);
        self.run(|fs| fs.list(path))
    }
    fn list_browse_cancel(
        &mut self,
        path: &str,
        reuse: bool,
        cancel: &AtomicBool,
    ) -> Result<Arc<[RemoteEntry]>, String> {
        self.set_prefix(path);
        self.run(|fs| fs.list_browse_cancel(path, reuse, cancel))
    }
    fn list_menu_cancel(
        &mut self,
        path: &str,
        cancel: &AtomicBool,
    ) -> Result<Arc<[RemoteEntry]>, String> {
        self.set_prefix(path);
        self.run(|fs| fs.list_menu_cancel(path, cancel))
    }
    fn browse_epoch(&self) -> u64 {
        self.inner.browse_epoch()
    }
    fn set_browse_context(&mut self, path: &str) {
        self.set_prefix(path);
    }
    fn download(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        resolve: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        progress: &mut dyn FnMut(TransferProgress),
    ) -> Result<(), String> {
        self.run(|fs| fs.download(remote, local, cancel, resolve, progress))
    }
    fn upload(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        resolve: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        progress: &mut dyn FnMut(TransferProgress),
    ) -> Result<(), String> {
        self.run(|fs| fs.upload(local, remote, cancel, resolve, progress))
    }
    fn upload_for_move(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        resolve: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        progress: &mut dyn FnMut(TransferProgress),
        proofs: &mut ndr::remote::UploadedSources,
    ) -> Result<(), String> {
        self.run(|fs| fs.upload_for_move(local, remote, cancel, resolve, progress, proofs))
    }
    fn mkdir(&mut self, path: &str) -> Result<(), String> {
        self.run(|fs| fs.mkdir(path))
    }
    fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        self.run(|fs| fs.rename(from, to))
    }
    fn delete(&mut self, path: &str, is_dir: bool, cancel: &AtomicBool) -> Result<(), String> {
        self.run(|fs| fs.delete(path, is_dir, cancel))
    }
    fn chmod(&mut self, path: &str, mode: u32) -> Result<(), String> {
        self.run(|fs| fs.chmod(path, mode))
    }
    fn command(&mut self, command: &str) -> Result<String, String> {
        self.run(|fs| fs.command(command))
    }
    fn close(&mut self) {
        self.run(|fs| fs.close());
    }
}

const BROWSE_TTL: Duration = Duration::from_secs(4);
const BROWSE_COUNT: usize = 16;
const BROWSE_BYTES: usize = 4 * 1024 * 1024;

struct BrowseListing {
    path: String,
    fetched: Instant,
    rows: Arc<[RemoteEntry]>,
    bytes: usize,
}

/// A cache belongs to exactly one authenticated connection. It is neither
/// persisted nor used for conflicts, permission checks, or file mutations.
pub(super) struct CachedPaneFs {
    inner: Box<dyn PaneFs>,
    listings: std::collections::VecDeque<BrowseListing>,
    bytes: usize,
    epoch: u64,
}
impl CachedPaneFs {
    pub(super) fn new(inner: Box<dyn PaneFs>) -> Self {
        let epoch = inner.browse_epoch();
        Self {
            inner,
            listings: Default::default(),
            bytes: 0,
            epoch,
        }
    }
    fn clear(&mut self) {
        self.listings.clear();
        self.bytes = 0;
        self.epoch = self.inner.browse_epoch();
    }
    fn sync_epoch(&mut self) {
        if self.epoch != self.inner.browse_epoch() {
            self.clear();
        }
    }
    fn remove(&mut self, at: usize) -> BrowseListing {
        let entry = self.listings.remove(at).unwrap();
        self.bytes -= entry.bytes;
        entry
    }
    fn expire(&mut self, now: Instant) {
        let mut at = 0;
        while at < self.listings.len() {
            if now.saturating_duration_since(self.listings[at].fetched) >= BROWSE_TTL {
                self.remove(at);
            } else {
                at += 1;
            }
        }
    }
    fn hit(&mut self, path: &str, now: Instant) -> Option<Arc<[RemoteEntry]>> {
        self.sync_epoch();
        self.expire(now);
        let at = self.listings.iter().position(|entry| entry.path == path)?;
        let entry = self.remove(at);
        let rows = entry.rows.clone();
        // A hit updates the eviction order but never extends freshness.
        self.bytes += entry.bytes;
        self.listings.push_back(entry);
        Some(rows)
    }
    fn fetch_browse(
        &mut self,
        path: &str,
        cancel: &AtomicBool,
    ) -> Result<Arc<[RemoteEntry]>, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err("Operation cancelled".into());
        }
        let fetched = Instant::now();
        let epoch = self.inner.browse_epoch();
        let result = self.inner.list_browse_cancel(path, false, cancel);
        let same_session = epoch == self.inner.browse_epoch();
        if result.is_err() || !same_session {
            self.clear();
        } else if let Some(at) = self.listings.iter().position(|entry| entry.path == path) {
            self.remove(at);
        }
        let rows = result?;
        if cancel.load(Ordering::Relaxed) {
            return Err("Operation cancelled".into());
        }
        // A request crossing a reconnect may return a valid listing to
        // its caller, but cannot seed the new session's navigation cache.
        if same_session {
            self.remember_for_epoch(path, rows.clone(), fetched, Instant::now(), epoch);
        }
        Ok(rows)
    }
    #[cfg(test)]
    fn remember(&mut self, path: &str, rows: Arc<[RemoteEntry]>, fetched: Instant) {
        self.remember_at(path, rows, fetched, Instant::now());
    }
    #[cfg(test)]
    fn remember_at(
        &mut self,
        path: &str,
        rows: Arc<[RemoteEntry]>,
        fetched: Instant,
        now: Instant,
    ) {
        let epoch = self.inner.browse_epoch();
        self.remember_for_epoch(path, rows, fetched, now, epoch);
    }
    fn remember_for_epoch(
        &mut self,
        path: &str,
        rows: Arc<[RemoteEntry]>,
        fetched: Instant,
        now: Instant,
        expected_epoch: u64,
    ) {
        self.sync_epoch();
        // Reconnection between the LIST return and insertion must not
        // relabel rows as belonging to the newly adopted session.
        if self.epoch != expected_epoch {
            return;
        }
        self.expire(now);
        if let Some(at) = self.listings.iter().position(|entry| entry.path == path) {
            self.remove(at);
        }
        // Slow directory requests can consume the entire freshness window.
        // Return their rows to the caller, but never allocate a stale LRU entry.
        if now.saturating_duration_since(fetched) >= BROWSE_TTL {
            return;
        }
        let base = path
            .len()
            .saturating_add(std::mem::size_of::<BrowseListing>());
        // Reject oversized listings before walking their strings. The result
        // remains available to the pane; it simply never occupies the LRU.
        if base.saturating_add(
            rows.len()
                .saturating_mul(std::mem::size_of::<RemoteEntry>()),
        ) > BROWSE_BYTES
        {
            return;
        }
        let bytes = rows.iter().try_fold(base, |bytes, row| {
            let next = bytes
                .saturating_add(std::mem::size_of::<RemoteEntry>())
                .saturating_add(row.name.capacity())
                .saturating_add(row.permission.as_ref().map_or(0, String::capacity));
            (next <= BROWSE_BYTES).then_some(next)
        });
        let Some(bytes) = bytes else {
            return;
        };
        if self.inner.browse_epoch() != expected_epoch {
            self.clear();
            return;
        }
        while self.listings.len() >= BROWSE_COUNT || self.bytes.saturating_add(bytes) > BROWSE_BYTES
        {
            self.remove(0);
        }
        self.bytes += bytes;
        self.listings.push_back(BrowseListing {
            path: path.into(),
            fetched,
            rows,
            bytes,
        });
    }
}
impl PaneFs for CachedPaneFs {
    fn pwd(&mut self) -> Result<String, String> {
        let result = self.inner.pwd();
        if result.is_err() {
            self.clear();
        } else {
            self.sync_epoch();
        }
        result
    }
    fn change_directory(
        &mut self,
        current: &str,
        path: &str,
    ) -> Result<(String, Option<String>), String> {
        self.clear();
        self.inner.change_directory(current, path)
    }
    fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        let result = self.inner.list(path);
        if result.is_err() {
            self.clear();
        } else {
            self.sync_epoch();
            if let Some(at) = self.listings.iter().position(|entry| entry.path == path) {
                self.remove(at);
            }
        }
        result
    }
    fn list_browse(&mut self, path: &str, reuse: bool) -> Result<Arc<[RemoteEntry]>, String> {
        self.list_browse_cancel(path, reuse, &AtomicBool::new(false))
    }
    fn list_browse_cancel(
        &mut self,
        path: &str,
        reuse: bool,
        cancel: &AtomicBool,
    ) -> Result<Arc<[RemoteEntry]>, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err("Operation cancelled".into());
        }
        if reuse {
            if let Some(rows) = self.hit(path, Instant::now()) {
                self.inner.set_browse_context(path);
                if cancel.load(Ordering::Relaxed) {
                    return Err("Operation cancelled".into());
                }
                if self.epoch == self.inner.browse_epoch() {
                    return Ok(rows);
                }
                self.clear();
            }
        } else {
            self.clear();
        }
        self.fetch_browse(path, cancel)
    }
    fn list_menu_cancel(
        &mut self,
        path: &str,
        cancel: &AtomicBool,
    ) -> Result<Arc<[RemoteEntry]>, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err("Operation cancelled".into());
        }
        self.sync_epoch();
        let epoch = self.inner.browse_epoch();
        let result = self.inner.list_menu_cancel(path, cancel);
        if result.is_err() || epoch != self.inner.browse_epoch() {
            self.clear();
        } else if let Some(at) = self.listings.iter().position(|entry| entry.path == path) {
            self.remove(at);
        }
        let rows = result?;
        if cancel.load(Ordering::Relaxed) {
            return Err("Operation cancelled".into());
        }
        // The menu owns these rows. Do not seed navigation from a menu
        // observation: the user may return after a server-side mutation.
        Ok(rows)
    }
    fn download(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        resolve: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        progress: &mut dyn FnMut(TransferProgress),
    ) -> Result<(), String> {
        let result = self
            .inner
            .download(remote, local, cancel, resolve, progress);
        if result.is_err() {
            self.clear();
        } else {
            self.sync_epoch();
        }
        result
    }
    fn upload(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        resolve: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        progress: &mut dyn FnMut(TransferProgress),
    ) -> Result<(), String> {
        self.clear();
        self.inner.upload(local, remote, cancel, resolve, progress)
    }
    fn upload_for_move(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        resolve: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        progress: &mut dyn FnMut(TransferProgress),
        proofs: &mut ndr::remote::UploadedSources,
    ) -> Result<(), String> {
        self.clear();
        self.inner
            .upload_for_move(local, remote, cancel, resolve, progress, proofs)
    }
    fn mkdir(&mut self, path: &str) -> Result<(), String> {
        self.clear();
        self.inner.mkdir(path)
    }
    fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        self.clear();
        self.inner.rename(from, to)
    }
    fn delete(&mut self, path: &str, is_dir: bool, cancel: &AtomicBool) -> Result<(), String> {
        self.clear();
        self.inner.delete(path, is_dir, cancel)
    }
    fn chmod(&mut self, path: &str, mode: u32) -> Result<(), String> {
        self.clear();
        self.inner.chmod(path, mode)
    }
    fn command(&mut self, command: &str) -> Result<String, String> {
        // An arbitrary FTP control command may mutate any subtree.
        self.clear();
        self.inner.command(command)
    }
    fn prune_browse_cache(&mut self, now: Instant) {
        self.sync_epoch();
        self.expire(now);
    }
    fn browse_epoch(&self) -> u64 {
        self.inner.browse_epoch()
    }
    fn set_browse_context(&mut self, path: &str) {
        self.inner.set_browse_context(path);
        self.sync_epoch();
    }
    fn close(&mut self) {
        self.clear();
        self.inner.close();
    }
}

#[cfg(test)]
#[test]
fn batch452_remote_browse_cache_enforces_age_and_budget() {
    struct NeverFs(Arc<std::sync::atomic::AtomicU64>, Arc<AtomicBool>);
    impl PaneFs for NeverFs {
        fn browse_epoch(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
        fn set_browse_context(&mut self, _: &str) {
            self.1.store(true, Ordering::Relaxed);
        }
        fn pwd(&mut self) -> Result<String, String> {
            unreachable!()
        }
        fn change_directory(
            &mut self,
            _: &str,
            _: &str,
        ) -> Result<(String, Option<String>), String> {
            unreachable!()
        }
        fn list(&mut self, _: &str) -> Result<Vec<RemoteEntry>, String> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(vec![RemoteEntry {
                name: "reconnected".into(),
                ..Default::default()
            }])
        }
        fn download(
            &mut self,
            _: &str,
            _: &Path,
            _: &AtomicBool,
            _: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
            _: &mut dyn FnMut(TransferProgress),
        ) -> Result<(), String> {
            unreachable!()
        }
        fn upload(
            &mut self,
            _: &Path,
            _: &str,
            _: &AtomicBool,
            _: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
            _: &mut dyn FnMut(TransferProgress),
        ) -> Result<(), String> {
            unreachable!()
        }
        fn mkdir(&mut self, _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn rename(&mut self, _: &str, _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn delete(&mut self, _: &str, _: bool, _: &AtomicBool) -> Result<(), String> {
            unreachable!()
        }
        fn chmod(&mut self, _: &str, _: u32) -> Result<(), String> {
            unreachable!()
        }
        fn command(&mut self, _: &str) -> Result<String, String> {
            unreachable!()
        }
        fn close(&mut self) {}
    }
    let epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut cache = CachedPaneFs::new(Box::new(NeverFs(epoch.clone(), cancelled.clone())));
    let now = Instant::now();
    let rows: Arc<[RemoteEntry]> = Arc::from(vec![RemoteEntry {
        name: "sample".into(),
        ..Default::default()
    }]);
    for i in 0..BROWSE_COUNT {
        cache.remember(&format!("/{i}"), rows.clone(), now);
    }
    assert!(Arc::ptr_eq(&rows, &cache.hit("/0", now).unwrap()));
    cache.remember("/new", rows.clone(), now);
    assert_eq!(cache.listings.len(), BROWSE_COUNT);
    assert!(cache.hit("/1", now).is_none());
    cache.prune_browse_cache(now + BROWSE_TTL);
    assert!(cache.hit("/0", now + BROWSE_TTL).is_none());
    assert_eq!(cache.bytes, 0);
    let huge: Arc<[RemoteEntry]> = Arc::from(vec![RemoteEntry {
        name: "x".repeat(BROWSE_BYTES),
        ..Default::default()
    }]);
    cache.remember("/huge", huge, now);
    assert!(cache.listings.is_empty());
    // A reconnect invalidates all paths even if the next operation
    // would otherwise hit the cache within the four-second TTL.
    cache.remember("/first", rows.clone(), now);
    cache.remember("/second", rows.clone(), now);
    epoch.store(1, Ordering::Relaxed);
    assert!(cache.hit("/first", now).is_none());
    assert!(cache.listings.is_empty());
    assert_eq!(cache.bytes, 0);
    cache.remember("/first", rows.clone(), now);
    assert!(Arc::ptr_eq(&cache.hit("/first", now).unwrap(), &rows));
    assert_eq!(cache.browse_epoch(), 1);
    // The cancellation can arrive while setting the cached log context.
    assert!(
        cache
            .list_browse_cancel("/first", true, &cancelled)
            .is_err()
    );
    assert!(cancelled.load(Ordering::Relaxed));
    cancelled.store(false, Ordering::Relaxed);
    let fetched = cache
        .list_browse_cancel("/reconnect", false, &cancelled)
        .unwrap();
    assert_eq!(fetched[0].name, "reconnected");
    assert!(
        cache.hit("/reconnect", Instant::now()).is_none(),
        "cross-session listing seeded the new cache"
    );
    // Even when LIST completed in its original session, a reconnect
    // before insertion must not associate old rows with the new epoch.
    let previous = epoch.load(Ordering::Relaxed);
    epoch.fetch_add(1, Ordering::Relaxed);
    cache.remember_for_epoch("/late", rows.clone(), now, now, previous);
    assert!(cache.hit("/late", now).is_none());
    assert!(cache.listings.is_empty());
    cache.remember_at("/slow", rows.clone(), now, now + BROWSE_TTL);
    assert!(cache.listings.is_empty());
    assert_eq!(cache.bytes, 0);
}
/// One directory's display-only permissions. Store its exact slash
/// prefix once, not in every key. A stale snapshot can never match a
/// different directory. Remote filenames are case-sensitive and may
/// contain literal backslashes, Unicode, or even slash-like characters.
#[derive(Debug)]
pub(super) struct RemoteMetadata<T> {
    prefix: String,
    values: HashMap<String, T>,
}
impl<T> Default for RemoteMetadata<T> {
    fn default() -> Self {
        Self {
            prefix: String::new(),
            values: HashMap::new(),
        }
    }
}
impl<T> RemoteMetadata<T> {
    fn new(directory: &str) -> Self {
        Self {
            prefix: join_remote(directory, ""),
            values: HashMap::new(),
        }
    }
    fn insert(&mut self, name: &str, value: T) {
        self.values.insert(name.to_owned(), value);
    }
    pub(super) fn for_directory(&self, directory: &str) -> Option<&HashMap<String, T>> {
        let matches = if directory.ends_with('/') {
            self.prefix == directory
        } else {
            self.prefix.strip_suffix('/') == Some(directory)
        };
        matches.then_some(&self.values)
    }
    fn get_path(&self, path: &str) -> Option<&T> {
        if self.prefix.is_empty() {
            return None;
        }
        self.values.get(path.strip_prefix(&self.prefix)?)
    }
}
#[cfg(test)]
#[test]
fn batch2430_remote_metadata_prefix_once_preserves_exact_lookup() {
    let names = [
        "file.txt",
        "File.txt",
        "a\\b",
        "\u{ac00}\u{1f9ea}",
        "nested/name",
        "/absolute",
    ];
    for directory in ["", "/", "/pub", "/pub/", "/pub//", "/a\\b", "/\u{ac00}"] {
        let mut metadata = RemoteMetadata::new(directory);
        for (i, name) in names.iter().enumerate() {
            metadata.insert(name, i);
        }
        let old: HashMap<_, _> = names
            .iter()
            .enumerate()
            .map(|(i, name)| (join_remote(directory, name), i))
            .collect();
        for name in names {
            let path = join_remote(directory, name);
            assert_eq!(metadata.get_path(&path), old.get(&path));
            assert_eq!(
                metadata.for_directory(directory).unwrap().get(name),
                old.get(&path)
            );
        }
        assert!(metadata.for_directory("/different/").is_none());
        assert!(metadata.get_path("/different/file.txt").is_none());
    }
    assert!(
        RemoteMetadata::<u32>::default()
            .for_directory("/")
            .is_none()
    );
}
/// Retain only the visible rows of the last coherent log revision. The
/// weak owner prevents accidentally displaying a disconnected session's log.
pub(super) struct FtpLogSnapshot {
    owner: std::sync::Weak<Mutex<ndr::remote::ProtocolLog>>,
    count: usize,
    revision: u64,
    start: usize,
    rows: Vec<String>,
    selected: Option<usize>,
    pending_click: Option<usize>,
}
impl FtpLogSnapshot {
    fn belongs_to(&self, log: &Arc<Mutex<ndr::remote::ProtocolLog>>) -> bool {
        self.owner.ptr_eq(&Arc::downgrade(log))
    }
    fn line(&self, index: usize) -> Option<&str> {
        self.rows
            .get(index.checked_sub(self.start)?)
            .map(String::as_str)
    }
    fn update(
        previous: Option<Self>,
        owner: &Arc<Mutex<ndr::remote::ProtocolLog>>,
        log: &ndr::remote::ProtocolLog,
        range: std::ops::Range<usize>,
    ) -> Self {
        let end = range.end.min(log.lines.len());
        let start = range.start.min(end);
        if previous.as_ref().is_some_and(|p| {
            p.belongs_to(owner)
                && p.revision == log.revision
                && p.start == start
                && p.rows.len() == end - start
        }) {
            let mut p = previous.unwrap();
            p.selected = p.pending_click.or(log.selected);
            return p;
        }
        let pending_click = previous
            .as_ref()
            .filter(|p| p.belongs_to(owner) && p.revision == log.revision)
            .and_then(|p| p.pending_click);
        Self {
            owner: Arc::downgrade(owner),
            count: log.lines.len(),
            revision: log.revision,
            start,
            rows: log.lines[start..end].to_vec(),
            selected: pending_click.or(log.selected),
            pending_click,
        }
    }
    fn apply_pending(&mut self, log: &mut ndr::remote::ProtocolLog) {
        if let Some(i) = self.pending_click.take() {
            if self.revision == log.revision && i < log.lines.len() {
                log.selected = Some(i);
            }
        }
        self.selected = log.selected;
    }
}
#[test]
fn batch7141_ftp_log_snapshot_preserves_visible_revision_without_session_leak() {
    let owner = Arc::new(Mutex::new(ndr::remote::ProtocolLog::default()));
    let mut log = owner.lock().unwrap();
    for i in 0..100 {
        log.received(&format!("line {i}"));
    }
    let snapshot = FtpLogSnapshot::update(None, &owner, &log, 95..100);
    assert_eq!(snapshot.rows.len(), 5);
    assert_eq!(snapshot.line(99), Some("line 99"));
    assert_eq!(snapshot.line(94), None);
    assert!(owner.try_lock().is_err());
    assert_eq!(snapshot.line(99), Some("line 99"));
    let other = Arc::new(Mutex::new(ndr::remote::ProtocolLog::default()));
    assert!(!snapshot.belongs_to(&other));
    let ptr = snapshot.rows.as_ptr();
    log.selected = Some(98);
    let snapshot = FtpLogSnapshot::update(Some(snapshot), &owner, &log, 95..100);
    assert_eq!(snapshot.rows.as_ptr(), ptr);
    assert_eq!(snapshot.selected, Some(98));
    let mut snapshot = snapshot;
    snapshot.pending_click = Some(97);
    let mut snapshot = FtpLogSnapshot::update(Some(snapshot), &owner, &log, 94..100);
    snapshot.apply_pending(&mut log);
    assert_eq!(log.selected, Some(97));
    snapshot.pending_click = Some(96);
    log.received("next");
    let mut snapshot = FtpLogSnapshot::update(Some(snapshot), &owner, &log, 96..101);
    snapshot.apply_pending(&mut log);
    assert_eq!(log.selected, Some(100));
    assert_eq!(snapshot.line(100), Some("next"));
    assert_eq!(snapshot.count, 101);
}
/// An FTP-mode pane's connection and its current remote folder.
#[derive(Clone)]
pub(super) struct PaneRemote {
    pub fs: Arc<Mutex<Box<dyn PaneFs>>>,
    pub host: String,
    pub protocol: String,
    pub port: u16,
    pub path: String,
    pub tree: Arc<Mutex<super::remote_tree::RemoteTree>>,
    /// Original [+0xd6c]+0x14 (FTP engine transferring).
    pub busy: Arc<AtomicBool>,
    /// Permission bits from the last listing (remote path → mode). Original item +0x74 (the value passed to TfFTPAttributes).
    pub modes: Arc<Mutex<Arc<RemoteMetadata<u32>>>>,
    /// Permission texts from the last FTP listing (remote path → MLSD "perm" fact or LIST mode column), shown in the attribute cell.
    pub permissions: Arc<Mutex<Arc<RemoteMetadata<Arc<str>>>>>,
    /// The lines of the original pane +0x358 FTP log pane (FUN_0048d7ac). Absent on the first connection to an SFTP site.
    /// The adapter's client setup FUN_0045adac attaches an IO handler whose sent (FUN_0045afd0, direction 1) and received
    /// (FUN_0045b0b4, direction 0) callbacks forward each control line to the adapter's OnLog event (+0x48), which fills this pane.
    pub log: Option<Arc<Mutex<ndr::remote::ProtocolLog>>>,
}

/// Session slots have opaque, pane-local identifiers. Unlike an FTP URL,
/// the identifier is unique even for two logins to the same host and path.
/// Only the displayed connection lives in Pane::remote; inactive connections
/// retain their own client, cache, current directory, log and cursor.
pub(super) struct RemoteTab {
    pub caption: String,
    pub endpoint: String,
    pub local_path: PathBuf,
    pub state: RemoteTabState,
}

pub(super) enum RemoteTabState {
    Connecting {
        activate: bool,
    },
    Active,
    Parked {
        remote: PaneRemote,
        log_height: f32,
        focus: Option<String>,
    },
}

impl RemoteTab {
    pub(super) fn connecting(&self) -> bool {
        matches!(self.state, RemoteTabState::Connecting { .. })
    }
}

pub(super) fn remote_tab_key(serial: u64) -> PathBuf {
    PathBuf::from(format!("::ndr-remote-tab-{serial}::"))
}

/// A pending connection keeps its saved-profile identity. A user-approved
/// SFTP key is persisted only after authentication succeeds.
pub(super) struct PaneConnectRequest {
    site: SiteProfile,
    password: String,
    saved: Option<SiteProfile>,
}

impl PaneRemote {
    /// Whether this is an SFTP site (no FTP log pane, like the original).
    pub(super) fn is_sftp(&self) -> bool {
        self.protocol.eq_ignore_ascii_case("SFTP")
    }

    /// Path of a list item ("ftp://host/folder/name"). It cannot be opened as a local path (the first segment contains ":").
    pub(super) fn item_path(&self, name: &str) -> PathBuf {
        // Build the pseudo-path in one allocation, preserving the exact
        // original UTF-8 spelling (never use Windows path normalization).
        let mut path =
            String::with_capacity(6 + self.host.len() + self.path.len() + 1 + name.len());
        path.push_str("ftp://");
        path.push_str(&self.host);
        append_remote(&mut path, &self.path, name);
        PathBuf::from(path)
    }
    /// The remote part of item_path.
    pub(super) fn remote_of(&self, path: &Path) -> Option<String> {
        // A Unix server can have a literal backslash in a filename.
        // Replacing it with "/" would target a different remote item.
        let text = path.as_os_str().to_str()?;
        let rest = text
            .strip_prefix("ftp://")
            .and_then(|s| s.strip_prefix(&self.host))
            .or_else(|| {
                text.strip_prefix("ftp:/")
                    .and_then(|s| s.strip_prefix(&self.host))
            })?;
        if !rest.is_empty() && !rest.starts_with('/') {
            return None;
        }
        Some(if rest.is_empty() {
            "/".to_owned()
        } else {
            rest.to_owned()
        })
    }
    /// Show the real protocol/port in user-visible addresses. Internal row
    /// paths retain the legacy ftp:// pseudo-path encoding.
    pub(super) fn endpoint(&self) -> String {
        let host = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let default_port = if self.is_sftp() { 22 } else { 21 };
        let authority = if self.port == default_port {
            host
        } else {
            format!("{host}:{}", self.port)
        };
        format!("{}://{authority}", self.protocol.to_ascii_lowercase())
    }
    pub(super) fn url(&self, path: &str) -> String {
        format!(
            "{}{}{}",
            self.endpoint(),
            if path.starts_with('/') { "" } else { "/" },
            path
        )
    }
    pub(super) fn address(&self) -> String {
        self.url(&self.path)
    }
}

/// Join a remote path ("/"-separated).
fn append_remote(path: &mut String, directory: &str, name: &str) {
    path.push_str(directory);
    if !directory.ends_with('/') {
        path.push('/');
    }
    path.push_str(name);
}
pub(super) fn join_remote(directory: &str, name: &str) -> String {
    let mut path = String::with_capacity(
        directory.len() + usize::from(!directory.ends_with('/')) + name.len(),
    );
    append_remote(&mut path, directory, name);
    path
}

/// Original FUN_00440734: site menu line text (up to 10 as "&1. name", up to 35 as "&A. name", then "36. name").
pub(super) fn site_menu_caption(index: usize, name: &str) -> String {
    if index < 10 {
        format!("&{}. {name}", index + 1)
    } else if index < 35 {
        format!("&{}. {name}", char::from(b'A' + (index - 10) as u8))
    } else {
        format!("{}. {name}", index + 1)
    }
}

/// Original TfFTPQuickConnect (cbHost·ePort·eUser·ePassword·chkPassive·chkAddToSites).
#[derive(Clone, Debug)]
pub(super) struct FtpQuickForm {
    pub protocol: String,
    pub host: String,
    pub port: String,
    pub user: String,
    pub password: String,
    pub passive: bool,
    pub add_to_sites: bool,
    pub recent_hosts: Vec<String>,
    pub pane: usize,
}

/// Accept both a hostname and a remote URL. Keep credentials out of host
/// history and reject invalid ports instead of silently truncating them.
fn quick_endpoint(form: &FtpQuickForm) -> Option<(String, String, i64, String)> {
    let input = form.host.trim();
    let mut protocol = form.protocol.clone();
    let mut endpoint = input;
    if let Some((scheme, rest)) = input.split_once("://") {
        protocol = scheme.to_ascii_uppercase();
        // Never silently downgrade a selected encrypted connection.
        if protocol != form.protocol && form.protocol != "FTP" {
            return None;
        }
        endpoint = rest;
    }
    if !matches!(protocol.as_str(), "FTP" | "FTPS" | "SFTP") {
        return None;
    }
    let (authority, initial) = endpoint
        .split_once('/')
        .map_or((endpoint, String::new()), |(host, path)| {
            (host, format!("/{path}"))
        });
    if authority.is_empty()
        || authority.contains(['@', '?', '#'])
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        || initial.chars().any(char::is_control)
    {
        return None;
    }
    let (host, embedded_port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(':')?)
        };
        (host, port)
    } else if authority.matches(':').count() == 1 {
        let (host, port) = authority.rsplit_once(':')?;
        (host, Some(port))
    } else {
        (authority, None)
    };
    if host.is_empty() || host.contains(['/', '\\', '[', ']']) {
        return None;
    }
    let mut port = embedded_port
        .unwrap_or(form.port.trim())
        .parse::<u16>()
        .ok()
        .filter(|&n| n != 0)?;
    if embedded_port.is_none() && input.contains("://") && protocol != form.protocol {
        let previous_default = if form.protocol == "SFTP" { 22 } else { 21 };
        if port == previous_default {
            port = if protocol == "SFTP" { 22 } else { 21 };
        }
    }
    if protocol == "FTP" && port == 22 {
        protocol = "SFTP".into();
    }
    if protocol == "SFTP" && form.user.trim().is_empty() {
        return None;
    }
    Some((protocol, host.to_owned(), i64::from(port), initial))
}

/// Original TfFTPQuickConnect (ClientWidth 424 × ClientHeight 164): lURL(13,22) cbHost(94,20 220×21), lPort(320,23) ePort(364,20 49×21 centered),
/// lUser(13,59) eUser(94,57 121×21), lPassword(13,86) ePassword(94,84 121×21 '*'), chkPassive(291,88), chkAddToSites(13,132),
/// btnOk(255,128 75×25 default) btnCancel(338,128 75×25). Some(true) on OK, Some(false) on Cancel.
pub(super) fn ftp_quick_ui(
    ui: &mut egui::Ui,
    form: &mut FtpQuickForm,
    language: &compat::Language,
    first_frame: bool,
    enter: bool,
) -> Option<bool> {
    // Captions keep their '&' so Alt+letter works like the original (lURL &D → cbHost, lPort &P, lUser &U, lPassword &W, chkPassive &S,
    // chkAddToSites &A, btnOk &C). Previously the labels had no access keys, so Alt+U typed into the host box.
    let raw = |key: &str, fallback: &str| {
        language
            .raw(&format!("formFTPQuickConnect.{key}"))
            .unwrap_or_else(|| fallback.to_owned())
    };
    let address = raw("Caption.lURL", "A&ddress:");
    let user = raw("Caption.lUser", "&User:");
    let password = raw("Caption.lPassword", "&Password:");
    let port = raw("Caption.lPort", "&Port:");
    let protocol = language.text("formFTPSiteManager.Caption.lServerType", "&Server type");
    let passive = raw("Caption.chkPassive", "Passive Mode(&S)");
    let add = raw("Caption.chkAddToSites", "&Add to the FTP site list");
    let ok = raw("Caption.btnOk", "&Connect");
    let cancel = raw("Caption.btnCancel", "Cancel");
    let measure = |s: &str| super::original_dialogs::caption_width(ui, s);
    let label_width = [&address, &user, &password, &protocol]
        .into_iter()
        .map(|s| measure(s) + 8.0)
        .fold(81.0_f32, f32::max);
    let field = 13.0 + label_width;
    let port_width = (measure(&port) + 6.0).max(44.0);
    let button_width = (measure(&ok).max(measure(&cancel)) + 22.0).max(75.0);
    let width = (field + 226.0 + port_width + 60.0)
        .max(13.0 + measure(&passive) + 44.0)
        .max(13.0 + measure(&add) + 36.0 + 2.0 * button_width + 32.0)
        .max(424.0);
    let screen = ui.ctx().content_rect();
    if width + 40.0 > screen.width() || screen.height() < 280.0 {
        use super::original_dialogs::{flowing_label, flowing_option, responsive_scroll_form};
        let labels = [ok, cancel];
        let (_, choice) = responsive_scroll_form(
            ui,
            "ftp-quick-responsive",
            egui::vec2(width.min(540.0), 460.0),
            &labels,
            |ui| {
                let host_id = egui::Id::new("ftp-quick-host");
                flowing_label(ui, &address, host_id);
                let mut address_changed = false;
                ui.horizontal(|ui| {
                    let width =
                        (ui.available_width() - 28.0 - ui.spacing().item_spacing.x).max(1.0);
                    let host = ui.add_sized(
                        [width, 23.0],
                        super::form_widgets::text_edit(&mut form.host).id(host_id),
                    );
                    if first_frame {
                        host.request_focus();
                    }
                    address_changed = host.changed();
                    ui.menu_button("▼", |ui| {
                        for host in &form.recent_hosts {
                            if ui.dialog_button(host).clicked() {
                                form.host = host.clone();
                                address_changed = true;
                                ui.close();
                            }
                        }
                    });
                });
                if address_changed {
                    if let Some((scheme, _)) = form.host.trim().split_once("://") {
                        let scheme = scheme.to_ascii_uppercase();
                        if matches!(scheme.as_str(), "FTP" | "FTPS" | "SFTP")
                            && scheme != form.protocol
                        {
                            let default = if form.protocol == "SFTP" { "22" } else { "21" };
                            if form.port.trim().is_empty() || form.port.trim() == default {
                                form.port = if scheme == "SFTP" {
                                    "22".into()
                                } else {
                                    "21".into()
                                };
                            }
                            form.protocol = scheme;
                        }
                    }
                }
                for (caption, value, id, secret) in [
                    (&port, &mut form.port, "ftp-quick-port", false),
                    (&user, &mut form.user, "ftp-quick-user", false),
                    (&password, &mut form.password, "ftp-quick-password", true),
                ] {
                    let id = egui::Id::new(id);
                    flowing_label(ui, caption, id);
                    ui.add_sized(
                        [ui.available_width(), 23.0],
                        super::form_widgets::text_edit(value)
                            .id(id)
                            .password(secret),
                    );
                }
                let protocol_id = egui::Id::new("ftp-quick-protocol");
                flowing_label(ui, &protocol, protocol_id);
                let old = form.protocol.clone();
                egui::ComboBox::from_id_salt(protocol_id)
                    .width((ui.available_width() - 8.0).max(40.0))
                    .selected_text(&form.protocol)
                    .show_opaque(ui, |ui| {
                        for value in ["FTP", "FTPS", "SFTP"] {
                            ui.combo_value(&mut form.protocol, value.to_owned(), value);
                        }
                    });
                if old != form.protocol {
                    let default = if old == "SFTP" { "22" } else { "21" };
                    if form.port.trim().is_empty() || form.port.trim() == default {
                        form.port = if form.protocol == "SFTP" {
                            "22".into()
                        } else {
                            "21".into()
                        };
                    }
                }
                ui.add_enabled_ui(form.protocol != "SFTP", |ui| {
                    if flowing_option(ui, &passive, form.passive, false) {
                        form.passive = !form.passive;
                    }
                });
                if flowing_option(ui, &add, form.add_to_sites, false) {
                    form.add_to_sites = !form.add_to_sites;
                }
            },
        );
        return choice.map(|i| i == 0).or_else(|| enter.then_some(true));
    }
    let mut result = None;
    let (area, _) = ui.allocate_exact_size(egui::vec2(width, 220.0), egui::Sense::hover());
    let at = |x: f32, y: f32, w: f32, h: f32| {
        egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h))
    };
    let (host_id, port_id, user_id, password_id) = (
        egui::Id::new("ftp-quick-host"),
        egui::Id::new("ftp-quick-port"),
        egui::Id::new("ftp-quick-user"),
        egui::Id::new("ftp-quick-password"),
    );
    super::original_dialogs::access_label(
        ui,
        at(13.0, 22.0, label_width - 4.0, 18.0),
        &address,
        host_id,
    );
    // Original cbHost is a drop-down combo (▼ even with no recent hosts) and is the first control: it has the focus when the window opens.
    // Previously the ▼ showed only with recent hosts and nothing had the focus.
    let host_width = width - field - port_width - 88.0;
    let host = ui.put(
        at(field, 20.0, host_width, 21.0),
        super::form_widgets::text_edit(&mut form.host).id(host_id),
    );
    let mut address_changed = host.changed();
    if first_frame {
        host.request_focus();
    }
    {
        ui.scope_builder(
            egui::UiBuilder::new().max_rect(at(field + host_width, 20.0, 22.0, 21.0)),
            |ui| {
                ui.menu_button("▼", |ui| {
                    for host in form.recent_hosts.clone() {
                        if ui.dialog_button(&host).clicked() {
                            form.host = host;
                            address_changed = true;
                            ui.close();
                        }
                    }
                });
            },
        );
    }
    if address_changed {
        if let Some((scheme, _)) = form.host.trim().split_once("://") {
            let scheme = scheme.to_ascii_uppercase();
            if matches!(scheme.as_str(), "FTP" | "FTPS" | "SFTP") && scheme != form.protocol {
                let old_default = if form.protocol == "SFTP" { "22" } else { "21" };
                if form.port.trim().is_empty() || form.port.trim() == old_default {
                    form.port = if scheme == "SFTP" {
                        "22".into()
                    } else {
                        "21".into()
                    };
                }
                form.protocol = scheme;
            }
        }
    }
    super::original_dialogs::access_label(
        ui,
        at(width - port_width - 60.0, 23.0, port_width - 2.0, 18.0),
        &port,
        port_id,
    );
    ui.put(
        at(width - 60.0, 20.0, 49.0, 21.0),
        super::form_widgets::text_edit(&mut form.port)
            .id(port_id)
            .horizontal_align(egui::Align::Center),
    );
    super::original_dialogs::access_label(
        ui,
        at(13.0, 59.0, label_width - 4.0, 18.0),
        &user,
        user_id,
    );
    ui.put(
        at(field, 57.0, (width - field - 11.0).min(260.0), 21.0),
        super::form_widgets::text_edit(&mut form.user).id(user_id),
    );
    super::original_dialogs::access_label(
        ui,
        at(13.0, 86.0, label_width - 4.0, 18.0),
        &password,
        password_id,
    );
    ui.put(
        at(field, 84.0, (width - field - 11.0).min(260.0), 21.0),
        super::form_widgets::text_edit(&mut form.password)
            .id(password_id)
            .password(true),
    );
    let protocol_id = egui::Id::new("ftp-quick-protocol");
    super::original_dialogs::access_label(
        ui,
        at(13.0, 115.0, label_width - 4.0, 18.0),
        &protocol,
        protocol_id,
    );
    let old_protocol = form.protocol.clone();
    ui.scope_builder(
        egui::UiBuilder::new().max_rect(at(field, 112.0, 140.0, 22.0)),
        |ui| {
            egui::ComboBox::from_id_salt(protocol_id)
                .selected_text(&form.protocol)
                .width(136.0)
                .show_opaque(ui, |ui| {
                    for value in ["FTP", "FTPS", "SFTP"] {
                        ui.combo_value(&mut form.protocol, value.to_owned(), value);
                    }
                });
        },
    );
    if old_protocol != form.protocol {
        let default = if old_protocol == "SFTP" { "22" } else { "21" };
        if form.port.trim().is_empty() || form.port.trim() == default {
            form.port = if form.protocol == "SFTP" {
                "22".into()
            } else {
                "21".into()
            };
        }
    }
    let passive_enabled = form.protocol != "SFTP";
    ui.add_enabled_ui(passive_enabled, |ui| {
        super::original_dialogs::access_checkbox(
            ui,
            at(13.0, 145.0, width - 24.0, 20.0),
            &mut form.passive,
            &passive,
        );
    });
    super::original_dialogs::access_checkbox(
        ui,
        at(13.0, 188.0, width - 2.0 * button_width - 42.0, 20.0),
        &mut form.add_to_sites,
        &add,
    );
    if super::original_dialogs::access_button(
        ui,
        at(width - 19.0 - 2.0 * button_width, 184.0, button_width, 25.0),
        &ok,
    ) {
        result = Some(true);
    }
    if super::original_dialogs::access_button(
        ui,
        at(width - 11.0 - button_width, 184.0, button_width, 25.0),
        &cancel,
    ) {
        result = Some(false);
    }
    if enter && result.is_none() {
        result = Some(true);
    }
    result
}

/// A single lvFTPProgress row (columns " ;Local;Progress; ;Remote").
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FtpResultRow {
    pub upload: bool,
    pub local: String,
    pub remote: String,
    pub size: Option<u64>,
    pub done: u64,
    pub state: RowState,
    /// When this row's transfer began (original OnWorkBegin FUN_00468d08 stores Now and resets the speed), for lFTPTransferred's KB/s.
    pub started: Option<std::time::Instant>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RowState {
    Waiting,
    Running,
    Done,
    Cancelled,
    Failed(String),
}

/// Sum the known totals and transferred bytes in one pass. An unknown
/// folder size is not treated as 100% complete.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct FtpQueueSummary {
    done: u64,
    total: u64,
    percent: u64,
    unknown: bool,
    estimated_fraction: f32,
    visible: usize,
    has_rows: bool,
    speed: f64,
}
pub(super) struct FtpResultSnapshot {
    summary: FtpQueueSummary,
    start: usize,
    visible: Vec<FtpResultRow>,
}
fn ftp_queue_summary(rows: &[FtpResultRow], now: Instant) -> FtpQueueSummary {
    let (mut done, mut total, mut unknown, mut visible) = (0u64, 0u64, false, 0usize);
    let mut running = false;
    let mut speed = 0.0;
    let mut finished_rows = 0usize;
    for r in rows {
        finished_rows += usize::from(r.state == RowState::Done);
        let size = r.size.filter(|s| *s >= r.done);
        total = total.saturating_add(size.unwrap_or(r.done));
        unknown |= size.is_none() && matches!(r.state, RowState::Waiting | RowState::Running);
        visible += usize::from(r.state != RowState::Done);
        if !running && r.state == RowState::Running {
            running = true;
            speed = r
                .started
                .map(|t| now.saturating_duration_since(t).as_secs())
                .filter(|s| *s > 0)
                .map_or(0.0, |seconds| r.done as f64 / 1024.0 / seconds as f64);
        }
        let received = match r.state {
            RowState::Done => size.unwrap_or(r.done),
            RowState::Running | RowState::Cancelled | RowState::Failed(_) => r.done,
            RowState::Waiting => 0,
        };
        done = done.saturating_add(received);
    }
    let percent = if unknown {
        0
    } else if total == 0 {
        100
    } else {
        (done.min(total) as u128 * 100 / total as u128) as u64
    };
    FtpQueueSummary {
        done,
        total,
        percent,
        unknown,
        // Unknown byte totals can still use the actual completed queue rows.
        estimated_fraction: (finished_rows as f32 / rows.len().max(1) as f32).min(0.85),
        visible,
        has_rows: !rows.is_empty(),
        speed,
    }
}
#[cfg(test)]
pub(super) fn ftp_totals(rows: &[FtpResultRow]) -> (u64, u64, u64) {
    let s = ftp_queue_summary(rows, Instant::now());
    (s.done, s.total, s.percent)
}
#[test]
fn batch7442_ftp_queue_summary_does_not_report_stale_size_as_complete() {
    let now = Instant::now();
    let row = FtpResultRow {
        upload: true,
        local: "a".into(),
        remote: "/a".into(),
        size: Some(4),
        done: 8,
        state: RowState::Running,
        started: Some(now - Duration::from_secs(2)),
    };
    let summary = ftp_queue_summary(std::slice::from_ref(&row), now);
    assert_eq!(
        (
            summary.done,
            summary.total,
            summary.percent,
            summary.unknown,
            summary.visible
        ),
        (8, 8, 0, true, 1)
    );
    assert_eq!(summary.speed, 8.0 / 2048.0);
    let mut finished = row;
    finished.state = RowState::Done;
    let summary = ftp_queue_summary(&[finished], now);
    assert_eq!(
        (
            summary.done,
            summary.total,
            summary.percent,
            summary.unknown,
            summary.visible
        ),
        (8, 8, 100, false, 0)
    );
}

/// Original OnWork FUN_00468f0c: speed = bytes of the item in transfer / 1024 / whole seconds (DecodeTime h·m·s) since its OnWorkBegin
/// (FUN_00468d08); it stays 0 during the first second. A folder row counts the bytes of all its files. Previously all bytes of the queue were
/// divided by the time since the queue began.
#[cfg(test)]
pub(super) fn ftp_speed(rows: &[FtpResultRow], now: std::time::Instant) -> f64 {
    rows.iter()
        .find(|r| r.state == RowState::Running)
        .and_then(|r| {
            r.started
                .map(|t| (r.done, now.saturating_duration_since(t).as_secs()))
        })
        .filter(|&(_, seconds)| seconds > 0)
        .map_or(0.0, |(bytes, seconds)| {
            bytes as f64 / 1024.0 / seconds as f64
        })
}

/// Original lFTPTransferred: wsprintf("%d %% (%s / %s) - %s", percent, bytes received, total size, FormatFloat("0.00 KB/s", speed)).
/// Sizes come from StrFormatByteSizeW (format_size).
pub(super) fn ftp_transferred_text(
    percent: u64,
    done: &str,
    total: &str,
    kb_per_second: f64,
) -> String {
    format!("{percent} % ({done} / {total}) - {kb_per_second:.2} KB/s")
}

impl FtpResultRow {
    /// Original FUN_0043f04c event 1 lvFTPProgress column text: Progress column = percent/10 '>' chars (upload, local → remote) or '<' (download),
    /// fourth column (right-aligned) = "%d%" (wsprintf "%d%%"). When the item size is unknown, use the overall percent (`overall`) like the original.
    /// Waiting rows leave both blank; cancelled/failed rows show the NDR status text (the original removes finished rows).
    #[cfg(test)]
    pub(super) fn progress_cells(&self, overall: u64, ko: bool) -> (String, String) {
        let language = compat::Language::load(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages"),
            if ko { "ko" } else { "en" },
        );
        self.progress_cells_localized(overall, &language)
    }

    fn progress_cells_localized(
        &self,
        overall: u64,
        language: &compat::Language,
    ) -> (String, String) {
        let size = self.size.filter(|s| *s >= self.done);
        let percent = match size.filter(|s| *s > 0) {
            Some(size) => (u128::from(self.done.min(size)) * 100 / u128::from(size)) as u64,
            None => overall.min(100),
        };
        let bar = |percent: u64| {
            std::iter::repeat_n(if self.upload { '>' } else { '<' }, (percent / 10) as usize)
                .collect::<String>()
        };
        match &self.state {
            RowState::Waiting => (String::new(), String::new()),
            RowState::Running if size.is_none() => {
                (self.progress_text_localized(language), String::new())
            }
            RowState::Running => (bar(percent), format!("{percent}%")),
            RowState::Done => (bar(100), "100%".into()),
            RowState::Cancelled | RowState::Failed(_) => {
                (self.progress_text_localized(language), String::new())
            }
        }
    }
    /// Progress column text: % if the size is known, otherwise bytes received.
    #[cfg(test)]
    pub(super) fn progress_text(&self, ko: bool) -> String {
        let language = compat::Language::load(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages"),
            if ko { "ko" } else { "en" },
        );
        self.progress_text_localized(&language)
    }

    fn progress_text_localized(&self, language: &compat::Language) -> String {
        match &self.state {
            RowState::Waiting => String::new(),
            RowState::Running => match self.size.filter(|s| *s > 0 && *s >= self.done) {
                Some(size) => format!(
                    "{}%",
                    u128::from(self.done.min(size)) * 100 / u128::from(size)
                ),
                None => super::remote_window::net_template(
                    language.text("NDR.NET_FTP_BYTES", "{count} bytes"),
                    &[("count", &self.done.to_string())],
                ),
            },
            RowState::Done => "100%".into(),
            RowState::Cancelled => language.text("NDR.NET_FTP_CANCELLED", "Cancelled"),
            RowState::Failed(error) => super::remote_window::remote_error_text(language, error),
        }
    }
}

fn upload_file_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}
fn prepare_upload_sizes(
    items: &[PathBuf],
    cancel: &AtomicBool,
    mut publish: impl FnMut(usize, Option<u64>),
) -> usize {
    if items.len() > 128 {
        return 0;
    }
    let deadline = Instant::now() + Duration::from_millis(100);
    let mut prepared = 0;
    for (i, path) in items.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
            break;
        }
        publish(i, upload_file_size(path));
        prepared += 1;
    }
    prepared
}
#[test]
fn batch7441_upload_size_preflight_is_bounded_and_cancelable() {
    let cancelled = AtomicBool::new(true);
    let items = vec![PathBuf::from("unused"); 129];
    assert_eq!(
        prepare_upload_sizes(&items, &AtomicBool::new(false), |_, _| panic!(
            "large queue must not probe"
        )),
        0
    );
    assert_eq!(
        prepare_upload_sizes(&items[..1], &cancelled, |_, _| panic!(
            "cancelled queue must not probe"
        )),
        0
    );
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let expected = std::fs::metadata(&path).unwrap().len();
    let mut sizes = Vec::new();
    assert_eq!(
        prepare_upload_sizes(&[path], &AtomicBool::new(false), |i, size| sizes
            .push((i, size))),
        1
    );
    assert_eq!(sizes, vec![(0, Some(expected))]);
}
fn set_row(rows: &Mutex<Vec<FtpResultRow>>, index: usize, update: impl FnOnce(&mut FtpResultRow)) {
    if let Ok(mut rows) = rows.lock() {
        if let Some(row) = rows.get_mut(index) {
            update(row);
        }
    }
}

/// Original queue preparation FUN_00466e66: before the first transfer every folder item is expanded (FUN_00466168 remote, FUN_00465e6c local)
/// and each file size is added to the queue total (+0x20/+0x24, reported as event 4). NDR keeps one row per chosen item, so a folder row
/// gets the sum of the file sizes below it. Symbolic links and reparse points are not followed, like the transfer itself.
#[cfg(test)]
pub(super) fn remote_tree_size(
    list: &mut dyn FnMut(&str) -> Result<Vec<RemoteEntry>, String>,
    folder: &str,
    cancel: &AtomicBool,
) -> Option<u64> {
    let (mut total, mut pending) = (0u64, vec![folder.to_owned()]);
    while let Some(directory) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        for entry in list(&directory).ok()? {
            if entry.is_symlink || entry.name == "." || entry.name == ".." {
                continue;
            }
            if entry.is_dir {
                pending.push(join_remote(&directory, &entry.name));
            } else {
                total = total.saturating_add(entry.size);
            }
        }
    }
    Some(total)
}

/// Local side of `remote_tree_size` (upload of a folder). Original FUN_00465e6c walks FindFirstFileW("*") and adds files with nFileSizeLow only.
/// Fixed: files of 4 GB or more counted wrong in the original; the full 64-bit size is used here.
#[cfg(test)]
pub(super) fn local_tree_size(folder: &Path, cancel: &AtomicBool) -> Option<u64> {
    use std::os::windows::fs::MetadataExt;
    let (mut total, mut pending) = (0u64, vec![folder.to_path_buf()]);
    while let Some(directory) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        for entry in std::fs::read_dir(&directory).ok()?.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.file_attributes() & 0x400 != 0 {
                continue;
            }
            if meta.is_dir() {
                pending.push(entry.path());
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Some(total)
}

/// Commands usable even in a pane's FTP mode (list navigation/selection/view/FTP/help). The rest handle local files, so they are blocked.
pub(super) fn ftp_allows(id: &str) -> bool {
    const EXACT: &[&str] = &[
        "refresh",
        "goParent",
        "goRoot",
        "search",
        "open",
        "selectAll",
        "invertSelection",
        "select",
        "copyToOther",
        "moveToOther",
        "paste",
        "remote",
        "sites",
        "remoteCommand",
        "exit",
        "options",
        "language",
        "theme",
        "about",
        "help",
        "homepage",
        "checkUpdates",
        "update",
        "shortcuts",
        "filter",
        "newTab",
        "closeTab",
        "historyBack",
        "historyForward",
        "back",
        "forward",
        "favoritesMenu",
        "switchPane",
        // The FTP mode (2) branch of the original miNewFolderClick(0x432378)·miRenameClick(0x4351cc)·miDeleteClick(0x431c04 → FUN_0042c734).
        "newFolder",
        "rename",
        "deleteRecycle",
        "deletePermanent",
        "deleteToolbar",
        "shred",
        "attributes",
        "copyToFolder",
        "copyName",
        "copyFullPath",
        "copyPathOnly",
        "copyFolder",
        "properties",
        "contextCopyTo",
        "contextPaste",
        "contextRename",
        "contextDelete",
        "contextAttributes",
        "contextProperties",
        // Original miCommandLineClick(0x438598): in FTP mode, the input is sent as an FTP control command.
        "command",
        // Original miMapNetworkDriveClick(0x435144)·miUnmapNetworkDriveClick(0x4350bc): open regardless of mode (re-reading happens only when local).
        "mapDrive",
        "unmapDrive",
        "browseNetwork",
    ];
    EXACT.contains(&id)
        || [
            "ftp",
            "toggle",
            "view",
            "sort",
            "column:",
            "folderSort",
            "group",
            "favoriteOpen:",
            "workOpen:",
            "newTabFrom:",
            "closeTab:",
        ]
        .iter()
        .any(|prefix| id.starts_with(prefix))
}

fn to_entry(remote: &PaneRemote, item: &RemoteEntry) -> Entry {
    // Original FUN_0045bb0c: if the name starts with '.', add it with the hidden attribute (folder 0x12, file 0x02).
    let dot = item.name.starts_with('.');
    Entry {
        name: item.name.clone(),
        path: (remote.item_path(&item.name)).into(),
        is_dir: item.is_dir,
        size: if item.is_dir { 0 } else { item.size },
        modified: item
            .modified
            .filter(|s| *s >= 0)
            .and_then(|s| std::time::UNIX_EPOCH.checked_add(Duration::from_secs(s as u64))),
        hidden: dot,
        attributes: if item.is_dir { 0x10 } else { 0 } | if dot { 0x2 } else { 0 },
        drive: false,
    }
}

/// Read the remote listing (the FTP side of refresh). "." and ".." are dropped. Like the original FUN_0045bb0c, when hidden view is off, names starting with '.' are also dropped.
/// Fix: previously dot files were always shown regardless of Alt+Z.
fn intern_permission<'a>(values: &mut HashMap<&'a str, Arc<str>>, permission: &'a str) -> Arc<str> {
    if let Some(value) = values.get(permission) {
        return value.clone();
    }
    let value: Arc<str> = Arc::from(permission);
    if values.len() < 64 && permission.len() <= 64 {
        values.insert(permission, value.clone());
    }
    value
}
#[cfg(test)]
#[test]
fn batch2820_permission_pool_is_exact_and_bounded() {
    let raw: Vec<_> = (0..1000).map(|i| format!("permission-{i}")).collect();
    let mut pool = HashMap::new();
    let first = intern_permission(&mut pool, "-rw-r--r--");
    assert!(Arc::ptr_eq(
        &first,
        &intern_permission(&mut pool, "-rw-r--r--")
    ));
    for text in &raw {
        assert_eq!(intern_permission(&mut pool, text).as_ref(), text);
    }
    assert_eq!(pool.len(), 64);
    let long = "x".repeat(1000);
    assert_eq!(intern_permission(&mut pool, &long).as_ref(), long);
    assert_eq!(pool.len(), 64);
}
pub(super) fn list_remote(
    remote: &PaneRemote,
    show_hidden: bool,
    reuse: bool,
    cancel: &AtomicBool,
) -> Result<Vec<Entry>, String> {
    let cancelled = || cancel.load(Ordering::Relaxed);
    if cancelled() {
        return Err("Transfer cancelled".into());
    }
    let mut fs = remote
        .fs
        .lock()
        .map_err(|_| "FTP connection is unavailable".to_owned())?;
    // Superseded requests queued behind an upload or a slow LIST must not
    // perform another network round trip, or replace the new listing's
    // metadata. Keep this session lock through snapshot publication.
    if cancelled() {
        return Err("Transfer cancelled".into());
    }
    let items = fs.list_browse_cancel(&remote.path, reuse, cancel)?;
    if cancelled() {
        return Err("Transfer cancelled".into());
    }
    let mut entries = Vec::with_capacity(items.len());
    let mut modes = RemoteMetadata::new(&remote.path);
    let mut permissions = RemoteMetadata::new(&remote.path);
    let mut permission_values: HashMap<&str, Arc<str>> = HashMap::new();
    let mut directories = Vec::new();
    for item in items.iter() {
        if cancelled() {
            return Err("Transfer cancelled".into());
        }
        // Use the same raw snapshot and traversal for both pane and tree.
        // Tree membership includes hidden folders; presentation filters them.
        if let Some(name) = super::remote_tree::directory_name(item) {
            directories.push(name.to_owned());
        }
        if item.name == "." || item.name == ".." || (!show_hidden && item.name.starts_with('.')) {
            continue;
        }
        if let Some(mode) = item.mode {
            modes.insert(&item.name, mode);
        }
        entries.push(to_entry(remote, item));
        if let Some(permission) = &item.permission {
            let value = intern_permission(&mut permission_values, permission);
            permissions.insert(&item.name, value);
        }
    }
    if cancelled() {
        return Err("Transfer cancelled".into());
    }
    // Do not keep space for every server row in a hidden-heavy folder.
    // The common fully visible case and authoritative snapshot are intact.
    if entries.capacity() > 4096 && entries.len().saturating_mul(2) < entries.capacity() {
        entries.shrink_to_fit();
    }
    super::remote_tree::sort_directory_names(&mut directories);
    if cancelled() {
        return Err("Transfer cancelled".into());
    }
    if let Ok(mut tree) = remote.tree.lock() {
        tree.record_listing(&remote.path, directories, cancel);
    }
    if let Ok(mut current) = remote.modes.lock() {
        *current = Arc::new(modes);
    }
    if let Ok(mut current) = remote.permissions.lock() {
        *current = Arc::new(permissions);
    }
    Ok(entries)
}

impl App {
    fn ftp_title(&self) -> String {
        self.language_pack.text("RES.FTP", "FTP")
    }

    fn ftp_box(&mut self, key: &str, fallback: &str) {
        let title = self.ftp_title();
        let text = self.language_pack.text(&format!("RES.{key}"), fallback);
        self.message_box(&title, "", &text, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
    }

    /// Original FUN_00440734: site menu items (number, text).
    pub(super) fn ftp_site_items(&self) -> Vec<(usize, String)> {
        load_sites(&self.settings)
            .iter()
            .enumerate()
            .map(|(i, s)| (i, site_menu_caption(i, &s.name)))
            .collect()
    }

    /// Original FUN_0043e720: connect the current pane to the site at index in the site list.
    pub(super) fn ftp_connect_site(&mut self, index: usize) {
        let Some(site) = load_sites(&self.settings).get(index).cloned() else {
            return;
        };
        let password = native::unprotect_secret(&site.encrypted_password).unwrap_or_default();
        self.ftp_connect(self.active, site, password);
    }

    /// Original miFTPQuickConnectClick → FUN_0043e9f8(window, pane, address): TfFTPQuickConnect. The address is the first cbHost value (the command line's "ftp://…").
    pub(super) fn ftp_quick_connect(&mut self, host: String) {
        let lower = host.to_ascii_lowercase();
        let protocol = if lower.starts_with("sftp://") {
            "SFTP"
        } else if lower.starts_with("ftps://") {
            "FTPS"
        } else {
            "FTP"
        };
        let form = FtpQuickForm {
            protocol: protocol.into(),
            host,
            port: if protocol == "SFTP" {
                "22".into()
            } else {
                "21".into()
            },
            user: String::new(),
            password: String::new(),
            passive: true,
            add_to_sites: false,
            recent_hosts: self.settings.strings("RecentRemoteHosts"),
            pane: self.active,
        };
        let title = self
            .language_pack
            .text("formFTPQuickConnect.Form.Caption", "FTP Quick Connection");
        self.push_original_dialog(
            title,
            DialogKind::FtpQuickConnect(Box::new(form)),
            |app, result, _| {
                let DialogResult::FtpQuickConnect(Some(form)) = result else {
                    return;
                };
                let Some((protocol, host, port, initial)) = quick_endpoint(&form) else {
                    return app.ftp_invalid_endpoint();
                };
                let site = SiteProfile {
                    name: host.clone(),
                    protocol,
                    host: host.clone(),
                    port,
                    user: form.user.clone(),
                    encrypted_password: if form.add_to_sites {
                        native::protect_secret(&form.password).unwrap_or_default()
                    } else {
                        String::new()
                    },
                    remote_directory: initial,
                    passive: form.passive,
                    ..Default::default()
                };
                if form.add_to_sites {
                    app.save_quick_connect_site(site.clone());
                }
                let mut hosts = app.settings.strings("RecentRemoteHosts");
                hosts.retain(|h| !h.eq_ignore_ascii_case(&form.host));
                hosts.insert(0, form.host.clone());
                hosts.truncate(20);
                app.settings.set_strings("RecentRemoteHosts", hosts);
                app.save();
                app.ftp_connect(form.pane, site, form.password);
            },
        );
    }

    fn ftp_invalid_endpoint(&mut self) {
        let title = self
            .language_pack
            .text("NDR.NET_REMOTE_CONNECTION", "Remote connection");
        let detail = self.language_pack.text(
            "NDR.NET_ENTER_A_HOST_A_USER_NAME_AND_A",
            "Enter a host, a user name and a valid port.",
        );
        self.system_box(&title, &detail, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
    }

    /// Every connection request gets its own tab. Existing local folders
    /// and live sessions stay available, including while another login runs.
    pub(super) fn ftp_connect(&mut self, index: usize, site: SiteProfile, password: String) {
        let saved = load_sites(&self.settings).into_iter().find(|s| s == &site);
        self.ftp_start_connect(
            index,
            PaneConnectRequest {
                site,
                password,
                saved,
            },
            None,
        );
    }

    /// Navigation only revokes the request to auto-select a newly connected
    /// tab. It must not cancel a login that belongs to another tab.
    pub(super) fn defer_network_tab_activation(&mut self, index: usize) {
        self.close_crumb_menu(index);
        for slot in self.panes[index].remote_tabs.values_mut() {
            if let RemoteTabState::Connecting { activate } = &mut slot.state {
                *activate = false;
            }
        }
    }

    fn ftp_start_connect(&mut self, index: usize, request: PaneConnectRequest, retry: Option<u64>) {
        let site = &request.site;
        let protocol = site.protocol.to_ascii_uppercase();
        let host = prepare_host(site.host.trim());
        let port = u16::try_from(site.port).ok().filter(|&p| p != 0);
        if host.is_empty()
            || port.is_none()
            || !matches!(protocol.as_str(), "FTP" | "FTPS" | "SFTP")
            || (protocol == "SFTP" && site.user.trim().is_empty())
        {
            if let Some(serial) = retry {
                self.remove_pending_network_tab(index, serial);
            }
            return self.ftp_invalid_endpoint();
        }
        let port = port.unwrap();
        let private_key = PathBuf::from(&site.private_key_path);
        if protocol == "SFTP" && !site.private_key_path.is_empty() && !private_key.is_file() {
            if let Some(serial) = retry {
                self.remove_pending_network_tab(index, serial);
            }
            return self.ftp_failed(self.language_pack.text(
                "NDR.NET_THE_PRIVATE_KEY_FILE_WAS_NOT_FOUND",
                "The private key file was not found.",
            ));
        }
        let config = Config {
            name: site.name.clone(),
            protocol: protocol.clone(),
            host: host.clone(),
            port,
            user: site.user.clone(),
            password: request.password.clone(),
            private_key,
            key_passphrase: native::unprotect_secret(&site.encrypted_key_passphrase)
                .unwrap_or_default(),
            fingerprint: site.known_host_fingerprint.clone(),
            passive: site.passive,
            encoding_name: site.encoding_name.clone(),
        };
        let serial = if let Some(serial) = retry {
            if !self.panes[index]
                .remote_tabs
                .get(&remote_tab_key(serial))
                .is_some_and(RemoteTab::connecting)
            {
                return;
            }
            serial
        } else {
            self.cancel_local_navigation(index);
            self.defer_network_tab_activation(index);
            let pane = &mut self.panes[index];
            pane.ftp_connect_serial = pane.ftp_connect_serial.wrapping_add(1);
            let serial = pane.ftp_connect_serial;
            let key = remote_tab_key(serial);
            let authority = if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]")
            } else {
                host.clone()
            };
            let endpoint = format!("{}://{}:{}", protocol.to_ascii_lowercase(), authority, port);
            let caption = if site.name.trim().is_empty() {
                host.clone()
            } else {
                site.name.clone()
            };
            pane.remote_tabs.insert(
                key.clone(),
                RemoteTab {
                    caption: format!("{protocol} \u{00b7} {caption}"),
                    endpoint,
                    local_path: pane.path.clone(),
                    state: RemoteTabState::Connecting { activate: true },
                },
            );
            pane.tab_history.resize(pane.tabs.len(), Default::default());
            pane.tabs.push(key);
            pane.tab_history.push(Default::default());
            serial
        };
        let connect = self.remote_hooks.pane_connect;
        let initial = site.remote_directory.clone();
        let tx = self.async_tx.clone();
        let log = (protocol != "SFTP").then(Arc::default);
        self.status = super::remote_window::net_template(
            self.language_pack
                .text("NDR.NET_FTP_CONNECTING", "Connecting to {host}\u{2026}"),
            &[("host", &host)],
        );
        let worker = thread::Builder::new()
            .name("ndr-network-login".into())
            .spawn(move || {
                let result = ndr::remote::with_protocol_log(log.as_ref(), || connect(&config))
                    .and_then(|fs| {
                        let mut fs: Box<dyn PaneFs> = match &log {
                            Some(log) => Box::new(LoggedFs {
                                inner: fs,
                                log: log.clone(),
                            }),
                            None => fs,
                        };
                        let opened = (|| {
                            let home = fs.pwd()?;
                            if initial.trim().is_empty() {
                                Ok(home)
                            } else {
                                fs.change_directory(&home, initial.trim()).map(|p| p.0)
                            }
                        })();
                        let path = match opened {
                            Ok(path) => path,
                            Err(error) => {
                                fs.close();
                                return Err(error);
                            }
                        };
                        Ok(PaneRemote {
                            fs: Arc::new(Mutex::new(Box::new(CachedPaneFs::new(fs)))),
                            host,
                            protocol,
                            port,
                            path,
                            tree: Arc::default(),
                            busy: Arc::new(AtomicBool::new(false)),
                            modes: Arc::default(),
                            permissions: Arc::default(),
                            log,
                        })
                    });
                if let Err(error) = tx.send(AsyncResult::FtpConnectFinished {
                    pane: index,
                    serial,
                    request: Box::new(request),
                    result,
                }) {
                    if let AsyncResult::FtpConnectFinished {
                        result: Ok(remote), ..
                    } = error.0
                    {
                        close_later(remote);
                    }
                }
            });
        if let Err(error) = worker {
            self.remove_pending_network_tab(index, serial);
            self.ftp_failed(error.to_string());
        }
    }

    fn remove_pending_network_tab(&mut self, index: usize, serial: u64) {
        let key = remote_tab_key(serial);
        if self.panes[index]
            .remote_tabs
            .get(&key)
            .is_some_and(RemoteTab::connecting)
        {
            if let Some(tab) = self.panes[index].tabs.iter().position(|p| p == &key) {
                self.remove_inactive_network_tab(index, tab);
            }
        }
    }

    pub(super) fn ftp_connect_finished(
        &mut self,
        index: usize,
        serial: u64,
        mut request: PaneConnectRequest,
        result: Result<PaneRemote, String>,
    ) {
        let key = remote_tab_key(serial);
        let Some(slot) = self.panes[index].remote_tabs.get(&key) else {
            if let Ok(remote) = result {
                close_later(remote);
            }
            return;
        };
        let RemoteTabState::Connecting { activate } = slot.state else {
            if let Ok(remote) = result {
                close_later(remote);
            }
            return;
        };
        match result {
            Ok(remote) => {
                if let Some(before) = request.saved.take() {
                    if before.known_host_fingerprint != request.site.known_host_fingerprint {
                        let mut sites = load_sites(&self.settings);
                        if let Some(site) = sites.iter_mut().find(|s| **s == before) {
                            site.known_host_fingerprint =
                                request.site.known_host_fingerprint.clone();
                            store_sites(&mut self.settings, &sites);
                            self.save();
                        }
                    }
                }
                let slot = self.panes[index].remote_tabs.get_mut(&key).unwrap();
                slot.endpoint = remote.address();
                slot.state = RemoteTabState::Parked {
                    remote,
                    log_height: FTP_LOG_HEIGHT,
                    focus: None,
                };
                // Do not replace a busy transfer, an open encrypted volume,
                // or a pane the user left while the login was running.
                if activate
                    && self.active == index
                    && self.panes[index].vault.is_none()
                    && !self.panes[index]
                        .remote
                        .as_ref()
                        .is_some_and(|r| r.busy.load(Ordering::Acquire))
                {
                    if let Some(tab) = self.panes[index].tabs.iter().position(|p| p == &key) {
                        self.select_tab(index, tab);
                    }
                }
                self.egui_ctx.request_repaint();
            }
            Err(error) => {
                let challenge = serde_json::from_str::<serde_json::Value>(&error)
                    .ok()
                    .filter(|v| {
                        matches!(
                            v.get("kind").and_then(|v| v.as_str()),
                            Some("unknown_host_key" | "host_key_mismatch")
                        )
                    });
                if request.site.protocol.eq_ignore_ascii_case("SFTP") {
                    if let Some(challenge) = challenge {
                        let changed = challenge["kind"] == "host_key_mismatch";
                        let candidate = challenge["candidate"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        if candidate.starts_with("SHA256:") {
                            let title = self.language_pack.text(
                                if changed {
                                    "NDRSFTPHostKey.ChangedTitle"
                                } else {
                                    "NDRSFTPHostKey.FirstUseTitle"
                                },
                                if changed {
                                    "SFTP server key changed"
                                } else {
                                    "SFTP server verification"
                                },
                            );
                            let host_label =
                                self.language_pack.text("NDRSFTPHostKey.HostLabel", "Host");
                            let fingerprint_label = self
                                .language_pack
                                .text("NDRSFTPHostKey.FingerprintLabel", "SHA-256");
                            let question = self.language_pack.text(
                                "NDRSFTPHostKey.TrustQuestion",
                                "Trust this key and continue?",
                            );
                            let prompt = format!(
                                "{host_label}: {}:{}\r\n{fingerprint_label}: {candidate}\r\n\r\n{question}",
                                request.site.host, request.site.port
                            );
                            self.system_box(
                                &title,
                                &prompt,
                                ndr::msgbox::MB_YESNO | MB_ICONEXCLAMATION,
                                move |app, answer, _| {
                                    if !app.panes[index]
                                        .remote_tabs
                                        .get(&remote_tab_key(serial))
                                        .is_some_and(RemoteTab::connecting)
                                    {
                                        return;
                                    }
                                    if answer == ndr::msgbox::IDYES {
                                        request.site.known_host_fingerprint = candidate;
                                        app.ftp_start_connect(index, request, Some(serial));
                                    } else {
                                        app.remove_pending_network_tab(index, serial);
                                        app.status.clear();
                                    }
                                },
                            );
                            return;
                        }
                    }
                }
                self.remove_pending_network_tab(index, serial);
                self.ftp_failed(error);
            }
        }
    }

    /// Synthetic connection used by the built-in screenshot fixture.
    pub(super) fn ftp_connected(&mut self, index: usize, remote: PaneRemote) {
        let pane = &mut self.panes[index];
        pane.ftp_connect_serial = pane.ftp_connect_serial.wrapping_add(1);
        let key = remote_tab_key(pane.ftp_connect_serial);
        pane.remote_tabs.insert(
            key.clone(),
            RemoteTab {
                caption: format!("{} \u{00b7} {}", remote.protocol, remote.host),
                endpoint: remote.address(),
                local_path: pane.path.clone(),
                state: RemoteTabState::Parked {
                    remote,
                    log_height: FTP_LOG_HEIGHT,
                    focus: None,
                },
            },
        );
        pane.tab_history.resize(pane.tabs.len(), Default::default());
        pane.tabs.push(key);
        pane.tab_history.push(Default::default());
        self.select_tab(index, self.panes[index].tabs.len() - 1);
    }

    pub(super) fn ftp_failed(&mut self, error: String) {
        self.status.clear();
        let title = self.ftp_title();
        self.system_box(
            &title,
            &super::remote_window::remote_error_text(&self.language_pack, &error),
            MB_OK | MB_ICONEXCLAMATION,
            |_, _, _| {},
        );
    }

    /// Original miFTPDisconnectClick(0x43e8d4): FTP_CANNOTDISCONNECT if transferring, otherwise disconnect and go to a local folder.
    pub(super) fn ftp_disconnect(&mut self) {
        let i = self.active;
        if self.panes[i].active_network_tab() {
            let tab = self.panes[i].tab;
            let ctx = self.egui_ctx.clone();
            return self.tab_command(i, &format!("closeTab:{tab}"), &ctx);
        }
        let Some(remote) = self.panes[i].remote.clone() else {
            self.status.clear();
            return;
        };
        if remote.busy.load(Ordering::Relaxed) {
            return self.ftp_box(
                "FTP_CANNOTDISCONNECT",
                "Cannot be disconnected while any operation is working.",
            );
        }
        self.panes[i].remote = None;
        self.panes[i].ftp_log_snapshot = None;
        close_later(remote);
        let pane = &mut self.panes[i];
        pane.address = pane.path.to_string_lossy().into_owned();
        self.refresh(i);
    }

    /// Open a folder in an FTP pane (a folder row in the list: change the remote path and re-read).
    /// Original TNXFileListAdapter FUN_0045b198 (hourglass cursor): if the server's PWD differs from the adapter's folder (+0x1c) it first CWDs
    /// back there, then sends CWD name (CDUP for ".."), and the new folder is the server's PWD (SFTP: SetCurrentDir / GetCurrentDir).
    /// NDR lists absolute paths and never depends on the server's current folder, so the re-sync step is not needed; the folder shown
    /// is the joined path rather than the server's resolved one. Connect FUN_0045cd40 also starts a TTimer whose OnTimer (0x45e6b0) is
    /// an empty function, so there is no keep-alive to port.
    pub(super) fn ftp_open_dir(&mut self, index: usize, name: &str) {
        self.defer_network_tab_activation(index);
        let Some(remote) = self.panes[index].remote.as_mut() else {
            return;
        };
        remote.path = join_remote(&remote.path, name);
        let address = remote.address();
        self.panes[index].address = address;
        self.refresh_remote_navigation(index);
    }

    /// The parent folder of an FTP pane (unchanged at the root).
    pub(super) fn ftp_parent(&mut self, index: usize) {
        self.defer_network_tab_activation(index);
        let Some(remote) = self.panes[index].remote.as_mut() else {
            return;
        };
        let parent = parent_path(&remote.path);
        if parent == remote.path.trim_end_matches('/') || remote.path == "/" {
            return;
        }
        let child = remote
            .path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("")
            .to_owned();
        remote.path = parent;
        let address = remote.address();
        self.panes[index].address = address;
        // Original FUN_00486694 (moving up): put the cursor on the folder we left.
        self.pending_focus[index] = (!child.is_empty()).then_some(child);
        self.refresh_remote_navigation(index);
    }

    /// The root of an FTP pane.
    pub(super) fn ftp_root(&mut self, index: usize) {
        self.defer_network_tab_activation(index);
        let Some(remote) = self.panes[index].remote.as_mut() else {
            return;
        };
        if remote.path == "/" {
            return;
        }
        remote.path = "/".into();
        let address = remote.address();
        self.panes[index].address = address;
        self.refresh_remote_navigation(index);
    }

    /// Copy text only, never expose a virtual FTP row as a Windows file.
    pub(super) fn ftp_copy_paths(&mut self, index: usize, part: ndr::parity::PathPart) {
        let Some(remote) = self.panes[index].remote.as_ref() else {
            return;
        };
        let entries = self.target_entries(index);
        let values: Vec<String> = entries
            .iter()
            .filter_map(|entry| {
                let path = remote.remote_of(&entry.path.as_path())?;
                Some(match &part {
                    ndr::parity::PathPart::Name => entry.name.clone(),
                    ndr::parity::PathPart::Folder => remote.url(&parent_path(&path)),
                    ndr::parity::PathPart::Full => remote.url(&path),
                })
            })
            .collect();
        if !values.is_empty() {
            let _ = (self.clipboard_writer)(&values.join("\r\n"));
        }
    }

    /// Show the server's listing metadata without issuing local filesystem
    /// requests or claiming a folder size/permission the server did not send.
    pub(super) fn ftp_properties(&mut self, index: usize) {
        let Some(remote) = self.panes[index].remote.as_ref() else {
            return;
        };
        let entries = self.target_entries(index);
        let Some(entry) = entries.first() else { return };
        let path = remote.remote_of(&entry.path.as_path()).unwrap_or_default();
        let label = |key: &str, fallback: &str| self.language_pack.text(key, fallback);
        let title = label("formMain.Menu.mipProperties", "Properties").replace('&', "");
        let mut lines = vec![
            entry.name.clone(),
            format!(
                "{}: {}",
                label("NDR.NET_REMOTE_PATH", "Remote path"),
                remote.url(&path)
            ),
        ];
        if entry.is_dir {
            lines.push(label("RES.FOLDER", "Folder"));
        } else {
            lines.push(format!(
                "{}: {}",
                label("RES.FIELD_SIZE", "Size"),
                super::format_size(entry.size)
            ));
        }
        if let Some(time) = entry.modified {
            lines.push(format!(
                "{}: {}",
                label("RES.FIELD_DATEMODIFIED", "Modified"),
                chrono::DateTime::<chrono::Local>::from(time).format("%Y-%m-%d %H:%M:%S")
            ));
        }
        if let Some(mode) = remote
            .modes
            .try_lock()
            .ok()
            .and_then(|m| m.get_path(&path).copied())
        {
            lines.push(format!(
                "{}: {:04o}",
                label("NDR.NET_REMOTE_PERMISSIONS", "Remote permissions"),
                mode
            ));
        } else if let Some(value) = remote
            .permissions
            .try_lock()
            .ok()
            .and_then(|m| m.get_path(&path).cloned())
        {
            lines.push(format!(
                "{}: {value}",
                label("NDR.NET_REMOTE_PERMISSIONS", "Remote permissions")
            ));
        }
        self.system_box(&title, &lines.join("\r\n"), MB_OK, |_, _, _| {});
    }

    pub(super) fn ftp_choose_upload_files(&mut self, index: usize) {
        let Some(remote) = self.panes[index].remote.as_ref() else {
            return;
        };
        if remote.busy.load(Ordering::Relaxed) {
            return self.ftp_box("FTPENGINE_BUSY", "Other files are still being transferred.");
        }
        let title = self
            .language_pack
            .text("NDR.NET_SELECT_FILES_TO_UPLOAD", "Select files to upload");
        let other = &self.panes[1 - index];
        let initial = (other.remote.is_none() && other.archive.is_none() && other.vault.is_none())
            .then_some(other.path.as_path());
        let paths = (self.remote_hooks.open_files)(&title, initial);
        if !paths.is_empty() {
            self.ftp_upload_paths(index, paths, None);
        }
    }

    pub(super) fn ftp_choose_upload_folder(&mut self, index: usize) {
        let Some(remote) = self.panes[index].remote.clone() else {
            return;
        };
        if remote.busy.load(Ordering::Relaxed) {
            return self.ftp_box("FTPENGINE_BUSY", "Other files are still being transferred.");
        }
        let initial = self.panes[1 - index].path.clone();
        let title = self.language_pack.text(
            "NDR.NET_SELECT_A_FOLDER_TO_UPLOAD",
            "Select a folder to upload",
        );
        self.folder_tree_dialog(&initial, Some(title), move |app, folder, _| {
            if let Some(folder) = folder {
                if !folder.is_dir() || folder.parent().is_none() {
                    let detail = app.language_pack.text(
                        "NDR.NET_SELECT_A_FOLDER_INSIDE_THE_DRIVE_INSTEAD_OF",
                        "Select a folder inside the drive instead of the drive root.",
                    );
                    app.warn_operation(&detail);
                    return;
                }
                if app.panes[index].remote.as_ref().is_some_and(|current| {
                    Arc::ptr_eq(&current.fs, &remote.fs) && current.path == remote.path
                }) {
                    app.ftp_upload_paths(index, vec![folder], None);
                }
            }
        });
    }

    /// Original miFTPGetClick(0x4412f8): if the current pane is FTP, choose an FTP_GET destination and then download.
    pub(super) fn ftp_download_command(&mut self) {
        let i = self.active;
        if self.panes[i].remote.is_none() {
            return;
        }
        let other = &self.panes[1 - i];
        let initial = if other.remote.is_none() && other.archive.is_none() && other.vault.is_none()
        {
            other.path.clone()
        } else {
            PathBuf::new()
        };
        self.select_destination(
            super::destination_dialog::DestinationPurpose::FtpGet,
            initial,
            None,
            move |app, destination| {
                app.ftp_download(i, destination);
            },
        );
    }

    /// Original FUN_0043f800: download the selected items of the FTP pane (index) to a local folder (FTPENGINE_BUSY; a same-name confirmation dialog if it already exists).
    pub(super) fn ftp_download(&mut self, index: usize, destination: PathBuf) {
        let Some(remote) = self.panes[index].remote.clone() else {
            return;
        };
        if remote.busy.load(Ordering::Relaxed) {
            return self.ftp_box("FTPENGINE_BUSY", "Other files are still being transferred.");
        }
        let items: Vec<(String, String, u64, bool)> = self
            .target_entries(index)
            .into_iter()
            .filter_map(|e| {
                let source = remote.remote_of(&e.path.as_path())?;
                let name = source.trim_end_matches('/').rsplit('/').next()?.to_owned();
                Some((source, name, if e.is_dir { 0 } else { e.size }, e.is_dir))
            })
            .collect();
        if items.is_empty() {
            return;
        }
        if !self.ftp_transfer_slot_available() {
            return;
        }
        let rows = self.ftp_results.clone();
        self.ftp_result_snapshot = None;
        if let Ok(mut list) = rows.lock() {
            list.clear();
            list.extend(
                items
                    .iter()
                    .map(|(source, name, size, is_dir)| FtpResultRow {
                        upload: false,
                        local: destination.join(name).to_string_lossy().into_owned(),
                        remote: source.clone(),
                        size: (!*is_dir).then_some(*size),
                        done: 0,
                        state: RowState::Waiting,
                        started: None,
                    }),
            );
        }
        // End of original FUN_0043f800: show the bottom pane (pBottom).
        self.show_results = true;
        self.ftp_started = Some(std::time::Instant::now());
        self.ftp_progress_shown = 0.0;
        self.ftp_pause.store(false, Ordering::Relaxed);
        let pause = self.ftp_pause.clone();
        let title = self.language_pack.text("RES.FTPGET", "FTP Download");
        let busy = remote.busy.clone();
        busy.store(true, Ordering::Relaxed);
        if let Ok(mut tree) = remote.tree.lock() {
            tree.cancel_pending();
        }
        let started = self.start_task(title, move |events, cancel| {
            let outcome = (|| {
                let mut fs = remote
                    .fs
                    .lock()
                    .map_err(|_| "FTP connection is unavailable".to_owned())?;
                let mut last_event = None::<std::time::Instant>;
                // The transport already recursively lists each directory
                // while downloading. Do not repeat that entire traversal
                // before the first file can start.
                for (row, (source, name, _, _)) in items.iter().enumerate() {
                    super::commands::wait_while_paused(&pause, &cancel);
                    if cancel.load(Ordering::Relaxed) {
                        set_row(&rows, row, |r| r.state = RowState::Cancelled);
                        continue;
                    }
                    set_row(&rows, row, |r| {
                        r.state = RowState::Running;
                        r.started = Some(std::time::Instant::now());
                    });
                    let local = destination.join(name);
                    let mut resolve = |src: &str, dst: &str, info: &ndr::remote::ConflictInfo| {
                        ask_remote_conflict(&events, &cancel, src, dst, info)
                    };
                    let mut progress = |p: TransferProgress| {
                        set_row(&rows, row, |r| r.done = p.bytes);
                        let now = std::time::Instant::now();
                        if last_event.is_none_or(|last| {
                            now.duration_since(last) >= Duration::from_millis(80)
                        }) {
                            let _ = events.send(Event::Progress {
                                path: PathBuf::from(p.path),
                                bytes: p.bytes,
                                files: p.files,
                            });
                            last_event = Some(now);
                        }
                        super::commands::wait_while_paused(&pause, &cancel);
                    };
                    match fs.download(source, &local, &cancel, &mut resolve, &mut progress) {
                        Ok(()) => set_row(&rows, row, |r| {
                            if r.size.is_none() {
                                r.size = Some(r.done);
                            }
                            r.state = RowState::Done;
                        }),
                        Err(error) => {
                            let state = if cancel.load(Ordering::Relaxed) {
                                RowState::Cancelled
                            } else {
                                RowState::Failed(error.clone())
                            };
                            set_row(&rows, row, |r| r.state = state);
                            return Err(error);
                        }
                    }
                }
                Ok(())
            })();
            remote.busy.store(false, Ordering::Relaxed);
            outcome
        });
        if !started {
            busy.store(false, Ordering::Relaxed);
        }
        self.ftp_progress_in_results_only(started);
    }

    /// The original FTP transfer (the FTP engine thread) shows progress only in the bottom results pane (pBottom), with no progress window, so the main window stays usable.
    /// Hide the NDR file-operation progress window (job.progress). Conflict and error boxes still appear.
    pub(super) fn ftp_progress_in_results_only(&mut self, started: bool) {
        if let Some(job) = self.job.as_mut().filter(|_| started) {
            job.progress = None;
        }
    }

    /// Original miFTPPutClick(0x441168): upload only when one pane is FTP and the other is local (otherwise FTP_PUTCRITERIA).
    pub(super) fn ftp_upload_command(&mut self) {
        let (left, right) = (
            self.panes[0].remote.is_some(),
            self.panes[1].remote.is_some(),
        );
        let local = |app: &App, i: usize| {
            app.panes[i].remote.is_none()
                && app.panes[i].archive.is_none()
                && app.panes[i].vault.is_none()
        };
        match (left, right) {
            (true, false) if local(self, 1) => self.ftp_upload(1, 0),
            (false, true) if local(self, 0) => self.ftp_upload(0, 1),
            _ => self.ftp_box(
                "FTP_PUTCRITERIA",
                "One pane should be in My Computer mode and the other should be in FTP mode.",
            ),
        }
    }

    /// Original FUN_0043feb0: upload the selected items of the local pane (source) to the current folder of the FTP pane (target).
    pub(super) fn ftp_upload(&mut self, source: usize, target: usize) {
        let items = self.panes[source].targets();
        self.ftp_upload_paths(target, items, None);
    }

    /// Ctrl+V on a remote pane uploads the actual clipboard paths, not the
    /// selected items in the opposite pane. Archive clips use staged files.
    pub(super) fn ftp_upload_paths(
        &mut self,
        target: usize,
        items: Vec<PathBuf>,
        paste: Option<PasteUpload>,
    ) {
        let Some(remote) = self.panes[target].remote.clone() else {
            return;
        };
        if remote.busy.load(Ordering::Relaxed) {
            return self.ftp_box("FTPENGINE_BUSY", "Other files are still being transferred.");
        }
        if items.is_empty() {
            return;
        }
        if !self.ftp_transfer_slot_available() {
            return;
        }
        let rows = self.ftp_results.clone();
        self.ftp_result_snapshot = None;
        if let Ok(mut list) = rows.lock() {
            list.clear();
            // No provider metadata calls while creating the queue on the UI.
            list.extend(items.iter().map(|local| {
                let name = local
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                FtpResultRow {
                    upload: true,
                    local: local.to_string_lossy().into_owned(),
                    remote: join_remote(&remote.path, &name),
                    size: None,
                    done: 0,
                    state: RowState::Waiting,
                    started: None,
                }
            }));
        }
        self.show_results = true;
        self.ftp_started = Some(std::time::Instant::now());
        self.ftp_progress_shown = 0.0;
        self.ftp_pause.store(false, Ordering::Relaxed);
        let pause = self.ftp_pause.clone();
        let completion = self.async_tx.clone();
        let title = self.language_pack.text("NDR.NET_FTP_UPLOAD", "FTP Upload");
        let busy = remote.busy.clone();
        busy.store(true, Ordering::Relaxed);
        if let Ok(mut tree) = remote.tree.lock() {
            tree.cancel_pending();
        }
        let started = self.start_task(title, move |events, cancel| {
            let outcome = (|| {
                // A CF_HDROP stage is visible to other applications and
                // may have been edited since Ctrl+X. For a destructive
                // archive paste, decode the verified original into a
                // new private stage instead of trusting those paths.
                struct CutStage(PathBuf);
                impl Drop for CutStage {
                    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
                }
                let mut cut_stage = None;
                let mut verified_items = None;
                if let Some(clip) = paste.as_ref().filter(|p| p.moving).and_then(|p| p.archive.as_ref()) {
                    let archive = ndr::archive::first_volume_path(&clip.location.file);
                    let revision = clip.revision.as_ref().ok_or("Archive cut source could not be verified; cut the entries again.")?;
                    ndr::archive::verify_archive_edit_revision(&archive, revision)?;
                    let stage = CutStage(super::archive_edit::create_archive_stage("remote-cut")?);
                    let password = (!clip.location.password.is_empty()).then_some(clip.location.password.as_str());
                    ndr::archive::extract_entries(
                        &archive, &stage.0, &clip.keys, password, &cancel,
                        &mut |_, _| ConflictChoice::Cancel,
                        &mut |path, _| super::commands::ask_password(&events, &cancel, path),
                        &mut |_, _, _| {},
                    )?;
                    ndr::archive::verify_archive_edit_revision(&archive, revision)?;
                    let paths = clip.keys.iter().map(|key| stage.0.join(key.rsplit('/').next().unwrap_or(key))).collect::<Vec<_>>();
                    if paths.iter().any(|path| !path.exists()) {
                        return Err("Archive cut entry was not extracted".into());
                    }
                    verified_items = Some(paths);
                    cut_stage = Some(stage);
                }
                let items = verified_items.as_ref().unwrap_or(&items);
                let _cut_stage = cut_stage;
                let mut fs = remote.fs.lock().map_err(|_| "FTP connection is unavailable".to_owned())?;
                let mut last_event = None::<std::time::Instant>;
                let mut skipped_any = false;
                let moving_paste = paste.as_ref().is_some_and(|p| p.moving);
                let mut proofs = ndr::remote::UploadedSources::default();
                // A small flat preflight on the worker gives normal queues
                // useful totals; large/slow queues start without a full scan.
                let prepared=prepare_upload_sizes(&items,&cancel,|row,size|set_row(&rows,row,|r|r.size=size));
                for (row, local) in items.iter().enumerate() {
                    super::commands::wait_while_paused(&pause, &cancel);
                    if cancel.load(Ordering::Relaxed) {
                        set_row(&rows, row, |r| r.state = RowState::Cancelled);
                        continue;
                    }
                    let size=(row>=prepared).then(||upload_file_size(local));
                    set_row(&rows, row, |r| {
                        if let Some(size)=size{r.size=size;}
                        r.state = RowState::Running;
                        r.started = Some(std::time::Instant::now());
                    });
                    let name = local.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or("Upload source has no name")?;
                    let destination = join_remote(&remote.path, &name);
                    let mut resolve = |src: &str, dst: &str, info: &ndr::remote::ConflictInfo| {
                        let choice = ask_remote_conflict(&events, &cancel, src, dst, info);
                        // OverwriteNewer can skip an item based on timestamps;
                        // conservatively preserve the source of an entire cut.
                        if matches!(choice, ConflictChoice::Skip | ConflictChoice::OverwriteNewer | ConflictChoice::Cancel) {
                            skipped_any = true;
                        }
                        choice
                    };
                    let mut progress = |p: TransferProgress| {
                        set_row(&rows, row, |r| r.done = p.bytes);
                        let now = std::time::Instant::now();
                        if last_event.is_none_or(|last| now.duration_since(last) >= Duration::from_millis(80)) {
                            let _ = events.send(Event::Progress { path: PathBuf::from(p.path), bytes: p.bytes, files: p.files });
                            last_event = Some(now);
                        }
                        super::commands::wait_while_paused(&pause, &cancel);
                    };
                    let transferred = if moving_paste {
                        fs.upload_for_move(local, &destination, &cancel, &mut resolve, &mut progress, &mut proofs)
                    } else {
                        fs.upload(local, &destination, &cancel, &mut resolve, &mut progress)
                    };
                    match transferred {
                        Ok(()) => set_row(&rows, row, |r| { if r.size.is_none() { r.size = Some(r.done); } r.state = RowState::Done; }),
                        Err(error) => {
                            let state = if cancel.load(Ordering::Relaxed) { RowState::Cancelled } else { RowState::Failed(error.clone()) };
                            set_row(&rows, row, |r| r.state = state);
                            return Err(error);
                        }
                    }
                }
                if let Some(paste) = paste.filter(|p| p.moving) {
                    if skipped_any || cancel.load(Ordering::Relaxed) {
                        return Err("Some remote items were skipped or canceled. Original cut items were preserved.".into());
                    }
                    // For an archive cut, these are the private extracted
                    // roots, never the original archive or CF_HDROP stage.
                    // Their proof must also succeed before deleting members.
                    proofs.remove_after_upload(&cancel)
                        .map_err(|error| format!("Remote upload committed; source removal incomplete: {error}"))?;
                    if let Some(clip) = paste.archive {
                        let archive = ndr::archive::first_volume_path(&clip.location.file);
                        let password = (!clip.location.password.is_empty()).then_some(clip.location.password.as_str());
                        ndr::archive::delete_entries_at_revision(&archive, &clip.keys, password, &cancel,
                            clip.revision.as_ref().ok_or("Missing archive cut source revision")?, false)?;
                        let _ = completion.send(AsyncResult::ArchiveClipboardMoveDone { archive, sequence: clip.sequence, remaining: vec![], revision: None });
                    } else {
                        let _ = completion.send(AsyncResult::FtpPasteMovedLocal { sequence: paste.sequence });
                    }
                }
                Ok(())
            })();
            remote.busy.store(false, Ordering::Relaxed);
            outcome
        });
        if !started {
            busy.store(false, Ordering::Relaxed);
        }
        self.ftp_progress_in_results_only(started);
    }

    /// Original miViewFindResultClick(0x434b20): show/hide the bottom pane (pBottom) and the splitter bar.
    pub(super) fn toggle_results(&mut self) {
        self.show_results = !self.show_results;
    }

    /// Whether an FTP transfer is in progress (original [+0xd6c]+0x14).
    // A refused second job must not erase the active transfer queue.
    fn ftp_transfer_slot_available(&mut self) -> bool {
        if self.exclusive_io_busy() || self.native_jobs_busy() {
            self.status = self.catalog(
                "NDR.UI_OPERATION_RUNNING",
                "이미 다른 작업을 진행 중입니다.",
                "An operation is already running",
            );
            false
        } else {
            true
        }
    }

    fn ftp_transferring(&self) -> bool {
        self.panes.iter().any(|p| {
            p.remote
                .as_ref()
                .is_some_and(|r| r.busy.load(Ordering::Relaxed))
        })
    }

    /// Original btnFTPPauseClick(0x440f78): while transferring, toggle pause ↔ resume.
    pub(super) fn ftp_pause_toggle(&mut self) {
        if self.ftp_transferring() {
            let paused = self.ftp_pause.load(Ordering::Relaxed);
            self.ftp_pause.store(!paused, Ordering::Relaxed);
        }
    }

    /// Original btnFTPAbortClick(0x440f3c): while transferring, flag an abort (if paused, release it so it can finish).
    pub(super) fn ftp_abort(&mut self) {
        if !self.ftp_transferring() {
            return;
        }
        if let Some(job) = self.job.as_ref().filter(|j| !j.finished) {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.ftp_pause.store(false, Ordering::Relaxed);
    }

    /// Original FUN_0044033c (FTP queue end, engine event): removes finished items from the queue and hides the bottom panel (pBottom) when none remain.
    /// (The end sound FUN_0043d9fc and rereading the FTP pane FUN_00487ce8 are done by report_job.)
    pub(super) fn ftp_queue_done(&mut self) {
        let Ok(mut rows) = self.ftp_results.lock() else {
            return;
        };
        if rows.is_empty() {
            return;
        }
        rows.retain(|r| r.state != RowState::Done);
        self.ftp_result_snapshot = None;
        if rows.is_empty() {
            self.show_results = false;
        }
    }

    /// Height taken by the log panel of original FUN_0048d7ac (splitter 3 + log panel). 0 without a log.
    pub(super) fn ftp_log_reserve(&self, index: usize, spacing: f32) -> f32 {
        match self.panes[index]
            .remote
            .as_ref()
            .and_then(|r| r.log.as_ref())
        {
            Some(_) => FTP_SPLITTER_HEIGHT + self.panes[index].ftp_log_height + spacing * 2.0,
            None => 0.0,
        }
    }

    /// Original FUN_0048d7ac(pane, 1): TListBox below an FTP-mode pane (alBottom, height 60, no border,
    /// background [FTP] ftplogback, text ftplogtext) and the TSplitter above it (alBottom, MinSize 30, pane color).
    /// Like original FUN_004404c0, each added row selects the last row (ItemIndex); the selected row uses the Windows highlight color.
    pub(super) fn ftp_log_ui(&mut self, ui: &mut egui::Ui, index: usize, max_height: f32) {
        let Some(log) = self.panes[index]
            .remote
            .as_ref()
            .and_then(|r| r.log.clone())
        else {
            return;
        };
        let skin = self.current_skin();
        let (back, text) = match &skin {
            Some(skin) => {
                let color = |key: &str, fallback: Color32| {
                    skin.color("FTP", key)
                        .map(|c| Color32::from_rgb(c[0], c[1], c[2]))
                        .unwrap_or(fallback)
                };
                (
                    color("ftplogback", Color32::BLACK),
                    color("ftplogtext", Color32::from_gray(0xAA)),
                )
            }
            None => (ui.visuals().extreme_bg_color, ui.visuals().text_color()),
        };
        let splitter_color = match &skin {
            Some(skin) => skin
                .color("List", "lback")
                .map(|c| Color32::from_rgb(c[0], c[1], c[2]))
                .unwrap_or(Color32::BLACK),
            None => ui.visuals().panel_fill,
        };
        let (bar, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), FTP_SPLITTER_HEIGHT),
            egui::Sense::drag(),
        );
        ui.painter().rect_filled(bar, 0.0, splitter_color);
        let response = response.on_hover_cursor(egui::CursorIcon::ResizeVertical);
        if response.dragged() {
            // Original TSplitter MinSize 30: neither the log panel nor the list gets smaller than 30.
            let limit = (max_height - FTP_LOG_MIN).max(FTP_LOG_MIN);
            let height = &mut self.panes[index].ftp_log_height;
            *height = (*height - response.drag_delta().y).clamp(FTP_LOG_MIN, limit);
        }
        let height = self.panes[index].ftp_log_height;
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), height),
            egui::Sense::hover(),
        );
        ui.painter().rect_filled(rect, 0.0, back);
        // Acquire one consistent revision for count, range and selection.
        // Never block the UI on a protocol worker or blank the log merely
        // because another line arrived between two separate lock calls.
        let mut snapshot = self.panes[index]
            .ftp_log_snapshot
            .take()
            .filter(|s| s.belongs_to(&log));
        let mut guard = log.try_lock().ok();
        if let (Some(s), Some(locked)) = (snapshot.as_mut(), guard.as_mut()) {
            s.apply_pending(locked);
        }
        let (count, revision) = guard
            .as_ref()
            .map(|l| (l.lines.len(), l.revision))
            .or_else(|| snapshot.as_ref().map(|s| (s.count, s.revision)))
            .unwrap_or_default();
        if guard.is_none() {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
        let row = ui.text_style_height(&egui::TextStyle::Body) + 1.0;
        let highlight = {
            let (r, g, b) = native::system_color(13);
            Color32::from_rgb(r, g, b)
        };
        let highlight_text = {
            let (r, g, b) = native::system_color(14);
            Color32::from_rgb(r, g, b)
        };
        let mut clicked = None;
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        child.spacing_mut().item_spacing.y = 0.0;
        let mut area = egui::ScrollArea::vertical()
            .id_salt(("ndr-ftp-log", index))
            .auto_shrink([false, false]);
        if snapshot.as_ref().is_none_or(|s| s.revision != revision) {
            area = area.vertical_scroll_offset(count as f32 * row);
        }
        area.show_rows(&mut child, row, count, |ui, range| {
            if let Some(locked) = guard.take() {
                snapshot = Some(FtpLogSnapshot::update(
                    snapshot.take(),
                    &log,
                    &locked,
                    range.clone(),
                ));
                drop(locked);
            }
            for i in range {
                let (line_rect, response) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), row),
                    egui::Sense::click(),
                );
                let Some(s) = snapshot.as_ref() else { continue };
                let Some(line) = s.line(i) else { continue };
                let chosen = s.selected == Some(i);
                if chosen {
                    ui.painter().rect_filled(line_rect, 0.0, highlight);
                }
                ui.painter().with_clip_rect(line_rect).text(
                    line_rect.left_center() + egui::vec2(2.0, 0.0),
                    egui::Align2::LEFT_CENTER,
                    line,
                    egui::TextStyle::Body.resolve(ui.style()),
                    if chosen { highlight_text } else { text },
                );
                if response.clicked() {
                    clicked = Some(i);
                }
            }
        });
        drop(guard);
        if let (Some(i), Some(s)) = (clicked, snapshot.as_mut()) {
            if s.revision == revision {
                s.pending_click = Some(i);
                s.selected = Some(i);
                if let Ok(mut locked) = log.try_lock() {
                    s.apply_pending(&mut locked);
                }
                ui.ctx().request_repaint_after(Duration::from_millis(30));
            }
        }
        self.panes[index].ftp_log_snapshot = snapshot;
        if count != 0
            && self.panes[index]
                .remote
                .as_ref()
                .is_some_and(|r| r.busy.load(Ordering::Relaxed))
        {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(250));
        }
    }

    /// Original pBottom: lvFTPProgress (" ;Local;Progress; ;Remote") and btnFTPPause, btnFTPAbort.
    pub(super) fn ftp_results_ui(&mut self, ui: &mut egui::Ui) {
        let headers: Vec<String> = self
            .language_pack
            .text(
                "formMain.ListViewCols.lvFTPProgress",
                " ;Local;Progress; ;Remote",
            )
            .split(';')
            .map(str::to_owned)
            .collect();
        let header = |i: usize| headers.get(i).cloned().unwrap_or_default();
        let paused = self.ftp_pause.load(Ordering::Relaxed);
        let mut action = None;
        let owner = self.ftp_results.clone();
        let mut guard = owner.try_lock().ok();
        let mut snapshot = self.ftp_result_snapshot.take();
        let summary = guard
            .as_ref()
            .map(|rows| ftp_queue_summary(rows, Instant::now()))
            .or_else(|| snapshot.as_ref().map(|s| s.summary))
            .unwrap_or_default();
        let FtpQueueSummary {
            done,
            total,
            percent,
            unknown,
            estimated_fraction,
            visible: row_count,
            has_rows,
            speed,
        } = summary;
        if guard.is_none() {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
        if self.results_collapsed || row_count == 0 {
            drop(guard.take());
            snapshot = Some(FtpResultSnapshot {
                summary,
                start: 0,
                visible: Vec::new(),
            });
        }
        let transferring = self.ftp_transferring();
        // Original NXPaintPanel1 (height 21): btnFTPPause (1,0 75x21) btnFTPAbort (78,0 75x21) pbFTPTransfer (159,2 150x16)
        // lFTPTransferred (315,4), at the right end btnFTPShowDetail (">>", right - 46, 19x19) btnFTPCloseProgress ("X", right - 21).
        let (bar, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 21.0), egui::Sense::hover());
        let at = |x: f32, y: f32, w: f32, h: f32| {
            egui::Rect::from_min_size(bar.min + egui::vec2(x, y), egui::vec2(w, h))
        };
        // Original btnFTPPauseClick (0x440f78): pausing shows RES.RESUME ("resume"), resuming shows RES.PAUSE ("pause").
        // Event 4 of FUN_0043f04c (new transfer list) also resets it to RES.PAUSE. Before the first transfer, the designed caption (btnFTPPause).
        let pause = if paused {
            self.language_pack.text("RES.RESUME", "Resume")
        } else if self.ftp_started.is_some() {
            self.language_pack.text("RES.PAUSE", "Pause")
        } else {
            self.language_pack
                .text("formMain.Caption.btnFTPPause", "Pause")
        };
        if super::original_dialogs::put_enabled(
            ui,
            at(1.0, 0.0, 75.0, 21.0),
            transferring,
            super::dialog_focus::Button::new(pause),
        )
        .clicked()
        {
            action = Some(0);
        }
        if super::original_dialogs::put_enabled(
            ui,
            at(78.0, 0.0, 75.0, 21.0),
            transferring,
            super::dialog_focus::Button::new(
                self.language_pack
                    .text("formMain.Caption.btnFTPAbort", "Abort"),
            ),
        )
        .clicked()
        {
            action = Some(1);
        }
        // Original FUN_0043f04c event 1: pbFTPTransfer = percentage, lFTPTransferred = "%d %% (received / total) - speed". Without a transfer, 0 and empty text.
        let running = transferring && has_rows;
        let measured = if unknown {
            estimated_fraction
        } else {
            super::progress_bar::ratio(done, total).unwrap_or(0.0)
        };
        if running {
            self.ftp_progress_shown =
                super::progress_bar::advance(self.ftp_progress_shown, Some(measured), false);
        }
        ui.put(
            at(159.0, 2.0, 150.0, 16.0),
            super::progress_bar::bar(
                Some(if has_rows {
                    self.ftp_progress_shown
                } else {
                    0.0
                }),
                16.0,
            ),
        );
        if running {
            let approximate = unknown || self.ftp_progress_shown > measured + 0.005;
            let text = if approximate {
                format!(
                    "~{}% | {} - {speed:.2} KB/s",
                    (self.ftp_progress_shown * 100.0).floor() as u32,
                    localized_byte_size(&self.language_pack, done)
                )
            } else {
                ftp_transferred_text(
                    percent,
                    &localized_byte_size(&self.language_pack, done),
                    &localized_byte_size(&self.language_pack, total),
                    speed,
                )
            };
            super::original_dialogs::put_left(
                ui,
                at(315.0, 3.0, (bar.width() - 315.0 - 52.0).max(0.0), 16.0),
                egui::Label::new(text).truncate(),
            );
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(250));
        }
        let right = bar.width();
        if ui
            .put(
                at(right - 46.0, 0.0, 19.0, 19.0),
                super::dialog_focus::Button::new(">>").frame(false),
            )
            .clicked()
        {
            action = Some(2);
        }
        if super::popup_close_button(ui, Some(at(right - 21.0, 0.0, 19.0, 19.0))).clicked() {
            action = Some(3);
        }
        if self.results_collapsed {
            self.ftp_result_snapshot = snapshot;
            match action {
                Some(0) => self.ftp_pause_toggle(),
                Some(1) => self.ftp_abort(),
                Some(2) => self.results_collapsed = false,
                Some(3) => self.show_results = false,
                _ => {}
            }
            return;
        }
        // The original lvFTPProgress sets no colors (no Color in the DFM, the skin apply 0x43daf0 leaves it alone, and the [FTP] ftpprog* keys
        // are never read by the original executable). So even the skin theme uses the Windows window colors (clWindow, clWindowText).
        let colors = self.current_skin().map(|_| {
            let rgb = |(r, g, b): (u8, u8, u8)| Color32::from_rgb(r, g, b);
            (rgb(native::system_color(5)), rgb(native::system_color(8)))
        });
        let language = &self.language_pack;
        ui.scope(|ui| {
            if let Some((back, text)) = colors {
                ui.painter()
                    .rect_filled(ui.available_rect_before_wrap(), 0.0, back);
                ui.visuals_mut().override_text_color = Some(text);
                ui.visuals_mut().faint_bg_color = back;
            }
            // Fixed column widths make row virtualization independent of
            // off-screen long paths. Only visible strings are cloned/layouted.
            let width = ui.available_width().max(1.0);
            let row_height = ui.text_style_height(&egui::TextStyle::Body).max(16.0) + 4.0;
            let column_widths = [
                width * 0.03,
                width * 0.37,
                width * 0.13,
                width * 0.10,
                width * 0.37,
            ];
            let paint_row = |ui: &mut egui::Ui, labels: [&str; 5], heading: bool, stripe: bool| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(width, row_height), egui::Sense::hover());
                if stripe {
                    ui.painter()
                        .rect_filled(rect, 0.0, ui.visuals().faint_bg_color);
                }
                let mut x = rect.left();
                for (i, (label, w)) in labels.into_iter().zip(column_widths).enumerate() {
                    let cell = egui::Rect::from_min_size(
                        egui::pos2(x + 2.0, rect.top()),
                        egui::vec2((w - 4.0).max(1.0), row_height),
                    );
                    let mut text = RichText::new(label);
                    if heading {
                        text = text
                            .strong()
                            .family(egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into()));
                    }
                    if i == 2 && !heading {
                        text = text.monospace();
                    }
                    let response = ui.put(cell, egui::Label::new(text).truncate());
                    if !label.is_empty() {
                        response.on_hover_text(label);
                    }
                    x += w;
                }
            };
            let headings = [header(0), header(1), header(2), header(3), header(4)];
            paint_row(ui, headings.each_ref().map(String::as_str), true, false);
            egui::ScrollArea::vertical()
                .id_salt("ftp-results")
                .auto_shrink([false, false])
                .show_rows(ui, row_height, row_count, |ui, range| {
                    if let Some(locked) = guard.take() {
                        let visible = locked
                            .iter()
                            .filter(|row| row.state != RowState::Done)
                            .skip(range.start)
                            .take(range.len())
                            .cloned()
                            .collect();
                        drop(locked);
                        snapshot = Some(FtpResultSnapshot {
                            summary,
                            start: range.start,
                            visible,
                        });
                    }
                    for i in range {
                        let Some(row) = snapshot
                            .as_ref()
                            .and_then(|s| s.visible.get(i.checked_sub(s.start)?))
                        else {
                            ui.allocate_exact_size(
                                egui::vec2(width, row_height),
                                egui::Sense::hover(),
                            );
                            continue;
                        };
                        let (bar, pct) = row.progress_cells_localized(percent, language);
                        paint_row(
                            ui,
                            ["", &row.local, &bar, &pct, &row.remote],
                            false,
                            i % 2 != 0,
                        );
                    }
                });
        });
        drop(guard);
        self.ftp_result_snapshot = snapshot;
        // Original btnFTPShowDetailClick (0x441114): height > 30 becomes 22 (button row only), otherwise 100. btnFTPCloseProgressClick (0x4410f0): hides pBottom and splBottom.
        match action {
            Some(0) => self.ftp_pause_toggle(),
            Some(1) => self.ftp_abort(),
            Some(2) => self.results_collapsed = true,
            Some(3) => self.show_results = false,
            _ => {}
        }
    }

    /// FTP branch of original miNewFolderClick (0x432378): TfGetText(TITLE_NEWFOLDER, MSG_NEWFOLDER, today's date name) ->
    /// FUN_0045d0b4(name) -> reread and put the cursor on that name (FUN_00487ce8(list, 1, 1, name)).
    pub(super) fn ftp_new_folder(&mut self, index: usize) {
        let Some(remote) = self.panes[index].remote.clone() else {
            return;
        };
        if remote.busy.load(Ordering::Relaxed) {
            return self.ftp_box("FTPENGINE_BUSY", "Other files are still being transferred.");
        }
        let title = self.language_pack.text("RES.TITLE_NEWFOLDER", "New Folder");
        let message = self
            .language_pack
            .text("RES.MSG_NEWFOLDER", "Type a folder name to be created.");
        // Original FUN_00432378 (pane mode 2 branch) uses the same TfGetText (flags 1).
        self.prompt_file_name(
            &title,
            &message,
            &ndr::names::new_folder_default_name(),
            move |app, value, _| {
                let Some(name) = value.filter(|v| !v.trim().is_empty()) else {
                    return;
                };
                let path = join_remote(&remote.path, &name);
                app.ftp_edit(index, remote, Some(name), move |fs| fs.mkdir(&path));
            },
        );
    }

    /// FTP branch of original miRenameClick (0x4351cc): TfRename for each chosen item (name field = name without extension, the whole name when that is empty;
    /// extension field when the extension is longer than one character). Cancel stops. Confirmed ones are renamed with FUN_0045d214(old name, new name), then reread.
    pub(super) fn ftp_rename(&mut self, index: usize) {
        let Some(remote) = self.panes[index].remote.clone() else {
            return;
        };
        if remote.busy.load(Ordering::Relaxed) {
            return self.ftp_box("FTPENGINE_BUSY", "Other files are still being transferred.");
        }
        let items: Vec<(String, String)> = self
            .target_entries(index)
            .into_iter()
            .filter_map(|e| Some((remote.remote_of(&e.path.as_path())?, e.name)))
            .collect();
        if items.is_empty() {
            return;
        }
        let focused = self.panes[index]
            .entries
            .get(self.panes[index].cursor)
            .map(|e| e.name.clone());
        self.ftp_rename_step(index, remote, items, 0, Vec::new(), focused);
    }

    fn ftp_rename_step(
        &mut self,
        index: usize,
        remote: PaneRemote,
        items: Vec<(String, String)>,
        at: usize,
        mut renames: Vec<(String, String, String)>,
        focused: Option<String>,
    ) {
        let Some((source, name)) = items.get(at).cloned() else {
            return self.ftp_rename_run(index, remote, renames, focused);
        };
        let (stem, extension) = ndr::names::split_for_rename(&name, false);
        let (stem, extension) = if stem.is_empty() {
            (name.clone(), String::new())
        } else {
            (stem, extension)
        };
        let count = items.len();
        let original = name.clone();
        self.rename_dialog(
            &name,
            &stem,
            &extension,
            at + 1,
            count,
            move |app, value, _| {
                let Some((new_name, new_extension)) = value else {
                    return app.ftp_rename_run(index, remote, renames, focused);
                };
                let target = if new_extension.is_empty() {
                    new_name
                } else {
                    format!("{new_name}.{new_extension}")
                };
                if target != original {
                    renames.push((source, join_remote(&remote.path, &target), target));
                }
                app.ftp_rename_step(index, remote, items, at + 1, renames, focused);
            },
        );
    }

    fn ftp_rename_run(
        &mut self,
        index: usize,
        remote: PaneRemote,
        renames: Vec<(String, String, String)>,
        focused: Option<String>,
    ) {
        if renames.is_empty() {
            return;
        }
        // If the cursor item was renamed, put the cursor on the new name.
        let focus = focused
            .as_ref()
            .and_then(|f| {
                renames
                    .iter()
                    .find(|(source, _, _)| {
                        source.trim_end_matches('/').rsplit('/').next() == Some(f.as_str())
                    })
                    .map(|(_, _, target)| target.clone())
            })
            .or(focused);
        self.ftp_edit(index, remote, focus, move |fs| {
            for (source, target, _) in &renames {
                fs.rename(source, target)?;
            }
            Ok(())
        });
    }

    /// Original miDeleteClick (0x431c04) -> FTP branch of FUN_0042c734: always asks the delete confirmation (FUN_0040c5c4) without the Recycle Bin,
    /// deletes the folder (+0x3c == 1) and file lists with FUN_0045de18, then rereads.
    pub(super) fn ftp_delete(&mut self, index: usize) {
        let Some(remote) = self.panes[index].remote.clone() else {
            return;
        };
        if remote.busy.load(Ordering::Relaxed) {
            return self.ftp_box("FTPENGINE_BUSY", "Other files are still being transferred.");
        }
        let items: Vec<(String, bool, String)> = self
            .target_entries(index)
            .into_iter()
            .filter_map(|e| Some((remote.remote_of(&e.path.as_path())?, e.is_dir, e.name)))
            .collect();
        let Some(first) = items.first().map(|(_, _, name)| name.clone()) else {
            return;
        };
        self.delete_warning(
            DeleteWarningMode::NetworkDelete,
            items.len(),
            &first,
            move |app, choice, _| {
                if choice == DeleteWarningChoice::No {
                    return;
                }
                if !app.ftp_edit_current(index, &remote) {
                    return;
                }
                let title = app
                    .language_pack
                    .text("formDelWarning.Form.Caption", "Delete");
                let busy = remote.busy.clone();
                if busy
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                    .is_err()
                {
                    return app
                        .ftp_box("FTPENGINE_BUSY", "Other files are still being transferred.");
                }
                if let Ok(mut tree) = remote.tree.lock() {
                    tree.cancel_pending();
                }
                let started = app.start_task(title, move |events, cancel| {
                    let outcome = (|| {
                        let mut fs = remote
                            .fs
                            .lock()
                            .map_err(|_| "FTP connection is unavailable".to_owned())?;
                        for (path, is_dir, _) in &items {
                            if cancel.load(Ordering::Relaxed) {
                                break;
                            }
                            let _ = events.send(Event::Progress {
                                path: PathBuf::from(path),
                                bytes: 0,
                                files: 1,
                            });
                            fs.delete(path, *is_dir, &cancel)?;
                        }
                        Ok(())
                    })();
                    remote.busy.store(false, Ordering::Relaxed);
                    outcome
                });
                if !started {
                    busy.store(false, Ordering::Relaxed);
                }
            },
        );
    }

    /// FTP branch of original miChangeAttributesClick (0x43657c) -> FUN_00436b98: TfFTPAttributes ("name (n / total)", the listed permissions) for each chosen item.
    /// OK = that item, apply to all = same permissions for all remaining items, skip = next, cancel = stop. Chosen permissions are applied with FUN_0045e274(path, permissions), then reread.
    /// Items whose permissions the server did not report start from 644.
    pub(super) fn ftp_change_attributes(&mut self, index: usize) {
        let Some(remote) = self.panes[index].remote.clone() else {
            return;
        };
        if remote.busy.load(Ordering::Relaxed) {
            return self.ftp_box("FTPENGINE_BUSY", "Other files are still being transferred.");
        }
        let items: Vec<(String, String, u32)> = self
            .target_entries(index)
            .into_iter()
            .filter_map(|e| {
                let path = remote.remote_of(&e.path.as_path())?;
                let mode = remote
                    .modes
                    .lock()
                    .ok()
                    .and_then(|m| m.get_path(&path).copied())
                    .unwrap_or(0o644);
                Some((path, e.name, mode))
            })
            .collect();
        if items.is_empty() {
            return;
        }
        self.ftp_attribute_step(index, remote, items, 0, Vec::new());
    }

    fn ftp_attribute_step(
        &mut self,
        index: usize,
        remote: PaneRemote,
        items: Vec<(String, String, u32)>,
        at: usize,
        mut plan: Vec<(String, u32)>,
    ) {
        if !self.ftp_edit_current(index, &remote) {
            return;
        }
        let Some((path, name, mode)) = items.get(at).cloned() else {
            return self.ftp_attribute_run(index, remote, plan);
        };
        let label = format!("{name} ({} / {})", at + 1, items.len());
        let form = PermissionForm::new(mode, &label, &path);
        let title = self
            .language_pack
            .text("formFTPAttributes.Form.Caption", "FTP Change Attributes");
        self.push_original_dialog(
            title,
            DialogKind::RemotePermissions(Box::new(form)),
            move |app, result, _| {
                let DialogResult::RemotePermissions(choice) = result else {
                    return;
                };
                match choice {
                    None => app.ftp_attribute_run(index, remote, plan),
                    Some((PermissionAction::SkipCurrent, _)) => {
                        app.ftp_attribute_step(index, remote, items, at + 1, plan)
                    }
                    Some((action, mode)) => {
                        plan.push((path, mode));
                        if action == PermissionAction::ApplyAllRemaining {
                            // Build one flat plan. A directory with tens of
                            // thousands of marks must not recurse on the UI stack.
                            plan.extend(
                                items
                                    .into_iter()
                                    .skip(at + 1)
                                    .map(|(path, _, _)| (path, mode)),
                            );
                            app.ftp_attribute_run(index, remote, plan);
                        } else {
                            app.ftp_attribute_step(index, remote, items, at + 1, plan);
                        }
                    }
                }
            },
        );
    }

    fn ftp_attribute_run(&mut self, index: usize, remote: PaneRemote, plan: Vec<(String, u32)>) {
        if plan.is_empty() {
            return;
        }
        self.ftp_edit(index, remote, None, move |fs| {
            for (path, mode) in &plan {
                fs.chmod(path, *mode & 0o777)?;
            }
            Ok(())
        });
    }

    fn ftp_edit_current(&self, index: usize, remote: &PaneRemote) -> bool {
        let pane = &self.panes[index];
        !pane.loading
            && pane.remote.as_ref().is_some_and(|current| {
                current.path == remote.path && Arc::ptr_eq(&current.fs, &remote.fs)
            })
    }

    /// Runs short FTP actions on their original session and folder.
    fn ftp_edit(
        &mut self,
        index: usize,
        remote: PaneRemote,
        focus: Option<String>,
        work: impl FnOnce(&mut dyn PaneFs) -> Result<(), String> + Send + 'static,
    ) {
        if !self.ftp_edit_current(index, &remote) {
            return;
        }
        if remote
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return self.ftp_box("FTPENGINE_BUSY", "Other files are still being transferred.");
        }
        if let Ok(mut tree) = remote.tree.lock() {
            tree.cancel_pending();
        }
        let tx = self.async_tx.clone();
        thread::spawn(move || {
            let result = match remote.fs.lock() {
                Ok(mut fs) => work(fs.as_mut()),
                Err(_) => Err("FTP connection is unavailable".to_owned()),
            };
            remote.busy.store(false, Ordering::Relaxed);
            let _ = tx.send(AsyncResult::FtpEdited {
                pane: index,
                session: remote.fs.clone(),
                root: remote.path,
                focus,
                error: result.err(),
            });
        });
    }

    pub(super) fn ftp_edited(
        &mut self,
        index: usize,
        session: Arc<Mutex<Box<dyn PaneFs>>>,
        root: String,
        focus: Option<String>,
        error: Option<String>,
    ) {
        if !self.panes[index]
            .remote
            .as_ref()
            .is_some_and(|r| r.path == root && Arc::ptr_eq(&r.fs, &session))
        {
            return;
        }
        if let Some(error) = error {
            let title = self.ftp_title();
            self.system_box(
                &title,
                &super::remote_window::remote_error_text(&self.language_pack, &error),
                MB_OK | MB_ICONEXCLAMATION,
                |_, _, _| {},
            );
        }
        self.refresh_and_focus(index, focus);
    }

    /// FTP mode (2) branch of original miCommandLineClick (0x438598): sends the typed text as an FTP control command (FUN_0082a178, reply code -1 = any).
    /// The original does not reread the list. The reply is shown in the status line instead of a separate window, like the original.
    pub(super) fn ftp_raw_command(&mut self, index: usize, command: String) {
        let Some(remote) = self.panes[index].remote.clone() else {
            return;
        };
        if command.trim().is_empty() {
            return;
        }
        if remote.busy.load(Ordering::Relaxed) {
            return self.ftp_box("FTPENGINE_BUSY", "Other files are still being transferred.");
        }
        remote.busy.store(true, Ordering::Relaxed);
        if let Ok(mut tree) = remote.tree.lock() {
            tree.cancel_pending();
        }
        let tx = self.async_tx.clone();
        thread::spawn(move || {
            let result = match remote.fs.lock() {
                Ok(mut fs) => fs.command(&command),
                Err(_) => Err("FTP connection is unavailable".to_owned()),
            };
            remote.busy.store(false, Ordering::Relaxed);
            let _ = tx.send(AsyncResult::FtpReply {
                pane: index,
                session: remote.fs.clone(),
                result,
            });
        });
    }

    pub(super) fn ftp_reply(
        &mut self,
        index: usize,
        session: Arc<Mutex<Box<dyn PaneFs>>>,
        result: Result<String, String>,
    ) {
        if !self.panes[index]
            .remote
            .as_ref()
            .is_some_and(|r| Arc::ptr_eq(&r.fs, &session))
        {
            return;
        }
        match result {
            Ok(reply) => self.status = reply.trim().to_owned(),
            Err(error) => {
                let title = self.ftp_title();
                self.system_box(
                    &title,
                    &super::remote_window::remote_error_text(&self.language_pack, &error),
                    MB_OK | MB_ICONEXCLAMATION,
                    |_, _, _| {},
                );
            }
        }
    }

    /// Original FUN_0042d518/FUN_0042d910 (copy to the other pane): local -> FTP uploads, FTP -> local downloads. True when handled.
    pub(super) fn ftp_route_copy(&mut self, source: usize) -> bool {
        let target = 1 - source;
        // A pending local navigation still exposes the previously committed
        // path. F3/F4 must not download into that old directory, including
        // while its replacement is waiting for a credential prompt. A
        // same-folder refresh has no pending destination and remains usable.
        if (self.panes[source].remote.is_some() || self.panes[target].remote.is_some())
            && (self.panes[target].pending_local_navigation.is_some()
                || self
                    .navigation_auth_pending
                    .iter()
                    .any(|(pane, generation, _)| {
                        *pane == target && *generation == self.panes[target].generation
                    }))
        {
            self.status = self.language_pack.text(
                "NDR.OP_JOB_FINISH_FIRST",
                "Finish the current operation first.",
            );
            return true;
        }
        match (
            self.panes[source].remote.is_some(),
            self.panes[target].remote.is_some(),
        ) {
            (false, false) => false,
            (true, false)
                if self.panes[target].archive.is_none() && self.panes[target].vault.is_none() =>
            {
                let destination = self.panes[target].path.clone();
                self.ftp_download(source, destination);
                true
            }
            (false, true)
                if self.panes[source].archive.is_none() && self.panes[source].vault.is_none() =>
            {
                self.ftp_upload(source, target);
                true
            }
            _ => true,
        }
    }
}

/// Closes the connection on a separate thread (so a slow server reply does not freeze the screen).
pub(super) fn close_later(remote: PaneRemote) {
    if let Ok(mut tree) = remote.tree.lock() {
        tree.close();
    }
    thread::spawn(move || {
        if let Ok(mut fs) = remote.fs.lock() {
            fs.close();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(size: Option<u64>, done: u64, state: RowState) -> FtpResultRow {
        FtpResultRow {
            upload: false,
            local: String::new(),
            remote: String::new(),
            size,
            done,
            state,
            started: None,
        }
    }

    /// Original FUN_00468f0c: the running item's bytes / 1024 / whole seconds since it began; 0 in its first second.
    #[test]
    fn ftp_speed_follows_the_original_on_work() {
        let now = std::time::Instant::now();
        let begun = |secs: u64| {
            now.checked_sub(std::time::Duration::from_millis(secs))
                .unwrap()
        };
        let rows = vec![
            FtpResultRow {
                started: Some(begun(9_000)),
                ..row(Some(10), 10, RowState::Done)
            },
            FtpResultRow {
                started: Some(begun(2_900)),
                ..row(Some(8192), 4096, RowState::Running)
            },
        ];
        assert_eq!(ftp_speed(&rows, now), 2.0, "4 KB over 2 whole seconds");
        let fresh = vec![FtpResultRow {
            started: Some(begun(900)),
            ..row(Some(8192), 4096, RowState::Running)
        }];
        assert_eq!(ftp_speed(&fresh, now), 0.0, "under one second");
        assert_eq!(ftp_speed(&[row(Some(1), 0, RowState::Waiting)], now), 0.0);
    }

    #[test]
    fn folder_rows_get_the_total_size_before_the_transfer() {
        // Original FUN_00466e66: folder items are expanded and their file sizes added to the queue total before transferring.
        let tree: std::collections::BTreeMap<&str, Vec<RemoteEntry>> = [
            (
                "/pub",
                vec![
                    RemoteEntry {
                        name: "a.bin".into(),
                        size: 100,
                        ..Default::default()
                    },
                    RemoteEntry {
                        name: "sub".into(),
                        is_dir: true,
                        ..Default::default()
                    },
                    RemoteEntry {
                        name: "link".into(),
                        is_symlink: true,
                        size: 999,
                        ..Default::default()
                    },
                ],
            ),
            (
                "/pub/sub",
                vec![RemoteEntry {
                    name: "b.bin".into(),
                    size: 23,
                    ..Default::default()
                }],
            ),
        ]
        .into_iter()
        .collect();
        let cancel = AtomicBool::new(false);
        let mut list = |path: &str| tree.get(path).cloned().ok_or_else(|| "550".to_owned());
        assert_eq!(
            remote_tree_size(&mut list, "/pub", &cancel),
            Some(123),
            "files below the folder, symbolic links not followed"
        );
        assert_eq!(
            remote_tree_size(&mut list, "/missing", &cancel),
            None,
            "a listing error leaves the size unknown"
        );
        let root = std::env::temp_dir().join(format!("ndr-ftp-tree-size-{}", std::process::id()));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("x.txt"), [0u8; 7]).unwrap();
        std::fs::write(root.join("sub").join("y.txt"), [0u8; 5]).unwrap();
        assert_eq!(local_tree_size(&root, &cancel), Some(12));
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(local_tree_size(&root, &cancel), None, "cancelled");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn total_progress_follows_the_original_ftp_event() {
        // Original FUN_0043f04c event 1: received bytes x 100 / total bytes. Finished rows count their whole size, waiting rows 0.
        let rows = [
            row(Some(1000), 1000, RowState::Done),
            row(Some(3000), 1000, RowState::Running),
            row(Some(4000), 0, RowState::Waiting),
        ];
        assert_eq!(ftp_totals(&rows), (2000, 8000, 25));
        // A folder whose total has not been enumerated displays transferred
        // bytes with an indeterminate progress indicator.
        assert_eq!(ftp_totals(&[row(None, 10, RowState::Running)]), (10, 10, 0));
        // lFTPTransferred: "%d %% (%s / %s) - %s" (wsprintf %% = %), speed via FormatFloat("0.00 KB/s").
        assert_eq!(
            ftp_transferred_text(25, "1.95 KB", "7.81 KB", 12.345),
            "25 % (1.95 KB / 7.81 KB) - 12.35 KB/s"
        );
    }

    #[test]
    fn row_cells_follow_the_original_lvftpprogress_text() {
        // Original FUN_0043f04c event 1: the Progress cell = percentage/10 '<' (download) or '>' (upload) characters, the fourth cell = "%d%".
        assert_eq!(
            row(Some(1000), 370, RowState::Running).progress_cells(0, true),
            ("<<<".to_owned(), "37%".to_owned())
        );
        let upload = FtpResultRow {
            upload: true,
            ..row(Some(1000), 1000, RowState::Running)
        };
        assert_eq!(
            upload.progress_cells(0, true),
            (">>>>>>>>>>".to_owned(), "100%".to_owned())
        );
        // Unknown folder size must not display a misleading percentage.
        let unknown = row(None, 5, RowState::Running).progress_cells(42, true);
        assert!(unknown.0.contains('5') && unknown.1.is_empty());
        // Waiting rows are blank, failed rows show the state text.
        assert_eq!(
            row(Some(10), 0, RowState::Waiting).progress_cells(0, true),
            (String::new(), String::new())
        );
        assert_eq!(
            row(Some(10), 0, RowState::Failed("550".into())).progress_cells(0, true),
            ("550".to_owned(), String::new())
        );
    }
}
