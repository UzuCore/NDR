//! Folder synchronization and preview/progress dialogs. The shared scan engine computes synchronization differences.
//! Modal progress is also used by search.
use super::grid::{self, Column, GridState, GridView};
use super::original_dialogs::{DialogKind, DialogResult};
use super::*;
use ndr::folder_compare::{self as fc, Difference, DifferenceKind, ExistingBehavior};
use ndr::msgbox::{
    IDYES, MB_ICONASTERISK, MB_ICONEXCLAMATION, MB_ICONHAND, MB_ICONQUESTION, MB_OK, MB_YESNO,
};
use std::fs;

/// FolderComparisonWindow column widths (copy, state, kind, relative path (rest), two sizes, two dates).
const COLUMN_WIDTHS: [f32; 8] = [54.0, 120.0, 64.0, 0.0, 95.0, 95.0, 145.0, 145.0];
/// Error rows shown in the TextWindow (C# Take(500)).
const ERROR_LINES: usize = 500;

/// .NET "N0".
fn n0(value: usize) -> String {
    ndr::parity::format_size(value as u64, "B", true)
        .trim_end_matches(" B")
        .to_owned()
}

/// What to do after the comparison (locals of C# CompareAsync / SynchronizeFoldersAsync).
pub(super) struct CompareRun {
    pub left: PathBuf,
    pub right: PathBuf,
    pub source_is_left: bool,
}

/// FolderComparisonRow: one difference, the "copy" checkbox (initially on), display texts (state, kind, relative path, two sizes, two dates).
#[derive(Clone, Debug)]
pub(super) struct ComparisonRow {
    pub difference: Difference,
    pub include: bool,
    pub cells: [String; 7],
}

/// FolderComparisonWindow state. rows keep the original order (saving and syncing use it, like C#); display order and selection live in grid.
/// grid column indices are visible columns (in the sync preview 0 is "copy").
pub(super) struct ComparisonForm {
    pub left: String,
    pub right: String,
    pub rows: Vec<ComparisonRow>,
    pub issues: Vec<String>,
    pub grid: GridState,
}

/// Result window buttons and keys.
pub(super) enum ComparisonAction {
    SelectAll,
    SelectNone,
    Save,
    Commit,
    /// Ctrl+C: the selected rows (display order) as tab-separated text (DataGrid copy, no header).
    Copy(String),
}

impl ComparisonForm {
    pub(super) fn new(
        left: String,
        right: String,
        differences: Vec<Difference>,
        issues: Vec<String>,
        language: &compat::Language,
    ) -> Self {
        let rows: Vec<ComparisonRow> = differences
            .into_iter()
            .map(|d| {
                let cells = [
                    fc::localized_status(d.kind, Some(language), false),
                    fc::localized_type(&d, Some(language), false),
                    d.relative.clone(),
                    fc::localized_size(
                        d.left_modified,
                        d.left_dir,
                        d.left_size,
                        Some(language),
                        false,
                    ),
                    fc::localized_size(
                        d.right_modified,
                        d.right_dir,
                        d.right_size,
                        Some(language),
                        false,
                    ),
                    fc::time_text(d.left_modified),
                    fc::time_text(d.right_modified),
                ];
                ComparisonRow {
                    difference: d,
                    include: true,
                    cells,
                }
            })
            .collect();
        let grid = GridState::new(rows.len());
        Self {
            left,
            right,
            rows,
            issues,
            grid,
        }
    }

    /// Original FUN_0041e0b4: wsprintf(FOLDERSYNC_RESULT, same, different, left only, right only).
    pub(super) fn original_result(&self, language: &compat::Language) -> String {
        let count = |kind: DifferenceKind| {
            self.rows
                .iter()
                .filter(|r| r.difference.kind == kind)
                .count()
                .to_string()
        };
        let mut text = language.text(
            "RES.FOLDERSYNC_RESULT",
            "<c666666>Indentical: <b>%d</b></c>, <cFF0000>Different: <b>%d</b></c>, <c008000>Only in left: <b>%d</b></c>, <c0000FF>Only in right: <b>%d</b></c>",
        );
        for value in [
            count(DifferenceKind::Same),
            count(DifferenceKind::Different),
            count(DifferenceKind::LeftOnly),
            count(DifferenceKind::RightOnly),
        ] {
            text = text.replacen("%d", &value, 1);
        }
        text
    }

    /// UpdateStatus.
    #[cfg(test)]
    pub(super) fn status(&self, ko: bool) -> String {
        self.localized_status(None, ko)
    }

    fn localized_status(&self, language: Option<&compat::Language>, ko: bool) -> String {
        let count = |kind: DifferenceKind| {
            self.rows
                .iter()
                .filter(|r| r.difference.kind == kind)
                .count()
        };
        let changed = self.rows.len() - count(DifferenceKind::Same);
        let selected = self.rows.iter().filter(|r| r.include).count();
        let text = |key, k, e| fc::comparison_text(language, ko, key, k, e);
        fc::render_message(
            &text(
                "NDR.UI_COMPARE_SELECTED_STATUS",
                "차이 {0}개 · 선택 {1} / {2}개 · 읽지 못함 {3}개",
                "{0} different · {1} / {2} selected · {3} unreadable",
            ),
            &[
                &n0(changed),
                &n0(selected),
                &n0(self.rows.len()),
                &n0(self.issues.len()),
            ],
        )
    }

