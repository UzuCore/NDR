//! Outer frame of C# MainWindow.xaml. The title banner absent from the original NexusFile (N logo, NDR, description line) is left out. Compare, checksum and remote are reached through menus.
//! Favorites row (BuildFavorites, add current location +, drive buttons), info bars below the panes (UpdatePaneInfoBars, folder/disk, file, extension),
//! AddInfoBarMenu/ToggleInfoBar, UpdateDiskCapacityAsync, bottom row (status text + function key bar).
//! Difference (HANDOFF): an English UI also shows in English the texts C# fixed to Korean.
use super::file_operation::n0;
use super::*;

/// Bounded per-pane volume queries. Allow a new direct disk to bypass
/// blocked UNC/mapped volumes, but never multiply queries to the same
/// volume. Reserve one of the three slots for direct-disk work.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DiskRequest {
    generation: u64,
    path: PathBuf,
    root: PathBuf,
    direct: bool,
    serial: u64,
}
#[derive(Default)]
pub(super) struct DiskQueue {
    next: u64,
    desired: Option<DiskRequest>,
    active: [Option<DiskRequest>; 3],
}
impl DiskQueue {
    fn request(&mut self, generation: u64, path: Option<PathBuf>) -> Option<DiskRequest> {
        let classified = path.map(|path| {
            let root = ndr::native::disk_capacity_root(&path).unwrap_or_else(|| path.clone());
            let direct = ndr::native::direct_disk_hint(&root);
            (path, root, direct)
        });
        self.request_classified(generation, classified)
    }
    fn request_classified(
        &mut self,
        generation: u64,
        path: Option<(PathBuf, PathBuf, bool)>,
    ) -> Option<DiskRequest> {
        if self.desired.as_ref().is_some_and(|r| {
            r.generation == generation
                && path.as_ref().is_some_and(|(p, root, direct)| {
                    p == &r.path && root == &r.root && *direct == r.direct
                })
        }) {
            return None;
        }
        self.next = self.next.wrapping_add(1);
        self.desired = path.map(|(path, root, direct)| DiskRequest {
            generation,
            path,
            root,
            direct,
            serial: self.next,
        });
        self.start()
    }
    fn start(&mut self) -> Option<DiskRequest> {
        let request = self.desired.as_ref()?;
        // Same volume can be an alias of the same blocking provider.
        // Do not start another query even when the folder changes.
        if self.active.iter().flatten().any(|r| r.root == request.root) {
            return None;
        }
        if !request.direct && self.active.iter().flatten().filter(|r| !r.direct).count() >= 2 {
            return None;
        }
        let slot = self.active.iter_mut().find(|s| s.is_none())?;
        *slot = Some(request.clone());
        Some(request.clone())
    }
    fn complete(
        &mut self,
        serial: u64,
        generation: u64,
        eligible: bool,
    ) -> (bool, Option<DiskRequest>) {
        let Some(slot) = self
            .active
            .iter_mut()
            .find(|s| s.as_ref().is_some_and(|r| r.serial == serial))
        else {
            return (false, None);
        };
        *slot = None;
        // Never publish an older request or an old listing generation.
        if !eligible
            || self
                .desired
                .as_ref()
                .is_some_and(|r| r.generation != generation)
        {
            self.desired = None;
        }
        let publish = self.desired.as_ref().is_some_and(|r| r.serial == serial);
        if publish {
            self.desired = None;
        }
        (publish, self.start())
    }
}
#[cfg(test)]
#[test]
fn batch2601_disk_queue_bypasses_slow_volumes_without_unbounded_workers() {
    let mut q = DiskQueue::default();
    let classify =
        |path: &str, root: &str, direct| Some((PathBuf::from(path), PathBuf::from(root), direct));
    let a = q
        .request_classified(1, classify("a/1", "a", false))
        .unwrap();
    for i in 2..100 {
        assert!(
            q.request_classified(i, classify("a/2", "a", false))
                .is_none()
        );
    }
    let b = q
        .request_classified(100, classify("b/1", "b", false))
        .unwrap();
    assert!(
        q.request_classified(101, classify("c/1", "c", false))
            .is_none()
    );
    let local = q
        .request_classified(102, classify("d/1", "d", true))
        .unwrap();
    assert_eq!(q.active.iter().flatten().count(), 3);
    assert_eq!(q.complete(local.serial, 102, true), (true, None));
    let newest = q
        .request_classified(103, classify("d/2", "d", true))
        .unwrap();
    assert!(
        q.request_classified(104, classify("d/3", "d", true))
            .is_none()
    );
    assert_eq!(q.complete(a.serial, 104, true), (false, None));
    let (publish, next) = q.complete(newest.serial, 104, true);
    assert!(!publish);
    let last = next.unwrap();
    assert_eq!(last.path, PathBuf::from("d/3"));
    assert!(
        q.request_classified(104, classify("d/3", "d", true))
            .is_none()
    );
    assert_eq!(q.complete(newest.serial, 104, true), (false, None));
    assert_eq!(q.complete(b.serial, 104, true), (false, None));
    assert_eq!(q.complete(last.serial, 104, true), (true, None));
    let x = q
        .request_classified(105, classify("x/1", "x", false))
        .unwrap();
    assert!(q.request_classified(105, None).is_none());
    assert_eq!(q.complete(x.serial, 105, false), (false, None));
    let y = q
        .request_classified(106, classify("y/1", "y", false))
        .unwrap();
    assert!(
        q.request_classified(107, classify("y/2", "y", false))
            .is_none()
    );
    assert_eq!(q.complete(y.serial, 108, true), (false, None));
    assert!(q.active.iter().all(Option::is_none));
}

/// A single uninterrupted update flow after the user approves the release.
pub(super) struct UpdateProgress {
    pub(super) tag: String,
    pub(super) phase: ndr::update::UpdatePhase,
    pub(super) downloaded: usize,
    pub(super) total: usize,
    pub(super) error: Option<String>,
    pub(super) failed_phase: Option<ndr::update::UpdatePhase>,
}

impl UpdateProgress {
    fn new(release: &ndr::update::GithubRelease) -> Self {
        Self {
            tag: release.tag.clone(),
            phase: ndr::update::UpdatePhase::Downloading,
            downloaded: 0,
            total: release.size,
            error: None,
            failed_phase: None,
        }
    }

    /// Download uses the release's expected size, not a timer.
    fn download_fraction(&self) -> Option<f32> {
        if self.total == 0 {
            return None;
        }
        super::progress_bar::ratio(self.downloaded.min(self.total) as u64, self.total as u64)
    }

    fn download_label(&self) -> String {
        let bytes = self.downloaded as f64 / 1048576.0;
        if self.total > 0 {
            let percent = if self.downloaded > self.total {
                "~100".to_owned()
            } else {
                format!(
                    "{}",
                    (self.download_fraction().unwrap_or(0.0) * 100.0).floor() as u32
                )
            };
            format!(
                "{percent}%  |  {bytes:.1} / {:.1} MiB",
                self.total as f64 / 1048576.0
            )
        } else {
            format!("{bytes:.1} MiB")
        }
    }

    fn fail(&mut self, message: String) {
        self.failed_phase = Some(self.phase);
        self.phase = ndr::update::UpdatePhase::Failed;
        self.error = Some(message);
    }
}

#[test]
fn update_download_progress_uses_the_release_bytes_in_every_phase() {
    use ndr::update::UpdatePhase;
    let mut p = UpdateProgress {
        tag: "test".into(),
        phase: UpdatePhase::Downloading,
        downloaded: 0,
        total: 1024,
        error: None,
        failed_phase: None,
    };
    assert_eq!(p.download_fraction(), Some(0.0));
    p.downloaded = 256;
    assert_eq!(p.download_fraction(), Some(0.25));
    assert!(p.download_label().starts_with("25%"));
    p.phase = UpdatePhase::Verifying;
    assert_eq!(
        p.download_fraction(),
        Some(0.25),
        "verification must not invent a completed download"
    );
    p.downloaded = 1024;
    for phase in [
        UpdatePhase::Verifying,
        UpdatePhase::Preparing,
        UpdatePhase::Installing,
    ] {
        p.phase = phase;
        assert_eq!(p.download_fraction(), Some(1.0));
        assert!(p.download_label().starts_with("100%"));
    }
    p.total = 0;
    assert_eq!(p.download_fraction(), None);
    assert!(!p.download_label().contains('%'));
}

/// The normal egui spinner requests an immediate repaint on every frame.
/// Progress changes much less frequently than the display rate. Paint a
/// time-stepped indicator; the panel schedules the next frame at 100 ms.
fn update_activity_indicator(ui: &mut egui::Ui) {
    let size = ui.spacing().interact_size.y.min(20.0);
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::hover());
    let tick = (ui.input(|i| i.time) * 10.0).floor() as usize % 8;
    let color = ui.visuals().strong_text_color();
    for dot in 0..8 {
        let angle = dot as f32 * std::f32::consts::TAU / 8.0;
        let point = rect.center() + egui::vec2(angle.cos(), angle.sin()) * (size * 0.33);
        let age = (tick + 8 - dot) % 8;
        ui.painter().circle_filled(
            point,
            (size * 0.085).max(1.0),
            color.gamma_multiply(1.0 - age as f32 * 0.10),
        );
    }
}

