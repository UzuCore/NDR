//! Structured export preview and asynchronous atomic save.
use super::combo_focus::ComboRowUi as _;
use super::dialog_focus::ButtonUi as _;
use super::grid::{self, Column, GridState, GridView};
use super::original_dialogs::{DialogKind, DialogResult};
use super::*;
use ndr::list_export::{self as export, Columns, ExportRow, Field, Format};
use ndr::msgbox::{MB_ICONEXCLAMATION, MB_OK};
use std::collections::BTreeMap;
use std::sync::{Arc, mpsc};

pub(super) struct ListExportForm {
    pub rows: Arc<Vec<ExportRow>>,
    pub columns: Columns,
    pub format: Format,
    pub grid: GridState,
    // Sparse edits preserve the original preview's edit capability without
    // changing any files or building a full duplicated matrix of strings.
    pub edits: BTreeMap<(usize, Field), String>,
    edit_row: Option<usize>,
    edit_field: Field,
    sorted_field: Option<Field>,
    pub saving: Option<mpsc::Receiver<Result<(), String>>>,
}

impl ListExportForm {
    pub(super) fn new(rows: Vec<ExportRow>) -> Self {
        let grid = GridState::new(rows.len());
        Self {
            rows: Arc::new(rows),
            columns: Columns::default(),
            format: Format::Csv,
            grid,
            edits: BTreeMap::new(),
            edit_row: None,
            edit_field: Field::Name,
            sorted_field: None,
            saving: None,
        }
    }
    pub(super) fn cell(&self, row: usize, field: Field) -> String {
        cell(&self.rows, &self.columns, &self.edits, row, field)
    }
    pub(super) fn columns_changed(&mut self) {
        self.grid.sort = self.sorted_field.and_then(|field| {
            self.columns
                .fields()
                .iter()
                .position(|f| *f == field)
                .zip(self.grid.sort.map(|(_, descending)| descending))
        });
        if self.grid.sort.is_none() && self.sorted_field.take().is_some() {
            for (row, slot) in self.grid.order.iter_mut().enumerate() {
                *slot = row;
            }
        } else {
            self.resort_current();
        }
        if !self.edit_field.enabled(&self.columns) {
            self.edit_field = Field::Name;
        }
    }
    fn resort_current(&mut self) {
        if let Some((column, descending)) = self.grid.sort {
            self.grid.sort = Some((column, !descending));
            self.sort_preview(column);
        }
    }
    pub(super) fn sort_preview(&mut self, column: usize) {
        let fields = self.columns.fields();
        let Some(&field) = fields.get(column) else {
            return;
        };
        let rows = &self.rows;
        let columns = self.columns;
        let edits = &self.edits;
        // Cache each comparison key once per header click; do not format
        // names/timestamps O(n log n) times or on each frame.
        if field == Field::Size {
            let keys: Vec<_> = (0..rows.len())
                .map(|i| {
                    edits.get(&(i, field)).map_or(Some(rows[i].size), |s| {
                        s.replace(',', "").parse::<u64>().ok()
                    })
                })
                .collect();
            self.grid.toggle_sort(column, |a, b| keys[a].cmp(&keys[b]));
        } else {
            let keys: Vec<_> = (0..rows.len())
                .map(|i| cell(rows, &columns, edits, i, field).to_lowercase())
                .collect();
            self.grid.toggle_sort(column, |a, b| keys[a].cmp(&keys[b]));
        }
        self.sorted_field = Some(field);
    }
}

fn cell(
    rows: &[ExportRow],
    columns: &Columns,
    edits: &BTreeMap<(usize, Field), String>,
    row: usize,
    field: Field,
) -> String {
    edits
        .get(&(row, field))
        .cloned()
        .unwrap_or_else(|| field.value(&rows[row], columns))
}
fn text(language: &compat::Language, key: &str, fallback: &str) -> String {
    language.text(&format!("formSaveList.{key}"), fallback)
}
fn field_caption(language: &compat::Language, field: Field) -> String {
    // East Asian catalogs use trailing (&X), unlike inline &X in
    // Latin-language captions. Neither belongs in a data column header.
    let key = format!("formSaveList.{}", field.caption_key());
    let raw = language.raw(&key).unwrap_or_else(|| field.english().into());
    let trimmed = raw.trim_end();
    if let Some((prefix, suffix)) = trimmed.rsplit_once("(&") {
        if suffix.ends_with(')') && suffix[..suffix.len() - 1].chars().count() == 1 {
            return ndr::msgbox::display_caption(prefix.trim_end()).0;
        }
    }
    ndr::msgbox::display_caption(&raw).0
}
fn headers(fields: &[Field], language: &compat::Language) -> Vec<String> {
    fields
        .iter()
        .map(|&field| field_caption(language, field))
        .collect()
}