    /// Visible columns (the "copy" checkbox column only in the sync preview). The relative path column takes the remaining width.
    fn columns(&self, language: Option<&compat::Language>, width: f32) -> Vec<Column> {
        let titles = fc::localized_titles(language, false);
        let range = 0..8;
        let fixed: f32 = range.clone().map(|c| COLUMN_WIDTHS[c]).sum();
        range
            .map(|c| match c {
                0 => Column::check(titles[0].clone(), COLUMN_WIDTHS[0]),
                3 => Column::text(titles[3].clone(), (width - fixed - 16.0).max(160.0)),
                _ => Column::text(titles[c].clone(), COLUMN_WIDTHS[c]),
            })
            .collect()
    }

    fn measured_columns(
        &self,
        ui: &egui::Ui,
        language: &compat::Language,
        width: f32,
    ) -> Vec<Column> {
        let mut columns = self.columns(Some(language), width);
        let copy_width = (super::original_dialogs::caption_width(ui, &columns[0].title) + 24.0)
            .max(columns[0].width);
        let extra = copy_width - columns[0].width;
        columns[0].width = copy_width;
        columns[3].width = (columns[3].width - extra).max(160.0);
        columns
    }

    /// Text of a visible column index (empty for the checkbox column).
    fn cell(&self, row: usize, column: usize) -> String {
        cell_text(&self.rows, row, column)
    }

    /// DataGrid header sort: by visible text (copy column: off < on).
    pub(super) fn sort_column(&mut self, column: usize) {
        let rows = &self.rows;
        self.grid.toggle_sort(column, |a, b| match column {
            0 => rows[a].include.cmp(&rows[b].include),
            _ => ndr::listing::compare_text(
                &cell_text(rows, a, column),
                &cell_text(rows, b, column),
                false,
            ),
        });
    }

    /// Ctrl+C text (selected rows in display order, tabs, CRLF, checkboxes as True/False).
    pub(super) fn copy_text(&self) -> String {
        self.grid.copy_text(
            &self.columns(None, 0.0),
            &|row, column| self.cell(row, column),
            &|row| self.rows[row].include,
        )
    }

    pub(super) fn included(&self) -> Vec<Difference> {
        self.rows
            .iter()
            .filter(|r| r.include)
            .map(|r| r.difference.clone())
            .collect()
    }
}

fn cell_text(rows: &[ComparisonRow], row: usize, column: usize) -> String {
    if column == 0 {
        String::new()
    } else {
        rows[row].cells[column - 1].clone()
    }
}

