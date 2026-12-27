mod archive_browse;
mod archive_concurrency;
mod archive_dialog;
mod archive_edit;
mod audio_preview;
mod auto_view;
mod cell_rows;
mod combo_focus;
mod commands;
mod compare_dialog;
mod completion_toast;
mod date_time_picker;
mod destination_dialog;
mod detail_rows;
mod dialog_focus;
mod dialogs;
mod disk_copy_dialog;
mod drag_drop;
mod empty_commands;
mod favorites_dialog;
mod field_metrics;
mod file_commands;
mod file_operation;
mod filename_metrics;
mod folder_tree_dialog;
mod form_widgets;
mod ftp_pane;
mod function_key_editor;
mod grid;
mod ime_input;
mod job_scheduler;
mod keyboard;
mod list_export_dialog;
mod list_keys;
mod list_view;
mod main_window;
mod menu_data;
mod msgbox;
mod notice_layer;
mod numeric_stepper;
mod original_dialogs;
mod pane_chrome;
mod pane_commands;
mod panes;
mod progress_bar;
mod quick_search;
mod remote_sites;
mod remote_tree;
mod remote_window;
mod rename_dialog;
mod row_marks;
mod row_sampling;
mod search_dialog;
mod select_dialog;
mod settings_window;
mod shortcut_window;
mod shot;
mod skin_pane;
mod split_dialogs;
mod system_commands;
mod thumbnail_layout;
mod tile_geometry;
mod toolbar;
mod tools_dialog;
mod vault_transfer_ui;
mod vault_window;
#[cfg(feature = "winfsp-vault")]
mod vault_winfsp;
mod virtual_search;

mod dinosaur_names;
#[cfg(test)]
mod file_command_tests;
#[cfg(test)]
mod file_operation_tests;
#[cfg(test)]
mod main_window_tests;
#[cfg(test)]
mod parity_tests;
#[cfg(test)]
mod remote_tests;
#[cfg(test)]
mod settings_tests;
#[cfg(test)]
mod shortcut_tests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tools_tests;
mod user_commands;
mod views;

use crate::Options;
use eframe::egui::{self, Color32, RichText};
use list_view::{DetailColumn, PaneView};
use ndr::{
    compat,
    fsops::{self, ConflictChoice, Entry, Event, Operation},
    native,
    settings::Settings,
};
use row_marks::RowMarks;
#[cfg(test)]
use std::collections::BTreeSet;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

/// Deliver background results with an event-driven repaint, rather than
/// requiring the settled UI to poll the channel every second.
struct WakeSender<T> {
    tx: Sender<T>,
    ctx: egui::Context,
}
impl<T> Clone for WakeSender<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            ctx: self.ctx.clone(),
        }
    }
}
impl<T> WakeSender<T> {
    fn send(&self, value: T) -> Result<(), mpsc::SendError<T>> {
        self.tx.send(value)?;
        self.ctx.request_repaint_after(Duration::from_millis(16));
        Ok(())
    }
}

/// Coalesce short bursts without making every ordinary edit wait 1.5s.
/// Six additional delays at most: a continuous burst cannot starve refresh.
const FOLDER_CHANGE_DELAY: Duration = Duration::from_millis(150);
const FOLDER_CHANGE_RESTART_LIMIT: u32 = 6;
const FOLDER_CHANGE_BUSY_RETRY: Duration = Duration::from_millis(100);
fn folder_change_due(now: Instant, previous: Option<(Instant, u32)>) -> Option<(Instant, u32)> {
    match previous {
        None => Some((now + FOLDER_CHANGE_DELAY, 0)),
        Some((_, restarts)) if restarts < FOLDER_CHANGE_RESTART_LIMIT => {
            Some((now + FOLDER_CHANGE_DELAY, restarts + 1))
        }
        kept => kept,
    }
}

#[test]
fn batch716_folder_change_debounce_bounds_burst_and_does_not_starve() {
    let start = Instant::now();
    let mut due = folder_change_due(start, None);
    assert_eq!(due, Some((start + FOLDER_CHANGE_DELAY, 0)));
    for i in 1..=30 {
        due = folder_change_due(start + Duration::from_millis(i * 100), due);
    }
    assert_eq!(
        due,
        Some((start + Duration::from_millis(600) + FOLDER_CHANGE_DELAY, 6))
    );
}

pub(super) fn resource_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("NDR_RESOURCE_DIR") {
        return p.into();
    }
    // A distributed executable must never fall back to the developer's
    // compile-time source directory. Keep all runtime resources beside NDR.exe;
    // if the user extracted an incomplete ZIP, fail with missing resources
    // instead of accidentally succeeding only on the build machine.
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

#[derive(Clone)]
struct ArchiveLocation {
    file: PathBuf,
    prefix: String,
    password: String,
}
/// Archive paths are virtual. Preserve their origin for Ctrl+V even after the
/// user switches panes. Stage real extracted files for the Windows clipboard.
#[derive(Clone)]
struct ArchiveClipboard {
    location: ArchiveLocation,
    keys: Vec<String>,
    stage: PathBuf,
    sequence: u32,
    moving: bool,
    revision: Option<ndr::archive::ArchiveEditRevision>,
}
/// Share only exact, verified ordinary local listings. Mutations detach
/// the row vector; selection, navigation and presentation stay per pane.
/// Vault/remote/archive/search rows never enter the shared snapshot path.
#[derive(Clone, Default)]
struct PaneEntries(Arc<Vec<Entry>>);
impl From<Vec<Entry>> for PaneEntries {
    fn from(entries: Vec<Entry>) -> Self {
        Self(Arc::new(entries))
    }
}
impl std::ops::Deref for PaneEntries {
    type Target = Vec<Entry>;
    fn deref(&self) -> &Vec<Entry> {
        &self.0
    }
}
impl std::ops::DerefMut for PaneEntries {
    fn deref_mut(&mut self) -> &mut Vec<Entry> {
        Arc::make_mut(&mut self.0)
    }
}
impl<'a> IntoIterator for &'a PaneEntries {
    type Item = &'a Entry;
    type IntoIter = std::slice::Iter<'a, Entry>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl PaneEntries {
    fn clear(&mut self) {
        if let Some(rows) = Arc::get_mut(&mut self.0) {
            rows.clear();
        } else {
            self.0 = Arc::new(Vec::new());
        }
    }
    fn exact_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
            || (self.len() == other.len()
                && self.iter().zip(other.iter()).all(|(a, b)| {
                    a.path.exact_eq(&b.path)
                        && a.name == b.name
                        && a.size == b.size
                        && a.modified == b.modified
                        && a.is_dir == b.is_dir
                        && a.hidden == b.hidden
                        && a.attributes == b.attributes
                        && a.drive == b.drive
                }))
    }
    #[cfg(test)]
    fn share_if_exact(&mut self, other: &Self) -> bool {
        if !self.exact_eq(other) {
            return false;
        }
        self.0 = other.0.clone();
        true
    }
}
#[cfg(test)]
#[test]
fn batch2620_exact_entry_sharing_detaches_mutations_and_rejects_mismatches() {
    let entry = Entry {
        path: (PathBuf::from(r"C:\Case\file.txt")).into(),
        name: "file.txt".into(),
        is_dir: false,
        size: 7,
        modified: None,
        hidden: false,
        attributes: 32,
        drive: false,
    };
    let mut a: PaneEntries = vec![entry.clone()].into();
    let mut b: PaneEntries = vec![entry].into();
    assert!(a.share_if_exact(&b));
    assert!(Arc::ptr_eq(&a.0, &b.0));
    a[0].size = 8;
    assert_eq!(b[0].size, 7);
    assert!(!Arc::ptr_eq(&a.0, &b.0));
    assert!(!a.share_if_exact(&b));
    a[0].size = 7;
    a[0].path = PathBuf::from(r"C:\case\file.txt").into();
    assert!(!a.share_if_exact(&b));
    a[0].path = b[0].path.clone();
    assert!(a.share_if_exact(&b));
    b.clear();
    assert_eq!(a.len(), 1);
    assert!(b.is_empty());
}
struct Pane {
    path: PathBuf,
    address: String,
    entries: PaneEntries,
    selected: RowMarks,
    marked_totals_cache: std::cell::RefCell<Option<main_window::MarkedTotalsCache>>,
    cursor: usize,
    anchor: usize,
    tabs: Vec<PathBuf>,
    tab: usize,
    /// (back, forward) history per tab (C# PaneState per tab). The current tab's history lives in back/forward.
    tab_history: Vec<(Vec<PathBuf>, Vec<PathBuf>)>,
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
    /// C# FilterPattern: name masks split by ';'. Applied when a listing arrives.
    filter: String,
    show_hidden: bool,
    loading: bool,
    pending_local_navigation: Option<panes::LocalNavigation>,
    /// A file operation completed while navigation was in flight; replay the
    /// skipped refresh once that navigation succeeds, fails or is cancelled.
    deferred_refresh: bool,
    generation: u64,
    listing_cancel: Arc<AtomicBool>,
    error: Option<String>,
    archive: Option<ArchiveLocation>,
    archive_browse: Arc<Mutex<Option<Arc<archive_browse::ArchiveBrowseSnapshot>>>>,
    /// Open SQLCipher container presented as a directory inside this pane.
    vault: Option<vault_window::PaneVault>,
    /// Original panel FTP mode (FUN_00481948 == 2): the connection and the remote folder. path stays as the local folder from before connecting.
    remote: Option<ftp_pane::PaneRemote>,
    ftp_connect_serial: u64,
    remote_tabs: HashMap<PathBuf, ftp_pane::RemoteTab>,
    /// Original FTP log pane height (starts at 60, changed via the upper splitter bar).
    ftp_log_height: f32,
    ftp_log_snapshot: Option<ftp_pane::FtpLogSnapshot>,
    descriptions: HashMap<String, String>,
    /// Column text/color/grouping rows drawn on screen (rebuilt in sort_pane).
    view: PaneView,
    prepared_field_max: Option<(u64, field_metrics::FieldMaxPlan, field_metrics::FieldMax)>,
    local_snapshot: Option<panes::DisplayedSnapshot>,
    /// Recursive search hits are not an ordinary directory snapshot.
    /// They remain visible until a deliberate refresh or navigation.
    search_results: bool,
    // Valid only for a completed, prepared ordinary local listing, even
    // when it exceeds the persistent listing-cache row budget.
    entry_share_revision: Option<u64>,
    link_recheck: Option<Instant>,
    /// Listing summary for the info bar (C# PaneState.UpdateSummary). None when a new listing arrives.
    summary: Option<main_window::PaneSummary>,
    /// Original info bar disk data (drive letter "Name (C:) ", free, total). None if it could not be read.
    disk: Option<(String, u64, u64)>,
    /// Drive entry info in My PC view (original TNXDriveInfo: name, kind, size if a fixed disk).
    drive_infos: HashMap<PathBuf, (String, u32, Option<(u64, u64)>)>,
    /// Editing the address bar as a text field (C# _addressEditing).
    address_editing: bool,
    /// Last displayed folder total. A background refresh keeps Some(text)
    /// until a new result arrives; None is only for the first calculation.
    folder_sizes: HashMap<PathBuf, Option<String>>,
    /// Counted folder sizes (bytes). The original file info bar (FUN_0048a5cc) shows the entry size via FloatToStrF(ffNumber).
    folder_bytes: HashMap<PathBuf, u64>,
    folder_hint_bytes: HashMap<PathBuf, u64>,
    /// Flag to stop counting folder sizes for the current listing (C# CancelFolderSizeJobs).
    /// Per-job automatic cancellation: scrolling can stop off-screen work
    /// without interrupting a visible row or an explicit manual calculation.
    folder_auto_pending: HashMap<PathBuf, Arc<AtomicBool>>,
    folder_manual_pending: HashMap<PathBuf, Arc<AtomicBool>>,
    folder_auto_visible: HashSet<PathBuf>,
    folder_auto_candidates: Vec<(u64, usize, usize)>,
    folder_auto_times: HashMap<PathBuf, Instant>,
    // Subset of folder_auto_times reserved for expensive unsuccessful
    // scans. Passive parent relists must not defeat their quiet period.
    folder_auto_backoff: HashSet<PathBuf>,
    folder_auto_paths: HashSet<PathBuf>,
    folder_auto_volume: Option<bool>,
    folder_auto_requests: u64,
    folder_auto_scans: u64,
    folder_auto_visited: u64,
    folder_auto_reused: u64,
    folder_auto_hints: u64,
    /// Whether the network share connection dialog has already been shown at this location (C# allowNetworkAuthPrompt: once only).
    auth_prompted: bool,
    /// Page info from the last paint (rows per column, visible column count, top item; used by the original ArrowKey).
    page: list_keys::ListPage,
    /// First visible column of a column-flowing listing (auto/name) (original horizontal position 0x378 / column width).
    first_column: usize,
    /// Horizontal position of the detail view (original 0x378, pixels). Greater than 0 only when the total column width exceeds the list width.
    detail_x: f32,
    /// Thumbnail row positions from the last paint (per-row top/height, top position, list height, column count). Used by the original PageUp/PageDown in style 3.
    thumb_rows: Option<(Arc<tile_geometry::TileGeometry>, f32, f32, usize)>,
    /// Cached row heights and starts: immutable data can be shared across
    /// frames and keyboard navigation without allocating or copying arrays.
    thumb_heights: Option<(views::TileGeometryKey, Arc<tile_geometry::TileGeometry>)>,
    /// Bumped whenever the sorted listing is replaced or reordered. This
    /// invalidates thumbnail measurement without hashing every file name on
    /// every animation frame.
    thumb_content_revision: u64,
    /// Grouped Auto-view display rows: reused until the list or grouping
    /// settings change, avoiding full-list grouping on every repaint.
    auto_rows_cache: Option<auto_view::AutoRowsCache>,
    /// Original panel folder tree (TNXShellTreeView, miShowFoldersClick): expanded folders and the last panel location whose expansion was synced (SetPath).
    tree_open: HashSet<PathBuf>,
    tree_synced: Option<PathBuf>,
    /// Item selected in the tree (key). None means the row at the panel location (selecting a virtual folder leaves the panel unchanged, so it is kept separately).
    tree_selected: Option<PathBuf>,
    /// Tree label rename (original TTreeView ReadOnly = False -> TVS_EDITLABELS, TNXCustomShellTreeView.Edit 0x7edf70):
    /// clicking the selected item's text again edits it in place after the double-click interval. (key, click time) and the (folder, text) being edited.
    tree_label_click: Option<(PathBuf, Instant)>,
    tree_edit: Option<(PathBuf, String)>,
    /// Tree rows from the last frame (item, depth, expandable, expanded) plus position/rows per page, and whether to scroll the selected row into view.
    tree_rows: Arc<[(ndr::shell_tree::ShellNode, usize, bool, bool)]>,
    /// Reuse the flattened tree while shell data, expansion and hidden view
    /// are unchanged; the painter and keyboard share the same immutable rows.
    tree_rows_key: Option<(u64, bool, HashSet<PathBuf>)>,
    tree_row_positions: HashMap<String, usize>,
    tree_rect: Option<egui::Rect>,
    tree_page: usize,
    tree_first: usize,
    tree_scroll_to: bool,
    /// Actual scroll viewport excluding bars, and row stride.
    tree_viewport: egui::Vec2,
    tree_offset: egui::Vec2,
    tree_row_height: f32,
    /// Stable horizontal extent for virtualized rows.
    tree_width: Option<(String, f32)>,
    /// Original TNXShellChangeNotify (+0x374): the local folder being watched and the flag to stop its watcher thread.
    watch: Option<(PathBuf, Arc<native::FolderWatchStop>)>,
    /// When to re-read after a change notification and how many times it has been deferred meanwhile (original Delay 1500ms, defers again up to 20 times).
    change_due: Option<(Instant, u32)>,
    /// Scroll the cursor into view on the next paint (original SetItemIndex).
    reveal: bool,
    /// Original AdjustPage (0x7daf24): on the next paint, reposition to this item number. When the list size changes (WMSize 0x7d5814),
    /// when the view style changes (SetListStyle 0x7dc6d4), or when the same location is re-read (FileListChanged 0x7d79c8, column-flowing listings only).
    /// If the second value is true it is because of a re-read (detail/thumbnail views are ignored because the original then reverts with SetScrollTop(old position)).
    adjust: Option<(usize, bool)>,
    /// List size and view style from the last paint (adjust when changed).
    list_shape: Option<(egui::Vec2, String)>,
    /// List area from the last frame (used for auto edge scrolling while dragging).
    list_rect: Option<egui::Rect>,
    /// Lines to scroll the list this frame (vertical, horizontal): where the original TNXDropTarget.DoTargetScroll sent WM_VSCROLL/WM_HSCROLL SB_LINEUP/SB_LINEDOWN.
    drag_scroll: (i8, i8),
    /// Rows to scroll the panel folder tree (top/bottom edge while dragging).
    tree_drag_scroll: i8,
    /// Where a drag started while Shift was held (original SetShiftDownIndex 0xf4).
    shift_anchor: Option<usize>,
    /// Original display column drag (+0x3d4 base row, +0x3d8 last end row). Cleared when the left button is released (MouseUp).
    range_drag: Option<(usize, usize)>,
    /// Items marked by original Edit > Cut (0x433dd8) (item +100, icon dimmed). Cleared when a new listing arrives (new items).
    cut_marks: HashSet<PathBuf>,
    /// Location of the previously received listing (location_key). When the same location is re-read, the cursor stays on the same name.
    listed: Option<String>,
    /// Original MouseDown pressed an item (not a second press). The original clears the search text then (virtual +0x160("")), so quick search picks it up and clears.
    item_pressed: bool,
}
impl Pane {
    fn cancel_manual_folder_jobs(&mut self) {
        for (_, token) in self.folder_manual_pending.drain() {
            token.store(true, Ordering::Relaxed);
        }
    }
    fn cancel_automatic_folder_jobs(&mut self) {
        for (path, cancel) in self.folder_auto_pending.drain() {
            cancel.store(true, Ordering::Relaxed);
            if !self.folder_sizes.get(&path).is_some_and(Option::is_some) {
                self.folder_auto_paths.remove(&path);
                self.folder_sizes.remove(&path);
            }
        }
        self.folder_auto_visible.clear();
        self.folder_auto_candidates.clear();
        self.folder_auto_times.clear();
        self.folder_auto_backoff.clear();
    }

    /// Keep the normal localized folder marker until an automatic result is
    /// ready. Explicit Calculate Folder Size still shows its progress dots.
    fn folder_size_display(&self, path: &Path) -> Option<&str> {
        match self.folder_sizes.get(path) {
            Some(Some(text)) => Some(text.as_str()),
            Some(None) if !self.folder_auto_paths.contains(path) => Some("…"),
            _ => None,
        }
    }

    fn new(path: PathBuf, show_hidden: bool) -> Self {
        Self {
            address: path.to_string_lossy().into_owned(),
            path: path.clone(),
            entries: PaneEntries::default(),
            selected: RowMarks::default(),
            marked_totals_cache: Default::default(),
            cursor: 0,
            anchor: 0,
            tabs: vec![path],
            tab: 0,
            tab_history: Vec::new(),
            back: vec![],
            forward: vec![],
            filter: String::new(),
            show_hidden,
            loading: false,
            pending_local_navigation: None,
            deferred_refresh: false,
            generation: 0,
            listing_cancel: Arc::new(AtomicBool::new(false)),
            error: None,
            archive: None,
            archive_browse: Arc::default(),
            vault: None,
            remote: None,
            ftp_connect_serial: 0,
            remote_tabs: HashMap::new(),
            ftp_log_height: ftp_pane::FTP_LOG_HEIGHT,
            ftp_log_snapshot: None,
            descriptions: HashMap::new(),
            view: PaneView::default(),
            prepared_field_max: None,
            local_snapshot: None,
            search_results: false,
            entry_share_revision: None,
            link_recheck: None,
            summary: None,
            disk: None,
            drive_infos: HashMap::new(),
            address_editing: false,
            folder_sizes: HashMap::new(),
            folder_bytes: HashMap::new(),
            folder_hint_bytes: HashMap::new(),
            folder_auto_pending: HashMap::new(),
            folder_manual_pending: HashMap::new(),
            folder_auto_visible: HashSet::new(),
            folder_auto_candidates: Vec::new(),
            folder_auto_times: HashMap::new(),
            folder_auto_backoff: HashSet::new(),
            folder_auto_paths: HashSet::new(),
            folder_auto_volume: None,
            folder_auto_requests: 0,
            folder_auto_scans: 0,
            folder_auto_visited: 0,
            folder_auto_reused: 0,
            folder_auto_hints: 0,
            auth_prompted: false,
            page: list_keys::ListPage::default(),
            first_column: 0,
            detail_x: 0.0,
            thumb_rows: None,
            thumb_heights: None,
            thumb_content_revision: 0,
            auto_rows_cache: None,
            tree_open: HashSet::new(),
            tree_synced: None,
            tree_selected: None,
            tree_label_click: None,
            tree_edit: None,
            tree_rows: Arc::from([]),
            tree_rows_key: None,
            tree_row_positions: HashMap::new(),
            tree_rect: None,
            tree_page: 10,
            tree_first: 0,
            tree_scroll_to: false,
            tree_viewport: egui::Vec2::ZERO,
            tree_offset: egui::Vec2::ZERO,
            tree_row_height: 0.0,
            tree_width: None,
            watch: None,
            change_due: None,
            reveal: false,
            adjust: None,
            list_shape: None,
            list_rect: None,
            drag_scroll: (0, 0),
            tree_drag_scroll: 0,
            shift_anchor: None,
            range_drag: None,
            cut_marks: HashSet::new(),
            listed: None,
            item_pressed: false,
        }
    }
    /// Pixel coordinates belong to the exact displayed listing. Retire
    /// invalid geometry even if the user never reopens the tile view;
    /// keyboard input between list application and paint must not use
    /// positions of the previous directory or row order.
    fn advance_listing_revision(&mut self) {
        self.thumb_content_revision = self.thumb_content_revision.wrapping_add(1);
        self.thumb_heights = None;
        self.thumb_rows = None;
    }

