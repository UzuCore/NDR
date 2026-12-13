use super::*;

/// File list ScrollArea: drag and scroll bar stay as-is, the wheel is handled separately by the original rule (App::wheel_scroll).
/// List scrolling: bar only (the wheel uses the original WMMouseWheel handling; drag-to-scroll is not in the original — dragging empty space drags the selected items).
pub(super) const WHEEL_OFF: egui::scroll_area::ScrollSource = egui::scroll_area::ScrollSource {
    scroll_bar: true,
    drag: false,
    mouse_wheel: false,
};

/// Is this the C# "::drives::" (My PC) view.
pub(super) fn is_drives(path: &Path) -> bool {
    path.as_os_str() == super::remote_window::DRIVES
}

/// Bound how long a navigation or F5 refresh may synchronously wait for its
/// listing worker. UNC and mapped network drives can take seconds to answer
/// a directory enumeration, so do not spend the normal local 120 ms waiting
/// on the GUI thread. The same worker and results channel still complete the
/// listing asynchronously, and refresh still uses its generation guard.
pub(super) fn foreground_listing_wait(path: &Path) -> Duration {
    use std::path::{Component, Prefix};
    // Avoid GetDriveTypeW/volume readiness calls on the UI thread:
    // redirected and disconnected drives can block before enumeration.
    let direct = match path.components().next() {
        Some(Component::Prefix(p)) => {
            matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
                && ndr::native::direct_disk_hint(path)
        }
        _ => !path.is_absolute(),
    };
    Duration::from_millis(if direct { 24 } else { 8 })
}

/// Original GetSelAreaAt(0x7dae7c): in non-thumbnail views, the left 12 pixels of the item cell (GetItemRect's left ~ left + 0xc).
/// GetItemRect (0x7daae4): styles 0/1 = column index / rows × column width − horizontal position, row = remainder × (height + gap);
/// style 2 (Details) = −horizontal position, y = (height + gap) × index − top + header; style 3 (Thumbnails) = the stored cell position.
fn selection_area(rect: egui::Rect) -> egui::Rect {
    egui::Rect::from_min_max(
        rect.min,
        egui::pos2((rect.left() + 12.0).min(rect.right()), rect.bottom()),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LocalHistory {
    Remember,
    Keep,
    Back,
    Forward,
    SelectTab(usize),
    NewTab,
    CloseTab(usize),
    CloseOthers(usize),
}
impl LocalHistory {
    fn tab_change(self) -> bool {
        matches!(
            self,
            Self::SelectTab(_) | Self::NewTab | Self::CloseTab(_) | Self::CloseOthers(_)
        )
    }
}

#[derive(Clone, Debug)]
pub(super) struct LocalNavigation {
    pub(super) target: PathBuf,
    source: PathBuf,
    tab: usize,
    history: LocalHistory,
    focus: Option<String>,
    tab_origin: Option<(usize, PathBuf)>,
    fallback_parent: bool,
    pub(super) allow_auth: bool,
}
impl LocalNavigation {
    pub(super) fn matches_pane(&self, pane: &Pane) -> bool {
        pane.path == self.source
            && pane.tab == self.tab
            && pane.vault.is_none()
            && pane.remote.is_none()
            && pane.archive.is_none()
            && self
                .tab_origin
                .as_ref()
                .is_none_or(|(index, path)| pane.tabs.get(*index) == Some(path))
    }
    pub(super) fn fallback_for_missing(&mut self, error: &str) -> bool {
        if !self.fallback_parent || !matches!(listing_os_error(error), Some(2 | 3 | 267)) {
            return false;
        }
        let Some(parent) = self
            .target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
        else {
            return false;
        };
        self.focus = self
            .target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
        self.target = parent;
        true
    }
    pub(super) fn may_prompt_credentials(&self, error: &str) -> bool {
        self.allow_auth
            && self.target.to_string_lossy().starts_with("\\\\")
            && !fsops::is_wsl_unc(&self.target)
            && matches!(listing_os_error(error), Some(5 | 65 | 86 | 1326))
    }
}
fn listing_os_error(error: &str) -> Option<u32> {
    error
        .rsplit_once(" (os error ")
        .and_then(|(_, tail)| tail.strip_suffix(')'))
        .and_then(|n| n.parse().ok())
}

/// How far cell text may run into the right padding before it is shortened. Cell widths come from GDI widths (original Canvas.TextWidth) and the
/// text is drawn by egui, which can be a pixel or two wider; without this slack the widest date, size or extension of a column got "…".
pub(super) const CELL_TEXT_SLACK: f32 = 4.0;

/// Cell text of the original DrawListItem(0x7d8f58): one line inside the cell (left + 5, right − 5; ellipsis … on overflow). Size is right-aligned (GB/MB unit colored),
/// the date cell draws the date left-aligned and the time right-aligned (DateToStr/TimeToStr), the rest left-aligned. Shared by the Details, Auto, and Names views.
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_original_cell(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    column: DetailColumn,
    text: &str,
    cell_color: Color32,
    cursor_row: bool,
    o: &super::skin_pane::ListColors,
    list_style: u8,
) {
    let inner = rect.shrink2(egui::vec2(5.0, 0.0));
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    let layout = |ui: &mut egui::Ui, parts: &[(&str, Color32)]| {
        let mut job = egui::text::LayoutJob::default();
        for (part, part_color) in parts.iter().filter(|(p, _)| !p.is_empty()) {
            super::list_text(*part, list_style)
                .color(*part_color)
                .append_to(
                    &mut job,
                    ui.style(),
                    egui::FontSelection::Default,
                    egui::Align::Center,
                );
        }
        job.wrap = egui::text::TextWrapping {
            max_width: (inner.width() + CELL_TEXT_SLACK).max(0.0),
            max_rows: 1,
            break_anywhere: true,
            overflow_character: Some('…'),
        };
        ui.fonts_mut(|f| f.layout_job(job))
    };
    let top = |height: f32| rect.top() + ((rect.height() - height) / 2.0).floor();
    match column {
        DetailColumn::Size => {
            let (number, unit) = if cursor_row {
                (text, "")
            } else {
                super::skin_pane::split_size_text(text)
            };
            let has = |letter: u8| {
                text.as_bytes()
                    .iter()
                    .any(|b| b.to_ascii_uppercase() == letter)
            };
            let unit_color = if has(b'G') {
                o.gb
            } else if has(b'M') {
                o.mb
            } else {
                cell_color
            };
            let galley = layout(ui, &[(number, cell_color), (unit, unit_color)]);
            painter.galley(
                egui::pos2(inner.right() - galley.size().x, top(galley.size().y)),
                galley,
                cell_color,
            );
        }
        // Original DrawListItem field 4: DateToStr goes to the left of the cell, TimeToStr to the right. The gap between them is listing::LIST_DATE_TIME_GAP.
        // Fix: splitting on the first space made "5일 전 23:19" split into "5일" and "전 23:19" (date "5 days ago" + time).
        DetailColumn::Modified if text.contains(ndr::listing::LIST_DATE_TIME_GAP) => {
            let (date, time) = text
                .split_once(ndr::listing::LIST_DATE_TIME_GAP)
                .unwrap_or((text, ""));
            let date = layout(ui, &[(date, cell_color)]);
            let time = layout(ui, &[(time, cell_color)]);
            // When the cell is narrow and the date and time touch (gap under 6), write them as one line text on the left.
            if date.size().x + time.size().x + 6.0 <= inner.width() {
                painter.galley(
                    egui::pos2(inner.left(), top(date.size().y)),
                    date,
                    cell_color,
                );
                painter.galley(
                    egui::pos2(inner.right() - time.size().x, top(time.size().y)),
                    time,
                    cell_color,
                );
            } else {
                let galley = layout(ui, &[(text, cell_color)]);
                painter.galley(
                    egui::pos2(inner.left(), top(galley.size().y)),
                    galley,
                    cell_color,
                );
            }
        }
        _ => {
            let galley = layout(ui, &[(text, cell_color)]);
            painter.galley(
                egui::pos2(inner.left(), top(galley.size().y)),
                galley,
                cell_color,
            );
        }
    }
}

/// The original DrawListItem(0x7d8f58) draws the name with DT_END_ELLIPSIS | DT_MODIFYSTRING and records whether it was truncated (+0x65).
/// NDR remembers the text layout of the cursor-row name cell, the shown name, and the full name, which the tooltip (original_name_tip) uses.
pub(super) type NameTip = std::cell::RefCell<
    Option<(
        usize,
        usize,
        egui::Rect,
        std::sync::Arc<egui::Galley>,
        std::sync::Arc<egui::Galley>,
    )>,
>;

/// The original DrawThumbnailItem(0x7da1c4) records whether DrawThumbnailText truncated the name (+0x65). If the cursor cell's name was truncated in this paint,
/// (pane, row, item cell, top of the first line of the name text, thumbnail size, full-name lines split by DT_WORDBREAK).
pub(super) type ThumbTip = std::cell::RefCell<
    Option<(
        usize,
        usize,
        egui::Rect,
        f32,
        f32,
        Vec<std::sync::Arc<egui::Galley>>,
    )>,
>;

/// Drive item info (GetDriveName, GetDriveTypeW, and (free, total) for fixed disks).
pub(super) type DriveInfo = (String, u32, Option<(u64, u64)>);

/// Drive list cache shared by pane listings (the original TNXDriveList slot): when it was read, (root, info), and whether a background re-read is in progress.
#[derive(Default)]
pub(super) struct DriveListCache {
    at: Option<Instant>,
    items: Vec<(PathBuf, Option<DriveInfo>)>,
    refreshing: bool,
    revision: u64,
    published: u64,
    /// The function that filled it; changing the source retires its snapshot.
    source: Option<usize>,
}

impl DriveListCache {
    /// Have the next listing re-read the drives (F5, drive rename, network drive connect/disconnect).
    pub(super) fn invalidate(cache: &std::sync::Arc<std::sync::Mutex<DriveListCache>>) {
        if let Ok(mut guard) = cache.lock() {
            guard.at = None;
            guard.revision = guard.revision.wrapping_add(1);
        }
    }

    pub(super) fn update_since(
        cache: &Arc<Mutex<Self>>,
        seen: u64,
    ) -> Option<(u64, Vec<(PathBuf, Option<DriveInfo>)>)> {
        let guard = cache.lock().ok()?;
        (guard.published != seen).then(|| (guard.published, guard.items.clone()))
    }
}

/// Never block folder enumeration or a dialog on a slow drive provider.
/// A single worker owns the refresh, even across repeated invalidations.
pub(super) fn cached_drive_items(
    cache: &Arc<Mutex<DriveListCache>>,
    read: fn() -> Vec<(PathBuf, Option<DriveInfo>)>,
    ctx: Option<egui::Context>,
) -> Vec<(PathBuf, Option<DriveInfo>)> {
    let source = Some(read as usize);
    let (items, cold, revision) = {
        let Ok(mut guard) = cache.lock() else {
            return Vec::new();
        };
        if guard.source != source {
            guard.at = None;
            guard.items.clear();
            guard.revision = guard.revision.wrapping_add(1);
            guard.source = source;
        }
        if guard.refreshing
            || guard
                .at
                .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
        {
            return guard.items.clone();
        }
        guard.refreshing = true;
        (guard.items.clone(), guard.at.is_none(), guard.revision)
    };
    let (done, wait) = mpsc::sync_channel(1);
    let shared = cache.clone();
    let test_wait = ctx.is_none();
    let spawned = thread::Builder::new()
        .name("ndr-drive-metadata".into())
        .spawn(move || {
            let mut revision = revision;
            loop {
                // Provider calls cannot be forcibly interrupted. Keep exactly one
                // read in flight and never publish a superseded generation.
                let fresh = read();
                let Ok(mut guard) = shared.lock() else { return };
                if guard.source != source {
                    guard.refreshing = false;
                    if let Some(ctx) = &ctx {
                        ctx.request_repaint();
                    }
                    return;
                }
                if guard.revision != revision {
                    revision = guard.revision;
                    continue;
                }
                if guard.items != fresh {
                    guard.items = fresh;
                    guard.published = guard.published.wrapping_add(1);
                }
                guard.at = Some(Instant::now());
                guard.refreshing = false;
                let _ = done.send(guard.items.clone());
                drop(guard);
                if let Some(ctx) = &ctx {
                    ctx.request_repaint();
                }
                break;
            }
        });
    if spawned.is_err() {
        if let Ok(mut guard) = cache.lock() {
            guard.refreshing = false;
        }
        return items;
    }
    if cold {
        wait.recv_timeout(if test_wait {
            Duration::from_secs(2)
        } else {
            Duration::from_millis(12)
        })
        .unwrap_or(items)
    } else {
        items
    }
}

/// Break lines only at word (space) boundaries, like Win32 DrawTextW DT_WORDBREAK. A word longer than the width stays on one line (wider than the area).
pub(super) fn word_break_lines(
    text: &str,
    width: f32,
    measure: &mut dyn FnMut(&str) -> f32,
) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        let candidate = if line.is_empty() {
            word.to_owned()
        } else {
            format!("{line} {word}")
        };
        if line.is_empty() || measure(&candidate) <= width {
            line = candidate;
        } else {
            lines.push(std::mem::take(&mut line));
            line = word.to_owned();
        }
    }
    lines.push(line);
    lines
}
#[allow(clippy::too_many_arguments)]
pub(super) fn note_cursor_name(
    tip: &NameTip,
    ui: &egui::Ui,
    pane: usize,
    row: usize,
    cell: egui::Rect,
    shown: &str,
    full: &str,
    style: u8,
) {
    let galley = |text: &str| {
        egui::WidgetText::from(super::list_text(text, style)).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Button,
        )
    };
    *tip.borrow_mut() = Some((pane, row, cell, galley(shown), galley(full)));
}

/// Values recorded by the original GetFieldMaxWidth(0x7df9d8): the widest text per column (7 columns in DetailColumn order, list font), sum of name widths (+0x358),
/// the count of non-drive items (list item count − kind 4, the divisor of GetAdjustedNameWidth/GetAdjustedExtWidth), and the extension average (+0x350).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct FieldMax {
    pub max: [f32; 7],
    pub name_sum: f32,
    pub items: usize,
    pub ext_average: f32,
    pub ext_sum: f32,
    pub ext_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct FieldMaxPlan {
    face: String,
    pixels_bits: u32,
    style: u8,
    size_header: String,
    auto: bool,
    unit: String,
    comma: bool,
}
impl FieldMaxPlan {
    pub(super) fn capture(app: &App, index: usize) -> Self {
        Self {
            face: app.settings.text("ListFont", "Segoe UI"),
            pixels_bits: app.list_font_size.to_bits(),
            style: app.list_font_style,
            size_header: app.language_pack.text("RES.FIELD_SIZE", "Size"),
            auto: app.side_flag(index, "AutoFolderSize", false),
            unit: app.settings.text("SizeUnit", "Auto"),
            comma: app.settings.flag("UseThousandsSeparator", true),
        }
    }
    fn size_labels(&self, entries: &[Entry]) -> Vec<String> {
        let mut labels = vec![self.size_header.clone()];
        if self.auto
            && entries
                .iter()
                .any(|e| e.is_dir && !e.drive && !e.is_parent())
        {
            let representative = if self.unit.eq_ignore_ascii_case("Auto") {
                1_099_511_627_776_000
            } else {
                109_951_162_777_600
            };
            labels.push(format!(
                "\u{2265} {}",
                ndr::parity::size_to_str(representative, &self.unit, self.comma)
            ));
        }
        labels
    }
    fn measure(&self, entries: &[Entry], view: &PaneView, cancel: &AtomicBool) -> Option<FieldMax> {
        let widths = |texts: &[&str]| {
            native::gdi_text_widths(
                &self.face,
                f32::from_bits(self.pixels_bits).round() as i32,
                self.style,
                texts,
            )
            .map(|values| values.into_iter().map(|w| w as f32).collect())
        };
        let mut fm = measure_field_cells(entries, view, widths, Some(cancel))?;
        let labels = self.size_labels(entries);
        let texts: Vec<&str> = labels.iter().map(String::as_str).collect();
        for width in widths(&texts)? {
            fm.max[3] = fm.max[3].max(width);
        }
        Some(fm)
    }
}

/// Borrow names, extensions and descriptions instead of cloning every cell.
/// Date gap expansion is needed only for the date field. Keep the original
/// row order of the width accumulation so the layout math remains identical.
const FIELD_MEASURE_ROWS: usize = 16_384;
fn measure_field_cells(
    entries: &[Entry],
    view: &PaneView,
    mut measure: impl FnMut(&[&str]) -> Option<Vec<f32>>,
    cancel: Option<&AtomicBool>,
) -> Option<FieldMax> {
    let mut fm = FieldMax::default();
    // Bound temporary name pointers, distinct text tables and the width
    // result to a small block even when every description/date is unique.
    // Accumulate directly into the same FieldMax across blocks; summing
    // block totals would change the original floating-point row order.
    let count = entries.len().min(view.cells.len());
    for offset in (0..count).step_by(FIELD_MEASURE_ROWS) {
        let end = (offset + FIELD_MEASURE_ROWS).min(count);
        measure_field_block(
            &entries[offset..end],
            view.cells.range(offset..end),
            &mut measure,
            cancel,
            &mut fm,
        )?;
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return None;
    }
    if fm.ext_count > 0 {
        fm.ext_average = (fm.ext_sum / fm.ext_count as f32).floor();
    }
    Some(fm)
}
fn measure_field_block<'a>(
    entries: &[Entry],
    cells: impl Iterator<Item = super::cell_rows::CellRowRef<'a>>,
    measure: &mut impl FnMut(&[&str]) -> Option<Vec<f32>>,
    cancel: Option<&AtomicBool>,
    fm: &mut FieldMax,
) -> Option<()> {
    // Filenames are usually unique: measure them directly in row order
    // instead of building a large hash table and a second string vector.
    // Other columns deduplicate text, with an exact consecutive hit check.
    let mut known: HashMap<(&str, bool), usize> = HashMap::new();
    let mut masks: Vec<u8> = Vec::new();
    let mut names = Vec::<&str>::with_capacity(entries.len());
    // Uniform extensions are common in large directories. Keep only a
    // count until a different measured extension is encountered.
    let mut uniform_extension: Option<(usize, usize)> = None;
    let mut extensions = Vec::<usize>::new();
    let mut last: [Option<(&str, bool, usize)>; 7] = [None; 7];
    fn add<'a>(
        known: &mut HashMap<(&'a str, bool), usize>,
        masks: &mut Vec<u8>,
        last: &mut [Option<(&'a str, bool, usize)>; 7],
        field: u8,
        text: &'a str,
        gap: bool,
    ) -> usize {
        let index = field as usize;
        if let Some((old, expand, slot)) = last[index] {
            if expand == gap && (std::ptr::eq(old, text) || old == text) {
                return slot;
            }
        }
        let len = known.len();
        let slot = *known.entry((text, gap)).or_insert(len);
        if slot == len {
            masks.push(0);
        }
        masks[slot] |= 1 << field;
        last[index] = Some((text, gap, slot));
        slot
    }
    for (row, (entry, cells)) in entries.iter().zip(cells).enumerate() {
        if row % 256 == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return None;
        }
        if entry.drive {
            continue;
        }
        names.push(cells[0].as_ref());
        if !entry.is_dir {
            let slot = add(
                &mut known,
                &mut masks,
                &mut last,
                1,
                cells[1].as_ref(),
                false,
            );
            if !extensions.is_empty() {
                extensions.push(slot);
            } else if let Some((first, count)) = uniform_extension.as_mut() {
                if *first == slot {
                    *count += 1;
                } else {
                    extensions.reserve(entries.len());
                    extensions.resize(*count, *first);
                    extensions.push(slot);
                    uniform_extension = None;
                }
            } else {
                uniform_extension = Some((slot, 1));
            }
            if entry.size > 0 {
                add(
                    &mut known,
                    &mut masks,
                    &mut last,
                    3,
                    cells[3].as_ref(),
                    false,
                );
            }
        }
        add(
            &mut known,
            &mut masks,
            &mut last,
            4,
            cells[4].as_ref(),
            cells[4].contains(ndr::listing::LIST_DATE_TIME_GAP),
        );
        add(
            &mut known,
            &mut masks,
            &mut last,
            6,
            cells[6].as_ref(),
            false,
        );
    }
    let n = names.len();
    let mut texts = vec![std::borrow::Cow::Borrowed(""); known.len()];
    for ((text, gap), &slot) in &known {
        texts[slot] = if *gap {
            std::borrow::Cow::Owned(text.replace(ndr::listing::LIST_DATE_TIME_GAP, "  "))
        } else {
            std::borrow::Cow::Borrowed(*text)
        };
    }
    // Avoid geometric growth of this block's name pointer buffer when
    // appending a handful of additional unique column strings.
    names.reserve_exact(texts.len());
    names.extend(texts.iter().map(|t| t.as_ref()));
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return None;
    }
    let widths = measure(&names)?;
    if widths.len() != names.len() {
        return None;
    }
    for &width in &widths[..n] {
        fm.max[0] = fm.max[0].max(width);
        fm.name_sum += width;
        fm.items += 1;
    }
    for (slot, mask) in masks.into_iter().enumerate() {
        for field in [1, 3, 4, 6] {
            if mask & (1 << field) != 0 {
                fm.max[field] = fm.max[field].max(widths[n + slot]);
            }
        }
    }
    if let Some((slot, count)) = uniform_extension {
        let width = widths[n + slot];
        if width > 0.0 {
            // Preserve the exact floating-point accumulation order.
            for _ in 0..count {
                fm.ext_sum += width;
            }
            fm.ext_count += count;
        }
    }
    for slot in extensions {
        let width = widths[n + slot];
        if width > 0.0 {
            fm.ext_sum += width;
            fm.ext_count += 1;
        }
    }
    Some(())
}

#[test]
fn field_extension_uniform_and_mixed_measurements_preserve_row_order() {
    for extensions in [
        vec!["txt"; 4097],
        vec!["", "a", "a", "long", "a", ""],
        vec![""; 8],
        vec![],
    ] {
        let mut entries = Vec::new();
        let mut view = PaneView::default();
        for ext in &extensions {
            let mut entry = Entry::parent_item(PathBuf::from("x"), None);
            entry.is_dir = false;
            entry.name = "x".into();
            entries.push(entry);
            let mut cells: [Arc<str>; 7] = std::array::from_fn(|_| Arc::from(""));
            cells[0] = Arc::from("x");
            cells[1] = Arc::from(*ext);
            view.cells.push(cells);
        }
        let measured = measure_field_cells(
            &entries,
            &view,
            |texts| Some(texts.iter().map(|s| s.len() as f32).collect()),
            None,
        )
        .unwrap();
        let expected_sum = extensions.iter().fold(0f32, |sum, s| sum + s.len() as f32);
        let count = extensions.iter().filter(|s| !s.is_empty()).count();
        assert_eq!(measured.ext_sum, expected_sum);
        assert_eq!(measured.ext_count, count);
        assert_eq!(
            measured.ext_average,
            if count == 0 {
                0.0
            } else {
                (expected_sum / count as f32).floor()
            }
        );
        assert_eq!(
            measured.max[1],
            extensions.iter().map(|s| s.len()).max().unwrap_or(0) as f32
        );
        assert_eq!(measured.items, entries.len());
    }
}

#[test]
fn field_measurement_blocks_match_reference_and_bound_unique_text() {
    let mut entries = Vec::new();
    let mut view = PaneView::default();
    let count = FIELD_MEASURE_ROWS * 2 + 19;
    let width = |s: &str| {
        s.chars()
            .fold(0.0f32, |acc, c| acc + (c as u32 % 19) as f32 * 0.17)
    };
    let mut expected = FieldMax::default();
    for i in 0..count {
        let mut e = Entry::parent_item(PathBuf::from(format!("file-{i}")), None);
        e.drive = i % 97 == 0;
        e.is_dir = i % 13 == 0;
        e.size = if i % 9 == 0 { 0 } else { i as u64 };
        let cells: [Arc<str>; 7] = [
            Arc::from(format!("name-{i}")),
            Arc::from(if i < FIELD_MEASURE_ROWS {
                "txt"
            } else if i % 3 == 0 {
                ""
            } else {
                "png"
            }),
            Arc::from("kind"),
            Arc::from(format!("{}", e.size)),
            Arc::from(format!("day-{i}{}time", ndr::listing::LIST_DATE_TIME_GAP)),
            Arc::from("A"),
            Arc::from(format!("note-{i}")),
        ];
        if !e.drive {
            let w = width(&cells[0]);
            expected.max[0] = expected.max[0].max(w);
            expected.name_sum += w;
            expected.items += 1;
            if !e.is_dir {
                let w = width(&cells[1]);
                expected.max[1] = expected.max[1].max(w);
                if w > 0.0 {
                    expected.ext_sum += w;
                    expected.ext_count += 1;
                }
                if e.size > 0 {
                    expected.max[3] = expected.max[3].max(width(&cells[3]));
                }
            }
            expected.max[4] = expected.max[4].max(width(
                &cells[4].replace(ndr::listing::LIST_DATE_TIME_GAP, "  "),
            ));
            expected.max[6] = expected.max[6].max(width(&cells[6]));
        }
        entries.push(e);
        view.cells.push(cells);
    }
    expected.ext_average = (expected.ext_sum / expected.ext_count as f32).floor();
    let mut calls = 0;
    let mut peak = 0;
    let got = measure_field_cells(
        &entries,
        &view,
        |texts| {
            calls += 1;
            peak = peak.max(texts.len());
            Some(texts.iter().map(|s| width(s)).collect())
        },
        None,
    )
    .unwrap();
    assert_eq!(got, expected);
    assert_eq!(calls, 3);
    assert!(peak <= FIELD_MEASURE_ROWS * 5);
    let cancelled = AtomicBool::new(false);
    let mut calls = 0;
    assert!(
        measure_field_cells(
            &entries,
            &view,
            |texts| {
                calls += 1;
                cancelled.store(true, Ordering::Relaxed);
                Some(texts.iter().map(|s| width(s)).collect())
            },
            Some(&cancelled)
        )
        .is_none()
    );
    assert_eq!(calls, 1);
}