/// Compact synchronization preview: keep the action buttons separate from
/// the scrollable grid. The first visible columns still contain the check,
/// status, type and relative path; all size/time columns remain reachable.
fn compact_comparison_ui(
    ui: &mut egui::Ui,
    form: &mut ComparisonForm,
    language: &compat::Language,
    ko: bool,
    enter: bool,
) -> Option<ComparisonAction> {
    let t = |key, k, e| language.localized(key, k, e);
    let screen = ui.ctx().content_rect();
    let width = (screen.width() - 40.0).clamp(180.0, 1096.0);
    let height = (screen.height() - 54.0).clamp(180.0, 700.0);
    let labels = [
        t("NDR.UI_COMPARE_SELECT_ALL", "모두 선택", "Select all"),
        t("NDR.UI_COMPARE_CLEAR_ALL", "모두 해제", "Clear all"),
        language.text("formSyncPreview.Caption.btnSave", "Save Result"),
        t(
            "NDR.UI_COMPARE_SYNC_SELECTED",
            "선택 항목 동기화",
            "Synchronize selected",
        ),
    ];
    let bw = (width - 14.0) / 2.0;
    let row_heights: Vec<f32> = labels
        .chunks_exact(2)
        .map(|pair| super::original_dialogs::compact_button_height(ui, pair, bw))
        .collect();
    let footer_height =
        row_heights.iter().sum::<f32>() + 4.0 * (row_heights.len() - 1) as f32 + 3.0;
    let (area, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let at = |x, y, w, h| egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h));
    let left = format!(
        "{}: {}",
        t("NDR.UI_COMPARE_LEFT", "왼쪽", "Left"),
        form.left
    );
    let right = format!(
        "{}: {}",
        t("NDR.UI_COMPARE_RIGHT", "오른쪽", "Right"),
        form.right
    );
    let status = form.localized_status(Some(language), ko);
    let summary = ndr::markup::plain_text(&form.original_result(language));
    let warning = (!form.issues.is_empty()).then(|| {
        fc::render_message(
            &t(
                "NDR.UI_COMPARE_PARTIAL_WARNING",
                "주의: {0}개 항목을 읽지 못했습니다. 비교 결과가 부분적입니다.",
                "Warning: {0} items could not be read. The comparison is partial.",
            ),
            &[&n0(form.issues.len())],
        )
    });
    // A single row keeps both paths visible even at the minimum width;
    // hovering exposes the complete paths, with no loss of direction.
    let path_font = egui::TextStyle::Body.resolve(ui.style());
    let line_height = ui.fonts_mut(|f| f.row_height(&path_font)).max(16.0) + 2.0;
    let path_width = (width - 12.0) / 2.0;
    for (i, label) in [left, right].into_iter().enumerate() {
        super::original_dialogs::put_left(
            ui,
            at(
                3.0 + i as f32 * (path_width + 6.0),
                0.0,
                path_width,
                line_height,
            ),
            egui::Label::new(&label).truncate(),
        )
        .on_hover_text(label);
    }
    let mut status_job = egui::text::LayoutJob::simple(
        status.clone(),
        path_font.clone(),
        ui.visuals().text_color(),
        width - 8.0,
    );
    status_job.wrap.max_rows = if height - footer_height > 124.0 { 2 } else { 1 };
    status_job.wrap.break_anywhere = true;
    let status_height = ui
        .fonts_mut(|f| f.layout_job(status_job.clone()).size().y)
        .max(line_height);
    let details = if let Some(warning) = warning {
        format!("{status}\n{summary}\n{warning}")
    } else {
        format!("{status}\n{summary}")
    };
    super::original_dialogs::put_left(
        ui,
        at(3.0, line_height + 2.0, width - 6.0, status_height + 1.0),
        egui::Label::new(status_job),
    )
    .on_hover_text(details);
    let table_top = line_height + status_height + 6.0;
    let footer_y = height - footer_height;
    let table = at(
        3.0,
        table_top,
        width - 6.0,
        (footer_y - table_top - 4.0).max(44.0),
    );
    let mut columns = form.measured_columns(ui, language, width);
    // Budget the leading columns so file selection and the filename
    // remain visible together, before scrolling to the metadata columns.
    let lead_width = (table.width() - 16.0).max(150.0);
    let status_index = 1;
    columns[0].width = columns[0].width.min((lead_width * 0.30).max(36.0));
    columns[status_index].width = (lead_width * 0.25).clamp(48.0, 120.0);
    columns[status_index + 1].width = (lead_width * 0.19).clamp(40.0, 64.0);
    columns[status_index + 2].width = (lead_width
        - columns[..status_index + 2]
            .iter()
            .map(|c| c.width)
            .sum::<f32>())
    .max(78.0);
    let events = ui
        .scope_builder(egui::UiBuilder::new().max_rect(table), |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(table));
            ui.set_width(table.width());
            egui::ScrollArea::horizontal()
                .id_salt("compact-compare-horizontal")
                .max_width(table.width())
                .max_height(table.height())
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let ComparisonForm {
                        rows, grid: state, ..
                    } = form;
                    let view = GridView {
                        id: "compare-grid",
                        columns: &columns,
                        height: (table.height() - 38.0 - ui.spacing().item_spacing.y).max(22.0),
                        enabled: true,
                        sortable: true,
                        multi_select: true,
                        keyboard: true,
                        context_menu: None,
                        row_color: None,
                        background: None,
                        cell_tooltips: true,
                    };
                    grid::show(
                        ui,
                        &view,
                        state,
                        &|row, column| cell_text(rows, row, column),
                        &|row| rows[row].include,
                    )
                })
                .inner
        })
        .inner;
    let mut action = apply_comparison_grid_events(form, events);
    let mut y = footer_y;
    for (row, pair) in labels.chunks_exact(2).enumerate() {
        let bh = row_heights[row];
        for (i, label) in pair.iter().enumerate() {
            let index = row * 2 + i;
            if super::original_dialogs::vcl_wrapped_button(
                ui,
                at(3.0 + i as f32 * (bw + 8.0), y, bw, bh),
                true,
                label,
            )
            .1
            {
                action = Some(match index {
                    0 => ComparisonAction::SelectAll,
                    1 => ComparisonAction::SelectNone,
                    3 => ComparisonAction::Commit,
                    _ => ComparisonAction::Save,
                });
            }
        }
        y += bh + 4.0;
    }
    if enter && action.is_none() {
        action = Some(ComparisonAction::Commit);
    }
    action
}

fn apply_comparison_grid_events(
    form: &mut ComparisonForm,
    events: grid::GridEvents,
) -> Option<ComparisonAction> {
    for row in events.toggled {
        form.rows[row].include = !form.rows[row].include;
    }
    if let Some(column) = events.sort {
        form.sort_column(column);
    }
    events
        .copy
        .then(|| ComparisonAction::Copy(form.copy_text()))
}