/// C# PaneState.UpdateSummary (counted once when the list is received).
#[derive(Clone, Debug, Default)]
pub(super) struct PaneSummary {
    pub folders: usize,
    pub files: usize,
    pub bytes: u64,
    /// (extension, count): count descending, ties by name (case-insensitive).
    pub extensions: Vec<(String, usize)>,
}

pub(super) fn summarize(entries: &[Entry]) -> PaneSummary {
    let mut summary = PaneSummary::default();
    // Preserve first spelling while aggregating in O(N) even when every
    // entry has a different extension. ASCII folding matches the old key.
    let mut extension_indices: HashMap<std::borrow::Cow<'_, str>, usize> = HashMap::new();
    let mut extensions: Vec<(String, usize)> = Vec::new();
    let mut last: Option<(&str, usize)> = None;
    // Original FUN_0048aa30 counts with FUN_007d2f80 every item of kind 1 and 3, so ".." is counted as a folder ("5 폴더" for four folders,
    // seen in the running original). Fixed: ".." (and drive items) are not counted.
    for entry in entries {
        if entry.drive || entry.is_parent() {
            continue;
        }
        if entry.is_dir {
            summary.folders += 1;
            continue;
        }
        summary.files += 1;
        summary.bytes = summary.bytes.saturating_add(entry.size);
        let extension = ndr::parity::list_extension(&entry.name);
        if let Some((_, i)) = last.filter(|(ext, _)| *ext == extension) {
            extensions[i].1 += 1;
            continue;
        }
        // Fold ASCII only (the original used eq_ignore_ascii_case). Use
        // a borrowed lookup for the usual lowercase extensions.
        let key = if extension.bytes().any(|c| c.is_ascii_uppercase()) {
            std::borrow::Cow::Owned(extension.to_ascii_lowercase())
        } else {
            std::borrow::Cow::Borrowed(extension)
        };
        let i = if let Some(&i) = extension_indices.get(key.as_ref()) {
            extensions[i].1 += 1;
            i
        } else {
            let i = extensions.len();
            extension_indices.insert(key, i);
            extensions.push((extension.to_owned(), 1));
            i
        };
        last = Some((extension, i));
    }
    extensions.sort_by_cached_key(|(name, count)| (std::cmp::Reverse(*count), name.to_lowercase()));
    summary.extensions = extensions;
    summary
}

#[test]
fn batch831_summary_preserves_first_extension_spelling_and_totals() {
    let entries: Vec<_> = (0..2000)
        .map(|i| Entry {
            path: (PathBuf::from(format!("file-{i}"))).into(),
            name: format!(
                "file-{i}{}",
                [".TXT", ".txt", ".PNG", ".png", ".\u{00df}", ".\u{0130}", ""][i / 9 % 7]
            ),
            is_dir: i % 41 == 0,
            size: i as u64,
            modified: None,
            hidden: false,
            attributes: 0,
            drive: i % 89 == 0,
        })
        .collect();
    let actual = summarize(&entries);
    let mut expected = PaneSummary::default();
    for entry in &entries {
        if entry.drive || entry.is_parent() {
            continue;
        }
        if entry.is_dir {
            expected.folders += 1;
            continue;
        }
        expected.files += 1;
        expected.bytes = expected.bytes.saturating_add(entry.size);
        let ext = ndr::parity::list_extension(&entry.name);
        if let Some((_, count)) = expected
            .extensions
            .iter_mut()
            .find(|(old, _)| old.eq_ignore_ascii_case(ext))
        {
            *count += 1;
        } else {
            expected.extensions.push((ext.to_owned(), 1));
        }
    }
    expected
        .extensions
        .sort_by_cached_key(|(name, count)| (std::cmp::Reverse(*count), name.to_lowercase()));
    assert_eq!(
        (
            actual.folders,
            actual.files,
            actual.bytes,
            actual.extensions
        ),
        (
            expected.folders,
            expected.files,
            expected.bytes,
            expected.extensions
        )
    );
}

/// Weak ownership ensures Arc::make_mut detaches the displayed entries
/// even for an in-place metadata edit. No old directory vector is kept alive.
pub(super) struct MarkedTotalsCache {
    entries: std::sync::Weak<Vec<Entry>>,
    marks: u64,
    totals: (usize, u64, bool),
}

/// Full contiguous selection is exactly the existing pane summary.
/// Arbitrary or invalid selections still use a single allocation-free scan.
fn marked_totals(pane: &Pane) -> (usize, u64, bool) {
    let first = usize::from(pane.entries.first().is_some_and(Entry::is_parent));
    let end = pane.entries.len().saturating_sub(pane.drive_count());
    let count = end.saturating_sub(first);
    if count != 0
        && pane.selected.len() == count
        && pane.selected.first() == Some(first)
        && pane.selected.last() == Some(end - 1)
    {
        if let Some(summary) = pane
            .summary
            .as_ref()
            .filter(|s| s.files + s.folders == count)
        {
            return (count, summary.bytes, summary.folders != 0);
        }
    }
    if pane.selected.len() < 2048 {
        return scan_marked_totals(pane);
    }
    let marks = pane.selected.revision();
    let mut cache = pane.marked_totals_cache.borrow_mut();
    if let Some(old) = cache.as_ref()
        && old.marks == marks
        && old.entries.as_ptr() == Arc::as_ptr(&pane.entries.0)
    {
        return old.totals;
    }
    let totals = scan_marked_totals(pane);
    *cache = Some(MarkedTotalsCache {
        entries: Arc::downgrade(&pane.entries.0),
        marks,
        totals,
    });
    totals
}

fn scan_marked_totals(pane: &Pane) -> (usize, u64, bool) {
    pane.selected
        .iter()
        .filter_map(|i| pane.entries.get(i))
        .filter(|e| !e.drive && !e.is_parent())
        .fold((0usize, 0u64, false), |(count, bytes, folder), e| {
            (
                count + 1,
                if e.is_dir {
                    bytes
                } else {
                    bytes.saturating_add(e.size)
                },
                folder || e.is_dir,
            )
        })
}

#[test]
fn cached_mark_totals_survive_noops_and_reject_every_row_or_mark_change() {
    let mut pane = Pane::new(PathBuf::from("C:/"), false);
    pane.entries = (0..8192)
        .map(|i| Entry {
            path: (PathBuf::from(format!("entry-{i}"))).into(),
            name: format!("entry-{i}.txt"),
            is_dir: i % 31 == 0,
            size: i as u64,
            modified: None,
            hidden: false,
            attributes: 32,
            drive: false,
        })
        .collect::<Vec<_>>()
        .into();
    pane.selected = (0..8192).step_by(2).chain([usize::MAX]).collect();
    let check = |p: &Pane| assert_eq!(marked_totals(p), scan_marked_totals(p));
    check(&pane);
    let old_rev = pane.selected.revision();
    assert!(!pane.selected.insert(2));
    assert!(!pane.selected.remove(&3));
    assert_eq!(pane.selected.revision(), old_rev);
    check(&pane);
    let old = Arc::downgrade(&pane.entries.0);
    pane.entries[2].size = u64::MAX - 100;
    assert!(
        old.upgrade().is_none(),
        "weak cache must not pin the old listing"
    );
    check(&pane);
    pane.entries[2].size = 17;
    pane.entries.swap(2, 3);
    check(&pane);
    pane.entries[2].drive = true;
    check(&pane);
    pane.entries[4] = Entry::parent_item(PathBuf::from("C:/"), None);
    check(&pane);
    pane.selected.remove(&0);
    pane.selected.insert(1);
    check(&pane);
    pane.selected = (1..8192).step_by(2).collect();
    check(&pane);
    let previous = pane.entries.clone();
    pane.entries[1].size = 10_000_000;
    check(&pane);
    pane.entries = previous;
    check(&pane);
    pane.entries.clear();
    check(&pane);
    pane.selected.clear();
    check(&pane);
}

#[test]
#[ignore = "controlled repeated selection status totals for 500k marked rows"]
fn cached_mark_totals_actual_ab() {
    let mut pane = Pane::new(PathBuf::from("C:/"), false);
    pane.entries = (0..1_000_000)
        .map(|i| Entry {
            path: (PathBuf::from(format!("entry-{i}"))).into(),
            name: format!("entry-{i}.txt"),
            is_dir: i % 31 == 0,
            size: i as u64,
            modified: None,
            hidden: false,
            attributes: 32,
            drive: false,
        })
        .collect::<Vec<_>>()
        .into();
    pane.selected = (0..1_000_000).step_by(2).collect();
    let expected = scan_marked_totals(&pane);
    assert_eq!(marked_totals(&pane), expected);
    let mut samples = [Vec::new(), Vec::new()];
    for round in 0..7 {
        for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            // A new mark set still needs one exact computation.
            pane.marked_totals_cache.borrow_mut().take();
            let t = Instant::now();
            for _ in 0..12 {
                let result = if mode == 0 {
                    scan_marked_totals(std::hint::black_box(&pane))
                } else {
                    marked_totals(std::hint::black_box(&pane))
                };
                assert_eq!(result, expected);
            }
            let elapsed = t.elapsed().as_secs_f64() * 1000.0;
            if round > 0 {
                samples[mode].push(elapsed);
            }
            eprintln!(
                "STATUS_TOTALS_AB mode={mode} round={round} frames=12 marked=500000 ms={elapsed:.3}"
            );
        }
    }
    samples.iter_mut().for_each(|s| s.sort_by(f64::total_cmp));
    eprintln!(
        "STATUS_TOTALS_MEDIAN old_ms={:.3} new_ms={:.3}",
        (samples[0][2] + samples[0][3]) / 2.0,
        (samples[1][2] + samples[1][3]) / 2.0
    );
}