impl App {
    /// Text width measured in the list font (original GetTextWidth = Canvas.TextWidth, GDI). egui only when GDI is unavailable.
    /// Previously egui's shaping was used, which differs from GDI by a few pixels per name and changed the original Auto column count.
    pub(super) fn list_text_width(&self, ui: &egui::Ui, text: &str) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        // Auto/Names/Details layout asks for these fixed reference glyphs
        // repeatedly while painting. The GDI width call creates a Win32 DC;
        // cache the invariant probes for the current face, size and style.
        // Dynamic filenames continue through the existing measured path.
        let reference = matches!(
            text,
            "WWWWW" | "WAA" | "WWWWAAAA" | "WWA" | "AHRS" | "ARHS" | "drwxrwxrwx"
        );
        let width_id = reference.then(|| {
            egui::Id::new((
                "ndr-reference-text-width",
                text,
                self.settings.text_ref("ListFont", "Segoe UI"),
                self.list_font_size.to_bits(),
                self.list_font_style,
            ))
        });
        if let Some(cached) = width_id.and_then(|id| ui.data(|d| d.get_temp::<f32>(id))) {
            return cached;
        }
        if let Some(width) = self
            .gdi_list_widths(&[text])
            .and_then(|w| w.first().copied())
        {
            if let Some(id) = width_id {
                ui.data_mut(|d| d.insert_temp(id, width));
            }
            return width;
        }
        let font = egui::FontId::new(
            self.list_font_size,
            egui::FontFamily::Name(super::LIST_FONT_FAMILY.into()),
        );
        let width = ui
            .fonts_mut(|f| {
                f.layout_no_wrap(text.to_owned(), font, Color32::WHITE)
                    .size()
                    .x
            })
            .ceil();
        if let Some(id) = width_id {
            ui.data_mut(|d| d.insert_temp(id, width));
        }
        width
    }

    /// GDI widths of texts in the list font (face, size, style), as the original Canvas.TextWidth measures them. None without GDI.
    pub(super) fn gdi_list_widths<S: AsRef<str>>(&self, texts: &[S]) -> Option<Vec<f32>> {
        let face = self.settings.text_ref("ListFont", "Segoe UI");
        ndr::native::gdi_text_widths(
            face,
            self.list_font_size.round() as i32,
            self.list_font_style,
            texts,
        )
        .map(|w| w.into_iter().map(|w| w as f32).collect())
    }

    /// The worker measures large lists using GDI and the same text inputs.
    /// Keep the egui fallback for machines where a GDI font cannot be used.
    pub(super) fn original_field_max(&self, ui: &egui::Ui, index: usize) -> FieldMax {
        let pane = &self.panes[index];
        let plan = FieldMaxPlan::capture(self, index);
        if let Some((revision, prepared_plan, measured)) = &pane.prepared_field_max {
            if *revision == pane.thumb_content_revision && prepared_plan == &plan {
                return *measured;
            }
        }
        let key = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (
                pane.generation,
                pane.thumb_content_revision,
                pane.entries.len(),
                pane.view.cells.len(),
                pane.view.cells.first().map(|c| c[0].as_ref()),
                &plan,
            )
                .hash(&mut h);
            h.finish()
        };
        let id = egui::Id::new(("ndr-original-field-max", index));
        if let Some((_, fm)) = ui
            .data(|d| d.get_temp::<(u64, FieldMax)>(id))
            .filter(|c| c.0 == key)
        {
            return fm;
        }
        let font = egui::FontId::new(
            self.list_font_size,
            egui::FontFamily::Name(super::LIST_FONT_FAMILY.into()),
        );
        let mut fm = measure_field_cells(
            &pane.entries,
            &pane.view,
            |texts| self.gdi_list_widths(texts),
            None,
        )
        // If native font measurement fails on any block, restart with
        // one consistent fallback rather than mixing two width systems.
        .or_else(|| {
            measure_field_cells(
                &pane.entries,
                &pane.view,
                |texts| {
                    Some(ui.fonts_mut(|fonts| {
                        texts
                            .iter()
                            .map(|t| {
                                t.chars()
                                    .map(|c| fonts.glyph_width(&font, c))
                                    .sum::<f32>()
                                    .ceil()
                            })
                            .collect()
                    }))
                },
                None,
            )
        })
        .unwrap_or_default();
        for text in plan.size_labels(&pane.entries) {
            fm.max[3] = fm.max[3].max(self.list_text_width(ui, &text));
        }
        ui.data_mut(|d| d.insert_temp(id, (key, fm)));
        fm
    }

    /// Original GetAdjustedNameWidth(0x7e00a8): longest name + 10. If there are 6 or more non-drive items and "WWWWW" is narrower than that, and
    /// the name average (integer division) × 2 is shorter than the longest name, then Trunc(average × 1.5 + 10) (the 1.5 and 10.0 at 0x7e012c; 0x8c3c8c truncates with FISTP).
    pub(super) fn original_adjusted_name_width(&self, ui: &egui::Ui, fm: &FieldMax) -> f32 {
        let base = fm.max[0] + 10.0;
        if fm.items > 5 && self.list_text_width(ui, "WWWWW") < base {
            let average = (fm.name_sum / fm.items as f32).floor();
            if average * 2.0 < fm.max[0] {
                return (average * 1.5 + 10.0).trunc();
            }
        }
        base
    }

    /// Original GetAdjustedExtWidth(0x7e0134): longest extension + 10. If there are 6 or more non-drive items, there is an extension average, and "WAA" is
    /// narrower than that, and the average × 2 is shorter than the longest extension, then Trunc(average × 1.5 + 10) (the 1.5 and 10.0 at 0x7e01b0).
    pub(super) fn original_adjusted_ext_width(&self, ui: &egui::Ui, fm: &FieldMax) -> f32 {
        let base = fm.max[1] + 10.0;
        if fm.items > 5
            && fm.ext_average > 0.0
            && self.list_text_width(ui, "WAA") < base
            && fm.ext_average * 2.0 < fm.max[1]
        {
            return (fm.ext_average * 1.5 + 10.0).trunc();
        }
        base
    }

    /// Original FitFileNameFields(0x7e0298): name = max(longest name + 10, "WWWWAAAA" + 10), extension = max(longest extension + 10, "WWA" + 10).
    /// If their sum is larger than `room`, when `room` − GetAdjustedExtWidth is less than 21 split the two proportionally (integer division), otherwise extension = GetAdjustedExtWidth,
    /// name = the remainder. (name, extension). When the extension is attached to the name, extension is 0 and name is min(longest name + 10, room); and if that is
    /// narrower than "WWWWAAAA" + 10 and "WWWWAAAA" + 10 fits in room, use "WWWWAAAA" + 10.
    pub(super) fn original_fit_name_fields(
        &self,
        ui: &egui::Ui,
        fm: &FieldMax,
        room: f32,
        attach: bool,
    ) -> (f32, f32) {
        let eight = self.list_text_width(ui, "WWWWAAAA") + 10.0;
        if attach {
            let natural = fm.max[0] + 10.0;
            let name = if natural <= room { natural } else { room };
            return (
                if name < eight && eight <= room {
                    eight
                } else {
                    name.max(0.0)
                },
                0.0,
            );
        }
        let name = (fm.max[0] + 10.0).max(eight);
        let ext = (fm.max[1] + 10.0).max(self.list_text_width(ui, "WWA") + 10.0);
        if name + ext <= room {
            return (name, ext);
        }
        let adjusted_ext = self.original_adjusted_ext_width(ui, fm);
        if room - adjusted_ext < 21.0 {
            let sum = (name + ext).max(1.0);
            (
                (name * room / sum).trunc().max(0.0),
                (ext * room / sum).trunc().max(0.0),
            )
        } else {
            (room - adjusted_ext, adjusted_ext)
        }
    }

    /// Column widths of the original UpdateDisplayDetails(0x7e1374) (skin theme Details view). Each column is GetFieldMaxWidth (widest text) + 10 (0 when there is no text),
    /// and the attributes column is "ARHS" (SFTP uses "drwxrwxrwx") + 10. If their total exceeds `avail` (list width minus the vertical bar), shrink the name with GetAdjustedNameWidth
    /// and the extension with GetAdjustedExtWidth. Then, if there is room left, re-fit name/extension with FitFileNameFields (width minus the other columns)
    /// (with the "WWWWAAAA"/"WWA" minimums), and if it still overflows leave it (scroll horizontally). Leftover width is not filled.
    /// The NDR name column also holds the icon header (GetListHeaderWidth).
    pub(super) fn original_detail_widths(
        &self,
        ui: &egui::Ui,
        index: usize,
        avail: f32,
        columns: &[(super::list_view::DetailColumn, String, f32)],
    ) -> Vec<Option<f32>> {
        use super::list_view::DetailColumn as C;
        let fm = self.original_field_max(ui, index);
        let max = fm.max;
        let pane = &self.panes[index];
        // Original OnGetFieldMaxWidth (FUN_00485ae8): "drwxrwxrwx" on any FTP-mode pane (FTP lists show permission texts too).
        let sftp = pane.remote.is_some();
        let header = if self.settings.flag("ShowIcons", true) {
            30.0
        } else {
            14.0
        };
        let attach = self.settings.flag("AttachExtensionToName", false);
        let natural = |w: f32| if w >= 1.0 { w + 10.0 } else { 0.0 };
        let attributes = if pane.entries.is_empty() {
            0.0
        } else {
            self.list_text_width(ui, if sftp { "drwxrwxrwx" } else { "ARHS" }) + 10.0
        };
        let field = |column: C| -> f32 {
            match column {
                C::Name => natural(max[0]),
                C::Extension => natural(max[1]),
                C::Size => natural(max[3]),
                C::Modified => natural(max[4]),
                C::Attributes => attributes,
                C::Description => natural(max[6]),
                C::Kind => 0.0,
            }
        };
        let mut widths: Vec<f32> = columns.iter().map(|c| field(c.0)).collect();
        let position = |column: C| columns.iter().position(|c| c.0 == column);
        let (n, e) = (position(C::Name), position(C::Extension));
        let total = |widths: &[f32]| header + widths.iter().sum::<f32>();
        if total(&widths) > avail {
            if let Some(n) = n {
                widths[n] = self.original_adjusted_name_width(ui, &fm);
            }
            if let Some(e) = e {
                widths[e] = self.original_adjusted_ext_width(ui, &fm);
            }
        }
        let sum = total(&widths);
        if sum < avail {
            let (name_w, ext_w) = (n.map_or(0.0, |n| widths[n]), e.map_or(0.0, |e| widths[e]));
            // Original FitFileNameFields(list width − (0x344 − (name + extension))): 0x344 holds the header, so room = width − header − other columns.
            let room = avail - (sum - name_w - ext_w);
            let (name, ext) = self.original_fit_name_fields(ui, &fm, room, attach || e.is_none());
            if let Some(n) = n {
                widths[n] = name;
            }
            if let Some(e) = e {
                widths[e] = ext;
            }
        }
        if let Some(n) = n {
            widths[n] += header;
        }
        widths.into_iter().map(Some).collect()
    }

    /// Original SetItemIndex(0x7dbdec): if the name of the item the cursor moved to (excluding drives) was drawn truncated, after 600ms (+0x408)
    /// ToolTipTimer (0x7d7838) calls ShowToolTip(0x7d7454) for the cursor item (+0x3e4 tip window +0xc), which draws the full name centered in a TNXToolTipWnd (WS_POPUP | WS_BORDER, background clInfoBk, text clInfoText, list font). Position: item cell
    /// left + GetListHeaderWidth (30 with icons, else 14) − 2, top − 2, width = text width + 10,
    /// height = line height + 4; if off-screen, push it inside. Hides after 3 seconds (TIP_HIDE_MS). Only when the list has focus (active pane, window focus). Skin theme.
    /// The hover timer MouseMoveTimer (0x7d78d4, +0x3ec) is created disabled in the constructor (0x7d4a28) and only ever disabled again
    /// (CMMouseLeave 0x7d5708), so the original shows no tip for the item under the mouse; NDR does the same.
    pub(super) fn original_name_tip(&mut self, ctx: &egui::Context, index: usize) {
        let tip = self
            .name_tip
            .borrow_mut()
            .take_if(|(pane, ..)| *pane == index);
        let thumb_tip = self
            .thumb_tip
            .borrow_mut()
            .take_if(|(pane, ..)| *pane == index);
        self.name_tip_shown[index] = None;
        let cursor = self.panes[index].cursor;
        let now = Instant::now();
        let since = match self.tip_since[index] {
            Some((row, at)) if row == cursor => at,
            _ => {
                self.tip_since[index] = Some((cursor, now));
                now
            }
        };
        // Original IsHintMsg: hide on the wheel (WM_MOUSEWHEEL).
        if ctx.input(|i| i.raw_scroll_delta != egui::Vec2::ZERO) {
            self.tip_since[index] = Some((cursor, now - Duration::from_secs(60)));
            return;
        }
        // Original ShowToolTip format 3 (thumbnail view): text position left = item left + (item width − thumbnail size) / 2, width = thumbnail size,
        // measure the height with DrawTextW(DT_CALCRECT | DT_WORDBREAK | DT_CENTER | DT_NOPREFIX) (thumbnail size if narrower), expand by 4 on all sides,
        // and overlap it above the name text (+0x2cc = 0: multi-line centered). NDR aligns it to the first line of the name text inside the cell.
        if let Some((_, row, cell, text_top, thumb, lines)) = thumb_tip {
            let drive = self.panes[index].entries.get(row).is_none_or(|e| e.drive);
            if row != cursor
                || drive
                || self.active != index
                || !self.list_has_focus(ctx)
                || lines.is_empty()
            {
                return;
            }
            let (delay, life) = (
                Duration::from_millis(600),
                Duration::from_millis(600 + TIP_HIDE_MS),
            );
            let elapsed = now.saturating_duration_since(since);
            if elapsed < delay {
                ctx.request_repaint_after(delay - elapsed);
                return;
            }
            if elapsed >= life {
                return;
            }
            ctx.request_repaint_after(life - elapsed);
            let left = (cell.left() + ((cell.width() - thumb) / 2.0).trunc()).round();
            // A filename with no spaces could be much wider than the pane or
            // desktop. The old DT_WORDBREAK layout kept that word on one line,
            // launched a separate egui native viewport and sometimes drew its
            // text outside the popup. Wrap safely in the main window instead.
            let name = self.panes[index].entries[row].name.clone();
            self.name_tip_shown[index] = draw_bounded_name_tip(
                ctx,
                index,
                &name,
                egui::pos2(left, text_top),
                thumb,
                thumb + 8.0,
                self.list_font_size,
                self.list_font_style,
            );
            return;
        }
        let Some((_, row, cell, shown, full)) = tip else {
            return;
        };
        let drive = self.panes[index].entries.get(row).is_none_or(|e| e.drive);
        // ShowToolTip runs only while the list has the focus: a dialog opened before the 600 ms timer (F2 rename on a truncated name) leaves no tip,
        // as on the captured original. Previously NDR drew the tip over its in-window dialog.
        if row != cursor || drive || self.active != index || !self.list_has_focus(ctx) {
            return;
        }
        let header = if self.settings.flag("ShowIcons", true) {
            30.0
        } else {
            14.0
        };
        if header + shown.size().x + 5.0 <= cell.width() {
            return;
        }
        let (delay, life) = (
            Duration::from_millis(600),
            Duration::from_millis(600 + TIP_HIDE_MS),
        );
        let elapsed = now.saturating_duration_since(since);
        if elapsed < delay {
            ctx.request_repaint_after(delay - elapsed);
            return;
        }
        if elapsed >= life {
            return;
        }
        ctx.request_repaint_after(life - elapsed);
        self.name_tip_shown[index] = draw_bounded_name_tip(
            ctx,
            index,
            full.text(),
            egui::pos2(cell.left() + header - 2.0, cell.top() - 2.0),
            full.size().x + 2.0,
            0.0,
            self.list_font_size,
            self.list_font_style,
        );
    }
}

/// Lay out the *complete* filename in the current NDR viewport. The old
/// tooltip used an unbounded single-line galley and created another native
/// viewport when it ran past the window edge. That popup could be wider than
/// the monitor, draw its text offscreen, and corrupt the visual layout. The
/// bounded galley wraps even a 255-character name without spaces. It carries
/// an explicit COLOR_INFOTEXT so a dark-list text color cannot disappear on
/// the Windows COLOR_INFOBK (usually light-yellow) tooltip background.
pub(super) fn bounded_name_tip_layout(
    ctx: &egui::Context,
    name: &str,
    anchor: egui::Pos2,
    preferred_text_width: f32,
    min_width: f32,
    font_size: f32,
    style: u8,
) -> Option<(egui::Rect, std::sync::Arc<egui::Galley>)> {
    const MARGIN: f32 = 8.0;
    const PADDING: f32 = 5.0;
    const MAX_TEXT_WIDTH: f32 = 740.0;
    let screen = ctx.content_rect().shrink(MARGIN);
    if name.is_empty()
        || screen.width() < PADDING * 2.0 + 4.0
        || screen.height() < PADDING * 2.0 + 4.0
    {
        return None;
    }
    let (r, g, b) = native::system_color(23);
    let foreground = Color32::from_rgb(r, g, b);
    let font = egui::FontId::new(
        font_size.max(9.0),
        egui::FontFamily::Name(super::LIST_FONT_FAMILY.into()),
    );
    let text_width = preferred_text_width
        .max(20.0)
        .min(MAX_TEXT_WIDTH)
        .min(screen.width() - PADDING * 2.0);
    let max_rows = ((screen.height() - PADDING * 2.0) / (font.size * 1.3))
        .floor()
        .max(1.0) as usize;
    let mut job = egui::text::LayoutJob::simple(name.to_owned(), font, foreground, text_width);
    job.wrap.break_anywhere = true;
    job.wrap.max_rows = max_rows;
    job.wrap.overflow_character = Some('…');
    if let Some(section) = job.sections.first_mut() {
        if style & 4 != 0 {
            section.format.underline = egui::Stroke::new(1.0_f32, foreground);
        }
        if style & 8 != 0 {
            section.format.strikethrough = egui::Stroke::new(1.0_f32, foreground);
        }
    }
    let galley = ctx.fonts_mut(|fonts| fonts.layout_job(job));
    let width = (galley.size().x + PADDING * 2.0)
        .max(min_width)
        .min(screen.width());
    let height = (galley.size().y + PADDING * 2.0).min(screen.height());
    let x = anchor.x.clamp(screen.left(), screen.right() - width);
    let y = anchor.y.clamp(screen.top(), screen.bottom() - height);
    Some((
        egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(width, height)),
        galley,
    ))
}

pub(super) fn draw_bounded_name_tip(
    ctx: &egui::Context,
    index: usize,
    name: &str,
    anchor: egui::Pos2,
    preferred_text_width: f32,
    min_width: f32,
    font_size: f32,
    style: u8,
) -> Option<egui::Rect> {
    let (rect, galley) = bounded_name_tip_layout(
        ctx,
        name,
        anchor,
        preferred_text_width,
        min_width,
        font_size,
        style,
    )?;
    let color = |index| {
        let (r, g, b) = native::system_color(index);
        Color32::from_rgb(r, g, b)
    };
    let (back, border, fore) = (color(24), color(6), color(23));
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Tooltip,
        egui::Id::new(("ndr-name-tip", index)),
    ));
    painter.rect(
        rect,
        0.0,
        back,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    painter.galley((rect.min + egui::vec2(5.0, 5.0)).round(), galley, fore);
    Some(rect)
}

/// Original TNXToolTipWnd hide time (+0x2c8): the initial value is 5000 (0x7efbd9), but the list constructor changes it to 3000 (0x7d4ef5).
/// Fix: it used to be 5 seconds.
pub(super) const TIP_HIDE_MS: u64 = 3000;

/// The original TNXToolTipWnd is a separate popup window (WS_POPUP | WS_BORDER), so it can extend past the main window, and if it goes off-screen (Screen.Width/Height) it is pushed inside.
/// If the tooltip fits inside the window, returns false (draw it inside the window). If it overflows, show a borderless egui viewport (not activated, pointer passthrough, always on top, no taskbar)
/// at screen coordinates and return true. In environments that cannot draw multiple viewports (e.g. tests), returns false.
pub(super) fn show_tip_window(
    ctx: &egui::Context,
    index: usize,
    rect: egui::Rect,
    paint: &dyn Fn(&egui::Painter, egui::Rect),
) -> bool {
    if ctx.content_rect().contains_rect(rect) || ctx.embed_viewports() {
        return false;
    }
    let (inner, monitor) = ctx.input(|i| (i.viewport().inner_rect, i.viewport().monitor_size));
    let Some(inner) = inner else { return false };
    let mut at = inner.min + rect.min.to_vec2();
    // The original pushes inside Screen.Width/Height. egui only knows the monitor size, not its origin, so push only when the main window is within that size starting from (0, 0).
    if let Some(monitor) = monitor.filter(|m| {
        inner.min.x >= 0.0
            && inner.min.y >= 0.0
            && inner.max.x <= m.x + 1.0
            && inner.max.y <= m.y + 1.0
    }) {
        at.x = at.x.min(monitor.x - rect.width()).max(0.0);
        at.y = at.y.min(monitor.y - rect.height()).max(0.0);
    }
    let builder = egui::ViewportBuilder::default()
        .with_title("NDR")
        .with_decorations(false)
        .with_resizable(false)
        .with_taskbar(false)
        .with_active(false)
        .with_always_on_top()
        .with_mouse_passthrough(true)
        .with_position(at)
        .with_inner_size(rect.size());
    ctx.show_viewport_immediate(
        egui::ViewportId::from_hash_of(("ndr-name-tip-window", index)),
        builder,
        |ctx, _| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    let local = egui::Rect::from_min_size(ui.max_rect().min, rect.size());
                    paint(ui.painter(), local);
                });
        },
    );
    true
}

/// Is the pointer over this row's selection area (when routing a click/double-click to the selection area).
pub(super) fn pointer_in_selection_area(rect: egui::Rect, ui: &egui::Ui) -> bool {
    ui.input(|i| i.pointer.interact_pos())
        .is_some_and(|pos| selection_area(rect).contains(pos) && ui.clip_rect().contains(pos))
}

/// Original MouseDown(0x7d63c8)/MouseMove(0x7d65f0)/MouseUp(0x7d6740) (skin theme). Handles the moment the left button is pressed on this row and returns true.
/// - Shift(+Ctrl): add the range from the current cursor row to the pressed row to the selection; drag anchor (+0x3d4) = previous cursor row, last end (+0x3d8) = pressed row.
/// - Ctrl only: toggle the pressed row (if no row is selected and the previous cursor row differs, also select that row). A plain press just moves the cursor.
/// - If in the selection area (left 12 pixels), additionally toggle that row once more and set anchor = end = that row.
/// While dragging the press over another row, when the last end row differs from the anchor, if Ctrl is not held clear all selection (if Ctrl, deselect only the anchor~last-end rows)
/// and select the anchor~row-under-pointer range. The press ends on button release (range_drag is cleared before pane_ui).
/// Is this the paint that begins an item drag. The C# theme uses egui drag_started_by. The skin theme follows the original FUN_004856d8 (list OnMouseMove):
/// while the left or right button is held, if it moved more than 8 pixels horizontally or vertically from the press point, and the press point is not in the selection area (GetSelAreaAt), begin.
/// Whether to begin is checked every paint while not dragging (App receives it once via file_drag).
pub(super) fn drag_begins(
    response: &egui::Response,
    button: egui::PointerButton,
    skin: bool,
) -> bool {
    if !skin {
        return response.drag_started_by(button);
    }
    if !response.dragged_by(button) {
        return false;
    }
    let (origin, pos, inner) = response.ctx.input(|i| {
        (
            i.pointer.press_origin(),
            i.pointer.latest_pos(),
            i.viewport().inner_rect,
        )
    });
    // The captured pointer can leave the client between two frames.
    let pos = pos.or_else(|| {
        if cfg!(test) {
            None
        } else {
            native::cursor_position().zip(inner).map(|((x, y), rect)| {
                let scale = response.ctx.pixels_per_point();
                egui::pos2(x as f32 / scale - rect.min.x, y as f32 / scale - rect.min.y)
            })
        }
    });
    let (Some(origin), Some(pos)) = (origin, pos) else {
        return false;
    };
    !selection_area(response.rect).contains(origin)
        && ((pos.x - origin.x).abs() > 8.0 || (pos.y - origin.y).abs() > 8.0)
}

/// Left button press tracking (windows_double_press): this paint number, the previous press (time, position), and whether the previous press was a second press.
#[derive(Clone, Copy, Default)]
struct PressTrack {
    frame: u64,
    last: Option<(f64, egui::Pos2)>,
    last_double: bool,
}

/// Is the previous (or this paint's) left button press a second press by the Windows standard (WM_LBUTTONDBLCLK). The original controls take it as Windows decides:
/// if it is within GetDoubleClickTime of the prior press and inside an SM_CXDOUBLECLK × SM_CYDOUBLECLK rectangle centered on the prior press, it is a second
/// press, and the press after that is a normal press again. egui looks only at time (a fast double press on different rows also counts), so this is checked alongside it.
/// Counted once per paint (called at the top of App::update and by the list rows).
pub(super) fn windows_double_press(ctx: &egui::Context) -> bool {
    let id = egui::Id::new("ndr-windows-double-press");
    let frame = ctx.cumulative_frame_nr() + 1;
    let (press, time, scale) = ctx.input(|i| {
        let press = i.events.iter().rev().find_map(|e| match e {
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                ..
            } => Some(*pos),
            _ => None,
        });
        (press, i.time, i.pixels_per_point)
    });
    ctx.data_mut(|d| {
        let mut track = d.get_temp::<PressTrack>(id).unwrap_or_default();
        if track.frame != frame {
            track.frame = frame;
            if let Some(pos) = press {
                let (ms, cx, cy) = native::double_click_metrics();
                let (half_x, half_y) = (cx as f32 / scale / 2.0, cy as f32 / scale / 2.0);
                let double = !track.last_double
                    && track.last.is_some_and(|(at, from)| {
                        (time - at) * 1000.0 <= ms as f64
                            && (pos.x - from.x).abs() <= half_x
                            && (pos.y - from.y).abs() <= half_y
                    });
                track.last = Some((time, pos));
                track.last_double = double;
            }
            d.insert_temp(id, track);
        }
        track.last_double
    })
}