/// Draws FolderComparisonWindow: left/right paths, unreadable warning, status line, table (header sort, row selection, copy checkboxes), buttons.
pub(super) fn comparison_ui(
    ui: &mut egui::Ui,
    form: &mut ComparisonForm,
    language: &compat::Language,
    ko: bool,
    enter: bool,
    size: egui::Vec2,
) -> Option<ComparisonAction> {
    let screen = ui.ctx().content_rect();
    if screen.width() < 960.0 || screen.height() < 680.0 {
        return compact_comparison_ui(ui, form, language, ko, enter);
    }
    let t = |key, k, e| language.localized(key, k, e);
    ui.set_width(size.x);
    ui.add(
        egui::Label::new(format!(
            "{}: {}",
            t("NDR.UI_COMPARE_LEFT", "왼쪽", "Left"),
            form.left
        ))
        .truncate(),
    );
    ui.add(
        egui::Label::new(format!(
            "{}: {}",
            t("NDR.UI_COMPARE_RIGHT", "오른쪽", "Right"),
            form.right
        ))
        .truncate(),
    );
    if !form.issues.is_empty() {
        ui.add_space(4.0);
        let n = n0(form.issues.len());
        ui.add(
            egui::Label::new(fc::render_message(
                &t(
                    "NDR.UI_COMPARE_PARTIAL_WARNING",
                    "주의: {0}개 항목을 읽지 못했습니다. 비교 결과가 부분적입니다.",
                    "Warning: {0} items could not be read. The comparison is partial.",
                ),
                &[&n],
            ))
            .wrap(),
        );
    }
    ui.add_space(10.0);
    // Original FUN_0041e0b4: counts per kind (same, different, left only, right only) as FOLDERSYNC_RESULT (NXLabel markup).
    let summary = form.original_result(language);
    ui.label(super::original_dialogs::markup_job(
        &summary,
        12.0,
        ui.visuals().text_color(),
        ui.visuals().window_fill(),
        size.x,
    ));
    ui.label(form.localized_status(Some(language), ko));
    ui.add_space(6.0);
    let columns = form.measured_columns(ui, language, size.x);
    let view = GridView {
        id: "compare-grid",
        columns: &columns,
        height: size.y,
        enabled: true,
        sortable: true,
        multi_select: true,
        keyboard: true,
        context_menu: None,
        row_color: None,
        background: None,
        cell_tooltips: true,
    };
    let events = {
        let ComparisonForm {
            rows, grid: state, ..
        } = form;
        grid::show(
            ui,
            &view,
            state,
            &|row, column| cell_text(rows, row, column),
            &|row| rows[row].include,
        )
    };
    let mut action = apply_comparison_grid_events(form, events);
    ui.add_space(9.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
        let close = t(
            "NDR.UI_COMPARE_SYNC_SELECTED",
            "선택 항목 동기화",
            "Synchronize selected",
        );
        if ui
            .add_sized([116.0, 26.0], super::dialog_focus::Button::new(close))
            .clicked()
        {
            action = Some(ComparisonAction::Commit);
        }
        if ui
            .add_sized(
                [84.0, 26.0],
                super::dialog_focus::Button::new(
                    language.text("formSyncPreview.Caption.btnSave", "Save Result"),
                ),
            )
            .clicked()
        {
            action = Some(ComparisonAction::Save);
        }
        if ui
            .add_sized(
                [84.0, 26.0],
                super::dialog_focus::Button::new(t(
                    "NDR.UI_COMPARE_CLEAR_ALL",
                    "모두 해제",
                    "Clear all",
                )),
            )
            .clicked()
        {
            action = Some(ComparisonAction::SelectNone);
        }
        if ui
            .add_sized(
                [84.0, 26.0],
                super::dialog_focus::Button::new(t(
                    "NDR.UI_COMPARE_SELECT_ALL",
                    "모두 선택",
                    "Select all",
                )),
            )
            .clicked()
        {
            action = Some(ComparisonAction::SelectAll);
        }
    });
    if enter && action.is_none() {
        action = Some(ComparisonAction::Commit);
    }
    action
}

impl App {
    fn comparison_form(&mut self) -> Option<&mut ComparisonForm> {
        match self.original_dialogs.last_mut().map(|d| &mut d.kind) {
            Some(DialogKind::Comparison(form)) => Some(form),
            _ => None,
        }
    }

    /// C#: both panes must be ordinary folders (not inside archives or remote), and must not be equal or contain each other (RunSafely warning box).
    fn sync_roots(&mut self) -> Option<(PathBuf, PathBuf)> {
        let local = |p: &Pane| p.archive.is_none() && p.remote.is_none();
        if !local(&self.panes[0]) || !local(&self.panes[1]) {
            self.warn_operation(&self.catalog(
                "NDR.UI_COMPARE_SYNC_LOCAL_ONLY",
                "폴더 동기화는 일반 폴더에서만 사용할 수 있습니다.",
                "Folder synchronization is only available for regular folders.",
            ));
            return None;
        }
        if !self.vault_has_filesystem(0) || !self.vault_has_filesystem(1) {
            self.warn_operation(&self.catalog(
                "NDR.UI_COMPARE_MOUNT_REQUIRED",
                "암호화 폴더를 Windows 드라이브로 연결해 주세요.",
                "Connect the unlocked encrypted folder through WinFsp first.",
            ));
            return None;
        }
        let (left, right) = (self.command_directory(0), self.command_directory(1));
        if fc::ensure_distinct_roots(&left, &right).is_err() {
            self.warn_operation(&self.catalog("NDR.UI_COMPARE_ROOTS_DISTINCT", "비교하거나 동기화할 두 폴더는 서로 같거나 포함 관계일 수 없습니다.", "The two folders to compare or synchronize cannot be the same folder or contain each other."));
            return None;
        }
        Some((left, right))
    }