    /// Only callers that independently verified the displayed location may
    /// use this while refreshing. Explicit marks must never silently fall
    /// back to the cursor when every marked index is stale.
    fn displayed_operation_entries(&self) -> impl Iterator<Item = &Entry> {
        self.selected
            .is_empty()
            .then_some(self.cursor)
            .into_iter()
            .chain(self.selected.iter())
            .filter_map(|i| self.entries.get(i))
            .filter(|entry| !entry.drive && !entry.is_parent())
    }
    fn operation_entries(&self) -> impl Iterator<Item = &Entry> {
        (!self.loading)
            .then(|| self.displayed_operation_entries())
            .into_iter()
            .flatten()
    }
    fn targets(&self) -> Vec<PathBuf> {
        self.operation_entries()
            .map(|entry| entry.path.to_path_buf())
            .collect()
    }
    /// Number of drive entries at the end of the list (original kind 4).
    pub(super) fn drive_count(&self) -> usize {
        // sort_pane_entries always places the (small) drive suffix last.
        self.entries.iter().rev().take_while(|e| e.drive).count()
    }
    /// Original Select (0x7dc834): drive entries and ".." are not selected (+0x67). Remove them from marked rows.
    pub(super) fn drop_drive_marks(&mut self) {
        if self.selected.is_empty() {
            return;
        }
        // Parent and drive rows are stable prefix/suffix partitions.
        // Do not traverse tens of thousands of valid marked file indices
        // on every pointer movement or idle heartbeat.
        if self.entries.first().is_some_and(Entry::is_parent) {
            self.selected.remove(&0);
        }
        let end = self.entries.len();
        for index in end - self.drive_count()..end {
            self.selected.remove(&index);
        }
    }
}
/// Remove the egui events (pressed Key and Text character) of one numpad key received by the original shortcut. A key handled by Delphi IsShortCut
/// produces no WM_CHAR, so it also does not reach quick search.
pub(super) fn strip_numpad_events(raw: &mut egui::RawInput, vk: u16) {
    let (key, text) = match vk {
        0x60..=0x69 => (
            egui::Key::from_name(&((vk - 0x60).to_string())),
            char::from_digit((vk - 0x60) as u32, 10).unwrap_or('0'),
        ),
        0x6a => (None, '*'),
        0x6b => (Some(egui::Key::Plus), '+'),
        0x6d => (Some(egui::Key::Minus), '-'),
        0x6e => (Some(egui::Key::Period), '.'),
        0x6f => (Some(egui::Key::Slash), '/'),
        _ => return,
    };
    if let Some(key) = key {
        if let Some(i) = raw
            .events
            .iter()
            .position(|e| matches!(e, egui::Event::Key { key: k, pressed: true, .. } if *k == key))
        {
            raw.events.remove(i);
        }
    }
    if let Some(i) = raw
        .events
        .iter()
        .position(|e| matches!(e, egui::Event::Text(t) if t.chars().eq(std::iter::once(text))))
    {
        raw.events.remove(i);
    }
}
/// Turn egui Copy/Cut/Paste events back into the original keys (Ctrl+C/X/V, Ctrl+Insert, Shift+Delete, Shift+Insert),
/// and append the paste keys that egui-winit discarded (pastes - number of replaced Pastes).
/// egui-winit also reports Ctrl+Shift+Delete (original Shred) as Cut: Cut is Delete when the Delete key is down or Shift is held without X
/// (Shift+Delete, Ctrl+Shift+Delete), otherwise X. Previously a Cut with Ctrl held became Ctrl+Shift+X and Ctrl+Shift+Delete did nothing.
pub(super) fn restore_clipboard_keys(
    raw: &mut egui::RawInput,
    pastes: u32,
    insert_down: bool,
    delete_down: bool,
    x_down: bool,
) {
    let modifiers = raw.modifiers;
    let key = |key: egui::Key| egui::Event::Key {
        key,
        physical_key: Some(key),
        pressed: true,
        repeat: false,
        modifiers,
    };
    let cut_key = if delete_down || (modifiers.shift && !x_down) {
        egui::Key::Delete
    } else {
        egui::Key::X
    };
    let paste_key = if insert_down || (modifiers.shift && !modifiers.ctrl) {
        egui::Key::Insert
    } else {
        egui::Key::V
    };
    let mut pasted = 0;
    for event in raw.events.iter_mut() {
        let replacement = match event {
            egui::Event::Copy => Some(if insert_down {
                egui::Key::Insert
            } else {
                egui::Key::C
            }),
            egui::Event::Cut => Some(cut_key),
            egui::Event::Paste(_) => {
                pasted += 1;
                Some(paste_key)
            }
            _ => None,
        };
        if let Some(replacement) = replacement {
            *event = key(replacement);
        }
    }
    for _ in pasted..pastes {
        raw.events.push(key(paste_key));
    }
}
/// Restore native clipboard events with their actual per-press chords.
pub(super) fn restore_captured_clipboard_keys(
    raw: &mut egui::RawInput,
    presses: Vec<ndr::shell_menu::ClipboardKeyPress>,
) {
    use ndr::shell_menu::ClipboardKeyKind as K;
    let mut remaining = presses.into_iter().map(Some).collect::<Vec<_>>();
    let as_event = |press: ndr::shell_menu::ClipboardKeyPress| {
        let key = match press.vk {
            0x2d => egui::Key::Insert,
            0x2e => egui::Key::Delete,
            0x43 => egui::Key::C,
            0x58 => egui::Key::X,
            0x56 => egui::Key::V,
            _ => return None,
        };
        Some(egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers {
                ctrl: press.ctrl,
                command: press.ctrl,
                shift: press.shift,
                alt: press.alt,
                ..Default::default()
            },
        })
    };
    for event in &mut raw.events {
        let kind = match event {
            egui::Event::Copy => K::Copy,
            egui::Event::Cut => K::Cut,
            egui::Event::Paste(_) => K::Paste,
            _ => continue,
        };
        if let Some(slot) = remaining
            .iter_mut()
            .find(|p| p.is_some_and(|p| p.kind == kind))
        {
            if let Some(key) = slot.take().and_then(as_event) {
                *event = key;
            }
        }
    }
    // No text on the clipboard: winit omits the paste event. Recover only
    // genuine native paste chords, never synthesize a missing delete/cut.
    let mut unmatched = remaining
        .into_iter()
        .flatten()
        .filter(|p| p.kind == K::Paste && !p.alt);
    while let Some(press) = unmatched.next() {
        let Some(event) = as_event(press) else {
            continue;
        };
        let already=raw.events.iter().any(|e|matches!((e,&event),
            (egui::Event::Key{key:a,modifiers:am,pressed:true,..},egui::Event::Key{key:b,modifiers:bm,..}) if a==b&&am==bm));
        if !already {
            raw.events.push(event);
        }
    }
}

/// A panel location as a single string (local folder, archive file + inner path, FTP host + path). Used to tell whether the same location was re-read.
fn location_key(pane: &Pane) -> String {
    if let Some(container) = &pane.vault {
        return format!("vault|{}", container.virtual_path().display());
    }
    match (&pane.archive, &pane.remote) {
        (_, Some(remote)) => format!(
            "ftp|{}|{}|{}",
            pane.tabs
                .get(pane.tab)
                .map(|p| p.to_string_lossy())
                .unwrap_or_default(),
            remote.endpoint(),
            remote.path
        ),
        (Some(archive), None) => format!("arc|{}|{}", archive.file.display(), archive.prefix),
        (None, None) => format!("dir|{}", pane.path.display()).to_lowercase(),
    }
}
/// Original GetList (0x45a34c): a ".." entry for non-root local folders (except My PC view), archive interiors (always), and FTP/SFTP folders other than "/".
fn parent_item_for(pane: &Pane) -> Option<Entry> {
    if let Some(remote) = &pane.remote {
        let path = remote.path.trim_end_matches('/');
        return (!path.is_empty()).then(|| Entry::parent_item(PathBuf::from(".."), None));
    }
    if let Some(location) = &pane.archive {
        let modified = std::fs::metadata(&location.file)
            .and_then(|m| m.modified())
            .ok();
        return Some(Entry::parent_item(
            location
                .file
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default(),
            modified,
        ));
    }
    local_parent_item(&pane.path)
}

fn local_parent_item(path: &Path) -> Option<Entry> {
    if panes::is_drives(path) {
        return None;
    }
    let parent = path.parent()?;
    // Original GetList (0x45a34c) keeps the ".." that FindFirstFileW(folder\*) reports, with its attributes and last write time (the parent
    // folder's on NTFS: "_H_S" below a drive root). Only when the listing has none does it add ".." with attribute 0x10 and GetFolderTime.
    // Previously NDR always used the current folder's time and attribute 0x10.
    if let Some((attributes, modified)) = native::dot_dot_entry(path) {
        let mut entry = Entry::parent_item(parent.to_path_buf(), modified);
        entry.attributes = attributes;
        entry.hidden = attributes & ndr::listing::FILE_ATTRIBUTE_HIDDEN != 0;
        return Some(entry);
    }
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    Some(Entry::parent_item(parent.to_path_buf(), modified))
}
/// The search text of the original TNXCustomFileListView quick search (+0x3e0).
#[derive(Default)]
struct TypedSearch {
    query: String,
    /// The cursor moved by the original quick search. If the cursor changes by another route (arrow/click), the search text is cleared (original ArrowKey/MouseDown).
    cursor: Option<usize>,
    /// Original WMIMEComposition (0x7d584c) in-composition display (+0x3dd): the search text before composition started.
    ime_base: Option<String>,
}
/// Smoke-test only: audit the label actually consumed by every visible
/// file-list row, not merely the final sum at application shutdown.
#[derive(Default)]
struct FolderLabelTrace {
    last: HashMap<PathBuf, String>,
    first_exact_ms: HashMap<PathBuf, u64>,
    samples: u64,
    first_values: u64,
    markers_after_value: u64,
    approximate_samples: u64,
    value_changes: u64,
}
impl FolderLabelTrace {
    fn sample(&mut self, pane: &Pane, elapsed: Duration) {
        for path in &pane.folder_auto_visible {
            // Manual size calculations deliberately retain their own
            // progress and incomplete-result notation.
            if pane.folder_sizes.contains_key(path) && !pane.folder_auto_paths.contains(path) {
                continue;
            }
            self.samples += 1;
            if pane.folder_bytes.contains_key(path) && self.first_exact_ms.len() < 512 {
                self.first_exact_ms
                    .entry(path.clone())
                    .or_insert(elapsed.as_millis() as u64);
            }
            match pane.folder_size_display(path) {
                Some(label) => {
                    if label.starts_with('~') || label.starts_with('\u{2248}') {
                        self.approximate_samples += 1;
                    }
                    if let Some(previous) = self.last.get_mut(path) {
                        if previous.as_str() != label {
                            self.value_changes += 1;
                            *previous = label.to_owned();
                        }
                    } else {
                        if self.last.len() >= 512 {
                            if let Some(old) = self
                                .last
                                .keys()
                                .find(|p| !pane.folder_auto_visible.contains(*p))
                                .cloned()
                            {
                                self.last.remove(&old);
                            }
                        }
                        // The trace is bounded by the same small per-pane
                        // budget plus the actually visible rows.
                        self.last.insert(path.clone(), label.to_owned());
                        self.first_values += 1;
                    }
                }
                None => {
                    if self.last.contains_key(path) {
                        self.markers_after_value += 1;
                    }
                }
            }
        }
    }
    fn report(&self) -> serde_json::Value {
        serde_json::json!({"samples":self.samples,"firstValues":self.first_values,
            "markersAfterValue":self.markers_after_value,"approximateSamples":self.approximate_samples,
            "valueChanges":self.value_changes})
    }
}
struct Listing {
    pane: usize,
    generation: u64,
    result: Result<Vec<Entry>, String>,
    folder_auto_volume: Option<bool>,
    prepared: Option<panes::PreparedLocalListing>,
    cache_revision: Option<u64>,
    hardlinks: bool,
    partial: Option<panes::PartialLocalListing>,
    timing_us: [u64; 6],
    /// Entries with Windows reserved device names omitted safely from this
    /// archive listing (the rest of the archive remains navigable).
    skipped_device_names: usize,
    descriptions: HashMap<String, String>,
    /// Drive entry info in My PC view (root -> (name, kind, size)).
    drive_infos: HashMap<PathBuf, (String, u32, Option<(u64, u64)>)>,
}
struct Job {
    serial: u64,
    reservation: Option<file_operation::TransferReservation>,
    folder_mutations: Option<pane_chrome::FolderMutationScope>,
    tree_delete: Option<PathBuf>,
    /// Apply-to-all conflicts are scoped to one copy job, never shared across
    /// concurrently running copy/move workers.
    conflict_policy: Option<ConflictChoice>,
    receiver: Receiver<Event>,
    cancel: Arc<AtomicBool>,
    path: String,
    files: u64,
    bytes: u64,
    errors: Vec<String>,
    // Comment cleanup is auxiliary to successful deletion. Store one
    // detailed diagnostic and a count, not an unbounded list of warnings.
    delete_comment_warning: Option<(usize, String)>,
    title: String,
    finished: bool,
    /// Clipboard extraction displays a delayed, compact progress panel.
    archive_clipboard_started: Option<Instant>,
    /// Operation that calls C# PlayOperationCompletionSound (copy/move/delete/wipe/create archive).
    chime: bool,
    /// Some when this is a C# modal progress window (FolderComparisonProgressWindow, SearchProgressWindow, or the sync's FileOperationProgressWindow).
    /// When finished it closes itself and leaves the status bar and panels alone (the result is handled by AsyncResult).
    modal: Option<ModalProgress>,
    /// When finished, the status bar is written by the result text the job sent (AsyncResult::ArchiveStatus etc.).
    custom_status: bool,
    /// The C# result-notification style when finished.
    report: file_operation::JobReport,
    /// Some = C# FileOperationProgressWindow (delete/wipe are None; C# also has no window).
    progress: Option<file_operation::ProgressInfo>,
    /// Archive workers never block ordinary browsing.
    modeless_progress: bool,
    archive_copy_scope: Option<archive_concurrency::ArchiveCopyScope>,
    /// Worker-captured, fresh-file-only reservation for copy-first admission.
    native_archive_peer: Option<Arc<std::sync::OnceLock<archive_concurrency::ArchiveCopyScope>>>,
    /// Focus belongs to the archive worker, not whichever job finishes first.
    archive_focus: Option<(usize, PathBuf)>,
    progress_offset: egui::Vec2,
    /// The most recent determinate ratio displayed for this active transfer.
    transfer_progress_shown: f64,
    /// Discovered work, not a complete denominator until the frontier closes.
    inventory: Option<fsops::WorkInventory>,
    /// Number of errors already shown in an error box (C# InteractiveErrorCount).
    interactive: usize,
    /// Number of items skipped in conflicts (C# SkippedItems).
    skipped: usize,
    /// Error that stopped the whole job (C# FatalError).
    fatal: Option<String>,

    /// Set when the "from" folder was decided from the folder of the first path reported by the original.
    from_seen: Option<String>,
    /// Last Event::Target (original file, actual destination file). The progress window lTo is the destination folder of the current original file.
    target: Option<(PathBuf, PathBuf)>,
}
impl Job {
    fn new(receiver: Receiver<Event>, cancel: Arc<AtomicBool>, title: String) -> Self {
        Self {
            serial: 0,
            reservation: None,
            folder_mutations: None,
            tree_delete: None,
            conflict_policy: None,
            receiver,
            cancel,
            path: String::new(),
            files: 0,
            bytes: 0,
            errors: vec![],
            delete_comment_warning: None,
            title,
            finished: false,
            archive_clipboard_started: None,
            chime: false,
            modal: None,
            custom_status: false,
            report: file_operation::JobReport::Generic,
            progress: Some(file_operation::ProgressInfo::default()),
            modeless_progress: false,
            archive_copy_scope: None,
            native_archive_peer: None,
            archive_focus: None,
            progress_offset: egui::Vec2::ZERO,
            transfer_progress_shown: 0.0,
            inventory: None,

            interactive: 0,
            skipped: 0,
            fatal: None,

            from_seen: None,
            target: None,
        }
    }
}
/// Text and buttons of the modal progress window.
struct ModalProgress {
    /// Button text for the running modal task.
    stop: String,
    /// Button text after requesting cancellation. None leaves it as-is and only disables the button.
    stopping: Option<String>,
    /// Status text after pressing.
    stopping_text: String,
    kind: ModalKind,
}
/// How to read the Job's path/files/bytes.
#[derive(Clone, PartialEq, Eq)]
enum ModalKind {
    /// Compare: status text = path, bar = files / bytes (an empty track if the total is unknown).
    Message,
    /// Search: "Searched N items - N results" then path on the next line (files = items checked, bytes = results); no percentage is invented when the search total is unknown.
    Search,
}

struct PasswordRequest {
    /// The original box does not show the archive file name. Tests check which archive asked.
    #[cfg_attr(not(test), allow(dead_code))]
    archive: PathBuf,
    reply: Sender<Option<String>>,
}
enum AsyncResult {
    FtpPasteMovedLocal {
        sequence: u32,
    },
    ArchiveClipboardReady {
        location: ArchiveLocation,
        keys: Vec<String>,
        stage: PathBuf,
        sequence_before: u32,
        moving: bool,
        revision: Option<ndr::archive::ArchiveEditRevision>,
    },
    ArchiveClipboardMoveDone {
        archive: PathBuf,
        sequence: u32,
        remaining: Vec<String>,
        revision: Option<ndr::archive::ArchiveEditRevision>,
    },
    Text {
        title: String,
        text: String,
    },

    Image {
        key: views::ThumbnailKey,
        cancel: Arc<AtomicBool>,
        image: Result<(usize, usize, Vec<u8>), String>,
        credit: views::ThumbnailCredit,
    },
    Tree {
        /// Shell key (ndr::shell_tree: desktop = empty key).
        path: PathBuf,
        /// Whether hidden folders were read too (hidden view may differ per panel).
        hidden: bool,
        request: u64,
        directories: Option<Vec<ndr::shell_tree::ShellNode>>,
    },
    /// Original TNXShellChangeNotify thread notification (ThreadNotification 0x7b3830): the folder that panel was watching changed.
    FolderChanged {
        pane: usize,
        path: PathBuf,
        watch: Arc<native::FolderWatchStop>,
        queued: Arc<AtomicBool>,
    },
    ProtectedItems(file_commands::DeleteRun),
    ProtectedScanIncomplete(Arc<AtomicBool>),
    DeleteRoute {
        request: file_commands::DeleteRouteRequest,
        available: bool,
    },
    TreeDeleteChecked {
        path: PathBuf,
        gone: bool,
    },
    TreeDestinationChecked {
        serial: u64,
        shown: String,
        path: String,
        result: folder_tree_dialog::DirectoryCheck,
    },
    AttributesApplied(pane_commands::AttributeRun),
    SplitDone {
        source: PathBuf,
        outcome: Result<ndr::split::SplitResult, String>,
        cancelled: bool,
    },
    JoinDone {
        count: usize,
        outcome: Result<(), String>,
        cancelled: bool,
    },
    SearchInPane {
        origin: search_dialog::SearchOrigin,
        root: PathBuf,
        outcome: Result<search_dialog::SearchResults, String>,
        cancelled: bool,
        folder_auto_volume: bool,
    },
    RemoteNameSearch {
        origin: virtual_search::RemoteSearchOrigin,
        outcome: Result<virtual_search::RemoteSearchResults, String>,
        cancel: Arc<AtomicBool>,
    },
    CompareDone(
        compare_dialog::CompareRun,
        Result<(Vec<ndr::folder_compare::Difference>, Vec<String>), String>,
        bool,
    ),
    SyncDone(Result<ndr::folder_compare::SyncResult, String>, bool),
    /// Warning box in C# RunSafely style (MessageBox(text, "NDR", warning)).
    Warning(String),
    MergeSources(PathBuf, Result<Vec<PathBuf>, String>),
    MergeDone(usize, Result<(), String>),
    /// Status bar text to show after the job finishes.
    ArchiveStatus(String),
    /// Drive button list (root, tooltip).
    Drives(u64, Vec<(PathBuf, String)>),
    /// A drive was added or removed (GetLogicalDrives bits changed; original SHCNE_DRIVEADD/DRIVEREMOVED handler FUN_00442bc8).
    DrivesChanged,
    /// Remote command result (site number, command, "host:port", output or error).
    RemoteCommand {
        site: String,
        command: String,
        host: String,
        result: Result<String, String>,
    },
    /// Automatic folder size display result (panel, listing generation, folder, text).
    FolderSizeHint {
        pane: usize,
        path: PathBuf,
        bytes: u64,
        cancel: Arc<AtomicBool>,
    },
    FolderHintBatch {
        epoch: u64,
        values: Vec<(PathBuf, u64)>,
    },
    FolderSizeRow {
        pane: usize,
        path: PathBuf,
        bytes: u64,
        automatic: bool,
        complete: bool,
        watch: Option<Arc<native::FolderSizeWatch>>,
        stable: bool,
        scanned: bool,
        work: ndr::folder_cache::ScanWork,
        elapsed: Duration,
        audit_at: Instant,
        media: native::FolderSizeMedia,
        cancel: Arc<AtomicBool>,
    },
    /// Received an update feed.
    /// Update feed result. bool = the silent check at startup (original [+0x54]; for a new version, only the menu bar button).
    Update(
        Result<ndr::update::HttpResponse, ndr::update::HttpError>,
        bool,
    ),
    UpdatePackage(Result<PathBuf, String>),
    UpdateProgress {
        downloaded: usize,
        total: usize,
    },
    UpdatePhase(ndr::update::UpdatePhase),
    /// Info bar disk data (panel, listing generation, (drive letter, free, total)).
    DiskCapacity {
        pane: usize,
        serial: u64,
        disk: Option<(String, u64, u64)>,
    },
    /// A complete set of digests for one file, owned by one checksum dialog.
    ChecksumDone {
        serial: u64,
        index: usize,
        result: Result<ndr::tools::Checksums, String>,
    },
    /// Read a shell overlay icon (C# ProcessShellOverlayIcons). None means use the extension icon.
    OverlayIcon {
        path: PathBuf,
        image: Option<(usize, usize, Vec<u8>)>,
    },
    /// Original FUN_004408f8: panel FTP connection succeeded / failed.
    FtpConnectFinished {
        pane: usize,
        serial: u64,
        request: Box<ftp_pane::PaneConnectRequest>,
        result: Result<ftp_pane::PaneRemote, String>,
    },
    /// An FTP panel new-folder/rename finished (panel, name to place the cursor on, error).
    FtpEdited {
        pane: usize,
        session: Arc<Mutex<Box<dyn ftp_pane::PaneFs>>>,
        root: String,
        focus: Option<String>,
        error: Option<String>,
    },
    FtpReply {
        pane: usize,
        session: Arc<Mutex<Box<dyn ftp_pane::PaneFs>>>,
        result: Result<String, String>,
    },
    /// An external copy program finished (result, status text afterward, clear the clipboard if this was a paste move).
    ExternalCopy {
        result: Result<(), String>,
        status: Option<String>,
        clipboard_sequence: Option<u32>,
    },
    ExternalCopyFallback {
        sources: Vec<PathBuf>,
        destination: PathBuf,
        moving: bool,
        kind: file_operation::TransferKind,
        clipboard_sequence: Option<u32>,
    },
    DestinationRemembered {
        serial: u64,
        full: String,
        utc: String,
        exists: bool,
    },
    DestinationChecked {
        serial: u64,
        shown: String,
        path: PathBuf,
        kind: destination_dialog::DestinationCheckKind,
        exists: bool,
    },
    /// Archive entries were temporarily extracted (panel, archive file, password used, extracted paths, failures "name: error", whether to navigate into it if it is an archive).
    ArchiveEntriesOpened {
        pane: usize,
        archive: PathBuf,
        password: Option<String>,
        opened: Vec<PathBuf>,
        failures: Vec<String>,
        navigate_archives: bool,
    },
    /// An archive extraction running without a job window asks for a password (reply via reply; None if cancelled).
    ArchivePassword {
        archive: PathBuf,
        reply: Sender<Option<String>>,
    },
    /// File to view/edit as text (archive entries are temporarily extracted paths).
    TextSource {
        path: Result<PathBuf, String>,
        edit: bool,
    },
}
struct TextDocument {
    title: String,
    text: String,
}