fn options_ui(
    ui: &mut egui::Ui,
    form: &mut ListExportForm,
    language: &compat::Language,
    width: f32,
) {
    use super::original_dialogs::{access_checkbox, group_box};
    let format_width = if width >= 600.0 {
        164.0
    } else {
        124.0_f32.min(width * 0.38)
    };
    let fields_width = (width - format_width - 10.0).max(80.0);
    let columns_count = if fields_width >= 380.0 { 2 } else { 1 };
    let height = if columns_count == 2 { 124.0 } else { 212.0 };
    let (area, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    // Absolute-positioned legacy option widgets must not rewind the
    // parent's layout cursor. Isolate every option in a child UI.
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(area));
    child.set_clip_rect(child.clip_rect().intersect(area));
    let ui = &mut child;
    let at = |x, y, w, h| egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h));
    group_box(
        ui,
        at(0.0, 0.0, fields_width, height),
        &text(language, "GroupBox.gbColumns", "Fields to export"),
    );
    group_box(
        ui,
        at(fields_width + 10.0, 0.0, format_width, height),
        &text(language, "RadioGroup.rgFormat", "Export format"),
    );
    let option_width = (fields_width - 20.0) / columns_count as f32;
    let option = |index: usize| {
        at(
            10.0 + (index % columns_count) as f32 * option_width,
            22.0 + (index / columns_count) as f32 * 23.0,
            option_width - 3.0,
            21.0,
        )
    };
    let raw = |key, fallback: &str| {
        language
            .raw(&format!("formSaveList.{key}"))
            .unwrap_or_else(|| fallback.into())
    };
    ui.scope(|ui| {
        ui.disable();
        access_checkbox(
            ui,
            option(0),
            &mut true,
            &raw("Caption.chkFileName", "Filename"),
        );
    });
    let before = form.columns;
    let c = &mut form.columns;
    for (index, value, key, fallback) in [
        (1, &mut c.extension, "Caption.chkExtension", "&Extension"),
        (2, &mut c.size, "Caption.chkFileSize", "&Size"),
        (4, &mut c.date, "Caption.chkDate", "&Date"),
        (5, &mut c.time, "Caption.chkTime", "&Time"),
        (6, &mut c.attributes, "Caption.chkAttributes", "&Attributes"),
        (7, &mut c.description, "Caption.chkDescription", "Comme&nt"),
    ] {
        access_checkbox(ui, option(index), value, &raw(key, fallback));
    }
    ui.scope(|ui| {
        if !c.size {
            ui.disable();
        }
        access_checkbox(
            ui,
            option(3),
            &mut c.size_comma,
            &raw("Caption.chkSizeComma", "&Group digits"),
        );
    });
    if before != form.columns {
        form.columns_changed();
    }
    for (index, format) in Format::ALL.into_iter().enumerate() {
        let rect = at(
            fields_width + 20.0,
            22.0 + index as f32 * 29.0,
            format_width - 20.0,
            24.0,
        );
        if super::form_widgets::mnemonic_option(
            ui,
            rect,
            format.label(),
            form.format == format,
            true,
        )
        .0
        .clicked()
        {
            form.format = format;
        }
    }
}

