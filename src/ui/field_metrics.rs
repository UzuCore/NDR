//! Shared file-list font measurement and column geometry for worker and UI paths.
use super::*;
use std::borrow::Borrow;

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
    pub(super) fn size_labels(&self, entries: &[impl Borrow<Entry>]) -> Vec<String> {
        let mut labels = vec![self.size_header.clone()];
        if self.auto
            && entries.iter().any(|e| {
                let e = e.borrow();
                e.is_dir && !e.drive && !e.is_parent()
            })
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
    pub(super) fn measure(
        &self,
        entries: &[impl Borrow<Entry>],
        view: &PaneView,
        cancel: &AtomicBool,
    ) -> Option<FieldMax> {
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
pub(super) const FIELD_MEASURE_ROWS: usize = 16_384;
fn measure_field_cells(
    entries: &[impl Borrow<Entry>],
    view: &PaneView,
    measure: impl FnMut(&[&str]) -> Option<Vec<f32>>,
    cancel: Option<&AtomicBool>,
) -> Option<FieldMax> {
    measure_field_cells_impl(entries, view, measure, cancel, true, true)
}

pub(super) fn measure_field_cells_impl(
    entries: &[impl Borrow<Entry>],
    view: &PaneView,
    mut measure: impl FnMut(&[&str]) -> Option<Vec<f32>>,
    cancel: Option<&AtomicBool>,
    uniform: bool,
    projected_uniform: bool,
) -> Option<FieldMax> {
    let mut fm = FieldMax::default();
    // Bound temporary name pointers, distinct text tables and the width
    // result to a small block even when every description/date is unique.
    // Accumulate directly into the same FieldMax across blocks; summing
    // block totals would change the original floating-point row order.
    let count = entries.len().min(view.cells.len());
    for offset in (0..count).step_by(FIELD_MEASURE_ROWS) {
        let end = (offset + FIELD_MEASURE_ROWS).min(count);
        let block = &entries[offset..end];
        if uniform && projected_uniform && view.is_projected() {
            if let Some(proof) = view.uniform_projected_fields(block, cancel) {
                measure_uniform_field_block(
                    block,
                    block.iter().map(|entry| {
                        let name = &entry.borrow().name;
                        &name[..name.len() - proof.name_suffix]
                    }),
                    proof.metadata(),
                    &mut measure,
                    cancel,
                    &mut fm,
                )?;
                continue;
            }
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return None;
            }
        }
        let projected_block;
        let (cells, range) = if view.is_projected() {
            projected_block = view.measurement_block(&entries[offset..end], cancel)?;
            (&projected_block.cells, 0..end - offset)
        } else {
            (&view.cells, offset..end)
        };
        if uniform && let Some(cells) = cells.uniform_field_cells(range.clone()) {
            measure_uniform_field_block(
                &entries[offset..end],
                cells.names.iter().map(|name| name.as_ref()),
                cells.metadata,
                &mut measure,
                cancel,
                &mut fm,
            )?;
            continue;
        }
        measure_field_block(
            &entries[offset..end],
            cells.range(range),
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
/// Common directories contain thousands of files of the same extension,
/// size and modified date. The compressed columns already prove equality;
/// skip repeated per-row hash lookups and run cursor traversal. Preserve
/// the exact original floating-point name and extension summation order.
fn measure_uniform_field_block<'a>(
    entries: &[impl Borrow<Entry>],
    names: impl Iterator<Item = &'a str>,
    metadata: [&'a str; 4],
    measure: &mut impl FnMut(&[&str]) -> Option<Vec<f32>>,
    cancel: Option<&AtomicBool>,
    fm: &mut FieldMax,
) -> Option<()> {
    let mut texts = Vec::with_capacity(entries.len() + 4);
    let mut files = 0;
    let mut needs_size = false;
    for (row, (entry, name)) in entries.iter().zip(names).enumerate() {
        let entry = entry.borrow();
        if row % 256 == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return None;
        }
        if entry.drive {
            continue;
        }
        texts.push(name);
        if !entry.is_dir {
            files += 1;
            needs_size |= entry.size > 0;
        }
    }
    let count = texts.len();
    let [extension, size, date, description] = metadata;
    let date = if date.contains(ndr::listing::LIST_DATE_TIME_GAP) {
        std::borrow::Cow::Owned(date.replace(ndr::listing::LIST_DATE_TIME_GAP, "  "))
    } else {
        std::borrow::Cow::Borrowed(date)
    };
    let mut fields = [None; 4];
    for (slot, (needed, text)) in [
        (files > 0, extension),
        (needs_size, size),
        (count > 0, date.as_ref()),
        (count > 0, description),
    ]
    .into_iter()
    .enumerate()
    {
        if needed {
            fields[slot] = Some(texts.len());
            texts.push(text);
        }
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return None;
    }
    let widths = measure(&texts)?;
    if widths.len() != texts.len() {
        return None;
    }
    for &width in &widths[..count] {
        fm.max[0] = fm.max[0].max(width);
        fm.name_sum += width;
        fm.items += 1;
    }
    for (field, slot) in [1, 3, 4, 6].into_iter().zip(fields) {
        if let Some(slot) = slot {
            let width = widths[slot];
            fm.max[field] = fm.max[field].max(width);
            if field == 1 && width > 0.0 {
                for _ in 0..files {
                    fm.ext_sum += width;
                }
                fm.ext_count += files;
            }
        }
    }
    Some(())
}

fn measure_field_block<'a>(
    entries: &[impl Borrow<Entry>],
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
        let entry = entry.borrow();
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

#[cfg(test)]
fn field_test_fixture(count: usize, kind: &str) -> (Vec<Entry>, PaneView) {
    let mut entries = Vec::with_capacity(count);
    let mut view = PaneView::default();
    view.cells.reset_for_build(count, true);
    let mut writer = view.cells.writer();
    let constant: [Arc<str>; 7] = [
        Arc::from(""),
        Arc::from("txt"),
        Arc::from("File"),
        Arc::from("1,024"),
        Arc::from(format!(
            "2026-12-13{}17:00",
            ndr::listing::LIST_DATE_TIME_GAP
        )),
        Arc::from("A"),
        Arc::from("note"),
    ];
    for i in 0..count {
        let mut entry = Entry::parent_item(PathBuf::from(format!("file-{i:07}.txt")), None);
        entry.name = format!("file-{i:07}.txt");
        entry.drive = kind == "roles" && i % 97 == 0;
        entry.is_dir = kind == "roles" && i % 13 == 0;
        entry.size = if kind == "roles" && i % 9 == 0 {
            0
        } else {
            1024
        };
        let mut row = constant.clone();
        row[0] = Arc::from(entry.name.as_str());
        if kind == "mixed" && i >= count / 2 {
            row[1] = Arc::from(if i % 3 == 0 { "png" } else { "log" });
            row[3] = Arc::from(format!("{}", i));
        }
        if kind == "unique" {
            row[4] = Arc::from(format!(
                "date-{i:07}{}time",
                ndr::listing::LIST_DATE_TIME_GAP
            ));
        }
        if kind == "unicode" {
            row[0] = Arc::from(format!("\u{d55c}\u{ae00}-{i:07}.txt"));
        }
        if kind == "empty" {
            for field in [1, 3, 4, 6] {
                row[field] = Arc::from("");
            }
        }
        entries.push(entry);
        writer.push(row);
    }
    (entries, view)
}

#[test]
fn uniform_compressed_field_blocks_match_general_path_and_cancellation() {
    let count = FIELD_MEASURE_ROWS * 2 + 19;
    for kind in ["uniform", "roles", "mixed", "unique", "unicode", "empty"] {
        let (entries, view) = field_test_fixture(count, kind);
        assert_eq!(
            view.cells
                .uniform_field_cells(0..FIELD_MEASURE_ROWS)
                .is_some(),
            // A later high-cardinality run converts the whole column to
            // dense/indexed storage, so mixed inputs use the general path.
            matches!(kind, "uniform" | "roles" | "unicode" | "empty"),
            "{kind}"
        );
        let width = |texts: &[&str]| {
            Some(
                texts
                    .iter()
                    .map(|s| {
                        s.chars()
                            .fold(0.0f32, |acc, c| acc + (c as u32 % 19) as f32 * 0.17)
                    })
                    .collect(),
            )
        };
        assert_eq!(
            measure_field_cells_impl(&entries, &view, width, None, true, true),
            measure_field_cells_impl(&entries, &view, width, None, false, true),
            "{kind}"
        );
        let cancelled = AtomicBool::new(false);
        let mut calls = 0;
        assert!(
            measure_field_cells(
                &entries,
                &view,
                |texts| {
                    calls += 1;
                    cancelled.store(true, Ordering::Relaxed);
                    width(texts)
                },
                Some(&cancelled)
            )
            .is_none()
        );
        assert_eq!(calls, 1);
        assert!(measure_field_cells(&entries, &view, |_| None, None).is_none());
    }
}

#[test]
#[ignore = "explicit actual GDI field metrics A/B"]
fn uniform_field_metrics_actual_gdi_ab() {
    for kind in ["uniform", "roles", "mixed", "unique", "unicode"] {
        let (entries, view) = field_test_fixture(200_000, kind);
        let measure = |texts: &[&str]| {
            native::gdi_text_widths("Tahoma", 16, 0, texts)
                .map(|widths| widths.into_iter().map(|w| w as f32).collect())
        };
        let mut times = [Vec::new(), Vec::new()];
        let mut reference = None;
        for round in 0..7 {
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = Instant::now();
                let fm = measure_field_cells_impl(&entries, &view, measure, None, mode == 1, true)
                    .unwrap();
                let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                if round > 0 {
                    times[mode].push(elapsed);
                }
                if let Some(old) = reference {
                    assert_eq!(fm, old, "{kind}");
                } else {
                    reference = Some(fm);
                }
            }
        }
        times.iter_mut().for_each(|v| v.sort_by(f64::total_cmp));
        let (old, new) = (times[0][3], times[1][3]);
        println!(
            "FIELD_UNIFORM_AB {kind} old_ms={old:.3} new_ms={new:.3} improvement_pct={:.2}",
            100.0 * (old - new) / old
        );
    }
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
                self.list_font_name.as_deref(),
                ui.ctx().pixels_per_point().to_bits(),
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
            let first = pane
                .entries
                .first()
                .filter(|_| pane.view.cells.len() > 0)
                .map(|e| pane.view.display_row(0, e));
            (
                pane.generation,
                pane.thumb_content_revision,
                pane.entries.len(),
                pane.view.cells.len(),
                first.as_ref().map(|c| c.refs()[0].as_ref()),
                &plan,
                self.list_font_name.as_deref(),
                ui.ctx().pixels_per_point().to_bits(),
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
}