pub struct App {
    options: Options,
    settings: Settings,
    profile: PathBuf,
    language: String,
    language_pack: compat::Language,
    resources: PathBuf,
    panes: [Pane; 2],
    active: usize,
    dual: bool,
    /// Original TfMessage (FUN_0040e138 -> FUN_0044a1d4): a brief black notification over the panel center (text, panel, shown time). Closes after 3 seconds (Timer1 3000) or on click.
    pane_message: Option<(String, usize, Instant)>,
    /// Original pBottom ("Results", miViewFindResult): the FTP transfer list (lvFTPProgress) and pause/cancel.
    show_results: bool,
    /// The ListFont name and bold/italic currently in the "list" font family (fonts are rebuilt when changed).
    list_font_name: Option<String>,
    prepared_list_font: Option<startup::PreparedListFont>,
    tree_font_name: Option<String>,
    prepared_tree_font: Option<startup::PreparedListFont>,
    tree_font_size: f32,
    tree_font_style: u8,
    /// Original ListFont style (TFontStyles byte: 1 bold, 2 italic, 4 underline, 8 strikethrough). Underline/strikethrough are applied directly to the list text.
    list_font_style: u8,
    /// C# Closing's WindowLeft/Top/Width/Height: the outer position and outer size (points) of the last normal (not maximized/minimized) window seen.
    window_bounds: Option<(egui::Pos2, egui::Vec2)>,
    /// C# WindowMaximized: the last maximized state seen (not changed while minimized).
    window_maximized: Option<bool>,
    /// ListFontSize (pixels, initial 14): used only for the file list text. The original listfont size is in points, so it is converted when imported.
    list_font_size: f32,
    /// Original btnFTPShowDetail (">>"): if the pBottom height exceeds 30 it becomes 22 (button row only), otherwise 100.
    results_collapsed: bool,
    /// Bottom-left of the toolbar favorites button from the last paint (the original miFavoritesClick opens that button's DropDown). None if there is no button.
    favorites_button: Option<egui::Pos2>,
    /// Panel folder change watch (original TNXShellChangeNotify). Disabled in tests (so files created by tests do not trigger a delayed re-read).
    watch_folders: bool,
    /// The egui context the watcher thread calls to repaint (used when refresh reopens the watch).
    egui_ctx: egui::Context,
    /// Flag to stop the drive-set watcher thread (native::spawn_drive_watch).
    drive_watch_stop: Arc<AtomicBool>,
    /// When a transfer started (for lFTPTransferred's KB/s).
    ftp_started: Option<std::time::Instant>,
    ftp_progress_shown: f32,
    ftp_results: Arc<Mutex<Vec<ftp_pane::FtpResultRow>>>,
    ftp_result_snapshot: Option<ftp_pane::FtpResultSnapshot>,
    ftp_pause: Arc<AtomicBool>,
    dark: bool,
    listing_tx: Sender<Listing>,
    listing_rx: Receiver<Listing>,
    async_tx: WakeSender<AsyncResult>,
    async_rx: Receiver<AsyncResult>,
    delete_route_pending: Option<Arc<AtomicBool>>,
    delete_preparation: Option<file_commands::DeletePreparation>,
    disk_queues: [main_window::DiskQueue; 2],
    job: Option<Job>,
    /// Independent local file jobs; the primary job keeps legacy operations compatible.
    background_jobs: Vec<Job>,
    // External handlers can delegate to a single shared process. Serialize
    // their filesystem work with scheduler-managed jobs until the runner returns.
    external_copy_scope: Option<pane_chrome::FolderMutationScope>,
    next_job_serial: u64,
    destination_history_serial: u64,
    destination_history_pending: usize,
    destination_checks: std::collections::HashSet<u64>,
    destination_history_applied: u64,
    destination_history_floor: u64,
    password_request: Option<PasswordRequest>,
    conflict_all: Option<ConflictChoice>,
    text: Option<TextDocument>,
    status: String,
    /// Bounded, short-lived bottom-right in-window operation notices.
    completion_toasts: completion_toast::Notices,
    audio_preview: audio_preview::Preview,
    last_find: String,
    pending_list_find: Option<commands::PendingListFind>,
    list_find_lane: panes::ListingLane,
    started: Instant,
    frames: u64,
    clipboard: Option<(Vec<PathBuf>, bool)>,
    /// Win32 clipboard sequence when a local Ctrl+C/X was last successful.
    /// Prevent stale NDR paths being pasted after another application copies text.
    clipboard_sequence: Option<u32>,
    archive_clipboard: Option<ArchiveClipboard>,
    /// Brief, self-closing success notice after clipboard preparation.
    archive_clipboard_notice: Option<(Instant, bool)>,
    last_selection: [Vec<PathBuf>; 2],
    saved: bool,
    tool_cancel: Arc<AtomicBool>,
    lifecycle: Option<ndr::lifecycle::NativeLifecycle>,
    lifecycle_events: Option<Receiver<ndr::lifecycle::LifecycleEvent>>,
    navigation: Option<Receiver<ndr::lifecycle::NavigationRequest>>,
    /// C# _instanceMutex/_instancePipeTask: when running single-instance (UseSingleInstance), the per-user/profile mutex held and the navigation request receiver.
    instance_guard: Option<ndr::lifecycle::InstanceGuard>,
    /// Toolbar images (theme|file name -> image; None if unreadable).
    toolbar_icons: HashMap<String, Option<egui::TextureHandle>>,
    toolbar_set_textures: Option<toolbar::ToolbarSetTextures>,
    profile_load_error: bool,
    preferences_dirty: bool,
    close_when_idle: bool,
    pending_close_request: bool,
    /// While the STILL_HAVE_OPERATION question of the original FormCloseQuery (0x42a798) is showing.
    close_asking: bool,
    toolbar: ndr::commands::ToolbarConfig,
    /// Text of the toolbar quick search box (C# _toolbarQuickSearchBox). Enter turns it into a quick filter.
    toolbar_query: String,
    /// Quick search typed directly in the file list (C# _quickSearchByPane), one per panel.
    typed_search: [TypedSearch; 2],
    /// Original SetItemIndex (0x7dbdec) -> ToolTipTimer (600ms) -> ShowToolTip: this frame's cursor row name cell (panel, row, cell, displayed name text, full name text).
    name_tip: panes::NameTip,
    /// Original ShowToolTip style 3 (thumbnail): if the cursor cell's name was truncated this frame, that cell and the full name lines.
    thumb_tip: panes::ThumbTip,
    /// Where a name tooltip was drawn this frame (per panel).
    name_tip_shown: [Option<egui::Rect>; 2],
    /// Skin theme status text overlay: the current text and when it was first shown (recounted when changed).
    status_seen: Option<(String, Instant)>,
    /// When the cursor arrived on that row, per panel (start of the original tooltip timer).
    tip_since: [Option<(usize, Instant)>; 2],
    images: HashMap<views::ThumbnailKey, views::CachedThumbnail>,
    image_bytes: usize,
    thumbnail_tx: Option<mpsc::SyncSender<views::ThumbnailRequest>>,
    thumbnail_outstanding: Arc<std::sync::atomic::AtomicUsize>,
    thumbnail_visible: HashSet<views::ThumbnailKey>,
    /// C# FileVisualConverter.IconCache: a small shell icon per extension (lowercase, folder = "<DIR>"). None is remembered if unreadable.
    file_icons: HashMap<String, Option<egui::TextureHandle>>,
    file_icon_used: HashMap<String, Instant>,
    /// A transient Windows shell icon failure must not permanently hide an
    /// extension/folder icon. Limit retries to avoid querying Shell each frame.
    file_icon_failed_at: HashMap<String, Instant>,
    /// The dimmed icon of the original TNXShellImageList.Draw (0x7b8ebc) (ILD_BLEND50, blend color white): one per icon image.
    ghost_icons: HashMap<egui::TextureId, egui::TextureHandle>,
    /// The bundled skin (conf.ini) of the current theme - (theme name, skin). None if not Nexus/Classic.
    skin_cache: Option<(String, Option<ndr::styles::Skin>)>,
    /// Subfolder list opened from the skin address bar: (panel, folder, whether it is a drive list, position).
    skin_crumb_menu: Option<(usize, PathBuf, bool, egui::Pos2)>,
    /// The address bar menu was opened by a press that is not released yet (original MouseDown 0x7c9d94 opens DropDownMenu on press):
    /// its release neither closes the menu nor counts as a click on the address bar.
    skin_crumb_press: bool,
    /// Whether each extension (lowercase, no dot) has a per-file shell icon (system.per_file_icon, asked only once).
    per_file_icon_types: HashMap<String, bool>,
    per_file_icon_used: HashMap<String, Instant>,
    /// C# ShellOverlayIconCache (per path, cleared when it exceeds 512) plus the pending paths and where to send to the overlay worker thread (STA).
    overlay_icons: HashMap<PathBuf, Option<egui::TextureHandle>>,
    overlay_texture_pool: HashMap<(usize, usize, Arc<[u8]>), (egui::TextureHandle, usize)>,
    icon_pool_by_id: HashMap<egui::TextureId, (usize, usize, Arc<[u8]>)>,
    /// Local per-path shell/overlay icons may fail while Explorer is busy.
    /// Cache successes; retry failures only after a short backoff.
    overlay_icon_failed_at: HashMap<PathBuf, Instant>,
    overlay_pending: HashSet<PathBuf>,
    overlay_last_used: HashMap<PathBuf, Instant>,
    overlay_tx: Option<Sender<(PathBuf, u8)>>,
    image_requests: HashMap<views::ThumbnailKey, Arc<AtomicBool>>,
    /// Panel folder tree subfolders: (shell key, hidden folders included) -> children. Because the original miShowHiddenClick (0x4348e0) -> FUN_0048e564 changes
    /// the tree's hidden view (+0x3f8 bit 4) and rebuilds it, this is kept separately per panel hidden view.
    tree_cache: HashMap<(PathBuf, bool), Vec<ndr::shell_tree::ShellNode>>,
    tree_cache_revision: u64,
    tree_cache_fetched: HashMap<(PathBuf, bool), Instant>,
    folder_browse_cache: folder_tree_dialog::WarmTrees,
    parked_f10: Option<Box<folder_tree_dialog::FolderTreeForm>>,
    folder_tree_writer: Option<folder_tree_dialog::TreeWriter>,
    /// Desktop root of the panel folder tree (read on first paint).
    shell_desktop: Option<ndr::shell_tree::ShellNode>,
    /// The panel folder tree that has keyboard focus (that panel number). None when the list or another panel is clicked.
    tree_focus: Option<usize>,
    tree_requests: HashMap<(PathBuf, bool), u64>,
    tree_request_sequence: u64,
    msgboxes: Vec<msgbox::MsgBox>,
    msgbox_serial: u64,
    msgbox_icons: HashMap<u16, egui::TextureHandle>,
    original_dialogs: Vec<original_dialogs::OriginalDialog>,
    vault_dialog: Option<vault_window::VaultDialog>,
    /// Authenticated SQLCipher connections retained in memory between visits.
    vault_sessions: HashMap<PathBuf, ndr::vault::Vault>,
    vault_backing_check_at: Option<Instant>,
    #[cfg(feature = "winfsp-vault")]
    vault_mounts: Vec<vault_winfsp::VaultMount>,
    /// Authenticated whole-container filesystem mounts, one per unlocked .ndr.
    #[cfg(feature = "winfsp-vault")]
    vault_trees: Vec<vault_winfsp::VaultTreeMount>,
    vault_transfer: Option<vault_transfer_ui::VaultTransferJob>,
    // Only an in-app selection, never a CF_HDROP pointing at the .ndr file.
    vault_clipboard: Option<(usize, PathBuf, i64, Vec<String>, bool, u32)>,
    /// Subfolders of the address bar's chevron menu (path, whether it is a drive list) -> (path, text). Cleared when a new listing arrives.
    crumb_cache: pane_chrome::CrumbCache,
    /// The panel item being dragged, the folder row under it (panel, folder), and this frame's two panel areas.
    file_drag: Option<drag_drop::FileDrag>,
    // OLE's modal loop can consume the mouse-up before winit sees it.
    // Retire only the initiating button in the next raw input batch.
    native_drag_reset: Option<egui::PointerButton>,
    /// Items dropped from a panel drag that have not been moved yet (source panel, dragged items). When moving via the confirm box/drop menu, clears the marks in the source panel.
    pending_drag_marks: Option<(usize, Vec<PathBuf>)>,
    /// Folder rows drawn this frame (panel, row area, folder). Used to find a drop target. Cleared each frame.
    folder_rows: Vec<(usize, egui::Rect, PathBuf)>,
    /// Panel folder tree rows drawn this frame (panel, row area, folder, shell key, expandable). The original tree drop target (TNXDropFileTarget +0x36c).
    tree_drop_rows: Vec<(usize, egui::Rect, PathBuf, PathBuf, bool)>,
    /// Tree node hovered while dragging (panel, key, when hovering started). Original FUN_0048eb0c / timer +0x2f4 (1200ms) -> FUN_0048edf0 expand.
    tree_drop_hover: Option<(usize, PathBuf, Instant)>,
    /// Edge scroll timer while dragging (panel, next tick time). Original TNXDropTarget +0x74 (100ms).
    drag_scroll_tick: Option<(usize, Instant)>,
    pane_rects: [egui::Rect; 2],
    /// Drag out of the window (shell drag). Disabled in tests (does not run the real drag loop).
    allow_drag_out: bool,
    /// This window's HWND (0 if none). Used in the startup check to measure whether the launched instance became the foreground window.
    hwnd: isize,
    /// Whether it ever became the foreground window (GetForegroundWindow) during the startup check. Report's foreground.
    smoke_foreground: bool,
    smoke_folder_labels: [FolderLabelTrace; 2],
    smoke_folder_tour: Vec<serde_json::Value>,
    /// Repaint causes counted in the startup check (--smoke-seconds) (file:line -> paint count).
    smoke_repaint_causes: std::collections::BTreeMap<String, u32>,
    /// Slowest frame in the startup check (ms).
    smoke_slowest_frame_ms: f64,
    /// Number of frames in the startup check that took longer than 50ms.
    smoke_slow_frames: u32,
    smoke_initial_max_ms: f64,
    // Bounded, isolated smoke diagnostics; ordinary sessions never fill them.
    smoke_frame_samples_ms: Vec<f64>,
    smoke_before_diagnostics_ms: Vec<f64>,
    smoke_diagnostics_ms: Vec<f64>,
    smoke_listing_trace: Vec<serde_json::Value>,
    smoke_listing_painted: usize,
    smoke_partial_lists: u64,
    smoke_listing_timing: [Option<[u64; 7]>; 2],
    smoke_first_listing_ms: [Option<u64>; 2],
    smoke_partial_rows: u64,
    smoke_structural_lists: u64,
    smoke_inserted_rows: u64,
    smoke_removed_rows: u64,
    smoke_prepared_lists: u64,
    smoke_shared_preparations: u64,
    smoke_startup: serde_json::Value,
    /// When both panel listings were first fully read in the startup check (ms from start).
    smoke_loaded_ms: Option<u64>,
    /// Diagnostics ("tipwindow" sample): screen position of a separately shown tooltip window (left, top, width, height). Checks whether the window was actually created.
    smoke_tip_window: Option<[f32; 4]>,
    /// The opacity last applied to the window (0.0~1.0). Reapplied when WindowAlpha changes.
    applied_alpha: f32,
    /// Bounded short scan lane plus the existing full recursive worker.
    folder_size_queue: pane_chrome::FolderSizeQueue,
    folder_size_workers: bool,
    folder_size_owner: Option<pane_chrome::FolderWorkerOwner>,
    folder_size_helper_started: bool,
    folder_worker_stats: Arc<pane_chrome::FolderWorkerStats>,
    folder_size_shutdown: Arc<AtomicBool>,
    folder_size_purge: Arc<std::sync::atomic::AtomicU64>,
    folder_size_recent_reset: Arc<std::sync::atomic::AtomicU64>,
    folder_size_prune_at: Instant,
    folder_size_done: Vec<Receiver<()>>,
    folder_size_cache: HashMap<PathBuf, pane_chrome::FolderSizeObservation>,
    // Prior-session hints are presentation-only, including across navigation.
    folder_size_hints: HashMap<PathBuf, (u64, Instant)>,
    /// Known mutations invalidate old totals and hints until a fresh scan.
    folder_mutation_dirty: HashSet<PathBuf>,
    /// Explicit F5/refresh requests force one fresh full scan even when the
    /// notification handle still looks unchanged or a retry backoff is armed.
    folder_refresh_requested: HashSet<PathBuf>,
    /// Once the bounded mutation history can no longer identify every
    /// affected path, do not trust any prior-session hint in this session.
    folder_hint_disabled: bool,
    folder_hint_checked: HashMap<PathBuf, Instant>,
    folder_hint_pending: bool,
    folder_hint_epoch: u64,
    folder_schedule_turn: usize,
    folder_auto_busy: bool,
    /// Fetch the update feed (C# UpdateHttpClient). Swapped out in tests.
    http_get: fn(&str, usize) -> Result<ndr::update::HttpResponse, ndr::update::HttpError>,
    /// Name to place the cursor on when the refreshed listing arrives (C# FocusPaneItemByName).
    pending_focus: [Option<String>; 2],
    /// ShellExecuteExW of open-with-arguments (replaceable so tests do not launch a real program).
    shell_runner: fn(&Path, &str, &Path) -> Result<(), String>,
    /// Run a program directly and wait for the exit code (external copy program). Swapped out in tests.
    program_runner: fn(&Path, &[String], &Path) -> Result<i32, String>,
    /// Save dialog (title, initial folder, name, format, default extension). Swapped out in tests.
    save_dialog: ndr::file_dialogs::SaveFileFn,
    /// F12 shortcut window (original fShortcut), only one.
    shortcut_window: Option<shortcut_window::ShortcutWindow>,
    shortcut_map_cache: std::cell::RefCell<Option<(Option<String>, Arc<compat::ShortcutMap>)>>,
    /// Clipboard text writer (replaceable so tests never touch the user's real clipboard; C# `_setClipboardText`).
    clipboard_writer: fn(&str) -> Result<(), String>,
    /// Original miEmptyRecycleBinClick: SHEmptyRecycleBinW(window, NULL, 0) (shell confirmation dialog). Tests use a fake.
    shell_recycle_emptier: fn() -> Result<(), String>,
    /// CF_HDROP clipboard write for copy/cut (native::clipboard_files). Tests do not touch the real clipboard.
    file_clipboard: fn(&[PathBuf], bool) -> Result<(), String>,
    /// OS clipboard reads are injectable: regression tests must never consume
    /// arbitrary CF_HDROP files from the user's live Windows clipboard.
    clipboard_files_reader: fn() -> Result<(Vec<PathBuf>, bool), String>,
    /// Network share auth requests from listings received inside a pending refresh (handled by the next poll).
    auth_pending: Vec<usize>,
    navigation_auth_pending: Vec<(usize, u64, panes::LocalNavigation)>,
    /// Numpad keys received by the original shortcut table (original name, Shift). raw_input_hook pushes them and keyboard executes them.
    pending_numpad: Vec<(String, bool)>,
    /// A single keyboard command awaiting a fresh, matching local listing.
    pending_list_command: Option<keyboard::DeferredListCommand>,
    shortcut_routing: bool,
    shortcut_modifiers: Option<egui::Modifiers>,
    /// The Apps key was pressed (right-click menu of the current panel's list, the key path of the original FUN_00484e8c).
    pending_context_key: bool,
    pending_shell_menu: Option<(u64, Vec<PathBuf>)>,
    /// The folder last set via SetCurrentDirectoryW (`sync_current_directory`).
    current_directory: Option<PathBuf>,
    /// Folder select dialog (title, initial folder). Swapped out in tests.
    folder_picker: fn(&str, Option<&Path>) -> Option<PathBuf>,
    /// Original miNetwork network folder picker (SHBrowseForFolderW). Swapped out in tests.
    network_picker: fn(&str, Option<&Path>) -> Option<PathBuf>,
    /// Original TColorDialog (ChooseColorW). Takes and returns a COLORREF. Tests swap in a fake.
    color_picker: fn(u32) -> Option<u32>,
    /// Original TFontDialog (ChooseFontW): (name, points, style) -> chosen (name, points, style). Tests swap in a fake.
    font_picker: fn(&str, f32, u8) -> Option<(String, f32, u8)>,
    /// Favorites / navigation history dropdown (C# ContextMenu), only one.
    popup: Option<favorites_dialog::PopupMenu>,
    /// Unhandled Alt+letter (original TToolBar CM_DIALOGCHAR): this frame, open the menu button dropdown for that access letter.
    menu_access: Option<char>,
    /// Letters typed while a menu (menu bar dropdown / right-click menu) is open: select the item for that access letter (&X) (original Windows menu).
    menu_letter: Option<char>,
    /// Menu items that could receive a letter this frame (access letter, widget id) and the previous frame's list. If the same letter appears more than once,
    /// like a Windows menu, typing the letter repeatedly only moves the selection (focus) among those items (Enter to execute).
    menu_targets: std::cell::RefCell<Vec<(char, egui::Id)>>,
    menu_targets_seen: Vec<(char, egui::Id)>,
    /// Menu item to focus on the next paint.
    menu_focus: std::cell::Cell<Option<egui::Id>>,
    /// Download URL of the new version found by the silent update check (while the original tbNewUpdateAvailable is shown).
    update_available: Option<String>,
    update_check_pending: Option<bool>,
    update_progress: Option<main_window::UpdateProgress>,
    /// Launch the external installer after verification; testable without
    /// modifying or closing a real NDR installation.
    update_launcher: fn(&Path, &compat::Language) -> Result<(), String>,
    /// C# _lastCommandWorkingDirectory (working directory of command execution).
    last_command_directory: Option<PathBuf>,
    /// Network drives, Explorer menu, and shell verbs (swapped out in tests).
    system: tools_dialog::SystemHooks,
    /// Open dialog (title, initial folder, name, format). Swapped out in tests.
    open_dialog: ndr::file_dialogs::OpenFileFn,
    /// Device list / read / write / copy of the disk copy window (tests swap in so real devices are not touched).
    disk: disk_copy_dialog::DiskHooks,
    /// Server connection and multi-file open dialog of the remote window (swapped out in tests).
    remote_hooks: remote_window::RemoteHooks,
    /// Drive buttons (read time, (root, tooltip)).
    drive_cache: Option<(Instant, Vec<(PathBuf, String)>)>,
    /// Drive list cache of the panel list (original TNXDriveList slot, shared with the listing thread).
    drive_list: Arc<Mutex<panes::DriveListCache>>,
    listing_cache: Arc<ndr::listing_cache::ListingCache>,
    listing_lanes: [panes::ListingLane; 2],
    sort_lanes: [panes::ListingLane; 2],
    pending_sorts: [Option<panes::PendingSort>; 2],
    network_navigation_lanes: [panes::ListingLane; 2],
    entry_retire: Option<mpsc::SyncSender<Arc<Vec<Entry>>>>,
    listing_twin: Arc<panes::TwinPreparation>,
    drive_cache_pending: bool,
    drive_cache_generation: u64,
    drive_list_seen: u64,
}
mod loading_indicator;
mod startup;
pub use startup::StartupApp;

impl App {
    fn finish_startup(
        ctx: &egui::Context,
        options: Options,
        prepared: startup::PreparedStartup,
        navigation: Option<Receiver<ndr::lifecycle::NavigationRequest>>,
        instance_guard: Option<ndr::lifecycle::InstanceGuard>,
        hwnd: Option<isize>,
    ) -> Self {
        let mut app = Self::from_prepared_context(ctx, options, prepared, false);
        app.navigation = navigation;
        app.instance_guard = instance_guard;
        if let Some(hwnd) = hwnd {
            app.hwnd = hwnd;
            if let Err(error) = ndr::shell_menu::install_paste_key_hook(hwnd) {
                app.status = error;
            }
            let key = app.settings.text("ExplorerShortcutKey", "Q");
            let tray = app.settings.flag("HideWhenMinimized", false)
                && app.options.smoke_seconds.is_none();
            match ndr::lifecycle::NativeLifecycle::attach(
                hwnd,
                if app.options.smoke_seconds.is_some() {
                    None
                } else {
                    Some(&key)
                },
                tray,
            ) {
                Ok((lifecycle, events)) => {
                    if let Some(error) = lifecycle.hotkey_error() {
                        // Win+Q is often registered by Windows or by
                        // another running NDR. This optional shortcut
                        // conflict must not appear as a startup error.
                        // The lifecycle retains the failure for settings
                        // diagnostics; all file operations still work.
                        if !ndr::lifecycle::is_optional_hotkey_collision(&error) {
                            app.status = error;
                        }
                    }
                    // When a lifecycle event like a device change (WM_DEVICECHANGE) arrives, wake an idle UI too.
                    let repaint = ctx.clone();
                    let _ = lifecycle.set_wake(Box::new(move || repaint.request_repaint()));
                    app.lifecycle = Some(lifecycle);
                    app.lifecycle_events = Some(events);
                }
                Err(error) => app.status = error,
            }
        }
        // A normal startup never opens About; the successful updater
        // passes a one-shot flag. Also recognize a recent completed managed
        // update from a previous release that did not pass that flag.
        let prior_update = if app.options.smoke_seconds.is_none() {
            std::env::current_exe().ok().is_some_and(|exe| {
                ndr::update::consume_recent_update(
                    &app.profile.join("cache").join("updates"),
                    ndr::update::current_build(),
                    &exe,
                )
            })
        } else {
            false
        };
        if app.options.updated || prior_update {
            app.about_command();
        }
        // C# startup: if CheckForUpdatesOnStartup and a feed exists, check for updates (except in the startup check run).
        // The silent check of the original FUN_00441dd8 ([+0x54] == 1): no box; for a new version, only the "New update" button on the menu bar.
        // Original initial value [Operation] checkupdate=1. If there is no feed (UpdateManifestUrl), no check is done.
        if app.options.smoke_seconds.is_none()
            && app.settings.flag("CheckForUpdatesOnStartup", true)
        {
            app.start_update_check(true);
        }
        app
    }
    #[cfg(test)]
    fn from_context(ctx: &egui::Context, options: Options) -> Self {
        let profile = options.profile_directory();
        let loaded = Settings::load(&profile.join("settings.json"));
        let prepared = startup::PreparedStartup::prepare(&options, profile, loaded);
        Self::from_prepared_context(ctx, options, prepared, true)
    }