    pub(super) fn synchronize_command(&mut self) {
        let Some((left, right)) = self.sync_roots() else {
            return;
        };
        let title = self.catalog(
            "NDR.UI_COMPARE_DIRECTION_TITLE",
            "폴더 동기화 방향",
            "Synchronization direction",
        );
        let message = self.catalog("NDR.UI_COMPARE_DIRECTION_PROMPT", "어느 쪽 파일로 다른 폴더를 갱신할까요? 동기화는 파일을 복사하고 대상에서 추가 파일을 삭제하지 않습니다.", "Which side should update the other folder? Synchronization copies files and does not delete extra files from the destination.");
        let directions = [
            self.catalog(
                "NDR.UI_COMPARE_LEFT_TO_RIGHT",
                "왼쪽 → 오른쪽",
                "Left → Right",
            ),
            self.catalog(
                "NDR.UI_COMPARE_RIGHT_TO_LEFT",
                "오른쪽 → 왼쪽",
                "Right → Left",
            ),
        ]
        .to_vec();
        self.choice_dialog(&title, &message, directions, 0, move |app, direction, _| {
            let Some(direction) = direction else { return };
            let source_is_left = direction == 0;
            let title = app.catalog(
                "NDR.UI_COMPARE_MODE_TITLE",
                "파일 내용 비교",
                "Compare file contents",
            );
            let message = app.catalog(
                "NDR.UI_COMPARE_MODE_PROMPT",
                "크기와 수정 시간 외에 파일 내용까지 비교할까요?",
                "Compare file contents in addition to size and modification time?",
            );
            let modes = [
                app.catalog(
                    "NDR.UI_COMPARE_MODE_METADATA",
                    "크기·수정 날짜",
                    "Size and modified date",
                ),
                app.catalog(
                    "NDR.UI_COMPARE_MODE_CONTENT",
                    "파일 내용 포함",
                    "Include file contents",
                ),
            ]
            .to_vec();
            let initial = usize::from(app.settings.flag("UseContentComparison", true));
            app.choice_dialog(&title, &message, modes, initial, move |app, mode, _| {
                let Some(mode) = mode else { return };
                let title = app.catalog(
                    "NDR.UI_COMPARE_SYNC_COMPARE_TITLE",
                    "동기화 비교",
                    "Synchronization compare",
                );
                app.start_comparison(
                    title,
                    CompareRun {
                        left,
                        right,
                        source_is_left,
                    },
                    true,
                    mode == 1,
                );
            });
        });
    }

    /// FolderComparisonProgressWindow (stop button, "preparing folder comparison...").
    fn start_comparison(
        &mut self,
        title: String,
        run: CompareRun,
        recursive: bool,
        contents: bool,
    ) {
        let language = self.language_pack.clone();
        let modal = ModalProgress {
            stop: self
                .language_pack
                .text("formSyncPreview.Caption.btnStop", "Stop"),
            stopping: Some(self.catalog("NDR.UI_COMPARE_STOPPING", "중단 중…", "Stopping…")),
            stopping_text: self.catalog(
                "NDR.UI_COMPARE_STOPPING_DETAIL",
                "현재 작업을 안전하게 멈추는 중…",
                "Stopping the current work safely…",
            ),
            kind: ModalKind::Message,
        };
        let preparing = self.catalog(
            "NDR.UI_COMPARE_PREPARING",
            "폴더 비교 준비 중…",
            "Preparing the folder comparison…",
        );
        let tx = self.async_tx.clone();
        let (left, right) = (run.left.clone(), run.right.clone());
        let started = self.start_modal_task(title, modal, move |events, cancel| {
            let outcome = fc::compare(&left, &right, recursive, contents, &cancel, &mut |report| {
                let (completed, total) = report.counts();
                let _ = events.send(Event::Progress {
                    path: PathBuf::from(report.localized_message(&language)),
                    bytes: total.unwrap_or(0) as u64,
                    files: completed as u64,
                });
            });
            let _ = tx.send(AsyncResult::CompareDone(
                run,
                outcome,
                cancel.load(Ordering::Relaxed),
            ));
            Ok(())
        });
        if started {
            if let Some(job) = self.job.as_mut() {
                job.path = preparing;
            }
        }
    }

