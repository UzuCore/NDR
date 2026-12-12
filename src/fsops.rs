//! Worker filesystem operations. Conflicts are answered through the event reply channel.
use crate::compat::{self, DescriptionTransfer};
use crate::operation_diagnostic::OperationDiagnostic as Diag;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
    },
    time::{Duration, Instant, SystemTime},
};
#[derive(Debug, Clone)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub hidden: bool,
    /// Windows attribute bits (FILE_ATTRIBUTE_*). 0 for remote and archive items.
    pub attributes: u32,
    /// Original TNXFileItem kind 4 (attribute 0x40000, FUN_007d2c54): drive items appended at the end of the list (path = "C:\").
    /// Never selected or a job target; opening one goes to that drive.
    pub drive: bool,
}
impl Entry {
    /// ".." (kind 1, attribute 0x10) that original GetList (0x45a34c), archive (0x45ecd0) and SFTP (0x45bb0c) put first at non-root locations.
    pub fn is_parent(&self) -> bool {
        self.is_dir && !self.drive && self.name == ".."
    }
    /// The ".." item. Its path is the parent location (opening goes up). A local listing replaces the time and attributes with those of the
    /// file system's own ".." entry (original GetList 0x45a34c); otherwise the time given here (original GetFolderTime) and attribute 0x10.
    pub fn parent_item(path: PathBuf, modified: Option<SystemTime>) -> Self {
        Self {
            path,
            name: "..".into(),
            is_dir: true,
            size: 0,
            modified,
            hidden: false,
            attributes: 0x10,
            drive: false,
        }
    }
}
/// Trim excess row capacity once on the listing worker. Keep modest
/// spare capacity for tiny delta edits; never shrink each file string.
pub fn compact_listing_storage(entries: &mut Vec<Entry>) {
    let excess = entries.capacity().saturating_sub(entries.len());
    if excess > 4096.max(entries.len() / 8) {
        entries.shrink_to_fit();
    }
}
#[test]
fn batch2720_listing_compaction_preserves_native_rows() {
    let mut entries = Vec::with_capacity(65536);
    for i in 0..17000 {
        let name = format!("file-{i}.txt");
        entries.push(Entry {
            path: PathBuf::from(r"D:\Case").join(&name),
            name,
            is_dir: false,
            size: i,
            modified: None,
            hidden: false,
            attributes: 32,
            drive: false,
        });
    }
    let before = entries.capacity();
    compact_listing_storage(&mut entries);
    assert_eq!(entries.len(), 17000);
    assert!(entries.capacity() < before);
    for (i, e) in entries.iter().enumerate() {
        assert_eq!(e.size, i as u64);
        assert_eq!(e.path, PathBuf::from(r"D:\Case").join(&e.name));
    }
    let mut small = Vec::with_capacity(64);
    small.extend(entries.drain(..32));
    let cap = small.capacity();
    compact_listing_storage(&mut small);
    assert_eq!(small.capacity(), cap);
}
/// Preserve Path::join semantics, but reserve the complete native path once.
/// Directory enumerators supply a single native file name (possibly WTF-8).
pub(crate) fn listing_child_path(parent: &Path, name: &std::ffi::OsStr) -> PathBuf {
    let mut path = PathBuf::with_capacity(
        parent
            .as_os_str()
            .len()
            .saturating_add(name.len())
            .saturating_add(1),
    );
    path.push(parent);
    path.push(name);
    path
}
#[test]
fn reserved_listing_child_path_preserves_native_join() {
    use std::os::windows::ffi::OsStringExt;
    let names = [
        std::ffi::OsString::from("file.txt"),
        std::ffi::OsString::from("\u{ac00}\u{1f9ea}.zip"),
        std::ffi::OsString::from_wide(&[0x0061, 0xd800, 0x002e, 0x0062]),
    ];
    for parent in [
        r"C:\",
        r"D:\deep\folder",
        r"\\?\D:\deep\folder",
        r"\\server\share\folder",
        r"relative\folder",
    ] {
        let parent = Path::new(parent);
        for name in &names {
            let expected = parent.join(name);
            let actual = listing_child_path(parent, name);
            assert_eq!(actual.as_os_str(), expected.as_os_str());
            assert!(actual.capacity() >= actual.as_os_str().len());
        }
    }
}
#[derive(Debug)]
pub enum Operation {
    Copy {
        sources: Vec<PathBuf>,
        destination: PathBuf,
        move_files: bool,
    },
    Delete {
        sources: Vec<PathBuf>,
        recycle: bool,
    },
    /// C# DeleteWithSkippedPaths: permanent delete, keeping items under `skipped` and their parent folders.
    DeleteSkipping {
        sources: Vec<PathBuf>,
        skipped: Vec<PathBuf>,
    },
    /// C# FileOperationService.Shred: overwrites files three times with random values, 0 and 0xFF, then renames them to random names and deletes them.
    Shred {
        sources: Vec<PathBuf>,
    },
    Mkdir {
        path: PathBuf,
    },
    Rename {
        source: PathBuf,
        destination: PathBuf,
    },
}
/// C# FileConflictAction(Abort = Cancel).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictChoice {
    Overwrite,
    /// Overwrites only when the source is newer (otherwise skips).
    OverwriteNewer,
    ReplaceFolder,
    Skip,
    /// C# GetAvailableTarget: the first free name from "name (2).ext".
    Rename,
    /// When the existing file equals the front of the source, writes only the rest (file to file, when the destination is smaller).
    Resume,
    Cancel,
}
#[derive(Debug, Clone)]
pub struct OperationOptions {
    pub remove_read_only: bool,
    pub use_descriptions: bool,

    /// C# FileOperationControl.ErrorResolver: asks on each error with Event::Failure (otherwise Event::Error).
    pub interactive_errors: bool,
    /// Original conflict 0x10 (rename): asks for a new name with Event::RenameTarget instead of an automatic name (C# GetAvailableTarget).
    pub prompt_rename: bool,
    /// A local UI job can publish its apply-to-all decision to its own worker.
    pub copy_conflict_policy: Option<Arc<Mutex<Option<ConflictChoice>>>>,
    /// Advisory total from a completed protected-item scan; never authorization.
    pub delete_files_hint: Option<u64>,
    /// Reuse the executing traversal instead of a separate full-tree scan.
    pub incremental_progress: bool,
}
impl Default for OperationOptions {
    fn default() -> Self {
        Self {
            remove_read_only: false,
            use_descriptions: true,
            interactive_errors: false,
            prompt_rename: false,
            copy_conflict_policy: None,
            delete_files_hint: None,
            incremental_progress: false,
        }
    }
}
pub fn run(operation: Operation, events: Sender<Event>, cancel: Arc<AtomicBool>) {
    run_with_options(operation, events, cancel, OperationOptions::default())
}
/// Advisory metadata captured on the worker that encountered a conflict.
/// It is not used to authorize an overwrite: mutation code must still
/// perform its normal path and identity checks after the user's answer.
#[derive(Clone, Copy, Debug, Default)]
pub struct ConflictSide {
    pub directory: bool,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub virtual_item: bool,
}
impl ConflictSide {
    pub fn read(path: &Path) -> Self {
        let Ok(m) = fs::symlink_metadata(path) else {
            return Self::default();
        };
        #[cfg(windows)]
        let directory = {
            use std::os::windows::fs::MetadataExt;
            m.file_attributes() & 0x10 != 0
        };
        #[cfg(not(windows))]
        let directory = m.is_dir();
        Self {
            directory,
            size: (!directory && !is_reparse(&m)).then_some(m.len()),
            modified: m.modified().ok(),
            virtual_item: false,
        }
    }
    pub fn virtual_item(directory: bool, size: Option<u64>, modified: Option<SystemTime>) -> Self {
        Self {
            directory,
            size: if directory { None } else { size },
            modified,
            virtual_item: true,
        }
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct ConflictSnapshot {
    pub source: ConflictSide,
    pub destination: ConflictSide,
    pub remote: bool,
}
impl ConflictSnapshot {
    pub fn read(source: &Path, destination: &Path) -> Self {
        Self {
            source: ConflictSide::read(source),
            destination: ConflictSide::read(destination),
            remote: false,
        }
    }
}
/// Advisory discovery from the same traversal that performs the work.
/// Pending entries may still expand into more work. Never authorization
/// to modify a path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkInventory {
    pub files: u64,
    pub bytes: u64,
    pub pending: u64,
    pub expanded: u64,
    pub resolved: u64,
    pub uncertain: bool,
}
impl WorkInventory {
    pub fn complete(self) -> bool {
        self.pending == 0 && !self.uncertain
    }

    fn roots(count: usize) -> Self {
        Self {
            pending: count as u64,
            ..Default::default()
        }
    }

    fn add(&mut self, entry: InventoryEntry) {
        match entry {
            InventoryEntry::File(bytes) => {
                self.files = self.files.saturating_add(1);
                self.bytes = self.bytes.saturating_add(bytes);
            }
            InventoryEntry::Unknown => self.pending = self.pending.saturating_add(1),
        }
    }