    fn from_prepared_context(
        ctx: &egui::Context,
        options: Options,
        prepared: startup::PreparedStartup,
        foreground: bool,
    ) -> Self {
        let startup::PreparedStartup {
            profile,
            settings,
            error,
            language,
            dual,
            panes_init,
            resources,
            language_pack,
            toolbar,
            list_font,
            tree_font,
            ..
        } = prepared;
        let (_, initial_style, initial_size, _) = startup::list_font_config(&settings, &language);
        let (_, tree_style, tree_size, _) = startup::tree_font_config(&settings, &language);
        let [left, right] = panes_init.map(|(tabs, tab, show_hidden)| {
            let mut pane = Pane::new(tabs[tab].clone(), show_hidden);
            pane.tabs = tabs;
            pane.tab = tab;
            pane
        });
        // The double-click interval follows the Windows setting (GetDoubleClickTime, default 500ms).
        let (double_ms, _, _) = native::double_click_metrics();
        ctx.options_mut(|o| o.input_options.max_double_click_delay = double_ms as f64 / 1000.0);
        let palette =
            system_commands::theme_palette(&settings.text("Theme", ndr::styles::DEFAULT_THEME));
        let dark = palette.dark();
        ctx.set_theme(palette.egui_theme());
        ctx.set_visuals(system_commands::palette_visuals(&palette));
        if foreground {
            set_app_fonts(ctx, None, false, 1.0, &language);
        }
        let (listing_tx, listing_rx) = mpsc::channel();
        let (async_tx, async_rx) = mpsc::channel();
        let async_tx = WakeSender {
            tx: async_tx,
            ctx: ctx.clone(),
        };
        let active = usize::from(settings.flag("StartWithRightPaneActive", false));
        let mut app = Self {
            options,
            settings,
            profile,
            language,
            language_pack,
            resources,
            panes: [left, right],
            active,
            dual,
            pane_message: None,
            show_results: false,
            list_font_name: None,
            prepared_list_font: list_font,
            tree_font_name: None,
            prepared_tree_font: tree_font,
            tree_font_size: tree_size,
            tree_font_style: tree_style,
            list_font_style: initial_style,
            window_bounds: None,
            window_maximized: None,
            list_font_size: initial_size,
            results_collapsed: false,
            favorites_button: None,
            watch_folders: !cfg!(test),
            egui_ctx: ctx.clone(),
            drive_watch_stop: Arc::new(AtomicBool::new(false)),
            ftp_started: None,
            ftp_progress_shown: 0.0,
            ftp_results: Arc::new(Mutex::new(Vec::new())),
            ftp_result_snapshot: None,
            ftp_pause: Arc::new(AtomicBool::new(false)),
            dark,
            listing_tx,
            listing_rx,
            async_tx,
            async_rx,
            delete_route_pending: None,
            delete_preparation: None,
            disk_queues: Default::default(),
            job: None,
            background_jobs: Vec::new(),
            external_copy_scope: None,
            next_job_serial: 0,
            destination_history_serial: 0,
            destination_history_pending: 0,
            destination_checks: Default::default(),
            destination_history_applied: 0,
            destination_history_floor: 0,
            password_request: None,
            conflict_all: None,
            text: None,
            status: error.clone().unwrap_or_default(),
            completion_toasts: Default::default(),
            audio_preview: Default::default(),
            last_find: String::new(),
            pending_list_find: None,
            list_find_lane: Default::default(),
            started: Instant::now(),
            frames: 0,
            clipboard: None,
            clipboard_sequence: None,
            archive_clipboard: None,
            archive_clipboard_notice: None,
            last_selection: [vec![], vec![]],
            saved: false,
            tool_cancel: Arc::new(AtomicBool::new(false)),
            lifecycle: None,
            lifecycle_events: None,
            navigation: None,
            instance_guard: None,
            toolbar_icons: HashMap::new(),
            toolbar_set_textures: None,
            profile_load_error: error.is_some(),
            preferences_dirty: true,
            close_when_idle: false,
            pending_close_request: false,
            close_asking: false,
            toolbar,
            toolbar_query: String::new(),
            typed_search: Default::default(),
            name_tip: Default::default(),
            thumb_tip: Default::default(),
            name_tip_shown: [None, None],
            status_seen: None,
            tip_since: [None, None],
            images: HashMap::new(),
            image_bytes: 0,
            thumbnail_tx: None,
            thumbnail_outstanding: Default::default(),
            thumbnail_visible: HashSet::new(),
            file_icons: HashMap::new(),
            file_icon_used: HashMap::new(),
            file_icon_failed_at: HashMap::new(),
            ghost_icons: HashMap::new(),
            skin_cache: None,
            skin_crumb_menu: None,
            skin_crumb_press: false,
            per_file_icon_types: HashMap::new(),
            per_file_icon_used: HashMap::new(),
            overlay_icons: HashMap::new(),
            overlay_texture_pool: HashMap::new(),
            icon_pool_by_id: HashMap::new(),
            overlay_icon_failed_at: HashMap::new(),
            overlay_pending: HashSet::new(),
            overlay_last_used: HashMap::new(),
            overlay_tx: None,
            image_requests: HashMap::new(),
            tree_cache: HashMap::new(),
            tree_cache_revision: 0,
            tree_cache_fetched: HashMap::new(),
            folder_browse_cache: Default::default(),
            parked_f10: None,
            folder_tree_writer: None,
            shell_desktop: None,
            tree_focus: None,
            tree_requests: HashMap::new(),
            tree_request_sequence: 0,
            msgboxes: Vec::new(),
            msgbox_serial: 0,
            msgbox_icons: HashMap::new(),
            original_dialogs: Vec::new(),
            vault_dialog: None,
            vault_sessions: HashMap::new(),
            vault_backing_check_at: None,
            #[cfg(feature = "winfsp-vault")]
            vault_mounts: Vec::new(),
            #[cfg(feature = "winfsp-vault")]
            vault_trees: Vec::new(),
            vault_transfer: None,
            vault_clipboard: None,
            crumb_cache: Default::default(),
            folder_size_queue: Arc::new((
                Mutex::new(std::collections::VecDeque::new()),
                std::sync::Condvar::new(),
                Mutex::new(HashMap::new()),
            )),
            folder_size_workers: false,
            folder_size_owner: None,
            folder_size_helper_started: false,
            folder_worker_stats: Arc::new(pane_chrome::FolderWorkerStats::default()),
            folder_size_shutdown: Arc::new(AtomicBool::new(false)),
            folder_size_purge: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            folder_size_recent_reset: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            folder_size_prune_at: Instant::now(),
            folder_size_done: Vec::new(),
            folder_size_cache: HashMap::new(),
            folder_size_hints: HashMap::new(),
            folder_mutation_dirty: HashSet::new(),
            folder_refresh_requested: HashSet::new(),
            folder_hint_disabled: false,
            folder_hint_checked: HashMap::new(),
            folder_hint_pending: false,
            folder_hint_epoch: 0,
            folder_schedule_turn: 0,
            folder_auto_busy: false,
            file_drag: None,
            native_drag_reset: None,
            pending_drag_marks: None,
            folder_rows: Vec::new(),
            tree_drop_rows: Vec::new(),
            tree_drop_hover: None,
            drag_scroll_tick: None,
            pane_rects: [egui::Rect::NOTHING; 2],
            allow_drag_out: !cfg!(test),
            hwnd: 0,
            smoke_foreground: false,
            smoke_folder_labels: Default::default(),
            smoke_folder_tour: Vec::new(),
            smoke_repaint_causes: Default::default(),
            smoke_slowest_frame_ms: 0.0,
            smoke_slow_frames: 0,
            smoke_initial_max_ms: 0.0,
            smoke_frame_samples_ms: Vec::new(),
            smoke_before_diagnostics_ms: Vec::new(),
            smoke_diagnostics_ms: Vec::new(),
            smoke_listing_trace: Vec::new(),
            smoke_listing_painted: 0,
            smoke_partial_lists: 0,
            smoke_listing_timing: [None, None],
            smoke_first_listing_ms: [None, None],
            smoke_partial_rows: 0,
            smoke_structural_lists: 0,
            smoke_inserted_rows: 0,
            smoke_removed_rows: 0,
            smoke_prepared_lists: 0,
            smoke_shared_preparations: 0,
            smoke_startup: serde_json::Value::Null,
            smoke_loaded_ms: None,
            smoke_tip_window: None,
            applied_alpha: -1.0,
            http_get: native::https_get,
            pending_focus: [None, None],
            shell_runner: native::shell_execute,
            program_runner: file_operation::run_program,
            save_dialog: ndr::file_dialogs::save_file,
            shortcut_window: None,
            shortcut_map_cache: Default::default(),
            clipboard_writer: native::clipboard_text,
            shell_recycle_emptier: if cfg!(test) {
                || Err("not in tests".into())
            } else {
                native::empty_recycle_bin_with_shell_ui
            },
            file_clipboard: if cfg!(test) {
                |_, _| Ok(())
            } else {
                native::clipboard_files
            },
            clipboard_files_reader: if cfg!(test) {
                || Ok((vec![], false))
            } else {
                native::read_clipboard_files
            },
            auth_pending: Vec::new(),
            navigation_auth_pending: Vec::new(),
            pending_numpad: Vec::new(),
            pending_list_command: None,
            shortcut_routing: false,
            shortcut_modifiers: None,
            pending_context_key: false,
            pending_shell_menu: None,
            current_directory: None,
            folder_picker: ndr::file_dialogs::browse_folder,
            network_picker: if cfg!(test) {
                |_, _| None
            } else {
                ndr::file_dialogs::browse_network
            },
            color_picker: if cfg!(test) {
                |_| None
            } else {
                native::choose_color
            },
            font_picker: if cfg!(test) {
                |_, _, _| None
            } else {
                native::choose_font
            },
            popup: None,
            menu_access: None,
            menu_letter: None,
            menu_targets: Default::default(),
            menu_targets_seen: Vec::new(),
            menu_focus: Default::default(),
            update_available: None,
            update_check_pending: None,
            update_progress: None,
            update_launcher: ndr::update::launch_update,
            last_command_directory: None,
            system: tools_dialog::SystemHooks::default(),
            open_dialog: ndr::file_dialogs::open_file,
            disk: disk_copy_dialog::DiskHooks::default(),
            remote_hooks: remote_window::RemoteHooks::default(),
            drive_cache: None,
            drive_list: Default::default(),
            listing_cache: if cfg!(test) {
                Default::default()
            } else {
                ndr::listing_cache::ListingCache::managed()
            },
            listing_lanes: Default::default(),
            sort_lanes: Default::default(),
            pending_sorts: Default::default(),
            network_navigation_lanes: Default::default(),
            entry_retire: None,
            listing_twin: Default::default(),
            drive_cache_pending: false,
            drive_cache_generation: 0,
            drive_list_seen: 0,
        };
        for pane in 0..2 {
            if foreground {
                app.refresh(pane);
            } else {
                app.refresh_after_startup(pane);
            }
        }
        if !cfg!(test) {
            let (tx, repaint) = (app.async_tx.clone(), ctx.clone());
            native::spawn_drive_watch(app.drive_watch_stop.clone(), move || {
                let _ = tx.send(AsyncResult::DrivesChanged);
                repaint.request_repaint();
            });
        }
        app
    }
    fn catalog(&self, key: &str, korean: &str, english: &str) -> String {
        self.language_pack.localized(key, korean, english)
    }