#[test]
fn batch555_selection_totals_match_reference_without_allocating() {
    let mut pane = Pane::new(PathBuf::from("C:/"), false);
    let make = |name: &str, dir: bool, size: u64, drive: bool| Entry {
        path: (PathBuf::from(name)).into(),
        name: name.into(),
        is_dir: dir,
        size,
        modified: None,
        hidden: false,
        attributes: if dir { 16 } else { 0 },
        drive,
    };
    pane.entries = vec![
        Entry::parent_item(PathBuf::from("C:\\\\"), None),
        make("dir", true, 0, false),
        make("a.txt", false, 5, false),
        make("b.zip", false, 9, false),
        make("C:\\\\", true, 0, true),
    ]
    .into();
    pane.summary = Some(summarize(&pane.entries));
    for mask in 0..64 {
        pane.selected = (0..6).filter(|i| mask & (1 << i) != 0).collect();
        let marked: Vec<_> = pane
            .selected
            .iter()
            .filter_map(|i| pane.entries.get(i))
            .filter(|e| !e.drive && !e.is_parent())
            .collect();
        let expected = (
            marked.len(),
            marked.iter().filter(|e| !e.is_dir).map(|e| e.size).sum(),
            marked.iter().any(|e| e.is_dir),
        );
        assert_eq!(marked_totals(&pane), expected);
    }
}