    fn resolve(&mut self, entry: InventoryEntry, files: u64, bytes: u64) {
        match entry {
            InventoryEntry::File(old) => {
                self.files = self.files.saturating_sub(1);
                self.bytes = self.bytes.saturating_sub(old);
            }
            InventoryEntry::Unknown => {
                self.pending = self.pending.saturating_sub(1);
                self.resolved = self.resolved.saturating_add(1);
            }
        }
        self.files = self.files.saturating_add(files);
        self.bytes = self.bytes.saturating_add(bytes);
    }
}

#[derive(Debug, Clone, Copy)]
enum InventoryEntry {
    File(u64),
    Unknown,
}

#[derive(Debug)]
pub enum Event {
    Progress {
        path: PathBuf,
        bytes: u64,
        files: u64,
    },
    /// Original progress window lTo (0x412308): the real destination path of the file being copied (source) (including names changed by conflicts).
    Target {
        source: PathBuf,
        destination: PathBuf,
    },
    Conflict {
        source: PathBuf,
        destination: PathBuf,
        /// C# FileConflictInfo.AllowResume (false for extraction and remote).
        allow_resume: bool,
        snapshot: ConflictSnapshot,
        reply: Sender<ConflictChoice>,
    },
    /// An error that stopped the whole job (C# FatalError). Not sent when stopped by cancel.
    Fatal(String),
    Password {
        archive: PathBuf,
        reply: Sender<Option<String>>,
    },
    Error {
        path: PathBuf,
        message: String,
    },
    /// A successful delete may be followed by a comment cleanup failure.
    /// This is not a failed file deletion; retain the diagnostic separately.
    DeleteCommentWarning {
        path: PathBuf,
        message: String,
    },
    /// C# FileOperationControl.ReportError (with an ErrorResolver): answer true = continue. With can_continue false it only notifies.
    Failure {
        path: PathBuf,
        message: String,
        can_continue: bool,
        reply: Sender<bool>,
    },
    /// Items skipped at conflicts (C# SkippedItems).
    Skipped {
        path: PathBuf,
    },
    SkippedCount {
        count: usize,
    },
    /// Incremental discovery from the executing traversal.
    Inventory(WorkInventory),
    /// Total counts and bytes learned during the job (extraction learns them after reading the listing). Used by the progress bar and lCount.
    Totals {
        files: Option<u64>,
        bytes: Option<u64>,
    },
    /// Original FUN_00411bb4 ("rename" at a conflict): asks for a new name (TITLE_RENAME_AND_COPY). None = cancel.
    RenameTarget {
        name: String,
        reply: Sender<Option<String>>,
    },
    /// Original 0x439593: the next volume (name) is missing -> TfMsgBox(TITLE_ERROR, ARC_CHANGEVOL %s, MB_OKCANCEL | MB_ICONEXCLAMATION). Answer true (OK) = retry.
    ChangeVolume {
        volume: String,
        reply: Sender<bool>,
    },
    Finished {
        cancelled: bool,
        files: u64,
        bytes: u64,
    },
}
pub fn run_with_options(
    operation: Operation,
    events: Sender<Event>,
    cancel: Arc<AtomicBool>,
    options: OperationOptions,
) {
    run_with_locale(operation, events, cancel, options, None)
}

/// UI entry point. Internal controls and raw system diagnostics stay unchanged.
pub fn run_with_locale(
    operation: Operation,
    events: Sender<Event>,
    cancel: Arc<AtomicBool>,
    options: OperationOptions,
    language: Option<crate::compat::Language>,
) {
    let mut j = Job {
        events,
        cancel,
        files: 0,
        bytes: 0,
        descriptions: std::collections::BTreeMap::new(),
        transfers: Vec::new(),
        #[cfg(windows)]
        deleted_descriptions: None,
        options,
        language,
        last_copy_progress: None,
        last_progress: None,
        copy_buffer: Vec::new(),
        verify_buffer: Vec::new(),
        skipped_count: 0,
        wsl_single_root_totals: false,
        inventory: None,
        published_inventory: None,
    };
    let result = (|| -> Result<(), String> {
        check_cancel(&j.cancel)?;
        match operation {
            Operation::Copy {
                sources,
                destination,
                move_files,
            } => {
                ensure_plain_path(&destination)?;
                // Preflight before creating ANY destination folders. The
                // previous order created `source/subdir/...` first and only
                // then detected that copying `source` there was recursive.
                // Even a refused copy therefore changed the user's source.
                let destination_absolute = absolute_preflight_path(&destination);
                for source in &sources {
                    j.check()?;
                    if recursive_transfer(source, &destination, destination_absolute.as_deref())? {
                        return Err(Diag::RecursiveTransfer(source, &destination)
                            .render(j.language.as_ref()));
                    }
                }
                fs::create_dir_all(&destination).map_err(|e| e.to_string())?;
                // UNC file enumeration can be slow even for a progress-only
                // count. Let the worker report actual work for WSL transfers.
                let wsl = is_wsl_unc(&destination) || sources.iter().any(|p| is_wsl_unc(p));
                j.wsl_single_root_totals = wsl && sources.len() == 1;
                let totals = if j.options.incremental_progress {
                    j.inventory = Some(WorkInventory::roots(sources.len()));
                    None
                } else if wsl || !direct_progress_roots(&sources, Some(&destination)) {
                    flat_remote_progress_totals(&sources, &j.cancel)
                } else {
                    tree_totals(
                        &sources,
                        &destination,
                        move_files,
                        j.options.use_descriptions,
                        &j.cancel,
                    )
                };
                if let Some((files, bytes)) = totals {
                    let _ = j.events.send(Event::Totals {
                        files: Some(files),
                        bytes: Some(bytes),
                    });
                }
                j.check()?;
                let count = sources.len();
                let source_parent = sources.first().and_then(|s| s.parent());
                let workers = if !move_files && count >= PARALLEL_COPY_MIN {
                    source_parent
                        .filter(|parent| {
                            sources.iter().all(|s| {
                                s.file_name().is_some_and(|name| {
                                    !copy_stage_name(name)
                                        && listing_child_path(parent, name).as_os_str()
                                            == s.as_os_str()
                                })
                            }) && absolute(parent)
                                .ok()
                                .zip(absolute(&destination).ok())
                                .is_some_and(|(a, b)| !same_transfer_path(&a, &b))
                        })
                        .map_or(0, |parent| {
                            parallel_copy_workers(parent, &destination, count)
                        })
                } else {
                    0
                };
                let lease = if workers >= 2 {
                    ParallelCopyLease::acquire()
                } else {
                    None
                };
                let cancel = j.cancel.clone();
                let language = j.language.clone();
                let mut consume =
                    |lanes: Option<&[mpsc::Receiver<Option<PreparedCopy>>]>| -> Result<(), String> {
                        for (index, s) in sources.iter().enumerate() {
                            j.check()?;
                            // C# CanContinueAfterError: asks "continue?" only when sources remain after this one.
                            let boundary = index + 1 < count;
                            let mut ticket = Some(InventoryEntry::Unknown);
                            let mut prepared = lanes
                                .and_then(|lanes| lanes[index % workers].recv().ok().flatten());
                            let result = (|| {
                                let name = s
                                    .file_name()
                                    .ok_or_else(|| Diag::CopyRoot.render(j.language.as_ref()))?;
                                let mut target = destination.join(name);
                                let mut source_absolute = absolute(&s)?;
                                let mut target_absolute = absolute(&target)?;
                                if same_transfer_path(&source_absolute, &target_absolute)
                                    || same_existing_directory(&source_absolute, &target_absolute)
                                {
                                    // A user rename changes the intended target.
                                    drop(prepared.take());
                                    // A move in place has nothing to do.
                                    if move_files {
                                        return Ok(());
                                    }
                                    // Original FUN_004134e0: copying into the same folder finds the destination (itself), so it asks TfFileExists, and for rename (0x10)
                                    // gets a new name from FUN_00411bb4 and copies under it. Fixed: other answers such as overwrite could destroy the source, so they
                                    // skip (the original tries CopyFileW onto itself).
                                    let is_dir = fs::symlink_metadata(&s)
                                        .map(|m| m.is_dir())
                                        .map_err(|e| e.to_string())?;
                                    match j.conflict(&s, &target, false)? {
                                        ConflictChoice::Rename if j.options.prompt_rename => {
                                            match j
                                                .ask_rename(name.to_string_lossy().into_owned())?
                                            {
                                                Some(new)
                                                    if !new.trim().is_empty()
                                                        && !new.contains(['\\', '/'])
                                                        && !new.eq_ignore_ascii_case(
                                                            &name.to_string_lossy(),
                                                        ) =>
                                                {
                                                    target = target.with_file_name(new);
                                                    if fs::symlink_metadata(&target).is_ok() {
                                                        target = available_target(&target, is_dir)?;
                                                    }
                                                }
                                                _ => {
                                                    j.skipped(&s);
                                                    return Ok(());
                                                }
                                            }
                                        }
                                        ConflictChoice::Rename => {
                                            target = available_target(&target, is_dir)?
                                        }
                                        _ => {
                                            j.skipped(&s);
                                            return Ok(());
                                        }
                                    }
                                    // The only path-changing branch is the explicit
                                    // same-folder copy rename. Recompute its target.
                                    source_absolute = absolute(&s)?;
                                    target_absolute = absolute(&target)?;
                                }
                                if inside_absolute(&source_absolute, &target_absolute) {
                                    return Err(Diag::RecursiveItem.render(j.language.as_ref()));
                                }
                                j.copy_prepared_or_serial(
                                    s,
                                    &target,
                                    move_files,
                                    0,
                                    boundary,
                                    &mut ticket,
                                    prepared.take(),
                                )
                                .map(|_| ())
                            })();
                            // No-op and same-folder conflict skips may return before
                            // entering the recursive worker. Resolve exactly once.
                            j.finish_inventory_entry(&mut ticket, result.is_err());
                            if let Err(message) = result {
                                if j.cancel.load(Ordering::Relaxed) {
                                    return Err(message);
                                }
                                j.report(s.to_owned(), message, boundary)?;
                            }
                        }
                        Ok(())
                    };
                if lease.is_some() {
                    let entries: Vec<_> = sources
                        .iter()
                        .map(|s| (s.file_name().unwrap().to_owned(), InventoryEntry::Unknown))
                        .collect();
                    with_copy_pipeline(
                        source_parent.unwrap(),
                        &destination,
                        &entries,
                        workers,
                        PARALLEL_COPY_MAX_FILE,
                        CopyStagePolicy::Selected,
                        &cancel,
                        language.as_ref(),
                        |lanes| consume(Some(lanes)),
                    )?;
                } else {
                    consume(None)?;
                }
                drop(lease);
            }
            Operation::Delete {
                sources,
                recycle: use_bin,
            } => {
                // C# DeleteWithResult: deleted item count (files) = the chosen items for the Recycle Bin, every deleted file and folder for permanent delete.
                // Original GetFileListToWork (FUN_00413ac4, mode 2): the progress window knows the total before the work. NDR counts what it will
                // report as done (chosen items for the Recycle Bin, every file, folder and link otherwise); the original counts files only.
                let local_progress = direct_progress_roots(&sources, None);
                let total = if j.options.incremental_progress {
                    if use_bin {
                        Some(sources.len() as u64)
                    } else if let Some(files) = j.options.delete_files_hint {
                        Some(files)
                    } else {
                        j.inventory = Some(WorkInventory::roots(sources.len()));
                        None
                    }
                } else if use_bin {
                    // The real recycle loop still validates each source.
                    // Do not probe thousands of redirected paths twice.
                    (local_progress && sources.len() <= 128).then(|| {
                        sources
                            .iter()
                            .filter(|p| fs::symlink_metadata(p).is_ok())
                            .count() as u64
                    })
                } else if let Some(files) = j.options.delete_files_hint {
                    Some(files)
                } else if !local_progress {
                    // Protected-item preparation may already have traversed
                    // the tree. Avoid a second provider walk just for totals.
                    flat_remote_progress_totals(&sources, &j.cancel).map(|total| total.0)
                } else {
                    delete_totals(&sources, &[], true, &j.cancel).map(|total| total.0)
                };
                if let Some(files) = total {
                    let _ = j.events.send(Event::Totals {
                        files: Some(files),
                        bytes: None,
                    });
                }
                let count = sources.len();
                let mut bin_session = RecycleSession::default();
                let skipped = DeleteSkipRoots::new(&[]);
                for (index, p) in sources.into_iter().enumerate() {
                    j.check()?;
                    let boundary = index + 1 < count;
                    j.prepare_description_delete(&p);
                    let result = if use_bin {
                        match fs::symlink_metadata(&p) {
                            Ok(_) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                            Err(e) => {
                                j.report(p, e.to_string(), boundary)?;
                                continue;
                            }
                        }
                        // Original LAB_00412308 shows the current item before it is sent.
                        j.progress(&p);
                        recycle(&p, &mut bin_session).map(|_| {
                            j.files += 1;
                            j.progress(&p);
                            Disposition::Deleted
                        })
                    } else {
                        j.delete_filtered(&p, &skipped, 0, boundary)
                    };
                    match result {
                        Ok(Disposition::Deleted) => j.queue_deleted_description(&p),
                        // A child may have failed after earlier children were
                        // removed. The parent still exists: keep its comment.
                        Ok(Disposition::Skipped | Disposition::Failed) => {}
                        Err(message) => {
                            j.flush_deleted_descriptions();
                            if j.cancel.load(Ordering::Relaxed) {
                                return Err(message);
                            }
                            j.report(p, message, boundary)?;
                        }
                    }
                }
            }
            Operation::DeleteSkipping { sources, skipped } => {
                let total = if j.options.incremental_progress {
                    // The protected-item scan has already run. Avoid a
                    // second traversal merely to count deletable items.
                    if let Some(files) = j.options.delete_files_hint {
                        Some(files)
                    } else {
                        j.inventory = Some(WorkInventory::roots(sources.len()));
                        None
                    }
                } else {
                    direct_progress_roots(&sources, None)
                        .then(|| delete_totals(&sources, &skipped, true, &j.cancel))
                        .flatten()
                        .map(|(files, _)| files)
                };
                if let Some(files) = total {
                    let _ = j.events.send(Event::Totals {
                        files: Some(files),
                        bytes: None,
                    });
                }
                let count = sources.len();
                let skipped = DeleteSkipRoots::new(&skipped);
                for (index, p) in sources.into_iter().enumerate() {
                    j.check()?;
                    let boundary = index + 1 < count;
                    j.prepare_description_delete(&p);
                    match j.delete_filtered(&p, &skipped, 0, boundary) {
                        Ok(Disposition::Deleted) => j.queue_deleted_description(&p),
                        Ok(_) => {}
                        Err(message) => {
                            j.flush_deleted_descriptions();
                            if j.cancel.load(Ordering::Relaxed) {
                                return Err(message);
                            }
                            j.report(p, message, boundary)?;
                        }
                    }
                }
            }
            Operation::Shred { sources } => {
                // Original GetFileListToWork mode 2 with flag 0x8: the shred total is the file bytes.
                let totals = if direct_progress_roots(&sources, None) {
                    delete_totals(&sources, &[], false, &j.cancel)
                } else {
                    flat_remote_progress_totals(&sources, &j.cancel)
                };
                if let Some((files, bytes)) = totals {
                    let _ = j.events.send(Event::Totals {
                        files: Some(files),
                        bytes: Some(bytes),
                    });
                }
                for p in sources {
                    check_cancel(&j.cancel)?;
                    if fs::symlink_metadata(&p).is_err() {
                        continue;
                    }
                    match j.shred(&p, 0) {
                        Ok(()) => j.remove_description(&p),
                        Err(message) => {
                            let _ = j.events.send(Event::Error { path: p, message });
                        }
                    }
                }
            }
            Operation::Mkdir { path } => {
                ensure_plain_path(&path)?;
                fs::create_dir(&path).map_err(|e| e.to_string())?;
                j.progress(&path);
            }
            Operation::Rename {
                source,
                destination,
            } => {
                ensure_plain_path(&source)?;
                ensure_plain_path(&destination)?;
                if destination.exists() {
                    return Err("Rename destination already exists".into());
                }
                if inside(&source, &destination)? {
                    return Err("Invalid rename destination".into());
                }
                let description = j.description(&source)?;
                if let Err(original) = rename_new(&source, &destination) {
                    #[cfg(windows)]
                    match crate::wsl_delete::try_transfer(
                        &source,
                        &destination,
                        true,
                        j.options.use_descriptions,
                        &j.cancel,
                        |_| Ok(()),
                    ) {
                        Some(Ok(_)) => {}
                        Some(Err(e)) => return Err(e),
                        None => return Err(original),
                    }
                    #[cfg(not(windows))]
                    return Err(original);
                }
                j.record_description(&source, &destination, description, true);
                j.files += 1;
                j.progress(&destination);
            }
        }
        Ok(())
    })();
    if let Err(message) = result
        && !j.cancel.load(Ordering::Relaxed)
    {
        let _ = j.events.send(Event::Fatal(message));
    }
    // Flush successful deletes even if a later item failed or the user
    // cancelled. Finished never races an unfinished metadata write.
    j.flush_deleted_descriptions();
    j.flush_descriptions();
    if j.skipped_count != 0 {
        let _ = j.events.send(Event::SkippedCount {
            count: j.skipped_count,
        });
    }
    j.publish_inventory();
    let _ = j.events.send(Event::Finished {
        cancelled: j.cancel.load(Ordering::Relaxed),
        files: j.files,
        bytes: j.bytes,
    });
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn listing_reuses_native_name_without_changing_path_or_metadata() {
        use std::os::windows::fs::MetadataExt;
        let root = fixture();
        for name in [
            "ascii.txt",
            "\u{ac00}\u{1f680}.txt",
            "\u{00e9}.log",
            "with spaces.txt",
        ] {
            fs::write(root.join(name), name.as_bytes()).unwrap();
        }
        fs::create_dir(root.join("folder")).unwrap();
        let hidden = root.join("hidden.txt");
        fs::write(&hidden, b"h").unwrap();
        let wide: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(hidden.as_os_str())
            .chain(Some(0))
            .collect();
        assert_ne!(
            unsafe {
                windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(wide.as_ptr(), 0x2)
            },
            0
        );
        for show in [false, true] {
            let listing = list_dir(&root, show).unwrap();
            let expected: Vec<_> = fs::read_dir(&root)
                .unwrap()
                .map(|e| e.unwrap())
                .filter(|e| show || e.metadata().unwrap().file_attributes() & (2 | 4) == 0)
                .collect();
            assert_eq!(listing.len(), expected.len());
            for row in &listing {
                let original = expected.iter().find(|e| e.path() == row.path).unwrap();
                let m = original.metadata().unwrap();
                assert_eq!(row.name, original.file_name().to_string_lossy());
                assert_eq!(row.is_dir, m.is_dir());
                assert_eq!(row.size, if m.is_dir() { 0 } else { m.len() });
                assert_eq!(row.modified, m.modified().ok());
                assert_eq!(row.attributes, m.file_attributes());
                assert_eq!(row.hidden, m.file_attributes() & 2 != 0);
            }
        }
        fs::remove_dir_all(root).unwrap();
    }
    pub(super) fn fixture() -> PathBuf {
        use std::sync::atomic::AtomicU64;
        static FIXTURE_ID: AtomicU64 = AtomicU64::new(0);
        let timestamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        loop {
            let id = FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("ndr-core-{}-{timestamp}-{id}", std::process::id()));
            // create_dir is exclusive. Do not silently reuse a folder left
            // by another concurrent test or a previously terminated process.
            match fs::create_dir(&p) {
                Ok(()) => return p,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("could not create isolated fixture {p:?}: {e}"),
            }
        }
    }
    #[test]
    fn simultaneous_test_fixtures_never_share_a_directory() {
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let workers: Vec<_> = (0..16)
            .map(|id| {
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    let root = fixture();
                    fs::write(root.join("owner.txt"), id.to_string()).unwrap();
                    (root, id)
                })
            })
            .collect();
        let roots: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        let unique: std::collections::HashSet<_> = roots.iter().map(|(root, _)| root).collect();
        assert_eq!(unique.len(), roots.len());
        for (root, id) in roots {
            assert_eq!(
                fs::read_to_string(root.join("owner.txt")).unwrap(),
                id.to_string()
            );
            fs::remove_dir_all(root).unwrap();
        }
    }
    #[test]
    fn description_index_matches_the_sorted_case_insensitive_legacy_lookup() {
        let mut originals = std::collections::BTreeMap::new();
        for (name, value) in [
            ("README.TXT", "first sorted spelling"),
            ("readme.txt", "later spelling"),
            ("한글_문서.TXT", "한글 설명"),
            ("Straße.txt", "German"),
            ("İstanbul.TXT", "Turkish"),
            ("empty_note.txt", ""),
        ] {
            originals.insert(name.to_owned(), value.to_owned());
        }
        let indexed = index_descriptions(originals.clone());
        for name in [
            "Readme.TXT",
            "readme.txt",
            "한글_문서.txt",
            "straße.TXT",
            "İstanbul.txt",
            "empty_note.txt",
            "not-listed.txt",
        ] {
            let expected = originals
                .iter()
                .find(|(source, _)| source.to_lowercase() == name.to_lowercase())
                .map(|(_, note)| note);
            assert_eq!(
                indexed.get(&name.to_lowercase()),
                expected,
                "lookup changed for {name}"
            );
        }
        assert_eq!(
            indexed.get("readme.txt").map(String::as_str),
            Some("first sorted spelling")
        );
    }

    /// Benchmarks the comment lookup algorithm only, without disk caching.
    #[test]
    #[ignore = "run explicitly in Release to measure description lookup CPU"]
    fn benchmark_many_description_lookups_against_the_old_linear_scan() {
        let source: std::collections::BTreeMap<String, String> = (0..4_000usize)
            .map(|i| {
                (
                    format!("한글파일_{i:05}_WithDescription.TXT"),
                    format!("설명 {i}"),
                )
            })
            .collect();
        let names: Vec<_> = (0..4_000usize)
            .step_by(2)
            .map(|i| format!("한글파일_{i:05}_withdescription.txt"))
            .collect();
        let start = Instant::now();
        let old_results: Vec<_> = names
            .iter()
            .map(|name| {
                source
                    .iter()
                    .find(|(candidate, _)| candidate.to_lowercase() == name.to_lowercase())
                    .map(|(_, note)| note.clone())
            })
            .collect();
        let old_elapsed = start.elapsed();
        let start = Instant::now();
        let index = index_descriptions(source);
        let new_results: Vec<_> = names
            .iter()
            .map(|name| index.get(&name.to_lowercase()).cloned())
            .collect();
        let indexed_elapsed = start.elapsed();
        assert_eq!(new_results, old_results);
        println!(
            "description_lookup entries=4000 queries={} legacy_ms={:.3} indexed_ms={:.3} speedup={:.2}x",
            names.len(),
            old_elapsed.as_secs_f64() * 1000.0,
            indexed_elapsed.as_secs_f64() * 1000.0,
            old_elapsed.as_secs_f64() / indexed_elapsed.as_secs_f64(),
        );
    }

    #[test]
    fn copying_many_files_preserves_all_descriptions_bytes_and_source() {
        let root = fixture();
        let source = root.join("source");
        let destination = root.join("destination");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&destination).unwrap();
        let mut descriptions = String::new();
        for number in 0..240u32 {
            let name = format!("파일_{number:04}_DATA.txt");
            let note = format!("설명_{number:04}_metadata");
            descriptions.push_str(&format!("{name}={note}\r\n"));
            let bytes: Vec<u8> = (0..1536)
                .map(|offset| (number as usize + offset) as u8)
                .collect();
            fs::write(source.join(&name), &bytes).unwrap();
        }
        let mut encoded = vec![0xff, 0xfe];
        encoded.extend(descriptions.encode_utf16().flat_map(u16::to_le_bytes));
        fs::write(source.join("descript.dat"), encoded).unwrap();
        let original = compat::read_descriptions(&source, true).unwrap();
        assert_eq!(original.len(), 240);

        let events = run_events(Operation::Copy {
            sources: vec![source.clone()],
            destination: destination.clone(),
            move_files: false,
        });
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Error { .. } | Event::Fatal(_))),
            "batch copy failed: {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::Finished {
                    cancelled: false,
                    files: 240,
                    bytes: 368640,
                }
            )),
            "unexpected copy totals: {events:?}"
        );
        let copied = destination.join("source");
        let transferred = compat::read_descriptions(&copied, true).unwrap();
        assert_eq!(transferred, original);
        for number in 0..240u32 {
            let file = format!("파일_{number:04}_DATA.txt");
            assert_eq!(
                fs::read(source.join(&file)).unwrap(),
                fs::read(copied.join(&file)).unwrap(),
                "content differs for {file}"
            );
        }
        assert!(
            !fs::read_dir(&copied).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".ndr-copy-")
            }),
            "atomic copy staging must be cleaned"
        );
        assert_eq!(
            compat::read_descriptions(&source, true).unwrap(),
            original,
            "source description was changed by a copy"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// An opt-in end-to-end copy benchmark: includes conflict-safe staging,
    /// Win32 path validation, progress accounting and metadata preservation.
    /// Only writes inside its uniquely named temporary fixture.
    #[test]
    #[ignore = "isolated disk copy throughput measurement; run explicitly in Release"]
    fn benchmark_real_copy_large_file_and_many_small_files() {
        use sha2::{Digest, Sha256};
        use std::io::Write;

        fn digest(path: &Path) -> [u8; 32] {
            let mut file = fs::File::open(path).unwrap();
            let mut hasher = Sha256::new();
            let mut bytes = [0; 65536];
            loop {
                let n = file.read(&mut bytes).unwrap();
                if n == 0 {
                    break;
                }
                hasher.update(&bytes[..n]);
            }
            hasher.finalize().into()
        }
        fn copy_timed(sources: Vec<PathBuf>, target: PathBuf) -> (Duration, Vec<Event>) {
            let (tx, rx) = mpsc::channel();
            let started = Instant::now();
            run_with_options(
                Operation::Copy {
                    sources,
                    destination: target,
                    move_files: false,
                },
                tx,
                Arc::new(AtomicBool::new(false)),
                OperationOptions {
                    use_descriptions: false,
                    ..Default::default()
                },
            );
            (started.elapsed(), rx.into_iter().collect())
        }

        let root = fixture();
        let large_source = root.join("large-source.bin");
        let mut file = fs::File::create(&large_source).unwrap();
        let pattern: Vec<u8> = (0..1024 * 1024)
            .map(|i| ((i * 73 + 31) % 251) as u8)
            .collect();
        for _ in 0..64 {
            file.write_all(&pattern).unwrap();
        }
        drop(file);
        let large_dest = root.join("large-dest");
        let (elapsed, events) = copy_timed(vec![large_source.clone()], large_dest.clone());
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Fatal(_) | Event::Error { .. })),
            "{events:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Finished {
                cancelled: false,
                files: 1,
                bytes: 67108864,
            }
        )));
        assert_eq!(
            digest(&large_source),
            digest(&large_dest.join("large-source.bin"))
        );
        println!(
            "REAL_COPY_LARGE bytes=67108864 durationMs={:.3} MiBps={:.2} sha256=match",
            elapsed.as_secs_f64() * 1000.0,
            64.0 / elapsed.as_secs_f64(),
        );

        let small_source = root.join("small-source");
        let small_dest = root.join("small-dest");
        fs::create_dir(&small_source).unwrap();
        let sources: Vec<_> = (0..800)
            .map(|number| {
                let path = small_source.join(format!("sample_{number:04}.bin"));
                fs::write(&path, &pattern[..2048]).unwrap();
                path
            })
            .collect();
        let (elapsed, events) = copy_timed(sources.clone(), small_dest.clone());
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Fatal(_) | Event::Error { .. })),
            "{events:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Finished {
                cancelled: false,
                files: 800,
                bytes: 1638400,
            }
        )));
        for source in &sources {
            assert_eq!(
                digest(source),
                digest(&small_dest.join(source.file_name().unwrap()))
            );
        }
        println!(
            "REAL_COPY_SMALL files=800 bytes=1638400 durationMs={:.3} filesPerSec={:.2} sha256=match",
            elapsed.as_secs_f64() * 1000.0,
            800.0 / elapsed.as_secs_f64(),
        );
        // Exercise the real movement, deletion and ZIP paths with owned
        // files after measuring ordinary copy. Keep fixture setup/verification
        // outside the measured durations.
        fn perform(operation: Operation) -> Duration {
            let (tx, rx) = mpsc::channel();
            let started = Instant::now();
            run_with_options(
                operation,
                tx,
                Arc::new(AtomicBool::new(false)),
                OperationOptions {
                    use_descriptions: false,
                    ..Default::default()
                },
            );
            let elapsed = started.elapsed();
            let events: Vec<_> = rx.into_iter().collect();
            assert!(
                !events.iter().any(|event| matches!(
                    event,
                    Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
                )),
                "{events:?}"
            );
            assert!(events.iter().any(|event| matches!(
                event,
                Event::Finished {
                    cancelled: false,
                    ..
                }
            )));
            elapsed
        }
        let moved = root.join("moved");
        let elapsed = perform(Operation::Copy {
            sources: vec![small_source.clone()],
            destination: moved.clone(),
            move_files: true,
        });
        assert!(!small_source.exists());
        let moved = moved.join("small-source");
        assert_eq!(fs::read_dir(&moved).unwrap().count(), sources.len());
        for source in &sources {
            let name = source.file_name().unwrap();
            assert_eq!(digest(&moved.join(name)), digest(&small_dest.join(name)));
        }
        println!(
            "REAL_MOVE files=800 durationMs={:.3} sha256=match",
            elapsed.as_secs_f64() * 1000.0
        );

        let archive = root.join("roundtrip.zip");
        let extraction = root.join("extract");
        let cancel = AtomicBool::new(false);
        let options = crate::commands::ArchiveOptions {
            extension: "zip".into(),
            level: 5,
            password: String::new(),
            volume_bytes: None,
            recursive: true,
            append: false,
        };
        let started = Instant::now();
        crate::archive::create_configured(
            std::slice::from_ref(&moved),
            &archive,
            &options,
            &cancel,
        )
        .unwrap();
        let pack = started.elapsed();
        let started = Instant::now();
        crate::archive::extract(&archive, &extraction, None, &cancel).unwrap();
        let unpack = started.elapsed();
        for source in &sources {
            let name = source.file_name().unwrap();
            assert_eq!(
                digest(&moved.join(name)),
                digest(&extraction.join("small-source").join(name))
            );
        }
        println!(
            "REAL_ZIP files=800 createMs={:.3} extractMs={:.3} sha256=match",
            pack.as_secs_f64() * 1000.0,
            unpack.as_secs_f64() * 1000.0
        );

        let elapsed = perform(Operation::Delete {
            sources: vec![moved.clone()],
            recycle: false,
        });
        assert!(!moved.exists());
        assert_eq!(fs::read_dir(&small_dest).unwrap().count(), sources.len());
        println!(
            "REAL_DELETE files=800 durationMs={:.3} sibling=preserved",
            elapsed.as_secs_f64() * 1000.0
        );
        assert_eq!(
            digest(&large_source),
            digest(&large_dest.join("large-source.bin"))
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "explicit 1 GiB local disk regression; owned temporary data only"]
    fn batch90_large_copy_integrity_and_pre_cancel() {
        use sha2::{Digest, Sha256};
        use std::io::Write;
        const BYTES: u64 = 1024 * 1024 * 1024;
        let root = fixture();
        let source = root.join("large.bin");
        let mut file = fs::File::create(&source).unwrap();
        let mut block: Vec<u8> = (0..1024 * 1024)
            .map(|i| ((i * 73 + 31) % 251) as u8)
            .collect();
        let mut expected = Sha256::new();
        for i in 0..1024u64 {
            block[..8].copy_from_slice(&i.to_le_bytes());
            file.write_all(&block).unwrap();
            expected.update(&block);
        }
        file.sync_all().unwrap();
        drop(file);
        let target = root.join("destination");
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        run_with_options(
            Operation::Copy {
                sources: vec![source.clone()],
                destination: target.clone(),
                move_files: false,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
            OperationOptions {
                use_descriptions: false,
                ..Default::default()
            },
        );
        let elapsed = started.elapsed();
        let events: Vec<_> = rx.into_iter().collect();
        assert!(!events.iter().any(|event| matches!(
            event,
            Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Finished {
                cancelled: false,
                files: 1,
                bytes: BYTES
            }
        )));
        let mut actual = Sha256::new();
        let mut file = fs::File::open(target.join("large.bin")).unwrap();
        loop {
            let n = file.read(&mut block).unwrap();
            if n == 0 {
                break;
            }
            actual.update(&block[..n]);
        }
        assert_eq!(actual.finalize(), expected.finalize());
        assert_eq!(fs::metadata(&source).unwrap().len(), BYTES);
        let cancelled = root.join("cancelled");
        let (tx, rx) = mpsc::channel();
        run_with_options(
            Operation::Copy {
                sources: vec![source.clone()],
                destination: cancelled.clone(),
                move_files: true,
            },
            tx,
            Arc::new(AtomicBool::new(true)),
            OperationOptions {
                use_descriptions: false,
                ..Default::default()
            },
        );
        let events: Vec<_> = rx.into_iter().collect();
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Finished {
                cancelled: true,
                ..
            }
        )));
        assert!(source.is_file() && !cancelled.join("large.bin").exists());
        drop(file);
        eprintln!(
            "BATCH90 1GiB copy duration_ms={:.3} sha256=match pre_cancel_move=preserved",
            elapsed.as_secs_f64() * 1000.0
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// Original GetFileListToWork (FUN_00413ac4) + FUN_004138d4: the totals of a folder copy are known before the first file.

    #[test]
    fn batch361_recursive_preflight_matches_legacy_with_absolute_and_relative_paths() {
        let root = fixture();
        let source = root.join("source");
        fs::create_dir(&source).unwrap();
        let file = source.join("data.bin");
        fs::write(&file, b"data").unwrap();
        for source in [
            &source,
            &file,
            &root.join("missing"),
            &root.join("source/../source"),
            &PathBuf::from("."),
        ] {
            for destination in [
                &root.join("other"),
                &root.join("source/child"),
                &root.join("source"),
                &PathBuf::from("."),
            ] {
                let legacy = fs::symlink_metadata(source).is_ok_and(|meta| meta.is_dir())
                    && inside(source, destination).unwrap();
                assert_eq!(
                    recursive_transfer(
                        source,
                        destination,
                        absolute_preflight_path(destination).as_deref()
                    )
                    .unwrap(),
                    legacy
                );
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn batch364_verified_move_handle_deletes_only_opened_link_and_keeps_locked_source() {
        let root = fixture();
        let source = root.join("source.bin");
        let alias = root.join("hardlink.bin");
        let target = root.join("target.bin");
        let replaced = root.join("renamed.bin");
        fs::write(&source, b"verified data").unwrap();
        fs::hard_link(&source, &alias).unwrap();
        let (mut input, right) = open_transfer_source(&source, 13, true).unwrap();
        assert!(right.is_ok());
        assert!(rename_new(&source, &replaced).is_err());
        assert!(fs::remove_file(&source).is_err());
        let mut data = Vec::new();
        input.read_to_end(&mut data).unwrap();
        fs::write(&target, &data).unwrap();
        finish_transfer_source(input, &source, right).unwrap();
        assert!(!source.exists());
        assert_eq!(fs::read(&alias).unwrap(), b"verified data");
        assert_eq!(fs::read(&target).unwrap(), b"verified data");
        fs::write(&source, b"locked reader").unwrap();
        let reader = open_read(&source).unwrap();
        let (input, right) = open_transfer_source(&source, 13, true).unwrap();
        assert!(right.is_err());
        assert!(finish_transfer_source(input, &source, right).is_err());
        drop(reader);
        assert_eq!(fs::read(&source).unwrap(), b"locked reader");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn batch364_overwrite_move_commits_data_then_removes_only_source_link() {
        let root = fixture();
        fs::create_dir(root.join("in")).unwrap();
        fs::create_dir(root.join("out")).unwrap();
        let source = root.join("in/a");
        let alias = root.join("in/alias");
        fs::write(&source, b"new content").unwrap();
        fs::hard_link(&source, &alias).unwrap();
        fs::write(root.join("out/a"), b"old destination").unwrap();
        let events = copy(&root, true, false, ConflictChoice::Overwrite);
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
            )),
            "{events:?}"
        );
        assert!(!source.exists());
        assert_eq!(fs::read(&alias).unwrap(), b"new content");
        assert_eq!(fs::read(root.join("out/a")).unwrap(), b"new content");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn batch364_resume_move_preserves_hardlink_and_rejects_mismatching_prefix() {
        let root = fixture();
        fs::create_dir(root.join("in")).unwrap();
        fs::create_dir(root.join("out")).unwrap();
        let source = root.join("in/a");
        let alias = root.join("in/alias");
        let target = root.join("out/a");
        fs::write(&source, b"abcdefgh").unwrap();
        fs::hard_link(&source, &alias).unwrap();
        fs::write(&target, b"wrong").unwrap();
        let mut permissions = fs::metadata(&target).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&target, permissions).unwrap();
        let events = copy(&root, true, false, ConflictChoice::Resume);
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
        )));
        assert_eq!(fs::read(&source).unwrap(), b"abcdefgh");
        assert_eq!(fs::read(&target).unwrap(), b"wrong");
        assert!(fs::metadata(&target).unwrap().permissions().readonly());
        clear_read_only(&target, &fs::metadata(&target).unwrap());
        fs::write(&target, b"abcd").unwrap();
        let events = copy(&root, true, false, ConflictChoice::Resume);
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
            )),
            "{events:?}"
        );
        assert!(!source.exists());
        assert_eq!(fs::read(&alias).unwrap(), b"abcdefgh");
        assert_eq!(fs::read(&target).unwrap(), b"abcdefgh");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn resume_write_open_failure_retains_readonly_destination() {
        for moving in [false, true] {
            let root = fixture();
            fs::create_dir(root.join("in")).unwrap();
            fs::create_dir(root.join("out")).unwrap();
            let source = root.join("in/a");
            let target = root.join("out/a");
            fs::write(&source, b"abcdefgh").unwrap();
            fs::write(&target, b"abcd").unwrap();
            let mut permissions = fs::metadata(&target).unwrap().permissions();
            permissions.set_readonly(true);
            fs::set_permissions(&target, permissions).unwrap();
            // Attribute writes remain possible, but reopening for content
            // writes must fail while this real Windows reader is held.
            let reader = open_read(&target).unwrap();
            let events = copy(&root, moving, false, ConflictChoice::Resume);
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
                )),
                "{events:?}"
            );
            assert_eq!(fs::read(&source).unwrap(), b"abcdefgh");
            assert_eq!(fs::read(&target).unwrap(), b"abcd");
            assert!(fs::metadata(&target).unwrap().permissions().readonly());
            drop(reader);
            clear_read_only(&target, &fs::metadata(&target).unwrap());
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn resume_handle_keeps_verified_prefix_locked_through_append() {
        let root = fixture();
        let target = root.join("part.bin");
        fs::write(&target, b"abcd").unwrap();
        let (mut output, original) = open_resume_target(&target).unwrap();
        let mut prefix = [0u8; 4];
        output.read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix, b"abcd");
        assert!(OpenOptions::new().write(true).open(&target).is_err());
        assert!(rename_new(&target, &root.join("replaced.bin")).is_err());
        assert!(fs::remove_file(&target).is_err());
        output.write_all(b"efgh").unwrap();
        output.sync_all().unwrap();
        output.set_permissions(original).unwrap();
        drop(output);
        assert_eq!(fs::read(&target).unwrap(), b"abcdefgh");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn directory_stage_collision_preserves_existing_tree() {
        let root = fixture();
        let existing = root.join("existing-stage");
        fs::create_dir(&existing).unwrap();
        fs::write(existing.join("original"), b"other writer's data").unwrap();
        assert!(DirectoryStage::create(existing.clone()).is_err());
        assert_eq!(
            fs::read(existing.join("original")).unwrap(),
            b"other writer's data"
        );
        let owned_path = {
            let owned = DirectoryStage::unique(&root, "replace-stage-test").unwrap();
            fs::create_dir(owned.path.join("data")).unwrap();
            fs::write(owned.path.join("data/partial"), b"uncommitted").unwrap();
            owned.path.clone()
        };
        assert!(!owned_path.exists(), "an owned partial stage is cleaned");
        assert_eq!(
            fs::read(existing.join("original")).unwrap(),
            b"other writer's data",
            "cleanup cannot claim a preexisting directory"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recursive_copy_and_move_are_rejected_before_creating_destination_folders() {
        let root = fixture();
        let source = root.join("source");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::write(source.join("nested/data.txt"), b"source remains intact").unwrap();
        for moving in [false, true] {
            let forbidden = source.join("nested/new/copies");
            assert!(!forbidden.exists());
            let events = run_events(Operation::Copy {
                sources: vec![source.clone()],
                destination: forbidden.clone(),
                move_files: moving,
            });
            assert!(
                events.iter().any(
                    |event| matches!(event, Event::Fatal(message) if message.contains("inside it"))
                ),
                "a recursive copy/move must be refused: {events:?}"
            );
            assert!(
                !forbidden.exists(),
                "refused operation must not create even an empty destination folder"
            );
            assert!(
                !source.join("nested/new").exists(),
                "refused operation must not create any parent directories"
            );
            assert_eq!(
                fs::read(source.join("nested/data.txt")).unwrap(),
                b"source remains intact"
            );
        }
        let safe_destination = root.join("destination");
        let events = run_events(Operation::Copy {
            sources: vec![source.clone()],
            destination: safe_destination.clone(),
            move_files: false,
        });
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::Fatal(..) | Event::Error { .. })),
            "normal copy must still work: {events:?}"
        );
        assert_eq!(
            fs::read(safe_destination.join("source/nested/data.txt")).unwrap(),
            b"source remains intact"
        );
        fs::remove_dir_all(root).unwrap();
    }

    // Preflight totals are advisory: a slow/redirected provider may skip
    // the entire estimate. If emitted, the one exact total must precede
    // all actual progress. Final accounting is always mandatory.
    fn assert_optional_preflight_totals(events: &[Event], files: u64, bytes: u64) {
        let first_progress = events
            .iter()
            .position(|e| matches!(e, Event::Progress { .. }))
            .expect("actual progress");
        let mut seen = false;
        for (index, event) in events.iter().enumerate() {
            if let Event::Totals {
                files: counted,
                bytes: size,
            } = event
            {
                assert!(!seen, "duplicate preflight totals");
                assert!(index < first_progress, "totals must precede work");
                assert_eq!(
                    (*counted, *size),
                    (Some(files), Some(bytes)),
                    "inaccurate preflight total"
                );
                seen = true;
            }
        }
    }

    /// Original GetFileListToWork (FUN_00413ac4) + FUN_004138d4: when the bounded scan completes, totals precede the first file.
    /// A move inside the same drive whose destination name is free counts as one item (renamed as a whole).
    #[test]
    fn replacement_sidecars_do_not_publish_incorrect_fixed_move_totals() {
        let p = fixture();
        let source = p.join("source");
        let destination = p.join("out");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::create_dir_all(destination.join("source")).unwrap();
        fs::write(source.join("data"), b"abc").unwrap();
        fs::write(source.join("nested/descript.ion"), b"raw sidecar").unwrap();
        let cancel = AtomicBool::new(false);
        let ample = || Instant::now() + Duration::from_secs(30);
        assert_eq!(
            tree_totals_before(
                std::slice::from_ref(&source),
                &destination,
                true,
                true,
                &cancel,
                ample()
            ),
            None
        );
        assert_eq!(
            tree_totals_before(
                std::slice::from_ref(&source),
                &destination,
                false,
                true,
                &cancel,
                ample()
            ),
            Some((1, 3))
        );
        assert_eq!(
            tree_totals_before(&[source], &destination, true, false, &cancel, ample()),
            Some((2, 14))
        );
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn copy_reports_tree_totals_before_the_first_file() {
        let p = fixture();
        fs::create_dir_all(p.join("in/a/sub")).unwrap();
        fs::write(p.join("in/a/x.txt"), [0u8; 5]).unwrap();
        fs::write(p.join("in/a/sub/y.txt"), [0u8; 7]).unwrap();
        let cancel = AtomicBool::new(false);
        let source = [p.join("in/a")];
        let destination = p.join("out");
        // Exercise the actual bounded scanner with a generous deadline,
        // independently of runner scheduling and disk classification.
        let ample = || Instant::now() + Duration::from_secs(30);
        assert_eq!(
            tree_totals_before(&source, &destination, false, false, &cancel, ample()),
            Some((2, 12))
        );
        assert_eq!(
            tree_totals_before(&source, &destination, false, false, &cancel, Instant::now()),
            None
        );
        let events = copy(&p, false, false, ConflictChoice::Overwrite);
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
            )),
            "{events:?}"
        );
        assert_optional_preflight_totals(&events, 2, 12);
        assert!(matches!(
            events.last(),
            Some(Event::Finished {
                cancelled: false,
                files: 2,
                bytes: 12
            })
        ));
        assert_eq!(fs::read(p.join("out/a/x.txt")).unwrap(), [0u8; 5]);
        assert_eq!(fs::read(p.join("out/a/sub/y.txt")).unwrap(), [0u8; 7]);
        assert_eq!(
            tree_totals_before(
                &[p.join("out/a")],
                &p.join("other"),
                true,
                false,
                &cancel,
                ample()
            ),
            Some((1, 0)),
            "a same-drive move renames the folder"
        );
        assert_eq!(
            tree_totals_before(
                &[p.join("out/a")],
                &p.join("in"),
                true,
                false,
                &cancel,
                ample()
            ),
            Some((2, 12)),
            "the destination name exists, so its files are moved one by one"
        );
        fs::remove_dir_all(&p).unwrap();
    }

    #[test]
    fn large_selection_starts_without_partial_totals_and_throttles_progress() {
        let root = fixture();
        let source = root.join("source");
        fs::create_dir(&source).unwrap();
        let sources: Vec<_> = (0..64)
            .map(|index| {
                let path = source.join(format!("{index}.txt"));
                fs::write(&path, b"data").unwrap();
                path
            })
            .collect();
        let many: Vec<_> = sources.iter().cloned().cycle().take(2049).collect();
        let destination = root.join("destination");
        assert_eq!(
            tree_totals(&many, &destination, false, false, &AtomicBool::new(false)),
            None
        );

        let start = Instant::now();
        let events = run_events(Operation::Copy {
            sources,
            destination: destination.clone(),
            move_files: false,
        });
        let limit = start.elapsed().as_millis() / 40 + 1;
        let count = events
            .iter()
            .filter(|event| matches!(event, Event::Progress { .. }))
            .count();
        assert!(
            (1..=limit).contains(&(count as u128)),
            "{count} updates in {:?}",
            start.elapsed()
        );
        assert_eq!(
            count,
            events
                .iter()
                .filter(|event| matches!(event, Event::Target { .. }))
                .count()
        );
        assert!(matches!(
            events.last(),
            Some(Event::Finished {
                cancelled: false,
                files: 64,
                bytes: 256
            })
        ));
        assert_eq!(fs::read_dir(destination).unwrap().count(), 64);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn parallel_stages_are_private_until_publication_and_clean_on_cancel() {
        let root = fixture();
        let source = root.join("parallel-source");
        let destination = root.join("parallel-target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&destination).unwrap();
        let mut entries = Vec::new();
        for i in 0..32 {
            let name = format!("item-{i:02}.bin");
            fs::write(source.join(&name), vec![i as u8; 2048]).unwrap();
            entries.push((std::ffi::OsString::from(name), InventoryEntry::File(2048)));
        }
        // An existing target must not enter speculative staging.
        fs::write(destination.join(&entries[0].0), b"existing").unwrap();
        let cancel = AtomicBool::new(false);
        let mut prepared = with_copy_pipeline(
            &source,
            &destination,
            &entries,
            4,
            PARALLEL_COPY_MAX_FILE,
            CopyStagePolicy::Selected,
            &cancel,
            None,
            |lanes| {
                (0..entries.len())
                    .map(|i| lanes[i % 4].recv().ok().flatten())
                    .collect::<Vec<_>>()
            },
        );
        assert!(prepared[0].is_none());
        assert_eq!(prepared.iter().flatten().count(), 31);
        for (i, ((name, _), pending)) in entries.iter().zip(&prepared).enumerate().skip(1) {
            assert!(!destination.join(name).exists());
            let pending = pending.as_ref().unwrap();
            assert_eq!(fs::read(&pending.stage.path).unwrap(), vec![i as u8; 2048]);
        }
        // Even a target that appeared AFTER preparation is not overwritten.
        let conflict = destination.join(&entries[1].0);
        fs::write(&conflict, b"late collision").unwrap();
        let mut staged = prepared[1].take().unwrap();
        assert!(fs::rename(&staged.stage.path, destination.join("unwanted-rename")).is_err());
        staged.stage.close();
        assert!(commit_file(&staged.stage.path, &conflict, false).is_err());
        drop(staged);
        assert_eq!(fs::read(&conflict).unwrap(), b"late collision");
        cancel.store(true, Ordering::Relaxed);
        with_copy_pipeline(
            &source,
            &destination,
            &entries,
            4,
            PARALLEL_COPY_MAX_FILE,
            CopyStagePolicy::Selected,
            &cancel,
            None,
            |lanes| {
                assert!(lanes.iter().all(|lane| lane.recv().is_err()));
            },
        );
        drop(prepared);
        cancel.store(false, Ordering::Relaxed);
        with_copy_pipeline(
            &source,
            &destination,
            &entries,
            4,
            PARALLEL_COPY_MAX_FILE,
            CopyStagePolicy::Selected,
            &cancel,
            None,
            |lanes| {
                let _ = lanes[0].recv();
                // Stop without consuming the remaining results. Closing
                // the receivers must unblock every producer and clean stages.
            },
        );
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 2);
        for (i, (name, _)) in entries.iter().enumerate() {
            assert_eq!(fs::read(source.join(name)).unwrap(), vec![i as u8; 2048]);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "owned fixed-drive 800-file fresh folder copy A/B, including actual commits"]
    fn bounded_parallel_copy_real_ab_benchmark() {
        let root = fixture();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let source = root.join("payload");
        fs::create_dir(&source).unwrap();
        assert!(fixed_local_copy_path(&source));
        let count = 800u64;
        for i in 0..count {
            let mut data = vec![0x61; 2048];
            data[..8].copy_from_slice(&i.to_le_bytes());
            fs::write(source.join(format!("item-{i:04}.bin")), data).unwrap();
        }
        for selected in [false, true] {
            let mut times = [Vec::new(), Vec::new()];
            let sources: Vec<PathBuf> = if selected {
                (0..count)
                    .map(|i| source.join(format!("item-{i:04}.bin")))
                    .collect()
            } else {
                vec![source.clone()]
            };
            for round in 0..3 {
                for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let target = root.join(format!("round-{round}-{mode}"));
                    FORCE_SERIAL_COPY.with(|f| f.set(mode == 0));
                    PARALLEL_COPY_PREPARED.with(|n| n.set(0));
                    let (tx, rx) = mpsc::channel();
                    let start = Instant::now();
                    run_with_options(
                        Operation::Copy {
                            sources: sources.clone(),
                            destination: target.clone(),
                            move_files: false,
                        },
                        tx,
                        Arc::new(AtomicBool::new(false)),
                        OperationOptions {
                            use_descriptions: false,
                            incremental_progress: true,
                            ..Default::default()
                        },
                    );
                    let ms = start.elapsed().as_secs_f64() * 1000.;
                    FORCE_SERIAL_COPY.with(|f| f.set(false));
                    let staged = PARALLEL_COPY_PREPARED.with(|n| n.get());
                    if mode == 0 {
                        assert_eq!(staged, 0);
                    } else {
                        assert_eq!(staged, count as usize);
                    }
                    let events: Vec<_> = rx.into_iter().collect();
                    assert!(!events.iter().any(|e| matches!(
                        e,
                        Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
                    )));
                    assert!(
                        matches!(events.last(),Some(Event::Finished{cancelled:false,files,bytes}) if *files==count && *bytes==count*2048)
                    );
                    let inventory = events
                        .iter()
                        .rev()
                        .find_map(|e| match e {
                            Event::Inventory(i) => Some(i),
                            _ => None,
                        })
                        .unwrap();
                    assert!(inventory.complete());
                    assert_eq!((inventory.files, inventory.bytes), (count, count * 2048));
                    let output = if selected {
                        target.clone()
                    } else {
                        target.join("payload")
                    };
                    assert_eq!(fs::read_dir(&output).unwrap().count(), count as usize);
                    for i in 0..count {
                        let name = format!("item-{i:04}.bin");
                        assert_eq!(
                            fs::read(source.join(&name)).unwrap(),
                            fs::read(output.join(name)).unwrap()
                        );
                    }
                    println!(
                        "PARALLEL_COPY_AB selected={selected} round={round} mode={mode} files={count} staged={staged} ms={ms:.3}"
                    );
                    times[mode].push(ms);
                    fs::remove_dir_all(target).unwrap();
                }
            }
            for group in &mut times {
                group.sort_by(f64::total_cmp);
            }
            println!(
                "PARALLEL_COPY_MEDIAN selected={selected} serial_ms={:.3} parallel_ms={:.3}",
                times[0][1], times[1][1]
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn pinned_copy_metadata_preserves_raw_times_and_attributes() {
        use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
        use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
        let root = fixture();
        let source = root.join("source");
        let target = root.join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        let cancel = AtomicBool::new(false);
        let mut scratch = Vec::new();
        for (i, attributes) in [0x80u32, 0x20, 0x22, 0x24, 0x21, 0x27, 0x01]
            .into_iter()
            .enumerate()
        {
            let p = source.join(format!("file-{i}"));
            fs::write(&p, b"test metadata").unwrap();
            let file = OpenOptions::new().write(true).open(&p).unwrap();
            let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000 + i as u64);
            file.set_times(
                fs::FileTimes::new()
                    .set_modified(t)
                    .set_accessed(t + Duration::from_secs(42)),
            )
            .unwrap();
            drop(file);
            let wide: Vec<_> = p.as_os_str().encode_wide().chain(Some(0)).collect();
            assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), attributes) }, 0);
            let meta = fs::symlink_metadata(&p).unwrap();
            for clear in [false, true] {
                let mut a = prepare_regular_copy(
                    &p,
                    &target.join("legacy"),
                    &meta,
                    false,
                    clear,
                    CopyStagePolicy::Selected,
                    &mut scratch,
                    &cancel,
                    None,
                    |_| {},
                )
                .unwrap();
                let mut b = prepare_regular_copy(
                    &p,
                    &target.join("combined"),
                    &meta,
                    false,
                    clear,
                    CopyStagePolicy::Directory,
                    &mut scratch,
                    &cancel,
                    None,
                    |_| {},
                )
                .unwrap();
                a.stage.close();
                b.stage.close();
                let read = |s: &PreparedCopy| {
                    let m = fs::symlink_metadata(&s.stage.path).unwrap();
                    (
                        m.creation_time(),
                        m.last_access_time(),
                        m.last_write_time(),
                        m.file_attributes(),
                        m.len(),
                    )
                };
                assert_eq!(read(&a), read(&b), "attrs={attributes:#x} clear={clear}");
                assert_eq!(
                    fs::read(&a.stage.path).unwrap(),
                    fs::read(&b.stage.path).unwrap()
                );
                drop(a);
                drop(b);
                assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
            }
            clear_read_only(&p, &meta);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "owned actual file copy metadata A/B"]
    fn bulk_copy_metadata_ab_benchmark() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
                LEGACY_COPY_METADATA.store(false, Ordering::Relaxed);
            }
        }
        let root = fixture();
        let _cleanup = Cleanup(root.clone());
        let source = root.join("metadata-payload");
        fs::create_dir(&source).unwrap();
        assert!(fixed_local_copy_path(&source));
        let count = 600usize;
        let paths: Vec<_> = (0..count)
            .map(|i| {
                let path = source.join(format!("item-{i:04}.bin"));
                let mut data = vec![(i % 251) as u8; [256, 2048, 16384, 65536][i % 4]];
                data[..8].copy_from_slice(&(i as u64).to_le_bytes());
                fs::write(&path, &data).unwrap();
                path
            })
            .collect();
        let total: u64 = paths.iter().map(|p| fs::metadata(p).unwrap().len()).sum();
        for selected in [true, false] {
            let mut times = [Vec::new(), Vec::new()];
            for round in 0..5 {
                for mode in [round % 2, (round + 1) % 2] {
                    LEGACY_COPY_METADATA.store(mode == 0, Ordering::Relaxed);
                    COMBINED_COPY_METADATA_COUNT.store(0, Ordering::Relaxed);
                    PARALLEL_COPY_PREPARED.with(|c| c.set(0));
                    let target = root.join(format!("output-{selected}-{round}-{mode}"));
                    let (tx, rx) = mpsc::channel();
                    let sources = if selected {
                        paths.clone()
                    } else {
                        vec![source.clone()]
                    };
                    let start = Instant::now();
                    run_with_options(
                        Operation::Copy {
                            sources,
                            destination: target.clone(),
                            move_files: false,
                        },
                        tx,
                        Arc::new(AtomicBool::new(false)),
                        OperationOptions {
                            use_descriptions: false,
                            incremental_progress: true,
                            ..Default::default()
                        },
                    );
                    let ms = start.elapsed().as_secs_f64() * 1000.;
                    assert_eq!(PARALLEL_COPY_PREPARED.with(|c| c.get()), count);
                    let applied = COMBINED_COPY_METADATA_COUNT.load(Ordering::Relaxed);
                    assert_eq!(applied, if mode == 0 || selected { 0 } else { count });
                    let events: Vec<_> = rx.into_iter().collect();
                    assert!(!events.iter().any(|e| matches!(
                        e,
                        Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
                    )));
                    assert!(
                        matches!(events.last(),Some(Event::Finished{cancelled:false,files,bytes}) if *files==count as u64 && *bytes==total)
                    );
                    let output = if selected {
                        target.clone()
                    } else {
                        target.join("metadata-payload")
                    };
                    assert_eq!(fs::read_dir(&output).unwrap().count(), count);
                    for p in &paths {
                        assert_eq!(
                            fs::read(p).unwrap(),
                            fs::read(output.join(p.file_name().unwrap())).unwrap()
                        );
                    }
                    times[mode].push(ms);
                    fs::remove_dir_all(target).unwrap();
                    println!(
                        "COPY_METADATA_AB selected={selected} round={round} mode={mode} applied={applied} ms={ms:.3}"
                    );
                }
            }
            for samples in &mut times {
                samples.sort_by(f64::total_cmp);
            }
            println!(
                "COPY_METADATA_MEDIAN selected={selected} legacy={:.3} combined={:.3} samples={times:?}",
                times[0][2], times[1][2]
            );
        }
    }

    #[test]
    fn medium_copy_lookahead_requires_enough_known_eligible_files() {
        let mut entries = Vec::new();
        for n in [0, PARALLEL_COPY_MAX_FILE, PARALLEL_DIRECTORY_MAX_FILE + 1] {
            for _ in 0..PARALLEL_COPY_MIN {
                entries.push(("ordinary".into(), InventoryEntry::File(n)));
            }
        }
        for _ in 0..PARALLEL_COPY_MIN {
            entries.push(("unknown".into(), InventoryEntry::Unknown));
        }
        assert!(!medium_lookahead_candidate(&entries));
        for _ in 1..PARALLEL_COPY_MIN {
            entries.push((
                "medium".into(),
                InventoryEntry::File(PARALLEL_COPY_MAX_FILE + 1),
            ));
        }
        assert!(!medium_lookahead_candidate(&entries));
        entries.push((
            "upper".into(),
            InventoryEntry::File(PARALLEL_DIRECTORY_MAX_FILE),
        ));
        assert!(medium_lookahead_candidate(&entries));
    }

    #[cfg(windows)]
    #[test]
    fn medium_copy_stages_keep_limits_conflicts_and_cancel_cleanup() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = fixture();
        let _cleanup = Cleanup(root.clone());
        let source = root.join("source");
        let target = root.join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        let maximum = PARALLEL_DIRECTORY_MAX_FILE;
        let mut entries = Vec::new();
        for (i, (name, len, advisory)) in [
            (
                "lower.bin",
                PARALLEL_COPY_MAX_FILE + 1,
                PARALLEL_COPY_MAX_FILE + 1,
            ),
            ("upper.bin", maximum, maximum),
            ("too-large.bin", maximum + 1, maximum + 1),
            ("stale-size.bin", maximum + 1, 2048),
            ("existing.bin", maximum / 2, maximum / 2),
            (".ndr-copy-test.bin", maximum / 2, maximum / 2),
        ]
        .into_iter()
        .enumerate()
        {
            fs::write(source.join(name), vec![i as u8; len as usize]).unwrap();
            entries.push((
                std::ffi::OsString::from(name),
                InventoryEntry::File(advisory),
            ));
        }
        fs::write(target.join("existing.bin"), b"keep original target").unwrap();
        let cancel = AtomicBool::new(false);
        let mut scratch = Vec::new();
        for (i, (name, entry)) in entries.iter().enumerate() {
            let stage = prepare_local_leaf(
                &source,
                &target,
                name,
                *entry,
                maximum,
                CopyStagePolicy::Directory,
                &mut scratch,
                &cancel,
                None,
            );
            assert_eq!(stage.is_some(), i < 2, "{name:?}");
            if let Some(stage) = stage {
                assert_eq!(stage.len, fs::metadata(source.join(name)).unwrap().len());
                assert_eq!(
                    fs::read(&stage.stage.path).unwrap(),
                    fs::read(source.join(name)).unwrap()
                );
                assert!(!target.join(name).exists());
                assert!(scratch.len() <= PARALLEL_COPY_MAX_FILE as usize);
            }
        }
        assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
        let mut queued = Vec::new();
        for i in 0..32 {
            let name = format!("queue-{i:02}.bin");
            let len = 384 * 1024;
            fs::write(source.join(&name), vec![i as u8; len]).unwrap();
            queued.push((
                std::ffi::OsString::from(name),
                InventoryEntry::File(len as u64),
            ));
        }
        with_copy_pipeline(
            &source,
            &target,
            &queued,
            4,
            maximum,
            CopyStagePolicy::Directory,
            &cancel,
            None,
            |lanes| {
                let ready = lanes[0].recv().unwrap().unwrap();
                assert_eq!(ready.len, 384 * 1024);
                cancel.store(true, Ordering::Relaxed);
                drop(ready);
            },
        );
        assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
        assert_eq!(
            fs::read(target.join("existing.bin")).unwrap(),
            b"keep original target"
        );
        for (i, (name, _)) in queued.iter().enumerate() {
            assert_eq!(
                fs::read(source.join(name)).unwrap(),
                vec![i as u8; 384 * 1024]
            );
        }
        assert_eq!(
            fs::read_dir(&source).unwrap().count(),
            entries.len() + queued.len()
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "explicit actual mixed-size copy pipeline A/B"]
    fn bounded_medium_file_pipeline_ab_benchmark() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                COPY_PREPARE_LIMIT.with(|c| c.set(None));
            }
        }
        let _reset = Reset;
        let root = fixture();
        let _cleanup = Cleanup(root.clone());
        let source = root.join("mixed-payload");
        fs::create_dir(&source).unwrap();
        assert!(fixed_local_copy_path(&source));
        assert_eq!(
            crate::native::folder_size_media(&source),
            crate::native::FolderSizeMedia::Fast,
            "requires fast local fixture volume"
        );
        let count = 320usize;
        let lengths: Vec<usize> = (0..count)
            .map(|i| {
                if i % 16 == 0 {
                    1536 * 1024
                } else {
                    [2048, 384 * 1024, 768 * 1024, 64 * 1024][i % 4]
                }
            })
            .collect();
        let total: u64 = lengths.iter().map(|&n| n as u64).sum();
        let paths: Vec<_> = lengths
            .iter()
            .enumerate()
            .map(|(i, &n)| {
                let p = source.join(format!("mixed-{i:04}.bin"));
                let mut bytes = vec![(i % 251) as u8; n];
                bytes[..8].copy_from_slice(&(i as u64).to_le_bytes());
                fs::write(&p, bytes).unwrap();
                p
            })
            .collect();
        for selected in [false, true] {
            let mut times = [Vec::new(), Vec::new()];
            for round in 0..5 {
                for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let limit = if mode == 0 || selected {
                        PARALLEL_COPY_MAX_FILE
                    } else {
                        PARALLEL_DIRECTORY_MAX_FILE
                    };
                    // Compare the previous admission with the production
                    // rule, including the cost of classifying both volumes.
                    COPY_PREPARE_LIMIT
                        .with(|c| c.set((mode == 0).then_some(PARALLEL_COPY_MAX_FILE)));
                    PARALLEL_COPY_PREPARED.with(|c| c.set(0));
                    let target = root.join(format!("mixed-{selected}-{round}-{mode}"));
                    let sources = if selected {
                        paths.clone()
                    } else {
                        vec![source.clone()]
                    };
                    let (tx, rx) = mpsc::channel();
                    let start = Instant::now();
                    run_with_options(
                        Operation::Copy {
                            sources,
                            destination: target.clone(),
                            move_files: false,
                        },
                        tx,
                        Arc::new(AtomicBool::new(false)),
                        OperationOptions {
                            use_descriptions: false,
                            incremental_progress: true,
                            ..Default::default()
                        },
                    );
                    let ms = start.elapsed().as_secs_f64() * 1000.0;
                    let staged = PARALLEL_COPY_PREPARED.with(|n| n.get());
                    assert_eq!(
                        staged,
                        lengths.iter().filter(|&&n| n as u64 <= limit).count()
                    );
                    let events: Vec<_> = rx.into_iter().collect();
                    assert!(!events.iter().any(|e| matches!(
                        e,
                        Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
                    )));
                    assert!(
                        matches!(events.last(),Some(Event::Finished{cancelled:false,files,bytes}) if *files==count as u64&&*bytes==total)
                    );
                    let inv = events
                        .iter()
                        .rev()
                        .find_map(|e| {
                            if let Event::Inventory(i) = e {
                                Some(i)
                            } else {
                                None
                            }
                        })
                        .unwrap();
                    assert!(inv.complete());
                    assert_eq!((inv.files, inv.bytes), (count as u64, total));
                    let output = if selected {
                        target.clone()
                    } else {
                        target.join("mixed-payload")
                    };
                    assert_eq!(fs::read_dir(&output).unwrap().count(), count);
                    for p in &paths {
                        assert_eq!(
                            fs::read(p).unwrap(),
                            fs::read(output.join(p.file_name().unwrap())).unwrap()
                        );
                    }
                    assert_eq!(fs::read_dir(&source).unwrap().count(), count);
                    println!(
                        "MEDIUM_COPY_AB selected={selected} round={round} mode={mode} files={count} bytes={total} staged={staged} ms={ms:.3}"
                    );
                    times[mode].push(ms);
                    fs::remove_dir_all(target).unwrap();
                }
            }
            for group in &mut times {
                group.sort_by(f64::total_cmp);
            }
            println!(
                "MEDIUM_COPY_MEDIAN selected={selected} old_ms={:.3} new_ms={:.3}",
                times[0][2], times[1][2]
            );
        }
    }

    #[test]
    fn incremental_inventory_executes_before_full_tree_discovery() {
        let root = fixture();
        let source = root.join("incremental-source");
        let destination = root.join("incremental-destination");
        fs::create_dir_all(source.join("a")).unwrap();
        fs::create_dir_all(source.join("b")).unwrap();
        let count = PROGRESS_SCAN_LIMIT + 7;
        for index in 0..count {
            fs::write(source.join("a").join(format!("{index}.txt")), b"data").unwrap();
        }
        fs::write(source.join("b/last.txt"), b"last").unwrap();
        assert_eq!(
            tree_totals(
                &[source.clone()],
                &destination,
                false,
                false,
                &AtomicBool::new(false)
            ),
            None
        );
        let (tx, rx) = mpsc::channel();
        run_with_options(
            Operation::Copy {
                sources: vec![source.clone()],
                destination: destination.clone(),
                move_files: false,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
            OperationOptions {
                use_descriptions: false,
                incremental_progress: true,
                ..Default::default()
            },
        );
        let events: Vec<_> = rx.into_iter().collect();
        let first = events
            .iter()
            .position(|e| matches!(e, Event::Progress { .. }))
            .unwrap();
        let discovery = events[..first]
            .iter()
            .find_map(|e| match e {
                Event::Inventory(inventory) => Some(*inventory),
                _ => None,
            })
            .unwrap();
        assert!(
            discovery.pending > 0,
            "the first transfer starts before the other branch is scanned"
        );
        let snapshots: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Inventory(i) => Some(*i),
                _ => None,
            })
            .collect();
        assert!(
            snapshots.windows(2).all(|pair| pair[0] != pair[1]),
            "duplicate inventory events"
        );
        let final_inventory = events
            .iter()
            .rev()
            .find_map(|e| match e {
                Event::Inventory(inventory) => Some(*inventory),
                _ => None,
            })
            .unwrap();
        assert!(final_inventory.complete());
        assert_eq!(
            (final_inventory.files, final_inventory.bytes),
            ((count + 1) as u64, (count + 1) as u64 * 4)
        );
        assert!(
            matches!(events.last(), Some(Event::Finished { cancelled: false, files, bytes }) if *files == (count + 1) as u64 && *bytes == (count + 1) as u64 * 4)
        );
        assert_eq!(
            fs::read_dir(destination.join("incremental-source/a"))
                .unwrap()
                .count(),
            count
        );
        assert_eq!(
            fs::read(destination.join("incremental-source/b/last.txt")).unwrap(),
            b"last"
        );
        assert_eq!(fs::read(source.join("a/0.txt")).unwrap(), b"data");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn incremental_atomic_move_resolves_roots_without_walking_their_contents() {
        let root = fixture();
        let source = root.join("source");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::write(source.join("nested/keep.txt"), b"payload").unwrap();
        let destination = root.join("dest");
        let (tx, rx) = mpsc::channel();
        run_with_options(
            Operation::Copy {
                sources: vec![source.clone()],
                destination: destination.clone(),
                move_files: true,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
            OperationOptions {
                incremental_progress: true,
                ..Default::default()
            },
        );
        let events: Vec<_> = rx.into_iter().collect();
        let last = events
            .iter()
            .rev()
            .find_map(|e| match e {
                Event::Inventory(i) => Some(*i),
                _ => None,
            })
            .unwrap();
        assert!(last.complete());
        assert_eq!((last.files, last.bytes, last.expanded), (1, 0, 0));
        assert!(!source.exists());
        assert_eq!(
            fs::read(destination.join("source/nested/keep.txt")).unwrap(),
            b"payload"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn incremental_delete_inventory_keeps_skipped_subtrees_and_counts_only_removals() {
        let root = fixture();
        let source = root.join("delete");
        fs::create_dir_all(source.join("remove")).unwrap();
        fs::create_dir_all(source.join("keep")).unwrap();
        fs::write(source.join("remove/a.txt"), b"a").unwrap();
        fs::write(source.join("remove/b.txt"), b"b").unwrap();
        fs::write(source.join("keep/untouched.txt"), b"untouched").unwrap();
        // A second selected, skipped root keeps the frontier open until
        // the first root finishes, independent of enumeration order.
        let keep_root = root.join("keep-root");
        fs::create_dir(&keep_root).unwrap();
        fs::write(keep_root.join("untouched.txt"), b"separate").unwrap();
        let (tx, rx) = mpsc::channel();
        run_with_options(
            Operation::DeleteSkipping {
                sources: vec![source.clone(), keep_root.clone()],
                skipped: vec![source.join("keep"), keep_root.clone()],
            },
            tx,
            Arc::new(AtomicBool::new(false)),
            OperationOptions {
                incremental_progress: true,
                use_descriptions: false,
                ..Default::default()
            },
        );
        let events: Vec<_> = rx.into_iter().collect();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Inventory(i) if i.pending > 0))
        );
        assert!(!events.iter().any(|e| matches!(e, Event::Totals { .. })));
        let last = events
            .iter()
            .rev()
            .find_map(|e| match e {
                Event::Inventory(i) => Some(*i),
                _ => None,
            })
            .unwrap();
        assert!(last.complete(), "{last:?}");
        assert_eq!(last.files, 3);
        assert!(matches!(
            events.last(),
            Some(Event::Finished {
                cancelled: false,
                files: 3,
                ..
            })
        ));
        assert!(!source.join("remove").exists());
        assert_eq!(
            fs::read(source.join("keep/untouched.txt")).unwrap(),
            b"untouched"
        );
        assert_eq!(
            fs::read(keep_root.join("untouched.txt")).unwrap(),
            b"separate"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn same_volume_merge_moves_unconflicted_files_without_copying_them() {
        let root = fixture();
        fs::create_dir_all(root.join("in/a")).unwrap();
        fs::create_dir_all(root.join("out/a")).unwrap();
        fs::write(root.join("in/a/item.txt"), b"original").unwrap();
        fs::hard_link(root.join("in/a/item.txt"), root.join("alias.txt")).unwrap();
        let events = copy(&root, true, false, ConflictChoice::Overwrite);
        assert!(matches!(
            events.last(),
            Some(Event::Finished {
                cancelled: false,
                files: 1,
                bytes: 8
            })
        ));
        assert!(!root.join("in/a").exists());
        fs::write(root.join("out/a/item.txt"), b"rewritten").unwrap();
        assert_eq!(fs::read(root.join("alias.txt")).unwrap(), b"rewritten");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn apply_to_all_skips_remaining_conflicts_in_one_worker_batch() {
        let root = fixture();
        let source = root.join("source");
        let destination = root.join("destination");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&destination).unwrap();
        let sources: Vec<_> = (0..24)
            .map(|index| {
                let name = format!("{index}.txt");
                let path = source.join(&name);
                fs::write(&path, b"source").unwrap();
                fs::write(destination.join(name), b"destination").unwrap();
                path
            })
            .collect();
        let (sender, receiver) = mpsc::channel();
        let policy = Arc::new(Mutex::new(None));
        let options = OperationOptions {
            copy_conflict_policy: Some(Arc::clone(&policy)),
            ..Default::default()
        };
        let dest = destination.clone();
        let worker = thread::spawn(move || {
            run_with_options(
                Operation::Copy {
                    sources,
                    destination: dest,
                    move_files: true,
                },
                sender,
                Arc::new(AtomicBool::new(false)),
                options,
            )
        });
        let mut conflicts = 0;
        let mut counts = Vec::new();
        for event in receiver {
            match event {
                Event::Conflict { reply, .. } => {
                    conflicts += 1;
                    *policy.lock().unwrap() = Some(ConflictChoice::Skip);
                    reply.send(ConflictChoice::Skip).unwrap();
                }
                Event::SkippedCount { count } => counts.push(count),
                Event::Error { message, .. } | Event::Fatal(message) => panic!("{message}"),
                _ => {}
            }
        }
        worker.join().unwrap();
        assert_eq!(conflicts, 1);
        assert_eq!(counts, [24]);
        assert_eq!(fs::read_dir(&source).unwrap().count(), 24);
        assert_eq!(
            fs::read(destination.join("23.txt")).unwrap(),
            b"destination"
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn unique_path_skips_names_left_by_an_earlier_process_with_the_same_pid() {
        let p = fixture();
        let first = unique_path(&p, "probe");
        let id: u64 = first
            .file_name()
            .unwrap()
            .to_string_lossy()
            .rsplit('-')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        // Next-number names left by an earlier process with the same PID.
        let left: Vec<PathBuf> = (1..=3)
            .map(|n| p.join(format!(".ndr-probe-{}-{}", std::process::id(), id + n)))
            .collect();
        for path in &left {
            fs::create_dir(path).unwrap();
        }
        let next = unique_path(&p, "probe");
        assert!(!next.exists(), "{}", next.display());
        assert!(!left.contains(&next));
        fs::create_dir(&next).unwrap();
        fs::remove_dir_all(&p).unwrap();
    }
    pub(super) fn copy(p: &Path, moving: bool, cancel: bool, choice: ConflictChoice) -> Vec<Event> {
        let (tx, rx) = mpsc::channel();
        let s = p.join("in/a");
        let d = p.join("out");
        let flag = Arc::new(AtomicBool::new(cancel));
        let h = thread::spawn(move || {
            run(
                Operation::Copy {
                    sources: vec![s],
                    destination: d,
                    move_files: moving,
                },
                tx,
                flag,
            )
        });
        let mut all = Vec::new();
        for e in rx {
            if let Event::Conflict { reply, .. } = &e {
                reply.send(choice).unwrap();
            }
            all.push(e);
        }
        h.join().unwrap();
        all
    }
    #[test]
    fn cancelled_resume_restores_the_existing_part() {
        let p = fixture();
        fs::create_dir(p.join("in")).unwrap();
        fs::create_dir(p.join("out")).unwrap();
        let data: Vec<u8> = (0..48u32 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        fs::write(p.join("in/a"), &data).unwrap();
        let existing = 1024 * 1024;
        fs::write(p.join("out/a"), &data[..existing]).unwrap();
        let mut permissions = fs::metadata(p.join("out/a")).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(p.join("out/a"), permissions).unwrap();
        let (tx, rx) = mpsc::channel();
        let flag = Arc::new(AtomicBool::new(false));
        let (s, d, worker_flag) = (p.join("in/a"), p.join("out"), flag.clone());
        let h = thread::spawn(move || {
            run(
                Operation::Copy {
                    sources: vec![s],
                    destination: d,
                    move_files: false,
                },
                tx,
                worker_flag,
            )
        });
        let mut resumed = false;
        for e in rx {
            match e {
                Event::Conflict { reply, .. } => {
                    reply.send(ConflictChoice::Resume).unwrap();
                    resumed = true;
                }
                // Cancel after the first resumed chunk.
                Event::Progress { bytes, .. } if resumed && bytes > 0 => {
                    flag.store(true, Ordering::SeqCst)
                }
                _ => {}
            }
        }
        h.join().unwrap();
        assert!(resumed);
        assert_eq!(
            fs::metadata(p.join("out/a")).unwrap().len(),
            existing as u64,
            "the partly appended bytes are cut off again"
        );
        assert_eq!(fs::read(p.join("out/a")).unwrap(), &data[..existing]);
        assert!(
            fs::metadata(p.join("out/a"))
                .unwrap()
                .permissions()
                .readonly()
        );
        clear_read_only(&p.join("out/a"), &fs::metadata(p.join("out/a")).unwrap());
        fs::remove_dir_all(p).unwrap();
    }
    pub(super) fn prepared() -> PathBuf {
        let p = fixture();
        fs::create_dir(p.join("in")).unwrap();
        fs::create_dir(p.join("out")).unwrap();
        fs::write(p.join("in/a"), b"new").unwrap();
        fs::write(p.join("out/a"), b"old").unwrap();
        p
    }
    #[test]
    fn overwrite_requires_reply_and_replaces_only_on_success() {
        let p = prepared();
        let events = copy(&p, false, false, ConflictChoice::Overwrite);
        assert!(events.iter().any(|e| matches!(e, Event::Conflict { .. })));
        assert_eq!(fs::read(p.join("out/a")).unwrap(), b"new");
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn cancellation_preserves_existing_destination() {
        let p = prepared();
        let events = copy(&p, true, true, ConflictChoice::Overwrite);
        assert_eq!(fs::read(p.join("out/a")).unwrap(), b"old");
        assert!(p.join("in/a").exists());
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Finished {
                cancelled: true,
                ..
            }
        )));
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn batch97_locked_destination_preserves_source_and_destination_on_failed_copy_or_move() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        for moving in [false, true] {
            let p = prepared();
            let target = p.join("out/a");
            // Real Windows sharing violation: a reader prevents replacement
            // or deletion but still allows us to verify the existing bytes.
            let locked = fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(&target)
                .unwrap();
            let events = copy(&p, moving, false, ConflictChoice::Overwrite);
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_)
                )),
                "{events:?}"
            );
            assert_eq!(fs::read(p.join("in/a")).unwrap(), b"new");
            assert_eq!(fs::read(&target).unwrap(), b"old");
            assert_eq!(
                fs::read_dir(p.join("out")).unwrap().count(),
                1,
                "no abandoned staging file"
            );
            drop(locked);
            copy(&p, moving, false, ConflictChoice::Overwrite);
            assert_eq!(fs::read(&target).unwrap(), b"new");
            assert_eq!(p.join("in/a").exists(), !moving);
            fs::remove_dir_all(p).unwrap();
        }
    }

    #[test]
    fn move_only_removes_successful_source() {
        let p = prepared();
        copy(&p, true, false, ConflictChoice::Skip);
        assert!(p.join("in/a").exists());
        copy(&p, true, false, ConflictChoice::Overwrite);
        assert!(!p.join("in/a").exists());
        assert_eq!(fs::read(p.join("out/a")).unwrap(), b"new");
        fs::remove_dir_all(p).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn junction_is_never_followed() {
        let p = fixture();
        fs::create_dir(p.join("outside")).unwrap();
        fs::write(p.join("outside/secret"), b"safe").unwrap();
        let result = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(p.join("link"))
            .arg(p.join("outside"))
            .output()
            .unwrap();
        assert!(result.status.success(), "junction fixture failed");
        let (tx, rx) = mpsc::channel();
        run(
            Operation::Delete {
                sources: vec![p.join("link")],
                recycle: false,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        let events: Vec<_> = rx.into_iter().collect();
        // C# DeleteFilteredPath: the junction itself is removed, its target is never traversed.
        assert!(
            !events.iter().any(|e| matches!(e, Event::Error { .. })),
            "{events:?}"
        );
        assert!(fs::symlink_metadata(p.join("link")).is_err());
        assert_eq!(fs::read(p.join("outside/secret")).unwrap(), b"safe");
        fs::remove_dir_all(p).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn optimized_path_preflight_rejects_junction_ancestors_and_keeps_outside_data() {
        let root = fixture();
        let outside = root.join("outside");
        let source = root.join("input");
        fs::create_dir_all(outside.join("nested")).unwrap();
        fs::create_dir(&source).unwrap();
        fs::write(outside.join("nested/secret.txt"), b"untouched").unwrap();
        fs::write(source.join("a.txt"), b"source data").unwrap();
        let link = root.join("junction");
        let result = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .output()
            .unwrap();
        assert!(result.status.success(), "junction fixture failed");

        // Reject a reparse point at the leaf and in an ancestor, including
        // when the destination file or one of its descendants is missing.
        for path in [
            link.clone(),
            link.join("nested/secret.txt"),
            link.join("nested/not-created/child.txt"),
        ] {
            let error = ensure_plain_path(&path).unwrap_err();
            assert!(error.contains("Reparse point"), "{path:?}: {error}");
        }
        let direct = plain_metadata(&outside.join("nested/secret.txt"))
            .unwrap()
            .unwrap();
        assert_eq!(direct.len(), 9);
        assert!(
            plain_metadata(&outside.join("missing/child.txt"))
                .unwrap()
                .is_none()
        );

        let events = run_events(Operation::Copy {
            sources: vec![source.join("a.txt")],
            destination: link.join("nested"),
            move_files: false,
        });
        assert!(
            events.iter().any(
                |event| matches!(event, Event::Fatal(message) if message.contains("Reparse point"))
            ),
            "{events:?}"
        );
        assert!(!outside.join("nested/a.txt").exists());
        assert_eq!(
            fs::read(outside.join("nested/secret.txt")).unwrap(),
            b"untouched"
        );
        assert_eq!(fs::read(source.join("a.txt")).unwrap(), b"source data");
        fs::remove_dir(link).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    fn run_events(operation: Operation) -> Vec<Event> {
        let (tx, rx) = mpsc::channel();
        run(operation, tx, Arc::new(AtomicBool::new(false)));
        rx.into_iter().collect()
    }
    #[cfg(windows)]
    #[test]
    fn batch5882_comment_cleanup_is_not_a_delete_failure() {
        let root = fixture();
        let dir = root.join("descript.dat");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("keep"), b"must not change").unwrap();
        let file = root.join("owned.txt");
        fs::write(&file, b"owned").unwrap();
        let events = run_events(Operation::Delete {
            sources: vec![file.clone()],
            recycle: false,
        });
        assert!(!file.exists());
        assert_eq!(fs::read(dir.join("keep")).unwrap(), b"must not change");
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_)
            )),
            "{events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::DeleteCommentWarning { .. }))
                .count(),
            1
        );
        assert!(matches!(
            events.last(),
            Some(Event::Finished {
                cancelled: false,
                files: 1,
                bytes: 5
            })
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn permanent_delete_partial_failure_preserves_parent_description_and_successful_cleanup() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        let root = fixture();
        let folder = root.join("tree");
        fs::create_dir(&folder).unwrap();
        let locked_path = folder.join("locked.bin");
        fs::write(&locked_path, b"preserved").unwrap();
        fs::write(folder.join("other.bin"), b"remove").unwrap();
        let sibling = root.join("sibling.txt");
        fs::write(&sibling, b"remove this too").unwrap();
        compat::set_description(&root, "tree", "folder note", true).unwrap();
        compat::set_description(&root, "sibling.txt", "file note", true).unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&locked_path)
            .unwrap();
        let events = run_events(Operation::Delete {
            sources: vec![folder.clone(), sibling.clone()],
            recycle: false,
        });
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_)
            )),
            "{events:?}"
        );
        assert!(folder.is_dir());
        assert_eq!(fs::read(&locked_path).unwrap(), b"preserved");
        assert!(!sibling.exists());
        let notes = compat::read_descriptions(&root, true).unwrap();
        assert_eq!(notes.get("tree").map(String::as_str), Some("folder note"));
        assert!(!notes.contains_key("sibling.txt"));
        drop(lock);
        let retry = run_events(Operation::Delete {
            sources: vec![folder.clone()],
            recycle: false,
        });
        assert!(
            !retry.iter().any(|e| matches!(
                e,
                Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_)
            )),
            "{retry:?}"
        );
        assert!(!folder.exists());
        assert!(
            !compat::read_descriptions(&root, true)
                .unwrap()
                .contains_key("tree")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn batched_delete_flushes_successes_when_interactive_failure_cancels() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        let root = fixture();
        let gone = root.join("gone.txt");
        let locked = root.join("locked.txt");
        let later = root.join("later.txt");
        for p in [&gone, &locked, &later] {
            fs::write(p, b"content").unwrap();
            compat::set_description(
                &root,
                p.file_name().unwrap().to_str().unwrap(),
                "note",
                false,
            )
            .unwrap();
        }
        let hold = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&locked)
            .unwrap();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let c = cancel.clone();
        let sources = vec![gone.clone(), locked.clone(), later.clone()];
        let worker = thread::spawn(move || {
            run_with_options(
                Operation::Delete {
                    sources,
                    recycle: false,
                },
                tx,
                c,
                OperationOptions {
                    interactive_errors: true,
                    ..Default::default()
                },
            )
        });
        let mut finished = false;
        for event in rx {
            match event {
                Event::Failure { reply, .. } => {
                    let notes = compat::read_descriptions(&root, false).unwrap();
                    assert!(
                        !notes.contains_key("gone.txt"),
                        "prior success flushed before asking"
                    );
                    reply.send(false).unwrap();
                }
                Event::Finished { cancelled, .. } => {
                    assert!(cancelled);
                    finished = true;
                }
                _ => {}
            }
        }
        worker.join().unwrap();
        assert!(finished);
        assert!(!gone.exists());
        assert_eq!(fs::read(&locked).unwrap(), b"content");
        assert_eq!(fs::read(&later).unwrap(), b"content");
        let notes = compat::read_descriptions(&root, false).unwrap();
        assert!(!notes.contains_key("gone.txt"));
        assert_eq!(notes.get("locked.txt").map(String::as_str), Some("note"));
        assert_eq!(notes.get("later.txt").map(String::as_str), Some("note"));
        drop(hold);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn batched_delete_crosses_boundaries_without_recreating_metadata_file() {
        let root = fixture();
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        let mut sources = Vec::new();
        for dir in [&first, &second] {
            let mut text = String::from("keep.txt=keep\r\n");
            fs::write(dir.join("keep.txt"), b"preserve").unwrap();
            for i in 0..DELETE_DESCRIPTION_BATCH_LIMIT + 5 {
                let name = format!("gone-{i:04}.txt");
                let p = dir.join(&name);
                fs::write(&p, b"delete").unwrap();
                sources.push(p);
                text.push_str(&format!("{name}=remove\r\n"));
            }
            let mut bytes = vec![255, 254];
            bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
            fs::write(dir.join("descript.dat"), bytes).unwrap();
        }
        sources.push(second.join("descript.dat"));
        let events = run_events(Operation::Delete {
            sources: sources.clone(),
            recycle: false,
        });
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_)
            )),
            "{events:?}"
        );
        assert!(sources.iter().all(|p| !p.exists()));
        let notes = compat::read_descriptions(&first, false).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes.get("keep.txt").map(String::as_str), Some("keep"));
        assert!(!second.join("descript.dat").exists());
        assert_eq!(fs::read(first.join("keep.txt")).unwrap(), b"preserve");
        assert_eq!(fs::read(second.join("keep.txt")).unwrap(), b"preserve");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "owned fixture: compare indexed and legacy protected deletion"]
    fn protected_delete_index_real_ab_benchmark() {
        let root = fixture();
        let mut times = [Vec::new(), Vec::new()];
        // Alternate execution order to reduce warm filesystem bias.
        for round in 0..3 {
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let dir = root.join(format!("round-{round}-mode-{mode}"));
                fs::create_dir(&dir).unwrap();
                let mut skipped = Vec::new();
                for i in 0..120 {
                    let keep = dir.join(format!("keep-{i:03}"));
                    fs::create_dir(&keep).unwrap();
                    fs::write(keep.join("protected.bin"), b"keep").unwrap();
                    skipped.push(keep);
                }
                for i in 0..240 {
                    fs::write(dir.join(format!("remove-{i:03}.bin")), b"delete").unwrap();
                }
                let (events, rx) = mpsc::channel();
                let mut job = Job {
                    events,
                    cancel: Arc::new(AtomicBool::new(false)),
                    files: 0,
                    bytes: 0,
                    descriptions: Default::default(),
                    transfers: vec![],
                    #[cfg(windows)]
                    deleted_descriptions: None,
                    options: OperationOptions {
                        use_descriptions: false,
                        ..Default::default()
                    },
                    language: None,
                    last_copy_progress: None,
                    last_progress: None,
                    copy_buffer: vec![],
                    verify_buffer: vec![],
                    skipped_count: 0,
                    wsl_single_root_totals: false,
                    inventory: None,
                    published_inventory: None,
                };
                let start = Instant::now();
                let mut index = DeleteSkipRoots::new(&skipped);
                index.force_linear = mode == 0;
                assert_eq!(
                    job.delete_filtered(&dir, &index, 0, false).unwrap(),
                    Disposition::Skipped
                );
                let ms = start.elapsed().as_secs_f64() * 1000.;
                assert_eq!((job.files, job.bytes), (240, 1440));
                assert_eq!(fs::read_dir(&dir).unwrap().count(), 120);
                assert!(
                    rx.try_iter()
                        .all(|e| !matches!(e, Event::Error { .. } | Event::Fatal(_)))
                );
                for keep in &skipped {
                    assert_eq!(fs::read(keep.join("protected.bin")).unwrap(), b"keep");
                }
                println!(
                    "DELETE_SKIP_AB round={round} mode={mode} ms={ms:.3} removed=240 protected=120"
                );
                times[mode].push(ms);
                fs::remove_dir_all(dir).unwrap();
            }
        }
        for list in &mut times {
            list.sort_by(f64::total_cmp);
        }
        println!(
            "DELETE_SKIP_MEDIAN legacy_ms={:.3} indexed_ms={:.3}",
            times[0][1], times[1][1]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn permanent_delete_skips_kept_items_and_clears_read_only() {
        let p = fixture();
        fs::create_dir_all(p.join("tree/keep")).unwrap();
        fs::write(p.join("tree/keep/protected.txt"), b"keep").unwrap();
        fs::write(p.join("tree/gone.txt"), b"gone").unwrap();
        fs::write(p.join("readonly.txt"), b"ro").unwrap();
        let mut permissions = fs::metadata(p.join("readonly.txt")).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(p.join("readonly.txt"), permissions).unwrap();
        let protected = find_protected_delete_items(&[p.join("tree"), p.join("readonly.txt")]);
        assert_eq!(protected.len(), 1);
        assert!(protected[0].0.ends_with("readonly.txt") && protected[0].1 & 1 == 1);
        let events = run_events(Operation::DeleteSkipping {
            sources: vec![p.join("tree"), p.join("readonly.txt")],
            skipped: vec![p.join("tree/keep/protected.txt")],
        });
        assert!(
            !events.iter().any(|e| matches!(e, Event::Error { .. })),
            "{events:?}"
        );
        assert!(
            p.join("tree/keep/protected.txt").exists(),
            "skipped item kept"
        );
        assert!(
            p.join("tree").exists() && !p.join("tree/gone.txt").exists(),
            "parents of skipped items stay, the rest goes"
        );
        assert!(
            !p.join("readonly.txt").exists(),
            "read-only cleared before delete"
        );
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn large_delete_starts_with_no_partial_total_and_preserves_skips() {
        let root = fixture();
        let tree = root.join("tree");
        let kept = tree.join("keep");
        fs::create_dir(&tree).unwrap();
        fs::write(&kept, b"keep").unwrap();
        for i in 0..PROGRESS_SCAN_LIMIT + 7 {
            fs::write(tree.join(format!("file_{i:05}")), b"delete").unwrap();
        }
        let events = run_events(Operation::DeleteSkipping {
            sources: vec![tree.clone()],
            skipped: vec![kept.clone()],
        });
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Totals { .. })),
            "do not show a partial estimate as the total"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Error { .. } | Event::Fatal(_)))
        );
        assert!(
            matches!(events.last(), Some(Event::Finished { cancelled: false, files, bytes })
            if *files == (PROGRESS_SCAN_LIMIT + 7) as u64 && *bytes == 6 * *files)
        );
        assert_eq!(fs::read(&kept).unwrap(), b"keep");
        assert_eq!(fs::read_dir(tree).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shred_overwrites_and_removes_files_and_folders() {
        let p = fixture();
        fs::create_dir_all(p.join("folder/sub")).unwrap();
        fs::write(p.join("folder/sub/a.bin"), vec![7u8; 3 * 1024 * 1024 + 5]).unwrap();
        fs::write(p.join("b.txt"), b"secret").unwrap();
        let sources = vec![p.join("folder"), p.join("b.txt"), p.join("missing")];
        let total = 3 * 1024 * 1024 + 5 + 6;
        let cancel = AtomicBool::new(false);
        assert_eq!(
            delete_totals_before(
                &sources,
                &[],
                false,
                &cancel,
                Instant::now() + Duration::from_secs(30)
            ),
            Some((2, total))
        );
        assert_eq!(
            delete_totals_before(&sources, &[], false, &cancel, Instant::now()),
            None,
            "expired scan must not advertise partial totals"
        );
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            delete_totals_before(
                &sources,
                &[],
                false,
                &cancelled,
                Instant::now() + Duration::from_secs(30)
            ),
            None
        );
        let events = run_events(Operation::Shred { sources });
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
            )),
            "{events:?}"
        );
        assert!(!p.join("folder").exists() && !p.join("b.txt").exists());
        assert!(
            fs::read_dir(&p).unwrap().next().is_none(),
            "no temporary shred names remain"
        );
        // Original GetFileListToWork mode 2 + flag 0x8: the total is the file bytes; FUN_00415128 reports bytes per 0xffff block.
        assert_optional_preflight_totals(&events, 2, total);
        let mut prior = (0u64, 0u64);
        let mut byte_steps = 0u64;
        for event in &events {
            if let Event::Progress { bytes, files, .. } = event {
                assert!(*bytes >= prior.0 && *bytes <= total && *files >= prior.1 && *files <= 2);
                assert!(
                    *bytes - prior.0 <= 0xffff,
                    "each overwrite block reports its own progress"
                );
                prior = (*bytes, *files);
                byte_steps += 1;
            }
        }
        assert!(
            byte_steps >= (3 * 1024 * 1024) / 0xffff,
            "progress per block: {byte_steps}"
        );
        assert_eq!(prior, (total, 2));
        assert!(
            matches!(events.last(), Some(Event::Finished { cancelled: false, bytes, files: 2 }) if *bytes == total)
        );
        fs::remove_dir_all(p).unwrap();
    }
}
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    sync::mpsc,
};
/// Original FUN_004138d4 (inside GetFileListToWork FUN_00413ac4): files and bytes below the chosen items, so the progress window
/// knows the totals before copying. The job thread FUN_0041377c first runs FUN_0041381c (counters to 0, every item -7 = not done,
/// then GetFileListToWork), then copy/move FUN_004153a4 or delete FUN_004156c4, and posts 0x401 when done.
/// Reparse points and (with descriptions on) description files are not counted because the copy
/// does not take them. For a move, an item that can be renamed as a whole (same root, destination name free) counts as one item,
/// like the original's same-drive branch.
const PROGRESS_SCAN_LIMIT: usize = 2048;
const PROGRESS_SCAN_TIME: Duration = Duration::from_millis(80);