/// A click that became a second press by the Windows standard (windows_double_press). egui double_clicked is not used: egui turns a third press within 2 × the interval
/// into a triple click and hides the double click (pressing one item and then double-clicking another within 1 second would not open it),
/// but Windows has no triple click (the press after the second press is a normal press again).
pub(super) fn windows_double_clicked(response: &egui::Response) -> bool {
    let double = windows_double_press(&response.ctx);
    response.clicked() && double
}

pub(super) fn original_press_input(
    pane: &mut Pane,
    row: usize,
    rect: egui::Rect,
    ui: &egui::Ui,
) -> bool {
    original_press(pane, row, rect, ui, false)
}

/// The thumbnail (format 3) variant of original_press_input: the original MouseDown does not check the selection area (GetSelAreaAt) in format 3,
/// and MouseMove does not drag-select in format 3 either.
pub(super) fn original_thumbnail_press(
    pane: &mut Pane,
    row: usize,
    rect: egui::Rect,
    ui: &egui::Ui,
) -> bool {
    original_press(pane, row, rect, ui, true)
}

fn original_press(
    pane: &mut Pane,
    row: usize,
    rect: egui::Rect,
    ui: &egui::Ui,
    thumbnails: bool,
) -> bool {
    let (pressed, down, pos, moved, modifiers) = ui.input(|i| {
        (
            i.pointer.primary_pressed(),
            i.pointer.primary_down(),
            i.pointer.interact_pos(),
            i.pointer.delta() != egui::Vec2::ZERO,
            i.modifiers,
        )
    });
    let double_press = windows_double_press(ui.ctx());
    let Some(pos) = pos.filter(|p| ui.clip_rect().contains(*p)) else {
        return false;
    };
    // Fix: since raw input is read, if another layer (dialog/message box/menu) is on top, that press is not for the list. Previously the OK button
    // of the Compress window, when sitting over another pane's row, made that pane the active pane and the archive was created in the other pane's folder.
    if ui
        .ctx()
        .layer_id_at(pos)
        .is_some_and(|layer| layer != ui.layer_id())
    {
        return false;
    }
    // Original MouseDown(0x7d63c8): only the selection-changing branch is left-button-only (ssLeft 8); SetItemFocused and clearing the search text happen for any button.
    // Fix: previously a middle-button press did nothing (the right button is handled separately).
    if ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Middle)) && rect.contains(pos) {
        pane.item_pressed = true;
        pane.cursor = row;
        return true;
    }
    if pressed && rect.contains(pos) {
        // The original MouseDown(0x7d63c8) does not touch the selection/cursor on the second press of a double click (ssDouble, WM_LBUTTONDBLCLK).
        // The second press within the Windows standard (windows_double_press) is that one. The third press is a normal press again.
        if double_press {
            return true;
        }
        pane.item_pressed = true;
        let before = pane.cursor.min(pane.entries.len().saturating_sub(1));
        if modifiers.shift {
            for j in before.min(row)..=before.max(row) {
                pane.selected.insert(j);
            }
            pane.range_drag = Some((before, row));
        } else if modifiers.ctrl {
            if pane.selected.is_empty() && before != row && before < pane.entries.len() {
                pane.selected.insert(before);
            }
            if !pane.selected.insert(row) {
                pane.selected.remove(&row);
            }
        }
        pane.cursor = row;
        pane.anchor = row;
        if thumbnails {
            pane.range_drag = None;
        } else if selection_area(rect).contains(pos) {
            if !pane.selected.insert(row) {
                pane.selected.remove(&row);
            }
            pane.range_drag = Some((row, row));
        }
        return true;
    }
    if thumbnails {
        return false;
    }
    if let (true, true, true, Some((anchor, last))) =
        (down, moved, rect.contains(pos), pane.range_drag)
    {
        if last != anchor {
            if modifiers.ctrl {
                for j in anchor.min(last)..=anchor.max(last) {
                    pane.selected.remove(&j);
                }
            } else {
                pane.selected.clear();
            }
        }
        for j in anchor.min(row)..=anchor.max(row) {
            pane.selected.insert(j);
        }
        pane.range_drag = Some((anchor, row));
    }
    false
}

/// Selection and cursor when a list row is pressed.
/// The skin theme follows the original TNXCustomFileListView.MouseDown(0x7d63c8): a plain press and the right button only move the cursor and leave the selection,
/// Shift(+Ctrl) adds the range from the current cursor to the pressed row to the selection, and Ctrl toggles the pressed row (if no row is selected, also select the previous cursor row).
/// The C# theme follows the C# version (WPF list): a plain press clears the selection, Shift selects from the anchor row, and the right button clears the selection if the row is not selected.
/// What to show when a list row is right-clicked (original FUN_00484e8c).
pub(super) enum ListMenu {
    /// Do not show (archive/FTP pane, no cursor item).
    None,
    /// Original pmMain (`list_context_menu`).
    Main,
    /// Original FUN_00486104: Explorer (shell) menu.
    Shell(Vec<PathBuf>),
}

impl App {
    pub(super) fn request_shell_menu(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>) {
        egui::Popup::close_all(ctx);
        // The click frame can already contain the NDR popup's shapes.
        // Present one frame without it before TrackPopupMenuEx blocks the UI.
        self.pending_shell_menu = Some((ctx.cumulative_frame_nr() + 2, paths));
        ctx.request_repaint();
    }

    pub(super) fn poll_shell_menu(
        &mut self,
        ctx: &egui::Context,
        show: impl FnOnce(&[PathBuf]) -> Result<(), String>,
    ) {
        let Some((ready_at, _)) = &mut self.pending_shell_menu else {
            return;
        };
        let frame = ctx.cumulative_frame_nr();
        if egui::Popup::is_any_open(ctx) {
            egui::Popup::close_all(ctx);
            *ready_at = frame + 2;
        }
        if frame < *ready_at {
            ctx.request_repaint();
            return;
        }
        if let Some((_, paths)) = self.pending_shell_menu.take()
            && let Err(error) = show(&paths)
        {
            self.status = error;
        }
    }

    /// Original list OnContextPopup(FUN_00484e8c): shown only in a local pane (FUN_00481948 = 0). If "Right-click: use Explorer menu"
    /// (chkExplorerMenu, setting +0xd1) is on, or there is no selection and the cursor item is a drive (kind 4), use the Explorer menu (FUN_00486104:
    /// the drive if a drive, otherwise the selected items or the cursor item); otherwise pmMain.
    pub(super) fn list_menu_kind(&self, index: usize) -> ListMenu {
        let pane = &self.panes[index];
        if pane.loading {
            return ListMenu::None;
        }
        // Virtual entries are never sent to the Windows shell menu.
        if pane.vault.is_some() || pane.remote.is_some() || pane.archive.is_some() {
            return ListMenu::Main;
        }
        let Some(focused) = pane.entries.get(pane.cursor) else {
            return ListMenu::None;
        };
        if pane.selected.is_empty() && focused.drive {
            return ListMenu::Shell(vec![focused.path.clone()]);
        }
        if self.settings.flag("UseExplorerMenu", false) {
            let targets = pane.targets();
            return if targets.is_empty() {
                ListMenu::None
            } else {
                ListMenu::Shell(targets)
            };
        }
        ListMenu::Main
    }

    /// Original list OnMouseDown(FUN_00485078): if the left button is pressed while the right button is held (Shift state ssRight), then if "use Explorer menu" is
    /// off, or there is no selection and the cursor item is a drive, show the Explorer (shell) menu (FUN_00486104: local pane only; the drive if a drive, otherwise
    /// the selected items or the cursor item); if on, show pmMain at the press point (the opposite of the right-button menu).
    pub(super) fn rocker_menu_kind(&self, index: usize) -> ListMenu {
        let pane = &self.panes[index];
        if pane.loading {
            return ListMenu::None;
        }
        if pane.remote.is_some() || pane.archive.is_some() || pane.vault.is_some() {
            return ListMenu::Main;
        }
        let Some(focused) = pane.entries.get(pane.cursor) else {
            return ListMenu::None;
        };
        let drive_cursor = pane.selected.is_empty() && focused.drive;
        if !self.settings.flag("UseExplorerMenu", false) || drive_cursor {
            if drive_cursor {
                return ListMenu::Shell(vec![focused.path.clone()]);
            }
            let targets = pane.targets();
            return if targets.is_empty() {
                ListMenu::None
            } else {
                ListMenu::Shell(targets)
            };
        }
        ListMenu::Main
    }
}

pub(super) fn row_pressed(
    pane: &mut Pane,
    row: usize,
    modifiers: egui::Modifiers,
    secondary: bool,
    original: bool,
) {
    if row >= pane.entries.len() {
        return;
    }
    if original {
        if !secondary {
            if modifiers.shift {
                let from = pane.cursor.min(pane.entries.len().saturating_sub(1));
                for j in from.min(row)..=from.max(row) {
                    pane.selected.insert(j);
                }
            } else if modifiers.ctrl {
                if pane.selected.is_empty()
                    && pane.cursor != row
                    && pane.cursor < pane.entries.len()
                {
                    pane.selected.insert(pane.cursor);
                }
                if !pane.selected.insert(row) {
                    pane.selected.remove(&row);
                }
            }
        }
        pane.anchor = row;
    } else if secondary {
        if !pane.selected.contains(&row) {
            pane.selected.clear();
        }
    } else if modifiers.shift {
        let anchor = pane.anchor.min(pane.entries.len() - 1);
        for j in anchor.min(row)..=anchor.max(row) {
            pane.selected.insert(j);
        }
    } else if modifiers.ctrl {
        if !pane.selected.insert(row) {
            pane.selected.remove(&row);
        }
    } else {
        pane.selected.clear();
        pane.anchor = row;
    }
    pane.cursor = row;
}

type ListingWork = Box<dyn FnOnce() + Send + 'static>;
type ListingSlot = Arc<Mutex<Option<ListingWork>>>;

/// One running and at most one pending request per local pane. Remote,
/// archive and unsupported volumes retain their independent workers.
#[derive(Default)]
pub(super) struct ListingLane {
    worker: Option<(ListingSlot, mpsc::SyncSender<()>)>,
}
impl ListingLane {
    /// Release superseded queued captures even when an older provider call
    /// is blocked. Running work remains fenced by its cancellation token.
    pub(super) fn cancel_pending(&mut self) {
        if let Some((slot, _)) = &self.worker {
            let retired = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
            drop(retired);
        }
    }
    pub(super) fn submit(&mut self, work: ListingWork) {
        if self.worker.is_none() {
            let slot: ListingSlot = Arc::new(Mutex::new(None));
            let (tx, rx) = mpsc::sync_channel(1);
            let pending = slot.clone();
            if thread::Builder::new()
                .name("ndr-local-listing".into())
                .spawn(move || {
                    while rx.recv().is_ok() {
                        let work = pending.lock().unwrap_or_else(|e| e.into_inner()).take();
                        if let Some(work) = work {
                            work();
                        }
                    }
                })
                .is_err()
            {
                thread::spawn(work);
                return;
            }
            self.worker = Some((slot, tx));
        }
        let (slot, tx) = self.worker.as_ref().unwrap();
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(work);
        if let Err(mpsc::TrySendError::Disconnected(_)) = tx.try_send(()) {
            let work = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
            self.worker = None;
            if let Some(work) = work {
                thread::spawn(work);
            }
        }
    }
}

/// A worker may finish the expensive sorting and presentation for large
/// local lists before handing a single owned result to the UI.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct LocalListingPlan {
    options: ndr::listing::SortOptions,
    theme: String,
    group_descending: bool,
    filter: String,
    sort_colors: Option<Arc<serde_json::Map<String, serde_json::Value>>>,
    nexus_colors: Option<Arc<serde_json::Map<String, serde_json::Value>>>,
    view: super::list_view::ViewPlan,
    field: FieldMaxPlan,
}
/// A bounded, cancellable resort of the current ordinary local snapshot.
/// Old row identities stay valid until the result is committed.
pub(super) struct PendingSort {
    generation: u64,
    revision: u64,
    day: chrono::NaiveDate,
    rows: std::sync::Weak<Vec<Entry>>,
    plan: LocalListingPlan,
    cancel: Arc<AtomicBool>,
    result: Receiver<Option<SortedSnapshot>>,
}
impl Drop for PendingSort {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
struct SortedSnapshot {
    entries: Vec<Entry>,
    view: PaneView,
    field: Option<FieldMax>,
    old_to_new: Vec<u32>,
}
fn sort_identity(entry: &Entry) -> (&Path, u8) {
    (
        &entry.path,
        if entry.drive {
            4
        } else if entry.is_parent() {
            2
        } else {
            1
        },
    )
}

// Store a thin reference, not a fat Path reference plus a role byte.
// Hash/equality still use the complete path and role, never a hash alone.
#[derive(Clone, Copy)]
struct SortIdentity<'a>(&'a Entry);
impl PartialEq for SortIdentity<'_> {
    fn eq(&self, other: &Self) -> bool {
        sort_identity(self.0) == sort_identity(other.0)
    }
}
impl Eq for SortIdentity<'_> {}
impl std::hash::Hash for SortIdentity<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&sort_identity(self.0), state);
    }
}

fn sorted_worker_rows(
    source: &[Entry],
    options: &ndr::listing::SortOptions,
    color: &dyn Fn(&Entry) -> u32,
    group_mode: &str,
    category: &str,
    group_descending: bool,
    cancel: &AtomicBool,
) -> Option<(Vec<Entry>, Vec<u32>)> {
    // Duplicate path/role identities still take the historical synchronous
    // path. Retire the validation set before allocating the sorted copy.
    {
        let mut seen = HashSet::with_capacity(source.len());
        for (i, entry) in source.iter().enumerate() {
            if i % 1024 == 0 && cancel.load(Ordering::Relaxed) {
                return None;
            }
            if !seen.insert(SortIdentity(entry)) {
                return None;
            }
        }
    }
    let order = ndr::listing::sort_pane_order(
        source,
        options,
        color,
        group_mode,
        category,
        group_descending,
    )?;
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let mut entries = Vec::with_capacity(source.len());
    let mut old_to_new = vec![0u32; source.len()];
    for (i, old) in order.into_iter().enumerate() {
        if i % 1024 == 0 && cancel.load(Ordering::Relaxed) {
            return None;
        }
        old_to_new[old as usize] = i as u32;
        entries.push(source[old as usize].clone());
    }
    Some((entries, old_to_new))
}
#[cfg(test)]
mod borrowed_sort_tests {
    use super::*;
    fn rows(n: usize) -> Vec<Entry> {
        (0..n)
            .map(|i| {
                let name = format!("file-{:07}.{}", i, ["txt", "png", "zip", "log"][i % 4]);
                Entry {
                    path: PathBuf::from(r"D:\owned-qa\directory").join(&name),
                    name,
                    is_dir: i % 101 == 0,
                    size: ((i * 7919) % 8192) as u64,
                    modified: None,
                    hidden: false,
                    attributes: 32,
                    drive: false,
                }
            })
            .collect()
    }
    fn options() -> ndr::listing::SortOptions {
        ndr::listing::SortOptions {
            folder_mode: "Name".into(),
            folder_descending: false,
            file_mode: "Name".into(),
            file_descending: true,
            logical: true,
        }
    }
    fn previous(source: &[Entry], opts: &ndr::listing::SortOptions) -> (Vec<Entry>, Vec<u32>) {
        let mut entries = source.to_vec();
        ndr::listing::sort_pane_entries(&mut entries, opts, &|_| u32::MAX, "None", "Auto", false);
        let mut positions = HashMap::with_capacity(entries.len());
        for (i, e) in entries.iter().enumerate() {
            assert!(positions.insert(sort_identity(e), i as u32).is_none());
        }
        let inverse = source
            .iter()
            .map(|e| positions[&sort_identity(e)])
            .collect();
        drop(positions);
        (entries, inverse)
    }
    #[test]
    fn borrowed_worker_order_matches_exact_identity_mapping_and_refuses_duplicates() {
        let mut rows = rows(20_000);
        let opts = options();
        let cancel = AtomicBool::new(false);
        let expected = previous(&rows, &opts);
        let actual =
            sorted_worker_rows(&rows, &opts, &|_| u32::MAX, "None", "Auto", false, &cancel)
                .unwrap();
        assert_eq!(expected.1, actual.1);
        assert!(
            expected
                .0
                .iter()
                .map(|e| &e.path)
                .eq(actual.0.iter().map(|e| &e.path))
        );
        rows.push(rows[1].clone());
        assert!(
            sorted_worker_rows(&rows, &opts, &|_| u32::MAX, "None", "Auto", false, &cancel)
                .is_none()
        );
        cancel.store(true, Ordering::Relaxed);
        assert!(
            sorted_worker_rows(
                &rows[..20_000],
                &opts,
                &|_| u32::MAX,
                "None",
                "Auto",
                false,
                &cancel
            )
            .is_none()
        );
    }
    #[test]
    #[ignore = "controlled sort worker timing and separate-process million-row peak memory"]
    fn borrowed_worker_sort_ab() {
        use windows_sys::Win32::System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
            Threading::GetCurrentProcess,
        };
        fn memory() -> (usize, usize) {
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
        }
        let mode = std::env::var("NDR_QA_SORT_MAP_MODE").unwrap_or_default();
        let n = if mode.is_empty() { 100_000 } else { 1_000_000 };
        let source = rows(n);
        let opts = options();
        let cancel = AtomicBool::new(false);
        let start_memory = memory();
        let run = |new: bool| {
            if new {
                sorted_worker_rows(
                    &source,
                    &opts,
                    &|_| u32::MAX,
                    "None",
                    "Auto",
                    false,
                    &cancel,
                )
                .unwrap()
            } else {
                previous(&source, &opts)
            }
        };
        if !mode.is_empty() {
            let start = Instant::now();
            let (entries, inverse) = run(mode == "new");
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            let end_memory = memory();
            assert_eq!(entries.len(), n);
            assert!(
                source
                    .iter()
                    .zip(&inverse)
                    .all(|(e, &i)| e.path == entries[i as usize].path)
            );
            eprintln!(
                "SORT_MAP_MEMORY mode={mode} count={n} elapsed_ms={elapsed:.3} start_private={} start_peak={} end_private={} end_peak={}",
                start_memory.0, start_memory.1, end_memory.0, end_memory.1
            );
        } else {
            let mut samples = [Vec::new(), Vec::new()];
            for round in 0..5 {
                let mut reference = None;
                for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let t = Instant::now();
                    let (entries, inverse) = run(mode == 1);
                    samples[mode].push(t.elapsed().as_secs_f64() * 1000.0);
                    assert!(
                        source
                            .iter()
                            .zip(&inverse)
                            .all(|(e, &i)| e.path == entries[i as usize].path)
                    );
                    if let Some(expected) = reference.take() {
                        assert_eq!(inverse, expected);
                    } else {
                        reference = Some(inverse);
                    }
                }
            }
            samples.iter_mut().for_each(|s| s.sort_by(f64::total_cmp));
            eprintln!(
                "SORT_MAP_AB count={n} old_ms={:.3} new_ms={:.3} samples={samples:?}",
                samples[0][2], samples[1][2]
            );
        }
    }
}

impl LocalListingPlan {
    fn sort_snapshot(
        &self,
        source: &[Entry],
        descriptions: &HashMap<String, String>,
        drives: &HashMap<PathBuf, (String, u32, Option<(u64, u64)>)>,
        cancel: &AtomicBool,
    ) -> Option<SortedSnapshot> {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let palette = (self.options.file_mode == "Color" || self.options.folder_mode == "Color")
            .then(|| {
                ndr::listing::ColorSortPlan::new(
                    self.sort_colors.as_deref(),
                    self.nexus_colors.as_deref(),
                    &self.theme,
                )
            });
        let color = |entry: &Entry| palette.as_ref().map_or(u32::MAX, |p| p.key(entry));
        let (entries, old_to_new) = sorted_worker_rows(
            source,
            &self.options,
            &color,
            &self.view.group_mode,
            &self.view.category_mode,
            self.group_descending,
            cancel,
        )?;
        let view = super::list_view::build_view(
            &self.view,
            &entries,
            descriptions,
            drives,
            None,
            None,
            true,
            true,
            PaneView::default(),
            Some(cancel),
        )?;
        let field = self.field.measure(&entries, &view, cancel);
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        Some(SortedSnapshot {
            entries,
            view,
            field,
            old_to_new,
        })
    }
}
pub(super) struct DisplayedSnapshot {
    pub(super) revision: u64,
    pub(super) content_revision: u64,
    pub(super) plan: LocalListingPlan,
    pub(super) day: chrono::NaiveDate,
}
pub(super) struct PartialLocalListing {
    base: u64,
    plan: LocalListingPlan,
    parent: Option<Entry>,
    view: PaneView,
    day: chrono::NaiveDate,
    pub(super) removed: Vec<std::ffi::OsString>,
    pub(super) structural: bool,
}
pub(super) struct PreparedLocalListing {
    pub(super) plan: LocalListingPlan,
    pub(super) day: chrono::NaiveDate,
    pub(super) stage_us: [u64; 4],
    pub(super) shared: bool,
    pub(super) view: super::list_view::PaneView,
    pub(super) field: Option<(FieldMaxPlan, FieldMax)>,
    pub(super) summary: super::main_window::PaneSummary,
}
// A single in-flight twin preparation. Only equal, cache-verified
// revisions and exact presentation plans may share immutable cell strings.
// The two panes keep their own Entry/row arrays and independent selection.
#[derive(Default)]
pub(super) struct TwinPreparation {
    slot: Mutex<Option<TwinSlot>>,
    ready: std::sync::Condvar,
    serial: std::sync::atomic::AtomicU64,
}
#[derive(PartialEq)]
struct TwinKey {
    revision: u64,
    plan: LocalListingPlan,
    day: chrono::NaiveDate,
    parent: Option<(PathBuf, u32, Option<std::time::SystemTime>)>,
    len: usize,
}
struct TwinSlot {
    key: TwinKey,
    token: u64,
    waiting: bool,
    result: Option<PreparedLocalListing>,
    published: Option<Instant>,
}
struct TwinOwner<'a> {
    pool: &'a TwinPreparation,
    token: u64,
}
enum TwinClaim<'a> {
    Owner(TwinOwner<'a>),
    Shared(PreparedLocalListing),
    Independent,
}
impl TwinPreparation {
    pub(super) fn retire_ready(&self, settled: bool) {
        if let Ok(mut slot) = self.slot.try_lock() {
            if slot.as_ref().is_some_and(|s| {
                !s.waiting
                    && s.published
                        .is_some_and(|at| settled || at.elapsed() >= Duration::from_secs(1))
            }) {
                *slot = None;
            }
        }
    }
    fn claim(&self, key: TwinKey, cancel: &AtomicBool) -> TwinClaim<'_> {
        let Ok(mut slot) = self.slot.lock() else {
            return TwinClaim::Independent;
        };
        if cancel.load(Ordering::Relaxed) {
            return TwinClaim::Independent;
        }
        // Only one completed pair may be retained. If the matching
        // consumer was slower to read/sort, let it reuse the O(1)
        // immutable snapshot during a short handoff window.
        if slot.as_ref().is_some_and(|s| {
            !s.waiting
                && s.published
                    .is_some_and(|at| at.elapsed() >= Duration::from_secs(1) || s.key != key)
        }) {
            *slot = None;
        }
        if slot.is_none() {
            let token = self.serial.fetch_add(1, Ordering::Relaxed);
            *slot = Some(TwinSlot {
                key,
                token,
                waiting: false,
                result: None,
                published: None,
            });
            return TwinClaim::Owner(TwinOwner { pool: self, token });
        }
        let current = slot.as_mut().unwrap();
        if current.key != key || current.waiting {
            return TwinClaim::Independent;
        }
        current.waiting = true;
        let token = current.token;
        let wait_ms = match current.key.len {
            0..=16_384 => 220,
            16_385..=65_536 => 550,
            _ => 1000,
        };
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            if let Some(current) = slot.as_mut().filter(|s| s.token == token) {
                if cancel.load(Ordering::Relaxed) {
                    // The owner may already have published. Do not retain
                    // a result for a cancelled consumer indefinitely.
                    if current.result.is_some() {
                        *slot = None;
                    } else {
                        current.waiting = false;
                    }
                    return TwinClaim::Independent;
                }
                if let Some(result) = current.result.take() {
                    *slot = None;
                    return TwinClaim::Shared(result);
                }
                if Instant::now() >= deadline {
                    current.waiting = false;
                    return TwinClaim::Independent;
                }
            } else {
                return TwinClaim::Independent;
            }
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(10));
            match self.ready.wait_timeout(slot, wait) {
                Ok((next, _)) => slot = next,
                Err(_) => return TwinClaim::Independent,
            }
        }
    }
}
impl TwinOwner<'_> {
    fn publish(&self, result: &PreparedLocalListing) {
        if let Ok(mut slot) = self.pool.slot.lock() {
            if let Some(s) = slot.as_mut().filter(|s| s.token == self.token) {
                s.published = Some(Instant::now());
                s.result = Some(PreparedLocalListing {
                    plan: result.plan.clone(),
                    day: result.day,
                    stage_us: [0; 4],
                    shared: true,
                    view: result.view.clone_local_shared(),
                    field: result.field.clone(),
                    summary: result.summary.clone(),
                });
                self.pool.ready.notify_all();
            }
        }
    }
}
impl Drop for TwinOwner<'_> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.pool.slot.lock() {
            if slot
                .as_ref()
                .is_some_and(|s| s.token == self.token && s.result.is_none())
            {
                *slot = None;
            }
            self.pool.ready.notify_all();
        }
    }
}
#[cfg(test)]
pub(super) fn test_large_twin_rendezvous(app: &App) {
    let pool = TwinPreparation::default();
    let cancel = AtomicBool::new(false);
    let plan = LocalListingPlan::capture(app, 0);
    let day = chrono::Local::now().date_naive();
    let key = || TwinKey {
        revision: 1,
        plan: plan.clone(),
        day,
        parent: None,
        len: 100_000,
    };
    let TwinClaim::Owner(owner) = pool.claim(key(), &cancel) else {
        panic!("missing owner")
    };
    let result = PreparedLocalListing {
        plan: plan.clone(),
        day,
        stage_us: [0; 4],
        shared: false,
        view: PaneView::default(),
        field: None,
        summary: super::main_window::PaneSummary::default(),
    };
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| matches!(pool.claim(key(), &cancel), TwinClaim::Shared(_)));
        let until = Instant::now() + Duration::from_secs(2);
        while !pool
            .slot
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.waiting)
        {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
        // Longer than the old 180ms limit, but below the large-list bound.
        std::thread::sleep(Duration::from_millis(300));
        owner.publish(&result);
        assert!(worker.join().unwrap());
    });
    drop(owner);
    assert!(pool.slot.lock().unwrap().is_none());
    // Owner finishes before the second worker reaches the rendezvous.
    let TwinClaim::Owner(owner) = pool.claim(key(), &cancel) else {
        panic!("slot not released")
    };
    owner.publish(&result);
    drop(owner);
    assert!(matches!(pool.claim(key(), &cancel), TwinClaim::Shared(_)));
    assert!(pool.slot.lock().unwrap().is_none());
    let TwinClaim::Owner(owner) = pool.claim(key(), &cancel) else {
        panic!("slot not released")
    };
    owner.publish(&result);
    drop(owner);
    pool.retire_ready(true);
    assert!(pool.slot.lock().unwrap().is_none());
    let TwinClaim::Owner(owner) = pool.claim(key(), &cancel) else {
        panic!("slot not released")
    };
    owner.publish(&result);
    drop(owner);
    let mut next = key();
    next.revision = 2;
    let TwinClaim::Owner(owner) = pool.claim(next, &cancel) else {
        panic!("stale revision reused")
    };
    drop(owner);
    assert!(pool.slot.lock().unwrap().is_none());
}