    pub(super) fn compare_done(
        &mut self,
        run: CompareRun,
        outcome: Result<(Vec<Difference>, Vec<String>), String>,
        cancelled: bool,
    ) {
        let (differences, issues) = match outcome {
            Err(_) if cancelled => {
                self.status = self.catalog(
                    "NDR.UI_COMPARE_SYNC_CANCELLED",
                    "폴더 동기화를 취소했습니다.",
                    "Folder synchronization canceled.",
                );
                return;
            }
            Err(error) => {
                let text = fc::localize_issue(&error, &self.language_pack);
                return self.system_box("NDR", &text, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
            }
            Ok(result) => result,
        };
        let (left, right) = (
            run.left.to_string_lossy().into_owned(),
            run.right.to_string_lossy().into_owned(),
        );
        let source_is_left = run.source_is_left;
        if !issues.is_empty() {
            // Stop when some items could not be read so nothing is copied wrongly.
            let mut text = self.catalog("NDR.UI_COMPARE_SYNC_PARTIAL_CANNOT_START", "일부 항목을 읽지 못해 비교 결과가 완전하지 않습니다. 잘못된 파일 복사를 막기 위해 동기화를 시작하지 않았습니다.\n\n", "Some items could not be read, so the comparison is incomplete. Synchronization did not start, to avoid copying the wrong files.\n\n");
            text += &issues
                .iter()
                .take(ERROR_LINES)
                .map(|detail| fc::localize_issue(detail, &self.language_pack))
                .collect::<Vec<_>>()
                .join("\r\n");
            if issues.len() > ERROR_LINES {
                let rest = n0(issues.len() - ERROR_LINES);
                text += "\r\n… ";
                text += &fc::render_message(
                    &self.catalog(
                        "NDR.UI_COMPARE_MORE_ERRORS",
                        "나머지 {0}개 오류",
                        "{0} more errors",
                    ),
                    &[&rest],
                );
            }
            let title = self.catalog(
                "NDR.UI_COMPARE_SYNC_STOPPED",
                "폴더 동기화 중단",
                "Folder synchronization stopped",
            );
            self.text = Some(TextDocument { title, text });
            self.status = fc::render_message(
                &self.catalog(
                    "NDR.UI_COMPARE_SYNC_STOPPED_COUNT",
                    "동기화 중단 · 읽지 못한 항목 {0}개",
                    "Synchronization stopped · {0} unreadable items",
                ),
                &[&n0(issues.len())],
            );
            return;
        }
        let plan: Vec<Difference> = differences
            .into_iter()
            .filter(|d| {
                d.kind == DifferenceKind::Different
                    || d.kind
                        == if source_is_left {
                            DifferenceKind::LeftOnly
                        } else {
                            DifferenceKind::RightOnly
                        }
            })
            .collect();
        if plan.is_empty() {
            self.status = self.catalog(
                "NDR.UI_COMPARE_SYNC_NONE",
                "동기화할 차이가 없습니다.",
                "There are no differences to synchronize.",
            );
            return;
        }
        let title = self.catalog(
            "NDR.UI_COMPARE_SYNC_PREVIEW",
            "동기화 미리보기",
            "Synchronization preview",
        );
        let form = ComparisonForm::new(left, right, plan, vec![], &self.language_pack);
        self.push_original_dialog(
            title,
            DialogKind::Comparison(Box::new(form)),
            move |app, result, _| {
                let DialogResult::Comparison(Some(selected)) = result else {
                    return;
                };
                app.choose_existing_behavior(run, source_is_left, selected);
            },
        );
    }

    /// Choose existing item handling -> confirm "run synchronization" (yes/no).
    fn choose_existing_behavior(
        &mut self,
        run: CompareRun,
        source_is_left: bool,
        selected: Vec<Difference>,
    ) {
        let title = self.catalog(
            "NDR.UI_COMPARE_EXISTING_TITLE",
            "기존 항목 처리",
            "Existing items",
        );
        let message = self.catalog(
            "NDR.UI_COMPARE_EXISTING_PROMPT",
            "대상에 같은 경로가 있을 때 처리할 방법을 선택하세요.",
            "Choose what to do when the destination already has the same path.",
        );
        let options = [
            self.catalog(
                "NDR.UI_COMPARE_EXISTING_SKIP",
                "기존 항목 건너뛰기",
                "Skip existing items",
            ),
            self.catalog(
                "NDR.UI_COMPARE_EXISTING_REPLACE",
                "기존 파일 덮어쓰기",
                "Overwrite existing files",
            ),
            self.catalog(
                "NDR.UI_COMPARE_EXISTING_NEWER",
                "원본이 최신이면 덮어쓰기",
                "Overwrite if the source is newer",
            ),
            self.catalog(
                "NDR.UI_COMPARE_EXISTING_CONFLICT",
                "파일/폴더 형식 충돌도 교체",
                "Also replace file/folder type conflicts",
            ),
        ]
        .to_vec();
        self.choice_dialog(&title, &message, options, 0, move |app, choice, _| {
            let Some(choice) = choice else { return };
            let behavior = [ExistingBehavior::Skip, ExistingBehavior::Overwrite, ExistingBehavior::OverwriteIfSourceIsNewer, ExistingBehavior::OverwriteAndReplaceTypeConflicts][choice.min(3)];
            let (source, destination) = if source_is_left { (run.left, run.right) } else { (run.right, run.left) };
            let count = n0(selected.len());
            let text = fc::render_message(&app.catalog("NDR.UI_COMPARE_RUN_PROMPT", "선택한 파일 {0}개를\n{1}\n에서\n{2}\n으로 동기화할까요? 대상의 추가 파일은 삭제하지 않습니다.", "Synchronize the {0} selected files from\n{1}\nto\n{2}\n? Extra files in the destination are not deleted."), &[&count, &source.to_string_lossy(), &destination.to_string_lossy()]);
            let caption = app.catalog("NDR.UI_COMPARE_RUN_TITLE", "동기화 실행", "Run synchronization");
            app.system_box(&caption, &text, MB_YESNO | MB_ICONQUESTION, move |app, answer, _| {
                if answer == IDYES {
                    app.start_sync(source, destination, selected, source_is_left, behavior);
                }
            });
        });
    }

    /// FileOperationProgressWindow ("synchronize folders", counted by source-side files): CopyDifferencesAsync(UseRecycleBin).
    fn start_sync(
        &mut self,
        source: PathBuf,
        destination: PathBuf,
        selected: Vec<Difference>,
        source_is_left: bool,
        behavior: ExistingBehavior,
    ) {
        let files = selected
            .iter()
            .filter(|d| {
                !if source_is_left {
                    d.left_dir
                } else {
                    d.right_dir
                }
            })
            .count() as u64;
        let progress = super::file_operation::ProgressInfo {
            from: Some(source.to_string_lossy().into_owned()),
            to: Some(destination.to_string_lossy().into_owned()),
            total_files: Some(files),
            total_bytes: None,
            prefer_bytes: false,
            caption: None,
        };
        let recycle = self.settings.flag("UseRecycleBin", true);
        let tx = self.async_tx.clone();
        let title = self.catalog(
            "NDR.UI_COMPARE_SYNC_TITLE",
            "폴더 동기화",
            "Synchronize folders",
        );
        let started = self.start_progress_task(title, progress, move |events, cancel| {
            let outcome = fc::copy_differences(
                &source,
                &destination,
                &selected,
                source_is_left,
                behavior,
                recycle,
                &cancel,
                &mut |copied, bytes, path| {
                    let _ = events.send(Event::Progress {
                        path: path.to_path_buf(),
                        bytes,
                        files: copied,
                    });
                },
            );
            let _ = tx.send(AsyncResult::SyncDone(
                outcome,
                cancel.load(Ordering::Relaxed),
            ));
            Ok(())
        });
        if started {
            if let Some(job) = self.job.as_mut() {
                // The text after finishing is written by sync_done.
                job.custom_status = true;
            }
        }
    }

    /// After refreshing both panes: cancel, fatal error (ReportFileOperationResult: "synchronization error" box), done status line and error window.
    pub(super) fn sync_done(&mut self, outcome: Result<fc::SyncResult, String>, cancelled: bool) {
        self.refresh(0);
        self.refresh(1);
        if cancelled {
            self.status = self.catalog(
                "NDR.UI_COMPARE_SYNC_CANCELLED_KEEP",
                "동기화를 취소했습니다. 이미 완료된 항목은 유지됩니다.",
                "Synchronization canceled. Items already completed are kept.",
            );
            return;
        }
        let result = match outcome {
            Ok(result) => result,
            Err(error) => {
                let caption = self.catalog(
                    "NDR.UI_COMPARE_SYNC_FATAL_ERROR",
                    "동기화 오류",
                    "Synchronization error",
                );
                self.system_box(
                    &caption,
                    &fc::localize_issue(&error, &self.language_pack),
                    MB_OK | MB_ICONHAND,
                    |_, _, _| {},
                );
                self.status = self.catalog(
                    "NDR.UI_COMPARE_SYNC_FAILED",
                    "동기화 작업을 마치지 못했습니다.",
                    "The synchronization could not be completed.",
                );
                return;
            }
        };
        let (copied, created, skipped, errors) = (
            n0(result.copied as usize),
            n0(result.created_directories as usize),
            n0(result.skipped_existing as usize),
            n0(result.errors.len()),
        );
        self.status = fc::render_message(&self.catalog("NDR.UI_COMPARE_SYNC_SUMMARY", "동기화 완료 · 파일 {0}개 복사 · 폴더 {1}개 생성 · 건너뜀 {2}개 · 오류 {3}개", "Synchronization complete · {0} files copied · {1} folders created · {2} skipped · {3} errors"), &[&copied, &created, &skipped, &errors]);
        if result.errors.is_empty() {
            self.completion_notice_operation(
                self.catalog(
                    "NDR.UI_COMPARE_SYNC_COMPLETED_TOAST",
                    "동기화 완료",
                    "Synchronization completed",
                ),
                self.status.clone(),
            );
        } else {
            self.warning_notice_operation(
                self.catalog(
                    "NDR.UI_COMPARE_SYNC_PARTIAL_TOAST",
                    "동기화 일부 완료",
                    "Synchronization partially completed",
                ),
                fc::render_message(
                    &self.catalog("NDR.UI_COMPARE_ERROR_COUNT", "오류 {0}개", "{0} errors"),
                    &[&errors],
                ),
            );
        }
        if !result.errors.is_empty() {
            let mut text = result
                .errors
                .iter()
                .take(ERROR_LINES)
                .map(|detail| fc::localize_issue(detail, &self.language_pack))
                .collect::<Vec<_>>()
                .join("\r\n");
            if result.errors.len() > ERROR_LINES {
                let rest = n0(result.errors.len() - ERROR_LINES);
                text += "\r\n";
                text += &fc::render_message(
                    &self.catalog(
                        "NDR.UI_COMPARE_MORE_ERRORS",
                        "나머지 {0}개 오류",
                        "{0} more errors",
                    ),
                    &[&rest],
                );
            }
            let title = self.catalog(
                "NDR.UI_COMPARE_SYNC_ERROR_LIST",
                "동기화 오류",
                "Synchronization errors",
            );
            self.text = Some(TextDocument { title, text });
        }
    }

    /// Result window buttons.
    pub(super) fn comparison_action(&mut self, action: ComparisonAction, ctx: &egui::Context) {
        match action {
            ComparisonAction::SelectAll | ComparisonAction::SelectNone => {
                let value = matches!(action, ComparisonAction::SelectAll);
                if let Some(form) = self.comparison_form() {
                    form.rows.iter_mut().for_each(|row| row.include = value);
                }
            }
            ComparisonAction::Commit => {
                let Some(form) = self.comparison_form() else {
                    return;
                };
                let selected = form.included();
                if selected.is_empty() {
                    let title = self
                        .original_dialogs
                        .last()
                        .map(|d| d.title.clone())
                        .unwrap_or_default();
                    let text = self.catalog(
                        "NDR.UI_COMPARE_SYNC_SELECT_FILES",
                        "동기화할 파일을 하나 이상 선택하세요.",
                        "Select at least one file to synchronize.",
                    );
                    return self.system_box(&title, &text, MB_OK | MB_ICONASTERISK, |_, _, _| {});
                }
                self.answer_dialog(DialogResult::Comparison(Some(selected)), ctx);
            }
            ComparisonAction::Save => self.save_comparison(),
            ComparisonAction::Copy(text) => {
                if let Err(error) = (self.clipboard_writer)(&text) {
                    self.status = fc::render_message(
                        &self.catalog(
                            "NDR.UI_COMPARE_CLIPBOARD_FAILED",
                            "비교 결과를 클립보드에 복사할 수 없습니다: {0}",
                            "Could not copy the comparison results to the clipboard: {0}",
                        ),
                        &[&error],
                    );
                }
            }
        }
    }

    /// SaveResults: HTML (.html, window title as title) or TSV (any other extension), UTF-8 BOM. The save dialog uses the C# filter list as is.
    fn save_comparison(&mut self) {
        let title = self
            .original_dialogs
            .last()
            .map(|d| d.title.clone())
            .unwrap_or_default();
        let dialog_title = self.catalog(
            "NDR.UI_COMPARE_SAVE_TITLE",
            "폴더 비교 결과 저장",
            "Save folder comparison",
        );
        let filters = [
            (
                self.catalog(
                    "NDR.UI_COMPARE_FILTER_HTML",
                    "HTML 파일 (*.html)",
                    "HTML files (*.html)",
                ),
                "*.html",
            ),
            (
                self.catalog(
                    "NDR.UI_COMPARE_FILTER_TSV",
                    "TSV 파일 (*.tsv)",
                    "TSV files (*.tsv)",
                ),
                "*.tsv",
            ),
            (
                self.catalog(
                    "NDR.UI_COMPARE_FILTER_TEXT",
                    "텍스트 파일 (*.txt)",
                    "Text files (*.txt)",
                ),
                "*.txt",
            ),
            (
                self.catalog(
                    "NDR.UI_COMPARE_FILTER_ALL",
                    "모든 파일 (*.*)",
                    "All files (*.*)",
                ),
                "*.*",
            ),
        ];
        let filters = filters
            .each_ref()
            .map(|(caption, pattern)| (caption.as_str(), *pattern));
        let Some(path) = (self.save_dialog)(
            &dialog_title,
            None,
            "NDR-folder-comparison.html",
            &filters,
            "html",
            true,
        ) else {
            return;
        };
        let language = self.language_pack.clone();
        let Some(form) = self.comparison_form() else {
            return;
        };
        let rows: Vec<(Difference, bool)> = form
            .rows
            .iter()
            .map(|r| (r.difference.clone(), r.include))
            .collect();
        let text = if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("html"))
        {
            fc::report_html_localized(
                &title,
                &form.left,
                &form.right,
                &rows,
                &form.issues,
                true,
                Some(&language),
                false,
            )
        } else {
            fc::report_tsv_localized(&rows, &form.issues, Some(&language), false)
        };
        if let Err(error) = fs::write(&path, [&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat()) {
            let detail = fc::render_message(
                &self.catalog(
                    "NDR.UI_COMPARE_SAVE_FAILED",
                    "비교 결과를 저장할 수 없습니다: {0}",
                    "Could not save the comparison results: {0}",
                ),
                &[&error.to_string()],
            );
            self.system_box(&title, &detail, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
        }
    }

    /// Modal progress window (in place of FolderComparisonProgressWindow / SearchProgressWindow / sync FileOperationProgressWindow).
    /// A button or Esc (close) only requests cancel; the window closes when the job ends.
    pub(super) fn modal_progress_ui(&mut self, ctx: &egui::Context) {
        let search_count_template = self.catalog(
            "NDR.UI_COMPARE_SEARCH_COUNTS",
            "검색 항목 {0} · 결과 {1}",
            "Scanned {0} · Results {1}",
        );
        let Some(job) = self.job.as_mut() else { return };
        let Some(modal) = job.modal.as_ref() else {
            return;
        };
        let stopping = job.cancel.load(Ordering::Relaxed);
        let mut cancel = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let (status, detail, fraction): (String, Option<String>, Option<f32>) = match &modal.kind {
            ModalKind::Message => (
                job.path.clone(),
                None,
                (job.bytes > 0).then(|| job.files.min(job.bytes) as f32 / job.bytes as f32),
            ),
            ModalKind::Search => {
                let counts = fc::render_message(
                    &search_count_template,
                    &[&n0(job.files as usize), &n0(job.bytes as usize)],
                );
                (format!("{counts}\n{}", job.path), None, None)
            }
        };
        job.transfer_progress_shown =
            super::progress_bar::advance(job.transfer_progress_shown as f32, fraction, false)
                as f64;
        let fraction = Some(job.transfer_progress_shown as f32);
        let status = if stopping {
            modal.stopping_text.clone()
        } else {
            status
        };
        super::keep_opaque(ctx, egui::Id::new("ndr-modal-progress"));
        let progress_id = egui::Id::new("ndr-modal-progress");
        super::movable_modal(ctx, progress_id).show(ctx, |ui| {
            ui.set_width(424.0);
            let title = ui.label(
                RichText::new(&job.title)
                    .strong()
                    .family(egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into())),
            );
            super::drag_title(
                ui,
                progress_id,
                title.rect.with_max_x(title.rect.left() + 424.0),
            );
            ui.separator();
            ui.add(egui::Label::new(status).wrap());
            if let Some(detail) = detail {
                ui.label(detail);
            }
            ui.add_space(10.0);
            ui.add(super::progress_bar::bar(fraction, 14.0));
            ui.add_space(14.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                let label = if stopping {
                    modal.stopping.clone().unwrap_or_else(|| modal.stop.clone())
                } else {
                    modal.stop.clone()
                };
                if ui
                    .add_enabled(
                        !stopping,
                        super::dialog_focus::Button::new(label).min_size(egui::vec2(88.0, 26.0)),
                    )
                    .clicked()
                {
                    cancel = true;
                }
            });
        });
        if cancel {
            job.cancel.store(true, Ordering::Relaxed);
        }
    }
}