/// Advisory scans may be useful for a direct disk, but never repeat a
/// potentially expensive traversal of an unknown/redirected provider.
fn direct_progress_roots(sources: &[PathBuf], destination: Option<&Path>) -> bool {
    if sources.len() > PROGRESS_SCAN_LIMIT {
        return false;
    }
    #[cfg(windows)]
    {
        direct_progress_roots_with(sources, destination, crate::native::direct_disk_hint)
    }
    #[cfg(not(windows))]
    {
        let _ = destination;
        true
    }
}
#[cfg(windows)]
fn direct_progress_roots_with(
    sources: &[PathBuf],
    destination: Option<&Path>,
    mut direct: impl FnMut(&Path) -> bool,
) -> bool {
    use std::path::{Component, Prefix};
    let mut checked = [None; 26];
    destination
        .into_iter()
        .chain(sources.iter().map(PathBuf::as_path))
        .all(|p| {
            let Some(Component::Prefix(prefix)) = p.components().next() else {
                return false;
            };
            let letter = match prefix.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => d.to_ascii_uppercase(),
                _ => return false,
            };
            if !letter.is_ascii_uppercase() {
                return false;
            }
            let slot = &mut checked[usize::from(letter - b'A')];
            *slot.get_or_insert_with(|| direct(p))
        })
}
#[cfg(windows)]
#[test]
fn batch7381_progress_scan_checks_each_direct_drive_once_and_rejects_redirected_roots() {
    let paths = vec![
        PathBuf::from(r"C:\data\a"),
        PathBuf::from(r"C:\data\b"),
        PathBuf::from(r"D:\data\a"),
    ];
    let mut probes = 0;
    assert!(direct_progress_roots_with(
        &paths,
        Some(Path::new(r"D:\out")),
        |_| {
            probes += 1;
            true
        }
    ));
    assert_eq!(probes, 2);
    assert!(!direct_progress_roots_with(
        &paths,
        Some(Path::new(r"\\server\share\out")),
        |_| panic!("UNC must not be probed")
    ));
    assert!(!direct_progress_roots_with(&paths, None, |p| !p.starts_with(r"D:\")));
    assert!(!direct_progress_roots_with(
        &[PathBuf::from(r"\\wsl.localhost\Ubuntu\tmp\a")],
        None,
        |_| panic!("WSL must not be probed")
    ));
}
/// Count only a small, entirely flat selection on the worker. Never repeat
/// an expensive remote directory traversal merely to fill a progress bar.
fn flat_remote_progress_totals(sources: &[PathBuf], cancel: &AtomicBool) -> Option<(u64, u64)> {
    if sources.is_empty() || sources.len() > 128 {
        return None;
    }
    let start = Instant::now();
    let mut bytes = 0u64;
    for source in sources {
        if cancel.load(Ordering::Relaxed) || start.elapsed() >= Duration::from_millis(100) {
            return None;
        }
        let metadata = fs::symlink_metadata(source).ok()?;
        if !metadata.is_file() || is_reparse(&metadata) {
            return None;
        }
        bytes = bytes.checked_add(metadata.len())?;
    }
    Some((sources.len() as u64, bytes))
}
fn tree_totals(
    sources: &[PathBuf],
    destination: &Path,
    moving: bool,
    descriptions: bool,
    cancel: &AtomicBool,
) -> Option<(u64, u64)> {
    // A large or slow directory uses indeterminate progress. Limit work
    // spent on counting before the first file can start transferring.
    tree_totals_before(
        sources,
        destination,
        moving,
        descriptions,
        cancel,
        Instant::now() + PROGRESS_SCAN_TIME,
    )
}

fn tree_totals_before(
    sources: &[PathBuf],
    destination: &Path,
    moving: bool,
    descriptions: bool,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Option<(u64, u64)> {
    let mut remaining = PROGRESS_SCAN_LIMIT;
    let mut count_entry = || {
        if cancel.load(Ordering::Relaxed) || remaining == 0 || Instant::now() >= deadline {
            return None;
        }
        remaining -= 1;
        Some(())
    };
    let root = |p: &Path| {
        p.components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
    };
    let destination_root = moving.then(|| root(destination));
    let (mut files, mut bytes) = (0u64, 0u64);
    for source in sources {
        count_entry()?;
        let Ok(meta) = fs::symlink_metadata(source) else {
            return None;
        };
        if destination_root
            .as_ref()
            .is_some_and(|dst| *dst == root(source))
            && source.file_name().is_some_and(|name| {
                fs::symlink_metadata(destination.join(name))
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            })
        {
            files += 1;
            continue;
        }
        if !meta.is_dir() || is_reparse(&meta) {
            files += 1;
            bytes = bytes.saturating_add(meta.len());
            continue;
        }
        // One directory iterator per nesting level bounds memory even
        // for a very wide tree. Do not intentionally traverse reparse points.
        let Ok(read) = fs::read_dir(source) else {
            return None;
        };
        let mut pending = vec![read];
        while let Some(read) = pending.last_mut() {
            count_entry()?;
            let Some(item) = read.next() else {
                pending.pop();
                continue;
            };
            let Ok(item) = item else {
                return None;
            };
            let Ok(m) = item.metadata() else {
                return None;
            };
            if is_reparse(&m) {
                continue;
            }
            if descriptions && compat::is_description_file(&item.file_name().to_string_lossy()) {
                // A later ReplaceFolder decision moves the raw sidecar,
                // whereas an ordinary merge consumes description records.
                // Do not publish a fixed total before that decision exists.
                if moving {
                    return None;
                }
                continue;
            }
            if m.is_dir() {
                let child = item.path();
                let Ok(meta) = fs::symlink_metadata(&child) else {
                    return None;
                };
                if !meta.is_dir() || is_reparse(&meta) {
                    return None;
                }
                if pending.len() >= 256 {
                    return None;
                }
                match fs::read_dir(child) {
                    Ok(read) => pending.push(read),
                    Err(_) => return None,
                }
            } else {
                files += 1;
                bytes = bytes.saturating_add(m.len());
            }
        }
    }
    Some((files, bytes))
}
/// Totals for the delete progress window (original GetFileListToWork FUN_00413ac4, mode 2). `with_folders`: also count folders and links,
/// as permanent delete reports them done; otherwise (shred) only regular files with their bytes. Links are never followed and
/// `skipped` subtrees are left out.
/// Precomputed keys for the advisory delete totals. Actual deletion still
/// uses its original fresh protection checks. Preserve legacy path matching
/// including WSL spelling aliases, Unicode case folding, and boundaries.
struct ProgressSkipRoots<'a> {
    roots: &'a [PathBuf],
    absolute: std::collections::HashSet<String>,
    ordinary: std::collections::HashSet<String>,
    wsl: std::collections::HashSet<String>,
    relative: Vec<&'a Path>,
    mapped: Vec<&'a Path>,
}
fn progress_path_key(path: &Path) -> String {
    literal_guard_key(&std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()))
}
fn progress_wsl_key(path: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        crate::wsl_path::parse(path).map(|p| p.key())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}
fn progress_key_contains(path: &str, roots: &std::collections::HashSet<String>) -> bool {
    if roots.is_empty() {
        return false;
    }
    if roots.contains(path) {
        return true;
    }
    path.match_indices('\\')
        .any(|(end, _)| roots.contains(&path[..end]))
}
impl<'a> ProgressSkipRoots<'a> {
    fn new(paths: &'a [PathBuf]) -> Self {
        let mut keys = Self {
            roots: paths,
            absolute: Default::default(),
            ordinary: Default::default(),
            wsl: Default::default(),
            relative: Vec::new(),
            mapped: Vec::new(),
        };
        for path in paths {
            if path.is_absolute() {
                if live_mapped_guard_key(path).is_some() {
                    keys.mapped.push(path);
                }
                let key = progress_path_key(path);
                if let Some(wsl) = progress_wsl_key(path) {
                    keys.wsl.insert(wsl);
                } else {
                    keys.ordinary.insert(key.clone());
                }
                keys.absolute.insert(key);
            } else {
                keys.relative.push(path);
            }
        }
        keys
    }
    fn contains(&self, path: &Path) -> bool {
        if !self.roots.is_empty() && live_mapped_guard_key(path).is_some() {
            return self.roots.iter().any(|root| same_or_inside(path, root));
        }
        if !self.absolute.is_empty() {
            let key = progress_path_key(path);
            if let Some(wsl) = progress_wsl_key(path) {
                if progress_key_contains(&wsl, &self.wsl)
                    || progress_key_contains(&key, &self.ordinary)
                {
                    return true;
                }
            } else if progress_key_contains(&key, &self.absolute) {
                return true;
            }
        }
        self.relative
            .iter()
            .chain(&self.mapped)
            .any(|root| same_or_inside(path, root))
    }
}
/// Exact index for protected deletion. Only literal absolute path keys
/// participate in the fast path; relative roots keep their original live
/// normalization, and any parsed WSL path uses the original comparison.
/// In particular, a changed drive mapping cannot turn an excluded Linux
/// entry into a deletion candidate through a cached alias.
struct DeleteSkipRoots<'a> {
    roots: &'a [PathBuf],
    absolute: std::collections::HashSet<String>,
    relative: Vec<&'a Path>,
    mapped: Vec<&'a Path>,
    #[cfg(test)]
    force_linear: bool,
}
impl<'a> DeleteSkipRoots<'a> {
    fn new(roots: &'a [PathBuf]) -> Self {
        let mut result = Self {
            roots,
            absolute: Default::default(),
            relative: Vec::new(),
            mapped: Vec::new(),
            #[cfg(test)]
            force_linear: false,
        };
        for root in roots {
            if root.is_absolute() {
                if live_mapped_guard_key(root).is_some() {
                    result.mapped.push(root);
                }
                result.absolute.insert(progress_path_key(root));
            } else {
                result.relative.push(root);
            }
        }
        result
    }
    fn contains(&self, path: &Path, top_level: bool) -> bool {
        if self.roots.is_empty() {
            return false;
        }
        let exact = |root: &Path| {
            if top_level {
                delete_path_contains(path, root)
            } else {
                same_or_inside(path, root)
            }
        };
        #[cfg(test)]
        if self.force_linear {
            return self.roots.iter().any(|root| exact(root));
        }
        // A path that parses as WSL must not use a case-folded literal
        // index: top-level deletion uses exact Linux components while
        // recursive fallback deliberately retains its legacy rule.
        #[cfg(windows)]
        if crate::wsl_path::parse(path).is_some() || live_mapped_guard_key(path).is_some() {
            return self.roots.iter().any(|root| exact(root));
        }
        (!self.absolute.is_empty()
            && progress_key_contains(&progress_path_key(path), &self.absolute))
            || self
                .relative
                .iter()
                .chain(&self.mapped)
                .any(|root| exact(root))
    }
}

#[test]
fn destructive_skip_index_matches_original_predicates() {
    let paths = [
        r"C:\Data",
        r"C:\Data\a",
        r"C:\Data2",
        r"c:\DATA\A",
        r"C:\Data\..\Other",
        r"C:\",
        r".\a",
        r".\a\..\b",
        r"\\server\share\folder",
        r"\\server\share\folder2",
        r"\\wsl$\Ubuntu\home\A",
        r"\\wsl.localhost\Ubuntu\home\a\b",
        r"\\?\UNC\wsl.localhost\Ubuntu\home\A",
        r"\\wsl.localhost\Ubuntu\",
        r"\\wsl.localhost\Other\home\A",
        "C:\\\u{00c9}",
        "C:\\\u{00e9}\\file",
    ];
    for a in paths {
        for b in paths {
            let roots = [PathBuf::from(a), PathBuf::from(b)];
            let index = DeleteSkipRoots::new(&roots);
            for p in paths {
                let path = Path::new(p);
                assert_eq!(
                    index.contains(path, true),
                    roots.iter().any(|r| delete_path_contains(path, r)),
                    "{p} vs {a}, {b}"
                );
                assert_eq!(
                    index.contains(path, false),
                    roots.iter().any(|r| same_or_inside(path, r)),
                    "{p} vs {a}, {b}"
                );
            }
        }
    }
}

#[test]
fn batch5331_progress_skip_keys_match_legacy_boundaries_and_aliases() {
    let paths = [
        r"C:\Data",
        r"C:\Data\a",
        r"C:\Data2",
        r"c:\DATA\A",
        r"C:\Data\..\Other",
        r"C:\",
        r".\a",
        r".\a\..\b",
        r"\\server\share\folder",
        r"\\server\share\folder2",
        r"\\wsl$\Ubuntu\home\A",
        r"\\wsl.localhost\Ubuntu\home\a\b",
        "C:\\\u{00c9}",
        "C:\\\u{00e9}\\file",
    ];
    for root in paths {
        let roots = [PathBuf::from(root)];
        let keys = ProgressSkipRoots::new(&roots);
        for p in paths {
            assert_eq!(
                keys.contains(Path::new(p)),
                same_or_inside(Path::new(p), &roots[0]),
                "{p} vs {root}"
            );
        }
    }
}
#[test]
fn indexed_progress_skip_mixed_roots_match_legacy() {
    let paths = [
        r"C:\Data",
        r"C:\Data\a",
        r"C:\Data2",
        r"c:\DATA\A",
        r"C:\Data\..\Other",
        r"C:\",
        r".\a",
        r".\a\..\b",
        r"\\server\share\folder",
        r"\\server\share\folder2",
        r"\\wsl$\Ubuntu\home\A",
        r"\\wsl.localhost\Ubuntu\home\a\b",
        r"\\?\UNC\wsl.localhost\Ubuntu\home\A",
        r"\\wsl.localhost\Ubuntu\",
        r"\\wsl.localhost\Other\home\A",
        "C:\\\u{00c9}",
        "C:\\\u{00e9}\\file",
    ];
    // Every pair of roots exercises the mixed ordinary/WSL/relative
    // rules, including component boundaries and the fallback comparison.
    for a in paths {
        for b in paths {
            let roots = [PathBuf::from(a), PathBuf::from(b)];
            let index = ProgressSkipRoots::new(&roots);
            for path in paths {
                assert_eq!(
                    index.contains(Path::new(path)),
                    roots.iter().any(|r| same_or_inside(Path::new(path), r)),
                    "{path} vs {a}, {b}"
                );
            }
        }
    }
    let roots = (0..10000)
        .map(|i| format!("c:\\root\\folder-{i:05}"))
        .collect::<std::collections::HashSet<_>>();
    let start = Instant::now();
    for i in 0..10000 {
        assert!(progress_key_contains(
            &format!("c:\\root\\folder-{i:05}\\nested\\file"),
            &roots
        ));
        assert!(!progress_key_contains(
            &format!("c:\\root\\folder-{i:05}-other\\file"),
            &roots
        ));
    }
    println!(
        "PROGRESS_SKIP 10000 roots, 20000 membership checks {:.3}ms",
        start.elapsed().as_secs_f64() * 1000.0
    );
}
fn delete_totals(
    sources: &[PathBuf],
    skipped: &[PathBuf],
    with_folders: bool,
    cancel: &AtomicBool,
) -> Option<(u64, u64)> {
    delete_totals_before(
        sources,
        skipped,
        with_folders,
        cancel,
        Instant::now() + PROGRESS_SCAN_TIME,
    )
}

fn delete_totals_before(
    sources: &[PathBuf],
    skipped: &[PathBuf],
    with_folders: bool,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Option<(u64, u64)> {
    struct Scan<'a> {
        remaining: usize,
        deadline: Instant,
        cancel: &'a AtomicBool,
        skipped: ProgressSkipRoots<'a>,
        with_folders: bool,
        files: u64,
        bytes: u64,
    }

    impl Scan<'_> {
        fn visit(&mut self, path: &Path, depth: usize, listed: Option<fs::Metadata>) -> Option<()> {
            self.remaining = self.remaining.checked_sub(1)?;
            if depth > 256 || self.cancel.load(Ordering::Relaxed) || Instant::now() >= self.deadline
            {
                return None;
            }
            if self.skipped.contains(path) {
                return Some(());
            }
            let Some(m) = listed.or_else(|| fs::symlink_metadata(path).ok()) else {
                return Some(());
            };
            if is_reparse(&m) {
                self.files += u64::from(self.with_folders);
            } else if m.is_dir() {
                self.files += u64::from(self.with_folders);
                if let Ok(mut children) = fs::read_dir(path) {
                    loop {
                        // Bound discovery as well as processing. In particular
                        // do not collect a wide directory before testing the budget.
                        if self.remaining == 0
                            || self.cancel.load(Ordering::Relaxed)
                            || Instant::now() >= self.deadline
                        {
                            return None;
                        }
                        match children.next() {
                            Some(Ok(item)) => {
                                // Windows read_dir already returned no-follow
                                // metadata. This count is for progress only;
                                // the actual delete still verifies fresh data.
                                self.visit(&item.path(), depth + 1, item.metadata().ok())?;
                            }
                            Some(Err(_)) => self.remaining -= 1,
                            None => break,
                        }
                    }
                }
            } else {
                self.files += 1;
                self.bytes = self.bytes.saturating_add(m.len());
            }
            Some(())
        }
    }

    // Counting is only for the progress display, not the separate protected
    // item confirmation or the operation's safety checks. Never report a
    // partial count: the UI already handles unknown totals.
    if skipped.len() > PROGRESS_SCAN_LIMIT || cancel.load(Ordering::Relaxed) {
        return None;
    }
    let mut scan = Scan {
        remaining: PROGRESS_SCAN_LIMIT,
        deadline,
        cancel,
        skipped: ProgressSkipRoots::new(skipped),
        with_folders,
        files: 0,
        bytes: 0,
    };
    for source in sources {
        scan.visit(source, 0, None)?;
    }
    Some((scan.files, scan.bytes))
}
/// Reject reparse points in every existing component, including destination ancestors.
pub fn ensure_plain_path(path: &Path) -> Result<(), String> {
    plain_metadata(path).map(|_| ())
}