fn body(
    ui: &mut egui::Ui,
    form: &mut ListExportForm,
    language: &compat::Language,
    width: f32,
    table_height: f32,
) {
    options_ui(ui, form, language, width);
    let fields = form.columns.fields();
    let names = headers(&fields, language);
    ui.add_space(10.0);
    let mut edit = None;
    ui.horizontal(|ui| {
        ui.strong(text(language, "GroupBox.gbPreview", "Contents to export"));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let caption = text(language, "Caption.btnEdit", "Edit");
            if ui
                .add_enabled(
                    form.grid.cursor.is_some(),
                    super::dialog_focus::Button::new(caption),
                )
                .clicked()
            {
                edit = form.grid.cursor;
            }
            ui.label(form.rows.len().to_string());
        });
    });
    let mut columns: Vec<Column> = fields
        .iter()
        .zip(&names)
        .map(|(field, name)| match field {
            Field::Name => Column::text(name, 220.0),
            Field::Size => Column::right(name, 110.0),
            Field::Date => Column::center(name, 112.0),
            Field::Time => Column::center(name, 96.0),
            Field::Attributes => Column::center(name, 110.0),
            Field::Description => Column::text(name, 240.0),
        })
        .collect();
    let total: f32 = columns.iter().map(|c| c.width).sum();
    columns[0].width += (width - 14.0 - total).max(0.0);
    let total: f32 = columns.iter().map(|c| c.width).sum();
    let rows = &form.rows;
    let col = form.columns;
    let edits = &form.edits;
    let view = GridView {
        id: "list-export-table",
        columns: &columns,
        height: table_height,
        enabled: true,
        sortable: true,
        multi_select: true,
        keyboard: form.grid.cursor.is_some() && form.edit_row.is_none(),
        context_menu: None,
        row_color: None,
        background: None,
        cell_tooltips: true,
    };
    let events = egui::Frame::new()
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .show(ui, |ui| {
            egui::ScrollArea::horizontal()
                .id_salt("list-export-horizontal")
                .max_width(width - 2.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.set_width(total + 12.0);
                    grid::show(
                        ui,
                        &view,
                        &mut form.grid,
                        &|r, c| cell(rows, &col, edits, r, fields[c]),
                        &|_| false,
                    )
                })
                .inner
        })
        .inner;
    if let Some(c) = events.sort {
        form.sort_preview(c);
    }
    if events.copy {
        ui.ctx().copy_text(
            form.grid
                .copy_text(&columns, &|r, c| form.cell(r, fields[c]), &|_| false),
        );
    }
    if let Some(row) = events.double_clicked.or(edit) {
        form.edit_row = Some(row);
        form.edit_field = Field::Name;
    }
    if let Some(row) = form.edit_row {
        ui.add_space(5.0);
        ui.group(|ui| {
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt("list-export-edit-field")
                    .selected_text(field_caption(language, form.edit_field))
                    .show_opaque(ui, |ui| {
                        for (&field, name) in fields.iter().zip(&names) {
                            ui.combo_value(&mut form.edit_field, field, name);
                        }
                    });
                if ui
                    .dialog_button(language.text("formGetText.Caption.btnOk", "OK"))
                    .clicked()
                {
                    form.edit_row = None;
                    form.resort_current();
                }
            });
            let field = form.edit_field;
            let mut value = form.cell(row, field);
            if ui
                .add(
                    egui::TextEdit::multiline(&mut value)
                        .desired_rows(2)
                        .desired_width(f32::INFINITY),
                )
                .changed()
            {
                if value == field.value(&form.rows[row], &form.columns) {
                    form.edits.remove(&(row, field));
                } else {
                    form.edits.insert((row, field), value);
                }
                // Keep the displayed order stable during text editing; a
                // header click can sort the new values again.
            }
        });
    }
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(text(
            language,
            "Caption.lHelp",
            "Review or edit the list before you save.",
        ))
        .weak(),
    );
}