impl LocalListingPlan {
    pub(super) fn capture(app: &App, index: usize) -> Self {
        let folder_mode = app.side_text(index, "FolderSortMode", "Auto");
        let file_mode = app.side_text(index, "SortMode", "Name");
        let color_sort = folder_mode == "Color" || file_mode == "Color";
        Self {
            options: ndr::listing::SortOptions {
                folder_mode,
                folder_descending: app.side_flag(index, "FolderSortDescending", false),
                file_mode,
                file_descending: app.side_flag(index, "SortDescending", false),
                logical: app.settings.flag("UseLogicalSort", true),
            },
            theme: app.settings.text("Theme", ndr::styles::DEFAULT_THEME),
            group_descending: app.side_flag(index, "GroupDescending", false),
            filter: app.panes[index].filter.clone(),
            sort_colors: color_sort
                .then(|| app.color_maps().0.cloned().map(Arc::new))
                .flatten(),
            nexus_colors: app.color_maps().1.cloned().map(Arc::new),
            view: super::list_view::ViewPlan::capture(app, index),
            field: FieldMaxPlan::capture(app, index),
        }
    }
    pub(super) fn supports_partial(&self) -> bool {
        self.filter.is_empty()
            && (matches!(
                self.options.file_mode.as_str(),
                "Name" | "Extension" | "Size" | "Modified" | "Attributes"
            ) && matches!(
                self.view.group_mode.as_str(),
                "None" | "Extension" | "Category" | "Size" | "Time"
            ) || matches!(self.options.file_mode.as_str(), "Color" | "None")
                && matches!(
                    self.view.group_mode.as_str(),
                    "None" | "Extension" | "Category"
                ))
    }
    pub(super) fn prepare_partial(
        self,
        path: &Path,
        entries: &[Entry],
        descriptions: &HashMap<String, String>,
        drive_infos: &HashMap<PathBuf, (String, u32, Option<(u64, u64)>)>,
        cancel: &AtomicBool,
        base: u64,
    ) -> Option<PartialLocalListing> {
        let day = chrono::Local::now().date_naive();
        let view = super::list_view::build_view(
            &self.view,
            entries,
            descriptions,
            drive_infos,
            None,
            None,
            true,
            true,
            PaneView::default(),
            Some(cancel),
        )?;
        Some(PartialLocalListing {
            base,
            plan: self,
            parent: local_parent_item(path),
            view,
            day,
            removed: Vec::new(),
            structural: false,
        })
    }
    fn prepare(
        self,
        path: &Path,
        entries: &mut Vec<Entry>,
        descriptions: &HashMap<String, String>,
        drive_infos: &HashMap<PathBuf, (String, u32, Option<(u64, u64)>)>,
        cancel: &AtomicBool,
        twin: Option<(&TwinPreparation, u64)>,
    ) -> Option<PreparedLocalListing> {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let sorting = Instant::now();
        for entry in entries.iter_mut() {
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
        if !self.filter.is_empty() {
            let filter = ndr::parity::CompiledFilter::new(&self.filter);
            entries.retain(|e| e.drive || e.is_dir || filter.matches(&e.name));
        }
        if let Some(parent) = local_parent_item(path) {
            entries.retain(|e| !e.is_parent());
            entries.reserve_exact(1);
            entries.insert(0, parent);
        }
        let palette = (self.options.file_mode == "Color" || self.options.folder_mode == "Color")
            .then(|| {
                ndr::listing::ColorSortPlan::new(
                    self.sort_colors.as_deref(),
                    self.nexus_colors.as_deref(),
                    &self.theme,
                )
            });
        let color = |entry: &Entry| palette.as_ref().map_or(u32::MAX, |p| p.key(entry));
        ndr::listing::sort_pane_entries(
            entries,
            &self.options,
            &color,
            &self.view.group_mode,
            &self.view.category_mode,
            self.group_descending,
        );
        let sort_us = sorting.elapsed().as_micros() as u64;
        let viewing = Instant::now();
        let day = chrono::Local::now().date_naive();
        let owner = if let Some((pool, revision)) =
            twin.filter(|_| descriptions.is_empty() && drive_infos.is_empty())
        {
            let parent = entries
                .first()
                .filter(|e| e.is_parent())
                .map(|e| (e.path.clone(), e.attributes, e.modified));
            match pool.claim(
                TwinKey {
                    revision,
                    plan: self.clone(),
                    day,
                    parent,
                    len: entries.len(),
                },
                cancel,
            ) {
                TwinClaim::Owner(owner) => Some(owner),
                TwinClaim::Shared(mut result) => {
                    result.stage_us[0] = sort_us;
                    result.stage_us[1] = viewing.elapsed().as_micros() as u64;
                    return (!cancel.load(Ordering::Relaxed)).then_some(result);
                }
                TwinClaim::Independent => None,
            }
        } else {
            None
        };
        let view = super::list_view::build_view(
            &self.view,
            entries,
            descriptions,
            drive_infos,
            None,
            None,
            true,
            true,
            super::list_view::PaneView::default(),
            Some(cancel),
        )?;
        let view_us = viewing.elapsed().as_micros() as u64;
        let measuring = Instant::now();
        let field = self
            .field
            .measure(entries, &view, cancel)
            .map(|fm| (self.field.clone(), fm));
        let field_us = measuring.elapsed().as_micros() as u64;
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let summarizing = Instant::now();
        let summary = super::main_window::summarize(entries);
        let summary_us = summarizing.elapsed().as_micros() as u64;
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let result = PreparedLocalListing {
            plan: self,
            day,
            stage_us: [sort_us, view_us, field_us, summary_us],
            shared: false,
            view,
            field,
            summary,
        };
        if let Some(owner) = owner {
            owner.publish(&result);
        }
        Some(result)
    }
}

impl App {
    /// A drive metadata publication does not change the ordinary directory.
    /// Preserve its rows, marks, scroll, summary, and watcher.
    pub(super) fn apply_drive_snapshot(
        &mut self,
        index: usize,
        items: &[(PathBuf, Option<DriveInfo>)],
    ) -> bool {
        let pane = &self.panes[index];
        if pane.loading
            || pane.error.is_some()
            || pane.remote.is_some()
            || pane.archive.is_some()
            || pane.vault.is_some()
            || pane.listed.as_deref() != Some(location_key(pane).as_str())
        {
            return false;
        }
        let old = pane.entries.len();
        let prefix = old - pane.drive_count();
        let drives_view = is_drives(&pane.path);
        if drives_view && prefix != 0 {
            return false;
        }
        let infos: HashMap<_, _> = items
            .iter()
            .filter_map(|(root, info)| info.clone().map(|info| (root.clone(), info)))
            .collect();
        let mut entries: Vec<_> = items
            .iter()
            .map(|(root, _)| Entry {
                name: if drives_view {
                    root.to_string_lossy().into_owned()
                } else {
                    root.to_string_lossy().trim_end_matches('\\').to_owned()
                },
                path: root.clone(),
                is_dir: true,
                size: 0,
                modified: None,
                hidden: false,
                attributes: 0x10,
                drive: true,
            })
            .collect();
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let same_roots = pane.entries[prefix..]
            .iter()
            .map(|e| (&e.path, &e.name))
            .eq(entries.iter().map(|e| (&e.path, &e.name)));
        if same_roots {
            if pane.drive_infos == infos {
                return true;
            }
            let label = |map: &HashMap<PathBuf, DriveInfo>, root: &Path| {
                map.get(root).map(|i| i.0.clone()).unwrap_or_default()
            };
            if entries
                .iter()
                .all(|e| label(&pane.drive_infos, &e.path) == label(&infos, &e.path))
            {
                self.panes[index].drive_infos = infos;
                return true;
            }
        }
        let plan = super::list_view::ViewPlan::capture(self, index);
        let tail = super::list_view::build_view(
            &plan,
            &entries,
            &HashMap::new(),
            &infos,
            None,
            None,
            true,
            true,
            PaneView::default(),
            None,
        )
        .expect("uncancellable drive view");
        let pane = &mut self.panes[index];
        let cursor_drive = pane
            .entries
            .get(pane.cursor)
            .filter(|e| e.drive)
            .map(|e| e.path.clone());
        if !pane.view.replace_drive_suffix(old, prefix, tail) {
            return false;
        }
        pane.entries.truncate(prefix);
        pane.entries.reserve_exact(entries.len());
        pane.entries.extend(entries);
        pane.drive_infos = infos;
        let last = pane.entries.len().saturating_sub(1);
        if let Some(path) = cursor_drive {
            let new = pane.entries[prefix..]
                .iter()
                .position(|e| e.path == path)
                .map(|i| i + prefix)
                .unwrap_or(pane.cursor.min(last));
            if new != pane.cursor {
                pane.cursor = new;
                pane.adjust = Some((new, true));
                pane.reveal = true;
            }
        } else {
            pane.cursor = pane.cursor.min(last);
        }
        pane.anchor = pane.anchor.min(last);
        if pane.shift_anchor.is_some_and(|i| i >= prefix) {
            pane.shift_anchor = None;
        }
        // Drive marks are never legal. Split only the small suffix.
        drop(pane.selected.split_off(&prefix));
        if let Some((row, keep)) = pane.adjust {
            pane.adjust = Some((row.min(last), keep));
        }
        let prior = pane.thumb_content_revision;
        pane.thumb_content_revision = prior.wrapping_add(1);
        if pane.entry_share_revision == Some(prior) {
            pane.entry_share_revision = Some(pane.thumb_content_revision);
        }
        // Field widths and summary explicitly exclude drive items.
        if let Some((revision, _, _)) = &mut pane.prepared_field_max {
            if *revision == prior {
                *revision = pane.thumb_content_revision;
            }
        }
        if let Some(snapshot) = &mut pane.local_snapshot {
            if snapshot.content_revision == prior {
                snapshot.content_revision = pane.thumb_content_revision;
            }
        }
        self.share_verified_local_entries(index);
        true
    }

    pub(super) fn refresh(&mut self, index: usize) {
        self.refresh_inner(index, true, false, false, None);
    }

    pub(super) fn refresh_after_startup(&mut self, index: usize) {
        self.refresh_inner(index, false, false, false, None);
    }

    pub(super) fn refresh_after_folder_change(&mut self, index: usize) {
        // Watch-triggered updates may reuse a validated snapshot. Explicit
        // same-folder refresh (F5, operations, option changes) always reads.
        self.refresh_inner(index, false, true, false, None);
    }

    /// Only an intentional move between remote folders may use a cached
    /// server listing; F5 and operation refreshes always hit the server.
    pub(super) fn refresh_remote_navigation(&mut self, index: usize) {
        self.refresh_inner(index, true, false, true, None);
    }