    #[cfg(test)]
    fn tr<'a>(&self, ko: &'a str, en: &'a str) -> std::borrow::Cow<'a, str> {
        if (self.language == "ko" || self.language == "en")
            && self.language_pack.code == self.language
            && let Some(text) = self.language_pack.literal_pair(ko, en)
            && text != if self.language == "ko" { ko } else { en }
        {
            return std::borrow::Cow::Owned(text.into());
        }
        if self.language == "ko" {
            std::borrow::Cow::Borrowed(ko)
        } else if self.language == "en" {
            std::borrow::Cow::Borrowed(en)
        } else {
            std::borrow::Cow::Owned(self.language_pack.translate_pair(ko, en))
        }
    }
    /// The original/C# "Use transparent menus" (UseMenuAlpha, default on): when on, dims this frame's menu layers to MENU_ALPHA.
    fn fade_menus(&self, ctx: &egui::Context) {
        fade_foreground_layers(
            ctx,
            if self.settings.flag("UseMenuAlpha", true) {
                MENU_ALPHA
            } else {
                1.0
            },
        );
    }
    /// Track window state (kept separate so it is testable). Changes nothing while minimized; updates position/size only for a normal window.
    fn track_window(
        &mut self,
        outer: Option<egui::Rect>,
        inner: Option<egui::Rect>,
        maximized: Option<bool>,
        minimized: Option<bool>,
    ) {
        if minimized == Some(true) {
            return;
        }
        if let Some(maximized) = maximized {
            self.window_maximized = Some(maximized);
        }
        if maximized == Some(false)
            && let (Some(outer), Some(_)) = (outer, inner)
        {
            // Original TForm.Width/Height, C# Window.Width/Height: the outer size including the border.
            self.window_bounds = Some((outer.min, outer.size()));
        }
    }
    fn save(&mut self) {
        let _ = self.try_save();
    }
    /// Same as save but returns the error text on failure (like a C# SettingsStore.Save exception, when the caller notifies separately).
    fn try_save(&mut self) -> Result<(), String> {
        if self.profile_load_error {
            self.status=self.catalog("NDR.UI_PAIR_E4902D82E49C38F3", "기존 설정을 읽지 못해 덮어쓰지 않았습니다. 설정 가져오기를 사용하세요.", "Existing settings could not be read and were preserved. Use Import settings to recover.");
            return Err(self.status.clone());
        }
        // C# Closing: if WindowState is Normal, WindowLeft/Top/Width/Height, and always WindowMaximized and HasWindowBounds = true.
        if let Some((position, size)) = self.window_bounds {
            for (key, value) in [
                ("WindowLeft", position.x),
                ("WindowTop", position.y),
                ("WindowWidth", size.x),
                ("WindowHeight", size.y),
            ] {
                self.settings
                    .values
                    .insert(key.into(), serde_json::json!(value.round()));
            }
        }
        if let Some(maximized) = self.window_maximized {
            self.settings.set_flag("WindowMaximized", maximized);
            self.settings.set_flag("HasWindowBounds", true);
        }
        for (i, name) in ["Left", "Right"].into_iter().enumerate() {
            if self.panes[i].archive.is_none() {
                // Network sessions (including pending logins) are process
                // resources, not restorable local paths. Never persist a
                // session identifier or connection credentials in tab history.
                let (path, tabs, selected) = self.panes[i].persisted_local_tabs();
                self.settings.set_text(&format!("{name}Path"), path);
                self.settings.set_strings(&format!("{name}Tabs"), tabs);
                self.settings
                    .values
                    .insert(format!("Selected{name}Tab"), serde_json::json!(selected));
            }
            self.settings
                .set_flag(&format!("{name}ShowHiddenFiles"), self.panes[i].show_hidden);
        }
        self.settings.set_text("Language", &self.language);
        // Theme and operating-system appearance are independent.
        self.settings.set_flag("DualPaneMode", self.dual);
        let any_tree = self.settings.flag("ShowLeftFolderTree", false)
            || self.settings.flag("ShowRightFolderTree", false);
        self.settings.set_flag("ShowFolderTree", any_tree);
        match self.settings.save(&self.profile.join("settings.json")) {
            Ok(()) => {
                self.saved = true;
                Ok(())
            }
            Err(e) => {
                self.status = e.clone();
                Err(e)
            }
        }
    }
    /// Original FormCloseQuery (0x42a798): if an operation is in progress, MessageBoxW(STILL_HAVE_OPERATION, TITLE_INFO,
    /// MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_TASKMODAL). Yes stops the operation and closes once finished. No does not close.
    pub(super) fn confirm_close_while_working(&mut self) {
        if self.close_when_idle || self.close_asking {
            return;
        }
        self.close_asking = true;
        let title = self
            .language_pack
            .text("RES.TITLE_INFO", "nexusfile Information");
        let text = self.language_pack.text("RES.STILL_HAVE_OPERATION", "There is an working operation.\nDo you really want to quit this operation and close the program?");
        self.system_box(&title, &text, 0x2124, |app, answer, _| {
            app.close_asking = false;
            if answer == ndr::msgbox::IDYES {
                app.close_when_idle = true;
                app.cancel_delete_preparation();
                if let Some(job) = &app.job {
                    job.cancel.store(true, Ordering::Relaxed);
                }
                for job in &app.background_jobs {
                    job.cancel.store(true, Ordering::Relaxed);
                }
            }
        });
    }
    fn prune_remote_browse_caches(&self, now: Instant) {
        // Parked connections own their own browse LRU. Retire expired
        // snapshots even while the visible pane is local or another server.
        for pane in &self.panes {
            let parked = pane
                .remote_tabs
                .values()
                .filter_map(|tab| match &tab.state {
                    ftp_pane::RemoteTabState::Parked { remote, .. } => Some(remote),
                    _ => None,
                });
            for remote in pane.remote.iter().chain(parked) {
                if let Ok(mut fs) = remote.fs.try_lock() {
                    fs.prune_browse_cache(now);
                }
            }
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        self.poll_parked_f10(ctx);
        if !self.folder_browse_cache.is_empty() {
            // Access/insert already prune synchronously; closed warm trees
            // need only the same 30-second idle maintenance as other caches.
            ctx.request_repaint_after(
                Duration::from_secs(30).saturating_sub(self.folder_size_prune_at.elapsed()),
            );
        }
        // Observe a newly-started foreground job before consuming its
        // completion event, even for very short copy/move operations.
        self.sync_folder_size_activity();
        if self.folder_size_prune_at.elapsed() >= Duration::from_secs(30) {
            self.prune_folder_observations();
            self.prune_closed_tree_cache();
            self.folder_browse_cache.prune();
            // Drop expired browse snapshots during idle maintenance without
            // waiting on a connection performing network I/O.
            let now = Instant::now();
            self.prune_remote_browse_caches(now);
            if self.skin_crumb_menu.is_none() && !egui::Popup::is_any_open(ctx) {
                self.crumb_cache.prune_idle(now);
            }
            self.folder_size_prune_at = now;
        }
        if !self.folder_size_cache.is_empty()
            || !self.tree_cache.is_empty()
            || !self.crumb_cache.is_empty()
            || ndr::folder_index::shared().has_retained_snapshots()
            || self
                .panes
                .iter()
                .any(|pane| pane.remote.is_some() || !pane.remote_tabs.is_empty())
        {
            ctx.request_repaint_after(
                Duration::from_secs(30).saturating_sub(self.folder_size_prune_at.elapsed()),
            );
        }
        let mut auth_panes = std::mem::take(&mut self.auth_pending);
        // A heavy directory copy can trigger bursts of watcher/listing
        // notifications. Keep the UI frame bounded instead of applying all
        // queued filesystem changes before handling pointer input.
        let mut applied = 0;
        while applied < 16 {
            let Ok(listing) = self.listing_rx.try_recv() else {
                break;
            };
            self.apply_listing(listing, &mut auth_panes);
            applied += 1;
        }
        if applied == 16 {
            ctx.request_repaint();
        }
        self.after_listings(auth_panes, ctx);
        self.poll_list_find(ctx);
        self.poll_large_sorts(ctx);
        // A slow provider may complete after the ordinary directory rows.
        // Reconcile only the drive suffix after pending results settle.
        if !cfg!(test) && self.panes.iter().all(|p| !p.loading) {
            if let Some((revision, items)) =
                panes::DriveListCache::update_since(&self.drive_list, self.drive_list_seen)
            {
                self.drive_list_seen = revision;
                self.update_destination_drives(&items);
                self.update_folder_tree_drives(&items);
                if self.settings.flag("ShowDriveList", true) {
                    for index in 0..self.panes.len() {
                        if self.panes[index].remote.is_none()
                            && self.panes[index].archive.is_none()
                            && self.panes[index].vault.is_none()
                            && !self.panes[index].search_results
                        {
                            if self.apply_drive_snapshot(index, &items) {
                                if self.settings.flag("ShowFolderDiskInfoBar", true) {
                                    self.update_disk_capacity(index);
                                }
                            } else {
                                // Recover only an inconsistent or failed view.
                                let typed = std::mem::take(&mut self.typed_search[index]);
                                self.refresh_after_folder_change(index);
                                self.typed_search[index] = typed;
                            }
                        }
                    }
                }
            }
        }
        self.listing_twin
            .retire_ready(self.panes.iter().all(|p| !p.loading));
        self.update_folder_watches(ctx);
    }

    /// Original FUN_00486694 (location changed): for a local folder, TNXShellChangeNotify.SetFolder(that folder)/SetActive(1); for archive/FTP/My PC, SetActive(0).
    /// After the bounded debounce, reread the same folder.
    fn update_folder_watches(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        for index in 0..self.panes.len() {
            let wanted = self.watch_wanted(index);
            let watching = wanted.is_some();
            if self.panes[index].watch.as_ref().map(|(p, _)| p.as_path()) != wanted {
                let owned = wanted.map(Path::to_path_buf);
                self.arm_folder_watch(index, owned, ctx);
            }
            if let Some((due, _)) = self.panes[index].change_due {
                if due <= now {
                    if self.panes[index].loading {
                        self.panes[index].change_due =
                            Some((now + FOLDER_CHANGE_BUSY_RETRY, FOLDER_CHANGE_RESTART_LIMIT));
                        ctx.request_repaint_after(FOLDER_CHANGE_BUSY_RETRY);
                    } else {
                        self.panes[index].change_due = None;
                        // When re-reading due to a change notification, preserve the typed quick-search text (the original FUN_00487ce8 does not touch the search text).
                        let typed = std::mem::take(&mut self.typed_search[index]);
                        self.refresh_after_folder_change(index);
                        self.typed_search[index] = typed;
                    }
                } else {
                    ctx.request_repaint_after(due - now);
                }
            } else if watching && !self.folder_auto_busy {
                // A write through another hard-link name need not notify
                // this directory. Only panes with observed links poll.
                if let Some(due) = self.panes[index].link_recheck {
                    if due <= now && !self.panes[index].loading {
                        self.panes[index].link_recheck = Some(now + Duration::from_secs(5));
                        let typed = std::mem::take(&mut self.typed_search[index]);
                        self.refresh_after_folder_change(index);
                        self.typed_search[index] = typed;
                    } else if !self.panes[index].loading {
                        ctx.request_repaint_after(due.saturating_duration_since(now));
                    }
                }
            }
        }
    }

    /// Folder to watch: if watching is on and it is a local folder (not archive/FTP/My PC), that folder.
    fn watch_wanted(&self, index: usize) -> Option<&Path> {
        let pane = &self.panes[index];
        (self.watch_folders
            && !pane.search_results
            && pane.vault.is_none()
            && pane.archive.is_none()
            && pane.remote.is_none()
            && !panes::is_drives(&pane.path))
        .then_some(pane.path.as_path())
    }

    /// Stop the current watch (original FreeThread) and, if `wanted` exists, open a new watcher thread (original ResetThread -> FindFirstChangeNotificationW).
    /// A new watch only reports changes after it is opened. Pending changes (change_due) are also discarded (original Clear).
    pub(super) fn arm_folder_watch(
        &mut self,
        index: usize,
        wanted: Option<PathBuf>,
        ctx: &egui::Context,
    ) {
        let other = 1 - index;
        if let Some((_, stop)) = self.panes[index].watch.take() {
            // A same-directory WSL watcher can be shared by both panes.
            // Cancel only after its final subscriber navigates away.
            if !self.panes[other]
                .watch
                .as_ref()
                .is_some_and(|(_, current)| Arc::ptr_eq(current, &stop))
            {
                stop.cancel();
            }
        }
        self.panes[index].change_due = None;
        if let Some(path) = wanted {
            if fsops::is_wsl_unc(&path) && self.watch_wanted(other) == Some(path.as_path()) {
                if let Some((_, stop)) =
                    self.panes[other].watch.as_ref().filter(|(p, _)| p == &path)
                {
                    self.panes[index].watch = Some((path, stop.clone()));
                    return;
                }
            }
            let stop = Arc::new(native::FolderWatchStop::new());
            let (tx, watched, repaint, token) = (
                self.async_tx.clone(),
                path.clone(),
                ctx.clone(),
                stop.clone(),
            );
            let queued = Arc::new(AtomicBool::new(false));
            native::spawn_folder_watch(path.clone(), stop.clone(), move || {
                if !queued.swap(true, Ordering::AcqRel)
                    && tx
                        .send(AsyncResult::FolderChanged {
                            pane: index,
                            path: watched.clone(),
                            watch: token.clone(),
                            queued: queued.clone(),
                        })
                        .is_ok()
                {
                    repaint.request_repaint();
                }
            });
            self.panes[index].watch = Some((path, stop));
        }
    }

    /// Keep the original coalescing semantics, but use the shorter bounded delay.
    /// Notifications from a stopped old watch (the one before the new watch opened on re-read) are discarded.
    pub(super) fn folder_changed(
        &mut self,
        index: usize,
        path: &Path,
        watch: &Arc<native::FolderWatchStop>,
    ) {
        if index >= self.panes.len() {
            return;
        }
        let now = Instant::now();
        // A WSL notification is associated with the shared token, not with
        // the pane which originally started the worker. Stale tokens cannot
        // wake a pane that navigated or reopened the directory.
        let shared = fsops::is_wsl_unc(path);
        for (i, pane) in self.panes.iter_mut().enumerate() {
            if (shared || i == index)
                && pane
                    .watch
                    .as_ref()
                    .is_some_and(|(p, current)| p == path && Arc::ptr_eq(current, watch))
            {
                pane.change_due = folder_change_due(now, pane.change_due);
            }
        }
    }
    /// Puts one result of the listing thread into the pane (shared by poll and the waiting refresh, like the original).
    fn retire_ordinary_listing(&mut self, old: Arc<Vec<Entry>>) {
        if old.len() < 4096 || Arc::strong_count(&old) != 1 {
            return;
        }
        if self.entry_retire.is_none() {
            let (tx, rx) = mpsc::sync_channel::<Arc<Vec<Entry>>>(1);
            if thread::Builder::new()
                .name("ndr-entry-retire".into())
                .spawn(move || {
                    for entries in rx {
                        drop(entries);
                    }
                })
                .is_err()
            {
                return;
            }
            self.entry_retire = Some(tx);
        }
        if let Err(error) = self.entry_retire.as_ref().unwrap().try_send(old) {
            if matches!(error, mpsc::TrySendError::Disconnected(_)) {
                self.entry_retire = None;
            }
            drop(error);
        }
    }
    fn share_verified_local_entries(&mut self, index: usize) {
        let (left, right) = self.panes.split_at_mut(1);
        let (pane, other) = if index == 0 {
            (&mut left[0], &right[0])
        } else {
            (&mut right[0], &left[0])
        };
        let ordinary = |p: &Pane| {
            !p.loading
                && p.error.is_none()
                && p.remote.is_none()
                && p.archive.is_none()
                && p.vault.is_none()
                && !panes::is_drives(&p.path)
                && p.entry_share_revision == Some(p.thumb_content_revision)
        };
        if !ordinary(pane) || !ordinary(other) || pane.path.as_os_str() != other.path.as_os_str() {
            return;
        }
        if pane.entries.len() < 4096
            || Arc::ptr_eq(&pane.entries.0, &other.entries.0)
            || !pane.entries.exact_eq(&other.entries)
        {
            return;
        }
        // The cache's 100k-row bound is unrelated to exact equality of
        // two already-materialized local snapshots. Retire the duplicate
        // vector off the UI thread, with one bounded retirement slot.
        if self.entry_retire.is_none() {
            let (tx, rx) = mpsc::sync_channel::<Arc<Vec<Entry>>>(1);
            if thread::Builder::new()
                .name("ndr-entry-retire".into())
                .spawn(move || {
                    for entries in rx {
                        drop(entries);
                    }
                })
                .is_err()
            {
                return;
            }
            self.entry_retire = Some(tx);
        }
        let old = std::mem::replace(&mut pane.entries.0, other.entries.0.clone());
        match self.entry_retire.as_ref().unwrap().try_send(old) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(old)) => pane.entries.0 = old,
            Err(mpsc::TrySendError::Disconnected(old)) => {
                pane.entries.0 = old;
                self.entry_retire = None;
            }
        }
    }
    fn apply_listing(&mut self, listing: Listing, auth_panes: &mut Vec<usize>) {
        if self.panes[listing.pane].generation != listing.generation {
            return;
        }
        let applying = Instant::now();
        let index = listing.pane;
        let timing = listing.timing_us;
        if let Some(mut request) = self.panes[index].pending_local_navigation.take() {
            // Never change the committed location until enumeration succeeds.
            if !request.matches_pane(&self.panes[index]) {
                self.panes[index].loading = false;
                return;
            }
            if let Err(error) = &listing.result {
                self.panes[index].loading = false;
                self.panes[index].address = self.panes[index].path.to_string_lossy().into_owned();
                if request.fallback_for_missing(error) {
                    self.retry_local_navigation(index, request);
                } else if request.may_prompt_credentials(error) {
                    self.navigation_auth_pending
                        .push((index, listing.generation, request));
                } else {
                    self.local_navigation_failed(&request.target, error);
                    if self.panes[index].deferred_refresh {
                        self.panes[index].deferred_refresh = false;
                        self.refresh(index);
                    }
                }
                return;
            }
            if listing.prepared.as_ref().is_some_and(|prepared| {
                prepared.plan != panes::LocalListingPlan::capture(self, index)
            }) {
                self.retry_local_navigation(index, request);
                return;
            }
            self.commit_local_navigation(index, request);
            if self.panes[index].deferred_refresh {
                self.panes[index].deferred_refresh = false;
                self.refresh(index);
                return;
            }
        }
        if let Ok(entries) = listing.result.as_ref() {
            let pane = &self.panes[index];
            let rows = if listing.partial.is_some() {
                &pane.entries
            } else {
                entries
            };
            let discover = listing.cache_revision.is_some()
                && rows.len() <= ndr::listing_cache::ALIAS_FULL_AUDIT_ROWS + 1
                && rows
                    .iter()
                    .any(|e| !e.is_dir && !e.drive && e.attributes & 0x400 == 0);
            // A large cached listing gets a sparse full audit, not a
            // 12-second full enumeration. The 30s cache age ensures an
            // authoritative read after that deadline.
            let interval = if listing.hardlinks {
                Some(5)
            } else if discover {
                Some(if rows.len() <= ndr::listing_cache::ALIAS_AUDIT_ROWS + 1 {
                    12
                } else {
                    120
                })
            } else {
                None
            };
            self.panes[index].link_recheck =
                interval.map(|seconds| Instant::now() + Duration::from_secs(seconds));
        } else {
            self.panes[index].link_recheck = None;
        }
        if listing.partial.is_some() {
            if let Some(local) = listing.folder_auto_volume {
                self.panes[index].folder_auto_volume = Some(local);
            }
            // Any ambiguity initiates a full enumeration inside this helper.
            if self.try_apply_partial_listing(listing) {
                self.crumb_cache.clear();
                self.record_listing_timing(index, timing, applying);
            }
            return;
        }
        self.panes[listing.pane].local_snapshot = None;
        if listing.prepared.as_ref().is_some_and(|prepared| {
            prepared.plan != panes::LocalListingPlan::capture(self, listing.pane)
        }) {
            // The original received order matters for "None" and stable
            // ties. Never re-sort a stale worker ordering after an option
            // changed; obtain a fresh listing with the new snapshot.
            self.refresh_after_startup(listing.pane);
            return;
        }
        let mut prepared = listing.prepared;
        // A failed archive open previously left the pane in archive mode with
        // stale rows and a red error above them. It could appear trapped: no
        // archive parent row existed and opening entries kept failing. Return
        // to the containing folder, focus the failed archive, and preserve the
        // diagnostic in the status bar instead.
        if let (Some(location), Err(error)) = (&self.panes[listing.pane].archive, &listing.result) {
            let archive = location.file.clone();
            let template = self.catalog(
                "NDR.UI_ARCHIVE_REOPEN_FAILED",
                "압축파일을 열지 못해 이전 폴더로 돌아왔습니다: %s (%s)",
                "Could not open archive; returned to the containing folder: %s (%s)",
            );
            let message = ndr::markup::substitute(&template, &[&archive.to_string_lossy(), error]);
            let parent = archive
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.panes[listing.pane].path.clone());
            self.panes[listing.pane].archive = None;
            self.panes[listing.pane].error = None;
            self.pending_focus[listing.pane] = archive
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
            self.navigate(listing.pane, parent, false);
            self.status = message;
            return;
        }
        if listing.skipped_device_names > 0 {
            let template = self.catalog("NDR.UI_ARCHIVE_DEVICES_HIDDEN", "Windows 예약 장치명 항목 %d개를 숨겼습니다. 나머지 파일은 탐색·복사할 수 있습니다. 원본 압축파일은 변경되지 않습니다.", "%d Windows reserved-device archive entries hidden; remaining files can be browsed/copied. Original archive unchanged.");
            self.status =
                ndr::markup::substitute(&template, &[&listing.skipped_device_names.to_string()]);
        }
        let skin = true;
        {
            let pane = &mut self.panes[listing.pane];
            if pane.generation != listing.generation {
                return;
            }
            pane.loading = false;
            let retire_old = pane.entry_share_revision == Some(pane.thumb_content_revision)
                && pane.vault.is_none();
            pane.entry_share_revision = None;
            self.crumb_cache.clear();
            let pane = &mut self.panes[listing.pane];
            // The original refresh (FUN_00487ce8, mostly called with (1, 1) after refreshes and operations) keeps, when rereading the same folder, the marks (CopySelection ->
            // RestoreSelection, by name), counted folder sizes (+0x20/+0x24/+0x60 of kind-1 items with +0x68 restored by name), and the top position
            // (SetScrollTop); when the cursor name is gone it uses the old index (the last item before the drives when beyond the list). Cut marks (+100)
            // disappear because the items are new. C# RefreshPaneAsync clears everything, so only the skin theme does this.
            // A failed same-location relist keeps the existing rows. Keep
            // their last displayed totals too, not just successful relists.
            let kept = (skin
                && !pane.search_results
                && pane.listed.as_deref() == Some(location_key(pane).as_str()))
            .then(|| {
                let marks: Vec<String> = pane
                    .selected
                    .iter()
                    .filter_map(|row| pane.entries.get(row))
                    .filter(|e| !e.drive && !e.is_parent())
                    .map(|e| e.name.clone())
                    .collect();
                (
                    marks,
                    pane.first_column,
                    pane.cursor,
                    self.pending_focus[listing.pane].is_some(),
                )
            });
            pane.summary = None;
            if kept.is_none() && listing.result.is_ok() {
                pane.cancel_manual_folder_jobs();
                pane.cancel_automatic_folder_jobs();
                pane.folder_auto_paths.clear();
                pane.folder_auto_volume = None;
                pane.folder_sizes.clear();
                pane.folder_bytes.clear();
                pane.folder_hint_bytes.clear();
            }
            pane.cut_marks.clear();
            pane.disk = None;
            match listing.result {
                Ok(mut entries) => {
                    // A SQLCipher container is a folder inside NDR, never an
                    // exposed document. Its on-disk .ndr file remains intact.
                    if prepared.is_none() && pane.archive.is_none() && pane.remote.is_none() {
                        for entry in &mut entries {
                            if !entry.is_dir
                                && !entry.drive
                                && entry
                                    .path
                                    .extension()
                                    .is_some_and(|ext| ext.eq_ignore_ascii_case("ndr"))
                            {
                                entry.is_dir = true;
                                entry.attributes |= 0x10;
                                entry.name = entry
                                    .path
                                    .file_stem()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .into_owned();
                            }
                        }
                    }
                    // Original refresh (FUN_00487ce8): rereading the same folder keeps the cursor on the item with the same name (after copying to the other pane and so on).
                    let location = location_key(pane);
                    if !pane.search_results
                        && pane.listed.as_deref() == Some(location.as_str())
                        && self.pending_focus[listing.pane].is_none()
                    {
                        self.pending_focus[listing.pane] =
                            pane.entries.get(pane.cursor).map(|e| e.name.clone());
                    }
                    pane.search_results = false;
                    pane.listed = Some(location);
                    // An archive subfolder listing carries its own ".." with the current folder's time (panes.rs); keep that time.
                    let listed_parent_time = pane
                        .archive
                        .as_ref()
                        .and_then(|_| entries.iter().find(|e| e.is_parent()).map(|e| e.modified));
                    if prepared.is_none() && !pane.filter.is_empty() {
                        // The original list mask (FUN_00459588) applies to files only: folders stay listed (seen in the running original with "*.txt").
                        // Previously folders whose names did not match were hidden.
                        let filter = ndr::parity::CompiledFilter::new(&pane.filter);
                        entries.retain(|e| e.drive || e.is_dir || filter.matches(&e.name));
                    }
                    // Original GetList (0x45a34c), archive listing (0x45ecd0), SFTP listing (0x45bb0c), C# ListLocal: ".." first unless at a root.
                    if prepared.is_none() {
                        if let Some(mut parent) = parent_item_for(pane) {
                            if let Some(modified) = listed_parent_time {
                                parent.modified = modified;
                            }
                            entries.retain(|e| !e.is_parent());
                            entries.insert(0, parent);
                        }
                    }
                    if kept.is_some() && !pane.folder_auto_paths.is_empty() {
                        // The root's own metadata can change without a
                        // recursive notification (rename/replacement). Drop
                        // only the deadline, not the displayed last value.
                        let old: HashMap<&ndr::fsops::EntryPath, _> = pane
                            .entries
                            .iter()
                            .filter(|e| {
                                e.is_dir
                                    && pane.folder_auto_paths.contains(e.path.as_path().as_ref())
                            })
                            .map(|e| (&e.path, (e.attributes, e.modified)))
                            .collect();
                        for e in &entries {
                            if old
                                .get(&e.path)
                                .is_some_and(|v| *v != (e.attributes, e.modified))
                            {
                                if !pane.folder_auto_backoff.contains(e.path.as_path().as_ref()) {
                                    pane.folder_auto_times.remove(e.path.as_path().as_ref());
                                }
                                self.folder_size_hints.remove(e.path.as_path().as_ref());
                                self.folder_hint_checked.remove(e.path.as_path().as_ref());
                                self.folder_hint_epoch = self.folder_hint_epoch.wrapping_add(1);
                                if let Some(observation) =
                                    self.folder_size_cache.get_mut(e.path.as_path().as_ref())
                                {
                                    observation.invalidate_verification();
                                }
                            }
                        }
                    }
                    let retired = std::mem::replace(&mut pane.entries, entries.into());
                    pane.folder_auto_volume = listing.folder_auto_volume;
                    pane.first_column = 0;
                    pane.shift_anchor = None;
                    pane.descriptions = listing.descriptions;
                    pane.drive_infos = listing.drive_infos;
                    pane.cursor = 0;
                    pane.selected.clear();
                    pane.error = None;
                    pane.auth_prompted = false;
                    if retire_old {
                        self.retire_ordinary_listing(retired.0);
                    }
                }
                Err(e) => {
                    pane.error = Some(e);
                    if pane.archive.is_none()
                        && pane.path.to_string_lossy().starts_with("\\\\")
                        && !pane.auth_prompted
                    {
                        pane.auth_prompted = true;
                        auth_panes.push(listing.pane);
                    }
                }
            }
            if let Some(prepared) = prepared.take() {
                let pane = &mut self.panes[listing.pane];
                pane.advance_listing_revision();
                pane.entry_share_revision = Some(pane.thumb_content_revision);
                pane.view = prepared.view;
                pane.summary = Some(prepared.summary);
                pane.prepared_field_max = prepared
                    .field
                    .map(|(plan, fm)| (pane.thumb_content_revision, plan, fm));
                if let Some(revision) = listing
                    .cache_revision
                    .filter(|_| pane.prepared_field_max.is_some())
                {
                    pane.local_snapshot = Some(panes::DisplayedSnapshot {
                        revision,
                        content_revision: pane.thumb_content_revision,
                        plan: prepared.plan,
                        day: prepared.day,
                    });
                }
                self.smoke_prepared_lists += 1;
                self.smoke_shared_preparations += u64::from(prepared.shared);
            } else {
                self.sort_pane(listing.pane);
            }
            self.share_verified_local_entries(listing.pane);
            let pane = &mut self.panes[listing.pane];
            // A new list starts at the top after sorting (sort_pane follows the cursor item, so set it again).
            pane.cursor = 0;
            if self.settings.flag("ShowFolderDiskInfoBar", true) {
                self.update_disk_capacity(listing.pane);
            }
            let pane = &mut self.panes[listing.pane];
            let mut focused = false;
            // When rereading the same location with no chosen name (original FUN_00487ce8 param_2, empty param_4), the original does SetItemIndex then
            // SetScrollTop (old position): Details and Thumbnails keep the old position, only column-flowing lists do AdjustPage + SetItemIndex.
            let restore_top = kept.as_ref().is_some_and(|k| !k.3);
            if let Some(name) = self.pending_focus[listing.pane].take() {
                if let Some(row) = pane
                    .entries
                    .iter()
                    .position(|e| ndr::names::equals_ignore_case(&e.name, &name))
                {
                    pane.cursor = row;
                    pane.selected.clear();
                    // Original FUN_00486694 -> SetItemIndex: scrolls the cursor item into view (that page when paging). Fixed: previously it stayed on the first page.
                    pane.reveal = !restore_top;
                    focused = true;
                }
            }
            // New location: the original always does SetItemIndex (0 or the chosen name), so that item is visible. Fixed: in Details the previous folder's vertical position
            // remained and the first item could be hidden. (The original first does AdjustPage with the previous folder's cursor index, but that side effect makes the screen
            // depend on the previous folder, so it was not ported.)
            if kept.is_none() {
                pane.reveal = true;
            }
            if let Some((marks, first_column, old_cursor, explicit)) = kept {
                if !focused && !explicit && !pane.entries.is_empty() {
                    let drives = pane.entries.iter().filter(|e| e.drive).count();
                    pane.cursor = if old_cursor < pane.entries.len() {
                        old_cursor
                    } else {
                        (pane.entries.len() - drives).saturating_sub(1)
                    };
                }
                // The original FileListChanged -> FixSelection selects the
                // first matching new row for each marked name, ignoring case.
                // For many marks, do ONE pass over the list using ordinal
                // Windows comparisons instead of O(N * M) linear searches.
                if marks.len() >= 8 {
                    let eligible = pane
                        .entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| !e.drive && !e.is_parent())
                        .map(|(index, e)| (index, e.name.as_str()));
                    pane.selected
                        .extend(ndr::names::restore_marked_rows(eligible, &marks));
                } else {
                    // Avoid building a search tree for small, common
                    // selections where the simple linear scan is cheaper.
                    for name in &marks {
                        if let Some(row) = pane.entries.iter().position(|e| {
                            !e.drive
                                && !e.is_parent()
                                && ndr::names::equals_ignore_case(&e.name, name)
                        }) {
                            pane.selected.insert(row);
                        }
                    }
                }
                // Keep automatic scans and deadlines only for rows that
                // still exist, even if a relist completed while a scan ran.
                // Do not remove observations just because a filter or the
                // other pane temporarily hides the same directory.
                let directories: std::collections::HashMap<PathBuf, bool> =
                    if pane.folder_sizes.is_empty()
                        && pane.folder_auto_paths.is_empty()
                        && pane.folder_manual_pending.is_empty()
                    {
                        HashMap::new()
                    } else {
                        pane.entries
                            .iter()
                            .filter(|e| e.is_dir && !e.is_parent())
                            .map(|e| {
                                (
                                    e.path.to_path_buf(),
                                    !e.drive && e.attributes & 0x410 == 0x10,
                                )
                            })
                            .collect()
                    };
                for path in &pane.folder_auto_paths {
                    if directories.get(path.as_path()) != Some(&true) {
                        if let Some(observation) = self.folder_size_cache.get_mut(path) {
                            observation.invalidate_verification();
                        }
                    }
                }
                pane.folder_sizes.retain(|path, _| {
                    !pane.folder_auto_paths.contains(path)
                        || directories.get(path.as_path()) == Some(&true)
                });
                pane.folder_auto_pending.retain(|path, token| {
                    let keep = directories.get(path.as_path()) == Some(&true);
                    if !keep {
                        token.store(true, Ordering::Relaxed);
                    }
                    keep
                });
                pane.folder_auto_paths
                    .retain(|path| directories.get(path.as_path()) == Some(&true));
                pane.folder_auto_times
                    .retain(|path, _| pane.folder_auto_paths.contains(path));
                pane.folder_auto_backoff
                    .retain(|path| pane.folder_auto_times.contains_key(path));
                pane.folder_auto_visible
                    .retain(|path| directories.get(path.as_path()) == Some(&true));
                pane.folder_manual_pending.retain(|path, token| {
                    let keep = directories.contains_key(path.as_path());
                    if !keep {
                        token.store(true, Ordering::Relaxed);
                    }
                    keep
                });
                pane.folder_sizes
                    .retain(|path, _| directories.contains_key(path.as_path()));
                pane.folder_bytes
                    .retain(|path, _| pane.folder_sizes.contains_key(path));
                pane.folder_hint_bytes.retain(|path, _| {
                    pane.folder_sizes.contains_key(path) && !pane.folder_bytes.contains_key(path)
                });

                pane.first_column = first_column;
                // Original FileListChanged (0x7d79c8) -> AdjustPage (old cursor index, clamped to the list length), then FUN_00487ce8 does SetItemIndex.
                // Details and Thumbnails then restore SetScrollTop (old position), so only column-flowing lists change position (second value of adjust).
                if !pane.entries.is_empty() {
                    pane.adjust = Some((old_cursor.min(pane.entries.len() - 1), true));
                }
            }
            if pane.error.is_none() {
                // A replacement listing ends the previous pointer range.
                // Anchor the next Shift click to the restored cursor, not
                // an index from a larger folder or the previous row order.
                pane.anchor = pane.cursor;
                pane.range_drag = None;
            }
        }
        if self.panes[index].error.is_none() {
            self.record_listing_timing(index, timing, applying);
        }
    }
    fn record_listing_timing(&mut self, index: usize, timing: [u64; 6], applying: Instant) {
        self.smoke_listing_timing[index] = Some([
            timing[0],
            timing[1],
            timing[2],
            timing[3],
            timing[4],
            timing[5],
            applying.elapsed().as_micros() as u64,
        ]);
        if self.options.smoke_seconds.is_some()
            && self.options.report.is_some()
            && self.smoke_listing_trace.len() < 256
        {
            let unix_us = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros() as u64;
            let pane = &self.panes[index];
            self.smoke_listing_trace
                .push(serde_json::json!({"pane":index,"frame":self.frames,
                "count":pane.entries.len()-pane.drive_count(),"applyUnixUs":unix_us}));
        }
        if self.smoke_first_listing_ms[index].is_none() {
            self.smoke_first_listing_ms[index] = Some(self.started.elapsed().as_millis() as u64);
        }
    }
    /// Work after the list is put in (network share authentication etc.). Called by poll.
    fn after_listings(&mut self, auth_panes: Vec<usize>, ctx: &egui::Context) {
        for (index, generation, mut request) in std::mem::take(&mut self.navigation_auth_pending) {
            if self.panes[index].generation != generation
                || !request.matches_pane(&self.panes[index])
            {
                continue;
            }
            match (self.system.connect_share)(&request.target.to_string_lossy()) {
                0 => {
                    request.allow_auth = false;
                    self.retry_local_navigation(index, request);
                }
                1223 => {}
                code => {
                    self.local_navigation_failed(
                        &request.target,
                        &std::io::Error::from_raw_os_error(code as i32).to_string(),
                    );
                    if self.panes[index].deferred_refresh {
                        self.panes[index].deferred_refresh = false;
                        self.refresh(index);
                    }
                }
            }
        }
        // C# RefreshPaneAsync(allowNetworkAuthPrompt): when a UNC listing fails on credentials, the connect window -> one more read on success, a "network connection" warning on failure.
        for index in auth_panes {
            let path = self.panes[index].path.clone();
            let code = (self.system.network_path_error)(&path);
            if !matches!(code, 5 | 65 | 86 | 1326) {
                continue;
            }
            match (self.system.connect_share)(&path.to_string_lossy()) {
                0 => self.refresh(index),
                1223 => {}
                connection => {
                    let message = native::win32_message(connection);
                    let text = self
                        .catalog(
                            "NDR.NET_SHARE_AUTH_ERROR",
                            "네트워크 공유 인증에 실패했습니다. Windows 오류 {0}: {1}",
                            "Network share authentication failed. Windows error {0}: {1}",
                        )
                        .replace("{0}", &connection.to_string())
                        .replace("{1}", &message);
                    let title = self.catalog(
                        "NDR.NET_SHARE_AUTH_TITLE",
                        "네트워크 연결",
                        "Network connection",
                    );
                    self.system_box(
                        &title,
                        &text,
                        ndr::msgbox::MB_OK | ndr::msgbox::MB_ICONEXCLAMATION,
                        |_, _, _| {},
                    );
                }
            }
        }
        self.poll_active_job_events();
        self.poll_background_jobs();
        self.poll_disk_copy(ctx);
        self.poll_remote_window(ctx);
        self.sync_folder_size_activity();
        // Apply one message at a time, so queued thumbnails and listings
        // are not kept in an additional heap array across this frame.
        // Preserve the original per-frame raw-message limit.
        let mut applied = 0;
        while applied < 96 {
            let Ok(result) = self.async_rx.try_recv() else {
                break;
            };
            applied += 1;
            match result {
                AsyncResult::FtpPasteMovedLocal { sequence } => {
                    if self.clipboard_sequence == Some(sequence) {
                        self.clipboard = None;
                        self.clipboard_sequence = None;
                    }
                    if !cfg!(test) && native::clipboard_sequence_number() == sequence {
                        let _ = native::clipboard_text("");
                    }
                }
                AsyncResult::ArchiveClipboardReady {
                    location,
                    keys,
                    stage,
                    sequence_before,
                    moving,
                    revision,
                } => {
                    self.archive_clipboard_ready(
                        location,
                        keys,
                        stage,
                        sequence_before,
                        moving,
                        revision,
                    );
                }
                AsyncResult::ArchiveClipboardMoveDone {
                    archive,
                    sequence,
                    remaining,
                    revision,
                } => {
                    self.archive_clipboard_move_done(&archive, sequence, remaining, revision);
                }
                AsyncResult::Text { title, text } => self.text = Some(TextDocument { title, text }),
                AsyncResult::Image {
                    key,
                    image,
                    cancel,
                    credit: _credit,
                } => {
                    self.finish_thumbnail(ctx, key, cancel, image);
                }
                AsyncResult::Tree {
                    path,
                    hidden,
                    request,
                    directories,
                } => {
                    self.apply_tree_children(path, hidden, request, directories);
                }
                AsyncResult::FolderChanged {
                    pane,
                    path,
                    watch,
                    queued,
                } => {
                    queued.store(false, Ordering::Release);
                    self.folder_changed(pane, &path, &watch);
                }
                AsyncResult::ProtectedItems(run) => self.protected_step(run),
                AsyncResult::ProtectedScanIncomplete(cancel) => {
                    self.protected_scan_incomplete(&cancel)
                }
                AsyncResult::DeleteRoute { request, available } => {
                    self.apply_delete_route(request, available)
                }
                AsyncResult::TreeDeleteChecked { path, gone } => {
                    self.folder_tree_delete_checked(&path, gone)
                }
                AsyncResult::TreeDestinationChecked {
                    serial,
                    shown,
                    path,
                    result,
                } => self.tree_destination_checked(serial, shown, path, result, ctx),
                AsyncResult::AttributesApplied(run) => self.attribute_step(run),
                AsyncResult::SplitDone {
                    source,
                    outcome,
                    cancelled,
                } => self.split_done(source, outcome, cancelled),
                AsyncResult::JoinDone {
                    count,
                    outcome,
                    cancelled,
                } => self.join_done(count, outcome, cancelled),
                AsyncResult::SearchInPane {
                    origin,
                    root,
                    outcome,
                    cancelled,
                    folder_auto_volume,
                } => self.search_done(origin, root, outcome, cancelled, folder_auto_volume),
                AsyncResult::RemoteNameSearch {
                    origin,
                    outcome,
                    cancel,
                } => self.remote_name_search_done(origin, outcome, cancel.load(Ordering::Acquire)),
                AsyncResult::CompareDone(run, outcome, cancelled) => {
                    self.compare_done(run, outcome, cancelled)
                }
                AsyncResult::SyncDone(outcome, cancelled) => self.sync_done(outcome, cancelled),
                AsyncResult::Warning(text) => self.system_box(
                    "NDR",
                    &text,
                    ndr::msgbox::MB_OK | ndr::msgbox::MB_ICONEXCLAMATION,
                    |_, _, _| {},
                ),
                AsyncResult::MergeSources(output, sources) => {
                    self.merge_sources_ready(output, sources)
                }
                AsyncResult::MergeDone(count, outcome) => self.merge_done(count, outcome),
                AsyncResult::ArchiveStatus(text) => self.status = self.archive_error_text(&text),
                AsyncResult::RemoteCommand {
                    site,
                    command,
                    host,
                    result,
                } => self.remote_command_done(site, command, host, result),
                AsyncResult::ExternalCopy {
                    result,
                    status,
                    clipboard_sequence,
                } => self.external_copy_done(result, status, clipboard_sequence),
                AsyncResult::ExternalCopyFallback {
                    sources,
                    destination,
                    moving,
                    kind,
                    clipboard_sequence,
                } => self.external_copy_fallback(
                    sources,
                    destination,
                    moving,
                    kind,
                    clipboard_sequence,
                ),
                AsyncResult::DestinationRemembered {
                    serial,
                    full,
                    utc,
                    exists,
                } => self.destination_history_checked(serial, full, utc, exists),
                AsyncResult::DestinationChecked {
                    serial,
                    shown,
                    path,
                    kind,
                    exists,
                } => self.destination_checked(serial, shown, path, kind, exists, ctx),
                AsyncResult::ArchiveEntriesOpened {
                    pane,
                    archive,
                    password,
                    opened,
                    failures,
                    navigate_archives,
                } => self.archive_entries_opened(
                    pane,
                    archive,
                    password,
                    opened,
                    failures,
                    navigate_archives,
                ),
                AsyncResult::ArchivePassword { archive, reply } => {
                    self.password_request = Some(PasswordRequest { archive, reply })
                }
                AsyncResult::TextSource { path, edit } => self.text_source_ready(path, edit),
                AsyncResult::FolderHintBatch { epoch, values } => {
                    self.folder_hint_pending = false;
                    if !self.folder_hint_disabled && epoch == self.folder_hint_epoch {
                        for (path, bytes) in values {
                            if !self.folder_size_cache.contains_key(&path)
                                && !self.folder_mutation_dirty.contains(&path)
                            {
                                self.remember_folder_hint(path, bytes);
                            }
                        }
                        ctx.request_repaint();
                    }
                }
                AsyncResult::FolderSizeHint {
                    pane,
                    path,
                    bytes,
                    cancel,
                } => {
                    let text = ndr::parity::size_to_str(
                        bytes,
                        &self.settings.text("SizeUnit", "Auto"),
                        self.settings.flag("UseThousandsSeparator", true),
                    );
                    let p = &mut self.panes[pane];
                    // A disk hint is a previously completed observation of
                    // this identity. It is presentation only until verified;
                    // do not insert it into folder_bytes or suppress a scan.
                    if !self.folder_hint_disabled
                        && !self.folder_mutation_dirty.contains(&path)
                        && !cancel.load(Ordering::Relaxed)
                        && p.folder_auto_pending
                            .get(&path)
                            .is_some_and(|token| Arc::ptr_eq(token, &cancel))
                        && !p.folder_sizes.get(&path).is_some_and(Option::is_some)
                    {
                        p.folder_auto_hints += 1;
                        Self::insert_folder_hint(&mut self.folder_size_hints, path.clone(), bytes);
                        p.folder_hint_bytes.insert(path.clone(), bytes);
                        p.folder_sizes.insert(path, Some(text));
                        ctx.request_repaint();
                    }
                }
                AsyncResult::FolderSizeRow {
                    pane,
                    path,
                    bytes,
                    automatic,
                    complete,
                    watch,
                    stable,
                    scanned,
                    work,
                    elapsed,
                    audit_at,
                    media,
                    cancel,
                } => {
                    // Original FUN_0048ee0c: finds the row whose folder + name equals the counted path (lstrcmpiW), stores the 64-bit size
                    // (+0x20/+0x24) and the count (+0x60), marks it counted (+0x68 = 1) and repaints. Rows are keyed by path here.
                    // An automatic job is tied to its unique token and
                    // exact path, not the unrelated listing generation.
                    // Navigation, hiding/removal, and cancellation retire
                    // the token. Manual jobs still use the listing epoch.
                    let valid = if automatic {
                        self.panes[pane]
                            .folder_auto_pending
                            .get(&path)
                            .is_some_and(|token| Arc::ptr_eq(token, &cancel))
                    } else {
                        self.panes[pane]
                            .folder_manual_pending
                            .get(&path)
                            .is_some_and(|token| Arc::ptr_eq(token, &cancel))
                    };
                    if valid && !cancel.load(Ordering::Relaxed) {
                        self.folder_refresh_requested.remove(&path);
                        let auto_enabled = self.settings.flag(
                            if pane == 0 {
                                "LeftAutoFolderSize"
                            } else {
                                "RightAutoFolderSize"
                            },
                            false,
                        );
                        let track = automatic
                            || auto_enabled
                                && watch.is_some()
                                && self.panes[pane].vault.is_none()
                                && self.panes[pane].archive.is_none()
                                && self.panes[pane].remote.is_none();
                        if track && complete && stable {
                            self.folder_size_hints.remove(&path);
                            self.cache_folder_size(path.clone(), bytes, watch, audit_at, media);
                        }
                        if track && complete && stable {
                            self.folder_mutation_dirty.remove(&path);
                        }
                        if automatic {
                            self.panes[pane].folder_auto_pending.remove(&path);
                            if scanned {
                                self.panes[pane].folder_auto_scans += 1;
                            }
                            self.panes[pane].folder_auto_visited += work.visited;
                            self.panes[pane].folder_auto_reused += work.reused;
                            let due = pane_chrome::automatic_folder_result_deadline(
                                self.started,
                                Instant::now(),
                                media,
                                complete,
                                stable,
                                elapsed,
                                work,
                            );
                            self.record_folder_size_time(pane, &path, due);
                            if pane_chrome::expensive_folder_retry(complete, stable, elapsed, work)
                            {
                                self.panes[pane].folder_auto_backoff.insert(path.clone());
                            }
                            // Automatic displays are last-known-good values.
                            // Never publish partial sums, or change a known
                            // value to a tilde/marker while auditing it. A
                            // first-time unreadable folder keeps its normal
                            // marker; retries use the deadline above.
                            if !stable || !complete {
                                continue;
                            }
                        } else {
                            self.panes[pane].folder_manual_pending.remove(&path);
                            if track {
                                self.panes[pane].folder_auto_paths.insert(path.clone());
                                let interval = if complete && stable {
                                    media.check_interval()
                                } else {
                                    media.verify_interval()
                                };
                                let due = self.folder_check_deadline(interval);
                                self.record_folder_size_time(pane, &path, due);
                            } else if auto_enabled {
                                // A watchless result or an option changed
                                // while the manual scan ran. Let automatic
                                // verification enroll the row on the next paint.
                                self.panes[pane].folder_auto_times.remove(&path);
                                self.panes[pane].folder_auto_backoff.remove(&path);
                            }
                            if !complete || !stable {
                                // A partial manual sum is not an exact byte
                                // total. Keep a prior complete display if any.
                                let p = &mut self.panes[pane];
                                if p.folder_sizes.get(&path).is_some_and(Option::is_some) {
                                    continue;
                                }
                                if !stable {
                                    p.folder_sizes.remove(&path);
                                    continue;
                                }
                                let size = ndr::parity::size_to_str(
                                    bytes,
                                    &self.settings.text("SizeUnit", "Auto"),
                                    self.settings.flag("UseThousandsSeparator", true),
                                );
                                p.folder_sizes.insert(path, Some(format!("≥ {size}")));
                                ctx.request_repaint();
                                continue;
                            }
                        }
                        // Always format on delivery using the CURRENT
                        // settings, not the unit captured before a long scan.
                        let text = ndr::parity::size_to_str(
                            bytes,
                            &self.settings.text("SizeUnit", "Auto"),
                            self.settings.flag("UseThousandsSeparator", true),
                        );
                        let p = &mut self.panes[pane];
                        p.folder_hint_bytes.remove(&path);
                        if p.folder_bytes.get(&path) != Some(&bytes)
                            || p.folder_sizes.get(&path).and_then(Option::as_ref) != Some(&text)
                        {
                            p.folder_bytes.insert(path.clone(), bytes);
                            p.folder_sizes.insert(path, Some(text));
                            ctx.request_repaint();
                        }
                    }
                }
                AsyncResult::Update(result, silent) => self.update_done(result, silent),
                AsyncResult::UpdatePackage(result) => self.update_package_done(result, ctx),
                AsyncResult::UpdateProgress { downloaded, total } => {
                    if let Some(progress) = self.update_progress.as_mut() {
                        if progress.phase == ndr::update::UpdatePhase::Downloading {
                            // Keep the release's expected size authoritative
                            // and ignore stale byte notifications.
                            progress.downloaded = progress.downloaded.max(downloaded);
                            if progress.total == 0 {
                                progress.total = total;
                            }
                        }
                    }
                }
                AsyncResult::UpdatePhase(phase) => {
                    if let Some(progress) = self.update_progress.as_mut() {
                        progress.phase = phase;
                    }
                }
                AsyncResult::DiskCapacity { pane, serial, disk } => {
                    self.finish_disk_capacity(pane, serial, disk)
                }
                AsyncResult::ChecksumDone {
                    serial,
                    index,
                    result,
                } => self.checksum_done(serial, index, result),
                AsyncResult::FtpConnectFinished {
                    pane,
                    serial,
                    request,
                    result,
                } => self.ftp_connect_finished(pane, serial, *request, result),
                AsyncResult::FtpEdited {
                    pane,
                    session,
                    root,
                    focus,
                    error,
                } => self.ftp_edited(pane, session, root, focus, error),
                AsyncResult::FtpReply {
                    pane,
                    session,
                    result,
                } => self.ftp_reply(pane, session, result),
                AsyncResult::OverlayIcon { path, image } => {
                    self.overlay_pending.remove(&path);
                    if let Some(Some(old)) = self.overlay_icons.remove(&path) {
                        self.release_overlay_texture(old.id());
                    }
                    self.trim_overlay_icons(&path);
                    self.overlay_last_used.insert(path.clone(), Instant::now());
                    let texture = image
                        .filter(|(width, height, rgba)| {
                            views::valid_small_icon_pixels(*width, *height, rgba)
                        })
                        .map(|(width, height, rgba)| {
                            self.shared_overlay_texture(ctx, &path, width, height, rgba)
                        });
                    if texture.is_some() {
                        self.overlay_icon_failed_at.remove(&path);
                    } else {
                        self.overlay_icon_failed_at
                            .insert(path.clone(), Instant::now());
                        ctx.request_repaint_after(Duration::from_secs(3));
                    }
                    self.overlay_icons.insert(path, texture);
                    // The result already woke this frame; the new texture is
                    // consumed below during drawing. No unconditional extra frame.
                }
                AsyncResult::Drives(generation, drives) => {
                    if generation == self.drive_cache_generation {
                        self.drive_cache = Some((Instant::now(), drives));
                    }
                    self.drive_cache_pending = false;
                }
                AsyncResult::DrivesChanged => self.drives_changed(),
            }
        }
        if applied == 96 {
            ctx.request_repaint();
        }
    }

    /// Original FUN_00442bc8 -> FUN_00442d80: when a drive appears or disappears, each pane rebuilds its drive rows (FUN_00459628: re-appends the drive items at the end of
    /// local and drive list panes), drive buttons (FUN_00483108) and folder/disk info bar (FUN_0048b500).
    /// NDR clears the drive cache, rereads the drive buttons, then rereads local panes that show drive rows (keeping cursor and marks).
    /// Fixed: previously plugging or removing a USB drive did not show up until the 5-second cache expired and that pane was reread.
    pub(super) fn drives_changed(&mut self) {
        panes::DriveListCache::invalidate(&self.drive_list);
        self.drive_cache = None;
        self.drive_cache_generation = self.drive_cache_generation.wrapping_add(1);
        let show_drive_list = self.settings.flag("ShowDriveList", true);
        for index in 0..self.panes.len() {
            let pane = &self.panes[index];
            let local = pane.archive.is_none() && pane.remote.is_none() && !pane.search_results;
            if local && (panes::is_drives(&pane.path) || show_drive_list) && !pane.loading {
                let typed = std::mem::take(&mut self.typed_search[index]);
                self.refresh(index);
                self.typed_search[index] = typed;
            }
        }
    }
}
/// C# RestorePaneTabs: keeps only saved tabs whose folders exist, and selects the saved selected tab (SelectedLeftTab, original index) if it remains.
/// With no tab left, one start folder. Difference: C# ignores the command line and start folder when tabs exist, but NDR, for a given folder (fixed),
/// selects that folder's tab or adds it at the front (earlier NDR behavior). Returns (tab list, selected tab index).
pub(super) fn restore_tabs(
    saved: &[String],
    selected: Option<usize>,
    start: &Path,
    fixed: bool,
    mut exists: impl FnMut(&Path) -> bool,
) -> (Vec<PathBuf>, usize) {
    let mut tabs = Vec::with_capacity(saved.len().max(1));
    let mut restored = None;
    for (index, path) in saved.iter().enumerate() {
        let path = Path::new(path);
        if exists(path) {
            if Some(index) == selected {
                restored = Some(tabs.len());
            }
            tabs.push(path.to_path_buf());
        }
    }
    if !fixed && let Some(index) = restored {
        return (tabs, index);
    }
    match tabs.iter().position(|tab| tab == start) {
        Some(index) => (tabs, index),
        None => {
            tabs.insert(0, start.to_path_buf());
            (tabs, 0)
        }
    }
}