impl App {
    /// NDR status text in the skin theme (the original has no status bar): overlaid for 4 seconds at the bottom left of the window (right above the function key row, `bottom_inset`)
    /// without shrinking the list area. A new text restarts the count. The text itself (self.status) is kept.
    pub(super) fn skin_status_overlay(
        &mut self,
        ctx: &egui::Context,
        bottom_inset: f32,
    ) -> Option<egui::Rect> {
        if self.status.is_empty() {
            self.status_seen = None;
            return None;
        }
        let now = Instant::now();
        let since = match &self.status_seen {
            Some((text, at)) if *text == self.status => *at,
            _ => {
                self.status_seen = Some((self.status.clone(), now));
                now
            }
        };
        let life = Duration::from_secs(4);
        let elapsed = now.saturating_duration_since(since);
        if elapsed >= life {
            return None;
        }
        ctx.request_repaint_after(life - elapsed);
        let visuals = ctx.style().visuals.clone();
        let font = egui::TextStyle::Body.resolve(&ctx.style());
        let screen = ctx.content_rect();
        let max_width = (screen.width() - 24.0).max(1.0);
        let mut job = egui::text::LayoutJob::simple(
            self.status.clone(),
            font,
            visuals.text_color(),
            max_width,
        );
        job.wrap.break_anywhere = true;
        job.wrap.max_rows = 3;
        let galley = ctx.fonts_mut(|f| f.layout_job(job));
        let size = galley.size() + egui::vec2(12.0, 6.0);
        let rect = egui::Rect::from_min_size(
            egui::pos2(
                screen.left() + 6.0,
                (screen.bottom() - bottom_inset - size.y - 4.0).round(),
            ),
            egui::vec2(size.x.ceil(), size.y.ceil()),
        );
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Tooltip,
            egui::Id::new("ndr-skin-status"),
        ));
        painter.rect(
            rect,
            2.0,
            visuals.window_fill(),
            visuals.window_stroke(),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            rect.min + egui::vec2(6.0, 3.0),
            galley,
            visuals.text_color(),
        );
        Some(rect)
    }

    /// Tooltip of original FUN_0042f27c work folder buttons: WORKFOLDER_SETHINT when empty, otherwise "path\nWORKFOLDER_UNSETHINT".
    pub(super) fn work_folder_hint(&self, index: usize) -> String {
        let path = self
            .settings
            .strings("WorkingFolders")
            .get(index)
            .cloned()
            .unwrap_or_default();
        if path.is_empty() {
            self.language_pack.text(
                "RES.WORKFOLDER_SETHINT",
                "Click to set a current folder as an work folder.",
            )
        } else {
            format!(
                "{path}\n{}",
                self.language_pack.text(
                    "RES.WORKFOLDER_UNSETHINT",
                    "Click right button to unset an work folder."
                )
            )
        }
    }

    /// Original FUN_0042fc84: a set slot goes to that folder (FUN_0042fdf0), an empty slot is set to the current folder without asking.
    pub(super) fn work_folder_click(&mut self, index: usize) {
        let path = self
            .settings
            .strings("WorkingFolders")
            .get(index)
            .cloned()
            .unwrap_or_default();
        if !path.is_empty() {
            self.prefixed_command(&format!("workOpen:{index}"));
            return;
        }
        let pane = &self.panes[self.active];
        if super::panes::is_drives(&pane.path) {
            return;
        }
        let current = match &pane.archive {
            Some(archive) => archive
                .file
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default(),
            None => pane.path.clone(),
        };
        self.set_work_folder(index, current.to_string_lossy().into_owned());
    }

    /// Original FUN_0042fe60: the right button clears that slot (without asking).
    pub(super) fn work_folder_clear(&mut self, index: usize) {
        let mut folders = self.settings.strings("WorkingFolders");
        folders.resize(5, String::new());
        folders[index].clear();
        self.settings.set_strings("WorkingFolders", folders);
        self.save();
    }

    /// C# LeftColumn/RightColumn star widths: LeftPaneWidth / (LeftPaneWidth + RightPaneWidth), 20-80%.
    pub(super) fn left_pane_ratio(&self) -> f32 {
        let value = |key: &str| {
            self.settings
                .values
                .get(key)
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(50.0)
        };
        let (left, right) = (value("LeftPaneWidth"), value("RightPaneWidth"));
        ((left / (left + right)) as f32).clamp(0.2, 0.8)
    }

    /// Dragging the divider (C# PaneDivider, original iVertThumb) and double-clicking it (original pmiFrameWidthSame = 50%): left % (20-80) and the rest.
    pub(super) fn set_left_pane_width(&mut self, percent: f64) {
        let left = percent.clamp(20.0, 80.0);
        self.settings
            .values
            .insert("LeftPaneWidth".into(), serde_json::json!(left));
        self.settings
            .values
            .insert("RightPaneWidth".into(), serde_json::json!(100.0 - left));
    }

    /// Original pVertBar (between the panes, DFM 0xa27870): five work folder buttons (Top 50 + 18*i, i-th cell of the skin workfolders_set/unset.png strip) and
    /// the DFM buttons bSelectAll (157), bClearSelection (179), bCopyToRight (219), bCopyToLeft (240), bSort (289, pmSort),
    /// bColCount (311, pmColCount), bSyncPathToLeft/Right (bSyncAddressClick). Images are cells of the skin vertbarbtns.png strip (cell table of FUN_0042cc2c
    /// [0,1,2,3,4,5,6,8]; buttons were matched by their cell images). Tooltips are [formMain] Hint.b....
    pub(super) fn vertical_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let set = self.toolbar_icon(ctx, "workfolders_set.png");
        let unset = self.toolbar_icon(ctx, "workfolders_unset.png");
        let folder_over = self.toolbar_icon(ctx, "workfolders_over.png");
        let strip = self.toolbar_icon(ctx, "vertbarbtns.png");
        let strip_over = self.toolbar_icon(ctx, "vertbarbtns_over.png");
        let folders = self.settings.strings("WorkingFolders");
        let area = ui.max_rect();
        // Child positions of the original pVertBar (DFM Left/Top relative to the bar's top left). Work folder buttons (FUN_0042f27c) have Left 0.
        let cell_at = |left: f32, y: f32, height: f32| {
            egui::Rect::from_min_size(
                egui::pos2(area.min.x + left, area.min.y + y),
                egui::vec2(16.0, height),
            )
        };
        let cell = |y: f32| cell_at(0.0, y, 16.0);
        // Original TNXPngButton SetNormalImage / SetOverImage: the same cell of the over strip while the pointer is over it.
        // (egui Image fits the whole strip's aspect ratio before applying uv, which squashes the cell, so the cell is painted directly.)
        // A disabled button (enabled = false) is drawn at half alpha (>> 1) without a disabled image, like state 2 of original TNXPngButton.Paint, and cannot be clicked.
        let image_button = |ui: &mut egui::Ui,
                            rect: egui::Rect,
                            normal: &Option<egui::TextureHandle>,
                            over: &Option<egui::TextureHandle>,
                            index: usize,
                            count: usize,
                            fallback: &str,
                            enabled: bool| {
            let texture = if enabled && ui.rect_contains_pointer(rect) {
                over.as_ref().or(normal.as_ref())
            } else {
                normal.as_ref()
            };
            match texture {
                Some(texture) => {
                    let uv = egui::Rect::from_min_max(
                        egui::pos2(index as f32 / count as f32, 0.0),
                        egui::pos2((index + 1) as f32 / count as f32, 1.0),
                    );
                    let sense = if enabled {
                        egui::Sense::click()
                    } else {
                        egui::Sense::hover()
                    };
                    let response = ui.interact(
                        rect,
                        ui.id()
                            .with(("ndr-vertbar-button", index, count, rect.top() as i32)),
                        sense,
                    );
                    ui.painter().image(
                        texture.id(),
                        rect,
                        uv,
                        if enabled {
                            Color32::WHITE
                        } else {
                            Color32::WHITE.gamma_multiply(0.5)
                        },
                    );
                    response
                }
                None => super::original_dialogs::put_enabled(
                    ui,
                    rect,
                    enabled,
                    egui::Button::new(RichText::new(fallback).size(10.0)).frame(false),
                ),
            }
        };
        for index in 0..5 {
            let assigned = folders.get(index).is_some_and(|p| !p.is_empty());
            let response = image_button(
                ui,
                cell(50.0 + 18.0 * index as f32),
                if assigned { &set } else { &unset },
                &folder_over,
                index,
                5,
                &(index + 1).to_string(),
                true,
            );
            let response = response.on_hover_text(self.work_folder_hint(index));
            if response.clicked() {
                self.work_folder_click(index);
            } else if response.secondary_clicked() {
                self.work_folder_clear(index);
            }
        }
        let hint = |app: &App, name: &str, fallback: &str| {
            app.language_pack
                .text(&format!("formMain.Hint.{name}"), fallback)
        };
        // Original DFM: (name, Left, Top, Height, strip cell). The two sync buttons are 16x12 at the very top of the bar (the image is clipped from the button's top left).
        // Fixed: previously the sync buttons were 16x16 at Top 345 and 363.
        // FUN_0042cc2c gives the cells by name order bSyncPathToRight, bSyncPathToLeft, bSelectAll, bClearSelection, bCopyToRight, bCopyToLeft,
        // bSort, bColCount = table 0x8e69b8 [0,1,2,3,4,5,6,8]. Fixed: the sync and copy buttons had each other's cells (guessed from the images).
        let buttons: [(&str, f32, f32, f32, usize, &str, &str); 8] = [
            (
                "bSyncPathToRight",
                1.0,
                6.0,
                12.0,
                0,
                "Left Path => Right Path",
                "→",
            ),
            (
                "bSyncPathToLeft",
                0.0,
                17.0,
                12.0,
                1,
                "Left Path <= Right Path",
                "←",
            ),
            ("bSelectAll", 0.0, 157.0, 16.0, 2, "Select All", "◆"),
            (
                "bClearSelection",
                0.0,
                179.0,
                16.0,
                3,
                "Clear Selection",
                "◇",
            ),
            ("bCopyToRight", 0.0, 219.0, 16.0, 4, "Copy To Right", "▶"),
            ("bCopyToLeft", 0.0, 240.0, 16.0, 5, "Copy To Left", "◀"),
            ("bSort", 1.0, 289.0, 16.0, 6, "Arrange", "≡"),
            ("bColCount", 1.0, 311.0, 16.0, 8, "Column", "⋮"),
        ];
        // Original FUN_0044532c (when a pane location changes, with two panes): bSyncPathToRight is enabled only when the left pane location is a local folder (1), bSyncPathToLeft for the right pane.
        let local = |index: usize| {
            let pane = &self.panes[index];
            pane.archive.is_none() && pane.remote.is_none() && !super::panes::is_drives(&pane.path)
        };
        let sync_enabled = [local(0), local(1)];
        for (name, left, y, height, image, fallback, glyph) in buttons {
            if area.min.y + y + height > area.max.y {
                break;
            }
            let tip = hint(self, name, fallback);
            let enabled = match name {
                "bSyncPathToRight" => sync_enabled[0],
                "bSyncPathToLeft" => sync_enabled[1],
                _ => true,
            };
            let rect = cell_at(left, y, height);
            // TNXPngButton draws its image (16x16) at the button's top left and clips outside the button.
            let response = ui
                .scope(|ui| {
                    ui.set_clip_rect(rect.intersect(ui.clip_rect()));
                    image_button(
                        ui,
                        cell_at(left, y, 16.0),
                        &strip,
                        &strip_over,
                        image,
                        10,
                        glyph,
                        enabled,
                    )
                })
                .inner
                .on_hover_text(tip);
            match name {
                // Original DropDownMenu pmSort / pmColCount: that menu below the button. The skin theme shows the sort and column items directly without submenus,
                // like the original pmSortPopup/pmColCountPopup.
                "bSort" | "bColCount" => {
                    super::skin_pane::menu_popup(&response).show(|ui| {
                        if name == "bSort" {
                            self.original_sort_popup(ui, self.language == "ko");
                        } else {
                            self.original_column_popup(ui, ctx);
                        }
                    });
                }
                _ if response.clicked() => self.vertical_bar_click(name, ctx),
                _ => {}
            }
        }
        // Original iVertThumb (TImage Left 3, Top = height - 25, 12x22, Center, akBottom, crHSplit): draws the skin vertthumb.png at its own size centered in that cell.
        // Like C# PaneDivider the whole bar takes the drag (the cursor is crHSplit over the whole bar too).
        if let Some(thumb) = self.toolbar_icon(ctx, "vertthumb.png") {
            // FUN_0042cc2c: Top = bar height - thumb height (22) - 4, Left 3.
            let frame = egui::Rect::from_min_size(
                egui::pos2(area.min.x + 3.0, area.max.y - 26.0),
                egui::vec2(12.0, 22.0),
            );
            let rect =
                egui::Rect::from_center_size(frame.center(), thumb.size_vec2().min(frame.size()));
            ui.painter().image(
                thumb.id(),
                rect,
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
    }

    /// Original pVertBar button OnClick: select all/none, copy left<->right (MSG_TOLEFT/TORIGHT confirmation), sync paths (bSyncAddressClick, Tag).
    pub(super) fn vertical_bar_click(&mut self, name: &str, ctx: &egui::Context) {
        match name {
            "bSelectAll" => {
                let shift = ctx.input(|i| i.modifiers.shift);
                self.original_button_select_all(shift);
            }
            "bClearSelection" => self.panes[self.active].selected.clear(),
            // Original bCopyToRightClick (0x42dd08) / bCopyToLeftClick (0x42dd30): holding Shift moves (skin theme).
            "bCopyToRight" | "bCopyToLeft" => {
                let moving = ctx.input(|i| i.modifiers.shift);
                self.original_copy_to_other(
                    if name == "bCopyToRight" { 0 } else { 1 },
                    moving,
                    ctx,
                );
            }
            "bSyncPathToRight" | "bSyncPathToLeft" => {
                let (from, to) = if name == "bSyncPathToRight" {
                    (0, 1)
                } else {
                    (1, 0)
                };
                // Original bSyncAddressClick (0x438458): only when the sending side is in local mode (0). If the receiving side is FTP it goes to the local folder like FUN_0048d6e4 (disconnecting).
                if self.panes[from].archive.is_none() && self.panes[from].remote.is_none() {
                    let path = self.panes[from].path.clone();
                    self.navigate(to, path, true);
                }
            }
            _ => {}
        }
    }

    /// C# ToggleInfoBar. The menu uses the original View menu check items miViewFolderInfoBar and miViewFileInfoBar (instead of the C# AddInfoBarMenu submenu).
    /// Fixed: original miViewExtensionInfoClick (0x434c20) is an empty function, so the extension info bar could not be toggled from the menu -> it toggles ShowExtensionInfoBar.
    pub(super) fn toggle_info_bar(&mut self, key: &str) {
        let default = key != "ShowExtensionInfoBar";
        let value = !self.settings.flag(key, default);
        self.settings.set_flag(key, value);
        if key == "ShowFolderDiskInfoBar" && value {
            self.update_disk_capacity(0);
            self.update_disk_capacity(1);
        }
        self.save();
    }

    /// In place of C# UpdateDiskCapacityAsync: original data of a local drive (not network, ready) (drive text, free, total). Dropped when another listing arrives.
    /// Inside an archive the original keeps the disk text of the drive that holds the archive file (only FTP hides it); previously it was hidden there.
    pub(super) fn update_disk_capacity(&mut self, index: usize) {
        let pane = &mut self.panes[index];
        pane.disk = None;
        // FTP and This PC do not display the folder's volume capacity.
        let path = if pane.remote.is_some() || super::panes::is_drives(&pane.path) {
            None
        } else {
            Some(match &pane.archive {
                Some(archive) => archive
                    .file
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| archive.file.clone()),
                None => pane.path.clone(),
            })
        };
        if let Some(request) = self.disk_queues[index].request(pane.generation, path) {
            self.start_disk_capacity(index, request);
        }
    }
    fn start_disk_capacity(&mut self, index: usize, request: DiskRequest) {
        let tx = self.async_tx.clone();
        let read = self.system.disk_info;
        let serial = request.serial;
        let started = thread::Builder::new()
            .name("ndr-disk-capacity".into())
            .spawn(move || {
                let disk = std::panic::catch_unwind(|| read(&request.path)).unwrap_or(None);
                let _ = tx.send(AsyncResult::DiskCapacity {
                    pane: index,
                    serial,
                    disk,
                });
            });
        if started.is_err() {
            // A failed thread creation must not strand the queue.
            self.finish_disk_capacity(index, serial, None);
        }
    }
    pub(super) fn finish_disk_capacity(
        &mut self,
        index: usize,
        serial: u64,
        disk: Option<(String, u64, u64)>,
    ) {
        let pane = &mut self.panes[index];
        let eligible = pane.remote.is_none()
            && !super::panes::is_drives(&pane.path)
            && self.settings.flag("ShowFolderDiskInfoBar", true);
        let (publish, next) = self.disk_queues[index].complete(serial, pane.generation, eligible);
        if publish {
            pane.disk = disk;
        }
        if let Some(request) = next {
            self.start_disk_capacity(index, request);
        }
    }

    /// Text of the original folder info bar (FUN_0048aa30 + FUN_0048b500 + FUN_00484b24): (FOLDERINFO, drive text, right text, tooltip).
    /// With marked items the right side is SELECTED_INFO (sum of file sizes, "+" when folders are included), otherwise drive text + DISKINFO_SHORT (free), and
    /// the tooltip is the DISKINFO_LONG (free, total) text without tags.
    pub(super) fn folder_info(&self, index: usize) -> (String, String, String, String) {
        let pane = &self.panes[index];
        let empty = PaneSummary::default();
        let summary = pane.summary.as_ref().unwrap_or(&empty);
        let res =
            |key: &str, fallback: &str| self.language_pack.text(&format!("RES.{key}"), fallback);
        let counts = ndr::markup::substitute(
            &res(
                "FOLDERINFO",
                "<c000000><b>%d</b></c> Folder, <c000000><b>%d</b></c> File (<b>%s</b>)",
            ),
            &[
                &summary.folders.to_string(),
                &summary.files.to_string(),
                &localized_byte_size(&self.language_pack, summary.bytes),
            ],
        );
        let (marked, bytes, has_folder) = marked_totals(pane);
        if marked != 0 {
            let plus = if has_folder { "+" } else { "" };
            let selected = ndr::markup::substitute(
                &res(
                    "SELECTED_INFO",
                    "Selected: <b>%d</b> objects (<b>%s</b> bytes)",
                ),
                &[
                    &marked.to_string(),
                    &format!("{}{plus}", n0(bytes as usize)),
                ],
            );
            return (counts, String::new(), selected, String::new());
        }
        match &pane.disk {
            Some((drive, free, total)) => {
                let (free, total) = (
                    localized_byte_size(&self.language_pack, *free),
                    localized_byte_size(&self.language_pack, *total),
                );
                let short = format!("<c000000><b>{free}</b></c>");
                let long = ndr::markup::substitute(
                    &res(
                        "DISKINFO_LONG",
                        "<c000000><b>%s</b></c> Free (Total <b>%s</b>)",
                    ),
                    &[&free, &total],
                );
                (counts, drive.clone(), short, ndr::markup::plain_text(&long))
            }
            _ => (counts, String::new(), String::new(), String::new()),
        }
    }

    /// Original FUN_0040e138(text, list) -> TfMessage FUN_0044a1d4: shows a black text window (WS_EX_LAYERED, text size + 40) centered on that list and
    /// closes it with Timer1 (3000 ms). A click closes it at once (OnClick).
    pub(super) fn pane_message(&mut self, index: usize, text: impl Into<String>) {
        self.pane_message = Some((text.into(), index.min(1), Instant::now()));
    }

    pub(super) fn pane_message_ui(&mut self, ctx: &egui::Context) {
        let Some((text, index, shown)) = self.pane_message.clone() else {
            return;
        };
        if shown.elapsed() >= Duration::from_millis(3000) {
            self.pane_message = None;
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(3000).saturating_sub(shown.elapsed()));
        let pane = self.pane_rects[index];
        let center = if pane.is_positive() {
            pane.center()
        } else {
            ctx.content_rect().center()
        };
        let response = egui::Area::new(egui::Id::new("ndr-pane-message"))
            .order(egui::Order::Foreground)
            .fixed_pos(center)
            .pivot(egui::Align2::CENTER_CENTER)
            .interactable(true)
            .show(ctx, |ui| {
                // Original FUN_004495ec (TfMessage paint, UpdateLayeredWindow): a rounded rectangle (20x20 arcs) filled ARGB 0xBB222222, the text in
                // the form font (Tahoma -19 px = 14 pt) made bold, drawn black and then white one pixel up-left (a 1 px shadow).
                // Previously a darker, less rounded box with regular 17 px text and no shadow.
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(0x22, 0x22, 0x22, 0xBB))
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::symmetric(20, 20))
                    .show(ui, |ui| {
                        let font = egui::FontId::new(
                            14.0 * 96.0 / 72.0,
                            egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into()),
                        );
                        let galley =
                            ui.fonts_mut(|f| f.layout_no_wrap(text.clone(), font, Color32::WHITE));
                        let (rect, _) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
                        ui.painter().galley_with_override_text_color(
                            rect.min + egui::vec2(1.0, 1.0),
                            galley.clone(),
                            Color32::BLACK,
                        );
                        ui.painter().galley(rect.min, galley, Color32::WHITE);
                    })
            })
            .response;
        if response.interact(egui::Sense::click()).clicked() {
            self.pane_message = None;
        }
    }

    /// Preserve the original info-bar preparation without generating
    /// the text or enumerating marks for rows that are never drawn.
    pub(super) fn ensure_info_data(&mut self, index: usize) {
        if self.panes[index].summary.is_none() {
            let summary = summarize(&self.panes[index].entries);
            self.panes[index].summary = Some(summary);
        }
        if self.panes[index].view.cells.len() != self.panes[index].entries.len() {
            self.compute_view(index);
        }
    }

    /// C# UpdatePaneInfoBars: (folder/disk, file, extension) texts.
    #[cfg(test)]
    pub(super) fn info_texts(&mut self, index: usize) -> [String; 3] {
        self.info_texts_for(index, [true; 3])
    }

    pub(super) fn info_texts_for(&mut self, index: usize, shown: [bool; 3]) -> [String; 3] {
        self.ensure_info_data(index);
        let unit = self.settings.text("SizeUnit", "Auto");
        let thousands = self.settings.flag("UseThousandsSeparator", true);
        let size = |bytes: u64| ndr::parity::format_size(bytes, &unit, thousands);
        let pane = &self.panes[index];
        let empty = PaneSummary::default();
        let summary = pane.summary.as_ref().unwrap_or(&empty);
        let folder = if !shown[0] {
            String::new()
        } else if super::panes::is_drives(&pane.path) {
            // C# UpdatePaneInfoBars: "::drives::" and N drives (no disk text).
            let count = pane.entries.len();
            format!(
                "{} · {}",
                pane.path.display(),
                self.catalog("NDR.UI_PANE_DRIVE_COUNT", "드라이브 {0}개", "Drives {0}")
                    .replace("{0}", &count.to_string())
            )
        } else {
            let (counts, drive, right, _) = self.folder_info(index);
            if right.is_empty() {
                counts
            } else {
                format!("{counts}  {drive}{right}")
            }
        };
        let pane = &self.panes[index];
        let original_file = if !shown[1] || pane.loading && pane.pending_local_navigation.is_none()
        {
            None
        } else {
            match self.file_info(index) {
                Some(text) => Some(text),
                None if !super::panes::is_drives(&pane.path) => Some(String::new()),
                None => None,
            }
        };
        // DataGrid selection (marked items, otherwise the cursor item).
        // Most frames use the focused file text and hide extensions. The
        // old path allocated all marked indices even in that case.
        let selected: Vec<usize> = if !shown[2] && (!shown[1] || original_file.is_some())
            || pane.loading && pane.pending_local_navigation.is_none()
        {
            vec![]
        } else if pane.selected.is_empty() {
            pane.entries
                .get(pane.cursor)
                .map(|_| vec![pane.cursor])
                .unwrap_or_default()
        } else {
            pane.selected
                .iter()
                .filter(|i| *i < pane.entries.len())
                .collect()
        };
        let modified = |row: usize| {
            pane.entries
                .get(row)
                .filter(|_| row < pane.view.cells.len())
                .map(|e| {
                    pane.view.display_row(row, e).refs()[DetailColumn::Modified.index()].to_string()
                })
                .unwrap_or_default()
        };
        let file = if !shown[1] {
            String::new()
        } else {
            match selected.as_slice() {
                _ if original_file.is_some() => original_file.unwrap_or_default(),
                [] => self.catalog(
                    "NDR.UI_PANE_NO_SELECTION",
                    "선택된 항목 없음",
                    "No selection",
                ),
                [row] => {
                    let entry = &pane.entries[*row];
                    let description = pane
                        .descriptions
                        .get(&entry.name.to_lowercase())
                        .filter(|d| !d.trim().is_empty())
                        .map(|d| format!(" · {d}"))
                        .unwrap_or_default();
                    if entry.is_dir {
                        format!(
                            "{} · {} · {}{description}",
                            entry.name,
                            self.catalog("NDR.UI_PANE_FOLDER", "폴더", "Folder"),
                            modified(*row)
                        )
                    } else {
                        format!(
                            "{} · {} · {}{description}",
                            entry.name,
                            size(entry.size),
                            modified(*row)
                        )
                    }
                }
                rows => {
                    let files: Vec<&Entry> = rows
                        .iter()
                        .map(|r| &pane.entries[*r])
                        .filter(|e| !e.is_dir)
                        .collect();
                    let bytes = files
                        .iter()
                        .fold(0u64, |total, e| total.saturating_add(e.size));
                    let folders = rows.len() - files.len();
                    self.catalog(
                        "NDR.UI_PANE_SELECTION_SUMMARY",
                        "선택 {0}개 · 파일 {1}개 · 폴더 {2}개 · {3}",
                        "Selected {0} · Files {1} · Folders {2} · {3}",
                    )
                    .replace("{0}", &n0(rows.len()))
                    .replace("{1}", &n0(files.len()))
                    .replace("{2}", &n0(folders))
                    .replace("{3}", &size(bytes))
                }
            }
        };
        if !shown[2] {
            return [folder, file, String::new()];
        }
        let count = |n: usize| {
            self.catalog("NDR.UI_PANE_EXTENSION_COUNT", "{0}개", "{0}")
                .replace("{0}", &n0(n))
        };
        let mut selected_files = selected
            .iter()
            .map(|r| &pane.entries[*r])
            .filter(|e| !e.is_dir)
            .peekable();
        let extension = if selected_files.peek().is_some() {
            // Only the first four groups are displayed. Count those exact
            // groups without retaining or searching thousands of others.
            let no_extension = self.catalog(
                "NDR.UI_PANE_NO_EXTENSION",
                "(확장자 없음)",
                "(no extension)",
            );
            let mut groups: Vec<(&str, usize)> = Vec::with_capacity(4);
            for entry in selected_files {
                let ext = ndr::parity::list_extension(&entry.name);
                let key = if ext.is_empty() {
                    no_extension.as_str()
                } else {
                    ext
                };
                let can_add = groups.len() < 4;
                match groups.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(key)) {
                    Some((_, n)) => *n += 1,
                    None if can_add => groups.push((key, 1)),
                    None => {}
                }
            }
            groups
                .iter()
                .take(4)
                .map(|(k, n)| format!("{k} {}", count(*n)))
                .collect::<Vec<_>>()
                .join(" · ")
        } else {
            let no_extension = self.catalog(
                "NDR.UI_PANE_NO_EXTENSION",
                "(확장자 없음)",
                "(no extension)",
            );
            summary
                .extensions
                .iter()
                .take(4)
                .map(|(k, n)| {
                    let caption = if k.is_empty() {
                        no_extension.as_str()
                    } else {
                        k.as_str()
                    };
                    format!("{caption} {}", count(*n))
                })
                .collect::<Vec<_>>()
                .join(" · ")
        };
        let extension = if extension.is_empty() {
            self.catalog(
                "NDR.UI_PANE_NO_EXTENSION_INFO",
                "확장자 정보 없음",
                "No extension information",
            )
        } else {
            extension
        };
        [folder, file, extension]
    }

    /// C# LeftInfoBars (columns 2* : 1.4* : 1, faint 10pt text, ellipsis when clipped, tooltip = full text).
    pub(super) fn info_bars(&mut self, ui: &mut egui::Ui, index: usize) {
        let shown = [
            self.settings.flag("ShowFolderDiskInfoBar", true),
            self.settings.flag("ShowFileInfoBar", true),
            self.settings.flag("ShowExtensionInfoBar", false),
        ];
        if !shown.iter().any(|s| *s) {
            return;
        }
        let texts = self.info_texts_for(index, shown);
        let width = ui.available_width() - 6.0;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add_space(3.0);
            ui.spacing_mut().item_spacing.x = 0.0;
            for (column, (text, weight)) in texts.iter().zip([2.0, 1.4, 1.0]).enumerate() {
                let cell = width * weight / 4.4 - if column > 0 { 10.0 } else { 0.0 };
                if column > 0 {
                    ui.add_space(10.0);
                }
                if shown[column] && column == 0 && !super::panes::is_drives(&self.panes[index].path)
                {
                    self.folder_info_cell(ui, index, cell);
                } else if shown[column] && column == 1 {
                    let mut job = super::original_dialogs::markup_job(
                        text,
                        10.0,
                        ui.visuals().weak_text_color(),
                        ui.visuals().panel_fill,
                        cell,
                    );
                    job.wrap.max_rows = 1;
                    job.wrap.break_anywhere = true;
                    ui.add_sized([cell, 14.0], egui::Label::new(job))
                        .on_hover_text(ndr::markup::plain_text(text));
                } else if shown[column] {
                    ui.add_sized(
                        [cell, 14.0],
                        egui::Label::new(RichText::new(text).size(10.0).weak()).truncate(),
                    )
                    .on_hover_text(text);
                } else {
                    ui.add_space(cell);
                }
            }
        });
    }
    /// Original file info bar (FUN_0048a5cc, label 0x34c): "size  |  date  |  attributes" of the focused item, followed by
    /// "  |  <c6B9FFF>description</c>" when there is a description, otherwise "  |  name". Size via FloatToStrF(ffNumber, 0 digits), FOLDER for folders without a size,
    /// date via FormatFileTime(2) = "%.4d-%.2d-%.2d %.2d:%.2d" (local time), attributes via GetAttrString = A/H/R/S in "____".
    pub(super) fn file_info(&self, index: usize) -> Option<String> {
        let pane = &self.panes[index];
        let entry = pane.entries.get(pane.cursor)?;
        if super::panes::is_drives(&pane.path) || entry.drive {
            // Drive item (+0x3c == 4): a fixed disk shows "%s (%s:)  |  %s  |  %s %s / %s" (DISKFREE), others "%s (%s:)  |  %s".
            // Keep the volume name supplied by Windows, but translate the drive type.
            let (name, kind, sizes) = pane.drive_infos.get(entry.path.as_path().as_ref())?;
            let letter = entry.name.chars().next()?.to_ascii_uppercase();
            let kind_name = localized_drive_kind(
                &self.language_pack,
                [
                    "Unknown",
                    "NoRootDirectory",
                    "Removable",
                    "Fixed",
                    "Network",
                    "CDRom",
                    "Ram",
                ]
                .get(*kind as usize)
                .copied()
                .unwrap_or("Unknown"),
            );
            return Some(match sizes {
                Some((free, total)) if matches!(*kind, 2..=4) => {
                    format!(
                        "{name} ({letter}:)  |  {kind_name}  |  {} / {}",
                        localized_byte_size(&self.language_pack, *free),
                        localized_byte_size(&self.language_pack, *total)
                    )
                }
                _ => format!("{name} ({letter}:)  |  {kind_name}"),
            });
        }
        let size = if entry.is_dir {
            // Original: a counted folder shows the item size (bytes) via FloatToStrF(ffNumber, 0 digits), the same thousands format as files.
            match pane.folder_bytes.get(entry.path.as_path().as_ref()) {
                Some(bytes) => n0(*bytes as usize),
                None => self.language_pack.text("RES.FOLDER", "Folder"),
            }
        } else {
            n0(entry.size as usize)
        };
        let date = entry
            .modified
            .map(|t| {
                chrono::DateTime::<chrono::Local>::from(t)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_default();
        let attributes = ndr::listing::attr_string(entry.attributes);
        let mut text = format!("{size}  |  {date}  |  {attributes}");
        match pane
            .descriptions
            .get(&entry.name.to_lowercase())
            .filter(|d| !d.is_empty())
        {
            Some(description) => text.push_str(&format!("  |  <c6B9FFF>{description}</c>")),
            None => text.push_str(&format!("  |  {}", entry.name)),
        }
        Some(text)
    }

    /// Layout of the original folder info bar: FOLDERINFO on the left, free space (or selection info) at the right end, the drive text before it.
    /// Like FUN_0048b500 the drive text is emptied when (cell width - left text - right text - 18) <= drive text width. Tooltip = DISKINFO_LONG.
    fn folder_info_cell(&self, ui: &mut egui::Ui, index: usize, width: f32) {
        let (counts, drive, right, hint) = self.folder_info(index);
        let color = ui.visuals().weak_text_color();
        let back = ui.visuals().panel_fill;
        let font = egui::FontId::proportional(10.0);
        let (left, mut drive, right) = ui.fonts_mut(|fonts| {
            (
                fonts.layout_job(super::original_dialogs::markup_job(
                    &counts,
                    10.0,
                    color,
                    back,
                    f32::INFINITY,
                )),
                fonts.layout_no_wrap(drive, font.clone(), color),
                fonts.layout_job(super::original_dialogs::markup_job(
                    &right,
                    10.0,
                    color,
                    back,
                    f32::INFINITY,
                )),
            )
        });
        if width - left.size().x - right.size().x - 18.0 <= drive.size().x {
            drive = ui.fonts_mut(|fonts| fonts.layout_no_wrap(String::new(), font, color));
        }
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(width, 14.0), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        let top = rect.top() + (rect.height() - left.size().y) / 2.0;
        painter.galley(egui::pos2(rect.left(), top), left.clone(), color);
        let right_x = rect.right() - right.size().x;
        painter.galley(egui::pos2(right_x - drive.size().x, top), drive, color);
        painter.galley(egui::pos2(right_x, top), right, color);
        let tip = if hint.is_empty() {
            ndr::markup::plain_text(&counts)
        } else {
            hint
        };
        response.on_hover_text(tip);
    }
}

impl App {
    fn update_text(&self, key: &str, fallback: &str) -> String {
        self.language_pack
            .text(&format!("NDRUpdate.{key}"), fallback)
    }

    /// C# CheckForUpdatesAsync (first part): a notice when there is no feed, an error when it is not HTTPS, otherwise fetch it separately.
    pub(super) fn check_for_updates(&mut self) {
        self.start_update_check(false);
    }

    /// silent = the original quiet check ([+0x54] == 1, at startup): only the result is used, without notice or error boxes.
    pub(super) fn start_update_check(&mut self, silent: bool) {
        if self.update_progress.is_some() {
            return;
        }
        if let Some(pending) = self.update_check_pending.as_mut() {
            *pending &= silent;
            return;
        }
        // Production updates always use the official endpoint. Keep the
        // injectable feed only in unit tests, not as a public preference.
        let configured = if cfg!(test) {
            self.settings.text("UpdateManifestUrl", "")
        } else {
            String::new()
        };
        let feed = if configured.trim().is_empty() {
            ndr::update::GITHUB_LATEST_URL.to_owned()
        } else {
            configured.trim().to_owned()
        };
        // Fixed: feed[..8] panicked when byte 8 fell inside a multi-byte character.
        let https = feed
            .get(..8)
            .is_some_and(|head| head.eq_ignore_ascii_case("https://"))
            && feed
                .get(8..)
                .is_some_and(|rest| !rest.trim_start_matches('/').is_empty());
        if !https {
            if silent {
                return;
            }
            let message = self.update_text("FeedHttpsRequired", "The update feed must use HTTPS.");
            return self.system_box(
                "NDR",
                &message,
                ndr::msgbox::MB_OK | ndr::msgbox::MB_ICONEXCLAMATION,
                |_, _, _| {},
            );
        }
        let (get, tx) = (self.http_get, self.async_tx.clone());
        self.update_check_pending = Some(silent);
        if let Err(error) = thread::Builder::new()
            .name("ndr-update-check".into())
            .spawn(move || {
                let _ = tx.send(AsyncResult::Update(
                    get(&feed, ndr::update::MAX_MANIFEST_BYTES),
                    silent,
                ));
            })
        {
            self.update_check_pending = None;
            if !silent {
                self.error_notice_operation(
                    self.language_pack.text("NDR.UPD_TITLE", "NDR Update"),
                    error.to_string(),
                );
            }
        }
    }

    /// C# CheckForUpdatesAsync (second part). Errors use an "NDR" warning box like RunSafely, notices an information box.
    /// For the quiet check (original FUN_00441dd8 0x441e3d), a newer version only shows the menu bar button (tbNewUpdateAvailable) and nothing else happens.
    fn start_github_download(&mut self, release: ndr::update::GithubRelease) {
        if self.update_progress.is_some() {
            return;
        }
        self.update_progress = Some(UpdateProgress::new(&release));
        self.status = self
            .catalog(
                "NDR.UPD_DOWNLOAD_ACTIVE",
                "NDR {0} 다운로드 중...",
                "Downloading NDR {0}...",
            )
            .replace("{0}", &release.tag);
        let (get, tx) = (self.http_get, self.async_tx.clone());
        thread::spawn(move || {
            let progress_tx = tx.clone();
            let phase_tx = tx.clone();
            let mut last_reported = 0usize;
            let mut last_report_time = std::time::Instant::now();
            let fetch = |url: &str, max: usize| {
                if std::ptr::fn_addr_eq(
                    get,
                    native::https_get
                        as fn(
                            &str,
                            usize,
                        )
                            -> Result<ndr::update::HttpResponse, ndr::update::HttpError>,
                ) {
                    let response = native::https_get_with_progress(url, max, |bytes, _| {
                        if bytes > last_reported
                            && (last_reported == 0
                                || bytes.saturating_sub(last_reported) >= 256 * 1024
                                || last_report_time.elapsed() >= Duration::from_millis(100)
                                || bytes == release.size)
                        {
                            last_reported = bytes;
                            last_report_time = std::time::Instant::now();
                            let _ = progress_tx.send(AsyncResult::UpdateProgress {
                                downloaded: bytes,
                                total: release.size,
                            });
                        }
                    });
                    if let Ok(ref response) = response {
                        let _ = progress_tx.send(AsyncResult::UpdateProgress {
                            downloaded: response.body.len(),
                            total: release.size,
                        });
                    }
                    response
                } else {
                    let result = get(url, max);
                    if let Ok(ref response) = result {
                        let _ = progress_tx.send(AsyncResult::UpdateProgress {
                            downloaded: response.body.len(),
                            total: release.size,
                        });
                    }
                    result
                }
            };
            let result =
                ndr::update::download_github_update_with_progress(&release, fetch, |phase| {
                    let _ = phase_tx.send(AsyncResult::UpdatePhase(phase));
                });
            let _ = tx.send(AsyncResult::UpdatePackage(result));
        });
    }

    pub(super) fn update_package_done(
        &mut self,
        result: Result<PathBuf, String>,
        ctx: &egui::Context,
    ) {
        match result {
            Err(message) => {
                if let Some(progress) = self.update_progress.as_mut() {
                    progress.fail(message);
                }
            }
            Ok(archive) => {
                self.status = self.catalog(
                    "NDR.UPD_STARTING",
                    "다운로드와 무결성 검사 완료. 설치를 시작합니다.",
                    "Download and integrity check complete. Starting installation.",
                );
                if let Some(progress) = self.update_progress.as_mut() {
                    progress.phase = ndr::update::UpdatePhase::Installing;
                }
                match (self.update_launcher)(&archive, &self.language_pack) {
                    Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                    Err(message) => {
                        if let Some(progress) = self.update_progress.as_mut() {
                            progress.fail(message);
                        }
                    }
                }
            }
        }
    }

    /// A single persistent progress panel, with genuine downloaded byte counts.
    pub(super) fn update_progress_ui(&mut self, ctx: &egui::Context) {
        use ndr::update::UpdatePhase;
        let Some(progress) = self.update_progress.as_ref() else {
            return;
        };
        let active = progress.phase != UpdatePhase::Failed;
        let screen = ctx.content_rect();
        let width = (screen.width() - 32.0).clamp(160.0, 400.0);
        let mut dismiss = !active
            && self.original_dialogs.is_empty()
            && self.msgboxes.is_empty()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        let title = self.catalog("NDR.UPD_TITLE", "NDR 업데이트", "NDR Update");
        let window_id = egui::Id::new("ndr-update-progress");
        super::keep_opaque(ctx, window_id);
        egui::Window::new(&title)
            .id(window_id)
            .title_bar(false)
            .frame(egui::Frame::popup(&ctx.style()))
            .collapsible(false)
            .resizable(false)
            // Anchoring makes egui windows immovable. Keep the original
            // centered starting location while allowing title-bar dragging.
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(screen.center())
            .movable(true)
            .min_width(width)
            .max_width(width)
            .min_height(0.0)
            .default_height((screen.height() - 52.0).max(80.0))
            .max_height((screen.height() - 52.0).max(80.0))
            .show(ctx, |ui| {
                // The non-resizable window sizes to its content; this is
                // available layout space, not a minimum body height. Restore
                // it when a previously small viewport grows again.
                ui.set_max_height((screen.height() - 52.0).max(80.0));
                // An active update remains non-dismissible, as before.
                if super::popup_title_row(ui, &title, Some(width), !active).0 {
                    dismiss = true;
                }
                // Window-level scrolling reserves the default 420pt body
                // even for a single short progress row. Shrink the body to
                // actual content instead; only long translations/errors scroll.
                ui.spacing_mut().item_spacing.y = 4.0;
                egui::ScrollArea::vertical()
                    .id_salt("ndr-update-body")
                    .max_width(width)
                    .max_height((screen.height() - if active { 64.0 } else { 94.0 }).max(48.0))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.add_space(2.0);
                        ui.heading(format!("NDR  {}", progress.tag));
                        if matches!(
                            progress.phase,
                            UpdatePhase::Preparing | UpdatePhase::Installing
                        ) {
                            ui.label(self.catalog(
                                "NDR.UPD_VERIFIED_INIT",
                                "검증된 업데이트를 안전하게 설치합니다.",
                                "Securely installing the verified update.",
                            ));
                        }
                        ui.add_space(2.0);
                        let active_phase = if progress.phase == UpdatePhase::Failed {
                            progress.failed_phase.unwrap_or(UpdatePhase::Downloading)
                        } else {
                            progress.phase
                        };
                        let step = match active_phase {
                            UpdatePhase::Downloading => 0,
                            UpdatePhase::Verifying => 1,
                            UpdatePhase::Preparing => 2,
                            UpdatePhase::Installing | UpdatePhase::Failed => 3,
                        };
                        let stages = [
                            self.catalog("NDR.UPD_STEP_DOWNLOAD", "다운로드", "Download"),
                            self.catalog("NDR.UPD_STEP_VERIFY", "무결성 검사", "Integrity"),
                            self.catalog("NDR.UPD_STEP_PREPARE", "설치 준비", "Prepare"),
                            self.catalog(
                                "NDR.UPD_STEP_INSTALL",
                                "설치 및 재시작",
                                "Install and restart",
                            ),
                        ];
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            for (index, label) in stages.iter().enumerate() {
                                let label = if index < step {
                                    format!("✓ {label}")
                                } else if index == step && progress.phase == UpdatePhase::Failed {
                                    format!("× {label}")
                                } else if index == step {
                                    format!("● {label}")
                                } else {
                                    format!("○ {label}")
                                };
                                ui.label(if index <= step {
                                    egui::RichText::new(label).strong()
                                } else {
                                    egui::RichText::new(label).weak()
                                });
                            }
                        });
                        ui.add_space(2.0);
                        match progress.phase {
                            UpdatePhase::Downloading => {
                                ui.add(super::progress_bar::bar(
                                    progress.download_fraction(),
                                    12.0,
                                ));
                                ui.label(egui::RichText::new(progress.download_label()).small());
                            }
                            UpdatePhase::Verifying
                            | UpdatePhase::Preparing
                            | UpdatePhase::Installing => {
                                ui.horizontal_wrapped(|ui| {
                                    update_activity_indicator(ui);
                                    ui.add(
                                        egui::Label::new(match progress.phase {
                                            UpdatePhase::Verifying => self.catalog(
                                                "NDR.UPD_VERIFY_HASH",
                                                "SHA-256 무결성을 확인하고 있습니다...",
                                                "Verifying SHA-256...",
                                            ),
                                            UpdatePhase::Preparing => self.catalog(
                                                "NDR.UPD_PREPARING",
                                                "설치 패키지를 준비하고 있습니다...",
                                                "Preparing package...",
                                            ),
                                            _ => self.catalog(
                                                "NDR.UPD_INSTALLER_START",
                                                "설치 프로그램으로 전환합니다...",
                                                "Starting installer...",
                                            ),
                                        })
                                        .wrap(),
                                    );
                                });
                                // Keep the downloaded byte position through verification.
                                ui.add(super::progress_bar::bar(
                                    progress.download_fraction(),
                                    12.0,
                                ));
                                ui.label(egui::RichText::new(progress.download_label()).small());
                            }
                            UpdatePhase::Failed => {
                                ui.colored_label(
                                    ui.visuals().error_fg_color,
                                    self.catalog(
                                        "NDR.UPD_FAILED",
                                        "업데이트에 실패했습니다.",
                                        "Update failed.",
                                    ),
                                );
                                if let Some(detail) = &progress.error {
                                    let shown =
                                        ndr::update::localized_failure(&self.language_pack, detail);
                                    egui::CollapsingHeader::new(self.catalog(
                                        "NDR.UPD_ERROR_DETAILS",
                                        "오류 세부 정보",
                                        "Technical details",
                                    ))
                                    .default_open(true)
                                    .show(ui, |ui| {
                                        ui.add(egui::Label::new(shown).wrap());
                                    });
                                }
                            }
                        }
                        if progress.phase != UpdatePhase::Failed {
                            ui.label(
                                egui::RichText::new(self.catalog(
                                    "NDR.UPD_RESTART_NOTE",
                                    "설치 후 자동으로 재시작합니다. 기존 설정은 그대로 유지됩니다.",
                                    "NDR restarts automatically. Your settings stay intact.",
                                ))
                                .small()
                                .weak(),
                            );
                        }
                    });
                if !active {
                    // Keep the close action in a single compact horizontal
                    // row. A bare right-to-left layout claims all remaining
                    // vertical space, even when the error is one line.
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .button(self.catalog("NDR.UPD_CLOSE", "닫기", "Close"))
                                .clicked()
                            {
                                dismiss = true;
                            }
                        });
                    });
                }
            });
        if dismiss {
            self.update_progress = None;
        } else if active {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    pub(super) fn update_done(
        &mut self,
        result: Result<ndr::update::HttpResponse, ndr::update::HttpError>,
        silent: bool,
    ) {
        let silent = self.update_check_pending.take().unwrap_or(silent);
        use ndr::msgbox::{IDYES, MB_ICONASTERISK, MB_ICONEXCLAMATION, MB_OK, MB_YESNO};
        use ndr::update::{HttpError, Manifest};
        if let Ok(ref response) = result
            && response.secure
            && response.status == 200
            && serde_json::from_slice::<serde_json::Value>(&response.body)
                .is_ok_and(|json| json.get("tag_name").is_some() && json.get("assets").is_some())
        {
            let installed_build = ndr::update::current_build();
            let parsed = ndr::update::parse_github_release(&response.body, installed_build);
            if silent {
                self.update_available = parsed.ok().flatten().map(|release| release.url);
                return;
            }
            let title = self.catalog("NDR.UPD_TITLE", "NDR 업데이트", "NDR Update");
            let installed = ndr::update::build_label(installed_build)
                .unwrap_or_else(|| self.catalog("NDR.UPD_LOCAL_BUILD", "로컬 빌드", "Local build"));
            let installed_line = self
                .catalog(
                    "NDR.UPD_CURRENT_BUILD",
                    "현재 빌드: {0}",
                    "Installed build: {0}",
                )
                .replace("{0}", &installed);
            match parsed {
                Ok(Some(release)) => {
                    let target = self
                        .catalog("NDR.UPD_NEW_BUILD", "새 빌드: {0}", "New build: {0}")
                        .replace("{0}", &release.tag);
                    let action = self.catalog("NDR.UPD_CONFIRM", "다운로드 후 설치하고 NDR을 다시 시작할까요?\n기존 설정은 유지됩니다.", "Download and install the update, then restart NDR?\nYour settings will be kept.");
                    let question = format!("{installed_line}\n{target}\n\n{action}");
                    self.system_box(
                        &title,
                        &question,
                        MB_YESNO | MB_ICONASTERISK,
                        move |app, answer, _| {
                            if answer == IDYES {
                                app.start_github_download(release);
                            }
                        },
                    );
                }
                Ok(None) => {
                    self.update_available = None;
                    let message = self.catalog(
                        "NDR.UPD_NONE",
                        "새 업데이트가 없습니다.",
                        "No newer update is available.",
                    );
                    self.system_box(
                        &title,
                        &format!("{message}\n{installed_line}"),
                        MB_OK | MB_ICONASTERISK,
                        |_, _, _| {},
                    );
                }
                Err(detail) => {
                    let message = self.catalog(
                        "NDR.UPD_RELEASE_FAILURE",
                        "GitHub 릴리스 정보를 확인하지 못했습니다.",
                        "Could not verify the GitHub release.",
                    );
                    let detail = ndr::update::localized_failure(&self.language_pack, &detail);
                    self.system_box(
                        &title,
                        &format!("{message}\n{detail}"),
                        MB_OK | MB_ICONEXCLAMATION,
                        |_, _, _| {},
                    );
                }
            }
            return;
        }
        if silent {
            if let Some(response) = result
                .as_ref()
                .ok()
                .filter(|r| (200..300).contains(&r.status) && r.secure)
            {
                let current = ndr::update::parse_version(env!("CARGO_PKG_VERSION"))
                    .unwrap_or_else(|| vec![0, 0]);
                if let Ok(Manifest::Newer(_, url)) = ndr::update::evaluate(&response.body, &current)
                {
                    self.update_available = Some(url);
                }
            }
            return;
        }
        let title = self.update_text("Title", "NDR Update");
        let warn = |app: &mut App, text: String| {
            app.system_box("NDR", &text, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {})
        };
        let response = match result {
            Ok(response) => response,
            Err(HttpError::Timeout) => {
                return warn(
                    self,
                    self.update_text(
                        "RequestTimedOut",
                        "The update server did not respond within 15 seconds.",
                    ),
                );
            }
            Err(HttpError::TooLarge) => {
                return warn(
                    self,
                    self.update_text(
                        "ManifestTooLarge",
                        "The update manifest exceeds the 256 KiB limit.",
                    ),
                );
            }
            Err(HttpError::Failed(_)) => return warn(
                self,
                self.update_text(
                    "RequestFailed",
                    "Could not contact the update server. Check your connection and update feed.",
                ),
            ),
        };
        if !(200..300).contains(&response.status) {
            let text = self
                .update_text(
                    "RequestFailedStatus",
                    "The update server returned HTTP status {0}.",
                )
                .replace("{0}", &response.status.to_string());
            return warn(self, text);
        }
        if !response.secure {
            return warn(
                self,
                self.update_text(
                    "RedirectHttpsRequired",
                    "The update feed did not remain on HTTPS.",
                ),
            );
        }
        let current =
            ndr::update::parse_version(env!("CARGO_PKG_VERSION")).unwrap_or_else(|| vec![0, 0]);
        match ndr::update::evaluate(&response.body, &current) {
            Err(message) => warn(
                self,
                ndr::update::localized_failure(&self.language_pack, &message),
            ),
            Ok(Manifest::Invalid(key)) => {
                let fallback = if key == "InvalidVersion" {
                    "The update feed does not contain a valid version value."
                } else {
                    "The update feed does not contain a valid HTTPS download URL."
                };
                warn(self, self.update_text(key, fallback))
            }
            Ok(Manifest::Legacy(version)) => {
                let text = self.update_text("LegacyFeed", "The configured feed belongs to NexusFile (version {0}). Set an NDR HTTPS JSON feed to check for NDR updates.").replace("{0}", &version);
                self.system_box(&title, &text, MB_OK | MB_ICONASTERISK, |_, _, _| {});
            }
            Ok(Manifest::UpToDate) => {
                // Keep the same information icon as the GitHub up-to-date dialog.
                let text = self
                    .language_pack
                    .text("RES.UPDATE_NOUPDATE", "This application is up-to-date.");
                self.system_box("NDR", &text, MB_OK | MB_ICONASTERISK, |_, _, _| {});
            }
            Ok(Manifest::Newer(_, url)) => {
                // Original: MessageBoxW(UPDATE_NEWUPDATE, title UPDATE, 0x44 = yes/no + information); yes opens the download page.
                let caption = self.language_pack.text("RES.UPDATE", "Update");
                let question = self.language_pack.text(
                    "RES.UPDATE_NEWUPDATE",
                    "There is a new update for this application.\nDo you want to go to download?",
                );
                self.system_box(
                    &caption,
                    &question,
                    MB_YESNO | MB_ICONASTERISK,
                    move |app, answer, _| {
                        if answer == IDYES {
                            let _ = (app.shell_runner)(Path::new(&url), "", Path::new(""));
                        }
                    },
                );
            }
        }
    }
}