    fn refresh_inner(
        &mut self,
        index: usize,
        foreground: bool,
        from_watch: bool,
        remote_navigation: bool,
        navigation: Option<LocalNavigation>,
    ) {
        self.cancel_list_find_for(index);
        self.cancel_large_sort(index);
        if foreground || remote_navigation || self.panes[index].remote.is_some() {
            self.close_crumb_menu(index);
        }
        self.panes[index]
            .listing_cancel
            .store(true, Ordering::Relaxed);
        if let Some(remote) = &self.panes[index].remote {
            if let Ok(mut tree) = remote.tree.lock() {
                if remote_navigation {
                    tree.cancel_pending();
                } else {
                    tree.invalidate();
                }
            }
        }
        self.panes[index].pending_local_navigation = None;
        self.listing_lanes[index].cancel_pending();
        self.network_navigation_lanes[index].cancel_pending();
        // A superseded credential prompt must not cancel a later refresh.
        self.navigation_auth_pending
            .retain(|(pane, _, _)| *pane != index);
        let planned_path = navigation
            .as_ref()
            .map_or(self.panes[index].path.as_path(), |r| r.target.as_path());
        let presentation = (self.panes[index].vault.is_none()
            && self.panes[index].archive.is_none()
            && self.panes[index].remote.is_none()
            && !is_drives(planned_path))
        .then(|| LocalListingPlan::capture(self, index));
        // Stop recursive I/O as soon as navigation/refresh starts, not only
        // when the replacement listing has arrived.
        let same_folder = navigation.is_none()
            && self.panes[index].listed.as_deref()
                == Some(location_key(&self.panes[index]).as_str());
        // Explicit refresh and leaving the archive discard browsing-only
        // metadata. Folder-to-folder navigation may reuse a verified index.
        if navigation.is_none() && (same_folder || self.panes[index].archive.is_none()) {
            if let Ok(mut cache) = self.panes[index].archive_browse.lock() {
                *cache = None;
            }
        }
        #[cfg(feature = "winfsp-vault")]
        let allow_archive_cache = self.vault_mounts.is_empty() && self.vault_trees.is_empty();
        #[cfg(not(feature = "winfsp-vault"))]
        let allow_archive_cache = true;
        if navigation.is_none() {
            if !same_folder {
                self.panes[index].link_recheck = None;
            }
            if same_folder {
                // A normal parent relist does not invalidate a recursive
                // observation or require starting its scan again. Recursive
                // watches and operation scopes handle real changes. Keep
                // pending jobs, deadlines and the last completed presentation.
                // An explicit refresh checks cached identity on the worker.
                if foreground {
                    let parent = self.panes[index].path.clone();
                    for (path, observation) in &mut self.folder_size_cache {
                        if native::folder_paths_related(path, &parent) {
                            observation.invalidate_verification();
                        }
                    }
                    for pane in &mut self.panes {
                        pane.folder_auto_times
                            .retain(|path, _| !native::folder_paths_related(path, &parent));
                    }
                }
            } else {
                // The old rows can still be painted until the next listing
                // arrives. Cancel their jobs, but leave their last labels intact
                // until apply_listing replaces the rows atomically.
                self.panes[index].cancel_automatic_folder_jobs();
                self.panes[index].folder_auto_volume = None;
                self.panes[index].cancel_manual_folder_jobs();
            }
            if self.panes[index].vault.is_some() {
                return self.refresh_vault(index);
            }
            // C# RefreshPaneAsync: discard that pane's quick-find input.
            self.typed_search[index] = TypedSearch::default();
            // The original turns off TNXShellChangeNotify during its own operation (SetActive(0) = FreeThread), re-reads after the operation, then turns it back on (SetActive(1) =
            // ResetThread, new FindFirstChangeNotificationW). So changes caused by its own operation do not trigger another re-read 1.5 seconds later.
            // NDR re-opens the watch every time it re-reads: it discards the old watch's notifications (folder_changed) and discards pending changes too (original Clear).
            // Fix: previously, 1.5 seconds after a new folder or rename, the same folder was re-read once more.
            self.panes[index].change_due = None;
            if let Some(wanted) = self.watch_wanted(index) {
                // WSL's background signature watcher must keep its baseline
                // across a same-directory refresh. Restarting it would emit
                // another initial verification notification and loop forever.
                let preserve = self.panes[index]
                    .watch
                    .as_ref()
                    .is_some_and(|(p, _)| p == wanted)
                    && fsops::is_wsl_unc(wanted);
                if !preserve {
                    let ctx = self.egui_ctx.clone();
                    self.arm_folder_watch(index, Some(wanted.to_path_buf()), &ctx);
                }
            }
        }
        // Pane folder tree: also re-read that folder's subfolder list (so newly created or deleted folders appear in the tree).
        // Original TNXCustomShellTreeView.Refresh(node) (0x7ee25c) rebuilds the node from a fresh TNXShellFolder (PopulateNode), keeps the
        // expanded state of children that still exist (FolderExists) and restores the selected and top nodes. NDR drops the cached
        // child list only for closed branches. Keep visible rows until
        // the replacement arrives rather than temporarily collapsing them.
        let current = navigation.as_ref().map_or_else(
            || self.panes[index].path.clone(),
            |request| request.target.clone(),
        );
        let twin_eligible = self.panes[1 - index].path == current
            && self.panes[1 - index].vault.is_none()
            && self.panes[1 - index].archive.is_none()
            && self.panes[1 - index].remote.is_none();
        let twin = self.listing_twin.clone();
        if navigation.is_none() && self.panes[index].remote.is_none() {
            self.refresh_tree_children(&current);
        }
        // The original refresh resets the selection to the name (apply_listing), so keep the current selection until the new listing arrives.
        let pane = &mut self.panes[index];
        pane.generation += 1;
        pane.listing_cancel.store(true, Ordering::Relaxed);
        pane.listing_cancel = Arc::new(AtomicBool::new(false));
        let listing_cancel = pane.listing_cancel.clone();
        pane.loading = true;
        let provisional = navigation.is_some();
        pane.pending_local_navigation = navigation;
        let generation = pane.generation;
        let path = current;
        let foreground_wait = foreground.then(|| foreground_listing_wait(&path));
        let show_hidden = pane.show_hidden;
        let archive = pane.archive.clone();
        let archive_browse = pane.archive_browse.clone();
        let remote = pane.remote.clone();
        let tx = self.listing_tx.clone();
        let include_legacy = self.settings.flag("UseDescriptionFile", true);
        let local = archive.is_none() && remote.is_none();
        // C# ListLocal("::drives::"): a folder item (name = "C:\") for each ready drive. Empty if ShowDriveList is off.
        let show_drive_list = self.settings.flag("ShowDriveList", true);
        let drives_view = local && is_drives(&path);
        // Original FUN_00486474: if "show disk drive list in the list" (ini showdrivelist, initial value 1 = 0x46eed9) is on,
        // append an item for each TNXDriveList drive (attribute 0x40000 → kind 4) to the end of the normal folder listing. The read happens on the listing thread.
        let append_drives = local && !drives_view && show_drive_list;
        let partial_base =
            if from_watch && same_folder && !append_drives && self.pending_focus[index].is_none() {
                pane.local_snapshot
                    .as_ref()
                    .filter(|s| {
                        s.content_revision == pane.thumb_content_revision
                            && s.day == chrono::Local::now().date_naive()
                            && presentation.as_ref().is_some_and(|plan| plan == &s.plan)
                    })
                    .map(|s| s.revision)
            } else {
                None
            };
        let ready_drives = self.system.ready_drives;
        let drive_item = self.system.drive_item;
        let drive_list = self.drive_list.clone();
        let listing_cache = self.listing_cache.clone();
        let cache_enabled = !cfg!(test)
            && self.watch_folders
            && self.panes.iter().all(|p| p.vault.is_none())
            && !self.folder_auto_busy
            && self.job.as_ref().is_none_or(|job| job.finished);
        #[cfg(feature = "winfsp-vault")]
        let cache_enabled =
            cache_enabled && self.vault_mounts.is_empty() && self.vault_trees.is_empty();
        // The worker will verify actual filesystem/cache eligibility. Do
        // not call GetDriveTypeW on a redirected volume from the UI.
        let coalesce = !cfg!(test) && local && !drives_view && ndr::native::direct_disk_hint(&path);
        let reuse_listing = !same_folder || from_watch;
        // Tests keep fake drives per thread, so they bypass the cache (the cache itself is the cached_drive_items test).
        let drive_ctx = self.egui_ctx.clone();
        let drive_items = move |cache: &std::sync::Arc<std::sync::Mutex<DriveListCache>>| {
            if cfg!(test) {
                ready_drives()
                    .into_iter()
                    .map(|root| {
                        let info = drive_item(&root);
                        (root, info)
                    })
                    .collect()
            } else {
                cached_drive_items(
                    cache,
                    ndr::native::ready_drive_items,
                    Some(drive_ctx.clone()),
                )
            }
        };
        // Drive hooks are thread-local in tests; keep test reads on the
        // caller. Production enumerates drives on the listing worker too.
        let this_pc: Option<Vec<(PathBuf, Option<DriveInfo>)>> =
            (cfg!(test) && (drives_view || append_drives)).then(|| {
                if show_drive_list {
                    drive_items(&drive_list)
                } else {
                    Vec::new()
                }
            });
        // Original listing workers are TMJFThread (Nmjfthreads: constructor 0x462814, Execute 0x462abc = OnStart, then OnExecute while
        // looping and not terminated, then OnFinish; SyncFunction 0x462ed0 / SyncDataFunction 0x462f6c = Synchronize, Terminate 0x462d34,
        // SuspendIfNotTerminated 0x462e48, destructor 0x462a1c), and results reach the window through TMessageTrap (Nmjfcore: constructor
        // 0x45ff70, RegisterMessageEvent 0x4602b0 / UnregisterMessageEvent 0x460850 keep a message → handler std::map (0x460478 / 0x460a24),
        // Dispatch 0x46091c calls the handler, destructor 0x460204). Here a std::thread sends the listing over a channel and wakes egui.
        let repaint = self.egui_ctx.clone();
        let work = Box::new(move || {
            if listing_cancel.load(Ordering::Relaxed) {
                return;
            }
            // The original TNXDriveList is created once at startup and held (it does not re-query drives per listing). NDR changed the per-pane-listing
            // drive read into a cache (use as-is within 5 seconds, use as-is after and re-read in the background). So even if a drive's volume info arrives late,
            // like a disconnected network drive, you don't wait for it every time you change folders.
            let listed = match this_pc {
                Some(items) => items,
                None if show_drive_list && (drives_view || append_drives) => {
                    drive_items(&drive_list)
                }
                None => Vec::new(),
            };
            let roots: Vec<PathBuf> = listed.iter().map(|(root, _)| root.clone()).collect();
            let drives = drives_view.then(|| roots.clone());
            let appended: Vec<PathBuf> = if append_drives { roots } else { Vec::new() };
            // The original My PC drive item's TNXDriveInfo (name, kind, and size for fixed disks).
            let drive_infos = listed
                .into_iter()
                .filter_map(|(root, info)| info.map(|info| (root, info)))
                .collect();
            if listing_cancel.load(Ordering::Relaxed) {
                return;
            }
            let mut skipped_device_names = 0usize;
            let mut cache_revision = None;
            let mut partial_read = false;
            let mut hardlinks = false;
            let mut removed = Vec::new();
            let mut structural = false;
            let reading = Instant::now();
            let mut result = if let Some(remote) = remote {
                super::ftp_pane::list_remote(
                    &remote,
                    show_hidden,
                    remote_navigation && !same_folder,
                    &listing_cancel,
                )
            } else if let Some(drives) = drives {
                Ok(drives
                    .into_iter()
                    .map(|root| Entry {
                        name: root.to_string_lossy().into_owned(),
                        path: root,
                        is_dir: true,
                        size: 0,
                        modified: None,
                        hidden: false,
                        attributes: 0x10,
                        drive: true,
                    })
                    .collect())
            } else if let Some(location) = archive {
                super::archive_browse::read(
                    &location,
                    &archive_browse,
                    allow_archive_cache,
                    !same_folder,
                    &listing_cancel,
                )
                .map(|(entries, skipped)| {
                    skipped_device_names = skipped;
                    entries
                })
            } else {
                listing_cache
                    .read_revision(
                        &path,
                        show_hidden,
                        reuse_listing,
                        cache_enabled,
                        &listing_cancel,
                        partial_base,
                    )
                    .map(|read| {
                        cache_revision = read.revision;
                        partial_read = read.partial;
                        hardlinks = read.hardlinks;
                        removed = read.removed;
                        structural = read.structural;
                        let mut entries = read.entries;
                        entries.reserve_exact(appended.len().saturating_add(1));
                        // The drive item name is "%s:" (letter + ':'), like the original DrawListItem.
                        entries.extend(appended.iter().map(|root| Entry {
                            name: root.to_string_lossy().trim_end_matches('\\').to_owned(),
                            path: root.clone(),
                            is_dir: true,
                            size: 0,
                            modified: None,
                            hidden: false,
                            attributes: 0x10,
                            drive: true,
                        }));
                        entries
                    })
            };
            if listing_cancel.load(Ordering::Relaxed) {
                return;
            }
            let read_us = reading.elapsed().as_micros() as u64;
            let describing = Instant::now();
            // C# ListLocal: descriptions are read together with the listing (descript.dat always, descript.ion when UseDescriptionFile).
            let descriptions = if local && result.is_ok() && !is_drives(&path) {
                compat::read_descriptions(&path, include_legacy)
                    .map(|map| {
                        map.into_iter()
                            .map(|(k, v)| (k.to_lowercase(), v))
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                HashMap::new()
            };
            let descriptions_us = describing.elapsed().as_micros() as u64;
            let preparing = Instant::now();
            let mut partial = None;
            let prepared = match (presentation, result.as_mut()) {
                (Some(plan), Ok(entries)) if partial_read => {
                    partial = plan.prepare_partial(
                        &path,
                        entries,
                        &descriptions,
                        &drive_infos,
                        &listing_cancel,
                        partial_base.unwrap(),
                    );
                    let Some(p) = partial.as_mut() else { return };
                    p.removed = removed;
                    p.structural = structural;
                    None
                }
                (Some(plan), Ok(entries)) if entries.len() >= 4096 => plan.prepare(
                    &path,
                    entries,
                    &descriptions,
                    &drive_infos,
                    &listing_cancel,
                    cache_revision
                        .filter(|_| twin_eligible)
                        .map(|r| (&*twin, r)),
                ),
                _ => None,
            };
            if listing_cancel.load(Ordering::Relaxed) {
                return;
            }
            let [sort_us, view_us, field_us, summary_us] = prepared
                .as_ref()
                .map(|p| p.stage_us)
                .unwrap_or([0, preparing.elapsed().as_micros() as u64, 0, 0]);
            if let Ok(entries) = result.as_mut() {
                ndr::fsops::compact_listing_storage(entries);
            }
            // Volume classification belongs to the provider worker,
            // never to a visible-row paint on a disconnected drive.
            let folder_auto_volume = (local && !drives_view && result.is_ok())
                .then(|| native::folder_size_local_volume(&path));
            if listing_cancel.load(Ordering::Relaxed) {
                return;
            }
            let _ = tx.send(Listing {
                pane: index,
                generation,
                result,
                folder_auto_volume,
                prepared,
                cache_revision,
                hardlinks,
                partial,
                timing_us: [
                    read_us,
                    descriptions_us,
                    sort_us,
                    view_us,
                    field_us,
                    summary_us,
                ],
                skipped_device_names,
                descriptions,
                drive_infos,
            });
            // The worker must wake the UI after the bounded foreground wait;
            // otherwise a slow folder could remain visually stuck until the
            // user next clicks or moves the mouse.
            repaint.request_repaint();
        });
        if coalesce {
            self.listing_lanes[index].submit(work);
        } else if provisional && !cfg!(test) {
            self.network_navigation_lanes[index].submit(work);
        } else {
            thread::spawn(work);
        }
        // Do not block the UI for up to 3 seconds on slow directory/archive
        // scans. Fast listings still swap in place; slower scans finish on the
        // worker thread while the pane remains responsive (the result is
        // applied via listing_rx in App::poll).
        if let Some(foreground_wait) = foreground_wait
            && self.panes[index].remote.is_none()
        {
            let deadline = Instant::now() + foreground_wait;
            let mut auth = Vec::new();
            while self.panes[index].loading && self.panes[index].generation == generation {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                match self.listing_rx.recv_timeout(left) {
                    Ok(listing) => self.apply_listing(listing, &mut auth),
                    Err(_) => break,
                }
            }
            self.auth_pending.extend(auth);
        }
    }
    pub(super) fn navigate(&mut self, index: usize, path: PathBuf, remember: bool) {
        self.navigate_local_history(
            index,
            path,
            if remember {
                LocalHistory::Remember
            } else {
                LocalHistory::Keep
            },
        );
    }

    pub(super) fn navigate_history_step(&mut self, index: usize, back: bool) {
        let pane = &self.panes[index];
        let target = if back {
            pane.back.last()
        } else {
            pane.forward.last()
        }
        .cloned();
        if let Some(path) = target {
            self.navigate_local_history(
                index,
                path,
                if back {
                    LocalHistory::Back
                } else {
                    LocalHistory::Forward
                },
            );
        }
    }

    fn record_local_history(&mut self, index: usize, path: &Path, history: LocalHistory) {
        if matches!(history, LocalHistory::CloseOthers(_)) {
            self.discard_inactive_network_tabs(index);
        }
        let pane = &mut self.panes[index];
        match history {
            LocalHistory::Remember => {
                pane.back.push(pane.path.clone());
                pane.forward.clear();
                if pane.back.len() > 19 {
                    let extra = pane.back.len() - 19;
                    pane.back.drain(..extra);
                }
            }
            LocalHistory::Back if pane.back.last().is_some_and(|p| p == path) => {
                pane.back.pop();
                pane.forward.push(pane.path.clone());
            }
            LocalHistory::Forward if pane.forward.last().is_some_and(|p| p == path) => {
                pane.forward.pop();
                pane.back.push(pane.path.clone());
            }
            LocalHistory::SelectTab(tab) => {
                pane.tab_history.resize(pane.tabs.len(), Default::default());
                pane.tab_history[pane.tab] = (
                    std::mem::take(&mut pane.back),
                    std::mem::take(&mut pane.forward),
                );
                let (back, forward) = std::mem::take(&mut pane.tab_history[tab]);
                pane.back = back;
                pane.forward = forward;
                pane.tab = tab;
            }
            LocalHistory::NewTab => {
                pane.tab_history.resize(pane.tabs.len(), Default::default());
                pane.tab_history[pane.tab] = (
                    std::mem::take(&mut pane.back),
                    std::mem::take(&mut pane.forward),
                );
                pane.tabs.push(path.to_path_buf());
                pane.tab_history.push(Default::default());
                pane.tab = pane.tabs.len() - 1;
            }
            LocalHistory::CloseTab(next) => {
                pane.tab_history.resize(pane.tabs.len(), Default::default());
                let (back, forward) = std::mem::take(&mut pane.tab_history[next]);
                let old = pane.tab;
                pane.tabs.remove(old);
                pane.tab_history.remove(old);
                pane.tab = if next > old { next - 1 } else { next };
                pane.back = back;
                pane.forward = forward;
            }
            LocalHistory::CloseOthers(keep) => {
                pane.tab_history.resize(pane.tabs.len(), Default::default());
                pane.tab_history[pane.tab] = (
                    std::mem::take(&mut pane.back),
                    std::mem::take(&mut pane.forward),
                );
                let (back, forward) = std::mem::take(&mut pane.tab_history[keep]);
                pane.tabs = vec![path.to_path_buf()];
                pane.tab_history = vec![Default::default()];
                pane.tab = 0;
                pane.back = back;
                pane.forward = forward;
            }
            _ => {}
        }
    }

    pub(super) fn committed_local_pane(&self, index: usize) -> bool {
        let pane = &self.panes[index];
        pane.archive.is_none()
            && pane.remote.is_none()
            && pane.vault.is_none()
            && pane.listed.as_deref() == Some(location_key(pane).as_str())
    }

    pub(super) fn start_local_navigation(&mut self, index: usize, request: LocalNavigation) {
        self.refresh_inner(index, true, false, false, Some(request));
    }
    pub(super) fn retry_local_navigation(&mut self, index: usize, request: LocalNavigation) {
        // Do not recursively perform foreground waits from apply_listing.
        self.refresh_inner(index, false, false, false, Some(request));
    }

    pub(super) fn local_navigation_failed(&mut self, path: &Path, error: &str) {
        let title = if matches!(listing_os_error(error), Some(5)) {
            native::win32_message(5)
        } else {
            self.language_pack
                .text("NDR.UI_PANE_GO_TO_FOLDER", "Go to folder")
        };
        let detail = if matches!(listing_os_error(error), Some(5)) {
            path.display().to_string()
        } else if matches!(listing_os_error(error), Some(2 | 3 | 267)) {
            super::file_commands::operation_format(
                &self.language_pack,
                "NDR.UI_PANE_FOLDER_NOT_FOUND",
                "The folder was not found: {0}",
                &[&path.display()],
            )
        } else {
            format!("{error} - {}", path.display())
        };
        if self.settings.flag("ShowCompletionToast", true) {
            // Repeated clicks on the same forbidden path refresh its one
            // notice rather than obscuring the file pane with duplicates.
            if let Some(notice) = self.completion_toasts.entries.last_mut().filter(|n| {
                n.kind == super::completion_toast::NoticeKind::Error
                    && n.title == title
                    && n.detail == detail
            }) {
                notice.since = Instant::now();
                self.egui_ctx.request_repaint();
            } else {
                self.error_notice_operation(title, detail);
            }
        } else {
            self.status = format!("{title}: {detail}");
        }
    }

    pub(super) fn commit_local_navigation(&mut self, index: usize, request: LocalNavigation) {
        let path = request.target;
        self.record_local_history(index, &path, request.history);
        if self
            .pane_message
            .as_ref()
            .is_some_and(|(_, pane, _)| *pane == index)
        {
            self.pane_message = None;
        }
        let pane = &mut self.panes[index];
        pane.cancel_automatic_folder_jobs();
        pane.cancel_manual_folder_jobs();
        pane.folder_auto_volume = None;
        pane.link_recheck = None;
        pane.path = path.clone();
        pane.address = path.to_string_lossy().into_owned();
        pane.tabs[pane.tab] = path.clone();
        pane.change_due = None;
        self.pending_focus[index] = request.focus;
        self.typed_search[index] = TypedSearch::default();
        self.remember_drive_folder(&path);
        self.refresh_tree_children(&path);
        let ctx = self.egui_ctx.clone();
        let wanted = self.watch_wanted(index).map(Path::to_path_buf);
        self.arm_folder_watch(index, wanted, &ctx);
    }

    pub(super) fn cancel_local_navigation(&mut self, index: usize) {
        if self.panes[index].pending_local_navigation.is_some()
            || self
                .navigation_auth_pending
                .iter()
                .any(|(i, g, _)| *i == index && *g == self.panes[index].generation)
        {
            let pane = &mut self.panes[index];
            pane.listing_cancel.store(true, Ordering::Relaxed);
            pane.generation = pane.generation.wrapping_add(1);
            pane.pending_local_navigation = None;
            pane.loading = false;
            pane.address = pane.path.to_string_lossy().into_owned();
            self.listing_lanes[index].cancel_pending();
            self.network_navigation_lanes[index].cancel_pending();
            self.navigation_auth_pending.retain(|(i, _, _)| *i != index);
        }
    }

    #[cfg(test)]
    pub(super) fn defer_test_new_tab(&mut self, index: usize, target: PathBuf) {
        let pane = &self.panes[index];
        let request = LocalNavigation {
            target,
            source: pane.path.clone(),
            tab: pane.tab,
            history: LocalHistory::NewTab,
            focus: None,
            tab_origin: None,
            fallback_parent: false,
            allow_auth: false,
        };
        self.retry_local_navigation(index, request);
    }

    pub(super) fn request_tab_navigation(
        &mut self,
        index: usize,
        path: PathBuf,
        history: LocalHistory,
        tab_origin: Option<(usize, PathBuf)>,
        focus: Option<String>,
        fallback_parent: bool,
    ) -> bool {
        // The old FTP/archive/vault tab machinery is intentionally preserved.
        let shown = path.to_string_lossy();
        if !self.committed_local_pane(index)
            || self.panes[index].remote_tabs.contains_key(&path)
            || shown.starts_with("ftp://")
            || shown.starts_with("ftps://")
            || shown.starts_with("sftp://")
        {
            return false;
        }
        self.defer_network_tab_activation(index);
        self.active = index;
        let pane = &self.panes[index];
        let request = LocalNavigation {
            target: path,
            source: pane.path.clone(),
            tab: pane.tab,
            history,
            focus,
            tab_origin,
            fallback_parent,
            allow_auth: true,
        };
        self.start_local_navigation(index, request);
        true
    }

    fn navigate_local_history(&mut self, index: usize, path: PathBuf, history: LocalHistory) {
        if self.panes[index].active_network_tab() {
            return self.open_local_tab(index, path);
        }
        if self.committed_local_pane(index) {
            if self.panes[index].path == path && !history.tab_change() {
                let was_provisional = self.panes[index].pending_local_navigation.is_some()
                    || self
                        .navigation_auth_pending
                        .iter()
                        .any(|(i, _, _)| *i == index);
                self.cancel_local_navigation(index);
                // Archive-open recovery can restore a local mode while its
                // failed listing is still marked loading. It needs a fresh
                // local listing and pending focus, not an early return.
                if !was_provisional && self.panes[index].loading {
                    self.refresh(index);
                }
                return;
            }
            self.defer_network_tab_activation(index);
            let pane = &self.panes[index];
            let focus = self.pending_focus[index].take().or_else(|| {
                pane.path
                    .strip_prefix(&path)
                    .ok()
                    .and_then(|rest| rest.components().next())
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
            });
            let request = LocalNavigation {
                target: path,
                source: pane.path.clone(),
                tab: pane.tab,
                history,
                focus,
                tab_origin: None,
                fallback_parent: false,
                allow_auth: true,
            };
            self.start_local_navigation(index, request);
            return;
        }
        self.defer_network_tab_activation(index);
        // Any real filesystem navigation leaves the encrypted virtual folder.
        self.discard_vault(index);
        // If an editor still owns a virtual-file handle, discard_vault
        // deliberately refused to unmount. Do not then replace the pane
        // underneath that live encrypted session.
        if self.panes[index].vault.is_some() {
            return;
        }
        // Going to a local folder ends the pane's FTP mode (original FUN_0048d6e4: disconnect, then to a local folder).
        if let Some(remote) = self.panes[index].remote.as_ref() {
            if remote.busy.load(Ordering::Relaxed) {
                self.status = self.language_pack.text(
                    "RES.FTP_CANNOTDISCONNECT",
                    "Cannot be disconnected while any operation is working.",
                );
                return;
            }
            let active = self.active;
            self.active = index;
            self.ftp_disconnect();
            self.active = active;
        }
        let pane = &mut self.panes[index];
        // Skip if the same location. Fix: previously only the path was compared, so leaving an archive top with ".." (the archive was dropped but the pane path
        // stayed the folder that holds that archive file) did not re-read, so the archive listing remained and those items were treated as local files and couldn't even be copied.
        // Skip only when the currently shown listing (listed) is exactly that local folder.
        let same_listing = pane.archive.is_none()
            && pane.remote.is_none()
            && pane.listed.as_deref()
                == Some(format!("dir|{}", path.display()).to_lowercase().as_str());
        if pane.path == path && !pane.loading && same_listing {
            return;
        }
        // Original pre-location-change event (location +0x38 = FUN_0048631c): if that pane's notification window (TfMessage, +0x30c) is open, close it and clear the selection
        // (the selection is cleared by the new listing).
        if self
            .pane_message
            .as_ref()
            .is_some_and(|(_, pane, _)| *pane == index)
        {
            self.pane_message = None;
        }
        self.record_local_history(index, &path, history);
        let pane = &mut self.panes[index];
        // Fix (user request): when going to the current folder's parent via Back, the address bar, etc., place the cursor on the subfolder you came from (so it's visible).
        // The original FUN_00486694 does this only when going with ".." (1) or "\" (2), and Back (FUN_0048d58c) returned to the first item.
        if pane.archive.is_none() && self.pending_focus[index].is_none() {
            if let Ok(rest) = pane.path.strip_prefix(&path) {
                self.pending_focus[index] = rest
                    .components()
                    .next()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned());
            }
        }
        let pane = &mut self.panes[index];
        pane.path = path.clone();
        pane.address = path.to_string_lossy().into_owned();
        let local = pane.archive.is_none();
        if local {
            pane.tabs[pane.tab] = path.clone();
            // C# NavigateLocalAsync: RememberDriveFolder.
            self.remember_drive_folder(&path);
        }
        self.refresh(index);
    }
    pub(super) fn parent(&mut self) {
        let i = self.active;
        if self.panes[i].vault.is_some() {
            let parent = Entry::parent_item(PathBuf::from(".."), None);
            return self.enter_vault_item(i, &parent);
        }
        if self.panes[i].remote.is_some() {
            return self.ftp_parent(i);
        }
        // Original FUN_00443f14 0x32 · FUN_00486694 (go up = 1): going up places the cursor on the folder you came from (or the archive file when leaving an archive).
        if let Some(location) = self.panes[i].archive.as_mut() {
            if location.prefix.is_empty() {
                let file = location.file.clone();
                self.panes[i].archive = None;
                self.pending_focus[i] = file.file_name().map(|n| n.to_string_lossy().into_owned());
                if let Some(parent) = file.parent() {
                    self.navigate(i, parent.to_path_buf(), false);
                } else {
                    self.refresh(i);
                }
            } else {
                let trimmed = location.prefix.trim_end_matches('/').to_owned();
                let (up, child) = trimmed
                    .rsplit_once('/')
                    .map_or((String::new(), trimmed.clone()), |(p, c)| {
                        (format!("{p}/"), c.to_owned())
                    });
                location.prefix = up;
                self.pending_focus[i] = Some(child);
                self.refresh(i);
            }
            return;
        }
        let current = self.panes[i].path.clone();
        if current.parent().is_some() && !is_drives(&current) {
            self.pending_focus[i] = current
                .file_name()
                .map(|n| n.to_string_lossy().into_owned());
        }
        // Original FUN_00459ba8: if at the root (IsRoot), do nothing.
        if current.parent().is_none() || is_drives(&current) {
            return;
        }
        let Some(parent) = current.parent().map(Path::to_path_buf) else {
            return;
        };
        {
            self.navigate(
                i,
                if parent.as_os_str().is_empty() {
                    PathBuf::from("/")
                } else {
                    parent
                },
                true,
            );
        }
    }
    pub(super) fn open_current(&mut self) {
        let i = self.active;
        let Some(entry) = self.panes[i].entries.get(self.panes[i].cursor).cloned() else {
            return;
        };
        if self.panes[i].vault.is_some() {
            return self.enter_vault_item(i, &entry);
        }
        if entry
            .path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ndr"))
            && entry.path.is_file()
        {
            self.open_vault(entry.path, false);
            return;
        }
        // Original ".." item: go to the parent location (local/archive/FTP).
        if entry.is_parent() {
            return self.parent();
        }
        if self.panes[i].remote.is_some() {
            // Pane FTP mode: if a folder, go into it. Files are handled only via download (F5/miFTPGet).
            if entry.is_dir {
                self.ftp_open_dir(i, &entry.name);
            }
            return;
        }
        if entry.is_dir {
            if let Some(location) = self.panes[i].archive.as_mut() {
                location.prefix = format!("{}/", entry.path.to_string_lossy().replace('\\', "/"));
                self.refresh(i);
            } else {
                self.navigate(i, entry.path, true);
            }
            return;
        }
        if self.panes[i].archive.is_some() {
            // C# OpenItemAsync: an archive item is extracted to a temp folder and opened, and if the extracted item is an archive, go into it.
            self.open_archive_entry(i, &entry);
            return;
        }
        if entry
            .path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ndr"))
        {
            self.open_vault(entry.path, false);
            return;
        }
        // C# OpenItemAsync: IsArchive (format table) → open the first volume with GetArchiveFirstVolumePath.
        // Unsupported formats are reported without launching another app.
        if ndr::archive::archive_format(&entry.path).is_some()
            && !ndr::archive::bundled_can_browse(&entry.path)
        {
            self.warn_unsupported_archive(ndr::archive::first_volume_path(&entry.path));
        } else if ndr::archive::archive_format(&entry.path).is_some() {
            self.panes[i].archive = Some(ArchiveLocation {
                file: ndr::archive::first_volume_path(&entry.path),
                prefix: String::new(),
                password: String::new(),
            });
            self.refresh(i);
        } else if self.settings.flag("PlayWaveInProgram", true)
            && ndr::audio_preview::supports(&entry.path)
        {
            // Preserve the existing user's playback preference for all
            // supported audio extensions; the preview owns its device.
            self.start_audio_preview(entry.path);
        } else if let Some(folder) = entry
            .path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
            .then(|| (self.system.shortcut_target)(&entry.path))
            .flatten()
            .filter(|(_, folder)| *folder)
            .map(|(target, _)| target)
        {
            // Original FUN_00483640 (open file): if a shortcut's (.lnk) target (GetShortcutTarget) is a folder, after GetLongPathNameW point that pane to that folder.
            // Fix: previously it was opened via the shell and a new Explorer window popped up.
            let folder = std::path::absolute(&folder).unwrap_or(folder);
            self.navigate(i, native::long_path(&folder).unwrap_or(folder), true);
        } else {
            // C# OpenItemAsync: RememberOpenedExecutable(.exe/.lnk), then run.
            let mut rows = self.settings.strings("ExecutableHistory");
            ndr::command_line::remember_opened_executable(&mut rows, &entry.path.to_string_lossy());
            self.settings.set_strings("ExecutableHistory", rows);
            if let Err(e) = native::open_default_file(&entry.path) {
                self.status = e;
            }
        }
    }
    /// Read-only pane settings commonly fit into this stack buffer. Writes
    /// still use the original owned key and long/custom names fall back.
    fn with_side_key<T>(index: usize, name: &str, read: impl FnOnce(&str) -> T) -> T {
        let prefix = if index == 0 { "Left" } else { "Right" };
        let mut buf = [0u8; 96];
        if name.len() <= buf.len() - prefix.len() {
            let end = prefix.len() + name.len();
            buf[..prefix.len()].copy_from_slice(prefix.as_bytes());
            buf[prefix.len()..end].copy_from_slice(name.as_bytes());
            read(std::str::from_utf8(&buf[..end]).expect("UTF-8 prefix and name"))
        } else {
            read(&Self::side_key(index, name))
        }
    }
    /// Pane setting name ("Left…"/"Right…").
    pub(super) fn side_key(index: usize, name: &str) -> String {
        format!("{}{name}", if index == 0 { "Left" } else { "Right" })
    }
    /// Original TNXScrollStep (scrollstep1/2, initial value 2 = 0x46f20f): 1 = line step, 2 = page step ("page-wise scroll").
    pub(super) fn scroll_by_page(&self, index: usize) -> bool {
        Self::with_side_key(index, "ScrollStep", |key| {
            self.settings
                .values
                .get(key)
                .and_then(|v| v.as_i64())
                .unwrap_or(2)
                != 1
        })
    }
    /// Original WMMouseWheel(0x7d5ba0)/UpdateScrollBar(0x7db270): page step scrolls by the number of rows visible in one page, line step by Mouse.WheelScrollLines rows.
    pub(super) fn wheel_step(
        by_page: bool,
        view_height: f32,
        row_height: f32,
        wheel_lines: u32,
    ) -> f32 {
        let rows = if by_page {
            (view_height / row_height).floor().max(1.0)
        } else {
            wheel_lines.max(1) as f32
        };
        rows * row_height
    }
    /// The original WMMouseWheel(0x7d5ba0) looks only at WM_MOUSEWHEEL and does not mask Shift (Shift + wheel scrolls the same direction). The tilt wheel (WM_MOUSEHWHEEL,
    /// WMMouseHWheel 0x7d5c94) is only received and moves nothing. egui converts Shift + wheel to horizontal (x), so with Shift the wheel is x.
    pub(super) fn vertical_wheel(input: &egui::InputState) -> f32 {
        if input.modifiers.shift {
            input.raw_scroll_delta.x
        } else {
            input.raw_scroll_delta.y
        }
    }
    /// The new vertical offset after converting this frame's wheel over the list (height `height`, current cursor position) by the original rule. None if not scrolled.
    /// The list ScrollArea turns off the egui wheel (WHEEL_OFF) and feeds this value as vertical_scroll_offset.
    pub(super) fn wheel_scroll(
        ui: &egui::Ui,
        salt: egui::Id,
        height: f32,
        row_height: f32,
        by_page: bool,
        wheel_lines: u32,
    ) -> Option<f32> {
        let area =
            egui::Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), height));
        let (raw, zoom) = ui.input(|i| {
            (
                Self::vertical_wheel(i),
                i.modifiers.ctrl || i.modifiers.command,
            )
        });
        if raw == 0.0 || zoom || !ui.rect_contains_pointer(area) {
            return None;
        }
        let notches = raw
            / ui.ctx()
                .options(|o| o.input_options.line_scroll_speed)
                .max(1.0);
        let current = egui::scroll_area::State::load(ui.ctx(), ui.make_persistent_id(salt))
            .map_or(0.0, |s| s.offset.y);
        Some(
            (current - notches * Self::wheel_step(by_page, height, row_height, wheel_lines))
                .max(0.0),
        )
    }
    /// Original SetScrollTop (format 2, page step 0xc5 == 2): vertical position = page number × rows per page × row height (0..page count − 1).
    /// SetScrollTop 0x7e1ee4: otherwise the top is clamped to content − client height (Details add the header), never below 0, then the
    /// scroll bar position follows (in pages when paging) and the list repaints.
    /// Snap the wheel-moved position to the nearest page boundary. The last page also starts at a page boundary (the bottom may look empty).
    pub(super) fn page_snap(offset: f32, page_px: f32, pages: usize) -> f32 {
        if page_px <= 0.0 {
            return offset.max(0.0);
        }
        let page = (offset / page_px).round().max(0.0) as usize;
        page.min(pages.saturating_sub(1)) as f32 * page_px
    }
    pub(super) fn side_text(&self, index: usize, name: &str, default: &str) -> String {
        Self::with_side_key(index, name, |key| self.settings.text(key, default))
    }
    pub(super) fn side_flag(&self, index: usize, name: &str, default: bool) -> bool {
        Self::with_side_key(index, name, |key| self.settings.flag(key, default))
    }
    /// Extension colors (ExtensionColors) and, when using a color map, the NexusFile element colors (NexusFileColorMapValues).
    pub(super) fn color_maps(
        &self,
    ) -> (
        Option<&serde_json::Map<String, serde_json::Value>>,
        Option<&serde_json::Map<String, serde_json::Value>>,
    ) {
        let extension = self
            .settings
            .values
            .get("ExtensionColors")
            .and_then(|v| v.as_object());
        let nexus = self
            .settings
            .flag("UseNexusFileColorMap", false)
            .then(|| {
                self.settings
                    .values
                    .get("NexusFileColorMapValues")
                    .and_then(|v| v.as_object())
            })
            .flatten();
        (extension, nexus)
    }
    /// Original SetLineSpace (+0x364, ini linespace 0~32): the pixels added between rows.
    pub(super) fn list_line_space(&self) -> f32 {
        self.settings
            .values
            .get("ListLineSpace")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            .clamp(0, 32) as f32
    }
    /// Original UpdateDisplayDetails/UpdateDisplayNames (+0x340): item height = the list font's text height + 2, and at least 16 when icons are shown (+0x385).
    /// The text height is VCL Canvas.TextHeight, i.e. the GDI tmHeight of the list font (Tahoma 16 px: 19, rows 21 px apart on the captured original);
    /// egui's own line height (19.3) is only the fallback. Previously the rounded-up egui height made every row 1 px taller (22 px).
    pub(super) fn list_item_height(&self, ui: &egui::Ui) -> f32 {
        let text = self
            .list_text_height()
            .unwrap_or_else(|| ui.text_style_height(&egui::TextStyle::Body).ceil())
            + 2.0;
        if self.settings.flag("ShowIcons", true) {
            text.max(16.0)
        } else {
            text
        }
    }
    /// VCL Canvas.TextHeight of the list font (GDI tmHeight), the unit of the original list, header and thumbnail text layouts. None without GDI.
    pub(super) fn list_text_height(&self) -> Option<f32> {
        let face = self.settings.text_ref("ListFont", "Segoe UI");
        ndr::native::gdi_text_height(
            face,
            self.list_font_size.round() as i32,
            self.list_font_style,
        )
        .map(|h| h as f32)
    }
    /// Original DrawListItem (+0x387): an NXLINE horizontal line (integer division, thickness 1) on the pixel row below the item (bottom + LineSpace / 2 − 1).
    /// Here the center of that pixel row (bottom + floor(LineSpace / 2) − 0.5) is aligned to a screen pixel center.
    /// Fix: when the line position fell between pixels (non-integer list position/screen scale), the 1-pixel line blurred across two rows.
    pub(super) fn row_line_y(painter: &egui::Painter, item_bottom: f32, line_space: f32) -> f32 {
        let y = item_bottom + (line_space / 2.0).floor() - 0.5;
        painter.round_to_pixel_center(y)
    }
    /// The grid and color settings use the same active NXLINE role.
    pub(super) fn grid_line_color(&self, _ui: &egui::Ui) -> Color32 {
        self.basic_list_color("NXLINE")
    }
    /// C# SortPaneItems + ReorderPane: reorder by the pane settings (sort mode, descending, folder sort, logical sort, grouping),
    /// keeping the selection and cursor on the same items.
    pub(super) fn sort_pane(&mut self, index: usize) {
        self.cancel_list_find_for(index);
        self.cancel_large_sort(index);
        let options = ndr::listing::SortOptions {
            folder_mode: self.side_text(index, "FolderSortMode", "Auto"),
            folder_descending: self.side_flag(index, "FolderSortDescending", false),
            file_mode: self.side_text(index, "SortMode", "Name"),
            file_descending: self.side_flag(index, "SortDescending", false),
            logical: self.settings.flag("UseLogicalSort", true),
        };
        let group_mode = self.side_text(index, "GroupMode", "None");
        let category_mode = self.side_text(index, "FolderCategoryMode", "Auto");
        let group_descending = self.side_flag(index, "GroupDescending", false);
        // Borrow the two color maps from settings while sorting the disjoint
        // pane field. Previously they were deep-cloned on *every* folder
        // refresh/re-sort, even when sorting by name or modification time.
        let extension_colors = self
            .settings
            .values
            .get("ExtensionColors")
            .and_then(|value| value.as_object());
        let nexus_colors = self
            .settings
            .flag("UseNexusFileColorMap", false)
            .then(|| {
                self.settings
                    .values
                    .get("NexusFileColorMapValues")
                    .and_then(|value| value.as_object())
            })
            .flatten();
        let theme = self.settings.text("Theme", ndr::styles::DEFAULT_THEME);
        let palette = (options.file_mode == "Color" || options.folder_mode == "Color")
            .then(|| ndr::listing::ColorSortPlan::new(extension_colors, nexus_colors, &theme));
        let color = |entry: &Entry| palette.as_ref().map_or(u32::MAX, |p| p.key(entry));
        let pane = &mut self.panes[index];
        // At a drive's top-level folder, the appended drive and '..' both
        // target the drive root. Preserve the row's role as well as its path.
        let role = |e: &Entry| {
            if e.drive {
                4u8
            } else if e.is_parent() {
                2
            } else {
                1
            }
        };
        let identity = |row: usize| pane.entries.get(row).map(|e| (e.path.clone(), role(e)));
        let cursor = identity(pane.cursor);
        let anchor = identity(pane.anchor);
        let shift_anchor = pane.shift_anchor.and_then(identity);
        // Ctrl+A is common in large directories. These two exact selection
        // patterns can be recreated after sorting without cloning N paths.
        let all_items = !pane.selected.is_empty()
            && pane.selected.iter().copied().eq(pane
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| !e.drive && !e.is_parent())
                .map(|(i, _)| i));
        let all_files = !all_items
            && !pane.selected.is_empty()
            && pane.selected.iter().copied().eq(pane
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| !e.drive && !e.is_parent() && !e.is_dir)
                .map(|(i, _)| i));
        let mut marked = HashMap::<PathBuf, u8>::new();
        if !all_items && !all_files {
            marked.reserve(pane.selected.len());
            for entry in pane.selected.iter().filter_map(|&i| pane.entries.get(i)) {
                *marked.entry(entry.path.clone()).or_default() |= role(entry);
            }
        }
        // Keep the Entry allocation and preserve parent/drive ordering,
        // including grouping and stable ties.
        ndr::listing::sort_pane_entries(
            &mut pane.entries,
            &options,
            &color,
            &group_mode,
            &category_mode,
            group_descending,
        );
        if all_items || all_files {
            pane.selected = pane
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| !e.drive && !e.is_parent() && (all_items || !e.is_dir))
                .map(|(i, _)| i)
                .collect();
        } else if marked.is_empty() {
            pane.selected.clear();
        } else {
            pane.selected = pane
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| {
                    marked
                        .get(&e.path)
                        .is_some_and(|roles| roles & role(e) != 0)
                })
                .map(|(i, _)| i)
                .collect();
        }
        let position = |identity: Option<(PathBuf, u8)>| {
            identity.and_then(|(path, kind)| {
                pane.entries
                    .iter()
                    .position(|e| e.path == path && role(e) == kind)
            })
        };
        let cursor = position(cursor).unwrap_or(0);
        let anchor = position(anchor).unwrap_or(cursor);
        let shift_anchor = position(shift_anchor);
        pane.cursor = cursor;
        pane.anchor = anchor;
        pane.shift_anchor = shift_anchor;
        // Pointer drag coordinates refer to the previous row order.
        pane.range_drag = None;
        self.compute_view(index);
    }
    /// Original SetSortType/SetSortDescend (0x7dbb28/0x7dba3c): changing the sort runs the list's FileListChanged → AdjustPage(old cursor index),
    /// then SetItemIndex (make visible) to the cursor name's new position. SetFolderSortType 0x7dbc14 does the same for the folder sort
    /// (remembers the focused name, re-sorts, SetItemIndex to that name).
    /// Fix: previously, if the cursor item moved due to sorting, the view stayed put and it could be off-screen.
    pub(super) fn resort_pane(&mut self, index: usize) {
        if self.start_large_sort(index) {
            return;
        }
        self.resort_pane_sync(index);
    }
    fn resort_pane_sync(&mut self, index: usize) {
        let old = self.panes[index].cursor;
        self.sort_pane(index);
        let pane = &mut self.panes[index];
        if !pane.entries.is_empty() {
            pane.adjust = Some((old.min(pane.entries.len() - 1), false));
            pane.reveal = true;
        }
    }
    pub(super) fn cancel_large_sort(&mut self, index: usize) {
        self.pending_sorts[index] = None;
        self.sort_lanes[index].cancel_pending();
    }
    /// While a sort is pending, paint the committed grouping rather than
    /// scanning the old list using a not-yet-applied group mode.
    pub(super) fn display_grouping(&self, index: usize) -> (String, String, bool) {
        if self.pending_sorts[index].is_some() {
            if let Some(grouping) = &self.panes[index].view.grouping {
                return grouping.clone();
            }
        }
        (
            self.side_text(index, "GroupMode", "None"),
            self.side_text(index, "FolderCategoryMode", "Auto"),
            self.side_flag(index, "ShowGroupName", true),
        )
    }
    fn start_large_sort(&mut self, index: usize) -> bool {
        self.cancel_large_sort(index);
        self.cancel_list_find_for(index);
        let pane = &self.panes[index];
        // Keep virtual and uncommon large metadata
        // cases on their established path. The background sort never
        // reads the filesystem or changes the visible snapshot early.
        if pane.loading
            || pane.error.is_some()
            || pane.entries.len() < 16_384
            || pane.entries.len() > u32::MAX as usize
            || pane.remote.is_some()
            || pane.archive.is_some()
            || pane.vault.is_some()
            || is_drives(&pane.path)
            || pane.descriptions.len() > 1024
            || pane.drive_infos.len() > 64
        {
            return false;
        }
        let plan = LocalListingPlan::capture(self, index);
        let rows = Arc::clone(&pane.entries.0);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let worker_plan = plan.clone();
        let descriptions = pane.descriptions.clone();
        let drives = pane.drive_infos.clone();
        let ctx = self.egui_ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.pending_sorts[index] = Some(PendingSort {
            generation: pane.generation,
            revision: pane.thumb_content_revision,
            day: chrono::Local::now().date_naive(),
            rows: Arc::downgrade(&rows),
            plan,
            cancel,
            result: rx,
        });
        self.sort_lanes[index].submit(Box::new(move || {
            let result = worker_plan.sort_snapshot(&rows, &descriptions, &drives, &worker_cancel);
            drop(rows);
            if !worker_cancel.load(Ordering::Relaxed) {
                let _ = tx.send(result);
                ctx.request_repaint();
            }
        }));
        self.egui_ctx
            .request_repaint_after(Duration::from_millis(16));
        true
    }
    pub(super) fn poll_large_sorts(&mut self, ctx: &egui::Context) {
        for index in 0..2 {
            let Some(pending) = self.pending_sorts[index].take() else {
                continue;
            };
            let pane = &self.panes[index];
            if pane.loading
                || pane.error.is_some()
                || pane.generation != pending.generation
                || pending.rows.as_ptr() != Arc::as_ptr(&pane.entries.0)
                || pane.remote.is_some()
                || pane.archive.is_some()
                || pane.vault.is_some()
            {
                continue;
            }
            // Do not change the row order under an open menu, modal
            // decision, or an in-progress pointer gesture.
            if self.keyboard_blocked(ctx)
                || self.file_drag.is_some()
                || ctx.input(|i| i.pointer.any_down())
            {
                self.pending_sorts[index] = Some(pending);
                ctx.request_repaint_after(Duration::from_millis(16));
                continue;
            }
            if pane.thumb_content_revision != pending.revision
                || pending.day != chrono::Local::now().date_naive()
                || pending.plan != LocalListingPlan::capture(self, index)
            {
                // A view/font/settings change on the same rows supersedes
                // the prepared display, but not the requested sort.
                drop(pending);
                self.resort_pane(index);
                continue;
            }
            // A find started after the sort was submitted may still use
            // the displayed snapshot. Let it finish before replacing rows.
            if self.list_find_pending_for(index) {
                self.pending_sorts[index] = Some(pending);
                ctx.request_repaint_after(Duration::from_millis(16));
                continue;
            }
            let result = match pending.result.try_recv() {
                Ok(Some(result)) => result,
                Err(mpsc::TryRecvError::Empty) => {
                    self.pending_sorts[index] = Some(pending);
                    ctx.request_repaint_after(Duration::from_millis(16));
                    continue;
                }
                _ => {
                    drop(pending);
                    self.resort_pane_sync(index);
                    continue;
                }
            };
            self.cancel_list_find_for(index);
            let pane = &mut self.panes[index];
            let old = pane.cursor;
            let position = |i: usize| result.old_to_new.get(i).map(|&i| i as usize);
            let cursor = position(pane.cursor).unwrap_or(0);
            pane.anchor = position(pane.anchor).unwrap_or(cursor);
            pane.shift_anchor = pane.shift_anchor.and_then(position);
            pane.selected = pane.selected.iter().filter_map(|&i| position(i)).collect();
            pane.cursor = cursor;
            pane.range_drag = None;
            let retired = std::mem::replace(&mut pane.entries, result.entries.into());
            let retired_view = std::mem::replace(&mut pane.view, result.view);
            pane.thumb_content_revision = pane.thumb_content_revision.wrapping_add(1);
            pane.local_snapshot = None;
            pane.entry_share_revision = None;
            pane.prepared_field_max = result
                .field
                .map(|fm| (pane.thumb_content_revision, pending.plan.field.clone(), fm));
            if !pane.entries.is_empty() {
                pane.adjust = Some((old.min(pane.entries.len() - 1), false));
                pane.reveal = true;
            }
            self.retire_ordinary_listing(retired.0);
            // This lane has no pending sort while committing the result.
            // Release the old presentation off the UI thread as well.
            self.sort_lanes[index].submit(Box::new(move || drop(retired_view)));
            ctx.request_repaint();
        }
    }
    pub(super) fn sort_command(&mut self, command: &str) -> bool {
        let i = self.active;
        let set = |app: &mut App, name: &str, value: &str| {
            app.settings.set_text(&Self::side_key(i, name), value)
        };
        let toggle = |app: &mut App, name: &str| {
            let key = Self::side_key(i, name);
            let old = app.settings.flag(&key, name == "ShowGroupName");
            app.settings.set_flag(&key, !old);
        };
        let sort_modes = [
            "None",
            "Name",
            "Extension",
            "Size",
            "Modified",
            "Attributes",
            "Color",
        ];
        if let Some(mode) = command.strip_prefix("sort:") {
            if !sort_modes.contains(&mode) {
                return true;
            }
            set(self, "SortMode", mode);
        } else if let Some(mode) = command.strip_prefix("folderSort:") {
            if mode == "None" || !sort_modes.contains(&mode) {
                return true;
            }
            set(self, "FolderSortMode", mode);
        } else if let Some(mode) = command.strip_prefix("groupMode:") {
            if !["None", "Extension", "Size", "Time", "Category"].contains(&mode) {
                return true;
            }
            set(self, "GroupMode", mode);
        } else if let Some(mode) = command.strip_prefix("folderCategory:") {
            if !["Auto", "Default"].contains(&mode) {
                return true;
            }
            set(self, "FolderCategoryMode", mode);
        } else {
            match command {
                "sortDescending" => toggle(self, "SortDescending"),
                "folderSortDescending" => toggle(self, "FolderSortDescending"),
                "groupDescending" => toggle(self, "GroupDescending"),
                "groupShowName" => toggle(self, "ShowGroupName"),
                "sortNone" | "sortName" | "sortExtension" | "sortSize" | "sortTime"
                | "sortAttributes" | "sortColor" => {
                    let mode = match command {
                        "sortNone" => "None",
                        "sortExtension" => "Extension",
                        "sortSize" => "Size",
                        "sortTime" => "Modified",
                        "sortAttributes" => "Attributes",
                        "sortColor" => "Color",
                        _ => "Name",
                    };
                    // Original miSortByClick(0x431c88): re-choosing the current sort kind (except None) flips descending (skin theme).
                    let current = self.side_text(i, "SortMode", "Name");
                    if mode != "None" && current == mode {
                        toggle(self, "SortDescending");
                    } else {
                        set(self, "SortMode", mode);
                    }
                }
                _ => return false,
            }
        }
        self.resort_pane(i);
        true
    }
    pub(super) fn pane_ui(&mut self, ui: &mut egui::Ui, index: usize, ctx: &egui::Context) {
        // Original pane (TNXFramePanel): pressing anywhere in the pane (including empty space, the address bar, and the info bar) makes that pane the active pane.
        // Exclude presses on an upper layer like a menu or dialog, and measure the position with this frame's pane area (ui.max_rect).
        // Fix: it used to measure with the previous frame's pane_rects, but update cleared those before drawing panes, so pressing empty space didn't change the pane.
        let area = ui.max_rect();
        if let Some(pos) = ctx.input(|i| {
            if i.pointer.any_pressed() {
                i.pointer.interact_pos()
            } else {
                None
            }
        }) {
            let on_background = ctx
                .layer_id_at(pos)
                .is_none_or(|layer| layer.order == egui::Order::Background);
            if on_background
                && area.contains(pos)
                && self.original_dialogs.is_empty()
                && self.msgboxes.is_empty()
            {
                self.active = index;
            }
        }
        let active = self.active == index;
        // Cursor bar style (DrawFocus focused/unfocused) follows the list's real focus: the original draws the unfocused bar when the window is
        // inactive or the focus is in the address field or a dialog. Previously NDR used the focused bar for the active pane at all times.
        let list_focus = active && self.list_has_focus(ctx);
        // Original pane: border lframe*, and the address bar (TNXPathLabel) sits above the list (original FUN_00481978). If the skin cannot be read, do not draw.
        let Some(skin_now) = self.current_skin() else {
            return;
        };
        let skin = Some(skin_now);
        // Original MouseUp(0x7d6740): releasing the left button ends the selection-area drag.
        if !ctx.input(|i| i.pointer.primary_down()) {
            self.panes[index].range_drag = None;
        }
        let stroke = match &skin {
            Some(skin) => self.skin_frame_stroke(skin, index),
            None => egui::Stroke::NONE,
        };
        // Original pane frame: only a border (lframewidth), with no rounded corners or inner padding. egui 0.33 Frame already reserves the stroke
        // width (total margin = inner margin + stroke width), so no inner margin: the address bar starts on the row right below the border.
        // Previously an inner margin of the stroke width left a 1 px gap inside the border on every side (captured original: none).
        let frame = egui::Frame::new();
        // The original tab bar (TNXTabSet) sits outside the frame panel (+0x330), attached right above the pane (FUN_00481fb8 SetParent(pane)).
        let outer_spacing = ui.spacing().item_spacing.y;
        let connection = if let Some(skin) = &skin {
            ui.spacing_mut().item_spacing.y = 0.0;
            self.skin_tab_set(ui, index, ctx, skin)
        } else {
            None
        };
        // Retain the original frame's layout reservation. Paint its open
        // top edge separately so the active tab joins it without a line.
        let shown = frame
            .stroke(if connection.is_some() {
                egui::Stroke::new(stroke.width, Color32::TRANSPARENT)
            } else {
                stroke
            })
            .show(ui, |ui| {
                // The original frame's inner controls (address bar, info bar, list, file info bar) stick together with Align, no gaps. Fix: previously egui's default gap (3 pixels)
                // slipped in between the folder info bar and the list, and between the list and the file info bar.
                let _ = outer_spacing;
                ui.spacing_mut().item_spacing.y = 0.0;
                let mut activate = false;
                let mut open = false;
                let mut command = None;
                let mut begin_drag = None;
                let mut folder_rows: Vec<(usize, egui::Rect, PathBuf)> = Vec::new();
                // Inside the original frame panel, top to bottom: the drive button row (when on), the address bar, the folder info bar, the list (no gaps between them).
                if let Some(skin) = &skin {
                    ui.scope(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        self.skin_drive_bar(ui, index, ctx, skin);
                        self.skin_address_bar(ui, index, ctx, skin);
                        self.skin_folder_info_bar(ui, index, skin);
                    });
                }
                // Original FUN_0048da38 (miShowFoldersClick 0x445258, Alt+F3): per pane, to the left of the list (alLeft, between the address/folder-info bars above and the file info bar
                // below) a folder tree (width = setting +0x48 + pane × 4, ini treewidth1/2), with a 3-pixel splitter bar to its right (MinSize 50; when dragged,
                // FUN_0048e2c0 keeps the width). The list takes the rest to the right.
                let outer: &mut egui::Ui = ui;
                let full = outer.available_rect_before_wrap();
                let tree_shown = self.pane_tree_shown(index);
                let tree_key = if index == 0 {
                    "LeftFolderTreeWidth"
                } else {
                    "RightFolderTreeWidth"
                };
                let tree_width = if tree_shown {
                    (self
                        .settings
                        .values
                        .get(tree_key)
                        .and_then(|v| v.as_f64())
                        .unwrap_or(120.0) as f32)
                        .clamp(50.0, (full.width() - 53.0).max(50.0))
                } else {
                    0.0
                };
                let splitter = if tree_shown { 3.0 } else { 0.0 };
                if !tree_shown {
                    self.panes[index].tree_rect = None;
                }
                if tree_shown {
                    let spacing = outer.spacing().item_spacing.y;
                    let below = self.skin_file_info_height()
                        + spacing
                        + self.ftp_log_reserve(index, spacing);
                    let height = (full.height() - below).max(80.0);
                    let tree_rect =
                        egui::Rect::from_min_size(full.min, egui::vec2(tree_width, height));
                    self.pane_tree_ui(outer, index, tree_rect);
                    let split = egui::Rect::from_min_size(
                        egui::pos2(tree_rect.right(), full.top()),
                        egui::vec2(splitter, height),
                    );
                    let drag = outer
                        .interact(
                            split,
                            egui::Id::new(("ndr-pane-tree-split", index)),
                            egui::Sense::drag(),
                        )
                        .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
                    if drag.dragged() {
                        if let Some(pointer) = drag.interact_pointer_pos() {
                            let width = (pointer.x - full.left())
                                .clamp(50.0, (full.width() - 53.0).max(50.0))
                                .round();
                            self.settings
                                .values
                                .insert(tree_key.into(), serde_json::json!(width as f64));
                        }
                    }
                    if drag.drag_stopped() {
                        self.save();
                    }
                }
                let mut list_ui = outer.new_child(
                    egui::UiBuilder::new()
                        .id_salt("ndr-pane-list")
                        .max_rect(egui::Rect::from_min_max(
                            egui::pos2(full.left() + tree_width + splitter, full.top()),
                            full.max,
                        ))
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                // All skins paint the list with the active file palette,
                // independent of the surrounding chrome and dialog colors.
                {
                    let back = self.basic_list_color("NXBACK");
                    let fore = self.basic_list_color("NXFORE");
                    let muted = self.basic_list_color("NXATTR");
                    let area = list_ui.max_rect();
                    list_ui.painter().rect_filled(area, 0.0, back);
                    let visuals = &mut list_ui.style_mut().visuals;
                    visuals.panel_fill = back;
                    visuals.extreme_bg_color = back;
                    visuals.override_text_color = Some(fore);
                    visuals.weak_text_color = Some(muted);
                }
                let ui = &mut list_ui;
                // C# ConfigureGrid columns: Name, Extension (when not attached to the name), Kind (ShowFileType), Size, Modified date, Attributes, Description.
                let columns = self.detail_columns(self.language == "ko");
                // Original initial value viewstyle1/2 = 0 (Auto view).
                let view = self.settings.text(
                    if index == 0 {
                        "LeftViewStyle"
                    } else {
                        "RightViewStyle"
                    },
                    "Auto",
                );
                let tiles = matches!(view.as_str(), "Thumbnails" | "viewThumbnails");
                let names = matches!(view.as_str(), "Names" | "viewNames");
                let grouped = self.display_grouping(index).0 != "None";
                // Original UpdateDisplayAuto: if there is more than one column or a single column does not fit (horizontal bar), a column-flowing list (no header);
                // if one column fits, a single column like Details. Group view (C# version only) uses C# RebuildAutoColumns (per-column scrolling) as-is.
                let (auto_columns, auto_bar) = if matches!(view.as_str(), "Auto" | "viewAuto") {
                    if grouped {
                        (
                            self.auto_column_count(ui, index, ui.available_width()),
                            false,
                        )
                    } else {
                        let (_, columns, bar) = self.flow_shape(
                            ui,
                            index,
                            ui.available_width(),
                            (ui.available_height() - 60.0).max(80.0),
                            true,
                        );
                        (columns, bar)
                    }
                } else {
                    (1, false)
                };
                // Original DrawItems(0x7da82c): Auto(0) and Names(1) views are always column-flowing lists, and the header (DrawListHeader) is drawn only in Details(2).
                // A single item change goes through DrawItem(TNXFileItem) 0x7ded00 (that row painted off screen with DrawItem(TCanvas) 0x7d7ad4,
                // clipped to the client area and below the Details header); egui repaints the whole list each frame instead.
                // So in the skin theme, even when it fits one column it is a flowing list (no header, with the UpdateDisplayAuto cell width).
                let auto_view = matches!(view.as_str(), "Auto" | "viewAuto");
                let auto_flow =
                    !grouped && (auto_columns > 1 || auto_bar || (auto_view && skin.is_some()));
                // Original skin vertical bar (TNXScrollBar): shown only when overflowing, and the list shrinks by its width. Whether it overflows is measured from the last paint.
                let skin_bar = match &skin {
                    Some(s) => self.skin_scrollbar_width(ctx, s),
                    None => None,
                };
                let bar_flag = egui::Id::new(("ndr-skin-vbar", index));
                let bar_reserve = match skin_bar {
                    Some(w) if ui.data(|d| d.get_temp::<bool>(bar_flag)).unwrap_or(false) => w,
                    _ => 0.0,
                };
                // Cell widths: Details view uses the C# star ratio; single-column Auto view uses C# ApplyAutoDetailColumns (name = the rest, cells are content width, hidden when there is not enough room).
                let cell_widths: Vec<Option<f32>> =
                    if tiles || names || auto_columns > 1 || auto_flow {
                        Vec::new()
                    } else {
                        self.original_detail_widths(
                            ui,
                            index,
                            ui.available_width() - bar_reserve,
                            &columns,
                        )
                    };
                // Original UpdateScrollBar(format 2, 0x7db270): if the sum of cell widths (0x370) is larger than the list width (GetRealClientWidth, width minus the vertical bar),
                // show the horizontal bar (0x334, thickness 12) and the horizontal position (0x378) is 0..sum − width; otherwise the horizontal position = 0. AdjustPage(format 2) also leaves it at 0.
                // Fix: previously you could not scroll horizontally, so the right columns stayed cut off and could not be seen.
                let detail_content: f32 = cell_widths.iter().flatten().sum();
                let detail_avail = ui.available_width() - bar_reserve;
                let detail_hbar = skin_bar
                    .filter(|_| !cell_widths.is_empty() && detail_content > detail_avail + 0.5);
                let detail_x = {
                    let pane = &mut self.panes[index];
                    if pane.adjust.is_some() {
                        pane.detail_x = 0.0;
                    }
                    let max_x = if detail_hbar.is_some() {
                        (detail_content - detail_avail).max(0.0)
                    } else {
                        0.0
                    };
                    pane.detail_x = pane.detail_x.clamp(0.0, max_x);
                    pane.detail_x
                };
                if !tiles && !names && auto_columns == 1 && !auto_flow {
                    let current = self.side_text(index, "SortMode", "Name");
                    let font = egui::FontId::new(
                        self.list_font_size,
                        egui::FontFamily::Name(super::LIST_FONT_FAMILY.into()),
                    );
                    let clicked =
                        self.skin_list_header(ui, index, &columns, &cell_widths, font, detail_x);
                    if let Some(mode) = clicked {
                        // Original header(0x484d88): the same mode flips descending; a different mode only sets the sort type (descending stays).
                        let descending = Self::side_key(index, "SortDescending");
                        let old = self.settings.flag(&descending, false);
                        let flip = if current == mode { !old } else { old };
                        self.settings.set_flag(&descending, flip);
                        self.settings
                            .set_text(&Self::side_key(index, "SortMode"), mode);
                        self.resort_pane(index);
                    }
                }
                if let Some(error) = &self.panes[index].error {
                    let color = super::skin_pane::readable_color(
                        ui.visuals().error_fg_color,
                        ui.visuals().panel_fill,
                        4.5,
                    );
                    ui.colored_label(color, self.archive_error_text(error));
                }
                // A watcher refresh must not insert a new row above the
                // list: that changes list_shape, triggers AdjustPage and
                // visibly jumps both the list and its scroll position.
                // Like C#, filtering happens when a listing arrives; every
                // entry is visible. Do not allocate a 0..N index vector on
                // every frame just to render the thumbnail grid.
                let reserve = self.skin_file_info_height() + ui.spacing().item_spacing.y;
                // Original FTP-mode pane: a splitter bar and a log box below the list (FUN_0048d7ac).
                let reserve = reserve + self.ftp_log_reserve(index, ui.spacing().item_spacing.y);
                let height = (ui.available_height() - reserve).max(80.0);
                let ftp_log_room = height + self.panes[index].ftp_log_height;
                // Original/C# version ListFont/ListFontSize: only the list (name/cell text, row-height calculation) uses that font and size. The header, address bar, etc. use the normal font.
                let saved_text_styles = ui.style().text_styles.clone();
                let list_font_size = self.list_font_size;
                let list_style = self.list_font_style;
                for style in [egui::TextStyle::Body, egui::TextStyle::Button] {
                    if let Some(font) = ui.style_mut().text_styles.get_mut(&style) {
                        font.family = egui::FontFamily::Name(super::LIST_FONT_FAMILY.into());
                        font.size = list_font_size;
                    }
                }
                let row_height = self.list_item_height(ui);
                let list_rect = egui::Rect::from_min_size(
                    ui.cursor().min,
                    egui::vec2(ui.available_width(), height),
                );
                // Original WMSize(0x7d5814)/SetListStyle(0x7dc6d4) → AdjustPage: when the list size or view style changes, reposition to follow the cursor.
                let shape = (list_rect.size(), view.clone());
                let pane = &mut self.panes[index];
                if pane
                    .list_shape
                    .as_ref()
                    .is_some_and(|old| (old.0 - shape.0).length() > 0.5 || old.1 != shape.1)
                    && !pane.entries.is_empty()
                {
                    pane.adjust = Some((pane.cursor.min(pane.entries.len() - 1), false));
                }
                pane.list_shape = Some(shape);
                pane.list_rect = Some(list_rect);
                // User request (2026-10-31 16:49): the wheel scrolls the list like the original WMMouseWheel(0x7d5ba0) (one page at a time when set to page step).
                // The "wheel = move cursor up/down" from r138~r160 was reverted. Each view's wheel_scroll handles it.
                if tiles {
                    let (a, o, c) = self.tile_rows(ui, index, height, view.contains("humb"));
                    activate |= a;
                    open |= o;
                    if c.is_some() {
                        command = c;
                    }
                } else if names || auto_flow {
                    let (a, o, c) = self.flow_rows(ui, index, height, !names);
                    activate |= a;
                    open |= o;
                    if c.is_some() {
                        command = c;
                    }
                } else if auto_columns > 1 {
                    let (a, o, c) = self.auto_rows(ui, index, auto_columns, height);
                    activate |= a;
                    open |= o;
                    if c.is_some() {
                        command = c;
                    }
                } else {
                    if self.panes[index].view.cells.len() != self.panes[index].entries.len() {
                        self.compute_view(index);
                    }
                    // Original drive item (kind 4): the end of the name cell (the widest drive name) and the DISKFREE text.
                    let drive_extent = self.drive_text_extent(ui, index);
                    let icons_shown = self.settings.flag("ShowIcons", true);
                    let view_cache = std::mem::take(&mut self.panes[index].view);
                    let (rows, texts) = (&view_cache.rows, &view_cache);
                    let width = ui.available_width() - bar_reserve;
                    // Original GetItemRect(format 2): the row starts at −horizontal position and its width is the sum of cell widths (the list width when narrower than the list). When the horizontal bar is shown,
                    // the row area is lowered by its thickness.
                    let view_width = width;
                    let width = width.max(detail_content);
                    let height = match detail_hbar {
                        Some(bar) => (height - bar).max(row_height),
                        None => height,
                    };
                    // Original UpdateDisplayDetails: row stride = item height + LineSpace(+0x364). egui adds item_spacing.y per row, so use that as LineSpace.
                    // Fix: previously egui's default gap (3 pixels) was added, so rows were sparser than the original and pressing that gap hit no item.
                    let line_space = self.list_line_space();
                    let saved_spacing = ui.spacing().item_spacing.y;
                    ui.spacing_mut().item_spacing.y = line_space;
                    let (row_lines, line_color) = (
                        self.settings.flag("ShowRowLines", false),
                        self.grid_line_color(ui),
                    );
                    // show_rows stacks rows adding item_spacing.y each, so position math uses that stride too.
                    let stride = row_height + ui.spacing().item_spacing.y;
                    let by_page = self.scroll_by_page(index);
                    let page_rows = ((height / stride).floor() as usize).max(1);
                    let pages = rows.len().div_ceil(page_rows).max(1);
                    let page_px = page_rows as f32 * stride;
                    // Original SetScrollTop(page step): a wheel-moved position is a page boundary (page number × one page).
                    let wheel = Self::wheel_scroll(
                        ui,
                        egui::Id::new(("files", index)),
                        height,
                        stride,
                        by_page,
                        (self.system.wheel_lines)(),
                    )
                    .map(|o| {
                        if by_page {
                            Self::page_snap(o, page_px, pages)
                        } else {
                            o
                        }
                    });
                    // Original DoTargetScroll: while dragging, at the top/bottom edge scroll one line (one page in page step) at a time.
                    let dy = std::mem::take(&mut self.panes[index].drag_scroll.0);
                    self.panes[index].drag_scroll.1 = 0;
                    let wheel = if dy != 0 {
                        let step = if by_page { page_px } else { stride };
                        let now_offset = egui::scroll_area::State::load(
                            ui.ctx(),
                            ui.make_persistent_id(egui::Id::new(("files", index))),
                        )
                        .map_or(0.0, |s| s.offset.y);
                        let moved = (now_offset + dy as f32 * step).max(0.0);
                        Some(if by_page {
                            Self::page_snap(moved, page_px, pages)
                        } else {
                            moved
                        })
                    } else {
                        wheel
                    };
                    let mut area = egui::ScrollArea::both()
                        .id_salt(("files", index))
                        .scroll_source(WHEEL_OFF)
                        .auto_shrink([false, false])
                        .max_height(height)
                        .min_scrolled_height(height);
                    if skin_bar.is_some() {
                        area = area.scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                        );
                    }
                    // Original SetItemIndex(format 2): when the cursor row moved by a key goes off the top, bring it to the top; off the bottom, bring it to the bottom.
                    // In page step, bring the first row of the page the cursor is on to the top ((cursor / rows per page) × rows per page).
                    // The page info (visible row count, the top/bottom visible items) is used by ArrowKey's PageUp/PageDown.
                    let current = egui::scroll_area::State::load(
                        ui.ctx(),
                        ui.make_persistent_id(egui::Id::new(("files", index))),
                    )
                    .map_or(0.0, |s| s.offset.y);
                    let mut offset = wheel.unwrap_or(current);
                    // Original AdjustPage(format 2): horizontal position = 0. In page step, bring the first row of the page that item is on to the top; otherwise top when it goes off the top,
                    // bottom when it goes off the bottom. A re-read listing is not scrolled vertically because the original then reverts with SetScrollTop(old position).
                    if let Some((item, reload)) = self.panes[index].adjust.take() {
                        if self.panes[index].detail_x != 0.0 {
                            self.panes[index].detail_x = 0.0;
                            ui.ctx().request_repaint();
                        }
                        if let Some(line) = rows.line_for_item(item).filter(|_| !reload) {
                            let (top, bottom) =
                                (line as f32 * stride, line as f32 * stride + row_height);
                            if by_page {
                                offset = (line / page_rows) as f32 * page_px;
                            } else if top < offset {
                                offset = top;
                            } else if bottom > offset + height {
                                offset = bottom - height;
                            }
                        }
                    }
                    if std::mem::take(&mut self.panes[index].reveal) && wheel.is_none() {
                        let cursor = self.panes[index].cursor;
                        if let Some(line) = rows.line_for_item(cursor) {
                            let (top, bottom) =
                                (line as f32 * stride, line as f32 * stride + row_height);
                            if top < offset || bottom > offset + height {
                                offset = if by_page {
                                    (line / page_rows) as f32 * page_px
                                } else if top < offset {
                                    top
                                } else {
                                    bottom - height
                                };
                            }
                        }
                    }
                    let first_line = (offset / stride - 0.01).ceil().max(0.0) as usize;
                    let last_line = (((offset + height - row_height).max(0.0) / stride).floor()
                        as usize)
                        .max(first_line);
                    let top_item = rows.first_item_from(first_line).unwrap_or(0);
                    let last_item = rows
                        .last_item_through(last_line)
                        .unwrap_or(top_item)
                        .max(top_item);
                    self.panes[index].page = list_keys::ListPage {
                        style: list_keys::ListStyle::Details,
                        rows: page_rows,
                        columns: 1,
                        top: top_item,
                        last: last_item,
                    };
                    if (offset - current).abs() > 0.5 {
                        area = area.vertical_scroll_offset(offset);
                    }
                    area = area.horizontal_scroll_offset(self.panes[index].detail_x);
                    // In page step with multiple pages, pad empty rows so the last page also starts at a page boundary (the original leaves the area below the last page empty).
                    let drawn = if by_page && pages > 1 {
                        rows.len().max(pages * page_rows + 2)
                    } else {
                        rows.len()
                    };
                    // Original skin theme: the cursor/selection bar (DrawFocus), the cell colors (DrawListItem), and the selection mark ▶ (InitSelMarkBitmap).
                    let original = Some(self.original_list_colors());
                    let visible_size_column =
                        columns
                            .iter()
                            .zip(&cell_widths)
                            .any(|((column, _, _), width)| {
                                *column == DetailColumn::Size && width.is_some()
                            });
                    let output = area.show_rows(ui, row_height, drawn, |ui, range| {
                        // So it can scroll horizontally, the content width = the row width (sum of cell widths or the list width). egui's inner width includes the vertical bar area,
                        // so add that much to bring the last cell up to just before the vertical bar.
                        ui.set_min_width(width + bar_reserve);
                        // Group headers do not consume a cell row. Walk
                        // the exact visible item interval with run cursors
                        // instead of searching every compressed column.
                        let (item_span, visible) = rows.visible_span(range);
                        let mut visible_cells = texts.cells.range(item_span);
                        for (_, detail_row) in visible {
                            let row = match detail_row {
                                super::detail_rows::DetailRowRef::Header(label) => {
                                    ui.add_sized(
                                        [width, row_height],
                                        egui::Label::new(
                                            RichText::new(label)
                                                .strong()
                                                .family(egui::FontFamily::Name(
                                                    super::BOLD_FONT_FAMILY.into(),
                                                ))
                                                .color(ui.visuals().weak_text_color()),
                                        ),
                                    );
                                    continue;
                                }
                                super::detail_rows::DetailRowRef::Item(row) => row,
                            };
                            // Only count visible rows with a visible size cell.
                            if visible_size_column {
                                self.note_visible_folder_size(index, row, row);
                            }
                            let icon = self.file_icon(ui.ctx(), index, row);
                            let icon = self.row_icon_for_skin(index, row, icon);
                            let pane = &mut self.panes[index];
                            let entry = &pane.entries[row];
                            let selected = pane.selected.contains(&row);
                            let default = if entry.is_dir {
                                Color32::from_rgb(228, 188, 85)
                            } else if entry.hidden {
                                Color32::GRAY
                            } else {
                                ui.visuals().text_color()
                            };
                            let color = texts.colors[row]
                                .map_or(default, |(r, g, b)| Color32::from_rgb(r, g, b));
                            let cells = visible_cells.next().expect("visible item has a cell row");
                            let cursor_row = pane.cursor == row;
                            let bar_slot = original
                                .filter(|_| cursor_row || selected)
                                .map(|_| ui.painter().add(egui::Shape::Noop));
                            let framed = false;
                            // The cursor row text is NXBACK only on the focused bar (DrawFocus); without list focus the bar is a faint fill and the text keeps
                            // the item color. Previously an active pane without focus drew NXBACK text on the faint bar, which hid the name.
                            let name_color = match original {
                                Some(o) if cursor_row && list_focus => o.back,
                                _ => color,
                            };
                            let line = ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 0.0;
                                // Original DrawListItem kind 4: a drive item draws, on one line regardless of columns, the name ("C: name") and the remaining space.
                                if entry.drive {
                                    let info = pane
                                        .drive_infos
                                        .get(&entry.path)
                                        .map(|(_, kind, sizes)| (*kind, *sizes));
                                    return super::list_view::drive_row(
                                        ui,
                                        egui::vec2(width, row_height),
                                        icon.as_ref(),
                                        cells[0],
                                        name_color,
                                        framed,
                                        pane.cursor == row,
                                        drive_extent,
                                        info,
                                        &self.language_pack,
                                        list_style,
                                    );
                                }
                                let mut name_response = None;
                                for ((column, _, _), cell) in columns.iter().zip(&cell_widths) {
                                    let Some(cell) = *cell else { continue };
                                    let folder_size = (*column == DetailColumn::Size
                                        && entry.is_dir)
                                        .then(|| pane.folder_size_display(&entry.path))
                                        .flatten();
                                    let text =
                                        folder_size.unwrap_or(cells[column.index()].as_ref());
                                    let size = [cell, row_height];
                                    if *column == DetailColumn::Name {
                                        name_response = Some(App::name_cell(
                                            ui,
                                            egui::vec2(cell, row_height),
                                            icon.as_ref(),
                                            icons_shown,
                                            text,
                                            name_color,
                                            list_style,
                                        ));
                                        if cursor_row && original.is_some() {
                                            if let Some(response) = &name_response {
                                                note_cursor_name(
                                                    &self.name_tip,
                                                    ui,
                                                    index,
                                                    row,
                                                    response.rect,
                                                    text,
                                                    &entry.name,
                                                    list_style,
                                                );
                                            }
                                        }
                                    } else if let Some(o) = original {
                                        // Original DrawListItem: an uncounted folder's RES DIR text keeps the item color (counted sizes use the size colors).
                                        let color_column = if *column == DetailColumn::Size
                                            && entry.is_dir
                                            && folder_size.is_none()
                                        {
                                            DetailColumn::Name
                                        } else {
                                            *column
                                        };
                                        let cell_color = o.cell(
                                            color_column,
                                            color,
                                            entry.attributes,
                                            cursor_row,
                                            list_focus,
                                        );
                                        let (rect, _) = ui.allocate_exact_size(
                                            egui::vec2(cell, row_height),
                                            egui::Sense::hover(),
                                        );
                                        paint_original_cell(
                                            ui, rect, *column, text, cell_color, cursor_row, &o,
                                            list_style,
                                        );
                                    } else {
                                        ui.add_sized(
                                            size,
                                            egui::Label::new(
                                                super::list_text(text, list_style).color(
                                                    if *column == DetailColumn::Description {
                                                        Color32::from_rgb(0x36, 0x82, 0xAF)
                                                    } else {
                                                        ui.visuals().weak_text_color()
                                                    },
                                                ),
                                            )
                                            .truncate(),
                                        );
                                    }
                                }
                                name_response.expect("the name column is always shown")
                            });
                            if let (Some(slot), Some(o)) = (bar_slot, original) {
                                let rect = egui::Rect::from_min_size(
                                    line.response.rect.left_top(),
                                    egui::vec2(width, row_height),
                                );
                                if cursor_row || selected {
                                    let bar = o.focus(color, cursor_row, selected, list_focus);
                                    ui.painter()
                                        .set(slot, egui::Shape::Vec(o.focus_shapes(rect, &bar)));
                                }
                                if selected {
                                    ui.painter().extend(super::skin_pane::selection_mark_shapes(
                                        rect, o.select,
                                    ));
                                }
                            }
                            // Original DrawListItem(+0x387): an NXLINE horizontal line below the item (bottom + LineSpace / 2 − 1). Here it is in the middle of the gap between rows.
                            if row_lines {
                                let y = Self::row_line_y(
                                    ui.painter(),
                                    line.response.rect.bottom(),
                                    ui.spacing().item_spacing.y,
                                );
                                let left = line.response.rect.left();
                                ui.painter().hline(
                                    left..=left + width,
                                    y,
                                    egui::Stroke::new(1.0_f32, line_color),
                                );
                            }
                            // Pressing anywhere on the row hits that item (the whole row, not just the name cell). Original GetItemAt(format 2): index = (y + position + LineSpace − header)
                            // / (height + LineSpace), so the gap above the row (LineSpace) also belongs to that item.
                            let gap = ui.spacing().item_spacing.y;
                            let row_rect = egui::Rect::from_min_size(
                                line.response.rect.left_top() - egui::vec2(0.0, gap),
                                egui::vec2(width, row_height + gap),
                            );
                            let response = ui.interact(
                                row_rect,
                                ui.id().with(("ndr-detail-row", index, row)),
                                egui::Sense::click_and_drag(),
                            );
                            // C# BeginFileDragTracking: dragging with the left button drags the item. The original also accepts a right-button drag and opens pmDrop on drop.
                            let folder_path = entry.is_dir.then(|| entry.path.clone());
                            // Original MouseDown: the skin theme handles the moment of the press (the left 12 pixels of the row are the selection area, Shift is a range drag).
                            let in_press = skin.is_some()
                                && original_press_input(pane, row, response.rect, ui);
                            let area_hit =
                                skin.is_some() && pointer_in_selection_area(response.rect, ui);
                            // Original (skin): even during a range drag after a Shift press, moving more than 8 pixels starts a drag (FUN_004856d8) (not a selection-area range drag).
                            if drag_begins(&response, egui::PointerButton::Primary, skin.is_some())
                                && (skin.is_some() || pane.range_drag.is_none())
                            {
                                begin_drag = Some((row, false));
                            } else if drag_begins(
                                &response,
                                egui::PointerButton::Secondary,
                                skin.is_some(),
                            ) {
                                begin_drag = Some((row, true));
                            }
                            if let Some(path) = folder_path {
                                let visual = egui::Rect::from_min_size(
                                    line.response.rect.left_top(),
                                    egui::vec2(width, row_height),
                                );
                                folder_rows.push((index, visual.intersect(ui.clip_rect()), path));
                            }
                            if response.clicked() {
                                activate = true;
                                if skin.is_none() {
                                    let modifiers = ui.input(|i| i.modifiers);
                                    row_pressed(pane, row, modifiers, false, false);
                                }
                            }
                            if in_press {
                                activate = true;
                            }
                            // Original DblClick(0x7dd1ec): does not open from the selection area. A double press follows the Windows standard (time and position).
                            if super::panes::windows_double_clicked(&response) && !area_hit {
                                pane.cursor = row;
                                activate = true;
                                open = true;
                            }
                            // WPF DataGrid: the right button selects that row (keeps the selection if the row is already selected). The skin theme moves only the cursor, like the original.
                            if response.secondary_clicked() {
                                row_pressed(pane, row, egui::Modifiers::NONE, true, skin.is_some());
                                activate = true;
                            }
                            // Do not attach a menu to the row response (the pane menu is skin_pane::pane_menu).
                            if response.secondary_clicked() {
                                super::skin_pane::request_pane_menu(ui.ctx(), index);
                            }
                        }
                    });
                    // Original SetScrollTop(page step): dragging and releasing the bar lands on the nearest page boundary (page number).
                    if by_page && pages > 1 && !ui.input(|i| i.pointer.any_down()) {
                        let snapped = Self::page_snap(output.state.offset.y, page_px, pages);
                        if (snapped - output.state.offset.y).abs() > 0.5 {
                            let mut state = output.state;
                            state.offset.y = snapped;
                            state.store(ui.ctx(), output.id);
                            ui.ctx().request_repaint();
                        }
                    }
                    if let (Some(bar_width), Some(skin)) = (skin_bar, &skin) {
                        let needs = output.content_size.y > output.inner_rect.height() + 0.5;
                        if ui.data(|d| d.get_temp::<bool>(bar_flag)) != Some(needs) {
                            ui.data_mut(|d| d.insert_temp(bar_flag, needs));
                            ui.ctx().request_repaint();
                        }
                        if needs {
                            let inner = output.inner_rect;
                            let bar = egui::Rect::from_min_max(
                                egui::pos2(inner.right() - bar_width, inner.top()),
                                inner.max,
                            );
                            if let Some(next) = self.skin_vertical_scrollbar(
                                ui,
                                ctx,
                                skin,
                                bar_flag.with("bar"),
                                bar,
                                output.state.offset.y,
                                output.content_size.y,
                                inner.height(),
                                stride,
                            ) {
                                let mut state = output.state;
                                state.offset.y = next;
                                state.store(ui.ctx(), output.id);
                                ui.ctx().request_repaint();
                            }
                        }
                    }
                    // Original horizontal TNXScrollBar(format 2): below the list, width = GetRealClientWidth, one step 10, one page = the list width.
                    self.panes[index].detail_x = output
                        .state
                        .offset
                        .x
                        .clamp(0.0, (detail_content - view_width).max(0.0));
                    if let (Some(bar), Some(skin)) = (detail_hbar, &skin) {
                        let (strip, _) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), bar),
                            egui::Sense::hover(),
                        );
                        let rect =
                            egui::Rect::from_min_size(strip.min, egui::vec2(view_width, bar));
                        if let Some(next) = self.skin_horizontal_scrollbar(
                            ui,
                            ctx,
                            skin,
                            egui::Id::new(("ndr-skin-detail-hbar", index)),
                            rect,
                            self.panes[index].detail_x,
                            detail_content,
                            view_width,
                            10.0,
                        ) {
                            self.panes[index].detail_x =
                                next.clamp(0.0, (detail_content - view_width).max(0.0));
                            ui.ctx().request_repaint();
                        }
                    }
                    self.panes[index].view = view_cache;
                    ui.spacing_mut().item_spacing.y = saved_spacing;
                }
                ui.style_mut().text_styles = saved_text_styles;
                if self.panes[index].loading
                    && self.panes[index].pending_local_navigation.is_none()
                    && list_rect.width() >= 30.0
                    && list_rect.height() >= 24.0
                {
                    // Non-interactive paint only. Keep the native list
                    // geometry, header, scrollbar and cursor positions stable.
                    let indicator = egui::Rect::from_center_size(
                        egui::pos2(list_rect.right() - 14.0, list_rect.top() + 13.0),
                        egui::vec2(16.0, 16.0),
                    );
                    let fill = skin.as_ref().map_or(ui.visuals().panel_fill, |skin| {
                        super::skin_pane::skin_color(skin, "lback", ui.visuals().panel_fill)
                    });
                    ui.painter_at(list_rect)
                        .circle_filled(indicator.center(), 10.0, fill);
                    super::loading_indicator::paint(ui, indicator);
                }
                // The list right-button menu (every paint, regardless of whether rows were drawn). The original OnContextPopup(FUN_00484e8c) chooses what to show.
                // The key (Apps, MousePos -1, -1) is for the current pane only: if there is no selection and the cursor item is "..", do not show it, and the position is the bottom-left of the cursor item's cell.
                let mouse_menu = super::skin_pane::take_pane_menu_request(ctx, index)
                    || ((self.panes[index].remote.is_some()
                        || self.panes[index].archive.is_some())
                        && ui.rect_contains_pointer(list_rect)
                        && ui.input(|i| i.pointer.button_clicked(egui::PointerButton::Secondary)));
                if mouse_menu
                    && (self.panes[index].remote.is_some() || self.panes[index].archive.is_some())
                {
                    activate = true;
                }
                let key_menu =
                    index == self.active && std::mem::take(&mut self.pending_context_key);
                let parent_only = self.panes[index].selected.is_empty()
                    && self.panes[index]
                        .entries
                        .get(self.panes[index].cursor)
                        .is_some_and(|e| e.is_parent());
                // Original FUN_00485078: the left button pressed while the right button is held (after moving the cursor to the pressed row) → rocker_menu_kind.
                let rocker = ui.rect_contains_pointer(list_rect)
                    && ui.input(|i| {
                        i.pointer.button_pressed(egui::PointerButton::Primary)
                            && i.pointer.button_down(egui::PointerButton::Secondary)
                    });
                let kind = if rocker {
                    self.rocker_menu_kind(index)
                } else if mouse_menu
                    || (key_menu
                        && (!parent_only
                            || self.panes[index].remote.is_some()
                            || self.panes[index].archive.is_some()))
                {
                    self.list_menu_kind(index)
                } else {
                    ListMenu::None
                };
                let mouse_menu = mouse_menu || rocker;
                let open_menu = match kind {
                    ListMenu::Main if !mouse_menu => {
                        let cursor = self.panes[index].cursor;
                        let at = self
                            .name_tip
                            .borrow()
                            .as_ref()
                            .filter(|tip| tip.0 == index && tip.1 == cursor)
                            .map(|tip| tip.2.left_bottom());
                        Some(at.unwrap_or(list_rect.left_top()))
                    }
                    ListMenu::Main => Some(
                        ctx.input(|i| i.pointer.interact_pos())
                            .unwrap_or(list_rect.left_top()),
                    ),
                    ListMenu::Shell(paths) => {
                        self.request_shell_menu(ctx, paths);
                        None
                    }
                    ListMenu::None => None,
                };
                super::skin_pane::pane_menu(ui, index, open_menu, |ui| {
                    if let Some(chosen) = self.list_context_menu(ui, index) {
                        command = Some(chosen);
                    }
                });
                self.panes[index].drop_drive_marks();
                self.original_name_tip(ctx, index);
                // Reflect the list area into the outer Ui, and place what sits below it (the FTP log box, the file info bar) across the full pane width.
                let used = ui.min_rect();
                let ui = outer;
                ui.advance_cursor_after_rect(egui::Rect::from_min_max(
                    full.min,
                    egui::pos2(full.right(), used.bottom().max(full.top())),
                ));
                self.ftp_log_ui(ui, index, ftp_log_room);
                if let Some(skin) = &skin {
                    self.skin_file_info_bar(ui, index, skin);
                } else {
                    self.address_bar(ui, index, ctx);
                    self.info_bars(ui, index);
                }
                if activate {
                    self.active = index;
                }
                // Original FUN_004856d8: even when dragging more than 8 pixels from a press on empty space, if there are selected items (GetSelCount > 0) it drags those items (skin theme).
                if begin_drag.is_none()
                    && skin.is_some()
                    && self.file_drag.is_none()
                    && !self.panes[index].selected.is_empty()
                    && ctx.dragged_id().is_none()
                {
                    let (origin, now, primary, secondary) = ui.input(|i| {
                        (
                            i.pointer.press_origin(),
                            i.pointer.latest_pos(),
                            i.pointer.primary_down(),
                            i.pointer.secondary_down(),
                        )
                    });
                    if let (Some(origin), Some(now)) = (origin, now) {
                        let moved = (now - origin).abs();
                        if (primary || secondary)
                            && list_rect.contains(origin)
                            && (moved.x > 8.0 || moved.y > 8.0)
                        {
                            begin_drag = Some((self.panes[index].cursor, secondary && !primary));
                        }
                    }
                }
                if let Some((row, secondary)) = begin_drag {
                    self.begin_file_drag(index, row, secondary, ui.input(|i| i.modifiers));
                }
                self.folder_rows.extend(folder_rows);
                if open {
                    self.open_current();
                }
                if let Some(command) = command {
                    self.dispatch(command, ctx);
                }
            });
        if let Some(tab) = connection {
            let rect = shown.response.rect;
            let seam = egui::Rect::from_min_max(
                egui::pos2(
                    tab.outline.left() + stroke.width * 0.5,
                    tab.outline.bottom(),
                ),
                egui::pos2(
                    tab.outline.right() - stroke.width * 0.5,
                    rect.top() + stroke.width,
                ),
            );
            if seam.is_positive() {
                ui.painter().rect_filled(seam, 0.0, tab.fill);
            }
            ui.painter().add(egui::Shape::line(
                super::skin_pane::connected_frame_outline(rect, tab, stroke),
                stroke,
            ));
        }
        ui.spacing_mut().item_spacing.y = outer_spacing;
        self.pane_rects[index] = shown.response.rect;
    }
}