/// Original usemenualpha (setting +0xb6): when drawing menus (FUN_0042e518) the menu window gets WS_EX_LAYERED + alpha 0xF0 (240/255).
/// C# version MainMenu/ContextMenu.Opacity = 0.94.
pub(super) const MENU_ALPHA: f32 = 240.0 / 255.0;
/// Foreground layer ids not to fade this frame (ctx temp data).
const OPAQUE_LAYERS: &str = "ndr-opaque-foreground-layers";

/// Excludes things drawn on the foreground layer that are not menus (egui::Modal windows etc.) from this frame's menu transparency.
pub(super) fn keep_opaque(ctx: &egui::Context, id: egui::Id) {
    ctx.data_mut(|d| {
        d.get_temp_mut_or_default::<Vec<egui::Id>>(egui::Id::new(OPAQUE_LAYERS))
            .push(id)
    });
}

/// Original windows (VCL TForm) move by dragging the title bar. egui::Modal is fixed at the center, so it is placed offset by the dragged amount (ctx temp data).
/// A new window (new id) starts centered like the original poOwnerFormCenter / poMainFormCenter.
pub(super) fn movable_modal(ctx: &egui::Context, id: egui::Id) -> egui::Modal {
    let offset = ctx
        .data(|d| d.get_temp::<egui::Vec2>(id.with("ndr-drag-offset")))
        .unwrap_or_default();
    egui::Modal::new(id)
        .area(egui::Modal::default_area(id).anchor(egui::Align2::CENTER_CENTER, offset))
}

/// Dragging the title bar area (`rect`, passed without the close button) moves that window (id of `movable_modal`).
pub(super) fn drag_title(ui: &egui::Ui, id: egui::Id, rect: egui::Rect) {
    let response = ui.interact(rect, id.with("ndr-title-drag"), egui::Sense::drag());
    if response.dragged() {
        let delta = response.drag_delta();
        let ctx = ui.ctx();
        // Keep the window from leaving the screen entirely: move only so far that the title bar center stays on screen.
        let screen = ctx.content_rect();
        let center = rect.center() + delta;
        let delta = egui::vec2(
            if (screen.left()..=screen.right()).contains(&center.x) {
                delta.x
            } else {
                0.0
            },
            if (screen.top()..=screen.bottom()).contains(&center.y) {
                delta.y
            } else {
                0.0
            },
        );
        ctx.data_mut(|d| {
            *d.get_temp_mut_or_default::<egui::Vec2>(id.with("ndr-drag-offset")) += delta
        });
        ctx.request_repaint();
    }
}

/// Title row that does not widen the window (original dialogs have the DFM client width). Draws the bold title now; `modal_title_finish`, called
/// after the contents, puts the close button at the contents' right edge.
/// Use the same plain title/header as the About popup, without a separator.
/// The deferred width keeps compact original dialogs from growing to the default 600 px.
pub(super) fn modal_title_start(ui: &mut egui::Ui, title: &str) -> egui::Rect {
    system_commands::form_style(ui);
    let row = ui.horizontal(|ui| {
        ui.label(
            RichText::new(title)
                .strong()
                .family(egui::FontFamily::Name(BOLD_FONT_FAMILY.into())),
        );
        ui.add_space(ui.spacing().interact_size.y + 4.0);
    });
    row.response.rect
}

/// Draw the close mark from its actual hit rectangle rather than relying on
/// a font's multiplication-sign baseline (which varies with locale and DPI).
pub(super) fn popup_close_button(ui: &mut egui::Ui, rect: Option<egui::Rect>) -> egui::Response {
    let button = egui::Button::new("").small();
    let response = if let Some(rect) = rect {
        ui.put(rect, button)
    } else {
        let side = ui.text_style_height(&egui::TextStyle::Button).max(14.0);
        ui.add_sized([side + 4.0, side], button)
    };
    dialog_focus::native(&response);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), "\u{00d7}")
    });
    if ui.is_rect_visible(response.rect) {
        let (a, b, c, d) = popup_close_segments(response.rect);
        let stroke = egui::Stroke::new(1.3_f32, ui.style().interact(&response).fg_stroke.color);
        ui.painter().line_segment([a, b], stroke);
        ui.painter().line_segment([c, d], stroke);
    }
    response
}
fn popup_close_segments(rect: egui::Rect) -> (egui::Pos2, egui::Pos2, egui::Pos2, egui::Pos2) {
    let c = rect.center();
    let r = (rect.width().min(rect.height()) * 0.23).clamp(2.0, 5.0);
    (
        c + egui::vec2(-r, -r),
        c + egui::vec2(r, r),
        c + egui::vec2(-r, r),
        c + egui::vec2(r, -r),
    )
}
#[test]
fn batch7021_popup_close_mark_centered_at_compact_sizes() {
    for (w, h) in [(12., 12.), (22., 18.), (30., 24.)] {
        let rect = egui::Rect::from_min_size(egui::pos2(17.25, 33.75), egui::vec2(w, h));
        let (a, b, c, d) = popup_close_segments(rect);
        assert_eq!(a.lerp(b, 0.5), rect.center());
        assert_eq!(c.lerp(d, 0.5), rect.center());
        assert!(rect.contains(a) && rect.contains(b) && rect.contains(c) && rect.contains(d));
    }
}
/// Second half of `modal_title_start`: true when the close button is pressed. Dragging the rest of the row moves the window.
pub(super) fn modal_title_finish(ui: &mut egui::Ui, id: egui::Id, row: egui::Rect) -> bool {
    let right = ui.min_rect().right().max(row.right());
    let side = row.height();
    let button =
        egui::Rect::from_min_size(egui::pos2(right - side, row.top()), egui::vec2(side, side));
    let close = popup_close_button(ui, Some(button)).clicked();
    drag_title(
        ui,
        id,
        egui::Rect::from_min_max(row.min, egui::pos2(button.left() - 2.0, row.bottom())),
    );
    close
}

/// One title bar row (bold title + close button on the right). Dragging the row moves the window. True when the close button is pressed.
pub(super) fn popup_title_row(
    ui: &mut egui::Ui,
    title: &str,
    width: Option<f32>,
    closable: bool,
) -> (bool, egui::Rect) {
    system_commands::form_style(ui);
    let mut close = false;
    let mut button_left = None;
    let row = ui.horizontal(|ui| {
        if let Some(width) = width {
            ui.set_width(width);
        }
        ui.label(
            RichText::new(title)
                .strong()
                .family(egui::FontFamily::Name(BOLD_FONT_FAMILY.into())),
        );
        if closable {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let response = popup_close_button(ui, None);
                button_left = Some(response.rect.left());
                close = response.clicked();
            });
        }
    });
    let mut rect = row.response.rect;
    if let Some(left) = button_left {
        rect.max.x = (left - 2.0).max(rect.min.x);
    }
    (close, rect)
}

pub(super) fn modal_title_bar(
    ui: &mut egui::Ui,
    id: egui::Id,
    title: &str,
    width: Option<f32>,
) -> bool {
    let (close, rect) = popup_title_row(ui, title, width, true);
    drag_title(ui, id, rect);
    close
}

/// The list of a drop-down (egui ComboBox) is also a foreground Popup but not a menu. The original and C# version make only menus transparent, so
/// the list layer (egui: button id.with("popup")) is excluded from this frame's menu transparency. ComboBoxes are opened with this instead of show_ui.
pub(super) trait ComboOpaque {
    fn show_opaque<R>(
        self,
        ui: &mut egui::Ui,
        menu_contents: impl FnOnce(&mut egui::Ui) -> R,
    ) -> egui::InnerResponse<Option<R>>;
}

impl ComboOpaque for egui::ComboBox {
    fn show_opaque<R>(
        self,
        ui: &mut egui::Ui,
        menu_contents: impl FnOnce(&mut egui::Ui) -> R,
    ) -> egui::InnerResponse<Option<R>> {
        let keyboard = ui.is_enabled() && dialog_focus::active_layer(ui);
        let shown = self.show_ui(ui, |ui| {
            if keyboard {
                combo_focus::show(ui, menu_contents)
            } else {
                menu_contents(ui)
            }
        });
        if keyboard {
            combo_focus::after(&shown.response);
        }
        dialog_focus::native(&shown.response);
        keep_opaque(ui.ctx(), shown.response.id.with("popup"));
        shown
    }
}