/// The preview uses the same theme-aware virtualized grid as comparison.
/// Small/high-DPI screens scroll the form body, with save/cancel reachable.
pub(super) fn list_export_ui(
    ui: &mut egui::Ui,
    form: &mut ListExportForm,
    language: &compat::Language,
) -> Option<usize> {
    let screen = ui.ctx().content_rect();
    let width = (screen.width() - 48.0).clamp(180.0, 820.0);
    let labels = [
        text(language, "Caption.btnSave", "Save"),
        text(language, "Caption.btnCancel", "Cancel"),
    ];
    if form.saving.is_some() {
        ui.set_width(width);
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(text(language, "Caption.lSaving", "Saving file list?"));
        });
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(40));
        return None;
    }
    let height = (screen.height() - 64.0).clamp(180.0, 580.0);
    let font = egui::TextStyle::Button.resolve(ui.style());
    let button_width = labels
        .iter()
        .map(|label| {
            ui.fonts_mut(|f| {
                f.layout_no_wrap(label.clone(), font.clone(), Color32::WHITE)
                    .size()
                    .x
            }) + 28.0
        })
        .fold(94.0_f32, f32::max)
        .min((width - 14.0) / 2.0);
    let button_height = labels
        .iter()
        .map(|label| {
            let job = egui::text::LayoutJob::simple(
                label.clone(),
                font.clone(),
                Color32::WHITE,
                (button_width - 16.0).max(20.0),
            );
            ui.fonts_mut(|f| f.layout_job(job).size().y) + 10.0
        })
        .fold(27.0_f32, f32::max);
    let (area, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let content = egui::Rect::from_min_max(
        area.min,
        egui::pos2(area.right(), area.bottom() - button_height - 10.0),
    );
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(content));
    child.set_clip_rect(child.clip_rect().intersect(content));
    egui::ScrollArea::vertical()
        .id_salt("list-export-form")
        .max_height(content.height())
        .min_scrolled_height(content.height())
        .auto_shrink([false, false])
        .show(&mut child, |ui| {
            ui.set_width((content.width() - 14.0).max(120.0));
            let width = ui.available_width();
            let height = (screen.height() - 350.0).clamp(132.0, 300.0);
            body(ui, form, language, width, height);
        });
    let mut choice = None;
    let footer = egui::Rect::from_min_max(
        egui::pos2(area.left(), area.bottom() - button_height),
        area.max,
    );
    let mut buttons = ui.new_child(egui::UiBuilder::new().max_rect(footer));
    for (i, label) in labels.iter().enumerate() {
        let rect = egui::Rect::from_min_size(
            egui::pos2(
                area.right() - (2 - i) as f32 * button_width - (1 - i.min(1)) as f32 * 8.0,
                footer.top(),
            ),
            egui::vec2(button_width, button_height),
        );
        let (response, pressed) = super::original_dialogs::vcl_wrapped_button(
            &mut buttons,
            rect,
            i != 0 || !form.rows.is_empty(),
            label,
        );
        if i == 0 {
            super::dialog_focus::prefer(&response);
        }
        if pressed {
            choice = Some(i);
        }
    }
    choice
}

impl App {
    pub(super) fn list_export_busy(&self) -> bool {
        self.original_dialogs
            .iter()
            .any(|d| matches!(&d.kind,DialogKind::ListExport(form) if form.saving.is_some()))
    }

    pub(super) fn poll_list_export(&mut self, ctx: &egui::Context) -> bool {
        let Some(dialog) = self.original_dialogs.last_mut() else {
            return false;
        };
        let DialogKind::ListExport(form) = &mut dialog.kind else {
            return false;
        };
        let Some(receiver) = &form.saving else {
            return false;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("Export worker exited before finishing".into())
            }
        };
        form.saving = None;
        match result {
            Ok(()) => self.answer_dialog(DialogResult::ListExport(Some(())), ctx),
            Err(error) => {
                let caption = dialog.title.clone();
                self.system_box(&caption, &error, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
            }
        }
        true
    }

    pub(super) fn submit_list_export(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.original_dialogs.last_mut() else {
            return;
        };
        let DialogKind::ListExport(form) = &mut dialog.kind else {
            return;
        };
        if form.saving.is_some() {
            return;
        }
        if form.rows.is_empty() {
            self.answer_dialog(DialogResult::ListExport(None), ctx);
            return;
        }
        let format = form.format;
        let title = dialog.title.clone();
        let Some(mut path) = (self.save_dialog)(
            &title,
            None,
            "",
            &[(format.label(), format.pattern())],
            format.extension(),
            true,
        ) else {
            // Preserve the original confirmation/mark behavior when the
            // native save dialog is cancelled.
            self.answer_dialog(DialogResult::ListExport(Some(())), ctx);
            return;
        };
        if path.extension().is_none() {
            path.set_extension(format.extension());
        }
        let fields = form.columns.fields();
        let headers = headers(&fields, &self.language_pack);
        let columns = form.columns;
        let rows = Arc::clone(&form.rows);
        let order = form.grid.order.clone();
        let edits = form.edits.clone();
        let (tx, rx) = mpsc::channel();
        let task = std::thread::Builder::new()
            .name("ndr-list-export".into())
            .spawn(move || {
                let result =
                    export::save_table(&path, format, &title, &fields, &headers, order, |r, f| {
                        cell(&rows, &columns, &edits, r, f)
                    });
                let _ = tx.send(result);
            });
        match task {
            Ok(_) => {
                form.saving = Some(rx);
                self.settings
                    .set_text("ListExportFormat", format.extension());
                self.save();
                ctx.request_repaint();
            }
            Err(error) => {
                let caption = dialog.title.clone();
                self.system_box(
                    &caption,
                    &error.to_string(),
                    MB_OK | MB_ICONEXCLAMATION,
                    |_, _, _| {},
                );
            }
        }
    }