/// Validate all existing path components and return the already checked leaf.
pub(crate) fn plain_metadata(path: &Path) -> Result<Option<fs::Metadata>, String> {
    let mut metadata = None;
    #[cfg(windows)]
    let mut wide = AncestorPathBuffer::default();
    for (index, p) in path.ancestors().enumerate() {
        // Only the leaf needs full Metadata (size, timestamps, permissions).
        // On Windows, querying every existing ancestor with symlink_metadata
        // repeatedly opened the same directory chain for each file copied,
        // especially costly for many small files and SMB shares.
        //
        // GetFileAttributesW reports FILE_ATTRIBUTE_REPARSE_POINT for
        // symbolic links and junctions without opening a metadata handle.
        // Keep the original symlink_metadata path as fallback on API failure
        // (including long paths) and still validate the leaf by the original
        // method. This does NOT cache ancestor safety between files.
        #[cfg(windows)]
        if index != 0 {
            check_plain_ancestor_windows(p, &mut wide)?;
            continue;
        }
        match fs::symlink_metadata(p) {
            Ok(m) if is_reparse(&m) => {
                return Err(format!("Reparse point is not allowed: {}", p.display()));
            }
            Ok(m) if index == 0 => metadata = Some(m),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(metadata)
}

#[cfg(windows)]
struct AncestorPathBuffer {
    inline: [u16; 260],
    overflow: Vec<u16>,
}
#[cfg(windows)]
impl Default for AncestorPathBuffer {
    fn default() -> Self {
        Self {
            inline: [0; 260],
            overflow: Vec::new(),
        }
    }
}
#[cfg(windows)]
impl AncestorPathBuffer {
    fn encode(&mut self, path: &Path) -> &[u16] {
        use std::os::windows::ffi::OsStrExt;
        // OsStr::len is an upper bound on the number of UTF-16 units.
        // Long/WTF-8 paths use the unchanged, reusable Vec fallback.
        if path.as_os_str().len() < self.inline.len() {
            let mut count = 0;
            for unit in path.as_os_str().encode_wide() {
                self.inline[count] = unit;
                count += 1;
            }
            self.inline[count] = 0;
            &self.inline[..=count]
        } else {
            self.overflow.clear();
            self.overflow
                .extend(path.as_os_str().encode_wide().chain(Some(0)));
            &self.overflow
        }
    }
}
#[cfg(windows)]
#[test]
fn short_ancestor_paths_use_inline_storage_and_long_paths_preserve_utf16() {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let mut buffer = AncestorPathBuffer::default();
    let short = PathBuf::from("C:\\folder\\\u{ac00}\u{1f600}");
    let long = PathBuf::from(format!("C:\\{}", "long-path\\".repeat(40)));
    let lone = PathBuf::from(std::ffi::OsString::from_wide(&[67, 58, 92, 0xd800, 120]));
    for path in [&short, &lone, &long, &short, &long] {
        let expected: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        assert_eq!(buffer.encode(path), expected);
        if path == &long {
            assert!(buffer.overflow.capacity() >= expected.len());
        }
    }
    let mut inline = AncestorPathBuffer::default();
    let _ = inline.encode(&short);
    assert_eq!(inline.overflow.capacity(), 0);
}
#[cfg(windows)]
fn check_plain_ancestor_windows(
    path: &Path,
    buffer: &mut AncestorPathBuffer,
) -> Result<(), String> {
    use windows_sys::Win32::Storage::FileSystem::GetFileAttributesW;

    let wide = buffer.encode(path);
    // SAFETY: wide is NUL-terminated and valid until the synchronous API
    // returns. Do not follow/reuse a previously validated ancestor.
    let attributes = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attributes != u32::MAX {
        if attributes & 0x400 != 0 {
            return Err(format!("Reparse point is not allowed: {}", path.display()));
        }
        return Ok(());
    }
    // Match the old symlink_metadata semantics for long paths, missing
    // components, access denial and devices the Win32 API treats differently.
    match fs::symlink_metadata(path) {
        Ok(m) if is_reparse(&m) => Err(format!("Reparse point is not allowed: {}", path.display())),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}
pub fn is_reparse(m: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        m.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        m.file_type().is_symlink()
    }
}
pub fn list_dir(path: &Path, show_hidden: bool) -> Result<Vec<Entry>, String> {
    list_dir_with_cancel(path, show_hidden, None)
}
pub fn list_dir_with_cancel(
    path: &Path,
    show_hidden: bool,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    visit_dir_with_metadata(path, show_hidden, cancel, |entry, _| {
        entries.push(entry);
        Ok(())
    })?;
    Ok(entries)
}

/// Read-only enumeration: Windows DirEntry metadata already contains the
/// no-follow attributes, file size and timestamps. Consumers that mutate
/// files must still perform fresh path/handle validation before writing.
pub(crate) fn visit_dir_with_metadata(
    path: &Path,
    show_hidden: bool,
    cancel: Option<&AtomicBool>,
    mut visit: impl FnMut(Entry, fs::Metadata) -> Result<(), String>,
) -> Result<(), String> {
    if let Some(cancel) = cancel {
        check_cancel(cancel)?;
    }
    ensure_plain_path(path)?;
    for item in fs::read_dir(path).map_err(|e| e.to_string())? {
        if let Some(cancel) = cancel {
            check_cancel(cancel)?;
        }
        let item = item.map_err(|e| e.to_string())?;
        // On Windows DirEntry::metadata uses the values FindNextFileW gave (attributes, size, times) as is and does not follow links
        // (same meaning as symlink_metadata). Much faster on large folders than symlink_metadata, which opens each file.
        let m = item.metadata().map_err(|e| e.to_string())?;
        #[cfg(windows)]
        let attributes = {
            use std::os::windows::fs::MetadataExt;
            m.file_attributes()
        };
        #[cfg(not(windows))]
        let attributes = if item.file_name().to_string_lossy().starts_with('.') {
            2
        } else {
            0
        };
        let hidden = attributes & 2 != 0;
        // C# ListLocal: with hidden display off, items with hidden or system attributes are skipped (AttributesToSkip Hidden | System).
        if show_hidden || attributes & (2 | 4) == 0 {
            // DirEntry::path joins the enumeration root and file_name.
            // Obtain that filename only once, and keep its native spelling
            // for filesystem operations even when the display is lossy.
            let file_name = item.file_name();
            let item_path = listing_child_path(path, &file_name);
            let name = file_name
                .into_string()
                .unwrap_or_else(|s| s.to_string_lossy().into_owned());
            visit(
                Entry {
                    path: item_path,
                    name,
                    is_dir: m.is_dir(),
                    size: if m.is_dir() { 0 } else { m.len() },
                    modified: m.modified().ok(),
                    hidden,
                    attributes,
                    drive: false,
                },
                m,
            )?;
        }
    }
    Ok(())
}
pub(crate) fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Cancelled".into())
    } else {
        Ok(())
    }
}
/// Keep ordinary source content stable against concurrent Windows writers.
pub(crate) fn open_read(path: &Path) -> Result<File, String> {
    open_read_with_hint(path, false)
}
pub(crate) fn open_read_sequential(path: &Path, bytes: u64) -> Result<File, String> {
    open_read_with_hint(path, bytes >= 1024 * 1024)
}
fn open_read_with_hint(path: &Path, sequential: bool) -> Result<File, String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1);
        if sequential {
            options.custom_flags(0x08000000); // FILE_FLAG_SEQUENTIAL_SCAN
        }
    }
    options.open(path).map_err(|e| e.to_string())
}

/// Pin the destination while changing its read-only flag, then keep one
/// read/write handle from prefix validation through append and rollback.
/// The Windows reopen refers to the same file object, never a new path lookup.
fn open_resume_target(path: &Path) -> Result<(File, fs::Permissions), String> {
    #[cfg(windows)]
    let pinned = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
            FILE_WRITE_ATTRIBUTES,
        };
        OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|e| e.to_string())?
    };
    #[cfg(not(windows))]
    let pinned = File::open(path).map_err(|e| e.to_string())?;
    let metadata = pinned.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || is_reparse(&metadata) {
        return Err("Only ordinary files can resume a partial copy".into());
    }
    let original = metadata.permissions();
    if original.readonly() {
        let mut writable = original.clone();
        writable.set_readonly(false);
        pinned
            .set_permissions(writable)
            .map_err(|e| e.to_string())?;
    }
    #[cfg(windows)]
    let opened = {
        use std::os::windows::io::{AsRawHandle, FromRawHandle};
        use windows_sys::Win32::{
            Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
            Storage::FileSystem::{FILE_SHARE_READ, ReOpenFile},
        };
        // Attribute-only access does not impose a data-write sharing
        // requirement. The pinned handle excludes delete/rename, while
        // this handle additionally excludes competing content writers.
        let handle = unsafe {
            ReOpenFile(
                pinned.as_raw_handle(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ,
                0,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            Err(std::io::Error::last_os_error())
        } else {
            // SAFETY: ReOpenFile returned a new owned handle; File closes it.
            Ok(unsafe { File::from_raw_handle(handle) })
        }
    };
    #[cfg(not(windows))]
    let opened = OpenOptions::new().read(true).write(true).open(path);
    match opened {
        Ok(file) => Ok((file, original)),
        Err(error) => {
            if original.readonly()
                && let Err(restore) = pinned.set_permissions(original)
            {
                return Err(format!(
                    "{error} (the original read-only flag could not be restored: {restore})"
                ));
            }
            Err(error.to_string())
        }
    }
}

/// Acquire DELETE on the same source handle used for copying. If a
/// competing reader or filesystem denies it, copy without deleting the
/// source rather than later deleting an unverified path.
#[cfg(windows)]
fn open_move_directory(path: &Path) -> Result<(File, Result<(), String>), String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    ensure_plain_path(path)?;
    let mut options = OpenOptions::new();
    options
        .access_mode(FILE_READ_ATTRIBUTES | DELETE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    let (handle, right) = match options.open(path) {
        Ok(file) => (file, Ok(())),
        Err(error) => {
            options.access_mode(FILE_READ_ATTRIBUTES);
            (
                options.open(path).map_err(|e| e.to_string())?,
                Err(error.to_string()),
            )
        }
    };
    let meta = handle.metadata().map_err(|e| e.to_string())?;
    if !meta.is_dir() || is_reparse(&meta) {
        return Err("Move source directory changed".into());
    }
    Ok((handle, right))
}

pub(crate) fn open_transfer_source(
    path: &Path,
    bytes: u64,
    moving: bool,
) -> Result<(File, Result<(), String>), String> {
    #[cfg(windows)]
    if moving {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::{
            Foundation::GENERIC_READ,
            Storage::FileSystem::{
                DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_SEQUENTIAL_SCAN, FILE_SHARE_READ,
            },
        };
        let mut options = OpenOptions::new();
        let flags = FILE_FLAG_OPEN_REPARSE_POINT
            | if bytes >= 1024 * 1024 {
                FILE_FLAG_SEQUENTIAL_SCAN
            } else {
                0
            };
        options
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(flags)
            .access_mode(GENERIC_READ | DELETE);
        let (file, delete_right) = match options.open(path) {
            Ok(file) => (file, Ok(())),
            Err(error) => {
                options.access_mode(GENERIC_READ);
                (
                    options.open(path).map_err(|e| e.to_string())?,
                    Err(error.to_string()),
                )
            }
        };
        let actual = file.metadata().map_err(|e| e.to_string())?;
        if !actual.is_file() || is_reparse(&actual) {
            return Err("Only ordinary files and directories can be copied".into());
        }
        return Ok((file, delete_right));
    }
    #[cfg(not(windows))]
    let _ = moving;
    Ok((open_read_sequential(path, bytes)?, Ok(())))
}

/// Identity of the opened ordinary object, not a separate path lookup.
/// A zero file index or a reparse point cannot authorize later deletion.
pub(crate) fn file_object_identity(file: &File) -> Option<(u32, u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return None;
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    let created = (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
        | u64::from(info.ftCreationTime.dwLowDateTime);
    (index != 0).then_some((info.dwVolumeSerialNumber, index, created))
}

pub(crate) fn finish_transfer_source(
    file: File,
    source: &Path,
    delete_right: Result<(), String>,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
        };
        let _ = source;
        // Keep the original operating-system error (including the sharing
        // violation or access denial) instead of adding an untranslated UI string.
        delete_right?;
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
        // The source read handle still excludes competing writes and deletes.
        // Mark precisely the opened link for deletion after target commit.
        if unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileDispositionInfo,
                (&disposition as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of_val(&disposition) as u32,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error().to_string());
        }
        drop(file);
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = delete_right;
        drop(file);
        fs::remove_file(source).map_err(|e| e.to_string())
    }
}

pub(crate) fn unique_path(parent: &Path, prefix: &str) -> PathBuf {
    // Skip names left by an earlier process that used the same number (PID) (e.g. %TEMP%\NDR\.ndr-entry-PID-0).
    // Numbers never collide within one process, and two processes with the same PID cannot exist at once.
    loop {
        let candidate = next_temporary_path(parent, prefix);
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
}

fn next_temporary_path(parent: &Path, prefix: &str) -> PathBuf {
    use std::sync::atomic::AtomicU64;
    static ID: AtomicU64 = AtomicU64::new(0);
    parent.join(format!(
        ".ndr-{}-{}-{}",
        prefix,
        std::process::id(),
        ID.fetch_add(1, Ordering::Relaxed)
    ))
}

fn create_copy_stage(parent: &Path, pin: bool) -> Result<(PathBuf, File), String> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    if pin {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        // Speculative stages wait in a bounded queue. Deny competing
        // writers and renames until the coordinator is ready to commit.
        options.share_mode(FILE_SHARE_READ);
    }
    #[cfg(not(windows))]
    let _ = pin;
    loop {
        let path = next_temporary_path(parent, "copy");
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.to_string()),
        }
    }
}
/// Only an exclusively created staging file is owned by this guard.
/// A cancelled, failed or unconsumed speculative copy never publishes it.
struct CopyStage {
    path: PathBuf,
    output: Option<File>,
    committed: bool,
}
impl CopyStage {
    fn close(&mut self) {
        drop(self.output.take());
    }
}
impl Drop for CopyStage {
    fn drop(&mut self) {
        self.close();
        if !self.committed
            && let Ok(metadata) = fs::symlink_metadata(&self.path)
        {
            clear_read_only(&self.path, &metadata);
            let _ = fs::remove_file(&self.path);
        }
    }
}
struct PreparedCopy {
    stage: CopyStage,
    input: File,
    delete_right: Result<(), String>,
    len: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CopyStagePolicy {
    Serial,
    Selected,
    Directory,
}

/// Ordinary copy and the bounded parallel preparation path share the
/// same source validation, metadata and durability rules. Publication is
/// deliberately separate, so workers cannot overwrite or delete a file.
fn prepare_regular_copy(
    source: &Path,
    target: &Path,
    metadata: &fs::Metadata,
    moving: bool,
    clear_readonly: bool,
    policy: CopyStagePolicy,
    buffer: &mut Vec<u8>,
    cancel: &AtomicBool,
    language: Option<&crate::compat::Language>,
    mut report: impl FnMut(u64),
) -> Result<PreparedCopy, String> {
    check_cancel(cancel)?;
    let pin_stage = policy != CopyStagePolicy::Serial;
    let (mut input, delete_right) = open_transfer_source(source, metadata.len(), moving)?;
    let (path, file) =
        create_copy_stage(target.parent().ok_or("No destination parent")?, pin_stage)?;
    let mut stage = CopyStage {
        path,
        output: Some(file),
        committed: false,
    };
    let output = stage.output.as_mut().unwrap();
    // Speculative workers retain their scratch buffers across files.
    // Growing the eligible file size must not grow the worker RAM cap.
    let buffer_cap = if pin_stage { 256 * 1024 } else { 1024 * 1024 };
    let buffer_len = metadata.len().clamp(4096, buffer_cap) as usize;
    if buffer.len() < buffer_len {
        buffer.resize(buffer_len, 0);
    }
    let mut copied = 0u64;
    while copied < metadata.len() {
        check_cancel(cancel)?;
        let want = (metadata.len() - copied).min(buffer_len as u64) as usize;
        let count = match input.read(&mut buffer[..want]) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result.map_err(|e| e.to_string())?,
        };
        if count == 0 {
            break;
        }
        output
            .write_all(&buffer[..count])
            .map_err(|e| e.to_string())?;
        copied += count as u64;
        report(count as u64);
    }
    let final_source = input.metadata().map_err(|e| e.to_string())?;
    if copied != metadata.len()
        || final_source.len() != metadata.len()
        || final_source.modified().ok() != metadata.modified().ok()
    {
        return Err(Diag::SourceChanged.render(language));
    }
    preserve_copy_metadata(
        output,
        metadata,
        clear_readonly,
        policy == CopyStagePolicy::Directory,
    )?;
    if moving {
        check_cancel(cancel)?;
        output.sync_all().map_err(|e| e.to_string())?;
    }
    if !pin_stage {
        stage.close();
    }
    check_cancel(cancel)?;
    Ok(PreparedCopy {
        stage,
        input,
        delete_right,
        len: copied,
    })
}

const PARALLEL_COPY_MIN: usize = 32;
const PARALLEL_COPY_MAX_FILE: u64 = 256 * 1024;
const PARALLEL_DIRECTORY_MAX_FILE: u64 = 1024 * 1024;

#[cfg(all(test, windows))]
static LEGACY_COPY_METADATA: AtomicBool = AtomicBool::new(false);
#[cfg(all(test, windows))]
static COMBINED_COPY_METADATA_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// The ordinary local speculative stage already holds a writable handle.
/// Preserve its three timestamps and ordinary attributes in one request.
/// Unusual flags, zero/invalid times, serial/redirected providers and any
/// rejected native request retain the original metadata path.
fn preserve_copy_metadata(
    output: &File,
    metadata: &fs::Metadata,
    clear_readonly: bool,
    pinned_local_stage: bool,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        // The legacy permission setter treats zero attributes specially.
        // Preserve that behavior by keeping read-only clearing on its
        // original path; optical-drive copies never use this pipeline.
        let combined = pinned_local_stage && !clear_readonly;
        #[cfg(test)]
        let combined = combined && !LEGACY_COPY_METADATA.load(Ordering::Relaxed);
        if combined {
            use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_BASIC_INFO, FileBasicInfo, SetFileInformationByHandle,
            };
            const ORDINARY: u32 = 0x01 | 0x02 | 0x04 | 0x20 | 0x80;
            let attributes = metadata.file_attributes();
            if metadata.is_file()
                && attributes != 0
                && attributes & !ORDINARY == 0
                && metadata.accessed().is_ok()
                && metadata.modified().is_ok()
                && [
                    metadata.creation_time(),
                    metadata.last_access_time(),
                    metadata.last_write_time(),
                ]
                .iter()
                .all(|&t| t != 0 && t <= i64::MAX as u64)
            {
                let info = FILE_BASIC_INFO {
                    CreationTime: metadata.creation_time() as i64,
                    LastAccessTime: metadata.last_access_time() as i64,
                    LastWriteTime: metadata.last_write_time() as i64,
                    ChangeTime: 0,
                    FileAttributes: attributes,
                };
                // SAFETY: info is initialized and the stage handle remains
                // open and exclusively owned for the synchronous call.
                if unsafe {
                    SetFileInformationByHandle(
                        output.as_raw_handle(),
                        FileBasicInfo,
                        (&info as *const FILE_BASIC_INFO).cast(),
                        std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                    )
                } != 0
                {
                    #[cfg(test)]
                    COMBINED_COPY_METADATA_COUNT.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                }
            }
        }
    }
    #[cfg(not(windows))]
    let _ = pinned_local_stage;
    preserve_times(output, metadata)?;
    let mut permissions = metadata.permissions();
    if clear_readonly {
        permissions.set_readonly(false);
    }
    output
        .set_permissions(permissions)
        .map_err(|e| e.to_string())
}

/// A bounded count avoids probing the storage device for small directories
/// and for workloads that cannot benefit from the medium-file pipeline.
fn medium_lookahead_candidate(entries: &[(std::ffi::OsString, InventoryEntry)]) -> bool {
    entries.iter().filter(|(_,entry)| matches!(entry,InventoryEntry::File(n) if *n>PARALLEL_COPY_MAX_FILE && *n<=PARALLEL_DIRECTORY_MAX_FILE)).take(PARALLEL_COPY_MIN).count()==PARALLEL_COPY_MIN
}
fn directory_copy_prepare_limit(
    source: &Path,
    target: &Path,
    entries: &[(std::ffi::OsString, InventoryEntry)],
) -> u64 {
    #[cfg(test)]
    if let Some(limit) = COPY_PREPARE_LIMIT.with(|c| c.get()) {
        return limit;
    }
    // Enumeration already supplied sizes here. Larger lookahead stages
    // were beneficial for an entire mixed-size folder but not for a list
    // of individually selected paths. Require a meaningful group of
    // medium files and known fast media on both ends before widening.
    #[cfg(windows)]
    if medium_lookahead_candidate(entries)
        && crate::native::folder_size_media(source) == crate::native::FolderSizeMedia::Fast
        && crate::native::folder_size_media(target) == crate::native::FolderSizeMedia::Fast
    {
        return PARALLEL_DIRECTORY_MAX_FILE;
    }
    #[cfg(not(windows))]
    let _ = (source, target, entries);
    PARALLEL_COPY_MAX_FILE
}
static PARALLEL_COPY_ACTIVE: AtomicBool = AtomicBool::new(false);
struct ParallelCopyLease;
impl ParallelCopyLease {
    fn acquire() -> Option<Self> {
        PARALLEL_COPY_ACTIVE
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self)
    }
}
impl Drop for ParallelCopyLease {
    fn drop(&mut self) {
        PARALLEL_COPY_ACTIVE.store(false, Ordering::Release);
    }
}
#[cfg(test)]
thread_local! {
    static FORCE_SERIAL_COPY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static COPY_PREPARE_LIMIT: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static PARALLEL_COPY_PREPARED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
#[cfg(windows)]
fn fixed_local_copy_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    use std::ptr::null_mut;
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};
    let Ok(path) = std::path::absolute(path) else {
        return false;
    };
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let letter = match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter,
        _ => return false,
    };
    let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
    if unsafe { GetDriveTypeW(root.as_ptr()) } != 3 {
        return false;
    }
    // WinFsp/Vault and other virtual volumes may also report DRIVE_FIXED.
    // An unknown filesystem must use the established serial path.
    let mut filesystem = [0u16; 32];
    if unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            filesystem.as_mut_ptr(),
            filesystem.len() as u32,
        )
    } == 0
    {
        return false;
    }
    let len = filesystem
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(filesystem.len());
    let name = String::from_utf16_lossy(&filesystem[..len]);
    matches!(
        name.as_str(),
        "NTFS" | "ReFS" | "REFS" | "FAT" | "FAT32" | "exFAT" | "EXFAT"
    )
}
#[cfg(not(windows))]
fn fixed_local_copy_path(_: &Path) -> bool {
    false
}

fn parallel_copy_workers(source: &Path, target: &Path, count: usize) -> usize {
    #[cfg(test)]
    if FORCE_SERIAL_COPY.with(|flag| flag.get()) {
        return 0;
    }
    if count < PARALLEL_COPY_MIN || !fixed_local_copy_path(source) || !fixed_local_copy_path(target)
    {
        return 0;
    }
    std::thread::available_parallelism().map_or(0, |n| n.get().min(4))
}

fn copy_stage_name(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes()
        .get(..10)
        .is_some_and(|p| p.eq_ignore_ascii_case(b".ndr-copy-"))
}

fn prepare_local_leaf(
    source: &Path,
    target: &Path,
    name: &std::ffi::OsStr,
    entry: InventoryEntry,
    max_file: u64,
    policy: CopyStagePolicy,
    scratch: &mut Vec<u8>,
    cancel: &AtomicBool,
    language: Option<&crate::compat::Language>,
) -> Option<PreparedCopy> {
    if cancel.load(Ordering::Relaxed)
        || matches!(entry, InventoryEntry::File(n) if n > max_file)
        || copy_stage_name(name)
    {
        return None;
    }
    let source = listing_child_path(source, name);
    let target = listing_child_path(target, name);
    // Enumeration data is advisory only. No speculative conflict
    // resolution, permission changes or source removal.
    let metadata = plain_metadata(&source).ok().flatten()?;
    if !metadata.is_file()
        || metadata.len() > max_file
        || !matches!(plain_metadata(&target), Ok(None))
    {
        return None;
    }
    prepare_regular_copy(
        &source,
        &target,
        &metadata,
        false,
        false,
        policy,
        scratch,
        cancel,
        language,
        |_| {},
    )
    .ok()
}

/// Ordered, bounded lookahead. Each worker can queue one ready stage
/// and prepare at most one more. The caller remains the sole publisher
/// and conflict responder. Drop all receivers before joining on error.
fn with_copy_pipeline<T>(
    source: &Path,
    target: &Path,
    entries: &[(std::ffi::OsString, InventoryEntry)],
    workers: usize,
    max_file: u64,
    policy: CopyStagePolicy,
    cancel: &AtomicBool,
    language: Option<&crate::compat::Language>,
    consume: impl FnOnce(&[mpsc::Receiver<Option<PreparedCopy>>]) -> T,
) -> T {
    debug_assert!(workers >= 2);
    debug_assert!(max_file <= PARALLEL_DIRECTORY_MAX_FILE);
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        let mut receivers = Vec::with_capacity(workers);
        for worker in 0..workers {
            let (tx, rx) = mpsc::sync_channel(1);
            receivers.push(rx);
            // A failed spawn drops its sender; that lane then uses the
            // serial fallback, without losing any file in the order.
            if let Ok(handle) = std::thread::Builder::new().spawn_scoped(scope, move || {
                let mut scratch = Vec::new();
                for (name, entry) in entries.iter().skip(worker).step_by(workers) {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let ready = prepare_local_leaf(
                        source,
                        target,
                        name,
                        *entry,
                        max_file,
                        policy,
                        &mut scratch,
                        cancel,
                        language,
                    );
                    if tx.send(ready).is_err() {
                        break;
                    }
                }
            }) {
                handles.push(handle);
            }
        }
        let result = consume(&receivers);
        // Before joining, close the bounded channels even when the
        // consumer stopped on a conflict, error or cancellation.
        drop(receivers);
        for handle in handles {
            let _ = handle.join();
        }
        result
    })
}

/// Own cleanup only after exclusive creation succeeds. The payload lives
/// inside this directory so normal copy conflict handling still sees an
/// absent destination, and a failed replacement backup stays outside it.
struct DirectoryStage {
    path: PathBuf,
}
impl DirectoryStage {
    fn create(path: PathBuf) -> std::io::Result<Self> {
        fs::create_dir(&path)?;
        Ok(Self { path })
    }

    fn unique(parent: &Path, prefix: &str) -> Result<Self, String> {
        loop {
            match Self::create(next_temporary_path(parent, prefix)) {
                Ok(stage) => return Ok(stage),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.to_string()),
            }
        }
    }
}
impl Drop for DirectoryStage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// A replacement receipt describes an actual ordinary object, not merely
/// its pathname or contents. Directory revisions use identity + the
/// recorded child inventory, since removing children changes their times.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReplaceReceipt {
    relative: PathBuf,
    identity: (u32, u64, u64),
    file: Option<(u64, Option<SystemTime>, Option<i64>)>,
}

type ReplacementLinkGroups = std::collections::HashMap<(u32, u64, u64), Vec<usize>>;