/// Multiplies all shapes of the foreground layers drawn this frame (menus, right-click menus, drop-down lists) by alpha
/// (egui menus are not separate windows, so whole layers are faded after drawing). Non-menu things on the foreground layer (original windows opened with egui::Modal,
/// message boxes, progress windows, pane notices) are layers announced with `keep_opaque` and stay as is. With alpha 1 only the announced list is cleared.
pub(super) fn fade_foreground_layers(ctx: &egui::Context, alpha: f32) {
    let opaque: Vec<egui::Id> = ctx
        .data_mut(|d| d.remove_temp::<Vec<egui::Id>>(egui::Id::new(OPAQUE_LAYERS)))
        .unwrap_or_default();
    if alpha >= 1.0 {
        return;
    }
    let skip = egui::LayerId::new(egui::Order::Foreground, egui::Id::new("ndr-pane-message"));
    let layers: Vec<egui::LayerId> = ctx
        .memory(|m| m.areas().visible_layer_ids())
        .into_iter()
        .filter(|layer| {
            layer.order == egui::Order::Foreground && *layer != skip && !opaque.contains(&layer.id)
        })
        .collect();
    if layers.is_empty() {
        return;
    }
    ctx.graphics_mut(|graphics| {
        for layer in layers {
            if let Some(list) = graphics.get_mut(layer) {
                for index in 0..list.next_idx().0 {
                    list.mutate_shape(egui::layers::ShapeIdx(index), |clipped| {
                        egui::epaint::shape_transform::adjust_colors(
                            &mut clipped.shape,
                            move |color| {
                                if *color != Color32::PLACEHOLDER {
                                    *color = color.gamma_multiply(alpha);
                                }
                            },
                        );
                    });
                }
            }
        }
    });
}

/// Font family name of the file list (original and C# ListFont). Used as the Body and Button font only while drawing lists.
pub(super) const LIST_FONT_FAMILY: &str = "list";
pub(super) const TREE_FONT_FAMILY: &str = "folder-tree";
/// Text size outside lists (pixels). The C# version applies ListFontSize only to lists, so the rest stays at the default 12.
pub(super) const BASE_TEXT_SIZE: f32 = 12.0;

/// Applies underline (4) and strikeout (8) of the original ListFont style to list text (bold and italic come from the font files of the "list" family).
pub(super) fn list_text(text: impl Into<String>, style: u8) -> RichText {
    let text = RichText::new(text);
    let text = if style & 4 != 0 {
        text.underline()
    } else {
        text
    };
    if style & 8 != 0 {
        text.strikethrough()
    } else {
        text
    }
}

/// Apply the underline and strikeout bits to the actual measured tree
/// text bounds, including selected rows and ancestor hints.
pub(super) fn tree_text_effects(
    painter: &egui::Painter,
    drawn: egui::Rect,
    color: Color32,
    style: u8,
) {
    let stroke = egui::Stroke::new(1.0_f32, color);
    if style & 4 != 0 {
        painter.hline(drawn.x_range(), drawn.bottom() - 1.5, stroke);
    }
    if style & 8 != 0 {
        painter.hline(drawn.x_range(), drawn.center().y, stroke);
    }
}

/// App fonts: Malgun Gothic (Korean) before the egui defaults, and Segoe UI, the default font of Vista and later, at the very front like original WinMain (0x403568)
/// (all original windows are ParentFont, so Application DefaultFont = Segoe UI 9pt = 12 px, and Korean uses Malgun Gothic through Windows font linking).
/// With list_font (font file, TTC index) the "list" family = that font -> Malgun Gothic -> defaults. Without it the "list" family equals the normal font.
/// With list_bold (bold of the original ListFont style), Korean in the "list" family is drawn with Malgun Gothic Bold (malgunbd.ttf, when present).
/// `list_korean_scale` scales the "list" family's Korean glyphs (the GDI linked-font size relative to Malgun Gothic, 1.0 = unchanged).
/// Locale-specific priority avoids mixing Korean Hanja with Japanese kana
/// or with simplified/traditional Han glyphs for the selected UI language.
pub(super) fn preferred_cjk_font(language: &str) -> Option<&'static str> {
    match language.replace('_', "-").to_ascii_lowercase().as_str() {
        "ja" | "ja-jp" => Some("Japanese"),
        "zh-cn" | "zh-hans" => Some("ChineseSimplified"),
        "zh-tw" | "zh-hant" => Some("ChineseTraditional"),
        _ => None,
    }
}

// epaint centers fallback line boxes, not glyph ink. Yu Gothic's large
// line gap can put ideographs several pixels above Malgun/Segoe at 12pt.
// Calculate the actual median ink center relative to the font's line box;
// use the exact metrics epaint obtains from ab_glyph, not a fixed OS offset.
fn cjk_ink_center(bytes: &[u8], index: u32) -> Option<f32> {
    use ab_glyph::{Font, FontRef};
    let font = FontRef::try_from_slice_and_index(bytes, index).ok()?;
    let em = font.units_per_em()?;
    if em <= 0.0 {
        return None;
    }
    let line = font.height_unscaled() + font.line_gap_unscaled();
    // Common ideographs, excluding punctuation and small kana which have
    // deliberately different optical centers.
    let mut centers: Vec<f32> = "\u{4e2d}\u{6587}\u{65e5}\u{672c}\u{76ee}\u{5b57}\u{4ef6}\u{540d}\u{8a00}\u{8a9e}\u{6848}\u{8cc7}"
        .chars().filter_map(|c| {
            let id = font.glyph_id(c);
            if id.0 == 0 { return None; }
            let bounds = font.outline(id)?.bounds;
            Some((font.ascent_unscaled() - (bounds.min.y + bounds.max.y) * 0.5 - line * 0.5) / em)
        }).collect();
    if centers.len() < 4 {
        return None;
    }
    centers.sort_by(f32::total_cmp);
    let mid = centers.len() / 2;
    Some(if centers.len() % 2 == 0 {
        (centers[mid - 1] + centers[mid]) * 0.5
    } else {
        centers[mid]
    })
}
fn cjk_vertical_tweak(bytes: &[u8], reference: f32) -> egui::FontTweak {
    let y = cjk_ink_center(bytes, 0).map_or(0.0, |center| (reference - center).clamp(-0.35, 0.35));
    egui::FontTweak {
        y_offset_factor: y,
        ..Default::default()
    }
}