// The worker has produced only the changed metadata rows. Keep existing
// row order, marks, selection, scroll position, folder totals and other
// view allocations. If a width maximum disappears, a plan changes, a
// parent changes, or a row cannot be proven identical except for metadata,
// fall back to a full enumeration and the existing rebuild logic.
impl App {
    pub(super) fn try_apply_partial_listing(&mut self, listing: Listing) -> bool {
        let index = listing.pane;
        if self.apply_partial_listing_inner(listing) {
            if self.settings.flag("ShowFolderDiskInfoBar", true) {
                self.update_disk_capacity(index);
            }
            true
        } else {
            self.panes[index].local_snapshot = None;
            // The cache already reconciled this revision. If the UI cannot
            // apply its bounded patch (e.g. grouped structural edit), ask for
            // a full *validated* snapshot rather than discarding the native
            // cache and scanning the directory twice. No local_snapshot
            // means this next request cannot return another partial patch.
            self.refresh_after_folder_change(index);
            false
        }
    }
    /// Apply bounded ordinary-file insert/delete/rename edits without
    /// regenerating all row texts or performing another directory read.
    /// The native ordered-file comparator and verified old revision are required.
    /// Ambiguous collation ties, unsupported groups and filters use a full
    /// refresh. A lost column maximum can be remeasured on bounded lists.
    fn apply_structural_listing(
        &mut self,
        index: usize,
        revision: u64,
        plan: LocalListingPlan,
        partial: PartialLocalListing,
        changed: Vec<Entry>,
        field_plan: FieldMaxPlan,
        mut fm: FieldMax,
    ) -> bool {
        use std::cmp::Ordering as Cmp;
        if !matches!(
            plan.options.file_mode.as_str(),
            "Name" | "Extension" | "Size" | "Modified" | "Attributes"
        ) || !matches!(
            plan.view.group_mode.as_str(),
            "None" | "Extension" | "Category" | "Size" | "Time"
        ) || changed.len().saturating_add(partial.removed.len()) > 16
        {
            return false;
        }
        let pane = &self.panes[index];
        let old_len = pane.entries.len();
        if plan.view.group_mode == "None" && !pane.view.rows.is_identity(old_len) {
            return false;
        }
        let ordinary = |entry: &Entry| {
            !entry.is_dir
                && !entry.drive
                && entry.attributes & 0x400 == 0
                && !entry
                    .path
                    .extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case("ndr"))
        };
        if changed
            .iter()
            .any(|e| !ordinary(e) || e.path.parent() != Some(pane.path.as_path()))
        {
            return false;
        }
        let deleting: HashSet<PathBuf> = partial
            .removed
            .iter()
            .map(|name| pane.path.join(name))
            .collect();
        let adding: HashMap<&Path, usize> = changed
            .iter()
            .enumerate()
            .map(|(i, e)| (e.path.as_path(), i))
            .collect();
        if deleting.len() != partial.removed.len()
            || adding.len() != changed.len()
            || deleting.iter().any(|p| adding.contains_key(p.as_path()))
        {
            return false;
        }
        let mut removed = Vec::new();
        let mut replaces = vec![None; changed.len()];
        let mut deleted_count = 0;
        for (row, entry) in pane.entries.iter().enumerate() {
            let add = adding.get(entry.path.as_path()).copied();
            let del = deleting.contains(&entry.path);
            if add.is_none() && !del {
                continue;
            }
            if !ordinary(entry) {
                return false;
            }
            if let Some(i) = add {
                if replaces[i].replace(row).is_some() {
                    return false;
                }
            }
            if del {
                deleted_count += 1;
            }
            removed.push(row);
        }
        if deleted_count != deleting.len()
            || !partial.structural && replaces.iter().any(Option::is_none)
        {
            return false;
        }
        // Sort only the small patch; compare insertion points using the
        // exact comparator already used by the full ordered sort.
        let group_cmp = |a: &Entry, b: &Entry| {
            if plan.view.group_mode == "None" {
                Cmp::Equal
            } else {
                let a =
                    ndr::listing::group_key_cow(a, &plan.view.group_mode, &plan.view.category_mode);
                let b =
                    ndr::listing::group_key_cow(b, &plan.view.group_mode, &plan.view.category_mode);
                ndr::listing::compare_group_keys(&a, &b, plan.group_descending)
            }
        };
        let cmp = |a: &Entry, b: &Entry| {
            group_cmp(a, b).then_with(|| ndr::listing::compare_ordered_files(a, b, &plan.options))
        };
        let mut order: Vec<usize> = (0..changed.len()).collect();
        order.sort_by(|&a, &b| cmp(&changed[a], &changed[b]));
        if order
            .windows(2)
            .any(|w| cmp(&changed[w[0]], &changed[w[1]]) == Cmp::Equal)
        {
            return false;
        }
        let compare = |a: &Entry, b: &Entry| {
            if a.drive {
                Cmp::Greater
            } else if a.is_parent() {
                Cmp::Less
            } else if a.is_dir {
                group_cmp(a, b).then(Cmp::Less)
            } else {
                cmp(a, b)
            }
        };
        let mut inserts = Vec::with_capacity(changed.len());
        for (offset, &source) in order.iter().enumerate() {
            let new = &changed[source];
            let pos = pane
                .entries
                .partition_point(|e| compare(e, new) == Cmp::Less);
            let mut at = pos;
            while at < old_len && compare(&pane.entries[at], new) == Cmp::Equal {
                // Received-order ties cannot be inferred from a patch.
                if removed.binary_search(&at).is_err() {
                    return false;
                }
                at += 1;
            }
            let target = pos - removed.partition_point(|&i| i < pos) + offset;
            inserts.push((target, source));
        }
        // Measure edited cells first. If the last known maximum disappears,
        // remeasure just that column using the existing display cache.
        const FIELDS: [usize; 5] = [0, 1, 3, 4, 6];
        let mut texts = Vec::with_capacity((removed.len() + changed.len()) * 5);
        fn row_texts(entry: &Entry, cells: super::cell_rows::CellRowRef<'_>) -> [String; 5] {
            [
                cells[0].to_string(),
                cells[1].to_string(),
                if entry.size == 0 {
                    String::new()
                } else {
                    cells[3].to_string()
                },
                cells[4].replace(ndr::listing::LIST_DATE_TIME_GAP, "  "),
                cells[6].to_string(),
            ]
        }
        for &row in &removed {
            texts.extend(row_texts(&pane.entries[row], pane.view.cells.row(row)));
        }
        for (entry, cells) in changed.iter().zip(partial.view.cells.iter()) {
            texts.extend(row_texts(entry, cells));
        }
        let Some(widths) = self.gdi_list_widths(&texts) else {
            return false;
        };
        if widths.len() != texts.len() {
            return false;
        }
        let (old_widths, new_widths) = widths.split_at(removed.len() * 5);
        let mut new_max = [0f32; 5];
        for w in new_widths.chunks_exact(5) {
            for f in 0..5 {
                new_max[f] = new_max[f].max(w[f]);
            }
        }
        if fm.name_sum > 16_000_000.0 || fm.ext_sum > 16_000_000.0 {
            return false;
        }
        let mut remeasured = [false; 7];
        for (&row, w) in removed.iter().zip(old_widths.chunks_exact(5)) {
            for (j, &field) in FIELDS.iter().enumerate() {
                if !remeasured[field]
                    && w[j] > 0.0
                    && w[j] >= fm.max[field]
                    && new_max[j] < fm.max[field]
                {
                    let eligible = |i: usize, e: &Entry| {
                        removed.binary_search(&i).is_err()
                            && !e.drive
                            && (field != 1 || !e.is_dir)
                            && (field != 3 || (!e.is_dir && e.size > 0))
                    };
                    // Distinct numbered filenames often have the same
                    // maximum GDI width. Prove a surviving width using
                    // a bounded sample, not text identity alone.
                    let max = fm.max[field];
                    let mut candidates = Vec::new();
                    if field == 3 {
                        candidates.extend(field_plan.size_labels(&pane.entries));
                    }
                    let text = pane.view.cells.cell(row, field);
                    let sample = row.saturating_sub(32)..row.saturating_add(33).min(old_len);
                    for i in sample
                        .chain(0..old_len.min(32))
                        .chain(old_len.saturating_sub(32)..old_len)
                    {
                        if !eligible(i, &pane.entries[i]) {
                            continue;
                        }
                        let candidate = pane.view.cells.cell(i, field);
                        if candidate.len() == text.len() {
                            let candidate = if field == 4 {
                                candidate.replace(ndr::listing::LIST_DATE_TIME_GAP, "  ")
                            } else {
                                candidate.to_string()
                            };
                            if !candidates.contains(&candidate) {
                                candidates.push(candidate);
                            }
                        }
                    }
                    let measured = self
                        .gdi_list_widths(&candidates)
                        .is_some_and(|values| values.contains(&max));
                    let remains =
                        measured
                            || pane.entries.iter().enumerate().any(|(i, e)| {
                                eligible(i, e) && pane.view.cells.cell(i, field) == text
                            });
                    if !remains {
                        // A unique widest description/extension may depend
                        // on the Windows file associations and font. Do not
                        // require another equal-width cell to exist. Bound
                        // the synchronous work; larger lists keep the safe
                        // worker refresh path. Match measure_field_block's
                        // eligibility and date-gap rules exactly.
                        if old_len > FIELD_MEASURE_ROWS {
                            return false;
                        }
                        let mut distinct = HashSet::<&str>::new();
                        for (i, e) in pane.entries.iter().enumerate() {
                            if eligible(i, e) {
                                distinct.insert(pane.view.cells.cell(i, field).as_ref());
                            }
                        }
                        let mut texts: Vec<std::borrow::Cow<'_, str>> = distinct
                            .into_iter()
                            .map(|s| {
                                if field == 4 && s.contains(ndr::listing::LIST_DATE_TIME_GAP) {
                                    std::borrow::Cow::Owned(
                                        s.replace(ndr::listing::LIST_DATE_TIME_GAP, "  "),
                                    )
                                } else {
                                    std::borrow::Cow::Borrowed(s)
                                }
                            })
                            .collect();
                        if field == 3 {
                            texts.extend(
                                field_plan
                                    .size_labels(&pane.entries)
                                    .into_iter()
                                    .map(std::borrow::Cow::Owned),
                            );
                        }
                        let Some(measured) = self.gdi_list_widths(&texts) else {
                            return false;
                        };
                        if measured.len() != texts.len() {
                            return false;
                        }
                        fm.max[field] = measured.into_iter().fold(new_max[j], f32::max);
                        remeasured[field] = true;
                    }
                }
            }
            fm.name_sum -= w[0];
            let Some(items) = fm.items.checked_sub(1) else {
                return false;
            };
            fm.items = items;
            if w[1] > 0.0 {
                let Some(count) = fm.ext_count.checked_sub(1) else {
                    return false;
                };
                fm.ext_count = count;
                fm.ext_sum -= w[1];
            }
        }
        for w in new_widths.chunks_exact(5) {
            fm.name_sum += w[0];
            fm.items += 1;
            if w[1] > 0.0 {
                fm.ext_sum += w[1];
                fm.ext_count += 1;
            }
        }
        if fm.name_sum < 0.0
            || fm.ext_sum < 0.0
            || fm.name_sum > 16_000_000.0
            || fm.ext_sum > 16_000_000.0
        {
            return false;
        }
        fm.ext_average = if fm.ext_count == 0 {
            0.0
        } else {
            (fm.ext_sum / fm.ext_count as f32).floor()
        };
        for (j, &field) in FIELDS.iter().enumerate() {
            fm.max[field] = fm.max[field].max(new_max[j]);
        }
        // Remap marked/cursor/top row indices once, keeping unchanged rows
        // and the existing allocated display strings. Only removed paths
        // lose their marks; an upsert at the same path retains them.
        let replacement: HashMap<usize, usize> = inserts
            .iter()
            .filter_map(|&(target, i)| replaces[i].map(|row| (row, target)))
            .collect();
        let remap = |old: usize| -> Option<usize> {
            if old >= old_len {
                return None;
            }
            if removed.binary_search(&old).is_ok() {
                return replacement.get(&old).copied();
            }
            let mut row = old - removed.partition_point(|&i| i < old);
            for &(target, _) in &inserts {
                if target <= row {
                    row += 1;
                } else {
                    break;
                }
            }
            Some(row)
        };
        let final_len = old_len - removed.len() + changed.len();
        let clamp = |n: usize| n.min(final_len.saturating_sub(1));
        let selected = pane.selected.iter().filter_map(|&i| remap(i)).collect();
        let cursor = remap(pane.cursor).unwrap_or_else(|| clamp(pane.cursor));
        let anchor = remap(pane.anchor).unwrap_or(cursor);
        let shift_anchor = pane.shift_anchor.and_then(remap);
        let top = remap(pane.page.top).unwrap_or_else(|| clamp(pane.page.top));
        let typed_cursor = self.typed_search[index].cursor.and_then(remap);
        let inserted_count = changed.len() - replacement.len();
        // When every edited file keeps its exact row and spelling,
        // extension counts and first-spelling order cannot change. Only
        // its bytes change; preserve the existing summary allocation.
        let unchanged_summary_bytes = (deleted_count == 0
            && inserted_count == 0
            && inserts.iter().all(|&(target, i)| {
                replaces[i] == Some(target) && pane.entries[target].name == changed[i].name
            }))
        .then(|| {
            let mut bytes = pane.summary.as_ref()?.bytes;
            for &(target, i) in &inserts {
                bytes = bytes
                    .checked_sub(pane.entries[target].size)?
                    .checked_add(changed[i].size)?;
            }
            Some(bytes)
        })
        .flatten();
        let pane = &mut self.panes[index];
        let mut additions: Vec<_> = changed
            .into_iter()
            .zip(partial.view.cells.into_rows())
            .zip(partial.view.colors)
            .map(Some)
            .collect();
        for &row in removed.iter().rev() {
            pane.entries.remove(row);
            pane.view.cells.remove(row);
            pane.view.colors.remove(row);
        }
        for (target, i) in inserts {
            let ((entry, cells), color) = additions[i].take().unwrap();
            pane.entries.insert(target, entry);
            pane.view.cells.insert(target, cells);
            pane.view.colors.insert(target, color);
        }
        // Rebuild only sparse header positions/captions, not all cells.
        pane.view.rows = plan
            .view
            .build_group_rows(&pane.entries, std::mem::take(&mut pane.view.rows), None)
            .expect("uncancellable header rebuild");
        pane.selected = selected;
        pane.cursor = cursor;
        pane.anchor = anchor;
        pane.shift_anchor = shift_anchor;
        // A live patch can insert, remove or reorder rows while a pointer
        // range is held. Its coordinates belong to the old listing, just
        // as after a full refresh or explicit sort.
        pane.range_drag = None;
        pane.adjust = Some((top, false));
        pane.reveal = false;
        pane.cut_marks.retain(|p| !deleting.contains(p));
        self.typed_search[index].cursor = typed_cursor;
        if let (Some(bytes), Some(summary)) = (unchanged_summary_bytes, pane.summary.as_mut()) {
            summary.bytes = bytes;
        } else {
            pane.summary = Some(super::main_window::summarize(&pane.entries));
        }
        pane.thumb_content_revision = pane.thumb_content_revision.wrapping_add(1);
        pane.prepared_field_max = Some((pane.thumb_content_revision, field_plan, fm));
        pane.local_snapshot = Some(DisplayedSnapshot {
            revision,
            content_revision: pane.thumb_content_revision,
            plan,
            day: partial.day,
        });
        pane.loading = false;
        pane.error = None;
        pane.auth_prompted = false;
        self.smoke_partial_lists += 1;
        self.smoke_partial_rows += (inserted_count + deleted_count + replacement.len()) as u64;
        self.smoke_structural_lists += 1;
        self.smoke_inserted_rows += inserted_count as u64;
        self.smoke_removed_rows += deleted_count as u64;
        true
    }

    pub(super) fn apply_partial_listing_inner(&mut self, listing: Listing) -> bool {
        let index = listing.pane;
        let (Some(partial), Some(revision), Ok(changed)) =
            (listing.partial, listing.cache_revision, listing.result)
        else {
            return false;
        };
        let plan = LocalListingPlan::capture(self, index);
        if partial.plan != plan || self.pending_focus[index].is_some() {
            return false;
        }
        // An unchanged snapshot is safe for every sort/group/filter. For
        // actual edits retain the existing proven subset of partial modes.
        if (!changed.is_empty() || partial.structural || !partial.removed.is_empty())
            && !plan.supports_partial()
        {
            return false;
        }
        let pane = &self.panes[index];
        let Some(snapshot) = &pane.local_snapshot else {
            return false;
        };
        if snapshot.revision != partial.base
            || snapshot.content_revision != pane.thumb_content_revision
            || snapshot.plan != plan
            || snapshot.day != partial.day
            || partial.day != chrono::Local::now().date_naive()
            || pane.listed.as_deref() != Some(location_key(pane).as_str())
            || pane.vault.is_some()
            || pane.archive.is_some()
            || pane.remote.is_some()
            || pane.descriptions != listing.descriptions
            || pane.drive_infos != listing.drive_infos
            || !pane.drive_infos.is_empty()
            || pane.entries.len() != pane.view.cells.len()
            || pane.entries.len() != pane.view.colors.len()
            || changed.len() != partial.view.cells.len()
            || changed.len() != partial.view.colors.len()
        {
            return false;
        }
        let same_entry = |a: &Entry, b: &Entry| {
            a.path == b.path
                && a.name == b.name
                && a.is_dir == b.is_dir
                && a.size == b.size
                && a.modified == b.modified
                && a.attributes == b.attributes
                && a.hidden == b.hidden
                && a.drive == b.drive
        };
        let parent = pane.entries.first().filter(|e| e.is_parent());
        match (parent, partial.parent.as_ref()) {
            (Some(a), Some(b)) if same_entry(a, b) => {}
            (None, None) => {}
            _ => return false,
        }
        let Some((field_revision, field_plan, mut fm)) = pane.prepared_field_max.clone() else {
            return false;
        };
        if field_revision != pane.thumb_content_revision || field_plan != plan.field {
            return false;
        }
        let Some(summary) = pane.summary.as_ref() else {
            return false;
        };
        if summary.bytes == u64::MAX {
            return false;
        }
        // Size/month groups can change order even under Name sorting.
        if partial.structural
            || !changed.is_empty()
                && (matches!(plan.options.file_mode.as_str(), "Size" | "Modified")
                    || matches!(plan.view.group_mode.as_str(), "Size" | "Time"))
        {
            return self
                .apply_structural_listing(index, revision, plan, partial, changed, field_plan, fm);
        }
        if !partial.removed.is_empty() {
            return false;
        }
        let mut bytes = summary.bytes;
        if changed.is_empty() {
            let pane = &mut self.panes[index];
            pane.local_snapshot = Some(DisplayedSnapshot {
                revision,
                content_revision: pane.thumb_content_revision,
                plan,
                day: partial.day,
            });
            pane.loading = false;
            pane.error = None;
            pane.auth_prompted = false;
            self.smoke_partial_lists += 1;
            return true;
        }
        let lookup: HashMap<&Path, usize> = changed
            .iter()
            .enumerate()
            .map(|(i, e)| (e.path.as_path(), i))
            .collect();
        if lookup.len() != changed.len() {
            return false;
        }
        let mut positions = vec![usize::MAX; changed.len()];
        let mut widths = Vec::with_capacity(changed.len() * 4);
        // At most 128 names: one pass over the old list, no cloned paths.
        for (row, old) in pane.entries.iter().enumerate() {
            let Some(&i) = lookup.get(old.path.as_path()) else {
                continue;
            };
            let new = &changed[i];
            if positions[i] != usize::MAX
                || old.name != new.name
                || old.is_dir
                || new.is_dir
                || old.drive
                || new.drive
                || old.attributes != new.attributes
                || old.hidden != new.hidden
                || old
                    .path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("ndr"))
                || ndr::listing::group_key_cow(old, &plan.view.group_mode, &plan.view.category_mode)
                    != ndr::listing::group_key_cow(
                        new,
                        &plan.view.group_mode,
                        &plan.view.category_mode,
                    )
            {
                return false;
            }
            let before = pane.view.cells.row(row);
            let after = partial.view.cells.row(i);
            if [0, 1, 2, 5, 6].iter().any(|&c| before[c] != after[c])
                || pane.view.colors[row] != partial.view.colors[i]
            {
                return false;
            }
            let Some(total) = bytes
                .checked_sub(old.size)
                .and_then(|b| b.checked_add(new.size))
            else {
                return false;
            };
            bytes = total;
            positions[i] = row;
        }
        if positions.contains(&usize::MAX) {
            return false;
        }
        for (i, &row) in positions.iter().enumerate() {
            let before = pane.view.cells.row(row);
            let after = partial.view.cells.row(i);
            widths.push(if pane.entries[row].size == 0 {
                String::new()
            } else {
                before[3].to_string()
            });
            widths.push(if changed[i].size == 0 {
                String::new()
            } else {
                after[3].to_string()
            });
            widths.push(before[4].replace(ndr::listing::LIST_DATE_TIME_GAP, "  "));
            widths.push(after[4].replace(ndr::listing::LIST_DATE_TIME_GAP, "  "));
        }
        let Some(measured) = self.gdi_list_widths(&widths) else {
            return false;
        };
        // A new maximum can be raised locally. Removing any old maximum
        // requires an exact rescan, even if another equal maximum may exist.
        for pair in measured.chunks_exact(4) {
            for (field, old, new) in [(3, pair[0], pair[1]), (4, pair[2], pair[3])] {
                if old >= fm.max[field] && new < old {
                    return false;
                }
                fm.max[field] = fm.max[field].max(new);
            }
        }
        let pane = &mut self.panes[index];
        let count = changed.len();
        for ((row, entry), cells) in positions
            .into_iter()
            .zip(changed)
            .zip(partial.view.cells.into_rows())
        {
            pane.entries[row] = entry;
            for col in [3, 4] {
                if pane.view.cells.cell(row, col) != &cells[col] {
                    pane.view.cells.set(row, col, cells[col].clone());
                }
            }
        }
        pane.summary.as_mut().unwrap().bytes = bytes;
        pane.thumb_content_revision = pane.thumb_content_revision.wrapping_add(1);
        pane.prepared_field_max = Some((pane.thumb_content_revision, field_plan, fm));
        pane.local_snapshot = Some(DisplayedSnapshot {
            revision,
            content_revision: pane.thumb_content_revision,
            plan,
            day: partial.day,
        });
        pane.loading = false;
        pane.error = None;
        pane.auth_prompted = false;
        self.smoke_partial_lists += 1;
        self.smoke_partial_rows += count as u64;
        true
    }
}

#[test]
fn batch5282_borrowed_pane_keys_match_owned_keys_at_all_boundaries() {
    let long = "LongCustom".repeat(30);
    for index in [0, 1, 2] {
        for name in [
            "",
            "SortMode",
            "ShowFolderTree",
            "AutoFolderSize",
            "\u{d55c}\u{ae00}",
            long.as_str(),
        ] {
            let expected = App::side_key(index, name);
            App::with_side_key(index, name, |key| assert_eq!(key, expected));
        }
        for len in 85..=100 {
            let name = "x".repeat(len);
            App::with_side_key(index, &name, |key| {
                assert_eq!(key, App::side_key(index, &name))
            });
        }
    }
}