// Keep only actual alias groups during cleanup. The first-seen index is
// enough for ordinary files, which do not need a per-file heap allocation.
fn replacement_link_groups(
    receipts: &[ReplaceReceipt],
    cancel: &AtomicBool,
) -> Result<ReplacementLinkGroups, String> {
    use std::collections::hash_map::Entry;
    let mut first = std::collections::HashMap::new();
    let mut groups = ReplacementLinkGroups::new();
    for (index, receipt) in receipts.iter().enumerate() {
        if index % 1024 == 0 {
            check_cancel(cancel)?;
        }
        if receipt.file.is_some() {
            match first.entry(receipt.identity) {
                Entry::Vacant(entry) => {
                    entry.insert(index);
                }
                Entry::Occupied(entry) => {
                    groups
                        .entry(receipt.identity)
                        .or_insert_with(|| vec![*entry.get()])
                        .push(index);
                }
            }
        }
    }
    check_cancel(cancel)?;
    Ok(groups)
}

fn replacement_metadata_handle(path: &Path, pin: bool) -> Result<File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | if pin { 0 } else { FILE_SHARE_DELETE })
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| e.to_string())
}

// Remove precisely the verified link without clearing the shared read-only
// attribute on other hardlink names. Unsupported providers fail closed.
fn finish_replacement_file(
    file: File,
    source: &Path,
    right: Result<(), String>,
) -> Result<(), String> {
    if !file
        .metadata()
        .map_err(|e| e.to_string())?
        .permissions()
        .readonly()
    {
        return finish_transfer_source(file, source, right);
    }
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        FILE_DISPOSITION_INFO_EX, FileDispositionInfoEx, SetFileInformationByHandle,
    };
    right?;
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            (&info as *const FILE_DISPOSITION_INFO_EX).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().to_string());
    }
    drop(file);
    Ok(())
}

fn replacement_identity(handle: &File, wsl: bool) -> Option<(u32, u64, u64)> {
    file_object_identity(handle).map(|(volume, index, created)| {
        // The WSL redirector can synthesize creation from mutable Linux
        // timestamps. Retain the actual metadata handle for its entire
        // receipt lifetime instead of relying on that synthetic value.
        (volume, index, if wsl { 0 } else { created })
    })
}

fn replacement_receipt(
    handle: &File,
    relative: PathBuf,
    wsl: bool,
) -> Result<ReplaceReceipt, String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
    };
    let metadata = handle.metadata().map_err(|e| e.to_string())?;
    let identity =
        replacement_identity(handle, wsl).ok_or("Replacement object identity unavailable")?;
    let file = if metadata.is_file() {
        let mut info: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle.as_raw_handle(),
                FileBasicInfo,
                (&mut info as *mut FILE_BASIC_INFO).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        };
        Some((
            metadata.len(),
            metadata.modified().ok(),
            (ok != 0 && info.ChangeTime != 0).then_some(info.ChangeTime),
        ))
    } else if metadata.is_dir() {
        None
    } else {
        return Err("Replacement requires ordinary files and directories".into());
    };
    Ok(ReplaceReceipt {
        relative,
        identity,
        file,
    })
}

struct ReplaceInventory {
    receipts: Vec<ReplaceReceipt>,
    wsl: bool,
    pins: Vec<Option<File>>,
}
impl ReplaceInventory {
    fn release_rename_pins(&mut self) {
        self.pins.clear();
    }

    fn reacquire_rename_pins(&mut self, root: &Path, cancel: &AtomicBool) -> Result<(), String> {
        if self.wsl {
            let current = replacement_inventory(root, cancel, true)?;
            if current.receipts != self.receipts {
                return Err(format!(
                    "Replacement tree changed; retained: {}",
                    root.display()
                ));
            }
            self.pins = current.pins;
        }
        Ok(())
    }

    fn release_pin(&mut self, index: usize, opened: &File) -> Result<(), String> {
        if self.wsl {
            let pin = self
                .pins
                .get_mut(index)
                .and_then(Option::take)
                .ok_or("WSL replacement identity pin unavailable")?;
            if replacement_identity(&pin, true) != replacement_identity(opened, true) {
                return Err("WSL replacement object changed".into());
            }
            // The new opened handle protects the same object until the
            // exact-handle disposition. Close the old shared-delete pin.
            drop(pin);
        }
        Ok(())
    }
}

fn replacement_inventory(
    root: &Path,
    cancel: &AtomicBool,
    retain: bool,
) -> Result<ReplaceInventory, String> {
    fn visit(
        root: &Path,
        relative: &Path,
        depth: usize,
        cancel: &AtomicBool,
        inventory: &mut ReplaceInventory,
        retain: bool,
    ) -> Result<(), String> {
        check_cancel(cancel)?;
        if depth > 256 {
            return Err("Replacement nesting exceeds safe limit".into());
        }
        let path = root.join(relative);
        let handle = replacement_metadata_handle(&path, !(inventory.wsl && retain))?;
        let receipt = replacement_receipt(&handle, relative.to_owned(), inventory.wsl)?;
        let directory = receipt.file.is_none();
        let index = inventory.receipts.len();
        inventory.receipts.push(receipt);
        if inventory.wsl && retain {
            inventory.pins.push(None);
        }
        if directory {
            let mut names = Vec::new();
            for item in fs::read_dir(&path).map_err(|e| e.to_string())? {
                check_cancel(cancel)?;
                names.push(item.map_err(|e| e.to_string())?.file_name());
            }
            names.sort_unstable();
            for name in names {
                visit(
                    root,
                    &relative.join(name),
                    depth + 1,
                    cancel,
                    inventory,
                    retain,
                )?;
            }
        }
        if inventory.wsl && retain {
            inventory.pins[index] = Some(handle);
        }
        Ok(())
    }
    ensure_plain_path(root)?;
    let mut inventory = ReplaceInventory {
        receipts: Vec::new(),
        wsl: is_wsl_unc(root),
        pins: Vec::new(),
    };
    visit(root, Path::new(""), 0, cancel, &mut inventory, retain)?;
    if inventory
        .receipts
        .first()
        .is_none_or(|receipt| receipt.file.is_some())
    {
        return Err("Replacement root is not an ordinary directory".into());
    }
    Ok(inventory)
}

fn verify_replacement_inventory(
    root: &Path,
    expected: &ReplaceInventory,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let actual = replacement_inventory(root, cancel, false)?;
    if actual.receipts != expected.receipts {
        return Err(format!(
            "Replacement tree changed; retained: {}",
            root.display()
        ));
    }
    Ok(())
}

fn replacement_layout_matches(source: &[ReplaceReceipt], target: &[ReplaceReceipt]) -> bool {
    source.len() == target.len()
        && source.iter().zip(target).all(|(a, b)| {
            a.relative == b.relative && a.file.as_ref().map(|f| f.0) == b.file.as_ref().map(|f| f.0)
        })
}

#[cfg(test)]
thread_local! {
    static REPLACE_BEFORE_PUBLISH: std::cell::RefCell<Option<Box<dyn FnOnce(&Path, &Path, &Path)>>> =
        const { std::cell::RefCell::new(None) };
    static REPLACE_AFTER_PUBLISH: std::cell::RefCell<Option<Box<dyn FnOnce(&Path, &Path, &Path)>>> =
        const { std::cell::RefCell::new(None) };
}

/// Atomically replace a file; an existing destination is never truncated first.
pub(crate) fn commit_file(stage: &Path, target: &Path, overwrite: bool) -> Result<(), String> {
    ensure_plain_path(target)?;
    #[cfg(windows)]
    {
        move_file_windows(stage, target, overwrite)
    }
    #[cfg(not(windows))]
    {
        if overwrite {
            fs::rename(stage, target).map_err(|e| e.to_string())
        } else {
            fs::hard_link(stage, target).map_err(|e| e.to_string())?;
            fs::remove_file(stage).map_err(|e| e.to_string())
        }
    }
}

#[cfg(windows)]
fn move_file_windows(source: &Path, target: &Path, overwrite: bool) -> Result<(), String> {
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    // Ordinary commit/rename paths fit inline. Long paths and WTF-8
    // still use the same lossless UTF-16 encoding and owned overflow.
    let mut source_buffer = AncestorPathBuffer::default();
    let mut target_buffer = AncestorPathBuffer::default();
    let source = source_buffer.encode(source);
    let target = target_buffer.encode(target);
    let flags = MOVEFILE_WRITE_THROUGH
        | if overwrite {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    // Both paths are NUL-terminated and stay alive for the call.
    if unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), flags) } == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

/// Rename without replacing a destination that appeared after the initial check.
pub(crate) fn rename_new(source: &Path, target: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        move_file_windows(source, target, false)
    }
    #[cfg(not(windows))]
    {
        if target.exists() {
            return Err("Destination exists".into());
        }
        fs::rename(source, target).map_err(|e| e.to_string())
    }
}

pub(crate) fn preserve_times(file: &File, metadata: &fs::Metadata) -> Result<(), String> {
    #[cfg(not(windows))]
    {
        let mut times = fs::FileTimes::new();
        if let Ok(t) = metadata.modified() {
            times = times.set_modified(t);
        }
        if let Ok(t) = metadata.accessed() {
            times = times.set_accessed(t);
        }
        file.set_times(times).map_err(|e| e.to_string())?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
        #[repr(C)]
        struct FileTime {
            low: u32,
            high: u32,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetFileTime(
                handle: *mut std::ffi::c_void,
                created: *const FileTime,
                accessed: *const FileTime,
                modified: *const FileTime,
            ) -> i32;
        }
        // The same handle and FILETIME values were previously set in
        // two calls. Preserve all three timestamps in one native call.
        // Retain the previous optional-access/modified semantics.
        let ft = |time: u64| FileTime {
            low: time as u32,
            high: (time >> 32) as u32,
        };
        let created = ft(metadata.creation_time());
        let accessed = metadata
            .accessed()
            .ok()
            .map(|_| ft(metadata.last_access_time()));
        let modified = metadata
            .modified()
            .ok()
            .map(|_| ft(metadata.last_write_time()));
        if unsafe {
            SetFileTime(
                file.as_raw_handle(),
                &created,
                accessed
                    .as_ref()
                    .map_or(std::ptr::null(), |t| t as *const FileTime),
                modified
                    .as_ref()
                    .map_or(std::ptr::null(), |t| t as *const FileTime),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error().to_string());
        }
    }
    Ok(())
}
#[cfg(windows)]
struct DeletedDescriptionBatch {
    directory: PathBuf,
    identity: (u32, u64, u64),
    names: Vec<String>,
    started: Instant,
}
#[cfg(windows)]
const DELETE_DESCRIPTION_BATCH_LIMIT: usize = 128;
#[cfg(windows)]
const DELETE_DESCRIPTION_BATCH_AGE: Duration = Duration::from_millis(250);

struct Job {
    events: Sender<Event>,
    cancel: Arc<AtomicBool>,
    last_copy_progress: Option<Instant>,
    last_progress: Option<Instant>,
    copy_buffer: Vec<u8>,
    verify_buffer: Vec<u8>,
    skipped_count: usize,
    // Native preflight counts are operation-wide only for a single selected root.
    wsl_single_root_totals: bool,
    inventory: Option<WorkInventory>,
    published_inventory: Option<WorkInventory>,
    files: u64,
    bytes: u64,
    // One case-folded lookup per file instead of scanning every description
    // name in the folder for every copy/move entry. Keep the per-directory
    // cache scoped to this job so external edits remain visible to new jobs.
    descriptions: std::collections::BTreeMap<PathBuf, std::collections::HashMap<String, String>>,
    transfers: Vec<DescriptionTransfer>,
    #[cfg(windows)]
    deleted_descriptions: Option<DeletedDescriptionBatch>,
    options: OperationOptions,
    language: Option<crate::compat::Language>,
}
/// The loader yields a BTreeMap with the original spelling. When
/// case-folded names collide, the old linear lookup chose the first key in
/// sorted order. Preserve that choice when building an index once per folder.
fn index_descriptions(
    entries: std::collections::BTreeMap<String, String>,
) -> std::collections::HashMap<String, String> {
    let mut indexed = std::collections::HashMap::with_capacity(entries.len());
    for (name, value) in entries {
        indexed.entry(name.to_lowercase()).or_insert(value);
    }
    indexed
}