pub(super) fn set_app_fonts(
    ctx: &egui::Context,
    list_font: Option<(&'static [u8], u32)>,
    list_bold: bool,
    list_korean_scale: f32,
    language: &str,
) {
    set_app_fonts_with_tree(
        ctx,
        list_font,
        list_bold,
        list_korean_scale,
        None,
        false,
        1.0,
        language,
    );
}

#[allow(clippy::too_many_arguments)]
fn set_app_fonts_with_tree(
    ctx: &egui::Context,
    list_font: Option<(&'static [u8], u32)>,
    list_bold: bool,
    list_korean_scale: f32,
    tree_font: Option<(&'static [u8], u32)>,
    tree_bold: bool,
    tree_korean_scale: f32,
    language: &str,
) {
    // Font files are memory-mapped (native::mapped_file) and passed as 'static: egui does not copy borrowed fonts (a Vec would be copied once more).
    let font = |path: &str| {
        native::mapped_file(Path::new(path))
            .map(|bytes| Arc::new(egui::FontData::from_static(bytes)))
    };
    let scaled = |path: &str| {
        native::mapped_file(Path::new(path)).map(|bytes| {
            Arc::new(egui::FontData::from_static(bytes).tweak(egui::FontTweak {
                scale: list_korean_scale,
                ..Default::default()
            }))
        })
    };
    let mut fonts = egui::FontDefinitions::default();
    if let Some(data) = font("C:/Windows/Fonts/malgun.ttf") {
        fonts.font_data.insert("Korean".into(), data);
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .insert(0, "Korean".into());
        }
    }
    let mut korean_first = fonts
        .families
        .get(&egui::FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    if (list_korean_scale - 1.0).abs() > 0.001 {
        if let Some(data) = scaled("C:/Windows/Fonts/malgun.ttf") {
            fonts.font_data.insert("ListKorean".into(), data);
            for name in korean_first.iter_mut().filter(|n| n.as_str() == "Korean") {
                *name = "ListKorean".into();
            }
        }
    }
    if list_bold {
        if let Some(data) = scaled("C:/Windows/Fonts/malgunbd.ttf") {
            fonts.font_data.insert("KoreanBold".into(), data);
            korean_first.insert(0, "KoreanBold".into());
        }
    }
    if let Some(data) = font("C:/Windows/Fonts/segoeui.ttf") {
        fonts.font_data.insert("UI".into(), data);
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "UI".into());
    }
    // Optional Windows CJK fonts keep their autonyms readable in every UI
    // language without shipping a large FontCollection or changing Latin metrics.
    let windows = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| "C:/Windows".into());
    static CJK_TWEAKS: std::sync::OnceLock<[Option<(&'static [u8], egui::FontTweak)>; 3]> =
        std::sync::OnceLock::new();
    let cjk = CJK_TWEAKS.get_or_init(|| {
        let reference = native::mapped_file(&windows.join("Fonts").join("malgun.ttf"))
            .and_then(|bytes| cjk_ink_center(bytes, 0))
            .unwrap_or(0.03);
        ["YuGothM.ttc", "msyh.ttc", "msjh.ttc"].map(|file| {
            let bytes = native::mapped_file(&windows.join("Fonts").join(file))?;
            Some((bytes, cjk_vertical_tweak(bytes, reference)))
        })
    });
    let preferred = preferred_cjk_font(language);
    let mut script_fallbacks = Vec::new();
    for (name, data) in ["Japanese", "ChineseSimplified", "ChineseTraditional"]
        .into_iter()
        .zip(cjk)
    {
        if let Some((bytes, tweak)) = data {
            fonts.font_data.insert(
                name.into(),
                Arc::new(egui::FontData::from_static(bytes).tweak(*tweak)),
            );
            script_fallbacks.push(name.to_owned());
        }
    }
    let add_fallbacks = |family: &mut Vec<String>| {
        // Keep Latin UI and explicit user-selected list fonts first; the
        // preferred CJK face precedes Korean only for these three locales.
        for name in &script_fallbacks {
            if Some(name.as_str()) == preferred {
                let before_korean = family
                    .iter()
                    .position(|n| matches!(n.as_str(), "Korean" | "ListKorean" | "KoreanBold"))
                    .unwrap_or(family.len());
                family.insert(before_korean, name.clone());
            } else {
                family.push(name.clone());
            }
        }
    };
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        add_fallbacks(fonts.families.entry(family).or_default());
    }
    add_fallbacks(&mut korean_first);
    let list = match list_font {
        Some((bytes, index)) => {
            let mut data = egui::FontData::from_static(bytes);
            data.index = index;
            fonts.font_data.insert("ListFont".into(), Arc::new(data));
            let mut list = korean_first;
            list.insert(0, "ListFont".into());
            list
        }
        None => fonts
            .families
            .get(&egui::FontFamily::Proportional)
            .cloned()
            .unwrap_or_default(),
    };
    fonts
        .families
        .insert(egui::FontFamily::Name(LIST_FONT_FAMILY.into()), list);
    // Tree preferences are independent of the list and base UI families.
    let mut tree = fonts
        .families
        .get(&egui::FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    if tree_bold || (tree_korean_scale - 1.0).abs() > 0.001 {
        let file = if tree_bold {
            "malgunbd.ttf"
        } else {
            "malgun.ttf"
        };
        if let Some(bytes) = native::mapped_file(&windows.join("Fonts").join(file)) {
            fonts.font_data.insert(
                "TreeKorean".into(),
                Arc::new(egui::FontData::from_static(bytes).tweak(egui::FontTweak {
                    scale: tree_korean_scale,
                    ..Default::default()
                })),
            );
            for name in &mut tree {
                if name == "Korean" {
                    *name = "TreeKorean".into();
                }
            }
        }
    }
    if let Some((bytes, index)) = tree_font {
        let mut data = egui::FontData::from_static(bytes);
        data.index = index;
        fonts.font_data.insert("TreeFont".into(), Arc::new(data));
        tree.insert(0, "TreeFont".into());
    }
    fonts
        .families
        .insert(egui::FontFamily::Name(TREE_FONT_FAMILY.into()), tree);
    // NXLabel markup <b> (original TNXLabel: the bold face of that font): Segoe UI Bold -> Malgun Gothic Bold -> normal font. The normal font when the files are missing.
    let mut bold = fonts
        .families
        .get(&egui::FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    for (name, file) in [
        ("KoreanBoldUI", "C:/Windows/Fonts/malgunbd.ttf"),
        ("UIBold", "C:/Windows/Fonts/segoeuib.ttf"),
    ] {
        if let Some(data) = font(file) {
            fonts.font_data.insert(name.into(), data);
            let position = if name == "KoreanBoldUI" && preferred.is_some() {
                bold.iter()
                    .position(|n| Some(n.as_str()) == preferred)
                    .map_or(0, |i| i + 1)
            } else {
                0
            };
            bold.insert(position, name.into());
        }
    }
    fonts
        .families
        .insert(egui::FontFamily::Name(BOLD_FONT_FAMILY.into()), bold);
    ctx.set_fonts(fonts);
}

/// Bold text family name (NXLabel markup <b>).
pub(super) const BOLD_FONT_FAMILY: &str = "bold";

impl eframe::App for App {
    /// egui-winit turns Ctrl+C, Ctrl+X, Ctrl+V (Ctrl+Insert, Shift+Delete, Shift+Insert) into Copy, Cut and Paste instead of key events,
    /// and drops paste when the clipboard has no text. When no text field has focus they are turned back into key events so the original shortcuts
    /// (miEditCopy, miEditCut, miEditPaste) receive them.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        #[cfg(feature = "allocation-audit")]
        if self.msgboxes.is_empty()
            && self
                .original_dialogs
                .last()
                .is_some_and(|d| matches!(d.kind, original_dialogs::DialogKind::Settings(_)))
        {
            crate::allocation_audit::inject_settings_escape(
                self.options.profile.as_deref(),
                raw_input,
            );
        }
        let dialog_ime = self.msgboxes.is_empty()
            && !self.job.as_ref().is_some_and(|j| j.modal.is_some())
            && self
                .original_dialogs
                .last()
                .is_some_and(|d| !matches!(d.kind, original_dialogs::DialogKind::EditShortcut(_)));
        original_dialogs::protect_dialog_ime(ctx, raw_input, dialog_ime);
        if let Some(button) = self.native_drag_reset.take() {
            // Outside every widget, before any new physical input. Never
            // let the synthetic release click a row or repeat the drop.
            raw_input.events.splice(
                0..0,
                [
                    egui::Event::PointerButton {
                        pos: egui::pos2(-100.0, -100.0),
                        button,
                        pressed: false,
                        modifiers: raw_input.modifiers,
                    },
                    egui::Event::PointerGone,
                ],
            );
        }
        // Memory: the egui glyph atlas width is the GPU maximum texture size (NVIDIA 32768 -> 16384), so a few more rows cost tens of MB.
        // At 2048 it grows downward only as needed (the real limit on the rendering side stays the same).
        raw_input.max_texture_side = Some(raw_input.max_texture_side.unwrap_or(2048).min(2048));
        let clipboard_keys = ndr::shell_menu::take_clipboard_keys();
        let native_alt_keys = ndr::shell_menu::take_native_alt_keys();
        let numpad = ndr::shell_menu::take_numpad_keys();
        let context_keys = ndr::shell_menu::take_context_keys();
        // Windows delivers Alt+key as WM_SYSCHAR, which never types: in the original, Alt+` (FocusAddressBar) opens the address field with the whole
        // path selected and nothing typed. egui also reports the character as Text, which replaced that selection with "`". Drop Text that comes with
        // Alt held; AltGr (Ctrl+Alt) still types.
        let mut alt_held = raw_input.modifiers.alt && !raw_input.modifiers.ctrl;
        raw_input.events.retain(|event| match event {
            egui::Event::Key {
                modifiers,
                pressed: true,
                ..
            } => {
                alt_held = modifiers.alt && !modifiers.ctrl;
                true
            }
            egui::Event::Text(_) => !alt_held,
            _ => true,
        });
        let text_focus = ctx
            .memory(|m| m.focused())
            .is_some_and(|id| egui::text_edit::TextEditState::load(ctx, id).is_some());
        // Restore Alt chords before egui sees the frame, even if the
        // framework lost its focus flag while this window is foreground.
        let focused = raw_input.focused
            || (!native_alt_keys.is_empty() && self.hwnd != 0 && native::is_foreground(self.hwnd));
        let list_click =
            !native_alt_keys.is_empty() && self.list_press_pane(ctx, &raw_input.events).is_some();
        let blocked = self.keyboard_blocked(ctx);
        if focused && (!text_focus || list_click) && !blocked {
            raw_input.focused = true;
            let custom = self
                .settings
                .values
                .get("OriginalShortcutMapText")
                .and_then(|v| v.as_str());
            keyboard::restore_native_alt_shortcuts(raw_input, &native_alt_keys, custom);
        }
        if !text_focus && raw_input.focused {
            restore_captured_clipboard_keys(raw_input, clipboard_keys);
            // Fallback for dedicated clipboard keys or an unavailable
            // native subclass; existing text-widget behavior is untouched.
            use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
                GetKeyState, VK_DELETE, VK_INSERT,
            };
            let down = |vk: i32| unsafe { GetKeyState(vk) } < 0;
            restore_clipboard_keys(
                raw_input,
                0,
                down(VK_INSERT as i32),
                down(VK_DELETE as i32),
                down(b'X' as i32),
            );
            if !self.keyboard_blocked(ctx) {
                for (vk, ctrl, shift, alt) in numpad {
                    if let Some(original) = self.numpad_shortcut(vk, ctrl, shift, alt) {
                        strip_numpad_events(raw_input, vk);
                        self.pending_numpad.push((original, shift));
                    } else if matches!(vk, 0x6e | 0x6f) {
                        // Fixed: egui reports numpad '.' (VK_DECIMAL) and '/' (VK_DIVIDE) as the same Key as the main '.' and '/'. In the original they are different keys,
                        // so they do not act as '.' (parent folder) or '/' (miCommandLine). Only the press events are removed; the characters (quick search) stay.
                        let key = if vk == 0x6e {
                            egui::Key::Period
                        } else {
                            egui::Key::Slash
                        };
                        if let Some(i) = raw_input.events.iter().position(|e| matches!(e, egui::Event::Key { key: k, pressed: true, .. } if *k == key)) {
                            raw_input.events.remove(i);
                        }
                    }
                }
                if context_keys > 0 {
                    self.pending_context_key = true;
                }
            }
        }
    }
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.frames += 1;
        let frame_started = Instant::now();
        self.pending_close_request |= ctx.input(|i| i.viewport().close_requested());
        if self.pending_close_request {
            self.pending_shell_menu = None;
            self.skin_crumb_menu = None;
        } else {
            self.poll_shell_menu(ctx, ndr::shell_menu::show);
        }
        if self.skin_crumb_menu.is_none() && !egui::Popup::is_any_open(ctx) {
            self.crumb_cache.cancel_read();
        }
        // Count left button presses by the Windows double-click rule (so presses in frames that do not draw the list are not missed).
        let _ = panes::windows_double_press(ctx);
        // Fallback for an unavailable DWM startup cloak or failed native
        // placement. Normally StartupApp consumes maximize_restore while
        // the window is still hidden by the compositor.
        match self.options.maximize_restore {
            Some((restore, true)) => {
                native::maximize_with_restore(self.hwnd, restore);
                self.options.maximize_restore = None;
                self.window_bounds = Some((
                    egui::pos2(restore.0, restore.1),
                    egui::vec2(restore.2, restore.3),
                ));
                self.window_maximized = Some(true);
            }
            Some((restore, false)) => {
                self.options.maximize_restore = Some((restore, true));
                ctx.request_repaint();
            }
            None => {}
        }
        // C# Closing: a normal window saves its position and size, and the maximized state separately. The startup check (off-screen window) is not recorded.
        if self.options.smoke_seconds.is_none() && self.options.maximize_restore.is_none() {
            let (outer, inner, maximized, minimized) = ctx.input(|i| {
                let viewport = i.viewport();
                (
                    viewport.outer_rect,
                    viewport.inner_rect,
                    viewport.maximized,
                    viewport.minimized,
                )
            });
            self.track_window(outer, inner, maximized, minimized);
        }
        if self.preferences_dirty {
            self.apply_preferences(ctx);
            self.preferences_dirty = false;
        }
        if self.close_when_idle
            && !self.native_jobs_busy()
            && self.external_copy_scope.is_none()
            && !self.list_export_busy()
        {
            self.close_when_idle = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        let requests = self
            .navigation
            .as_ref()
            .map(|rx| rx.try_iter().collect::<Vec<_>>())
            .unwrap_or_default();
        for request in requests {
            if let Some(path) = request.left {
                self.navigate(0, path, true);
            }
            if let Some(path) = request.right {
                self.navigate(1, path, true);
            }
            if let Some(lifecycle) = &self.lifecycle {
                let _ = lifecycle.show();
            }
        }
        let events = self
            .lifecycle_events
            .as_ref()
            .map(|rx| rx.try_iter().collect::<Vec<_>>())
            .unwrap_or_default();
        for event in events {
            match event {
                ndr::lifecycle::LifecycleEvent::Restore => {
                    if let Some(lifecycle) = &self.lifecycle {
                        let _ = lifecycle.show();
                    }
                }
                ndr::lifecycle::LifecycleEvent::Exit => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close)
                }
                // Original FUN_00442bc8 (SHCNE_MEDIAINSERTED/MEDIAREMOVED, DRIVEADD/REMOVED): like inserting or removing a CD, even when the drive letter stays and
                // only the media changes, the drive rows, buttons and info bars are rebuilt.
                ndr::lifecycle::LifecycleEvent::DevicesChanged => self.drives_changed(),
            }
        }
        if let Some(lifecycle) = &self.lifecycle {
            if self.settings.flag("HideWhenMinimized", false) {
                let _ = lifecycle.hide_if_minimized();
            }
        }
        if self.language_pack.code != self.language {
            let requested = self.language.clone();
            self.refresh_language(&requested);
        }
        self.poll(ctx);
        self.vault_security_tick(ctx);
        self.vault_transfer_tick(ctx);
        let late_keyboard = self.keyboard_after_list_press(ctx);
        if !late_keyboard {
            self.keyboard(ctx);
        }
        self.sync_current_directory();
        for pane in &mut self.panes {
            pane.drop_drive_marks();
        }
        // Original menu bar background (tbMainMenuAdvancedCustomDraw): [Menu] mmainback.
        let skin_now = self.current_skin();
        let menu_style = skin_pane::prepare_menu_style(ctx, skin_now.as_ref());
        let menu_frame = match menu_style {
            Some((background, _, _)) => egui::Frame::side_top_panel(&ctx.style()).fill(background),
            None => egui::Frame::side_top_panel(&ctx.style()),
        };
        // 18 px menu buttons + 2 px above (text row as on the captured original) + 1 px below = the original 21 px bar.
        let menu_frame = menu_frame.inner_margin(egui::Margin {
            left: 8,
            right: 8,
            top: 2,
            bottom: 1,
        });
        // Original tbMainMenu (TfMain DFM Height 21, ButtonHeight 21; pToolbar Top 21) has no separator under it: the toolbar starts on the next
        // pixel row. Previously egui's default panel separator added a 1 px 0x303030 line and the panel was 22 px, pushing everything below down.
        let menu_rows = self.menu_rows(ctx, (ctx.content_rect().width() - 16.0).max(1.0));
        let menu_height = 21.0
            + (menu_rows.len().saturating_sub(1) as f32)
                * (ctx.style().spacing.interact_size.y + ctx.style().spacing.item_spacing.y);
        egui::TopBottomPanel::top("menu")
            .frame(menu_frame)
            .exact_height(menu_height)
            .show_separator_line(false)
            .show(ctx, |ui| {
                let gap = self.menu_with_rows(ui, menu_rows);
                self.paint_original_search_text(ui, gap);
            });
        // Original TfMain: menu bar (tbMainMenu), toolbar (pToolbar), two panes, function key row (bbFunctions). There is no status bar.
        if let Some(skin) = skin_now {
            // Original pToolbar (alTop): height tbheight (black 51), background image and image buttons (toolbar.rs skin_toolbar).
            if self.settings.flag("ShowToolBar", true) {
                let height = self.toolbar_height();
                egui::TopBottomPanel::top("toolbar")
                    .exact_height(height)
                    .frame(egui::Frame::NONE)
                    .show_separator_line(false)
                    .show(ctx, |ui| self.skin_toolbar(ui, ctx, &skin));
            }
            // Original bbFunctions (DFM Height 20): F2-F8 cells (user_commands.rs skin_function_key_bar). Turned off, no row at all.
            // NDR status text does not exist in the original (the window has no status bar), so it is overlaid briefly above the function key row without shrinking the list.
            let function_bar = self.settings.flag("ShowFunctionBar", true);
            if function_bar {
                egui::TopBottomPanel::bottom("functionbar")
                    .exact_height(20.0)
                    .frame(egui::Frame::NONE)
                    .show_separator_line(false)
                    .show(ctx, |ui| self.skin_function_key_bar(ui, ctx, &skin));
            }
            let _ = self.skin_status_overlay(ctx, if function_bar { 20.0 } else { 0.0 });
        }
        if self.show_results {
            // Original pBottom Height 100 (22 <-> 100 with btnFTPShowDetail), resized with splBottom.
            let panel = egui::TopBottomPanel::bottom(if self.results_collapsed {
                "ftp-results-collapsed"
            } else {
                "ftp-results"
            });
            let panel = if self.results_collapsed {
                panel.resizable(false).exact_height(24.0)
            } else {
                panel.resizable(true).default_height(100.0)
            };
            panel.show(ctx, |ui| self.ftp_results_ui(ui));
        }
        // The original folder view (Alt+F3) is drawn per pane left of the list (pane_ui -> pane_tree_ui).
        // Drop target lookup: only the panes and folder rows drawn this frame (in single-pane view the hidden pane has none).
        self.pane_rects = [egui::Rect::NOTHING; 2];
        self.folder_rows.clear();
        self.tree_drop_rows.clear();
        self.thumbnail_visible.clear();
        for pane in &mut self.panes {
            pane.folder_auto_visible.clear();
            pane.folder_auto_candidates.clear();
        }
        // Original TfMain: panes (frames) fill the space between pToolbar (alTop) and bbFunctions (alBottom) without gaps (FUN_0043d7c0: pane width = window width -
        // visible VertSplitter and pVertBar widths). Fixed: previously the egui default panel margin (8) and gaps left 13 px above, 9 below and 16 in the middle.
        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(0.0))
            .show(ctx, |ui| {
                if self.dual {
                    // Between the panes: the original pVertBar (DFM Width 18, alRight), or VertSplitter (Width 4, clBlack) when the bar is hidden. Dragging sets the width (LeftPaneWidth %, 20-80),
                    // a double click makes equal widths (original pmiFrameWidthSame).
                    let full = ui.available_rect_before_wrap();
                    let show_bar = self.settings.flag("ShowVerticalBar", true);
                    let (bar, gap) = (if show_bar { 18.0 } else { 4.0 }, 0.0);
                    let usable = (full.width() - bar - 2.0 * gap).max(0.0);
                    let left_width = usable * self.left_pane_ratio();
                    let left =
                        egui::Rect::from_min_size(full.min, egui::vec2(left_width, full.height()));
                    let middle = egui::Rect::from_min_size(
                        egui::pos2(left.max.x + gap, full.min.y),
                        egui::vec2(bar, full.height()),
                    );
                    let right = egui::Rect::from_min_size(
                        egui::pos2(middle.max.x + gap, full.min.y),
                        egui::vec2((usable - left_width).max(0.0), full.height()),
                    );
                    let divider = ui
                        .interact(
                            middle,
                            egui::Id::new("ndr-pane-divider"),
                            egui::Sense::click_and_drag(),
                        )
                        .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
                    if panes::windows_double_clicked(&divider) {
                        self.set_left_pane_width(50.0);
                        self.save();
                    } else if divider.dragged() {
                        if let (Some(pointer), true) =
                            (divider.interact_pointer_pos(), usable > 0.0)
                        {
                            self.set_left_pane_width(
                                ((pointer.x - full.min.x - gap - bar / 2.0) / usable * 100.0)
                                    as f64,
                            );
                        }
                    } else if divider.drag_stopped() {
                        self.save();
                    }
                    // Original pmVertBar (pVertBarContextPopup, right-click outside the buttons): equal widths / left width => right width /
                    // left width <= right width. The last two (pmiFrameWidth 0x43d960) set 50:50 and change the window width to twice that side's pane width.
                    let mut frame_action = None;
                    skin_pane::context_menu(&divider, |ui| {
                        let label = |key: &str, fallback: &str| {
                            self.language_pack
                                .text(&format!("Menu.{key}"), fallback)
                                .replace('&', "")
                        };
                        for (index, key, fallback) in [
                            (0, "pmiFrameWidthSame", "Equalize Width"),
                            (1, "pmiFrameWidthLeftToRight", "Left Width => Right Width"),
                            (2, "pmiFrameWidthRightToLeft", "Left Width <= Right Width"),
                        ] {
                            if ui.button(label(key, fallback)).clicked() {
                                frame_action = Some(index);
                                ui.close();
                            }
                        }
                    });
                    if let Some(index) = frame_action {
                        let right_width = usable - left_width;
                        self.set_left_pane_width(50.0);
                        self.save();
                        let delta = match index {
                            1 => left_width - right_width,
                            2 => right_width - left_width,
                            _ => 0.0,
                        };
                        if delta != 0.0 {
                            if let Some(inner) = ctx.input(|i| i.viewport().inner_rect) {
                                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
                                    egui::vec2((inner.width() + delta).max(200.0), inner.height()),
                                ));
                            }
                        }
                    }
                    if !show_bar {
                        let splitter = if self.dark {
                            Color32::BLACK
                        } else {
                            ui.visuals().window_stroke().color
                        };
                        ui.painter().rect_filled(middle, 0.0, splitter);
                    }
                    // Fixed: each pane is clipped to its own area (when dragged narrow, the address bar, info bar and list spilled over the next pane and the vertical bar).
                    ui.scope_builder(egui::UiBuilder::new().max_rect(left), |ui| {
                        ui.set_clip_rect(left.intersect(ui.clip_rect()));
                        self.pane_ui(ui, 0, ctx)
                    });
                    if show_bar {
                        ui.scope_builder(egui::UiBuilder::new().max_rect(middle), |ui| {
                            ui.set_clip_rect(middle.intersect(ui.clip_rect()));
                            self.vertical_bar(ui, ctx)
                        });
                    }
                    ui.scope_builder(egui::UiBuilder::new().max_rect(right), |ui| {
                        ui.set_clip_rect(right.intersect(ui.clip_rect()));
                        self.pane_ui(ui, 1, ctx)
                    });
                } else {
                    self.pane_ui(ui, self.active, ctx);
                }
            });
        if late_keyboard {
            self.release_list_text_focus(ctx);
            self.keyboard(ctx);
            self.sync_current_directory();
        }
        self.finish_visible_folder_size_frame(ctx);
        self.retire_offscreen_thumbnails();
        self.drag_drop_frame(ctx);
        self.dialogs(ctx);
        self.popup_menu_ui(ctx);
        self.shortcut_window_ui(ctx);
        self.vault_window_ui(ctx);
        #[cfg(feature = "winfsp-vault")]
        self.vault_mount_ui(ctx);
        self.vault_transfer_progress_ui(ctx);
        #[cfg(feature = "allocation-audit")]
        if crate::allocation_audit::direct_open(
            self.options.profile.as_deref(),
            self.hwnd != 0
                && self.original_dialogs.is_empty()
                && self.msgboxes.is_empty()
                && self.job.is_none(),
            ctx,
        ) {
            self.open_settings_window();
        }
        #[cfg(feature = "allocation-audit")]
        if self.msgboxes.is_empty()
            && self
                .original_dialogs
                .last()
                .is_some_and(|d| matches!(d.kind, original_dialogs::DialogKind::Settings(_)))
            && crate::allocation_audit::settings_cancel_requested(self.options.profile.as_deref())
        {
            self.answer_dialog(original_dialogs::DialogResult::Settings(None), ctx);
        }
        self.original_dialog_ui(ctx);
        // The modal progress window is drawn above the window under it (for example the custom search of the cleanup options window).
        self.modal_progress_ui(ctx);
        self.update_progress_ui(ctx);
        self.msgbox_ui(ctx);
        self.pane_message_ui(ctx);
        self.audio_preview_ui(ctx);
        self.completion_toasts_ui(ctx);
        self.fade_menus(ctx);
        if let Some(seconds) = self.options.smoke_seconds {
            let diagnostic_start = Instant::now();
            if self.options.report.is_some() {
                for (trace, pane) in self.smoke_folder_labels.iter_mut().zip(&self.panes) {
                    trace.sample(pane, self.started.elapsed());
                }
            }
            self.shot_step(ctx);
            // The startup check must run behind other windows (if it becomes the foreground window, the report records it and the release script stops).
            if self.hwnd != 0
                && (native::is_foreground(self.hwnd)
                    || ndr::shell_menu::smoke_foreground_seen(self.hwnd))
            {
                self.smoke_foreground = true;
            }
            // Diagnostics: what requested this frame's repaint (egui RepaintCause, file:line). Used to find continuous repaints while idle.
            let causes: Vec<String> = ctx.repaint_causes().iter().map(|c| c.to_string()).collect();
            for cause in causes {
                *self.smoke_repaint_causes.entry(cause).or_insert(0) += 1;
            }
            // Keep the historical metric and record initial frames too.
            let ms = frame_started.elapsed().as_secs_f64() * 1000.0;
            if self.options.report.is_some() {
                if self.smoke_frame_samples_ms.len() < 8192 {
                    self.smoke_frame_samples_ms.push(ms);
                    self.smoke_before_diagnostics_ms.push(
                        diagnostic_start.duration_since(frame_started).as_secs_f64() * 1000.0,
                    );
                    self.smoke_diagnostics_ms
                        .push(diagnostic_start.elapsed().as_secs_f64() * 1000.0);
                }
                if self.smoke_listing_painted < self.smoke_listing_trace.len() {
                    let unix_us = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_micros() as u64;
                    for event in &mut self.smoke_listing_trace[self.smoke_listing_painted..] {
                        event["drawCompleteUnixUs"] = unix_us.into();
                    }
                    self.smoke_listing_painted = self.smoke_listing_trace.len();
                }
            }
            if self.frames <= 3 {
                self.smoke_initial_max_ms = self.smoke_initial_max_ms.max(ms);
            }
            if self.frames > 3 {
                self.smoke_slowest_frame_ms = self.smoke_slowest_frame_ms.max(ms);
                if ms > 50.0 {
                    self.smoke_slow_frames += 1;
                }
            }
            // Diagnostics: from startup until both pane lists are first fully read (ms).
            if self.smoke_loaded_ms.is_none() && self.panes.iter().all(|p| !p.loading) {
                self.smoke_loaded_ms = Some(self.started.elapsed().as_millis() as u64);
            }
            if self.started.elapsed() < Duration::from_secs(seconds) {
                ctx.request_repaint_after(
                    Duration::from_secs(seconds).saturating_sub(self.started.elapsed()),
                );
            }
            if self.started.elapsed() >= Duration::from_secs(seconds) {
                if let Some(path) = &self.options.report {
                    // leftCount/rightCount = list items (drive items appended at the end are counted separately in leftDrives/rightDrives).
                    let items = |p: &Pane| p.entries.len() - p.drive_count();
                    let viewport = ctx.content_rect();
                    let native_scale = ctx.input(|i| i.viewport().native_pixels_per_point);
                    let folder_stats = |p: &Pane| {
                        let completed = p
                            .folder_auto_paths
                            .iter()
                            .filter_map(|path| p.folder_bytes.get(path));
                        let (count, bytes) = completed
                            .fold((0usize, 0u64), |(count, total), size| {
                                (count + 1, total.saturating_add(*size))
                            });
                        serde_json::json!({"completed":count,"pending":p.folder_auto_pending.len(),"bytes":bytes,"requests":p.folder_auto_requests,"scans":p.folder_auto_scans,"visited":p.folder_auto_visited,"reused":p.folder_auto_reused,"hints":p.folder_auto_hints,"displayed":p.folder_auto_paths.len()})
                    };
                    let mut report = serde_json::json!({"language":self.language,"frames":self.frames,"leftCount":items(&self.panes[0]),"rightCount":items(&self.panes[1]),"leftDrives":self.panes[0].drive_count(),"rightDrives":self.panes[1].drive_count(),"leftError":self.panes[0].error,"rightError":self.panes[1].error,"leftLoading":self.panes[0].loading,"rightLoading":self.panes[1].loading,"profile":self.profile,"runtime":"Rust","renderer":"OpenGL","foreground":self.smoke_foreground,"repaintCauses":self.smoke_repaint_causes,"slowestFrameMs":(self.smoke_slowest_frame_ms * 10.0).round() / 10.0,"slowFrames":self.smoke_slow_frames,"initialMaxFrameMs":self.smoke_initial_max_ms,"preparedLists":self.smoke_prepared_lists,"sharedPreparations":self.smoke_shared_preparations,"partialLists":self.smoke_partial_lists,"partialRows":self.smoke_partial_rows,"structuralLists":self.smoke_structural_lists,"insertedRows":self.smoke_inserted_rows,"removedRows":self.smoke_removed_rows,"firstListingMs":self.smoke_first_listing_ms,
                        "listingTimingColumns":["read","descriptions","sort","view","field","summary","apply"],"listingTimingUs":self.smoke_listing_timing,
                        "paneSummary":self.panes.each_ref().map(|p|p.summary.as_ref().map(|s|serde_json::json!({"bytes":s.bytes,"files":s.files,"folders":s.folders}))),"listingCache":self.listing_cache.report(),"startup":self.smoke_startup,"loadedMs":self.smoke_loaded_ms,"tipWindow":self.smoke_tip_window,"viewportPoints":[viewport.width(),viewport.height()],"nativePixelsPerPoint":native_scale,"pixelsPerPoint":ctx.pixels_per_point(),"folderSizes":[folder_stats(&self.panes[0]),folder_stats(&self.panes[1])],"folderLabelTrace":self.smoke_folder_labels.each_ref().map(FolderLabelTrace::report),"folderCacheEntries":self.folder_size_cache.len(),"folderCacheWatches":self.folder_size_cache.values().filter(|v|v.watch.is_some()).count()});
                    report["folderRows"]=serde_json::json!(self.panes.each_ref().map(|p|p.folder_sizes.iter().map(|(path,label)|
                        serde_json::json!({"path":path.to_string_lossy(),"label":label,"bytes":p.folder_bytes.get(path),"hintBytes":p.folder_hint_bytes.get(path),"pending":p.folder_auto_pending.contains_key(path)||p.folder_manual_pending.contains_key(path)})).collect::<Vec<_>>()));
                    report["frameSamplesMs"] = serde_json::json!(self.smoke_frame_samples_ms);
                    report["frameBeforeDiagnosticsMs"] =
                        serde_json::json!(self.smoke_before_diagnostics_ms);
                    report["frameDiagnosticsMs"] = serde_json::json!(self.smoke_diagnostics_ms);
                    report["listingTrace"] = serde_json::json!(self.smoke_listing_trace);
                    report["folderVisible"]=serde_json::json!(self.panes.each_ref().map(|p|{
                        let mut paths:Vec<_>=p.folder_auto_visible.iter().collect();paths.sort();
                        paths.into_iter().map(|path|serde_json::json!({"path":path.to_string_lossy(),"label":p.folder_size_display(path),"bytes":p.folder_bytes.get(path),"hintBytes":p.folder_hint_bytes.get(path)})).collect::<Vec<_>>()
                    }));
                    report["sharedEntryRows"] = serde_json::json!(Arc::ptr_eq(
                        &self.panes[0].entries.0,
                        &self.panes[1].entries.0
                    ));
                    report["entryCount"] =
                        serde_json::json!(self.panes.each_ref().map(|p| p.entries.len()));
                    report["thumbnailOutstanding"] =
                        self.thumbnail_outstanding.load(Ordering::Acquire).into();
                    report["thumbnailCacheBytes"] = self.image_bytes.into();
                    report["folderScheduler"] = self.folder_worker_stats.report();
                    report["folderFirstExactMs"] = serde_json::json!(
                        self.smoke_folder_labels
                            .each_ref()
                            .map(|t| &t.first_exact_ms)
                    );
                    report["folderTour"] = serde_json::json!(self.smoke_folder_tour);
                    report["folderPages"]=serde_json::json!(self.panes.each_ref().map(|p|serde_json::json!({"rows":p.page.rows,"columns":p.page.columns,"first":p.first_column})));
                    report["overlayPaths"] = self.overlay_icons.len().into();
                    report["overlaySharedTextures"] = self
                        .overlay_icons
                        .values()
                        .filter_map(|t| t.as_ref())
                        .map(|t| t.id())
                        .filter(|id| self.icon_pool_by_id.contains_key(id))
                        .collect::<HashSet<_>>()
                        .len()
                        .into();
                    report["sharedIconTextures"] = self.overlay_texture_pool.len().into();
                    report["aboutText"] = serde_json::json!(
                        self.msgboxes
                            .iter()
                            .find(|b| b.program_icon)
                            .map(|b| &b.text)
                    );
                    let _ = std::fs::write(
                        path,
                        serde_json::to_vec_pretty(&report).unwrap_or_default(),
                    );
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        // egui 0.33.3 reports the keyboard focus ID to AccessKit separately
        // from the per-pass widget list. Real mouse clicks on breadcrumb
        // chevrons exposed a focused ID missing from that list, causing the
        // Windows accesskit_consumer to panic and terminate NDR. Make the
        // invariant explicit: the focused node is always included in the
        // same accesskit tree update, without disabling screen-reader support.
        if let Some(focused_id) = ctx.memory(|memory| memory.focused()) {
            ctx.accesskit_node_builder(focused_id, |_| {});
        }
        #[cfg(feature = "allocation-audit")]
        crate::allocation_audit::renderer_probe(self.options.profile.as_deref(), ctx);
        // The close event is delivered once, even if egui repeats the layout pass.
        if !ctx.will_discard() && std::mem::take(&mut self.pending_close_request) {
            let working = self.native_jobs_busy();
            if working {
                self.confirm_close_while_working();
            }
            // Disk image creation receives a cancel request when necessary.
            let disk_busy = self.disk_copy_blocks_close();
            let vault_busy = self
                .vault_transfer
                .as_ref()
                .is_some_and(|job| job.finished.is_none());
            if vault_busy {
                self.status = self.vault_status(
                    "암호화 파일 전송을 완료하거나 취소한 후 종료하세요.",
                    "Finish or cancel the encrypted transfer before exiting.",
                );
            }
            let external_busy = self.external_copy_scope.is_some();
            let export_busy = self.list_export_busy();
            if external_busy || export_busy {
                self.status = self.language_pack.text(
                    "NDR.OP_JOB_FINISH_FIRST",
                    "Finish the current operation first.",
                );
            }
            if working || disk_busy || vault_busy || external_busy || export_busy {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            } else {
                // Freeze opens after handling this frame's input and navigation.
                #[cfg(feature = "winfsp-vault")]
                if vault_winfsp::VaultTreeMount::prepare_shutdown(
                    &self.vault_trees,
                    &self.vault_mounts,
                )
                .is_err()
                {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.status = self.vault_status(
                        "암호화 드라이브에 열린 파일이나 저장되지 않은 변경 사항이 있습니다. 외부 프로그램을 닫고 다시 종료해 주세요.",
                        "An encrypted drive has open files or unsaved changes. Close external applications before exiting.");
                }
            }
        }
        // Keep polling workers without explicit wake callbacks. A settled
        // local pane can use a slower safety heartbeat: user input, native
        // watches, listing results and folder-size results all wake it.
        let fast = self.panes.iter().any(|p| p.loading) || self.native_jobs_busy();
        // Protocol logs only change during remote I/O. WakeSender wakes
        // completion events even if a worker cleared busy immediately before
        // sending; idle connected panes need no extra periodic UI refresh.
        let interactive = self.panes.iter().any(|p| {
            p.remote_tabs.values().any(ftp_pane::RemoteTab::connecting)
                || p.remote
                    .as_ref()
                    .is_some_and(|r| r.busy.load(Ordering::Relaxed))
                || p.vault.is_some()
        }) || !self.original_dialogs.is_empty()
            || self.update_progress.is_some()
            || !self.vault_sessions.is_empty()
            || self.vault_transfer.is_some()
            || self.disk_copy_active()
            || self.password_request.is_some()
            || self.pending_shell_menu.is_some();
        #[cfg(feature = "winfsp-vault")]
        let interactive =
            interactive || !self.vault_trees.is_empty() || !self.vault_mounts.is_empty();
        let heartbeat = if fast {
            33
        } else if interactive {
            500
        } else {
            2000
        };
        ctx.request_repaint_after(Duration::from_millis(heartbeat));
    }
    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        self.cancel_list_find();
        for index in 0..2 {
            self.cancel_large_sort(index);
        }
        self.audio_preview.stop();
        self.flush_folder_tree_cache();
        for pane in &mut self.panes {
            if let Some((_, stop)) = pane.watch.take() {
                stop.cancel();
            }
            pane.listing_cancel.store(true, Ordering::Relaxed);
            pane.cancel_manual_folder_jobs();
            for cancel in pane.folder_auto_pending.values() {
                cancel.store(true, Ordering::Relaxed);
            }
        }
        self.folder_size_shutdown.store(true, Ordering::Relaxed);
        self.folder_size_queue.1.notify_all();
        self.vault_dialog = None;
        self.vault_transfer = None;
        #[cfg(feature = "winfsp-vault")]
        for mut mounted in self.vault_mounts.drain(..) {
            if let Err(error) = mounted.finish() {
                eprintln!("NDR WinFsp encrypted mount commit failed during shutdown: {error}");
            }
        }
        #[cfg(feature = "winfsp-vault")]
        for mut tree in self.vault_trees.drain(..) {
            if let Err(error) = tree.finish() {
                eprintln!("NDR WinFsp encrypted directory unmount at shutdown failed: {error}");
            }
        }
        for index in 0..2 {
            self.discard_vault(index);
        }
        self.vault_sessions.clear();
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.tool_cancel.store(true, Ordering::Relaxed);
        self.drive_watch_stop.store(true, Ordering::Relaxed);
        if let Some(password) = self.password_request.take() {
            let _ = password.reply.send(None);
        }
        // C# Closing: PruneMissing(ExecutableHistory, _lastCommandWorkingDirectory).
        let mut rows = self.settings.strings("ExecutableHistory");
        ndr::command_line::prune_missing(&mut rows, self.last_command_directory.as_deref());
        self.settings.set_strings("ExecutableHistory", rows);
        self.save();
        // Close each independent session, including inactive tabs. The
        // OS will release all remaining sockets when the process exits;
        // don't let an unresponsive server prevent normal shutdown.
        for pane in &mut self.panes {
            if let Some(remote) = pane.remote.take() {
                ftp_pane::close_later(remote);
            }
            for (_, slot) in std::mem::take(&mut pane.remote_tabs) {
                if let ftp_pane::RemoteTabState::Parked { remote, .. } = slot.state {
                    ftp_pane::close_later(remote);
                }
            }
        }
        // Cache is disposable: never let a slow volume hold up exit.
        let deadline = Instant::now() + Duration::from_millis(300);
        for done in self.folder_size_done.drain(..) {
            let _ = done.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        }
    }
}
/// Drive type is application text; volume labels are OS/user data.
fn localized_drive_kind(language: &compat::Language, kind: &str) -> String {
    match kind {
        "Removable" => language.text("NDR.UI_DRIVE_KIND_REMOVABLE", "Removable Disk"),
        "Fixed" => language.text("NDR.UI_DRIVE_KIND_FIXED", "Hard Disk"),
        "Network" => language.text("NDR.UI_DRIVE_KIND_NETWORK", "Network Drive"),
        "Ram" => language.text("NDR.UI_DRIVE_KIND_RAM", "RAM Disk"),
        "CDRom" => "CD/DVD".into(),
        "NoRootDirectory" => language.text("NDR.UI_DRIVE_KIND_NOROOT", "No root directory"),
        _ => language.text("NDR.UI_DRIVE_KIND_UNKNOWN", "Unknown drive"),
    }
}

/// Keep the shell's size rounding, but do not leak the OS language's byte
/// label into NDR's selected language for sizes below one KiB.
fn localized_byte_size(language: &compat::Language, bytes: u64) -> String {
    if bytes >= 1024 {
        return native::format_byte_size(bytes);
    }
    let unit = language.text("NDR.UI_SIZE_BYTES", "bytes");
    match language.code.as_str() {
        "ko" | "ja" => format!("{bytes}{unit}"),
        "en" if bytes == 1 => "1 byte".to_owned(),
        _ => format!("{bytes} {unit}"),
    }
}

#[test]
fn localized_byte_size_follows_selected_catalog() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages");
    for (code, expected) in [
        ("en", "15 bytes"),
        ("de", "15 Bytes"),
        ("ja", "15バイト"),
        ("ko", "15바이트"),
    ] {
        let lang = compat::Language::load(&root, code);
        assert_eq!(localized_byte_size(&lang, 15), expected);
        assert_eq!(
            localized_byte_size(&lang, 2048),
            native::format_byte_size(2048)
        );
    }
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < 4 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