    /// Original miSaveListClick (0x437dbc): without marks passes the items of SelectAll (with folders, without drives and ".."), otherwise the marked items,
    /// to the window. When it closes confirmed, the marks are saved as the "last selection" and cleared (CopySelection + ClearSelection). Without marks
    /// only the temporary selection is cleared (the list marks stay).
    pub(super) fn save_list_command(&mut self) {
        let i = self.active;
        let pane = &self.panes[i];
        let marked = !pane.selected.is_empty();
        let mut marks: Vec<usize> = if marked {
            pane.selected.iter().collect()
        } else {
            Vec::new()
        };
        marks.sort_unstable();
        let indices: Box<dyn Iterator<Item = usize>> = if marked {
            Box::new(marks.into_iter())
        } else {
            Box::new(0..pane.entries.len())
        };
        let rows: Vec<ExportRow> = indices
            .filter_map(|row| pane.entries.get(row))
            .filter(|e| !e.drive && !e.is_parent())
            .map(|e| {
                let size = if e.is_dir {
                    pane.folder_bytes
                        .get(e.path.as_path().as_ref())
                        .copied()
                        .unwrap_or(e.size)
                } else {
                    e.size
                };
                let description = pane
                    .descriptions
                    .get(&e.name.to_lowercase())
                    .cloned()
                    .unwrap_or_default();
                ExportRow::new(
                    &e.name,
                    e.is_dir,
                    size,
                    e.modified,
                    e.attributes,
                    description,
                )
            })
            .collect();
        let title = self
            .language_pack
            .text("formSaveList.Form.Caption", "Save File List");
        let mut form = ListExportForm::new(rows);
        form.format = Format::from_setting(self.settings.text_ref("ListExportFormat", "csv"));
        self.push_original_dialog(
            title,
            DialogKind::ListExport(Box::new(form)),
            move |app, result, _| {
                if marked && matches!(result, DialogResult::ListExport(Some(()))) {
                    app.original_take_pane_marks(i);
                }
            },
        );
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn list_export_options_reserve_full_height_in_every_locale_and_width() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages");
        let codes = compat::available_codes(&dir);
        assert_eq!(codes.len(), 40);
        for code in codes {
            let language = compat::Language::load(&dir, &code);
            let captions = headers(&Field::ALL, &language);
            assert!(captions.iter().all(|s| !s.is_empty() && !s.contains("(&")));
            if code == "ko" {
                assert_eq!(captions[0], "\u{d30c}\u{c77c} \u{c774}\u{b984}");
            }
            for width in [400.0, 760.0] {
                let ctx = egui::Context::default();
                let mut form = ListExportForm::new(vec![ExportRow::new(
                    "sample.txt",
                    false,
                    1234,
                    None,
                    0x20,
                    String::new(),
                )]);
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width + 30.0, 600.0),
                    )),
                    ..Default::default()
                };
                let _ = ctx.run(raw, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let top = ui.cursor().top();
                        options_ui(ui, &mut form, &language, width);
                        let required = if width >= 600.0 { 124.0 } else { 212.0 };
                        assert!(
                            ui.cursor().top() >= top + required,
                            "{code}/{width}: options overlap preview"
                        );
                    });
                });
            }
        }
    }

    #[test]
    fn list_export_numeric_sort_keeps_order_and_hides_removed_sort_column() {
        let mut form = ListExportForm::new(
            [100, 2, 20, 2]
                .into_iter()
                .enumerate()
                .map(|(i, size)| {
                    ExportRow::new(&format!("{i}.txt"), false, size, None, 0x20, String::new())
                })
                .collect(),
        );
        form.columns.size_comma = true;
        form.sort_preview(1);
        assert_eq!(form.grid.order, [1, 3, 2, 0]);
        form.sort_preview(1);
        assert_eq!(form.grid.order, [0, 2, 1, 3]);
        form.columns.size = false;
        form.columns_changed();
        assert_eq!(form.grid.order, [0, 1, 2, 3]);
        assert_eq!(form.grid.sort, None);
    }
}