impl Job {
    /// Original FUN_00412b00: the read-only flag of a copied destination is cleared only when the setting (remreadonly) is on and the source is on a CD/DVD.
    /// Fixed: previously, with the setting on, read-only was cleared when copying from any drive.
    fn clear_copied_read_only(&self, source: &Path) -> bool {
        self.options.remove_read_only && on_optical_drive(source)
    }
    fn description(&mut self, path: &Path) -> Result<Option<String>, String> {
        if !self.options.use_descriptions {
            return Ok(None);
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            return Ok(None);
        };
        if compat::is_description_file(name) {
            return Ok(None);
        }
        let parent = path.parent().unwrap_or(Path::new("."));
        if !self.descriptions.contains_key(parent) {
            self.descriptions.insert(
                parent.to_owned(),
                index_descriptions(compat::read_descriptions(parent, true)?),
            );
        }
        let indexed = &self.descriptions[parent];
        if indexed.is_empty() {
            return Ok(None);
        }
        Ok(indexed.get(&name.to_lowercase()).cloned())
    }
    fn record_description(
        &mut self,
        source: &Path,
        destination: &Path,
        description: Option<String>,
        move_entry: bool,
    ) {
        if !self.options.use_descriptions {
            return;
        }
        if let (Some(source_name), Some(destination_name)) = (
            source.file_name().and_then(|s| s.to_str()),
            destination.file_name().and_then(|s| s.to_str()),
        ) && !compat::is_description_file(source_name)
        {
            self.transfers.push(DescriptionTransfer {
                source_directory: source.parent().unwrap_or(Path::new(".")).to_owned(),
                source_name: source_name.into(),
                destination_directory: destination.parent().unwrap_or(Path::new(".")).to_owned(),
                destination_name: destination_name.into(),
                description,
                move_entry,
            });
        }
    }
    fn flush_descriptions(&mut self) -> bool {
        let errors = compat::apply_description_transfers(&std::mem::take(&mut self.transfers));
        let success = errors.is_empty();
        for message in errors {
            let _ = self.events.send(Event::Error {
                path: PathBuf::new(),
                message,
            });
        }
        success
    }
    /// Before a top-level permanent delete, flush a previous directory or
    /// an expired group. Flush before explicitly deleting a metadata file:
    /// it must never be recreated by a queued update.
    fn prepare_description_delete(&mut self, path: &Path) {
        #[cfg(windows)]
        {
            if !self.options.use_descriptions {
                return;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                self.flush_deleted_descriptions();
                return;
            };
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let metadata = compat::is_description_file(name);
            if self.deleted_descriptions.as_ref().is_some_and(|batch| {
                batch.directory != parent
                    || metadata
                    || batch.started.elapsed() >= DELETE_DESCRIPTION_BATCH_AGE
            }) {
                self.flush_deleted_descriptions();
            }
            if !metadata && self.deleted_descriptions.is_none() {
                // Some virtual/remote volumes cannot report a stable
                // nonzero file identity. Preserve immediate cleanup there.
                if let Some(identity) = crate::native::folder_size_identity(parent)
                    .filter(|(_, id, created)| *id != 0 && *created != 0)
                {
                    self.deleted_descriptions = Some(DeletedDescriptionBatch {
                        directory: parent.to_owned(),
                        identity,
                        names: Vec::new(),
                        started: Instant::now(),
                    });
                }
            }
        }
        #[cfg(not(windows))]
        let _ = path;
    }
    fn queue_deleted_description(&mut self, path: &Path) {
        #[cfg(windows)]
        {
            if !self.options.use_descriptions {
                return;
            }
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                if compat::is_description_file(name) {
                    return;
                }
                if let Some(batch) = self.deleted_descriptions.as_mut() {
                    let parent = path
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or(Path::new("."));
                    if batch.directory == parent {
                        batch.names.push(name.into());
                        if batch.names.len() >= DELETE_DESCRIPTION_BATCH_LIMIT
                            || batch.started.elapsed() >= DELETE_DESCRIPTION_BATCH_AGE
                        {
                            self.flush_deleted_descriptions();
                        }
                        return;
                    }
                }
            }
        }
        // Filesystems that cannot prove directory identity keep the
        // established immediate cleanup path; do not batch unproven paths.
        self.remove_description(path);
    }
    fn flush_deleted_descriptions(&mut self) {
        #[cfg(windows)]
        if let Some(batch) = self.deleted_descriptions.take()
            && !batch.names.is_empty()
            && let Err(message) =
                compat::remove_deleted_descriptions(&batch.directory, batch.identity, &batch.names)
        {
            let _ = self.events.send(Event::DeleteCommentWarning {
                path: batch.directory.join("descript.dat"),
                message,
            });
        }
    }
    fn remove_description(&self, path: &Path) {
        if !self.options.use_descriptions {
            return;
        }
        if let Some(name) = path.file_name().and_then(|s| s.to_str())
            && !compat::is_description_file(name)
        {
            let directory = path.parent().unwrap_or(Path::new("."));
            #[cfg(windows)]
            let result = compat::remove_deleted_descriptions_immediate(directory, &[name.into()]);
            #[cfg(not(windows))]
            let result = compat::remove_descriptions(directory, &[name.into()]);
            if let Err(message) = result {
                let _ = self.events.send(Event::DeleteCommentWarning {
                    path: directory.join("descript.dat"),
                    message,
                });
            }
        }
    }
    // The same bounded buffers serve ordinary copy, resume-prefix
    // verification, and verified folder-replacement cleanup. Small files
    // no longer allocate and zero two fresh 1 MiB buffers for each entry.
    fn prepare_transfer_buffers(&mut self, length: u64, compare: bool) -> usize {
        let len = length.clamp(4096, 1024 * 1024) as usize;
        if self.copy_buffer.len() < len {
            self.copy_buffer.resize(len, 0);
        }
        if compare && self.verify_buffer.len() < len {
            self.verify_buffer.resize(len, 0);
        }
        len
    }

    fn resolve_inventory(&mut self, ticket: &mut Option<InventoryEntry>, files: u64, bytes: u64) {
        if let Some(entry) = ticket.take()
            && let Some(inventory) = self.inventory.as_mut()
        {
            inventory.resolve(entry, files, bytes);
        }
    }

    fn finish_inventory_entry(&mut self, ticket: &mut Option<InventoryEntry>, failed: bool) {
        self.resolve_inventory(ticket, 0, 0);
        if failed && let Some(inventory) = self.inventory.as_mut() {
            inventory.uncertain = true;
        }
    }

    fn publish_inventory(&mut self) {
        if let Some(inventory) = self.inventory
            && self.published_inventory != Some(inventory)
        {
            let _ = self.events.send(Event::Inventory(inventory));
            self.published_inventory = Some(inventory);
        }
    }

    fn copy_progress(&mut self, source: &Path, destination: &Path) {
        let now = Instant::now();
        if self
            .last_copy_progress
            .is_some_and(|previous| now.duration_since(previous) < Duration::from_millis(40))
        {
            return;
        }
        self.last_copy_progress = Some(now);
        self.publish_inventory();
        let _ = self.events.send(Event::Target {
            source: source.to_path_buf(),
            destination: destination.to_path_buf(),
        });
        self.progress(source);
    }

    fn delete_progress(&mut self, p: &Path) {
        let now = Instant::now();
        if self
            .last_progress
            .is_some_and(|previous| now.duration_since(previous) < Duration::from_millis(40))
        {
            return;
        }
        self.last_progress = Some(now);
        self.publish_inventory();
        self.progress(p);
    }

    fn progress(&self, p: &Path) {
        let _ = self.events.send(Event::Progress {
            path: p.to_path_buf(),
            bytes: self.bytes,
            files: self.files,
        });
    }
    /// Check point: Err on cancel.
    fn check(&self) -> Result<(), String> {
        check_cancel(&self.cancel)
    }
    /// C# FileOperationControl.ReportError: reports the error. In ask mode waits for the answer; not continuing cancels (Err).
    fn report(&self, path: PathBuf, message: String, can_continue: bool) -> Result<(), String> {
        if !self.options.interactive_errors {
            let _ = self.events.send(Event::Error { path, message });
            return Ok(());
        }
        let (tx, rx) = mpsc::channel();
        if self
            .events
            .send(Event::Failure {
                path,
                message,
                can_continue,
                reply: tx,
            })
            .is_err()
        {
            return Err("UI disconnected".into());
        }
        let resume = loop {
            if self.cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(answer) => break answer,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => break true,
            }
        };
        if !resume && can_continue {
            self.cancel.store(true, Ordering::Relaxed);
            return Err("Cancelled".into());
        }
        Ok(())
    }
    fn skipped(&mut self, path: &Path) {
        if self.options.copy_conflict_policy.is_some() {
            self.skipped_count += 1;
        } else {
            let _ = self.events.send(Event::Skipped {
                path: path.to_owned(),
            });
        }
    }
    fn ask_rename(&self, name: String) -> Result<Option<String>, String> {
        let (tx, rx) = mpsc::channel();
        self.events
            .send(Event::RenameTarget { name, reply: tx })
            .map_err(|_| "UI disconnected".to_string())?;
        loop {
            check_cancel(&self.cancel)?;
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(answer) => return Ok(answer),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => return Ok(None),
            }
        }
    }
    fn conflict(&self, s: &Path, d: &Path, ordinary_files: bool) -> Result<ConflictChoice, String> {
        self.check()?;
        let saved = self
            .options
            .copy_conflict_policy
            .as_ref()
            .and_then(|policy| policy.lock().ok().and_then(|choice| *choice));
        match saved {
            Some(choice @ ConflictChoice::Skip) => return Ok(choice),
            Some(choice @ (ConflictChoice::Overwrite | ConflictChoice::OverwriteNewer))
                if ordinary_files =>
            {
                return Ok(choice);
            }
            _ => {}
        }
        let (tx, rx) = mpsc::channel();
        self.events
            .send(Event::Conflict {
                source: s.to_owned(),
                destination: d.to_owned(),
                // Original local copy (FUN_004116dc) keeps btnResume hidden (DFM Visible = False); only remote transfers offer resume.
                // Previously the C# rule showed it for every plain file pair.
                allow_resume: false,
                snapshot: ConflictSnapshot::read(s, d),
                reply: tx,
            })
            .map_err(|_| "UI disconnected".to_string())?;
        loop {
            check_cancel(&self.cancel)?;
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(ConflictChoice::Cancel) => {
                    self.cancel.store(true, Ordering::Relaxed);
                    return Err("Cancelled".into());
                }
                Ok(c) => return Ok(c),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => return Err("Conflict reply disconnected".into()),
            }
        }
    }
    /// `boundary`: true when work remains after this item (at any level) (C# CanContinueAfterError).
    /// Original FUN_00412b00 (file) asks MSG_WANTTOCONTINUE when top-level items remain after it; FUN_00412fbc (folder item) also asks when the
    /// last item's folder still has files after the failed one. Together that is "work remains after", as here. FUN_00412fbc first asks
    /// TfFileExists for an existing destination folder (skip 0x20 skips the whole folder, rename 0x10 repeats until the name is free), creates
    /// the folders and copies each file; the progress form's cancel stops with ERROR_CANCELLED (0x4d3).
    fn copy_depth(
        &mut self,
        s: &Path,
        d: &Path,
        moving: bool,
        depth: usize,
        boundary: bool,
        ticket: &mut Option<InventoryEntry>,
    ) -> Result<bool, String> {
        let result = self.copy_depth_impl(s, d, moving, depth, boundary, true, ticket);
        self.finish_inventory_entry(ticket, result.is_err());
        result
    }
    fn copy_depth_impl(
        &mut self,
        s: &Path,
        d: &Path,
        moving: bool,
        depth: usize,
        boundary: bool,
        native_wsl: bool,
        ticket: &mut Option<InventoryEntry>,
    ) -> Result<bool, String> {
        if depth > 256 {
            return Err(Diag::CopyDepth.render(self.language.as_ref()));
        }
        self.check()?;
        let m = plain_metadata(s)?
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound).to_string())?;
        let existing = plain_metadata(d)?;
        let description = self.description(s)?;
        let fresh = existing.is_none();
        let mut d = d.to_owned();
        let mut overwrite = false;
        if let Some(existing) = existing {
            match self.conflict(s, &d, m.is_file() && existing.is_file())? {
                ConflictChoice::Skip => {
                    self.skipped(s);
                    return Ok(false);
                }
                ConflictChoice::Rename if self.options.prompt_rename => {
                    // Original FUN_00411bb4: only the file name of the destination path becomes the typed name. Cancel skips (the original proceeds as is).
                    let name = d
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    match self.ask_rename(name)? {
                        Some(new) if !new.trim().is_empty() && !new.contains(['\\', '/']) => {
                            d = d.with_file_name(new)
                        }
                        _ => {
                            self.skipped(s);
                            return Ok(false);
                        }
                    }
                    // If the new name exists too, use a free C#-style name instead of overwriting (difference: the original overwrites).
                    if fs::symlink_metadata(&d).is_ok() {
                        d = available_target(&d, m.is_dir())?;
                    }
                }
                ConflictChoice::Rename => d = available_target(&d, m.is_dir())?,
                ConflictChoice::OverwriteNewer => {
                    // C#: skip when File.GetLastWriteTimeUtc(source) <= destination.
                    if m.modified().ok() <= existing.modified().ok() {
                        self.skipped(s);
                        return Ok(false);
                    }
                    overwrite = true;
                }
                ConflictChoice::Resume => {
                    if !m.is_file() || !existing.is_file() {
                        return Err("Only two ordinary files can resume a partial copy".into());
                    }
                    self.resolve_inventory(ticket, 1, m.len());
                    return self.resume_file(s, &d, &m, moving, description);
                }
                ConflictChoice::Overwrite => overwrite = true,
                ConflictChoice::ReplaceFolder => {
                    if !m.is_dir() || !d.is_dir() {
                        return Err("ReplaceFolder requires two ordinary directories".into());
                    }
                    return self.replace_folder(
                        s,
                        &d,
                        moving,
                        description,
                        depth,
                        boundary,
                        ticket,
                    );
                }
                ConflictChoice::Cancel => unreachable!(),
            }
        } else if moving && (depth == 0 || m.is_file()) {
            // A merge can rename its ordinary files on the same volume,
            // even though the two directories themselves cannot be renamed.
            if rename_new(s, &d).is_ok() {
                self.resolve_inventory(ticket, 1, if depth == 0 { 0 } else { m.len() });
                self.files += 1;
                if depth != 0 {
                    self.bytes += m.len();
                }
                self.copy_progress(s, &d);
                self.record_description(s, &d, description, true);
                return Ok(true);
            }
        }
        // Only a fresh top-level destination can use the atomic WSL path.
        // Existing conflicts, merges, and cross-distribution/Windows paths
        // keep the original engine and its per-item conflict rules.
        #[cfg(windows)]
        if native_wsl
            && fresh
            && depth == 0
            && (moving || m.is_dir() || m.len() >= 8 * 1024 * 1024)
            && let Some(result) = self.copy_wsl_native(s, &d, moving, description.clone(), ticket)
        {
            return result;
        }
        if m.is_dir() {
            if d.exists() && !d.is_dir() {
                return Err(Diag::FolderToFile.render(self.language.as_ref()));
            }
            // Keep the original directory object pinned while its
            // children are moved. A late replacement at the same path
            // must not be deleted just because it happens to be empty.
            #[cfg(windows)]
            let pinned_source = if moving {
                Some(open_move_directory(s)?)
            } else {
                None
            };
            fs::create_dir_all(&d).map_err(|e| e.to_string())?;
            let mut all = true;
            // C# CopyDirectoryAsync: subfolders first, then files.
            let mut directories = Vec::new();
            let mut files = Vec::new();
            let mut discovered = WorkInventory::default();
            for item in fs::read_dir(s).map_err(|e| e.to_string())? {
                self.check()?;
                let item = item.map_err(|e| e.to_string())?;
                let name = item.file_name();
                if self.options.use_descriptions
                    && compat::is_description_file(&name.to_string_lossy())
                {
                    continue;
                }
                let metadata = item.metadata().ok();
                let directory = metadata.as_ref().is_some_and(attribute_directory);
                let entry = metadata
                    .as_ref()
                    .filter(|m| m.is_file() && !is_reparse(m))
                    .map_or(InventoryEntry::Unknown, |m| InventoryEntry::File(m.len()));
                if self.inventory.is_some() {
                    discovered.add(entry);
                }
                if directory {
                    directories.push((name, entry));
                } else {
                    files.push((name, entry));
                }
            }
            // Discover just this directory, then execute its children.
            // Snapshot names before mutating a source directory on move.
            // Preserve the original subfolders-first order.
            self.resolve_inventory(ticket, 0, 0);
            if let Some(inventory) = self.inventory.as_mut() {
                inventory.expanded = inventory.expanded.saturating_add(1);
                inventory.files = inventory.files.saturating_add(discovered.files);
                inventory.bytes = inventory.bytes.saturating_add(discovered.bytes);
                inventory.pending = inventory.pending.saturating_add(discovered.pending);
            }
            let count = directories.len() + files.len();
            let mut index = 0;
            for (name, entry) in directories {
                index += 1;
                all &= self.copy_directory_child(
                    &listing_child_path(s, &name),
                    &listing_child_path(&d, &name),
                    moving,
                    depth + 1,
                    boundary || index < count,
                    entry,
                    None,
                )?;
            }
            // Restrict speculative staging to an originally absent
            // local destination directory. Merge/move, network, WSL,
            // and large files keep the existing sequential engine.
            let workers = if fresh
                && !moving
                && depth < 256
                && files.iter().all(|(name, _)| !copy_stage_name(name))
            {
                parallel_copy_workers(s, &d, files.len())
            } else {
                0
            };
            let lease = if workers >= 2 {
                ParallelCopyLease::acquire()
            } else {
                None
            };
            if lease.is_some() {
                let cancel = self.cancel.clone();
                let language = self.language.clone();
                all &= with_copy_pipeline(
                    s,
                    &d,
                    &files,
                    workers,
                    directory_copy_prepare_limit(s, &d, &files),
                    CopyStagePolicy::Directory,
                    &cancel,
                    language.as_ref(),
                    |lanes| {
                        let mut complete = true;
                        for (ordinal, (name, entry)) in files.iter().enumerate() {
                            self.check()?;
                            let prepared = lanes[ordinal % workers].recv().ok().flatten();
                            index += 1;
                            complete &= self.copy_directory_child(
                                &listing_child_path(s, name),
                                &listing_child_path(&d, name),
                                false,
                                depth + 1,
                                boundary || index < count,
                                *entry,
                                prepared,
                            )?;
                        }
                        Ok::<_, String>(complete)
                    },
                )?;
            } else {
                for (name, entry) in files {
                    index += 1;
                    all &= self.copy_directory_child(
                        &listing_child_path(s, &name),
                        &listing_child_path(&d, &name),
                        moving,
                        depth + 1,
                        boundary || index < count,
                        entry,
                        None,
                    )?;
                }
            }
            drop(lease);
            if all {
                let mut options = OpenOptions::new();
                options.write(true);
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt;
                    options.custom_flags(0x02000000);
                }
                let directory = options.open(&d).map_err(|e| e.to_string())?;
                preserve_times(&directory, &m)?;
                drop(directory);
                let mut permissions = m.permissions();
                if self.clear_copied_read_only(s) {
                    permissions.set_readonly(false)
                }
                fs::set_permissions(&d, permissions).map_err(|e| e.to_string())?;
            }
            if moving && all {
                // Original FUN_004153a4 (move, +0x868 = 1): after moving a folder's contents, RemoveDirectoryW(source) only when
                // FUN_0041110c finds it empty, so skipped or failed items stay in the source folder.
                if !self.flush_descriptions() {
                    return Err("File data copied, but source directory retained because description metadata could not be saved".into());
                }
                #[cfg(windows)]
                {
                    let (directory, delete_right) = pinned_source.as_ref().unwrap();
                    delete_right.as_ref().map_err(Clone::clone)?;
                    let identity = file_object_identity(directory)
                        .ok_or("Move source directory identity unavailable; original retained")?;
                    if crate::native::folder_size_identity(s) != Some(identity) {
                        return Err("Move source directory changed; original retained".into());
                    }
                }
                if self.options.use_descriptions {
                    for item in fs::read_dir(s).map_err(|e| e.to_string())? {
                        let item = item.map_err(|e| e.to_string())?;
                        if compat::is_description_file(&item.file_name().to_string_lossy()) {
                            fs::remove_file(item.path()).map_err(|e| e.to_string())?;
                        }
                    }
                }
                #[cfg(windows)]
                {
                    let (directory, right) = pinned_source.unwrap();
                    check_cancel(&self.cancel)?;
                    finish_transfer_source(directory, s, right)?;
                }
                #[cfg(not(windows))]
                fs::remove_dir(s).map_err(|e| e.to_string())?;
            }
            self.record_description(s, &d, description, moving && all);
            return Ok(all);
        }
        if !m.is_file() {
            return Err("Only ordinary files and directories can be copied".into());
        }
        if overwrite && d.is_dir() {
            return Err(Diag::FileToFolder.render(self.language.as_ref()));
        }
        self.resolve_inventory(ticket, 1, m.len());
        self.copy_progress(s, &d);
        let mut scratch = std::mem::take(&mut self.copy_buffer);
        let cancel = self.cancel.clone();
        let language = self.language.clone();
        let clear = self.clear_copied_read_only(s);
        let prepared = prepare_regular_copy(
            s,
            &d,
            &m,
            moving,
            clear,
            CopyStagePolicy::Serial,
            &mut scratch,
            &cancel,
            language.as_ref(),
            |count| {
                self.bytes += count;
                self.copy_progress(s, &d);
            },
        );
        self.copy_buffer = scratch;
        self.publish_regular_copy(s, &d, moving, overwrite, description, prepared?)
    }

    fn publish_regular_copy(
        &mut self,
        s: &Path,
        d: &Path,
        moving: bool,
        overwrite: bool,
        description: Option<String>,
        mut prepared: PreparedCopy,
    ) -> Result<bool, String> {
        self.check()?;
        prepared.stage.close();
        // Original FUN_004134e0 (overwrite): clears the existing destination's attributes (SetFileAttributesW 0x20) and replaces it regardless of the setting.
        // Fixed: previously a read-only destination could not be overwritten when the read-only clearing setting was off.
        let original_permissions = if overwrite {
            fs::metadata(d)
                .ok()
                .map(|m| m.permissions())
                .filter(|p| p.readonly())
        } else {
            None
        };
        if let Some(permissions) = &original_permissions {
            ensure_plain_path(d)?;
            let mut writable = permissions.clone();
            writable.set_readonly(false);
            fs::set_permissions(d, writable).map_err(|e| e.to_string())?;
        }
        let committed = check_cancel(&self.cancel)
            .and_then(|_| commit_file(&prepared.stage.path, d, overwrite));
        if let Err(error) = committed {
            if let Some(permissions) = original_permissions {
                ensure_plain_path(d)?;
                if let Err(restore) = fs::set_permissions(d, permissions) {
                    return Err(format!(
                        "{error}; original destination attributes could not be restored: {restore}"
                    ));
                }
            }
            return Err(error);
        }
        prepared.stage.committed = true;
        self.files += 1;
        self.copy_progress(s, d);
        self.record_description(s, d, description, false);
        if moving {
            check_cancel(&self.cancel)?;
            finish_transfer_source(prepared.input, s, prepared.delete_right)?;
            if let Some(transfer) = self.transfers.last_mut()
                && ((s.parent() == Some(transfer.source_directory.as_path())
                    && s.file_name() == Some(std::ffi::OsStr::new(&transfer.source_name)))
                    || transfer.source_directory.join(&transfer.source_name) == s)
            {
                transfer.move_entry = true;
            }
        }
        Ok(true)
    }

    fn copy_directory_child(
        &mut self,
        source: &Path,
        target: &Path,
        moving: bool,
        depth: usize,
        boundary: bool,
        entry: InventoryEntry,
        prepared: Option<PreparedCopy>,
    ) -> Result<bool, String> {
        let mut ticket = Some(entry);
        let result = self.copy_prepared_or_serial(
            source,
            target,
            moving,
            depth,
            boundary,
            &mut ticket,
            prepared,
        );
        self.finish_inventory_entry(&mut ticket, result.is_err());
        match result {
            Ok(done) => Ok(done),
            Err(error) => {
                if self.cancel.load(Ordering::Relaxed) {
                    return Err(error);
                }
                self.report(source.to_owned(), error, boundary)?;
                Ok(false)
            }
        }
    }
    fn copy_prepared_or_serial(
        &mut self,
        source: &Path,
        target: &Path,
        moving: bool,
        depth: usize,
        boundary: bool,
        ticket: &mut Option<InventoryEntry>,
        prepared: Option<PreparedCopy>,
    ) -> Result<bool, String> {
        if let Some(prepared) = prepared {
            self.check()?;
            if depth > 256 || moving {
                drop(prepared);
                return self.copy_depth(source, target, moving, depth, boundary, ticket);
            }
            // The source read handle is retained. Re-check the
            // destination before publishing; a newly appeared target
            // still needs the usual interactive conflict handling.
            if fs::symlink_metadata(target).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                // commit_file still performs the full no-reparse
                // ancestor check immediately before atomic publication.
                let description = self.description(source)?;
                self.resolve_inventory(ticket, 1, prepared.len);
                self.bytes += prepared.len;
                self.copy_progress(source, target);
                #[cfg(test)]
                PARALLEL_COPY_PREPARED.with(|n| n.set(n.get() + 1));
                return self.publish_regular_copy(
                    source,
                    target,
                    false,
                    false,
                    description,
                    prepared,
                );
            }
            drop(prepared);
        }
        self.copy_depth(source, target, moving, depth, boundary, ticket)
    }
    #[cfg(windows)]
    fn copy_wsl_native(
        &mut self,
        source: &Path,
        target: &Path,
        moving: bool,
        description: Option<String>,
        ticket: &mut Option<InventoryEntry>,
    ) -> Option<Result<bool, String>> {
        use crate::wsl_delete::Notice;
        let cancel = self.cancel.clone();
        let (files, bytes) = (self.files, self.bytes);
        self.copy_progress(source, target);
        let result = crate::wsl_delete::try_transfer(
            source,
            target,
            moving,
            self.options.use_descriptions,
            &cancel,
            |notice| match notice {
                Notice::Totals { files, bytes } => {
                    if self.inventory.is_some() {
                        if let Some(n) = files {
                            self.resolve_inventory(ticket, n, bytes.unwrap_or(0));
                            self.publish_inventory();
                        }
                    } else if self.wsl_single_root_totals {
                        let _ = self.events.send(Event::Totals { files, bytes });
                    }
                    Ok(())
                }
                Notice::Progress {
                    path,
                    files: n,
                    bytes: b,
                } => {
                    self.files = files.saturating_add(n);
                    self.bytes = bytes.saturating_add(b);
                    let destination = path
                        .strip_prefix(source)
                        .ok()
                        .filter(|r| !r.as_os_str().is_empty())
                        .map(|r| target.join(r))
                        .unwrap_or_else(|| target.to_owned());
                    self.copy_progress(&path, &destination);
                    Ok(())
                }
                Notice::Error { message, .. } => Err(message),
            },
        )?;
        Some(match result {
            Ok(out) => {
                self.resolve_inventory(ticket, out.files, out.bytes);
                self.files = files.saturating_add(out.files);
                self.bytes = bytes.saturating_add(out.bytes);
                self.copy_progress(source, target);
                self.record_description(source, target, description, moving);
                if let Some(warning) = out.warning {
                    let _ = self.events.send(Event::Error {
                        path: target.to_owned(),
                        message: warning,
                    });
                }
                Ok(true)
            }
            Err(e) => {
                self.files = files;
                self.bytes = bytes;
                Err(e)
            }
        })
    }
    /// C# DeleteFilteredPath: keeps items under skipped paths and does not delete their parent folders either. Links (reparse points) are not followed;
    /// only the link itself is deleted. The read-only attribute is cleared before deleting. A missing item counts as deleted.
    /// Each deleted file, folder or link increments files (C# deletedItems). Inner errors are reported at once (boundary = work remaining after).
    /// Same rules as the original delete engine: FUN_004156c4 (loop over the chosen items), FUN_00414884 (one file: SetFileAttributesW 0x20 when R/H/S, then DeleteFileW),
    /// FUN_00414dfc (a chosen folder) and FUN_00414b50 (its contents): a reparse point is removed with RemoveDirectoryW without entering it, otherwise the contents first,
    /// then SetFileAttributesW 0x10 and RemoveDirectoryW). The protected-item question (FUN_004150ac) is asked before the job here.
    fn delete_filtered(
        &mut self,
        p: &Path,
        skipped: &DeleteSkipRoots<'_>,
        depth: usize,
        boundary: bool,
    ) -> Result<Disposition, String> {
        let wsl = is_wsl_unc(p);
        self.check()?;
        #[cfg(windows)]
        if wsl
            && (p.file_name().is_none()
                || crate::wsl_path::parse(p).is_some_and(|p| p.components.is_empty()))
        {
            return Err("The WSL distribution root cannot be deleted".into());
        }
        if skipped.contains(p, true) {
            if let Some(inventory) = self.inventory.as_mut() {
                inventory.resolve(InventoryEntry::Unknown, 0, 0);
            }
            return Ok(Disposition::Skipped);
        }
        #[cfg(windows)]
        let initial = if wsl && depth == 0 {
            fs::symlink_metadata(p).ok()
        } else {
            None
        };
        #[cfg(windows)]
        if initial
            .as_ref()
            .is_some_and(|m| m.is_dir() || is_reparse(m))
        {
            if self
                .deleted_descriptions
                .as_ref()
                .is_some_and(|batch| !batch.names.is_empty())
            {
                self.flush_deleted_descriptions();
                self.prepare_description_delete(p);
            }
            if let Some(result) = self.delete_wsl_native(p, skipped.roots, boundary) {
                return result;
            }
        }
        let before_files = self.files;
        #[cfg(windows)]
        let inventory_before = self.inventory;
        #[cfg(windows)]
        let listed = initial.clone();
        #[cfg(not(windows))]
        let listed = None;
        let result = self.delete_filtered_listed(
            p,
            skipped,
            depth,
            boundary,
            listed,
            wsl,
            InventoryEntry::Unknown,
        );
        #[cfg(windows)]
        if initial
            .as_ref()
            .is_some_and(|m| !m.is_dir() && !is_reparse(m))
            && self.files == before_files
            && result.is_err()
            && !self.cancel.load(Ordering::Relaxed)
            && fs::symlink_metadata(p).is_ok_and(|m| !m.is_dir())
        {
            // Some Linux symlinks look like regular files to the 9P client.
            // The failed single-leaf delete can safely use the Linux unlink.
            let attempted_inventory = self.inventory;
            self.inventory = inventory_before;
            if let Some(result) = self.delete_wsl_native(p, skipped.roots, boundary) {
                return result;
            }
            self.inventory = attempted_inventory;
        }
        result
    }
    #[cfg(windows)]
    fn delete_wsl_native(
        &mut self,
        p: &Path,
        skipped: &[PathBuf],
        boundary: bool,
    ) -> Option<Result<Disposition, String>> {
        use crate::wsl_delete::{Notice, State};
        let cancel = self.cancel.clone();
        let (files, bytes) = (self.files, self.bytes);
        self.delete_progress(p);
        let result = crate::wsl_delete::try_delete(p, skipped, &cancel, |notice| match notice {
            Notice::Totals { .. } => Ok(()),
            Notice::Progress {
                path,
                files: n,
                bytes: b,
            } => {
                self.files = files.saturating_add(n);
                self.bytes = bytes.saturating_add(b);
                self.delete_progress(&path);
                Ok(())
            }
            Notice::Error {
                path,
                message,
                more,
            } => self.report(path, message, boundary || more),
        })
        .map(|r| {
            r.map(|state| match state {
                State::Deleted => Disposition::Deleted,
                State::Skipped => Disposition::Skipped,
                State::Failed => Disposition::Failed,
            })
        });
        if let Some(result) = &result
            && let Some(inventory) = self.inventory.as_mut()
        {
            inventory.resolve(InventoryEntry::Unknown, self.files.saturating_sub(files), 0);
            if result.is_err() || matches!(result, Ok(Disposition::Failed)) {
                inventory.uncertain = true;
            }
        }
        result
    }

    fn delete_filtered_listed(
        &mut self,
        p: &Path,
        skipped: &DeleteSkipRoots<'_>,
        depth: usize,
        boundary: bool,
        listed: Option<fs::Metadata>,
        wsl: bool,
        entry: InventoryEntry,
    ) -> Result<Disposition, String> {
        // Each listed child is recorded before mutation. A directory's
        // immediate children expand the frontier only once.
        if let Some(inventory) = self.inventory.as_mut() {
            inventory.resolve(entry, 1, 0);
        }
        let before = self.files;
        let result = self.delete_filtered_listed_impl(p, skipped, depth, boundary, listed, wsl);
        if let Some(inventory) = self.inventory.as_mut() {
            match &result {
                Ok(Disposition::Deleted) if self.files == before => {
                    // A missing leaf counts as handled, not as deleted.
                    inventory.files = inventory.files.saturating_sub(1);
                }
                Ok(Disposition::Skipped) => {
                    // The skipped node or retained parent won't be deleted.
                    inventory.files = inventory.files.saturating_sub(1);
                }
                Ok(Disposition::Failed) | Err(_) => inventory.uncertain = true,
                _ => {}
            }
        }
        result
    }

    fn delete_filtered_listed_impl(
        &mut self,
        p: &Path,
        skipped: &DeleteSkipRoots<'_>,
        depth: usize,
        boundary: bool,
        listed: Option<fs::Metadata>,
        wsl: bool,
    ) -> Result<Disposition, String> {
        if depth > 256 {
            return Err(Diag::DeleteDepth.render(self.language.as_ref()));
        }
        self.check()?;
        if skipped.contains(p, false) {
            return Ok(Disposition::Skipped);
        }
        #[cfg(windows)]
        {
            let mut wide = AncestorPathBuffer::default();
            for parent in p.ancestors().skip(1) {
                check_plain_ancestor_windows(parent, &mut wide)?;
            }
        }
        #[cfg(not(windows))]
        if let Some(parent) = p.parent() {
            ensure_plain_path(parent)?;
        }
        // A normal file can be unlinked without opening it a second time.
        // Never apply this to directories, reparse points or read-only leaves.
        // All ancestor checks above remain intact; remove_file never recurses.
        if wsl
            && let Some(m) = listed
                .as_ref()
                .filter(|m| m.is_file() && !is_reparse(m) && !m.permissions().readonly())
            && fs::remove_file(p).is_ok()
        {
            self.files += 1;
            self.bytes = self.bytes.saturating_add(m.len());
            self.delete_progress(p);
            return Ok(Disposition::Deleted);
        }
        // A replacement or error is handled by the original fresh path.
        let m = match fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Disposition::Deleted),
            Err(e) => return Err(e.to_string()),
        };
        // A recursive directory operation may be slow or ask about a
        // locked child. Commit earlier successful file updates before it.
        // Keep the parent identity for the top-level directory's own note.
        #[cfg(windows)]
        if depth == 0
            && m.is_dir()
            && self
                .deleted_descriptions
                .as_ref()
                .is_some_and(|batch| !batch.names.is_empty())
        {
            self.flush_deleted_descriptions();
            self.prepare_description_delete(p);
        }
        if !is_reparse(&m) {
            clear_read_only(p, &m);
        }
        if is_reparse(&m) {
            remove_link(p, attribute_directory(&m))?;
            self.files += 1;
            self.delete_progress(p);
            return Ok(Disposition::Deleted);
        }
        if m.is_dir() {
            let mut kept = None;
            // Snapshot the names before deleting (mutating a live directory
            // enumeration can skip entries), but do not duplicate the full
            // parent path for every child or ignore cancellation while reading.
            let mut children = DeleteChildren::new(wsl);
            for item in fs::read_dir(p).map_err(|e| e.to_string())? {
                self.check()?;
                let item = item.map_err(|e| e.to_string())?;
                let listed = if wsl { item.metadata().ok() } else { None };
                // DirEntry::file_type is supplied by Windows enumeration.
                // Count known leaves now, but leave directories unresolved.
                let entry = if self.inventory.is_some()
                    && item.file_type().is_ok_and(|kind| !kind.is_dir())
                {
                    InventoryEntry::File(0)
                } else {
                    InventoryEntry::Unknown
                };
                children.push(item.file_name(), listed, entry);
            }
            let count = children.entries.len();
            if let Some(inventory) = self.inventory.as_mut() {
                inventory.expanded = inventory.expanded.saturating_add(1);
                for (_, entry) in &children.entries {
                    inventory.add(*entry);
                }
            }
            for (index, (name, listed, entry)) in children.into_children().enumerate() {
                let child = p.join(name);
                let child_boundary = boundary || index + 1 < count;
                match self.delete_filtered_listed(
                    &child,
                    skipped,
                    depth + 1,
                    child_boundary,
                    listed,
                    wsl,
                    entry,
                ) {
                    Ok(Disposition::Deleted) => {}
                    Ok(other) => {
                        kept =
                            Some(kept.map_or(other, |k| {
                                if k == Disposition::Failed { k } else { other }
                            }))
                    }
                    Err(message) => {
                        if self.cancel.load(Ordering::Relaxed) {
                            return Err(message);
                        }
                        self.report(child, message, child_boundary)?;
                        kept = Some(Disposition::Failed);
                    }
                }
            }
            if let Some(disposition) = kept {
                return Ok(disposition);
            }
            self.check()?;
            fs::remove_dir(p).map_err(|e| e.to_string())?;
            self.files += 1;
        } else {
            fs::remove_file(p).map_err(|e| e.to_string())?;
            self.files += 1;
            self.bytes += m.len();
        }
        self.delete_progress(p);
        Ok(Disposition::Deleted)
    }
    /// C# ShredEntry; overwrite and naming follow the original (see below). Folders are emptied depth first and removed; links are removed
    /// without being followed. Each shredded file counts one in files.
    fn shred(&mut self, p: &Path, depth: usize) -> Result<(), String> {
        if depth > 256 {
            return Err(Diag::DeleteDepth.render(self.language.as_ref()));
        }
        check_cancel(&self.cancel)?;
        let m = fs::symlink_metadata(p).map_err(|e| e.to_string())?;
        if is_reparse(&m) {
            return remove_link(p, attribute_directory(&m));
        }
        if m.is_dir() {
            for item in fs::read_dir(p).map_err(|e| e.to_string())? {
                self.shred(&item.map_err(|e| e.to_string())?.path(), depth + 1)?;
            }
            return fs::remove_dir(p).map_err(|e| e.to_string());
        }
        clear_read_only(p, &m);
        // Original FUN_00414884 (flag 0x8) + FUN_00415128: one pass of zeros over the whole file in 0xffff-byte blocks (memset 0) with byte
        // progress per block (FUN_00412688), FlushFileBuffers, then reopened with TRUNCATE_EXISTING so the size is 0; FUN_00414808 then moves it
        // to a random name in the same folder (8 letters A..Y) and DeleteFileW removes it. The cancel flag is checked after every block.
        {
            let mut file = OpenOptions::new()
                .write(true)
                .open(p)
                .map_err(|e| e.to_string())?;
            let length = m.len();
            // Immutable zero block shared by every file/job; preserve the cancel unit.
            static BUFFER: [u8; 0xffff] = [0; 0xffff];
            let buffer = &BUFFER;
            let mut remaining = length;
            while remaining > 0 {
                check_cancel(&self.cancel)?;
                let count = remaining.min(buffer.len() as u64) as usize;
                file.write_all(&buffer[..count])
                    .map_err(|e| e.to_string())?;
                remaining -= count as u64;
                self.bytes += count as u64;
                self.progress(p);
            }
            file.sync_all().map_err(|e| e.to_string())?;
            file.set_len(0).map_err(|e| e.to_string())?;
            file.sync_all().map_err(|e| e.to_string())?;
        }
        let parent = p
            .parent()
            .ok_or("Cannot resolve the shredded file's parent folder")?;
        let mut randomized = None;
        for _ in 0..32 {
            // Original FUN_00414808: eight letters 'A' + random(25), no extension.
            let mut bytes = [0u8; 8];
            crate::native::random_bytes(&mut bytes)?;
            let name: String = bytes.iter().map(|b| char::from(b'A' + b % 25)).collect();
            let candidate = parent.join(name);
            if fs::symlink_metadata(&candidate).is_err() {
                randomized = Some(candidate);
                break;
            }
        }
        let randomized =
            randomized.ok_or("Could not create a unique temporary name for the shredded file")?;
        fs::rename(p, &randomized).map_err(|e| e.to_string())?;
        if let Err(delete) = fs::remove_file(&randomized) {
            return match fs::rename(&randomized, p) {
                Ok(()) => Err(delete.to_string()),
                Err(restore) => Err(format!(
                    "The shredded file could not be deleted or restored to its original name. It remains at: {} ({delete}; {restore})",
                    randomized.display()
                )),
            };
        }
        self.files += 1;
        self.progress(p);
        Ok(())
    }
    /// C# ResumeFileAsync: an error when the existing file is larger than the source or its front differs; otherwise writes the rest and matches times and attributes.
    /// A move deletes the source afterwards.
    fn resume_file(
        &mut self,
        s: &Path,
        d: &Path,
        m: &fs::Metadata,
        moving: bool,
        description: Option<String>,
    ) -> Result<bool, String> {
        let (mut input, delete_right) = open_transfer_source(s, m.len(), moving)?;
        let (mut out, original_permissions) = open_resume_target(d)?;
        let mut rollback = None;
        let written = (|| -> Result<(), String> {
            let before = out.metadata().map_err(|e| e.to_string())?;
            let existing = before.len();
            if existing > m.len() {
                return Err(Diag::ResumeLarger.render(self.language.as_ref()));
            }
            let chunk = self.prepare_transfer_buffers(existing, true);
            let mut remaining = existing;
            while remaining > 0 {
                self.check()?;
                let n = remaining.min(chunk as u64) as usize;
                input
                    .read_exact(&mut self.copy_buffer[..n])
                    .map_err(|e| e.to_string())?;
                out.read_exact(&mut self.verify_buffer[..n])
                    .map_err(|e| e.to_string())?;
                if self.copy_buffer[..n] != self.verify_buffer[..n] {
                    return Err(Diag::ResumeMismatch.render(self.language.as_ref()));
                }
                remaining -= n as u64;
            }
            // No truncate or append is allowed before the entire existing
            // prefix is verified. This same handle remains locked to writers
            // and deletion through commit or rollback.
            rollback = Some(before);
            let chunk = self.prepare_transfer_buffers(m.len().saturating_sub(existing), false);
            let mut copied = existing;
            while copied < m.len() {
                self.check()?;
                let want = (m.len() - copied).min(chunk as u64) as usize;
                let n = match input.read(&mut self.copy_buffer[..want]) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    result => result.map_err(|e| e.to_string())?,
                };
                if n == 0 {
                    break;
                }
                out.write_all(&self.copy_buffer[..n])
                    .map_err(|e| e.to_string())?;
                self.bytes += n as u64;
                copied = copied.saturating_add(n as u64);
                self.copy_progress(s, d);
            }
            let actual = input.metadata().map_err(|e| e.to_string())?;
            if copied != m.len()
                || actual.len() != m.len()
                || actual.modified().ok() != m.modified().ok()
            {
                return Err(Diag::SourceChanged.render(self.language.as_ref()));
            }
            self.check()?;
            out.sync_all().map_err(|e| e.to_string())?;
            preserve_times(&out, m)?;
            let mut permissions = m.permissions();
            if self.clear_copied_read_only(s) {
                permissions.set_readonly(false);
            }
            out.set_permissions(permissions).map_err(|e| e.to_string())
        })();
        if let Err(mut error) = written {
            if let Some(before) = rollback {
                if let Err(restore) = out.set_len(before.len()).and_then(|()| out.sync_all()) {
                    error.push_str(&format!(
                        " (the partly resumed file could not be restored: {restore})"
                    ));
                }
                if let Err(restore) = preserve_times(&out, &before) {
                    error.push_str(&format!(
                        " (the original file times could not be restored: {restore})"
                    ));
                }
            }
            if let Err(restore) = out.set_permissions(original_permissions) {
                error.push_str(&format!(
                    " (the original file permissions could not be restored: {restore})"
                ));
            }
            return Err(error);
        }
        self.files += 1;
        self.copy_progress(s, d);
        self.record_description(s, d, description, false);
        if moving {
            self.check()?;
            finish_transfer_source(input, s, delete_right)?;
            if let Some(transfer) = self.transfers.last_mut()
                && transfer.source_directory.join(&transfer.source_name) == s
            {
                transfer.move_entry = true;
            }
        }
        drop(out);
        Ok(true)
    }
    fn replace_folder(
        &mut self,
        source: &Path,
        target: &Path,
        moving: bool,
        description: Option<String>,
        depth: usize,
        boundary: bool,
        ticket: &mut Option<InventoryEntry>,
    ) -> Result<bool, String> {
        let parent = target
            .parent()
            .ok_or("Replacement destination has no parent")?;
        let mut original_target = replacement_inventory(target, &self.cancel, true)?;
        let mut original_source = if moving {
            Some(replacement_inventory(source, &self.cancel, true)?)
        } else {
            None
        };
        let staging = DirectoryStage::unique(parent, "replace-stage")?;
        let stage = staging.path.join("data");
        let backup = unique_path(parent, "replace-backup");
        let checkpoint = self.transfers.len();
        let files_before = self.files;
        // This operation replaces an entire tree. For a move, carry the
        // raw description sidecars as ordinary files, including unknown
        // or orphaned records, rather than deleting their original bytes
        // after generating a potentially different description catalog.
        let descriptions = self.options.use_descriptions;
        if moving {
            self.options.use_descriptions = false;
        }
        let copied = self.copy_depth(source, &stage, false, depth + 1, boundary, ticket);
        self.options.use_descriptions = descriptions;
        let staged_transfers = self.transfers.split_off(checkpoint);
        let staged_transfers: Vec<_> = staged_transfers
            .into_iter()
            .filter(|t| t.destination_directory.starts_with(&stage))
            .collect();
        let mut swapped = false;
        let result = (|| {
            if !copied? {
                return Err(
                    "Replacement staging had errors; existing destination was retained".into(),
                );
            }
            let errors = compat::apply_description_transfers(&staged_transfers);
            if !errors.is_empty() {
                return Err(errors.join("; "));
            }
            check_cancel(&self.cancel)?;
            let mut staged = replacement_inventory(&stage, &self.cancel, true)?;
            #[cfg(test)]
            REPLACE_BEFORE_PUBLISH.with(|hook| {
                if let Some(hook) = hook.borrow_mut().take() {
                    hook(source, target, &stage);
                }
            });
            if let Some(original) = &original_source {
                verify_replacement_inventory(source, original, &self.cancel)?;
                if !replacement_layout_matches(&original.receipts, &staged.receipts) {
                    return Err(
                        "Staged replacement differs from the original source inventory".into(),
                    );
                }
            }
            verify_replacement_inventory(target, &original_target, &self.cancel)?;
            ensure_plain_path(target)?;
            // WSL may deny a directory rename while descendants have
            // open handles even with shared DELETE. Release only the
            // trees being renamed, then recheck and reacquire them.
            // Source handles remain pinned through the entire operation.
            original_target.release_rename_pins();
            staged.release_rename_pins();
            check_cancel(&self.cancel)?;
            rename_new(target, &backup)?;
            if replacement_metadata_handle(&backup, false)
                .ok()
                .and_then(|handle| replacement_identity(&handle, original_target.wsl))
                != Some(original_target.receipts[0].identity)
            {
                if let Err(error) = rename_new(&backup, target) {
                    return Err(format!(
                        "Replacement destination changed; displaced folder retained at {}: {error}",
                        backup.display()
                    ));
                }
                return Err("Replacement destination changed before commit".into());
            }
            if let Err(error) = rename_new(&stage, target) {
                if let Err(restore) = rename_new(&backup, target) {
                    return Err(format!(
                        "{error}; original folder retained at {} because rollback failed: {restore}",
                        backup.display()
                    ));
                }
                return Err(error);
            }
            swapped = true;
            #[cfg(test)]
            REPLACE_AFTER_PUBLISH.with(|hook| {
                if let Some(hook) = hook.borrow_mut().take() {
                    hook(source, target, &backup);
                }
            });
            self.record_description(source, target, description, false);
            // Keep the published root pinned while cleaning either tree.
            // File-level receipts and read handles still verify each leaf.
            let published = replacement_metadata_handle(target, true).map_err(|e| {
                format!(
                    "Replacement committed; previous folder retained at {}: {e}",
                    backup.display()
                )
            })?;
            if replacement_identity(&published, staged.wsl) != Some(staged.receipts[0].identity) {
                return Err(format!(
                    "Published replacement changed; previous folder retained at {}",
                    backup.display()
                ));
            }
            if let Err(e) = verify_replacement_inventory(target, &staged, &self.cancel)
                .and_then(|_| staged.reacquire_rename_pins(target, &self.cancel))
                .and_then(|_| original_target.reacquire_rename_pins(&backup, &self.cancel))
                .and_then(|_| {
                    self.remove_replacement_inventory(&backup, &mut original_target, None)
                })
            {
                return Err(format!(
                    "Replacement committed; original folder retained at {}: {e}",
                    backup.display()
                ));
            }
            if let Some(original) = &mut original_source {
                self.remove_replacement_inventory(source, original, Some((target, &staged)))?;
                if let Some(t) = self.transfers.last_mut()
                    && t.source_directory.join(&t.source_name) == source
                {
                    t.move_entry = true;
                }
            }
            Ok(true)
        })();
        if result.is_err() && !swapped {
            self.files = files_before;
        }
        result
    }
    fn remove_replacement_inventory(
        &mut self,
        root: &Path,
        inventory: &mut ReplaceInventory,
        published: Option<(&Path, &ReplaceInventory)>,
    ) -> Result<(), String> {
        verify_replacement_inventory(root, inventory, &self.cancel)?;
        if let Some((_, targets)) = published
            && !replacement_layout_matches(&inventory.receipts, &targets.receipts)
        {
            return Err("Published replacement layout differs; source retained".into());
        }
        // Reverse preorder: only original recorded leaves and then empty
        // directories may be removed. Never enumerate a live tree as a
        // new deletion authority after publication.
        let mut remaining_links = replacement_link_groups(&inventory.receipts, &self.cancel)?;
        for index in (0..inventory.receipts.len()).rev() {
            let receipt = inventory.receipts[index].clone();
            check_cancel(&self.cancel)?;
            let source = root.join(&receipt.relative);
            let changed = || format!("Replacement object changed; retained: {}", source.display());
            ensure_plain_path(&source)?;
            let destination = published.map(|(target, entries)| {
                (
                    target.join(&receipt.relative),
                    &entries.receipts[index],
                    entries.wsl,
                )
            });
            if let Some((len, _, _)) = receipt.file {
                let (mut input, right) = open_transfer_source(&source, len, true)?;
                right.as_ref().map_err(Clone::clone)?;
                if replacement_receipt(&input, receipt.relative.clone(), inventory.wsl)? != receipt
                {
                    return Err(changed());
                }
                let mut pinned_target = None;
                if let Some((path, expected, wsl)) = destination {
                    ensure_plain_path(&path)?;
                    let mut target = open_read_sequential(&path, len)?;
                    if replacement_receipt(&target, expected.relative.clone(), wsl)? != *expected {
                        return Err(changed());
                    }
                    let chunk = self.prepare_transfer_buffers(len, true);
                    let mut remaining = len;
                    while remaining != 0 {
                        check_cancel(&self.cancel)?;
                        let n = remaining.min(chunk as u64) as usize;
                        input
                            .read_exact(&mut self.copy_buffer[..n])
                            .map_err(|e| e.to_string())?;
                        target
                            .read_exact(&mut self.verify_buffer[..n])
                            .map_err(|e| e.to_string())?;
                        if self.copy_buffer[..n] != self.verify_buffer[..n] {
                            return Err(changed());
                        }
                        remaining -= n as u64;
                    }
                    if input.read(&mut [0; 1]).map_err(|e| e.to_string())? != 0
                        || target.read(&mut [0; 1]).map_err(|e| e.to_string())? != 0
                        || replacement_receipt(&input, receipt.relative.clone(), inventory.wsl)?
                            != receipt
                        || replacement_receipt(&target, expected.relative.clone(), wsl)?
                            != *expected
                    {
                        return Err(changed());
                    }
                    pinned_target = Some(target);
                }
                check_cancel(&self.cancel)?;
                let mut links = remaining_links.get_mut(&receipt.identity);
                if let Some(group) = links.as_mut()
                    && group.pop() != Some(index)
                {
                    return Err("Replacement link inventory changed".into());
                }
                // Unlinking one NTFS name updates the shared object's change
                // time. Hold a surviving name open without write sharing
                // across our own unlink, then refresh only that timestamp.
                let sibling =
                    if let Some(next) = links.as_ref().and_then(|group| group.last()).copied() {
                        use std::os::windows::fs::OpenOptionsExt;
                        use windows_sys::Win32::Storage::FileSystem::{
                            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
                        };
                        let expected = &inventory.receipts[next];
                        let path = root.join(&expected.relative);
                        ensure_plain_path(&path)?;
                        let handle = OpenOptions::new()
                            .read(true)
                            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
                            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                            .open(path)
                            .map_err(|e| e.to_string())?;
                        if replacement_receipt(&handle, expected.relative.clone(), inventory.wsl)?
                            != *expected
                        {
                            return Err(changed());
                        }
                        Some((handle, next))
                    } else {
                        None
                    };
                inventory.release_pin(index, &input)?;
                finish_replacement_file(input, &source, right)?;
                if let Some((handle, next)) = sibling {
                    let expected = &inventory.receipts[next];
                    let actual =
                        replacement_receipt(&handle, expected.relative.clone(), inventory.wsl)?;
                    let (len, modified, change) = actual.file.ok_or_else(changed)?;
                    if actual.identity != expected.identity
                        || expected.file.map(|f| (f.0, f.1)) != Some((len, modified))
                    {
                        return Err(changed());
                    }
                    for &other in links.as_ref().unwrap().iter() {
                        let file = inventory.receipts[other].file.as_mut().unwrap();
                        file.2 = change;
                    }
                }
                drop(pinned_target);
            } else {
                let (directory, right) = open_move_directory(&source)?;
                if replacement_identity(&directory, inventory.wsl) != Some(receipt.identity) {
                    return Err(changed());
                }
                let pinned_target = if let Some((path, expected, wsl)) = destination {
                    ensure_plain_path(&path)?;
                    let handle = replacement_metadata_handle(&path, true)?;
                    if replacement_identity(&handle, wsl) != Some(expected.identity) {
                        return Err(changed());
                    }
                    Some(handle)
                } else {
                    None
                };
                check_cancel(&self.cancel)?;
                inventory.release_pin(index, &directory)?;
                finish_transfer_source(directory, &source, right)?;
                drop(pinned_target);
            }
        }
        Ok(())
    }
}
/// C# GetAvailableTarget: the first free name from "name (2).ext" for files and "name (2)" for folders.
fn available_target(path: &Path, directory: bool) -> Result<PathBuf, String> {
    let parent = path.parent().ok_or("No destination parent")?;
    let name = path
        .file_name()
        .ok_or("Invalid target name")?
        .to_string_lossy()
        .into_owned();
    let extension = if directory {
        ""
    } else {
        // Path.GetExtension: from the last dot (if the only dot is at the start, the whole name is the extension).
        name.rfind('.').map_or("", |i| &name[i..])
    };
    let stem = &name[..name.len() - extension.len()];
    for suffix in 2u64.. {
        let candidate = parent.join(format!("{stem} ({suffix}){extension}"));
        if fs::symlink_metadata(&candidate).is_err() {
            return Ok(candidate);
        }
    }
    unreachable!()
}
fn absolute(path: &Path) -> Result<PathBuf, String> {
    let p = std::path::absolute(path).map_err(|e| e.to_string())?;
    let mut clean = PathBuf::with_capacity(p.as_os_str().len());
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                clean.pop();
            }
            std::path::Component::CurDir => {}
            _ => clean.push(c.as_os_str()),
        }
    }
    Ok(clean)
}
fn same_transfer_path(source: &Path, target: &Path) -> bool {
    literal_guard_key(source) == literal_guard_key(target)
        || transfer_guard_key(source) == transfer_guard_key(target)
}

fn same_existing_directory(source: &Path, target: &Path) -> bool {
    #[cfg(windows)]
    {
        if let Some(identity) =
            crate::native::folder_size_identity(source).filter(|(_, id, _)| *id != 0)
        {
            return crate::native::folder_size_identity(target) == Some(identity);
        }
    }
    let _ = (source, target);
    false
}

/// A conservative lexical overlap key, not a file identity. Standard and
/// extended-length spellings of DOS/UNC paths must agree. Other device
/// namespaces are deliberately not reinterpreted.
fn literal_guard_key(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', "\\").to_lowercase();
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        if let Some(Component::Prefix(prefix)) = path.components().next() {
            match prefix.kind() {
                Prefix::VerbatimUNC(..) => {
                    if let Some(rest) = text.strip_prefix(r"\\?\unc\") {
                        return format!("\\\\{}", rest.trim_end_matches('\\'));
                    }
                }
                Prefix::VerbatimDisk(_) => {
                    if let Some(rest) = text.strip_prefix(r"\\?\") {
                        return rest.trim_end_matches('\\').to_owned();
                    }
                }
                _ => {}
            }
        }
    }
    text.trim_end_matches('\\').to_owned()
}

#[cfg(windows)]
fn mapped_unc_guard_key(path: &Path, target: &Path) -> Option<String> {
    use std::path::{Component, Prefix};
    if !path.is_absolute()
        || !matches!(path.components().next(), Some(Component::Prefix(p))
            if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        || !matches!(target.components().next(), Some(Component::Prefix(p))
            if matches!(p.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)))
    {
        return None;
    }
    let mut result = target.to_path_buf();
    for component in path.components().skip(1) {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => result.push(name),
            _ => return None,
        }
    }
    Some(literal_guard_key(&result))
}

fn live_mapped_guard_key(path: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        let target = crate::native::drive_unc_target(path)?;
        mapped_unc_guard_key(path, Path::new(&target)).map(normalize_wsl_guard_alias)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

fn transfer_guard_key(path: &Path) -> String {
    live_mapped_guard_key(path)
        .unwrap_or_else(|| normalize_wsl_guard_alias(literal_guard_key(path)))
}

fn normalize_wsl_guard_alias(key: String) -> String {
    match key.strip_prefix(r"\\wsl$\") {
        Some(rest) => format!(r"\\wsl.localhost\{rest}"),
        None => key,
    }
}

fn guard_key_contains(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|suffix| suffix.starts_with('\\'))
}
fn inside(source: &Path, target: &Path) -> Result<bool, String> {
    Ok(inside_absolute(&absolute(source)?, &absolute(target)?))
}
/// Skip a redundant preflight stat only when two absolute lexical paths
/// prove that the legacy containment rule cannot match. Relative or
/// unnormalizable paths retain the metadata-first behavior.
fn absolute_preflight_path(path: &Path) -> Option<PathBuf> {
    path.is_absolute()
        .then(|| absolute(path))
        .and_then(Result::ok)
}

fn recursive_transfer(
    source: &Path,
    destination: &Path,
    destination_absolute: Option<&Path>,
) -> Result<bool, String> {
    let candidate = match (destination_absolute, absolute_preflight_path(source)) {
        (Some(d), Some(s)) => inside_absolute(&s, d),
        _ => true,
    };
    if !fs::symlink_metadata(source).is_ok_and(|meta| meta.is_dir()) {
        return Ok(false);
    }
    if candidate && inside(source, destination)? {
        return Ok(true);
    }
    // A short DOS name, SUBST or another filesystem alias can resolve
    // to an existing ancestor despite different lexical spellings.
    // Check actual directory identities before creating a destination.
    #[cfg(windows)]
    if let Some(identity) =
        crate::native::folder_size_identity(source).filter(|(_, id, _)| *id != 0)
    {
        for ancestor in destination.ancestors() {
            if !ancestor.as_os_str().is_empty()
                && crate::native::folder_size_identity(ancestor) == Some(identity)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}
/// Same lexical containment rule as inside, but accepts already-cleaned
/// absolute paths. Do not use it as a substitute for reparse/handle checks.
fn inside_absolute(source: &Path, target: &Path) -> bool {
    #[cfg(windows)]
    {
        if guard_key_contains(&literal_guard_key(target), &literal_guard_key(source)) {
            return true;
        }
        let (s, t) = (transfer_guard_key(source), transfer_guard_key(target));
        guard_key_contains(&t, &s)
    }
    #[cfg(not(windows))]
    {
        target.starts_with(source)
    }
}
/// Network providers without a verified recoverable Trash route must not
/// be passed to the Windows shell's FOF_ALLOWUNDO (which is only a hint).
pub fn is_network_delete_path(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        match path.components().next() {
            Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)) =>
            {
                true
            }
            _ => {
                crate::native::disk_capacity_root(path)
                    .is_some_and(|root| crate::native::is_network_drive(&root))
                    || is_wsl_unc(path)
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Local Windows paths retain the existing Recycle Bin route. On WSL use
/// the distro's optional GIO provider only if it advertises can-trash.
/// Other remote providers cannot promise recoverability.
pub fn recycle_available(paths: &[PathBuf]) -> bool {
    recycle_available_cancellable(paths, &AtomicBool::new(false))
}
pub fn recycle_available_cancellable(paths: &[PathBuf], cancel: &AtomicBool) -> bool {
    if cancel.load(Ordering::Relaxed) {
        return false;
    }
    #[cfg(windows)]
    {
        let mut wsl = Vec::new();
        for path in paths {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            if is_wsl_unc(path) {
                wsl.push(path.clone());
            } else if is_network_delete_path(path) {
                return false;
            }
        }
        wsl.is_empty() || crate::wsl_trash::can_trash(&wsl, cancel)
    }
    #[cfg(not(windows))]
    {
        let _ = paths;
        false
    }
}

#[derive(Default)]
struct RecycleSession {
    #[cfg(windows)]
    wsl: Option<crate::wsl_trash::Session>,
}
fn recycle(path: &Path, session: &mut RecycleSession) -> Result<(), String> {
    #[cfg(windows)]
    {
        if is_wsl_unc(path) {
            ensure_plain_path(path)?;
            return crate::wsl_trash::trash(path, &mut session.wsl);
        }
        if is_network_delete_path(path) {
            return Err("Recycle Bin is unavailable for this network path; permanent deletion requires confirmation".into());
        }
    }
    ensure_plain_path(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[repr(C)]
        struct Op {
            hwnd: *mut std::ffi::c_void,
            func: u32,
            from: *const u16,
            to: *const u16,
            flags: u16,
            aborted: i32,
            mappings: *mut std::ffi::c_void,
            title: *const u16,
        }
        #[link(name = "shell32")]
        unsafe extern "system" {
            fn SHFileOperationW(op: *mut Op) -> i32;
        }
        let path = absolute(path)?;
        let from: Vec<_> = path.as_os_str().encode_wide().chain([0, 0]).collect();
        let mut op = Op {
            hwnd: std::ptr::null_mut(),
            func: 3,
            from: from.as_ptr(),
            to: std::ptr::null(),
            flags: 0x40 | 0x10 | 0x4 | 0x400,
            aborted: 0,
            mappings: std::ptr::null_mut(),
            title: std::ptr::null(),
        };
        let result = unsafe { SHFileOperationW(&mut op) };
        if result != 0 || op.aborted != 0 {
            Err(format!("Recycle failed or cancelled ({result})"))
        } else {
            Ok(())
        }
    }
    #[cfg(not(windows))]
    {
        Err("Recycle Bin is only available on Windows".into())
    }
}

#[cfg(test)]
mod safety_tests {
    use super::*;
    #[test]
    fn batch5581_network_recycle_never_reaches_windows_shell() {
        for p in [
            r"\\example.invalid\share\file",
            r"\\?\UNC\example.invalid\share\folder",
        ] {
            let path = Path::new(p);
            assert!(is_network_delete_path(path));
            assert!(!recycle_available(&[path.to_owned()]));
            assert!(
                recycle(path, &mut RecycleSession::default())
                    .unwrap_err()
                    .contains("confirmation")
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn normalized_containment_matches_legacy_for_copy_and_move_paths() {
        let paths = [
            r"C:\data",
            r"C:\data\x",
            r"C:\data2",
            r"c:\DATA\x",
            r"C:\data\..\other",
            r"C:\",
            r".\a",
            r".\a\..\b",
            "C:\\\u{00c9}",
            "C:\\\u{00e9}",
            r"\\server\share\folder",
            r"\\server\share\folder\item",
        ];
        for source in paths {
            for target in paths {
                let s = absolute(Path::new(source)).unwrap();
                let t = absolute(Path::new(target)).unwrap();
                let old_s = s.to_string_lossy().to_lowercase();
                let old_t = t.to_string_lossy().to_lowercase();
                let old = old_t.starts_with(&(old_s.trim_end_matches('\\').to_owned() + "\\"))
                    || old_s.trim_end_matches('\\') == old_t.trim_end_matches('\\');
                assert_eq!(inside_absolute(&s, &t), old, "{source} -> {target}");
                assert_eq!(inside(Path::new(source), Path::new(target)).unwrap(), old);
            }
        }
    }
    #[cfg(windows)]
    #[test]
    fn path_guard_handles_verbatim_and_mapped_unc_aliases() {
        for (plain, extended, child) in [
            (r"C:\data", r"\\?\C:\data", r"\\?\C:\data\child"),
            (
                r"\\server\share\folder",
                r"\\?\UNC\server\share\folder",
                r"\\?\UNC\server\share\folder\child",
            ),
            (
                r"\\wsl.localhost\Ubuntu\tmp",
                r"\\?\UNC\wsl.localhost\Ubuntu\tmp",
                r"\\?\UNC\wsl.localhost\Ubuntu\tmp\child",
            ),
        ] {
            let (plain, extended, child) =
                (Path::new(plain), Path::new(extended), Path::new(child));
            assert!(same_transfer_path(plain, extended));
            assert!(inside_absolute(plain, child));
            assert!(inside_absolute(extended, child));
            assert!(same_or_inside(child, plain));
            assert!(delete_path_contains(child, extended));
            assert_eq!(operation_path_key(plain), operation_path_key(extended));
            for root in [plain, extended] {
                let roots = [root.to_owned()];
                assert!(DeleteSkipRoots::new(&roots).contains(child, true));
                assert!(DeleteSkipRoots::new(&roots).contains(child, false));
                assert!(ProgressSkipRoots::new(&roots).contains(child));
            }
        }
        assert_eq!(
            mapped_unc_guard_key(
                Path::new(r"X:\Folder\child"),
                Path::new(r"\\Server\Share\Root")
            )
            .as_deref(),
            Some(r"\\server\share\root\folder\child")
        );
        assert_eq!(
            mapped_unc_guard_key(
                Path::new(r"\\?\X:\Folder\child"),
                Path::new(r"\\?\UNC\Server\Share\Root")
            )
            .as_deref(),
            Some(r"\\server\share\root\folder\child")
        );
        assert!(
            mapped_unc_guard_key(Path::new(r"X:relative"), Path::new(r"\\server\share")).is_none()
        );
        assert!(mapped_unc_guard_key(Path::new(r"X:\folder"), Path::new(r"C:\data")).is_none());
        assert!(!inside_absolute(
            Path::new(r"\\server\share\folder"),
            Path::new(r"\\?\UNC\server\share\folder2")
        ));
        assert!(inside_absolute(
            Path::new(r"C:\"),
            Path::new(r"\\?\C:\child")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_alias_recursive_copy_and_protected_delete_keep_original() {
        let root = tests::fixture();
        let source = root.join("source");
        fs::create_dir_all(source.join("keep")).unwrap();
        fs::write(source.join("keep/data.bin"), b"untouched").unwrap();
        fs::write(source.join("remove.bin"), b"remove").unwrap();
        let extended = fs::canonicalize(&source).unwrap();
        assert!(
            recursive_transfer(
                &source,
                &extended.join("new-dest"),
                Some(&extended.join("new-dest"))
            )
            .unwrap()
        );
        let (tx, rx) = mpsc::channel();
        run(
            Operation::Copy {
                sources: vec![source.clone()],
                destination: extended.join("new-dest"),
                move_files: false,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        assert!(rx.try_iter().any(|e| matches!(e, Event::Fatal(_))));
        assert!(!source.join("new-dest").exists());
        // Compare equivalent long-name spellings for lexical exclusions.
        // The preceding admission test also handles short-name aliases.
        let plain = PathBuf::from(extended.to_string_lossy().trim_start_matches(r"\\?\"));
        let (tx, rx) = mpsc::channel();
        run(
            Operation::DeleteSkipping {
                sources: vec![plain],
                skipped: vec![extended.join("keep")],
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        let events = rx.try_iter().collect::<Vec<_>>();
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
            )),
            "{events:?}"
        );
        assert_eq!(
            fs::read(source.join("keep/data.bin")).unwrap(),
            b"untouched"
        );
        assert!(!source.join("remove.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn move_directory_handle_preserves_late_children_and_prevents_replacement() {
        let root = tests::fixture();
        let source = root.join("source");
        let replacement = root.join("renamed");
        fs::create_dir(&source).unwrap();
        let (directory, right) = open_move_directory(&source).unwrap();
        assert!(right.is_ok());
        let identity = file_object_identity(&directory).unwrap();
        assert_eq!(crate::native::folder_size_identity(&source), Some(identity));
        assert!(rename_new(&source, &replacement).is_err());
        assert!(!replacement.exists());
        fs::write(source.join("late.bin"), b"new child").unwrap();
        assert!(finish_transfer_source(directory, &source, right).is_err());
        assert_eq!(fs::read(source.join("late.bin")).unwrap(), b"new child");
        fs::remove_file(source.join("late.bin")).unwrap();
        let (directory, right) = open_move_directory(&source).unwrap();
        assert_eq!(file_object_identity(&directory), Some(identity));
        finish_transfer_source(directory, &source, right).unwrap();
        assert!(!source.exists());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn same_volume_move_preserves_readonly_files_without_copy_delete_failure() {
        let p = tests::fixture();
        fs::create_dir(p.join("source")).unwrap();
        fs::write(p.join("source/a"), b"payload").unwrap();
        let mut permissions = fs::metadata(p.join("source/a")).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(p.join("source/a"), permissions).unwrap();
        let (tx, rx) = mpsc::channel();
        run(
            Operation::Copy {
                sources: vec![p.join("source")],
                destination: p.join("out"),
                move_files: true,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        let events: Vec<_> = rx.into_iter().collect();
        assert!(
            !events.iter().any(|e| matches!(e, Event::Error { .. })),
            "{events:?}"
        );
        assert!(!p.join("source").exists());
        assert_eq!(fs::read(p.join("out/source/a")).unwrap(), b"payload");
        assert!(
            fs::metadata(p.join("out/source/a"))
                .unwrap()
                .permissions()
                .readonly()
        );
        let mut permissions = fs::metadata(p.join("out/source/a")).unwrap().permissions();
        permissions.set_readonly(false);
        fs::set_permissions(p.join("out/source/a"), permissions).unwrap();
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn configured_copy_can_replace_readonly_target() {
        // Original FUN_004134e0: overwrite clears the destination attributes (0x20) and replaces it regardless of the setting (remreadonly).
        let p = tests::prepared();
        let mut permissions = fs::metadata(p.join("out/a")).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(p.join("out/a"), permissions).unwrap();
        let (tx, rx) = mpsc::channel();
        let source = p.join("in/a");
        let destination = p.join("out");
        let worker = std::thread::spawn(move || {
            run_with_options(
                Operation::Copy {
                    sources: vec![source],
                    destination,
                    move_files: false,
                },
                tx,
                Arc::new(AtomicBool::new(false)),
                OperationOptions {
                    remove_read_only: false,
                    use_descriptions: true,
                    ..Default::default()
                },
            )
        });
        let mut errors = Vec::new();
        for event in rx {
            match event {
                Event::Conflict { reply, .. } => reply.send(ConflictChoice::Overwrite).unwrap(),
                Event::Error { message, .. } => errors.push(message),
                _ => {}
            }
        }
        worker.join().unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(fs::read(p.join("out/a")).unwrap(), b"new");
        assert!(
            !fs::metadata(p.join("out/a"))
                .unwrap()
                .permissions()
                .readonly()
        );
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn operation_options_clear_copied_readonly_and_disable_comment_writes() {
        let p = tests::prepared();
        fs::remove_file(p.join("out/a")).unwrap();
        compat::set_description(&p.join("in"), "a", "source note", true).unwrap();
        let mut permissions = fs::metadata(p.join("in/a")).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(p.join("in/a"), permissions).unwrap();
        let (tx, rx) = mpsc::channel();
        run_with_options(
            Operation::Copy {
                sources: vec![p.join("in/a")],
                destination: p.join("out"),
                move_files: false,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
            OperationOptions {
                remove_read_only: true,
                use_descriptions: false,
                ..Default::default()
            },
        );
        let events: Vec<_> = rx.into_iter().collect();
        assert!(
            !events.iter().any(|e| matches!(e, Event::Error { .. })),
            "{events:?}"
        );
        // Original FUN_00412b00: read-only clearing applies only when the source is a CD/DVD (GetDriveTypeW 5), so copying from a fixed disk keeps it.
        assert!(!on_optical_drive(&p.join("in/a")));
        assert!(
            fs::metadata(p.join("out/a"))
                .unwrap()
                .permissions()
                .readonly(),
            "a copy from a fixed disk keeps the read-only attribute"
        );
        let mut out_permissions = fs::metadata(p.join("out/a")).unwrap().permissions();
        out_permissions.set_readonly(false);
        fs::set_permissions(p.join("out/a"), out_permissions).unwrap();
        assert!(!p.join("out/descript.dat").exists());
        let mut permissions = fs::metadata(p.join("in/a")).unwrap().permissions();
        permissions.set_readonly(false);
        fs::set_permissions(p.join("in/a"), permissions).unwrap();
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn copy_move_delete_transfer_real_description_metadata() {
        let p = tests::prepared();
        compat::set_description(&p.join("in"), "a", "source note", true).unwrap();
        compat::set_description(&p.join("out"), "a", "old note", true).unwrap();
        tests::copy(&p, false, false, ConflictChoice::Overwrite);
        assert_eq!(
            compat::read_descriptions(&p.join("out"), true)
                .unwrap()
                .get("a")
                .unwrap(),
            "source note"
        );
        assert_eq!(
            compat::read_descriptions(&p.join("in"), true)
                .unwrap()
                .get("a")
                .unwrap(),
            "source note"
        );
        tests::copy(&p, true, false, ConflictChoice::Overwrite);
        assert!(
            !compat::read_descriptions(&p.join("in"), true)
                .unwrap()
                .contains_key("a")
        );
        let (tx, rx) = mpsc::channel();
        run(
            Operation::Delete {
                sources: vec![p.join("out/a")],
                recycle: false,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        let events: Vec<_> = rx.into_iter().collect();
        assert!(
            !events.iter().any(|e| matches!(e, Event::Error { .. })),
            "{events:?}"
        );
        assert!(
            !compat::read_descriptions(&p.join("out"), true)
                .unwrap()
                .contains_key("a")
        );
        fs::remove_dir_all(p).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn failed_replacement_with_junction_retains_original_tree_and_source() {
        let p = tests::fixture();
        fs::create_dir_all(p.join("source")).unwrap();
        fs::create_dir_all(p.join("outside")).unwrap();
        fs::create_dir_all(p.join("out/source")).unwrap();
        fs::write(p.join("outside/secret"), b"safe").unwrap();
        fs::write(p.join("out/source/old"), b"old").unwrap();
        let result = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(p.join("source").join("link"))
            .arg(p.join("outside"))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let (tx, rx) = mpsc::channel();
        let source = p.join("source");
        let destination = p.join("out");
        let worker = std::thread::spawn(move || {
            run(
                Operation::Copy {
                    sources: vec![source],
                    destination,
                    move_files: true,
                },
                tx,
                Arc::new(AtomicBool::new(false)),
            )
        });
        let mut error = false;
        for event in rx {
            match event {
                Event::Conflict { reply, .. } => reply.send(ConflictChoice::ReplaceFolder).unwrap(),
                Event::Error { .. } => error = true,
                _ => {}
            }
        }
        worker.join().unwrap();
        assert!(error);
        assert_eq!(fs::read(p.join("out/source/old")).unwrap(), b"old");
        assert_eq!(fs::read(p.join("outside/secret")).unwrap(), b"safe");
        assert!(p.join("source").exists());
        fs::remove_dir(p.join("source/link")).unwrap();
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn replace_folder_stages_all_content_before_swapping_old_tree() {
        let p = tests::fixture();
        fs::create_dir_all(p.join("source/nested")).unwrap();
        fs::create_dir_all(p.join("out/source")).unwrap();
        fs::write(p.join("source/nested/new"), b"new").unwrap();
        fs::write(p.join("out/source/old"), b"old").unwrap();
        let (tx, rx) = mpsc::channel();
        let source = p.join("source");
        let destination = p.join("out");
        let worker = std::thread::spawn(move || {
            run(
                Operation::Copy {
                    sources: vec![source],
                    destination,
                    move_files: true,
                },
                tx,
                Arc::new(AtomicBool::new(false)),
            )
        });
        let mut errors = Vec::new();
        for event in rx {
            match event {
                Event::Conflict { reply, .. } => reply.send(ConflictChoice::ReplaceFolder).unwrap(),
                Event::Error { message, .. } => errors.push(message),
                _ => {}
            }
        }
        worker.join().unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!p.join("source").exists());
        assert!(!p.join("out/source/old").exists());
        assert_eq!(fs::read(p.join("out/source/nested/new")).unwrap(), b"new");
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn replacement_link_groups_match_full_index_and_cancel() {
        let receipts: Vec<_> = (0..4097usize)
            .map(|i| ReplaceReceipt {
                relative: PathBuf::from(format!("entry-{i}")),
                identity: (1 + (i % 3) as u32, (i % 47) as u64, (i % 5) as u64),
                file: (i % 17 != 0).then_some((i as u64, None, None)),
            })
            .collect();
        let mut expected = ReplacementLinkGroups::new();
        for (index, receipt) in receipts.iter().enumerate() {
            if receipt.file.is_some() {
                expected.entry(receipt.identity).or_default().push(index);
            }
        }
        expected.retain(|_, group| group.len() > 1);
        let cancel = AtomicBool::new(false);
        assert_eq!(
            replacement_link_groups(&receipts, &cancel).unwrap(),
            expected
        );
        assert!(replacement_link_groups(&[], &cancel).unwrap().is_empty());
        cancel.store(true, Ordering::Relaxed);
        assert!(replacement_link_groups(&receipts, &cancel).is_err());
        assert!(replacement_link_groups(&[], &cancel).is_err());
    }

    #[test]
    #[ignore = "isolated replacement-link index allocation A/B benchmark"]
    fn replacement_link_index_allocation_ab() {
        use windows_sys::Win32::System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
            Threading::GetCurrentProcess,
        };
        let memory = || {
            let mut m = PROCESS_MEMORY_COUNTERS_EX::default();
            m.cb = std::mem::size_of_val(&m) as u32;
            assert_ne!(
                unsafe {
                    K32GetProcessMemoryInfo(
                        GetCurrentProcess(),
                        (&mut m as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
                        m.cb,
                    )
                },
                0
            );
            (m.PrivateUsage, m.PeakPagefileUsage)
        };
        let count = 500_000usize;
        let receipts: Vec<_> = (0..count)
            .map(|i| ReplaceReceipt {
                relative: PathBuf::new(),
                identity: (1, (if i % 100 == 99 { i - 1 } else { i }) as u64 + 1, 1),
                file: Some((4096, None, None)),
            })
            .collect();
        let mode = std::env::var("NDR_REPLACE_LINK_INDEX_AB").unwrap();
        let before = memory();
        let started = Instant::now();
        let groups = match mode.as_str() {
            "full" => {
                let mut all = ReplacementLinkGroups::new();
                for (index, receipt) in receipts.iter().enumerate() {
                    all.entry(receipt.identity).or_default().push(index);
                }
                all
            }
            "aliases" => replacement_link_groups(&receipts, &AtomicBool::new(false)).unwrap(),
            _ => panic!("unknown mode"),
        };
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        let after = memory();
        assert_eq!(groups.len(), if mode == "full" { 495_000 } else { 5_000 });
        assert_eq!(
            groups.values().filter(|group| group.len() == 2).count(),
            5_000
        );
        eprintln!(
            "REPLACE_LINK_INDEX mode={mode} entries={count} groups={} private_delta={} peak_commit_delta={} elapsed_ms={elapsed:.3}",
            groups.len(),
            after.0 as i64 - before.0 as i64,
            after.1 as i64 - before.1 as i64
        );
        std::hint::black_box(groups);
    }

    #[test]
    #[ignore = "owned local large replacement tree, mixed hardlinks and exact byte verification"]
    fn replacement_move_large_tree_contract() {
        let p = tests::fixture();
        struct Owned(PathBuf);
        impl Drop for Owned {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _owned = Owned(p.clone());
        let source = p.join("source");
        let destination = p.join("out");
        let target = destination.join("source");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::write(target.join("obsolete"), b"old target").unwrap();
        fs::hard_link(target.join("obsolete"), p.join("external-old")).unwrap();
        for dir in 0..32 {
            let folder = source.join(format!("dir-{dir:02}"));
            fs::create_dir(&folder).unwrap();
            for i in 0..256u32 {
                fs::write(
                    folder.join(format!("file-{i:04}")),
                    [dir as u8, (i % 251) as u8, (i >> 8) as u8],
                )
                .unwrap();
            }
            fs::hard_link(folder.join("file-0000"), folder.join("z-alias")).unwrap();
            fs::hard_link(
                folder.join("file-0000"),
                p.join(format!("external-{dir:02}")),
            )
            .unwrap();
        }
        let (tx, rx) = mpsc::channel();
        let s = source.clone();
        let started = Instant::now();
        let worker = std::thread::spawn(move || {
            run(
                Operation::Copy {
                    sources: vec![s],
                    destination,
                    move_files: true,
                },
                tx,
                Arc::new(AtomicBool::new(false)),
            )
        });
        let mut errors = Vec::new();
        let mut finished = false;
        for event in rx {
            match event {
                Event::Conflict { reply, .. } => reply.send(ConflictChoice::ReplaceFolder).unwrap(),
                Event::Error { message, .. } | Event::Fatal(message) => errors.push(message),
                Event::Failure { .. } => errors.push("transfer failure".into()),
                Event::Finished { cancelled, .. } => {
                    assert!(!cancelled);
                    finished = true;
                }
                _ => {}
            }
        }
        worker.join().unwrap();
        let elapsed = started.elapsed();
        assert!(errors.is_empty(), "{errors:?}");
        assert!(finished && !source.exists());
        assert!(!target.join("obsolete").exists());
        assert_eq!(fs::read(p.join("external-old")).unwrap(), b"old target");
        assert_eq!(fs::read_dir(&target).unwrap().count(), 32);
        for dir in 0..32 {
            let folder = target.join(format!("dir-{dir:02}"));
            assert_eq!(fs::read_dir(&folder).unwrap().count(), 257);
            for i in 0..256u32 {
                assert_eq!(
                    fs::read(folder.join(format!("file-{i:04}"))).unwrap(),
                    [dir as u8, (i % 251) as u8, (i >> 8) as u8]
                );
            }
            assert_eq!(fs::read(folder.join("z-alias")).unwrap(), [dir as u8, 0, 0]);
            assert_eq!(
                fs::read(p.join(format!("external-{dir:02}"))).unwrap(),
                [dir as u8, 0, 0]
            );
        }
        println!(
            "REPLACE_LARGE_TREE files=8224 dirs=32 external_aliases=33 elapsed_ms={:.3}",
            elapsed.as_secs_f64() * 1000.0
        );
    }

    #[test]
    fn replacement_move_hardlinks_preserve_external_aliases() {
        replacement_move_hardlinks_case(false);
        replacement_move_hardlinks_case(true);
    }
    fn replacement_move_hardlinks_case(readonly: bool) {
        let p = tests::fixture();
        struct Owned(PathBuf);
        impl Drop for Owned {
            fn drop(&mut self) {
                for path in [
                    "external-new",
                    "external-old",
                    "out/source/a",
                    "out/source/b",
                ] {
                    let path = self.0.join(path);
                    if let Ok(meta) = fs::metadata(&path) {
                        let mut permissions = meta.permissions();
                        permissions.set_readonly(false);
                        let _ = fs::set_permissions(path, permissions);
                    }
                }
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _owned = Owned(p.clone());
        let source = p.join("source");
        let destination = p.join("out");
        let target = destination.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(source.join("a"), b"new data").unwrap();
        fs::hard_link(source.join("a"), source.join("b")).unwrap();
        fs::hard_link(source.join("a"), p.join("external-new")).unwrap();
        fs::write(target.join("a"), b"old data").unwrap();
        fs::hard_link(target.join("a"), target.join("b")).unwrap();
        fs::hard_link(target.join("a"), p.join("external-old")).unwrap();
        if readonly {
            for path in [source.join("a"), target.join("a")] {
                let mut permissions = fs::metadata(&path).unwrap().permissions();
                permissions.set_readonly(true);
                fs::set_permissions(path, permissions).unwrap();
            }
        }
        let (tx, rx) = mpsc::channel();
        let s = source.clone();
        let worker = std::thread::spawn(move || {
            run(
                Operation::Copy {
                    sources: vec![s],
                    destination,
                    move_files: true,
                },
                tx,
                Arc::new(AtomicBool::new(false)),
            );
        });
        let mut errors = Vec::new();
        for event in rx {
            match event {
                Event::Conflict { reply, .. } => reply.send(ConflictChoice::ReplaceFolder).unwrap(),
                Event::Error { message, .. } => errors.push(message),
                Event::Fatal(message) => errors.push(message),
                _ => {}
            }
        }
        worker.join().unwrap();
        assert_eq!(fs::read(p.join("external-old")).unwrap(), b"old data");
        assert_eq!(fs::read(p.join("external-new")).unwrap(), b"new data");
        assert_eq!(fs::read(target.join("a")).unwrap(), b"new data");
        assert_eq!(fs::read(target.join("b")).unwrap(), b"new data");
        for path in [
            p.join("external-old"),
            p.join("external-new"),
            target.join("a"),
            target.join("b"),
        ] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().readonly(),
                readonly
            );
        }
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!source.exists());
    }
    #[test]
    fn replacement_move_checks_original_objects_and_both_published_trees() {
        struct Owned(PathBuf);
        impl Drop for Owned {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        for scenario in 0..8 {
            let owned = Owned(tests::fixture());
            let root = &owned.0;
            let source = root.join("source");
            let output = root.join("out");
            let target = output.join("source");
            fs::create_dir_all(source.join("nested")).unwrap();
            fs::create_dir(source.join("empty")).unwrap();
            fs::create_dir_all(&target).unwrap();
            fs::write(source.join("nested/data"), b"same data").unwrap();
            fs::write(source.join("zero"), b"").unwrap();
            fs::write(source.join("descript.dat"), b"orphan original comment\r\n").unwrap();
            fs::write(
                source.join("nested/descript.ion"),
                b"data nested description\r\n",
            )
            .unwrap();
            fs::write(target.join("old"), b"old target").unwrap();
            let cancel = Arc::new(AtomicBool::new(false));
            let worker_cancel = Arc::clone(&cancel);
            let (tx, rx) = mpsc::channel();
            let outside = root.join("original-object");
            let s = source.clone();
            let o = output.clone();
            let worker = std::thread::spawn(move || {
                let mutation_cancel = worker_cancel.clone();
                let mutate =
                    Box::new(
                        move |source: &Path, target: &Path, third: &Path| match scenario {
                            1 => {
                                let file = source.join("nested/data");
                                let time = fs::metadata(&file).unwrap().modified().unwrap();
                                fs::rename(&file, &outside).unwrap();
                                fs::write(&file, b"same data").unwrap();
                                File::options()
                                    .write(true)
                                    .open(&file)
                                    .unwrap()
                                    .set_times(fs::FileTimes::new().set_modified(time))
                                    .unwrap();
                            }
                            2 => fs::write(target.join("old"), b"new target").unwrap(),
                            3 => fs::write(source.join("late"), b"late child").unwrap(),
                            4 => {
                                let file = source.join("nested/data");
                                let time = fs::metadata(&file).unwrap().modified().unwrap();
                                fs::write(&file, b"new bytes").unwrap();
                                File::options()
                                    .write(true)
                                    .open(&file)
                                    .unwrap()
                                    .set_times(fs::FileTimes::new().set_modified(time))
                                    .unwrap();
                            }
                            5 => {
                                let file = target.join("nested/data");
                                fs::rename(&file, &outside).unwrap();
                                fs::write(&file, b"same data").unwrap();
                            }
                            6 => fs::write(third.join("late"), b"late backup child").unwrap(),
                            7 => mutation_cancel.store(true, Ordering::Relaxed),
                            _ => {}
                        },
                    );
                if scenario <= 2 {
                    REPLACE_BEFORE_PUBLISH.with(|hook| *hook.borrow_mut() = Some(mutate));
                } else {
                    REPLACE_AFTER_PUBLISH.with(|hook| *hook.borrow_mut() = Some(mutate));
                }
                run(
                    Operation::Copy {
                        sources: vec![s],
                        destination: o,
                        move_files: true,
                    },
                    tx,
                    worker_cancel,
                );
            });
            let mut failed = false;
            for event in rx {
                match event {
                    Event::Conflict { reply, .. } => {
                        reply.send(ConflictChoice::ReplaceFolder).unwrap()
                    }
                    Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_) => failed = true,
                    _ => {}
                }
            }
            worker.join().unwrap();
            if scenario == 0 {
                assert!(!failed && !source.exists(), "normal replacement move");
            } else {
                assert!(
                    failed || cancel.load(Ordering::Relaxed),
                    "scenario {scenario}: change was not reported"
                );
                assert_eq!(
                    fs::read(source.join("nested/data")).unwrap(),
                    if scenario == 4 {
                        b"new bytes"
                    } else {
                        b"same data"
                    }
                );
                assert_eq!(
                    fs::read(source.join("descript.dat")).unwrap(),
                    b"orphan original comment\r\n"
                );
                assert_eq!(fs::metadata(source.join("zero")).unwrap().len(), 0);
            }
            if scenario == 1 {
                assert_eq!(
                    fs::read(root.join("original-object")).unwrap(),
                    b"same data"
                );
            }
            if (1..=2).contains(&scenario) {
                assert_eq!(
                    fs::read(target.join("old")).unwrap(),
                    if scenario == 2 {
                        b"new target"
                    } else {
                        b"old target"
                    }
                );
                assert!(!target.join("nested").exists());
            } else {
                assert_eq!(fs::read(target.join("nested/data")).unwrap(), b"same data");
                assert_eq!(
                    fs::read(target.join("descript.dat")).unwrap(),
                    b"orphan original comment\r\n"
                );
                assert_eq!(
                    fs::read(target.join("nested/descript.ion")).unwrap(),
                    b"data nested description\r\n"
                );
                assert!(target.join("empty").is_dir());
                assert!(!target.join("old").exists());
            }
            if scenario == 3 {
                assert_eq!(fs::read(source.join("late")).unwrap(), b"late child");
            }
            let backups: Vec<_> = fs::read_dir(&output)
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.is_dir() && path != &target)
                .collect();
            if scenario >= 5 {
                assert_eq!(
                    backups.len(),
                    1,
                    "scenario {scenario}: original destination backup"
                );
                assert_eq!(fs::read(backups[0].join("old")).unwrap(), b"old target");
                if scenario == 6 {
                    assert_eq!(
                        fs::read(backups[0].join("late")).unwrap(),
                        b"late backup child"
                    );
                }
            } else {
                assert!(
                    backups.is_empty(),
                    "scenario {scenario}: unexpected stage/backup"
                );
            }
            println!("REPLACEMENT_RACE_CASE {scenario} PASS");
        }
    }

    #[cfg(windows)]
    #[test]
    fn native_copy_preserves_all_three_raw_filetimes_and_bytes() {
        use std::os::windows::fs::MetadataExt;
        let root = tests::fixture();
        let src = root.join("source.bin");
        fs::write(&src, b"copy payload").unwrap();
        let file = fs::OpenOptions::new().write(true).open(&src).unwrap();
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        file.set_times(
            fs::FileTimes::new()
                .set_modified(time)
                .set_accessed(time + Duration::from_secs(42)),
        )
        .unwrap();
        drop(file);
        let expected = fs::metadata(&src).unwrap();
        let destination = root.join("dest");
        let (tx, rx) = mpsc::channel();
        run(
            Operation::Copy {
                sources: vec![src.clone()],
                destination: destination.clone(),
                move_files: false,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        let events = rx.into_iter().collect::<Vec<_>>();
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_)
            )),
            "{events:?}"
        );
        let target = destination.join("source.bin");
        let actual = fs::metadata(&target).unwrap();
        assert_eq!(actual.creation_time(), expected.creation_time());
        assert_eq!(actual.last_access_time(), expected.last_access_time());
        assert_eq!(actual.last_write_time(), expected.last_write_time());
        assert_eq!(fs::read(&src).unwrap(), fs::read(&target).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn directory_copy_preserves_timestamps_and_children() {
        let p = tests::fixture();
        fs::create_dir_all(p.join("source/nested")).unwrap();
        fs::write(p.join("source/nested/data"), b"payload").unwrap();
        let before = fs::metadata(p.join("source")).unwrap();
        let (tx, rx) = mpsc::channel();
        run(
            Operation::Copy {
                sources: vec![p.join("source")],
                destination: p.join("out"),
                move_files: false,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        let events: Vec<_> = rx.into_iter().collect();
        assert!(
            !events.iter().any(|e| matches!(e, Event::Error { .. })),
            "{events:?}"
        );
        let after = fs::metadata(p.join("out/source")).unwrap();
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());
        assert_eq!(before.created().unwrap(), after.created().unwrap());
        assert_eq!(
            fs::read(p.join("out/source/nested/data")).unwrap(),
            b"payload"
        );
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn cancellation_during_conflict_wait_preserves_both_files() {
        let p = tests::fixture();
        fs::create_dir(p.join("in")).unwrap();
        fs::create_dir(p.join("out")).unwrap();
        fs::write(p.join("in/a"), b"new").unwrap();
        fs::write(p.join("out/a"), b"old").unwrap();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let source = p.join("in/a");
        let destination = p.join("out");
        let worker = std::thread::spawn(move || {
            run(
                Operation::Copy {
                    sources: vec![source],
                    destination,
                    move_files: true,
                },
                tx,
                worker_cancel,
            )
        });
        // The totals (GetFileListToWork) come before the conflict question.
        let first = std::iter::from_fn(|| rx.recv_timeout(Duration::from_secs(2)).ok())
            .find(|e| !matches!(e, Event::Totals { .. }))
            .unwrap();
        assert!(matches!(first, Event::Conflict { .. }));
        cancel.store(true, Ordering::Relaxed);
        let mut finished = false;
        while let Ok(event) = rx.recv_timeout(Duration::from_secs(2)) {
            if matches!(
                event,
                Event::Finished {
                    cancelled: true,
                    ..
                }
            ) {
                finished = true;
                break;
            }
        }
        worker.join().unwrap();
        assert!(finished);
        assert_eq!(fs::read(p.join("out/a")).unwrap(), b"old");
        assert_eq!(fs::read(p.join("in/a")).unwrap(), b"new");
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn copy_preserves_hidden_and_modified_metadata() {
        let p = tests::fixture();
        fs::create_dir(p.join("in")).unwrap();
        fs::create_dir(p.join("out")).unwrap();
        let source = p.join("in/a");
        fs::write(&source, b"new").unwrap();
        let file = File::options().write(true).open(&source).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000))
            .unwrap();
        drop(file);
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn SetFileAttributesW(p: *const u16, attr: u32) -> i32;
            }
            let wide: Vec<_> = source.as_os_str().encode_wide().chain(Some(0)).collect();
            assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), 2 | 32) }, 0);
        }
        tests::copy(&p, false, false, ConflictChoice::Overwrite);
        let a = fs::metadata(source).unwrap();
        let b = fs::metadata(p.join("out/a")).unwrap();
        assert_eq!(a.modified().unwrap(), b.modified().unwrap());
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            assert_eq!(a.file_attributes() & 2, b.file_attributes() & 2);
        }
        fs::remove_dir_all(p).unwrap();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Disposition {
    Deleted,
    Skipped,
    Failed,
}

/// C# IsUnderSkippedPath: case-insensitive comparison after normalizing with Path.GetFullPath.
pub fn same_or_inside(path: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    if let Some((path, root)) =
        crate::wsl_path::parse(path).and_then(|p| crate::wsl_path::parse(root).map(|r| (p, r)))
    {
        let (path, root) = (path.key(), root.key());
        return path == root || path.starts_with(&(root + "\\"));
    }
    let normal = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let (path, root) = (normal(path), normal(root));
    let (path_literal, root_literal) = (literal_guard_key(&path), literal_guard_key(&root));
    if guard_key_contains(&path_literal, &root_literal) {
        return true;
    }
    let path_alias = live_mapped_guard_key(&path);
    let root_alias = live_mapped_guard_key(&root);
    let (path_key, root_key) = if path_alias.is_some() || root_alias.is_some() {
        (
            path_alias.unwrap_or_else(|| normalize_wsl_guard_alias(literal_guard_key(&path))),
            root_alias.unwrap_or_else(|| normalize_wsl_guard_alias(literal_guard_key(&root))),
        )
    } else {
        return false;
    };
    guard_key_contains(&path_key, &root_key)
}

/// Original FUN_00412b00: after copy or move, clears the destination's read-only flag (0x1) only when "clear read-only when copying from CD/DVD" (remreadonly, +0xd4) is on and the source root
/// (PathStripToRootW) is a CD-ROM drive (GetDriveTypeW == 5).
#[cfg(windows)]
pub fn on_optical_drive(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    let Ok(full) = std::path::absolute(path) else {
        return false;
    };
    let Some(root) = full.components().next().map(|c| {
        let mut r = PathBuf::from(c.as_os_str());
        r.push("\\");
        r
    }) else {
        return false;
    };
    let wide: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: NUL-terminated root path for the duration of the call.
    unsafe { GetDriveTypeW(wide.as_ptr()) == 5 }
}
#[cfg(not(windows))]
pub fn on_optical_drive(_path: &Path) -> bool {
    false
}

/// RemoveDirectoryW / DeleteFileW: deletes a link (reparse point) itself without following it (C# Directory.Delete / File.Delete).
fn remove_link(path: &Path, is_dir: bool) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{DeleteFileW, RemoveDirectoryW};
    let wide: Vec<u16> = std::path::absolute(path)
        .map_err(|e| e.to_string())?
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    // SAFETY: NUL-terminated path for the duration of the call.
    let ok = unsafe {
        if is_dir {
            RemoveDirectoryW(wide.as_ptr())
        } else {
            DeleteFileW(wide.as_ptr())
        }
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().to_string())
    }
}

/// Local permanent-delete enumeration needs only a name and inventory
/// ticket. WSL may reuse metadata supplied by its directory enumeration,
/// so allocate that separate column only when it is actually used.
struct DeleteChildren {
    entries: Vec<(std::ffi::OsString, InventoryEntry)>,
    metadata: Option<Vec<Option<fs::Metadata>>>,
}
impl DeleteChildren {
    fn new(wsl: bool) -> Self {
        Self {
            entries: Vec::new(),
            metadata: wsl.then(Vec::new),
        }
    }
    fn push(
        &mut self,
        name: std::ffi::OsString,
        listed: Option<fs::Metadata>,
        entry: InventoryEntry,
    ) {
        if let Some(metadata) = self.metadata.as_mut() {
            metadata.push(listed);
        } else {
            debug_assert!(listed.is_none());
        }
        self.entries.push((name, entry));
    }
    fn into_children(
        self,
    ) -> impl Iterator<Item = (std::ffi::OsString, Option<fs::Metadata>, InventoryEntry)> {
        let mut metadata = self.metadata.map(Vec::into_iter);
        self.entries.into_iter().map(move |(name, entry)| {
            let listed = metadata.as_mut().and_then(Iterator::next).flatten();
            (name, listed, entry)
        })
    }
}
#[cfg(test)]
#[test]
fn compact_delete_listing_preserves_order_and_optional_metadata() {
    use std::ffi::OsString;
    let root = std::env::current_dir().unwrap();
    let directory = fs::symlink_metadata(&root).unwrap();
    let mut local = DeleteChildren::new(false);
    let mut wsl = DeleteChildren::new(true);
    for i in 0..10000 {
        let name = OsString::from(format!("item-{i:05}"));
        let entry = if i % 3 == 0 {
            InventoryEntry::Unknown
        } else {
            InventoryEntry::File(i as u64)
        };
        local.push(name.clone(), None, entry);
        wsl.push(
            name,
            if i % 2 == 0 {
                Some(directory.clone())
            } else {
                None
            },
            entry,
        );
    }
    assert!(local.metadata.is_none());
    let capacity = local.entries.capacity();
    let prior = capacity * std::mem::size_of::<(OsString, Option<fs::Metadata>, InventoryEntry)>();
    let compact = capacity * std::mem::size_of::<(OsString, InventoryEntry)>();
    assert!(compact < prior);
    println!(
        "DELETE_LISTING_MEMORY capacity={capacity} prior_bytes={prior} compact_bytes={compact}"
    );
    assert_eq!(wsl.metadata.as_ref().unwrap().len(), 10000);
    for (i, ((a, am, ae), (b, bm, be))) in
        local.into_children().zip(wsl.into_children()).enumerate()
    {
        assert_eq!(a, b);
        assert!(am.is_none());
        assert_eq!(bm.is_some(), i % 2 == 0);
        assert!(
            matches!((ae, be), (InventoryEntry::Unknown, InventoryEntry::Unknown))
                || matches!((ae,be),(InventoryEntry::File(a),InventoryEntry::File(b)) if a==b)
        );
    }
}

fn clear_read_only(path: &Path, metadata: &fs::Metadata) {
    let mut permissions = metadata.permissions();
    if permissions.readonly() {
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        let _ = fs::set_permissions(path, permissions);
    }
}

/// C# FindProtectedDeleteItems: finds items with read-only, system or hidden attributes depth first (selection order).
/// Links are not followed. Results are (path, those attribute bits).
pub fn find_protected_delete_items(paths: &[PathBuf]) -> Vec<(PathBuf, u32)> {
    find_protected_delete_items_cancellable(paths, &AtomicBool::new(false)).unwrap_or_default()
}

/// Lexical WSL UNC recognition: never query a remote server on the UI thread.
pub fn is_wsl_unc(path: &Path) -> bool {
    #[cfg(windows)]
    {
        crate::wsl_path::is_wsl(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

pub fn same_wsl_unc_location(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        crate::wsl_path::same_unc_location(a, b)
    }
    #[cfg(not(windows))]
    {
        let _ = (a, b);
        false
    }
}

/// Native WSL deletion uses exact Linux names; keep case-distinct skipped
/// siblings separate. The compatibility delete still checks conservatively.
pub fn delete_path_contains(path: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    if let Some((path, root)) =
        crate::wsl_path::parse(path).and_then(|p| crate::wsl_path::parse(root).map(|r| (p, r)))
    {
        return path.distro.eq_ignore_ascii_case(&root.distro)
            && path.components.starts_with(&root.components);
    }
    same_or_inside(path, root)
}

/// A conservative path key for overlapping transfers and WSL aliases.
pub fn operation_path_key(path: &Path) -> String {
    transfer_guard_key(path)
}

/// Enumerate no-follow attributes without reopening every ordinary child.
/// Recheck directories before descending so a replaced link is not traversed.
pub fn find_protected_delete_items_cancellable(
    paths: &[PathBuf],
    cancel: &AtomicBool,
) -> Option<Vec<(PathBuf, u32)>> {
    inspect_protected_delete_items(paths, cancel).map(|(items, _)| items)
}
/// The same no-follow traversal can supply an advisory progress count for
/// one completely enumerated root. Never use this count to authorize deletion.
pub fn inspect_protected_delete_items(
    paths: &[PathBuf],
    cancel: &AtomicBool,
) -> Option<(Vec<(PathBuf, u32)>, Option<u64>)> {
    inspect_protected_delete_items_using(paths, cancel, true)
}
#[cfg(all(windows, test))]
thread_local! {
    static PROTECTED_SCAN_SHARDS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
}
fn inspect_protected_delete_items_using(
    paths: &[PathBuf],
    cancel: &AtomicBool,
    parallel: bool,
) -> Option<(Vec<(PathBuf, u32)>, Option<u64>)> {
    #[cfg(windows)]
    use std::os::windows::fs::MetadataExt;
    const PROTECTED: u32 = 0x1 | 0x2 | 0x4;
    #[cfg(all(windows, test))]
    PROTECTED_SCAN_SHARDS.with(|n| n.set(0));
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    // A normal multi-selection contains distinct siblings. Their traversals
    // are disjoint, so the same scan can also supply the progress denominator.
    // Arbitrary overlapping selections still use an unknown total.
    let disjoint = paths.len() == 1
        || paths
            .first()
            .and_then(|p| p.parent())
            .is_some_and(|parent| {
                let parent = operation_path_key(parent);
                let mut roots = std::collections::HashSet::with_capacity(paths.len());
                paths.iter().all(|p| {
                    !cancel.load(Ordering::Relaxed)
                        && p.parent().is_some_and(|p| operation_path_key(p) == parent)
                        && roots.insert(operation_path_key(p))
                })
            });
    fn walk(
        path: &Path,
        listed: Option<fs::Metadata>,
        result: &mut Vec<(PathBuf, u32)>,
        visited: &mut std::collections::HashSet<String>,
        depth: usize,
        cancel: &AtomicBool,
        wsl: bool,
        count: &mut Option<u64>,
    ) {
        if depth > 256 || cancel.load(Ordering::Relaxed) {
            *count = None;
            return;
        }
        let Ok(full) = std::path::absolute(path) else {
            *count = None;
            return;
        };
        // Windows DirEntry metadata comes from directory enumeration. Ordinary
        // leaves do not require an additional SMB/9P attribute round trip.
        let m = match listed.filter(|m| !m.is_dir()) {
            Some(m) => m,
            None => match fs::symlink_metadata(&full) {
                Ok(m) => m,
                Err(_) => {
                    *count = None;
                    return;
                }
            },
        };
        #[cfg(windows)]
        let attributes = m.file_attributes();
        #[cfg(not(windows))]
        let attributes = 0u32;
        let important = attributes & PROTECTED;
        if (m.is_dir() || important != 0)
            && !visited.insert(if wsl {
                full.to_string_lossy().into_owned()
            } else {
                full.to_string_lossy().to_lowercase()
            })
        {
            *count = None;
            return;
        }
        *count = count.and_then(|n| n.checked_add(1));
        if important != 0 {
            result.push((full.clone(), important));
        }
        if !m.is_dir() || is_reparse(&m) {
            return;
        }
        match fs::read_dir(&full) {
            Ok(children) => {
                for child in children {
                    if cancel.load(Ordering::Relaxed) {
                        *count = None;
                        return;
                    }
                    let Ok(child) = child else {
                        *count = None;
                        continue;
                    };
                    // On non-WSL retain the existing fresh-attribute behavior.
                    let listed = if wsl { child.metadata().ok() } else { None };
                    walk(
                        &child.path(),
                        listed,
                        result,
                        visited,
                        depth + 1,
                        cancel,
                        wsl,
                        count,
                    );
                }
            }
            Err(_) => *count = None,
        }
    }
    struct Scan {
        items: Vec<(PathBuf, u32)>,
        visited: std::collections::HashSet<String>,
        count: Option<u64>,
    }
    fn scan(paths: &[PathBuf], cancel: &AtomicBool, disjoint: bool) -> Option<Scan> {
        let mut result = Scan {
            items: Vec::new(),
            visited: Default::default(),
            count: disjoint.then_some(0),
        };
        for path in paths {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            walk(
                path,
                None,
                &mut result.items,
                &mut result.visited,
                0,
                cancel,
                is_wsl_unc(path),
                &mut result.count,
            );
        }
        (!cancel.load(Ordering::Relaxed)).then_some(result)
    }
    // Workers only inspect independent selected siblings on confirmed
    // fast local media. Each root keeps the original fresh metadata and
    // depth-first walk, including reparse and protection checks. Preserve
    // selection order by merging contiguous shards in their original order.
    // An ambiguous alias, duplicate visited key or worker failure falls
    // back to the original single walk. Nothing here mutates the files.
    #[cfg(windows)]
    {
        static ACTIVE: AtomicBool = AtomicBool::new(false);
        struct Lease;
        impl Drop for Lease {
            fn drop(&mut self) {
                ACTIVE.store(false, Ordering::Release);
            }
        }
        let parent = paths.first().and_then(|p| p.parent());
        if parallel
            && disjoint
            && paths.len() >= 64
            && !cancel.load(Ordering::Relaxed)
            && let Some(parent) = parent.filter(|p| p.is_absolute())
            && paths
                .iter()
                .all(|p| p.is_absolute() && p.parent() == Some(parent))
            && crate::native::direct_disk_hint(parent)
            && crate::native::folder_size_media(parent) == crate::native::FolderSizeMedia::Fast
            && ACTIVE
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            let _lease = Lease;
            let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
            if workers >= 2 {
                let result = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers);
                    let mut complete = true;
                    for group in paths.chunks(paths.len().div_ceil(workers)) {
                        match std::thread::Builder::new()
                            .spawn_scoped(scope, move || scan(group, cancel, true))
                        {
                            Ok(handle) => handles.push(handle),
                            Err(_) => complete = false,
                        }
                    }
                    let mut combined: Option<Scan> = None;
                    for handle in handles {
                        let Ok(Some(mut part)) = handle.join() else {
                            complete = false;
                            continue;
                        };
                        if let Some(result) = combined.as_mut() {
                            for key in part.visited.drain() {
                                if !result.visited.insert(key) {
                                    complete = false;
                                }
                            }
                            result.items.append(&mut part.items);
                            result.count = result
                                .count
                                .zip(part.count)
                                .and_then(|(a, b)| a.checked_add(b));
                        } else {
                            combined = Some(part);
                        }
                    }
                    if complete { combined } else { None }
                });
                if let Some(result) = result
                    && !cancel.load(Ordering::Relaxed)
                {
                    #[cfg(test)]
                    PROTECTED_SCAN_SHARDS
                        .with(|n| n.set(paths.len().div_ceil(paths.len().div_ceil(workers))));
                    return Some((result.items, result.count));
                }
            }
        }
    }
    #[cfg(not(windows))]
    let _ = parallel;
    scan(paths, cancel, disjoint).map(|result| (result.items, result.count))
}

/// Metadata::is_dir() of a link is false, so whether a link is a directory is decided by FILE_ATTRIBUTE_DIRECTORY.
fn attribute_directory(m: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        m.file_attributes() & 0x10 != 0
    }
    #[cfg(not(windows))]
    {
        m.is_dir()
    }
}

#[cfg(test)]
mod optimized_delete_tests {
    use super::*;

    #[cfg(windows)]
    struct ProtectedScanFixture {
        root: PathBuf,
        attrs: Vec<PathBuf>,
        link: Option<PathBuf>,
        paths: Vec<PathBuf>,
        expected_count: u64,
    }
    #[cfg(windows)]
    impl Drop for ProtectedScanFixture {
        fn drop(&mut self) {
            if let Some(link) = self.link.take() {
                let _ = fs::remove_dir(link);
            }
            for p in &self.attrs {
                let _ = crate::native::set_attributes(p, false, false);
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }
    #[cfg(windows)]
    fn protected_scan_fixture(leaves: usize, with_link: bool) -> ProtectedScanFixture {
        let root = super::tests::fixture();
        let mut fixture = ProtectedScanFixture {
            root: root.clone(),
            attrs: Vec::new(),
            link: None,
            paths: Vec::new(),
            expected_count: 0,
        };
        let selected = root.join("selection");
        fs::create_dir(&selected).unwrap();
        for i in 0..leaves {
            let p = selected.join(format!("file-{i:05}.bin"));
            fs::write(&p, (i as u64).to_le_bytes()).unwrap();
            if i % 7 == 0 || i % 13 == 0 {
                fixture.attrs.push(p.clone());
                crate::native::set_attributes(&p, i % 7 == 0, i % 13 == 0).unwrap();
            }
            fixture.paths.push(p);
            fixture.expected_count += 1;
            if i % 128 == 0 {
                let dir = selected.join(format!("folder-{i:05}"));
                fs::create_dir_all(dir.join("nested")).unwrap();
                fixture.attrs.push(dir.clone());
                crate::native::set_attributes(&dir, false, true).unwrap();
                let child = dir.join("nested/protected.bin");
                fs::write(&child, b"keep child").unwrap();
                fixture.attrs.push(child.clone());
                crate::native::set_attributes(&child, true, true).unwrap();
                fixture.paths.push(dir);
                fixture.expected_count += 3;
            }
        }
        if with_link {
            let outside = root.join("outside");
            fs::create_dir(&outside).unwrap();
            let protected = outside.join("not-selected.txt");
            fs::write(&protected, b"outside").unwrap();
            fixture.attrs.push(protected.clone());
            crate::native::set_attributes(&protected, true, true).unwrap();
            let link = selected.join("junction");
            let output = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(&link)
                .arg(&outside)
                .output()
                .unwrap();
            assert!(output.status.success(), "junction fixture failed");
            fixture.link = Some(link.clone());
            fixture.paths.push(link);
            fixture.expected_count += 1;
        }
        fixture.paths.reverse();
        fixture
    }

    #[cfg(windows)]
    #[test]
    fn protected_parallel_scan_preserves_order_counts_aliases_and_links() {
        let fixture = protected_scan_fixture(160, true);
        let cancel = AtomicBool::new(false);
        let serial = inspect_protected_delete_items_using(&fixture.paths, &cancel, false).unwrap();
        let parallel = inspect_protected_delete_items(&fixture.paths, &cancel).unwrap();
        assert_eq!(parallel, serial);
        assert_eq!(parallel.1, Some(fixture.expected_count));
        assert!(
            !parallel
                .0
                .iter()
                .any(|(p, _)| p.file_name().is_some_and(|n| n == "not-selected.txt"))
        );
        assert!(
            parallel
                .0
                .iter()
                .any(|(p, _)| p.file_name().is_some_and(|n| n == "protected.bin"))
        );
        let shards = PROTECTED_SCAN_SHARDS.with(|n| n.get());
        println!(
            "PROTECTED_SCAN_CONTRACT shards={shards} roots={} count={}",
            fixture.paths.len(),
            fixture.expected_count
        );
        let mut paths = fixture.paths.clone();
        paths.push(fixture.paths.last().unwrap().clone());
        assert_eq!(
            inspect_protected_delete_items(&paths, &cancel),
            inspect_protected_delete_items_using(&paths, &cancel, false)
        );
        assert_eq!(
            inspect_protected_delete_items(&paths, &cancel).unwrap().1,
            None
        );
        let mut overlapping = fixture.paths.clone();
        overlapping.push(
            fixture
                .root
                .join("selection/folder-00000/nested/protected.bin"),
        );
        assert_eq!(
            inspect_protected_delete_items(&overlapping, &cancel),
            inspect_protected_delete_items_using(&overlapping, &cancel, false)
        );
        assert_eq!(
            inspect_protected_delete_items(&overlapping, &cancel)
                .unwrap()
                .1,
            None
        );
        let mut missing = fixture.paths.clone();
        missing.push(fixture.root.join("selection/missing.txt"));
        assert_eq!(
            inspect_protected_delete_items(&missing, &cancel),
            inspect_protected_delete_items_using(&missing, &cancel, false)
        );
        assert_eq!(
            inspect_protected_delete_items(&missing, &cancel).unwrap().1,
            None
        );
        cancel.store(true, Ordering::Relaxed);
        assert!(inspect_protected_delete_items(&fixture.paths, &cancel).is_none());
        assert_eq!(
            fs::read(fixture.root.join("outside/not-selected.txt")).unwrap(),
            b"outside"
        );
        for i in 0..160 {
            assert_eq!(
                fs::read(
                    fixture
                        .root
                        .join("selection")
                        .join(format!("file-{i:05}.bin"))
                )
                .unwrap(),
                (i as u64).to_le_bytes()
            );
        }
        for p in &fixture.attrs {
            assert_ne!(crate::native::attributes(p).unwrap() & 7, 0);
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "owned real protected-selection preflight A/B on confirmed fast storage"]
    fn protected_parallel_scan_actual_ab_benchmark() {
        for size in [800, 3200] {
            let fixture = protected_scan_fixture(size, false);
            let cancel = AtomicBool::new(false);
            let parent = fixture.paths[0].parent().unwrap();
            assert!(crate::native::direct_disk_hint(parent));
            assert_eq!(
                crate::native::folder_size_media(parent),
                crate::native::FolderSizeMedia::Fast
            );
            let mut times = [Vec::new(), Vec::new()];
            for round in 0..7 {
                let mut outputs = [None, None];
                for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let start = Instant::now();
                    outputs[mode] =
                        inspect_protected_delete_items_using(&fixture.paths, &cancel, mode == 1);
                    let ms = start.elapsed().as_secs_f64() * 1000.;
                    let shards = PROTECTED_SCAN_SHARDS.with(|n| n.get());
                    if mode == 1 {
                        assert!(shards >= 2)
                    } else {
                        assert_eq!(shards, 0)
                    };
                    println!(
                        "PROTECTED_SCAN_AB roots={} round={round} mode={mode} shards={shards} ms={ms:.3}",
                        fixture.paths.len()
                    );
                    times[mode].push(ms);
                }
                assert_eq!(outputs[0], outputs[1]);
                assert_eq!(outputs[1].as_ref().unwrap().1, Some(fixture.expected_count));
            }
            for group in &mut times {
                group.sort_by(f64::total_cmp);
            }
            println!(
                "PROTECTED_SCAN_MEDIAN roots={} files={} old_ms={:.3} new_ms={:.3}",
                fixture.paths.len(),
                fixture.expected_count,
                times[0][3],
                times[1][3]
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn batch1620_wsl_unc_classification_and_cancel() {
        for p in [
            r"\\wsl$\Ubuntu\tmp\file",
            r"\\WSL.LOCALHOST\Ubuntu\tmp",
            r"\\?\UNC\wsl.localhost\Ubuntu\tmp",
        ] {
            assert!(is_wsl_unc(Path::new(p)), "{p}");
        }
        for p in [
            r"C:\wsl.localhost\tmp",
            r"\\wsl.localhost.other\Ubuntu\tmp",
            r"\\server\wsl$\tmp",
        ] {
            assert!(!is_wsl_unc(Path::new(p)), "{p}");
        }
        assert!(
            find_protected_delete_items_cancellable(
                &[PathBuf::from(r"\\wsl.localhost\Ubuntu\tmp")],
                &AtomicBool::new(true)
            )
            .is_none()
        );
    }
    #[cfg(windows)]
    #[test]
    #[ignore = "requires explicitly prepared, NDR-owned Ubuntu WSL fixture"]
    fn batch1621_real_wsl_delete_fixture() {
        use std::os::windows::fs::MetadataExt;
        let root =
            PathBuf::from(std::env::var_os("NDR_WSL_DELETE_FIXTURE").expect("test fixture path"));
        assert!(is_wsl_unc(&root));
        assert_eq!(
            root.parent(),
            Some(Path::new(r"\\wsl.localhost\Ubuntu\tmp"))
        );
        assert!(
            root.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("ndr-delete-qa-")
        );
        assert_eq!(
            fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
            "ndr-owned-qa"
        );
        fn legacy_scan(p: &Path, out: &mut Vec<(PathBuf, u32)>) {
            let m = fs::symlink_metadata(p).unwrap();
            let flags = m.file_attributes() & 7;
            if flags != 0 {
                out.push((p.to_path_buf(), flags));
            }
            if m.is_dir() && !is_reparse(&m) {
                for e in fs::read_dir(p).unwrap() {
                    legacy_scan(&e.unwrap().path(), out);
                }
            }
        }
        for name in ["a", "c"] {
            let path = root.join(name);
            let start = Instant::now();
            let mut old = vec![];
            legacy_scan(&path, &mut old);
            let old_ms = start.elapsed().as_secs_f64() * 1000.0;
            let start = Instant::now();
            let mut new = find_protected_delete_items(&[path]);
            let new_ms = start.elapsed().as_secs_f64() * 1000.0;
            old.sort();
            new.sort();
            assert_eq!(old, new);
            println!(
                "PROTECTION {name} old_ms={old_ms:.3} new_ms={new_ms:.3} items={}",
                new.len()
            );
        }
        for (name, wsl) in [("a", false), ("b", true)] {
            let path = root.join(name);
            let mut expected = vec![];
            legacy_scan(&path, &mut expected);
            assert_eq!(fs::read_dir(path.join("nested")).unwrap().count(), 12);
            for i in 0..12 {
                let children = path.join("nested").join(i.to_string());
                assert_eq!(fs::read_dir(&children).unwrap().count(), 40);
                for j in 0..40 {
                    let p = children.join(format!("file-{j:03}.txt"));
                    let m = fs::symlink_metadata(&p).unwrap();
                    assert!(m.is_file() && !is_reparse(&m));
                    assert_eq!(fs::read(&p).unwrap(), b"qa");
                }
            }
            let (events, _rx) = mpsc::channel();
            let mut j = Job {
                events,
                cancel: Arc::new(AtomicBool::new(false)),
                files: 0,
                bytes: 0,
                descriptions: Default::default(),
                transfers: vec![],
                deleted_descriptions: None,
                options: OperationOptions::default(),
                language: None,
                last_copy_progress: None,
                last_progress: None,
                copy_buffer: vec![],
                verify_buffer: vec![],
                skipped_count: 0,
                wsl_single_root_totals: false,
                inventory: None,
                published_inventory: None,
            };
            let start = Instant::now();
            let result = j.delete_filtered_listed(
                &path,
                &DeleteSkipRoots::new(&[]),
                0,
                false,
                None,
                wsl,
                InventoryEntry::Unknown,
            );
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            println!(
                "DELETE {name} optimized={wsl} ms={ms:.3} files={} bytes={} result={result:?}",
                j.files, j.bytes
            );
            assert_eq!(result.unwrap(), Disposition::Deleted);
            assert_eq!((j.files, j.bytes), (494, 960));
            assert!(!path.exists());
        }
        let d = root.join("d");
        assert_eq!(fs::read_dir(d.join("nested")).unwrap().count(), 12);
        for i in 0..12 {
            let children = d.join("nested").join(i.to_string());
            assert_eq!(fs::read_dir(&children).unwrap().count(), 40);
            for j in 0..40 {
                let p = children.join(format!("file-{j:03}.txt"));
                let m = fs::symlink_metadata(&p).unwrap();
                assert!(m.is_file() && !is_reparse(&m));
                assert_eq!(fs::read(&p).unwrap(), b"qa");
            }
        }
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        run(
            Operation::Delete {
                sources: vec![d.clone()],
                recycle: false,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        let events: Vec<_> = rx.try_iter().collect();
        println!(
            "NATIVE_DELETE ms={:.3} events={events:?}",
            started.elapsed().as_secs_f64() * 1000.0
        );
        assert!(matches!(
            events.last(),
            Some(Event::Finished {
                cancelled: false,
                files: 494,
                bytes: 960
            })
        ));
        assert!(!d.exists());
        assert!(!events.iter().any(|e| matches!(
            e,
            Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
        )));
        let c = root.join("c");
        let keep = c.join("keep.txt");
        let (tx, rx) = mpsc::channel();
        run(
            Operation::DeleteSkipping {
                sources: vec![c.clone()],
                skipped: vec![keep.clone()],
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        let events: Vec<_> = rx.try_iter().collect();
        println!("SKIP_EVENTS {events:?}");
        assert_eq!(fs::read_to_string(&keep).unwrap(), "keep");
        assert_eq!(
            fs::read_to_string(root.join("protected-target/sentinel.txt")).unwrap(),
            "keep"
        );
        assert!(!c.join("ordinary.txt").exists());
        assert!(!c.join("link").exists());
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
            )),
            "{events:?}"
        );
        assert!(
            fs::read_dir(&c)
                .unwrap()
                .all(|e| e.unwrap().file_name() == "keep.txt")
        );
        let cancelled = root.join("cancelled");
        let (tx, rx) = mpsc::channel();
        run(
            Operation::Delete {
                sources: vec![cancelled.clone()],
                recycle: false,
            },
            tx,
            Arc::new(AtomicBool::new(true)),
        );
        assert!(matches!(
            rx.try_iter().last(),
            Some(Event::Finished {
                cancelled: true,
                files: 0,
                ..
            })
        ));
        assert_eq!(
            fs::read_to_string(cancelled.join("keep.txt")).unwrap(),
            "keep"
        );
    }
    #[cfg(windows)]
    #[test]
    fn batch1625_wsl_operation_keys_and_case_distinct_delete_skips() {
        let a = Path::new(r"\\wsl$\Ubuntu\tmp\Case");
        let b = Path::new(r"\\wsl.localhost\ubuntu\tmp\Case\file");
        assert!(same_or_inside(b, a));
        assert!(delete_path_contains(b, a));
        assert!(!delete_path_contains(
            Path::new(r"\\wsl.localhost\Ubuntu\tmp\case\file"),
            a
        ));
        assert!(inside_absolute(a, b));
        assert!(same_transfer_path(
            a,
            Path::new(r"\\?\UNC\wsl.localhost\Ubuntu\tmp\Case")
        ));
        assert!(!inside_absolute(
            a,
            Path::new(r"\\wsl.localhost\Ubuntu\tmp\Case2")
        ));
        let share = Path::new(r"\\wsl.localhost\Ubuntu\");
        assert!(inside_absolute(
            share,
            Path::new(r"\\wsl.localhost\Ubuntu\tmp")
        ));
        assert!(inside_absolute(share, Path::new(r"\\wsl$\Ubuntu\tmp")));
        assert!(!inside_absolute(
            share,
            Path::new(r"\\wsl.localhost\Other\tmp")
        ));
        assert!(crate::native::folder_paths_related(a, b));
        assert!(!crate::native::folder_paths_related(
            a,
            Path::new(r"\\wsl.localhost\Ubuntu\tmp\Case2")
        ));
    }
    #[cfg(windows)]
    #[test]
    #[ignore = "requires explicitly prepared NDR-owned Ubuntu WSL I/O fixture"]
    fn batch1626_real_wsl_file_processing() {
        let root =
            PathBuf::from(std::env::var_os("NDR_WSL_IO_FIXTURE").expect("test fixture path"));
        assert_eq!(
            root.parent(),
            Some(Path::new(r"\\wsl.localhost\Ubuntu\tmp"))
        );
        assert!(
            root.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("ndr-wsl-io-qa-")
        );
        assert_eq!(
            fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
            "ndr-wsl-io-owned-qa"
        );
        fn sample_tree(root: &Path) -> Vec<Vec<u8>> {
            let mut out = Vec::new();
            for i in 0..20 {
                let d = root.join("nested").join(i.to_string());
                assert_eq!(fs::read_dir(&d).unwrap().count(), 12);
                for j in 0..12 {
                    let p = d.join(format!("file-{j:03}.txt"));
                    let m = fs::symlink_metadata(&p).unwrap();
                    assert!(m.is_file() && !is_reparse(&m));
                    let bytes = fs::read(&p).unwrap();
                    assert_eq!(bytes, format!("{i}:{j}:").repeat(20).as_bytes());
                    out.push(bytes);
                }
            }
            out
        }
        let source = root.join("legacy");
        let expected = sample_tree(&source);
        let total = expected.iter().map(|v| v.len() as u64).sum::<u64>();
        let old = root.join("dest-old/legacy");
        let new = root.join("dest-new/native");
        assert!(!old.exists() && !new.exists());
        let (events, _rx) = mpsc::channel();
        let mut j = Job {
            events,
            cancel: Arc::new(AtomicBool::new(false)),
            files: 0,
            bytes: 0,
            descriptions: Default::default(),
            transfers: vec![],
            deleted_descriptions: None,
            options: OperationOptions::default(),
            language: None,
            last_copy_progress: None,
            last_progress: None,
            copy_buffer: vec![],
            verify_buffer: vec![],
            skipped_count: 0,
            wsl_single_root_totals: false,
            inventory: None,
            published_inventory: None,
        };
        let start = Instant::now();
        assert!(
            j.copy_depth_impl(&source, &old, false, 0, false, false, &mut None)
                .unwrap()
        );
        let old_ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!((j.files, j.bytes), (240, total));
        let (tx, rx) = mpsc::channel();
        let start = Instant::now();
        run(
            Operation::Copy {
                sources: vec![root.join("native")],
                destination: root.join("dest-new"),
                move_files: false,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        let new_ms = start.elapsed().as_secs_f64() * 1000.0;
        let events = rx.try_iter().collect::<Vec<_>>();
        assert!(
            matches!(events.last(),Some(Event::Finished{cancelled:false,files:240,bytes}) if *bytes==total),
            "{events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
            )),
            "{events:?}"
        );
        assert_eq!(sample_tree(&old), expected);
        assert_eq!(sample_tree(&new), expected);
        assert_eq!(sample_tree(&root.join("native")), expected);
        assert_eq!(sample_tree(&source), expected);
        println!("WSL_COPY old_ms={old_ms:.3} new_ms={new_ms:.3} files=240 bytes={total}");
        let cancel = AtomicBool::new(false);
        let path = root.join("size-tree");
        let start = Instant::now();
        let old = crate::tools::folder_size_summary_known_directory(&path, &cancel, false).unwrap();
        let old_ms = start.elapsed().as_secs_f64() * 1000.0;
        let start = Instant::now();
        let n = crate::wsl_delete::try_size(&path, &cancel)
            .expect("native size supported")
            .unwrap();
        let new_ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(
            (n.files, n.bytes, n.folders),
            (old.files, old.total_bytes, old.folders)
        );
        assert_eq!((n.files, n.bytes, n.folders), (240, total, 22));
        println!(
            "WSL_SIZE old_ms={old_ms:.3} new_ms={new_ms:.3} files={} folders={}",
            n.files, n.folders
        );
        let summary = crate::tools::folder_size_summary(&[path], &cancel).unwrap();
        assert_eq!(
            (summary.files, summary.total_bytes, summary.folders),
            (240, total, 22)
        );
        let source = root.join("move-me");
        let target = root.join("moved");
        assert!(!target.exists());
        let alias = PathBuf::from(source.to_string_lossy().replacen(
            r"\\wsl.localhost\",
            r"\\wsl$\",
            1,
        ));
        let start = Instant::now();
        let outcome =
            crate::wsl_delete::try_transfer(&alias, &target, true, true, &cancel, |_| Ok(()))
                .expect("native move supported")
                .unwrap();
        assert_eq!(outcome.state, "moved");
        assert!(!source.exists());
        assert_eq!(
            fs::read_to_string(target.join("Keep Case.txt")).unwrap(),
            "move sentinel"
        );
        println!("WSL_MOVE ms={:.3}", start.elapsed().as_secs_f64() * 1000.0);
        let source = root.join("native");
        let target = root.join("dest-other");
        assert!(matches!(
            crate::wsl_delete::try_transfer(&source, &target, false, true, &cancel, |_| Ok(())),
            Some(Err(_))
        ));
        assert_eq!(
            fs::read_to_string(target.join("collision")).unwrap(),
            "unchanged"
        );
        assert!(
            crate::wsl_delete::try_transfer(
                &root.join("description-source"),
                &root.join("desc-copy"),
                false,
                true,
                &cancel,
                |_| Ok(())
            )
            .is_none()
        );
        assert!(!root.join("desc-copy").exists());
        assert!(matches!(
            crate::wsl_delete::try_transfer(
                &root.join("link-source"),
                &root.join("link-copy"),
                false,
                true,
                &cancel,
                |_| Ok(())
            ),
            Some(Err(_))
        ));
        assert!(!root.join("link-copy").exists());
        let source = root.join("cancel-source");
        let target = root.join("cancel-copy");
        let stop = AtomicBool::new(false);
        let mut saw_progress = false;
        let result =
            crate::wsl_delete::try_transfer(&source, &target, false, true, &stop, |notice| {
                if let crate::wsl_delete::Notice::Progress { .. } = notice {
                    saw_progress = true;
                    stop.store(true, Ordering::Relaxed);
                }
                Ok(())
            });
        assert!(saw_progress);
        assert!(stop.load(Ordering::Relaxed));
        assert_eq!(fs::read_dir(&source).unwrap().count(), 1800);
        match result {
            Some(Err(_)) => assert!(!target.exists()),
            Some(Ok(out)) => {
                assert_eq!(out.files, 1800);
                assert_eq!(fs::read_dir(&target).unwrap().count(), 1800);
            }
            None => panic!("native cancellation path unsupported"),
        }
        assert!(!fs::read_dir(&root).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".ndr-wsl-copy-")
        }));
        println!(
            "WSL_CANCEL committed={} source_intact=true stage_clean=true",
            target.exists()
        );
    }
    #[cfg(windows)]
    #[test]
    #[ignore = "requires explicitly prepared NDR-owned WSL fixture"]
    fn batch5881_wsl_delete_completion_matches_actual_result() {
        let root = PathBuf::from(std::env::var_os("NDR_WSL_IO_FIXTURE").unwrap());
        assert_eq!(
            root.parent(),
            Some(Path::new(r"\\wsl.localhost\Ubuntu\tmp"))
        );
        assert!(
            root.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("ndr-wsl-io-qa-")
        );
        assert_eq!(
            fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
            "ndr-wsl-io-owned-qa"
        );
        for with_desc in [false, true] {
            let dir = root.join(format!("delete-popup-{with_desc}"));
            fs::create_dir(&dir).unwrap();
            let a = dir.join("a.txt");
            let b = dir.join("b.txt");
            let keep = dir.join("keep.txt");
            fs::write(&a, b"a").unwrap();
            fs::write(&b, b"bb").unwrap();
            fs::write(&keep, b"keep").unwrap();
            if with_desc {
                for (name, note) in [
                    ("a.txt", "first"),
                    ("b.txt", "second"),
                    ("keep.txt", "preserve"),
                ] {
                    compat::set_description(&dir, name, note, false).unwrap();
                }
            }
            let before = crate::native::folder_size_identity(&dir);
            let (tx, rx) = mpsc::channel();
            run(
                Operation::Delete {
                    sources: vec![a.clone(), b.clone()],
                    recycle: false,
                },
                tx,
                Arc::new(AtomicBool::new(false)),
            );
            let events = rx.into_iter().collect::<Vec<_>>();
            let after = crate::native::folder_size_identity(&dir);
            println!(
                "DELETE_POPUP with_desc={with_desc} before={before:?} after={after:?} events={events:?}"
            );
            assert!(!a.exists() && !b.exists());
            assert_eq!(fs::read(&keep).unwrap(), b"keep");
            let errors = events
                .iter()
                .filter(|e| {
                    matches!(
                        e,
                        Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_)
                    )
                })
                .count();
            let desc_ok = !with_desc
                || compat::read_descriptions(&dir, false).is_ok_and(|m| {
                    m.len() == 1 && m.get("keep.txt").is_some_and(|s| s == "preserve")
                });
            fs::remove_dir_all(dir).unwrap();
            assert_eq!(errors, 0, "unexpected deletion popup: {events:?}");
            assert!(
                desc_ok,
                "description cleanup did not preserve remaining metadata"
            );
            assert!(matches!(
                events.last(),
                Some(Event::Finished {
                    cancelled: false,
                    files: 2,
                    bytes: 3
                })
            ));
        }
        // An invalid comment-file path must not be classified as a
        // deletion failure once the selected object has been removed.
        let dir = root.join("delete-popup-invalid-comment");
        fs::create_dir(&dir).unwrap();
        let metadata = dir.join("descript.dat");
        fs::create_dir(&metadata).unwrap();
        fs::write(metadata.join("keep"), b"metadata object preserved").unwrap();
        let path = dir.join("owned.txt");
        fs::write(&path, b"owned").unwrap();
        let (tx, rx) = mpsc::channel();
        run(
            Operation::Delete {
                sources: vec![path.clone()],
                recycle: false,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        let events = rx.into_iter().collect::<Vec<_>>();
        println!(
            "DELETE_POPUP invalid_comment source_exists={} events={events:?}",
            path.exists()
        );
        assert!(!path.exists());
        assert_eq!(
            fs::read(metadata.join("keep")).unwrap(),
            b"metadata object preserved"
        );
        fs::remove_dir_all(dir).unwrap();
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_)
            )),
            "{events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::DeleteCommentWarning { .. }))
                .count(),
            1
        );
        assert!(matches!(
            events.last(),
            Some(Event::Finished {
                cancelled: false,
                files: 1,
                bytes: 5
            })
        ));
    }
    #[cfg(windows)]
    #[test]
    #[ignore = "requires explicitly prepared WSL size fixture"]
    fn batch1627_adaptive_wsl_folder_sizes() {
        let root = PathBuf::from(std::env::var_os("NDR_WSL_IO_FIXTURE").unwrap());
        assert_eq!(
            root.parent(),
            Some(Path::new(r"\\wsl.localhost\Ubuntu\tmp"))
        );
        assert_eq!(
            fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
            "ndr-wsl-io-owned-qa"
        );
        let stop = AtomicBool::new(false);
        for (name, files, folders, bytes) in [
            ("size-tree", 240, 22, 22400),
            ("size-large", 1200, 601, 9600),
        ] {
            let path = root.join(name);
            let t = Instant::now();
            let old =
                crate::tools::folder_size_summary_known_directory(&path, &stop, false).unwrap();
            let old_ms = t.elapsed().as_secs_f64() * 1000.0;
            let t = Instant::now();
            let new = crate::tools::folder_size_summary(&[path], &stop).unwrap();
            let new_ms = t.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(
                (old.files, old.folders, old.total_bytes),
                (files, folders, bytes)
            );
            assert_eq!(
                (new.files, new.folders, new.total_bytes),
                (files, folders, bytes)
            );
            assert!(new.errors.is_empty());
            println!(
                "WSL_ADAPTIVE {name} old_ms={old_ms:.3} new_ms={new_ms:.3} native={}",
                new.link_overflow
            );
            if name == "size-large" {
                assert!(new.link_overflow, "large scan must choose native path");
            }
        }
    }
    #[test]
    fn permanent_delete_coalesces_progress_and_preserves_final_counts() {
        let root = std::env::temp_dir().join(format!(
            "ndr-delete-budget-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("files")).unwrap();
        for i in 0..320 {
            fs::write(root.join("files").join(format!("{i:04}.txt")), b"data").unwrap();
        }
        let (tx, rx) = mpsc::channel();
        let start = Instant::now();
        run(
            Operation::Delete {
                sources: vec![root.join("files")],
                recycle: false,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        let events: Vec<_> = rx.try_iter().collect();
        let count = events
            .iter()
            .filter(|e| matches!(e, Event::Progress { .. }))
            .count();
        assert!(
            count > 0 && count as u128 <= start.elapsed().as_millis() / 40 + 1,
            "{count}"
        );
        assert!(matches!(
            events.last(),
            Some(Event::Finished {
                cancelled: false,
                files: 321,
                bytes: 1280
            })
        ));
        assert!(!root.join("files").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
