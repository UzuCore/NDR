//! In-process preferences projection. Preserve the accepted Fluent geometry.
//! SettingsForm is the only authoritative draft; no child process or IPC.
use super::super::combo_focus::ComboRowUi as _;
use super::*;
#[path = "fluent_settings_layout.rs"]
mod legacy_layout;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Target {
    #[default]
    None,
    Row(usize),
    ColorSelection,
    FunctionSelection,
}

#[derive(Clone, Debug)]
struct Item {
    kind: i32,
    label: String,
    value: String,
    checked: bool,
    choices: Vec<String>,
    selected: i32,
    amount: f32,
    read_only: bool,
    auxiliary: String,
    enabled: bool,
    target: Target,
    action: Option<SettingsAction>,
    max: usize,
    upper: bool,
    mnemonic: Option<char>,
    key: String,
    step_min: i32,
    step_max: i32,
    geometry: [f32; 5],
    presentation: i32,
    swatches: Vec<String>,
    secondary: Vec<String>,
    tertiary: Vec<String>,
    headers: Vec<String>,
}
impl Default for Item {
    fn default() -> Self {
        Self {
            kind: 0,
            label: String::new(),
            value: String::new(),
            checked: false,
            choices: Vec::new(),
            selected: -1,
            amount: 0.0,
            read_only: false,
            auxiliary: String::new(),
            enabled: true,
            target: Target::None,
            action: None,
            max: usize::MAX,
            upper: false,
            mnemonic: None,
            key: String::new(),
            step_min: 0,
            step_max: 0,
            geometry: [0.0; 5],
            presentation: 0,
            swatches: Vec::new(),
            secondary: Vec::new(),
            tertiary: Vec::new(),
            headers: Vec::new(),
        }
    }
}
impl Item {
    fn label(kind: i32, label: &str) -> Self {
        let (label, mnemonic) = ndr::msgbox::display_caption(label);
        let mnemonic = mnemonic
            .and_then(|i| label.chars().nth(i))
            .map(|c| c.to_ascii_lowercase());
        Self {
            kind,
            label,
            mnemonic,
            ..Default::default()
        }
    }
    fn button(label: &str, action: SettingsAction) -> Self {
        Self {
            action: Some(action),
            ..Self::label(6, label)
        }
    }
}

fn caption(s: &str) -> String {
    ndr::msgbox::display_caption(s).0
}
fn selected_index(n: Option<usize>) -> i32 {
    n.and_then(|n| i32::try_from(n).ok()).unwrap_or(-1)
}

fn project_page(form: &SettingsForm, tab: usize, rows: &[Row]) -> Vec<Item> {
    let mut items = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let target = Target::Row(index);
        let mut item = match row {
            Row::Section(s) => Item::label(0, s),
            Row::Note(s) => Item::label(1, s),
            Row::Check { label, value, .. } => Item {
                target,
                checked: *value,
                ..Item::label(2, label)
            },
            Row::Text {
                key,
                label,
                value,
                read_only,
                max,
                upper,
            } => {
                // The original grouped color editor is represented by its
                // actual group actions below, never by a raw replacement string.
                if key == "ExtensionColors" {
                    continue;
                }
                let browse = matches!(key.as_str(), "LeftStartPath" | "RightStartPath");
                let suggestions: &[&str] = match key.as_str() {
                    "DateFormat" => &[
                        "yyyy/MM/dd",
                        "yyyy-MM-dd",
                        "M/d/yyyy",
                        "MM/dd/yyyy",
                        "dd-MMM-yyyy",
                        "MMM dd, yy",
                    ],
                    "TimeFormat" => &[
                        "HH:mm", "H:mm", "hh:mm tt", "h:mm tt", "HH:mm:ss", "H:mm:ss",
                    ],
                    _ => &[],
                };
                let (step_min, step_max) = super::numeric_range(key);
                Item {
                    target,
                    value: value.clone(),
                    read_only: *read_only,
                    max: *max,
                    upper: *upper,
                    choices: suggestions.iter().map(|s| (*s).to_owned()).collect(),
                    selected: selected_index(suggestions.iter().position(|s| *s == value.as_str())),
                    step_min,
                    step_max,
                    auxiliary: if browse {
                        caption(&form.browse_folder)
                    } else {
                        String::new()
                    },
                    action: browse.then_some(SettingsAction::BrowseText(index)),
                    ..Item::label(3, label)
                }
            }
            Row::Folder { label, value, .. } => Item {
                target,
                value: value.clone(),
                auxiliary: caption(&form.browse_folder),
                action: Some(SettingsAction::BrowseFolder(index)),
                ..Item::label(3, label)
            },
            Row::Program { label, value, .. } => Item {
                target,
                value: value.clone(),
                auxiliary: caption(&form.browse_program),
                action: Some(SettingsAction::BrowseProgram(index)),
                ..Item::label(3, label)
            },
            Row::Combo {
                label,
                choices,
                selected,
                ..
            } => Item {
                target,
                choices: choices.iter().map(|(_, s)| caption(s)).collect(),
                selected: selected_index(*selected),
                ..Item::label(4, label)
            },
            Row::Slider { label, value, .. } => Item {
                target,
                amount: *value,
                ..Item::label(5, label)
            },
            Row::FontButton { tree, label } => {
                Item::button(label, SettingsAction::ChooseFont(*tree))
            }
            Row::ColorButtons => {
                let text = rows
                    .iter()
                    .find_map(|r| match r {
                        Row::Text { key, value, .. } if key == "ExtensionColors" => {
                            Some(value.as_str())
                        }
                        _ => None,
                    })
                    .unwrap_or_default();
                let groups = color_groups(text);
                items.push(Item {
                    target: Target::ColorSelection,
                    choices: groups.iter().map(|(_, exts)| exts.join(";")).collect(),
                    swatches: groups.iter().map(|(c, _)| hex_of(colorref_of(c))).collect(),
                    selected: selected_index(form.color_selected.filter(|i| *i < groups.len())),
                    ..Item::label(4, &form.color_captions[0])
                });
                for (i, action) in [
                    (1, SettingsAction::AddColor),
                    (2, SettingsAction::EditColor),
                    (3, SettingsAction::DeleteColor),
                    (4, SettingsAction::ExportColors),
                    (5, SettingsAction::ImportColors),
                ] {
                    items.push(Item::button(&form.color_captions[i], action));
                }
                items.push(Item {
                    choices: form.basic_items.clone(),
                    swatches: (0..form.basic_items.len())
                        .map(|i| {
                            basic_color_index(i)
                                .and_then(|n| basic_color(&form.draft, n))
                                .unwrap_or_default()
                        })
                        .collect(),
                    ..Item::label(8, &form.color_captions[7])
                });
                continue;
            }
            Row::FunctionKeys => {
                let rows: Vec<_> = (0..form.function_keys.bindings.len())
                    .map(|i| form.function_keys.row(i))
                    .collect();
                let choices = rows.iter().map(|r| r[0].clone()).collect();
                let headers = form
                    .captions
                    .get("ListViewCols.lvFunctionKey")
                    .map(String::as_str)
                    .unwrap_or("Key;Name;Command")
                    .split(';')
                    .map(str::to_owned)
                    .collect();
                items.push(Item {
                    target: Target::FunctionSelection,
                    choices,
                    secondary: rows.iter().map(|r| r[1].clone()).collect(),
                    tertiary: rows.iter().map(|r| r[3].clone()).collect(),
                    headers,
                    selected: selected_index(form.function_keys.selected()),
                    ..Item::label(4, &form.tab_titles[tab])
                });
                items.push(Item::button(
                    &form
                        .language
                        .text("formPreferences.Caption.btnEditFunc", "Edit"),
                    SettingsAction::EditFunctionKey,
                ));
                items.push(Item::button(
                    &form
                        .language
                        .text("formPreferences.Caption.btnFuncDelete", "Delete"),
                    SettingsAction::ResetFunctionKey,
                ));
                continue;
            }
        };
        if let Some(key) = row_key(row) {
            item.key = key.to_owned();
        }
        items.push(item);
    }
    legacy_layout::arrange(form, tab, items)
}
#[derive(Clone, Debug)]
enum EditValue {
    Text(String),
    Check(bool),
    Choice(i32),
    Amount(f32),
}
#[derive(Clone, Debug)]
struct Edit {
    page: usize,
    target: Target,
    value: EditValue,
}
#[derive(Clone, Debug)]
struct Answer {
    page: usize,
    edits: Vec<Edit>,
    action: Option<SettingsAction>,
}

/// Apply only explicitly edited rows, never a stale clone of settings.json.
/// All conversion, range validation and saving remain in SettingsForm::commit.
fn apply_answer(form: &mut SettingsForm, answer: &Answer) -> Result<(), String> {
    if answer.action == Some(SettingsAction::Cancel) {
        return Ok(());
    }
    if answer.page >= form.tabs.len() {
        return Err("Invalid settings page".into());
    }
    // Validate every edit before mutating any row.
    for edit in &answer.edits {
        let rows = form.tabs.get(edit.page).ok_or("Invalid settings page")?;
        let valid = match (edit.target, &edit.value) {
            (Target::Row(i), EditValue::Text(s)) => match rows.get(i) {
                Some(Row::Text {
                    read_only: false,
                    max,
                    ..
                }) => s.chars().count() <= *max,
                Some(Row::Folder { .. } | Row::Program { .. }) => true,
                _ => false,
            },
            (Target::Row(i), EditValue::Check(_)) => matches!(rows.get(i), Some(Row::Check { .. })),
            (Target::Row(i), EditValue::Choice(n)) => match rows.get(i) {
                Some(Row::Combo { choices, .. }) => {
                    *n == -1 || (*n >= 0 && (*n as usize) < choices.len())
                }
                _ => false,
            },
            (Target::Row(i), EditValue::Amount(n)) => {
                n.is_finite()
                    && (0.0..=255.0).contains(n)
                    && matches!(rows.get(i), Some(Row::Slider { .. }))
            }
            (Target::ColorSelection, EditValue::Choice(n)) => {
                edit.page == 2
                    && (*n == -1
                        || (*n >= 0
                            && rows
                                .iter()
                                .find_map(|r| match r {
                                    Row::Text { key, value, .. } if key == "ExtensionColors" => {
                                        Some(color_groups(value).len())
                                    }
                                    _ => None,
                                })
                                .is_some_and(|len| (*n as usize) < len)))
            }
            (Target::FunctionSelection, EditValue::Choice(n)) => {
                edit.page == 6 && *n >= 0 && (*n as usize) < form.function_keys.bindings.len()
            }
            _ => false,
        };
        if !valid {
            return Err("Invalid settings edit".into());
        }
    }
    for edit in &answer.edits {
        match edit.target {
            Target::Row(i) => match (&mut form.tabs[edit.page][i], &edit.value) {
                (Row::Text { value, upper, .. }, EditValue::Text(s)) => {
                    *value = if *upper { s.to_uppercase() } else { s.clone() }
                }
                (Row::Folder { value, .. } | Row::Program { value, .. }, EditValue::Text(s)) => {
                    *value = s.clone()
                }
                (Row::Check { value, .. }, EditValue::Check(b)) => *value = *b,
                (Row::Combo { selected, .. }, EditValue::Choice(n)) => {
                    *selected = usize::try_from(*n).ok()
                }
                (Row::Slider { value, .. }, EditValue::Amount(n)) => *value = *n,
                _ => unreachable!("validated row type"),
            },
            Target::ColorSelection => {
                if let EditValue::Choice(n) = edit.value {
                    form.color_selected = usize::try_from(n).ok();
                }
            }
            Target::FunctionSelection => {
                if let EditValue::Choice(n) = edit.value {
                    form.function_keys
                        .grid
                        .click(n as usize, egui::Modifiers::NONE, false);
                }
            }
            Target::None => unreachable!("validated target"),
        }
    }
    if answer.edits.iter().any(|e| {
        e.page == 3
            && match e.target {
                Target::Row(i) => form.tabs[3]
                    .get(i)
                    .and_then(row_key)
                    .is_some_and(|key| matches!(key, "ShowDeleteButton" | "DefaultDeleteButton")),
                _ => false,
            }
    }) {
        delete_button_rule(&mut form.tabs[3]);
    }
    if let Some(Row::Check { value, .. }) = form.row_mut("UseNexusFileColorMap") {
        let enabled = *value;
        form.draft.set_flag("UseNexusFileColorMap", enabled);
    }
    form.tab = answer.page;
    Ok(())
}

use super::super::original_dialogs::{put_left_centered, take_dialog_char};

// Settings-only Fluent metrics: draw within the exact legacy slots rather than
// allowing widget minimum sizes to enlarge or misalign neighbouring controls.
const FIELD_HEIGHT: f32 = 30.0;
use super::super::form_widgets::{
    accent, contrast_ink, ink, mix, muted_ink, outline, panel, text_width, wrap_height,
    wrapped_job, wrapped_option,
};

#[cfg(test)]
use super::super::form_widgets::option;

fn centered_height(rect: egui::Rect, h: f32) -> egui::Rect {
    egui::Rect::from_center_size(
        rect.center(),
        egui::vec2(rect.width(), rect.height().min(h)),
    )
}
const TAB_GAP: f32 = 1.0;
const TAB_MIN_WIDTH: f32 = 44.0;
struct TabStrip {
    slots: Vec<egui::Rect>,
    width: f32,
    height: f32,
    scroll: bool,
}
fn tab_caption_job(
    ui: &egui::Ui,
    text: &str,
    width: f32,
    color: egui::Color32,
) -> egui::text::LayoutJob {
    let mut job = wrapped_job(ui, text, (width - 14.0).max(1.0), color);
    job.wrap.break_anywhere = false;
    job
}
fn tab_caption_height(ui: &egui::Ui, text: &str, width: f32) -> f32 {
    let job = tab_caption_job(ui, text, width, egui::Color32::WHITE);
    ui.fonts_mut(|f| f.layout_job(job).size().y.ceil()) + 10.0
}
fn tab_word_width(ui: &egui::Ui, text: &str) -> f32 {
    (text
        .split_whitespace()
        .map(|word| text_width(ui, word))
        .fold(0.0_f32, f32::max)
        + 18.0)
        .ceil()
        .max(TAB_MIN_WIDTH)
}

/// Tabs are navigation, not an ordinary wrapping button group. Keep them
/// on one continuous strip. Distribute the available width between tabs
/// rather than leaving gaps or wrapping an orphaned tab to another row.
/// At normal sizes permit two lines within a tab when needed; at compact
/// sizes prefer horizontal scrolling to squeezed or truncated labels.
fn tab_strip(ui: &egui::Ui, captions: &[String], width: f32) -> TabStrip {
    let width = width.max(1.0);
    if captions.is_empty() {
        return TabStrip {
            slots: Vec::new(),
            width,
            height: 0.0,
            scroll: false,
        };
    }
    let n = captions.len() as f32;
    let gaps = TAB_GAP * (n - 1.0);
    let available = (width - gaps).max(0.0);
    let compact: Vec<_> = captions
        .iter()
        .map(|s| (text_width(ui, s) + 18.0).ceil().max(TAB_MIN_WIDTH))
        .collect();
    let desired: Vec<_> = compact.iter().map(|w| w + 4.0).collect();
    let total = compact.iter().sum::<f32>();
    let height_for = |label: &str, w: f32| tab_caption_height(ui, label, w);
    let line_limit = ui.text_style_height(&egui::TextStyle::Body) * 2.0 + 12.0;
    let fitted = if total <= available {
        // All labels fit on one line. Share surplus width evenly so the
        // outer edges of the strip line up with the page frame.
        let extra = (available - total) / n;
        Some(compact.iter().map(|w| w + extra).collect::<Vec<_>>())
    } else if width >= 620.0 && available >= n * TAB_MIN_WIDTH {
        // Reserve the widest complete word. Binary-search the smallest
        // additional width that allows the caption to occupy two lines.
        // This prevents an orphaned final letter on an otherwise short tab.
        let floors: Vec<_> = captions
            .iter()
            .zip(&compact)
            .map(|(s, full)| {
                let mut lo = tab_word_width(ui, s).min(*full);
                if height_for(s, lo) <= line_limit {
                    return lo;
                }
                let mut hi = *full;
                while hi - lo > 0.5 {
                    let mid = (lo + hi) * 0.5;
                    if height_for(s, mid) <= line_limit {
                        hi = mid;
                    } else {
                        lo = mid;
                    }
                }
                hi.ceil().min(*full)
            })
            .collect();
        let minimum = floors.iter().sum::<f32>();
        if minimum > available {
            None
        } else {
            let room = (available - minimum).max(0.0);
            let ratio = (room / (total - minimum).max(1.0)).clamp(0.0, 1.0);
            let widths: Vec<_> = compact
                .iter()
                .zip(floors)
                .map(|(full, low)| low + (full - low) * ratio)
                .collect();
            captions
                .iter()
                .zip(&widths)
                .all(|(s, w)| height_for(s, *w) <= line_limit)
                .then_some(widths)
        }
    } else {
        None
    };
    let scroll = fitted.is_none();
    let widths = fitted.unwrap_or_else(|| desired.into_iter().map(|w| w.min(width)).collect());
    let mut x = 0.0;
    let mut slots = Vec::with_capacity(widths.len());
    let mut height = 30.0_f32;
    for (i, w) in widths.into_iter().enumerate() {
        let w = if !scroll && i + 1 == captions.len() {
            (width - x).max(1.0)
        } else {
            w
        };
        height = height.max(height_for(&captions[i], w));
        slots.push(egui::Rect::from_min_size(
            egui::pos2(x, 0.0),
            egui::vec2(w, 0.0),
        ));
        x += w + TAB_GAP;
    }
    for r in &mut slots {
        r.max.y = height;
    }
    let strip_width = slots.last().map_or(0.0, |r| r.right());
    TabStrip {
        slots,
        width: strip_width,
        height,
        scroll,
    }
}

/// Allocate the strip exactly once. push_id/scope also reserves layout
/// space, even when its contents only paint/interact at absolute rects.
/// Using it for each tab used to add nine phantom rows beneath the strip.
fn draw_settings_tabs(
    ui: &mut egui::Ui,
    captions: &[String],
    width: f32,
    selected: &mut usize,
) -> f32 {
    let plan = tab_strip(ui, captions, width);
    let ids: Vec<_> = (0..captions.len())
        .map(|i| ui.make_persistent_id(("settings-tab", i)))
        .collect();
    let reveal_id = ui.id().with("settings-selected-tab-v3");
    let previous = *selected;
    let reveal = ui.ctx().data_mut(|d| {
        let current = (previous, width.to_bits(), plan.width.to_bits());
        let old = d.get_temp::<(usize, u32, u32)>(reveal_id);
        d.insert_temp(reveal_id, current);
        old != Some(current)
    });
    let start = ui.cursor().min.y;
    let mut draw_row = |ui: &mut egui::Ui| {
        let (area, _) =
            ui.allocate_exact_size(egui::vec2(plan.width, plan.height), egui::Sense::hover());
        for (i, slot) in plan.slots.iter().enumerate() {
            let r = slot.translate(area.min.to_vec2());
            let response = button_with_id(ui, r, &captions[i], i == previous, ids[i], true);
            if plan.scroll && ((reveal && i == previous) || response.gained_focus()) {
                response.scroll_to_me(Some(egui::Align::Center));
            }
            if response.clicked() {
                *selected = i;
            }
        }
    };
    if plan.scroll {
        egui::ScrollArea::horizontal()
            .id_salt("fluent-tabs")
            .max_width(width)
            .max_height(plan.height + 4.0)
            .auto_shrink([false, true])
            .animated(false)
            .show(ui, draw_row);
    } else {
        draw_row(ui);
    }
    // Account for the actual scrollbar, but never reserve one row per tab.
    (ui.cursor().min.y - start - ui.spacing().item_spacing.y).max(plan.height)
}

/// Keep the standard footer width when it fits. On narrow screens share
/// space by the translated caption width rather than wasting equal padding.
fn footer_widths(measured: [f32; 3], width: f32) -> [f32; 3] {
    let available = (width - 16.0).max(0.0);
    let desired = measured.map(|w| (w + 18.0).max(96.0));
    if desired.iter().sum::<f32>() <= available {
        return desired;
    }
    let min = 24.0_f32.min(available / 3.0);
    let compact = measured.map(|w| (w + 14.0).max(min));
    let total = compact.iter().sum::<f32>();
    if total <= available {
        let t =
            ((available - total) / (desired.iter().sum::<f32>() - total).max(1.0)).clamp(0.0, 1.0);
        return std::array::from_fn(|i| compact[i] + (desired[i] - compact[i]) * t);
    }
    let room = (available - min * 3.0).max(0.0);
    let excess = (total - min * 3.0).max(1.0);
    compact.map(|w| min + (w - min) * room / excess)
}

/// Preserve full-size Fluent geometry while fitting ordinary narrow windows.
/// Keep a minimum content width for usable stepper and date/time controls;
/// below it the same page remains horizontally scrollable.
fn page_scale(width: f32) -> f32 {
    ((width - 22.0) / 553.0).clamp(1.0, 1.5)
}
fn bounded_wrap(ui: &egui::Ui, rect: egui::Rect, text: impl Into<egui::WidgetText>) -> egui::Label {
    let mut job = Arc::unwrap_or_clone(text.into().into_layout_job(
        ui.style(),
        egui::FontSelection::Default,
        egui::Align::Center,
    ));
    let row_height = ui.fonts_mut(|fonts| {
        job.sections
            .iter()
            .map(|section| fonts.row_height(&section.format.font_id))
            .fold(1.0_f32, f32::max)
    });
    let rows = (rect.height() / row_height.max(1.0)).floor().max(1.0) as usize;
    job.wrap.max_width = rect.width().max(1.0);
    job.wrap.max_rows = rows;
    job.wrap.break_anywhere = rows == 1;
    egui::Label::new(job).wrap()
}
fn chevron(ui: &egui::Ui, center: egui::Pos2, color: egui::Color32) {
    let stroke = egui::Stroke::new(1.4_f32, color);
    ui.painter().add(egui::Shape::line(
        vec![
            center + egui::vec2(-5.0, -2.5),
            center + egui::vec2(0.0, 2.5),
            center + egui::vec2(5.0, -2.5),
        ],
        stroke,
    ));
}
fn label(ui: &mut egui::Ui, rect: egui::Rect, text: &str) -> egui::Response {
    put_left_centered(ui, rect, egui::Label::new(text).truncate()).on_hover_text(text)
}
fn centered_label(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    text: egui::RichText,
    wrap: bool,
) -> egui::Response {
    let widget = if wrap {
        bounded_wrap(ui, rect, text)
    } else {
        egui::Label::new(text).truncate()
    };
    ui.put(rect, widget.halign(egui::Align::Center))
}
fn button(ui: &mut egui::Ui, rect: egui::Rect, text: &str, primary: bool) -> egui::Response {
    let id = ui.make_persistent_id(("settings-button", text));
    button_with_id(ui, rect, text, primary, id, false)
}
fn button_with_id(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    text: &str,
    primary: bool,
    id: egui::Id,
    tab: bool,
) -> egui::Response {
    let r = ui.interact(rect, id, egui::Sense::click());
    r.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), text));
    let enabled = ui.is_enabled();
    let a = accent(ui);
    let base = if primary && enabled {
        a
    } else {
        ui.visuals().widgets.inactive.bg_fill
    };
    let fill = if enabled && r.is_pointer_button_down_on() {
        mix(base, ink(ui), 0.15)
    } else if enabled && r.hovered() {
        mix(base, ink(ui), 0.08)
    } else {
        base
    };
    let border = if enabled && (r.has_focus() || primary) {
        a
    } else {
        outline(ui)
    };
    ui.painter().rect(
        rect,
        4,
        fill,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let fg = if primary && enabled {
        contrast_ink(fill)
    } else {
        muted_ink(ui)
    };
    let job = if tab {
        tab_caption_job(ui, text, rect.width(), fg)
    } else {
        wrapped_job(ui, text, (rect.width() - 14.0).max(1.0), fg)
    };
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    ui.painter_at(rect)
        .galley(rect.center() - galley.size() * 0.5, galley, fg);
    r.on_hover_text(text)
}
/// Keep keyboard navigation in the opened menu and commit only on selection.
/// Editing an arbitrary custom format remains supported.
fn format_picker(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    item: &mut Item,
    mnemonic: bool,
) -> egui::Response {
    let arrow = 30.0_f32.min(rect.width() * 0.30);
    let field = egui::Rect::from_min_max(rect.min, egui::pos2(rect.right() - arrow, rect.bottom()));
    let trigger = egui::Rect::from_min_max(egui::pos2(field.right(), rect.top()), rect.max);
    let id = ui.make_persistent_id("format-value");
    let popup_id = id.with("suggestions");
    let cursor_id = id.with("suggestion-cursor");
    let was_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
    let edit_focused = ui.memory(|m| m.has_focus(id));
    let mut cursor = ui
        .ctx()
        .data(|d| d.get_temp::<usize>(cursor_id))
        .unwrap_or(0);
    let n = item.choices.len();
    let mut accepted = None;
    if ui.is_enabled() && n > 0 && was_open {
        cursor = cursor.min(n - 1);
        let (down, up, enter, escape) = ui.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
            )
        });
        if down {
            cursor = (cursor + 1) % n;
        }
        if up {
            cursor = (cursor + n - 1) % n;
        }
        if enter {
            accepted = Some(cursor);
        }
        if escape || enter {
            egui::Popup::close_id(ui.ctx(), popup_id);
            ui.memory_mut(|m| m.request_focus(id));
        }
    }
    let trigger_focused = ui.memory(|m| m.has_focus(id.with("trigger")));
    let open = ui.is_enabled()
        && !was_open
        && (edit_focused || trigger_focused)
        && n > 0
        && ui.input_mut(|i| {
            i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)
                || i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowDown)
                || i.consume_key(egui::Modifiers::NONE, egui::Key::F4)
        });
    if let Some(i) = accepted {
        item.value = item.choices[i].clone();
    }
    // One shared outer frame and a single straight divider, like the old
    // Fluent picker. The text edit and trigger remain separate focus targets.
    let a = accent(ui);
    ui.painter()
        .rect_filled(rect, 4, ui.visuals().extreme_bg_color);
    let response = ui.interact(trigger, id.with("trigger"), egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), &item.label)
    });
    let trigger_fill = if response.hovered() || response.has_focus() {
        mix(panel(ui), a, 0.13)
    } else {
        ui.visuals().widgets.inactive.bg_fill
    };
    ui.painter().rect_filled(
        trigger.shrink2(egui::vec2(1.0, 1.0)),
        egui::CornerRadius {
            nw: 0,
            sw: 0,
            ne: 3,
            se: 3,
        },
        trigger_fill,
    );
    ui.painter().line_segment(
        [
            egui::pos2(trigger.left(), trigger.top() + 5.0),
            egui::pos2(trigger.left(), trigger.bottom() - 5.0),
        ],
        egui::Stroke::new(1.0_f32, outline(ui)),
    );
    chevron(ui, trigger.center(), muted_ink(ui));
    let edit = super::settings_edit(
        ui,
        field.shrink(1.0),
        egui::TextEdit::singleline(&mut item.value)
            .id(id)
            .char_limit(item.max)
            .frame(false),
    );
    if mnemonic {
        edit.request_focus();
    }
    if edit.gained_focus() {
        edit.scroll_to_me(None);
    }
    ui.painter().rect_stroke(
        rect,
        4,
        egui::Stroke::new(
            1.0_f32,
            if edit.has_focus() || response.has_focus() || was_open {
                a
            } else {
                outline(ui)
            },
        ),
        egui::StrokeKind::Inside,
    );
    if open || (!was_open && response.clicked()) {
        cursor = item
            .choices
            .iter()
            .position(|v| v == &item.value)
            .unwrap_or(0);
    }
    if open {
        egui::Popup::open_id(ui.ctx(), popup_id);
    }
    if ui.is_enabled() {
        egui::Popup::menu(&response)
            .id(popup_id)
            .anchor(rect)
            .width(rect.width().max(190.0))
            .gap(3.0)
            .show(|ui| {
                ui.set_min_width(rect.width().max(190.0));
                for (i, choice) in item.choices.iter().enumerate() {
                    let r = ui.selectable_label(cursor == i, choice);
                    if r.clicked() {
                        item.value = choice.clone();
                        edit.request_focus();
                        ui.close();
                    }
                }
            });
        super::super::keep_opaque(ui.ctx(), popup_id);
        ui.ctx().data_mut(|d| d.insert_temp(cursor_id, cursor));
    }
    edit
}

fn complete_row_viewport(height: f32, row_height: f32) -> f32 {
    if height < row_height {
        height.max(0.0)
    } else {
        (height / row_height).floor() * row_height
    }
}

#[test]
fn batch8641_settings_lists_fit_complete_rows_without_changing_outer_geometry() {
    for height in [0.0, 10.0, 23.0, 24.0, 45.9, 46.0, 100.0, 450.0] {
        let visible = complete_row_viewport(height, 23.0);
        assert!(visible <= height);
        if height >= 23.0 {
            assert_eq!(visible % 23.0, 0.0);
            assert!(height - visible < 23.0);
        }
    }
}

fn list(ui: &mut egui::Ui, rect: egui::Rect, item: &mut Item, action: &mut Option<SettingsAction>) {
    let header = if item.presentation == 3 {
        item.headers
            .iter()
            .take(3)
            .zip([0.16, 0.28, 0.56])
            .map(|(s, f)| wrap_height(ui, s, (rect.width() - 20.0) * f - 10.0) + 8.0)
            .fold(27.0, f32::max)
    } else {
        (wrap_height(ui, &item.label, rect.width() - 8.0) + 6.0).max(23.0)
    };
    let viewport_height = complete_row_viewport(rect.height() - header - 4.0, 23.0);
    let row_width = (rect.width()
        - 4.0
        - if item.choices.len() as f32 * 23.0 > viewport_height {
            12.0
        } else {
            0.0
        })
    .max(12.0);
    if item.presentation == 3 {
        let mut x = rect.left() + 2.0;
        for (i, title) in item.headers.iter().enumerate().take(3) {
            let w = row_width * [0.16, 0.28, 0.56][i];
            let r = egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(w, header));
            ui.painter().rect(
                r,
                0,
                ui.visuals().widgets.inactive.bg_fill,
                ui.visuals().widgets.noninteractive.bg_stroke,
                egui::StrokeKind::Inside,
            );
            let r = r.shrink2(egui::vec2(5.0, 0.0));
            put_left_centered(ui, r, bounded_wrap(ui, r, title)).on_hover_text(title);
            x += w;
        }
    } else {
        let r = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), header));
        put_left_centered(ui, r, bounded_wrap(ui, r, &item.label)).on_hover_text(&item.label);
    }
    let body = egui::Rect::from_min_max(rect.min + egui::vec2(0.0, header), rect.max);
    ui.painter().rect(
        body,
        3,
        panel(ui),
        ui.visuals().widgets.noninteractive.bg_stroke,
        egui::StrokeKind::Inside,
    );
    let mut inner = body.shrink(2.0);
    // Fit complete rows in the nested viewport. The outer list frame and
    // all surrounding controls retain their original sizes and positions.
    inner.max.y = inner.min.y + complete_row_viewport(inner.height(), 23.0);
    let mut activate = None;
    ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
        ui.set_clip_rect(ui.clip_rect().intersect(inner));
        egui::ScrollArea::vertical()
            .id_salt("rows")
            .max_height(inner.height())
            .max_width(inner.width())
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for (i, name) in item.choices.iter().enumerate() {
                    let selected = item.selected == i as i32 && item.kind != 8;
                    let (r, _) =
                        ui.allocate_exact_size(egui::vec2(row_width, 23.0), egui::Sense::hover());
                    let id = ui.make_persistent_id(("row", i));
                    let resp = ui.interact(r, id, egui::Sense::click());
                    resp.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::SelectableLabel,
                            ui.is_enabled(),
                            selected,
                            name,
                        )
                    });
                    if resp.gained_focus() {
                        resp.scroll_to_me(None);
                    }
                    if ui.is_rect_visible(r) {
                        if selected || resp.hovered() || resp.has_focus() {
                            let fill = if selected {
                                ui.visuals().selection.bg_fill
                            } else {
                                ui.visuals().widgets.hovered.bg_fill
                            };
                            ui.painter().rect_filled(r, 3, fill);
                        }
                        let mut left = r.left() + 4.0;
                        if let Some(color) = item
                            .swatches
                            .get(i)
                            .and_then(|c| ndr::styles::parse_color(c))
                        {
                            let [red, green, blue, _] = color;
                            let swatch = egui::Rect::from_center_size(
                                egui::pos2(left + 7.0, r.center().y),
                                egui::vec2(13.0, 13.0),
                            );
                            ui.painter().rect(
                                swatch,
                                1,
                                egui::Color32::from_rgb(red, green, blue),
                                ui.visuals().widgets.noninteractive.bg_stroke,
                                egui::StrokeKind::Inside,
                            );
                            left += 18.0;
                        }
                        if item.presentation == 3 {
                            let columns = [
                                name.as_str(),
                                item.secondary.get(i).map_or("", String::as_str),
                                item.tertiary.get(i).map_or("", String::as_str),
                            ];
                            let mut x = r.left();
                            for (j, text) in columns.into_iter().enumerate() {
                                let w = r.width() * [0.16, 0.28, 0.56][j];
                                label(
                                    ui,
                                    egui::Rect::from_min_size(
                                        egui::pos2(x + 4.0, r.top()),
                                        egui::vec2((w - 8.0).max(1.0), r.height()),
                                    ),
                                    text,
                                );
                                x += w;
                            }
                        } else {
                            label(
                                ui,
                                egui::Rect::from_min_max(egui::pos2(left, r.top()), r.max),
                                name,
                            );
                        }
                    }
                    if resp.clicked() {
                        resp.request_focus();
                        if item.kind != 8 {
                            item.selected = i as i32;
                        }
                    }
                    if resp.double_clicked()
                        || (resp.has_focus()
                            && ui.input_mut(|input| {
                                input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                            }))
                    {
                        activate = Some(i);
                    }
                    if resp.has_focus() && item.kind != 8 {
                        let delta = ui.input_mut(|input| {
                            if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
                                -1
                            } else if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)
                            {
                                1
                            } else {
                                0
                            }
                        });
                        if delta != 0 {
                            let next =
                                (i as i32 + delta).clamp(0, item.choices.len() as i32 - 1) as usize;
                            item.selected = next as i32;
                            ui.memory_mut(|m| {
                                m.request_focus(ui.make_persistent_id(("row", next)))
                            });
                        }
                    }
                }
            });
    });
    if let Some(i) = activate {
        if item.kind == 8 {
            *action = basic_color_index(i).map(SettingsAction::ChangeBasicColor);
        } else {
            item.selected = i as i32;
            *action = match item.target {
                Target::ColorSelection => Some(SettingsAction::ChangeColor),
                Target::FunctionSelection => Some(SettingsAction::EditFunctionKey),
                _ => None,
            };
        }
    }
}

/// A page is measured before any widget is drawn. Original group membership
/// and paired columns are retained on wide screens; on narrow screens the
/// same items become vertical rows rather than a horizontally clipped page.
#[derive(Clone, Copy, Debug)]
struct Slot {
    rect: egui::Rect,
    split: f32,
    label_h: f32,
    aux_w: f32,
    aux_h: f32,
}
impl Slot {
    fn size(w: f32, h: f32) -> Self {
        Self {
            rect: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h)),
            split: 0.0,
            label_h: 0.0,
            aux_w: 0.0,
            aux_h: 0.0,
        }
    }
    fn placed(mut self, x: f32, y: f32) -> Self {
        self.rect = self.rect.translate(egui::vec2(x, y));
        self
    }
}
fn item_slot(ui: &egui::Ui, item: &Item, width: f32, base: f32, split: f32) -> Slot {
    let w = width.max(1.0);
    let title = super::numeric_caption(&item.key, &item.label);
    let mut slot = Slot::size(w, base.max(20.0));
    let mut h = slot.rect.height();
    match item.kind {
        0 | 1 | 10 => {
            h = h.max(wrap_height(ui, &title, w - 6.0) + 6.0);
        }
        2 => {
            h = h.max(wrap_height(ui, &title, w - 32.0) + 6.0).max(24.0);
        }
        3 if item.presentation == 4 => {
            let unit = super::numeric_unit(&item.key);
            let text = format!("{} {} {}", title, item.value, unit);
            h = h.max(wrap_height(ui, &text, w - 6.0) + 6.0);
        }
        4 if item.presentation == 1 => {
            let row_h = item
                .choices
                .iter()
                .map(|s| wrap_height(ui, s, w - 32.0) + 6.0)
                .fold(24.0, f32::max);
            h = h.max(row_h * item.choices.len().max(1) as f32);
        }
        3..=5 if item.kind != 4 || item.presentation == 0 => {
            let label = item.presentation == 0 && !title.is_empty();
            let min_control = if item.kind == 3 && item.step_max > item.step_min {
                104.0
            } else {
                100.0
            };
            if label {
                // Prefer aligned label/field columns. A long label may use
                // two lines, or move above the input without shrinking it.
                let desired = (text_width(ui, &title) + 10.0).max(split);
                let side = desired.min((w - min_control - 6.0).max(0.0));
                let label_height = wrap_height(ui, &title, (side - 6.0).max(1.0)) + 6.0;
                if split > 0.0
                    && side >= 72.0
                    && label_height <= 2.0 * ui.text_style_height(&egui::TextStyle::Body) + 7.0
                {
                    slot.split = side;
                } else {
                    slot.label_h = wrap_height(ui, &title, w - 4.0) + 7.0;
                }
            }
            let control_w = w - slot.split;
            let mut control_h = FIELD_HEIGHT;
            if item.kind == 3 && !item.auxiliary.is_empty() {
                let desired = (text_width(ui, &item.auxiliary) + 20.0).max(74.0);
                if desired + 106.0 + 5.0 <= control_w {
                    slot.aux_w = desired;
                } else {
                    slot.aux_h =
                        (wrap_height(ui, &item.auxiliary, control_w - 14.0) + 8.0).max(30.0);
                    control_h += slot.aux_h + 5.0;
                }
            }
            h = h.max(slot.label_h + control_h);
            if slot.split > 0.0 {
                h = h.max(wrap_height(ui, &title, slot.split - 6.0) + 6.0);
            }
        }
        6 => {
            h = h.max(wrap_height(ui, &title, w - 14.0) + 10.0).max(30.0);
        }
        7 => {
            slot.label_h = wrap_height(ui, &title, w - 20.0) + 8.0;
            h = h.max(slot.label_h + 8.0);
        }
        8 | 4 => {
            h = h.max(135.0);
        }
        _ => {}
    }
    slot.rect.max.y = h.ceil();
    slot
}
struct PageBlock {
    index: usize,
    slot: Slot,
    children: Vec<(usize, Slot)>,
    nominal: egui::Pos2,
}
/// Insert a row below any prior row that shares its horizontal interval.
/// This shifts following rows by the measured overflow, not an arbitrary
/// language-dependent constant. Side-by-side groups don't collide.
fn pack_blocks(mut blocks: Vec<PageBlock>, stacked: bool, column_order: bool) -> Vec<PageBlock> {
    blocks.sort_by(|a, b| {
        if column_order {
            a.nominal
                .x
                .total_cmp(&b.nominal.x)
                .then(a.nominal.y.total_cmp(&b.nominal.y))
        } else {
            a.nominal
                .y
                .total_cmp(&b.nominal.y)
                .then(a.nominal.x.total_cmp(&b.nominal.x))
        }
    });
    let mut placed: Vec<PageBlock> = Vec::with_capacity(blocks.len());
    let mut remaining = blocks.into_iter().peekable();
    while let Some(first) = remaining.next() {
        let y = first.nominal.y;
        let mut band = vec![first];
        if !stacked {
            while remaining.peek().is_some_and(|b| {
                (b.nominal.y - y).abs() < 0.01
                    && band.iter().all(|a| {
                        a.nominal.x + a.slot.rect.width() <= b.nominal.x + 0.1
                            || b.nominal.x + b.slot.rect.width() <= a.nominal.x + 0.1
                    })
            }) {
                band.push(remaining.next().unwrap());
            }
        }
        let mut top = if stacked { 0.0 } else { y };
        for b in &band {
            let x = b.nominal.x;
            for other in &placed {
                let r = other.slot.rect;
                if stacked || (x < r.right() - 0.1 && x + b.slot.rect.width() > r.left() + 0.1) {
                    top = top.max(r.bottom() + 3.0);
                }
            }
        }
        for mut b in band {
            let x = b.nominal.x;
            b.slot = b.slot.placed(x, top);
            for (_, child) in &mut b.children {
                *child = child.placed(x, top);
            }
            placed.push(b);
        }
    }
    placed
}
fn responsive_page(
    ui: &egui::Ui,
    items: &[Item],
    width: f32,
    page: usize,
) -> (Vec<Option<Slot>>, f32) {
    let stacked = width < 680.0;
    let xs = page_scale(width).min((width - 6.0).max(1.0) / 553.0);
    let mut owners = vec![None; items.len()];
    let groups: Vec<_> = items
        .iter()
        .enumerate()
        .filter(|(_, i)| i.kind == 7)
        .map(|(n, _)| n)
        .collect();
    for (i, item) in items.iter().enumerate() {
        if matches!(item.kind, 7 | 9) {
            continue;
        }
        let [x, y, w, h, _] = item.geometry;
        owners[i] = groups.iter().copied().find(|&g| {
            let [gx, gy, gw, gh, _] = items[g].geometry;
            x >= gx - 0.1 && y >= gy && x + w <= gx + gw + 0.1 && y + h <= gy + gh + 0.1
        });
    }
    let mut blocks = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if owners[i].is_some() || item.kind == 9 {
            continue;
        }
        let [x, y, w, h, label] = item.geometry;
        let target_w = if stacked {
            (width - 12.0).max(1.0)
        } else {
            w * xs
        };
        let mut slot = item_slot(ui, item, target_w, h * 1.30, label * xs);
        let mut children = Vec::new();
        if item.kind == 7 {
            let heading = slot.label_h + 7.0;
            let child_blocks: Vec<_> = items
                .iter()
                .enumerate()
                .filter(|(n, _)| owners[*n] == Some(i))
                .map(|(n, c)| {
                    let [cx, cy, cw, ch, cl] = c.geometry;
                    let w = if stacked {
                        (target_w - 16.0).max(1.0)
                    } else {
                        cw * xs
                    };
                    PageBlock {
                        index: n,
                        slot: item_slot(ui, c, w, ch * 1.30, cl * xs),
                        children: Vec::new(),
                        nominal: egui::pos2(
                            if stacked { 8.0 } else { (cx - x) * xs },
                            if stacked {
                                cy - y
                            } else {
                                ((cy - y) * 1.30 - heading).max(0.0)
                            },
                        ),
                    }
                })
                .collect();
            let packed = pack_blocks(child_blocks, stacked, false);
            let mut bottom = heading;
            for b in packed {
                let child = b.slot.placed(0.0, heading);
                bottom = bottom.max(child.rect.bottom());
                children.push((b.index, child));
            }
            slot.rect.max.y = (bottom + 8.0).max(if stacked { 0.0 } else { slot.rect.height() });
        }
        blocks.push(PageBlock {
            index: i,
            slot,
            children,
            nominal: egui::pos2(
                if stacked { 6.0 } else { x * xs },
                if stacked { 0.0 } else { y * 1.30 },
            ),
        });
    }
    // Stack the file-list page's three left groups before its right group.
    // Other pages retain the original top-to-bottom order.
    if stacked && page == 0 {
        for b in &mut blocks {
            b.nominal.y = items[b.index].geometry[0] * 1000.0 + items[b.index].geometry[1];
        }
    } else if stacked {
        for b in &mut blocks {
            b.nominal.y = items[b.index].geometry[1];
        }
    }
    let packed = pack_blocks(blocks, stacked, false);
    let mut slots = vec![None; items.len()];
    let mut bottom = 0.0_f32;
    for b in packed {
        bottom = bottom.max(b.slot.rect.bottom());
        slots[b.index] = Some(b.slot);
        for (i, child) in b.children {
            slots[i] = Some(child);
        }
    }
    (slots, bottom + 8.0)
}

/// Lists already have their own row viewport. On the two list-centric
/// pages, give back some of that height before requiring a second page
/// scroll, so translated edit/import/export controls remain accessible.
fn responsive_page_for_view(
    ui: &egui::Ui,
    items: &mut [Item],
    width: f32,
    page: usize,
    height: f32,
) -> (Vec<Option<Slot>>, f32) {
    let initial = responsive_page(ui, items, width, page);
    if width < 680.0 || !matches!(page, 2 | 6) || initial.1 <= height {
        return initial;
    }
    let is_list = |i: &Item| i.kind == 8 || (i.kind == 4 && matches!(i.presentation, 2 | 3));
    let capacity = items
        .iter()
        .filter(|i| is_list(i))
        .map(|i| (i.geometry[3] - 175.0).max(0.0))
        .fold(f32::INFINITY, f32::min);
    if !capacity.is_finite() || capacity <= 0.0 {
        return initial;
    }
    let reduction = ((initial.1 - height + 6.0) / 1.30).min(capacity);
    let threshold = if page == 2 { 277.0 } else { 391.0 };
    for item in items.iter_mut() {
        if is_list(item) {
            item.geometry[3] -= reduction;
        } else if item.geometry[1] >= threshold {
            item.geometry[1] -= reduction;
        }
    }
    responsive_page(ui, items, width, page)
}

fn draw_item(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    slot: Slot,
    item: &mut Item,
    action: &mut Option<SettingsAction>,
) {
    let title = super::numeric_caption(&item.key, &item.label);
    let split = slot.split;
    let mut control = rect;
    let mut label_id = None;
    if (3..=5).contains(&item.kind) && item.presentation == 0 {
        if split > 0.0 {
            let text_rect = egui::Rect::from_min_max(
                rect.min,
                egui::pos2(rect.left() + split - 6.0, rect.bottom()),
            );
            let widget = bounded_wrap(ui, text_rect, &title);
            label_id = Some(
                put_left_centered(ui, text_rect, widget)
                    .on_hover_text(&title)
                    .id,
            );
            control.min.x += split;
        } else {
            let label_rect =
                egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), slot.label_h));
            if slot.label_h > 0.0 {
                label_id = Some(
                    put_left_centered(ui, label_rect, bounded_wrap(ui, label_rect, &title))
                        .on_hover_text(&title)
                        .id,
                );
            }
            control.min.y += slot.label_h;
        }
    }
    let mnemonic = ui.is_enabled() && item.enabled && take_dialog_char(ui.ctx(), item.mnemonic);
    match item.kind {
        0 | 1 | 10 => {
            let text = if item.kind == 1 {
                egui::RichText::new(&title)
            } else {
                egui::RichText::new(&title).strong()
            };
            if item.kind == 10
                || (item.kind == 1 && item.target == Target::None && item.geometry[2] >= 175.0)
            {
                centered_label(ui, rect, text, true).on_hover_text(&title);
            } else {
                let widget = bounded_wrap(ui, rect, text);
                put_left_centered(ui, rect, widget).on_hover_text(&title);
            }
        }
        2 => {
            if mnemonic {
                item.checked = !item.checked;
            }
            let r = wrapped_option(
                ui,
                rect,
                &title,
                item.checked,
                false,
                ui.make_persistent_id("check"),
            );
            if r.clicked() {
                item.checked = !item.checked;
            }
        }
        3 if item.presentation == 4 => {
            let unit = super::numeric_unit(&item.key);
            let text = if unit.is_empty() {
                format!("{} {}", title, item.value)
            } else {
                format!("{} {} {}", title, item.value, unit)
            };
            centered_label(ui, rect, egui::RichText::new(&text), true).on_hover_text(&text);
        }
        3 => {
            if item.presentation == 5 {
                control = rect;
            }
            let mut field = centered_height(control, FIELD_HEIGHT);
            if !item.auxiliary.is_empty() {
                let browse = if slot.aux_w > 0.0 {
                    let r = egui::Rect::from_min_max(
                        egui::pos2(field.right() - slot.aux_w, field.top()),
                        field.max,
                    );
                    field.max.x -= slot.aux_w + 5.0;
                    r
                } else {
                    let height = FIELD_HEIGHT + 5.0 + slot.aux_h;
                    let top = control.center().y - height * 0.5;
                    field = egui::Rect::from_min_size(
                        egui::pos2(control.left(), top),
                        egui::vec2(control.width(), FIELD_HEIGHT),
                    );
                    egui::Rect::from_min_size(
                        egui::pos2(control.left(), field.bottom() + 5.0),
                        egui::vec2(control.width(), slot.aux_h),
                    )
                };
                if button(ui, browse, &item.auxiliary, false).clicked() {
                    *action = item.action;
                }
            }
            if item.step_max > item.step_min {
                let h = field.height().min(30.0);
                let field =
                    egui::Rect::from_center_size(field.center(), egui::vec2(field.width(), h));
                let response = super::put_numeric_capsule(
                    ui,
                    &item.key,
                    &mut item.value,
                    field,
                    item.step_min as i64,
                    item.step_max as i64,
                );
                if mnemonic {
                    response.request_focus();
                }
                if response.gained_focus() {
                    response.scroll_to_me(None);
                }
                if let Some(id) = label_id {
                    response.clone().labelled_by(id);
                }
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    *action = Some(SettingsAction::Ok);
                }
            } else if !item.choices.is_empty() {
                let response = format_picker(ui, field, item, mnemonic);
                if let Some(id) = label_id {
                    response.clone().labelled_by(id);
                }
                if response.lost_focus()
                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    && !egui::Popup::is_any_open(ui.ctx())
                {
                    *action = Some(SettingsAction::Ok);
                }
            } else {
                let response = super::settings_edit(
                    ui,
                    field,
                    egui::TextEdit::singleline(&mut item.value)
                        .interactive(!item.read_only)
                        .char_limit(item.max)
                        .id_salt("value"),
                );
                if let Some(id) = label_id {
                    response.clone().labelled_by(id);
                }
                if mnemonic {
                    response.request_focus();
                }
                if response.gained_focus() {
                    response.scroll_to_me(None);
                }
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    *action = Some(SettingsAction::Ok);
                }
            }
        }
        4 if item.presentation == 0 => {
            let shown = usize::try_from(item.selected)
                .ok()
                .and_then(|i| item.choices.get(i))
                .map_or("", String::as_str);
            let control = centered_height(control, FIELD_HEIGHT);
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(control)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
                |ui| {
                    ui.spacing_mut().interact_size = egui::vec2(0.0, control.height());
                    ui.spacing_mut().icon_width = 16.0;
                    let combo = egui::ComboBox::from_id_salt("choice")
                        .width(control.width().max(1.0))
                        .selected_text(shown)
                        .truncate()
                        .icon(|ui, r, v, _| chevron(ui, r.center(), v.fg_stroke.color));
                    let response = combo
                        .show_opaque(ui, |ui| {
                            for (i, choice) in item.choices.iter().enumerate() {
                                ui.combo_value(&mut item.selected, i as i32, choice);
                            }
                        })
                        .response;
                    if let Some(id) = label_id {
                        response.clone().labelled_by(id);
                    }
                    if mnemonic {
                        response.request_focus();
                    }
                    if response.gained_focus() {
                        response.scroll_to_me(None);
                    }
                    response.on_hover_text(format!("{}: {}", title, shown));
                },
            );
        }
        4 if item.presentation == 1 => {
            let h = rect.height() / item.choices.len().max(1) as f32;
            for (i, choice) in item.choices.iter().enumerate() {
                let r = egui::Rect::from_min_size(
                    rect.min + egui::vec2(0.0, h * i as f32),
                    egui::vec2(rect.width(), h),
                );
                let id = ui.make_persistent_id(("radio", i));
                let response = wrapped_option(ui, r, choice, item.selected == i as i32, true, id);
                if response.clicked() {
                    item.selected = i as i32;
                }
                if response.has_focus() && ui.is_enabled() {
                    let delta = ui.input_mut(|input| {
                        if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)
                            || input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft)
                        {
                            -1
                        } else if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)
                            || input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight)
                        {
                            1
                        } else {
                            0
                        }
                    });
                    if delta != 0 {
                        let next = (i as i32 + delta).rem_euclid(item.choices.len() as i32);
                        item.selected = next;
                        ui.memory_mut(|m| {
                            m.request_focus(ui.make_persistent_id(("radio", next as usize)))
                        });
                    }
                }
            }
        }
        5 => {
            let minimum = if item.key == "WindowAlpha" { 20.0 } else { 0.0 };
            let control = centered_height(control, 24.0);
            let a = accent(ui);
            ui.spacing_mut().slider_width = control.width();
            ui.spacing_mut().interact_size = egui::vec2(0.0, 20.0);
            ui.visuals_mut().selection.bg_fill = a;
            let p = panel(ui);
            let ink_for_slider = ink(ui);
            let v = ui.visuals_mut();
            v.widgets.inactive.bg_fill = mix(p, ink_for_slider, 0.20);
            v.widgets.inactive.fg_stroke = egui::Stroke::new(2.0_f32, a);
            v.widgets.hovered.bg_fill = mix(p, a, 0.13);
            v.widgets.hovered.fg_stroke = egui::Stroke::new(2.0_f32, a);
            v.widgets.active.bg_fill = mix(p, a, 0.25);
            v.widgets.active.fg_stroke = egui::Stroke::new(2.0_f32, a);
            let r = ui.put(
                control,
                egui::Slider::new(&mut item.amount, minimum..=255.0)
                    .integer()
                    .show_value(false)
                    .trailing_fill(true),
            );
            if let Some(id) = label_id {
                r.labelled_by(id);
            }
        }
        6 => {
            if button(ui, rect, &title, false).clicked() || mnemonic {
                *action = item.action;
            }
        }
        7 => {
            let outline =
                egui::Rect::from_min_max(rect.min + egui::vec2(0.0, slot.label_h * 0.5), rect.max);
            ui.painter().rect_stroke(
                outline,
                3,
                ui.visuals().widgets.noninteractive.bg_stroke,
                egui::StrokeKind::Inside,
            );
            let fg = ui.visuals().text_color();
            let job = wrapped_job(ui, &title, rect.width() - 20.0, fg);
            let galley = ui.fonts_mut(|f| f.layout_job(job));
            let cap = egui::Rect::from_min_size(
                rect.min + egui::vec2(7.0, 0.0),
                egui::vec2(
                    (galley.size().x + 10.0).min(rect.width() - 14.0).max(1.0),
                    slot.label_h,
                ),
            );
            ui.painter().rect_filled(cap, 0, ui.visuals().window_fill());
            ui.painter_at(cap).galley(
                egui::pos2(cap.left() + 5.0, cap.center().y - galley.size().y * 0.5),
                galley,
                fg,
            );
        }
        8 | 4 => list(ui, rect, item, action),
        9 => {
            ui.painter()
                .rect_filled(rect, 0, ui.visuals().widgets.noninteractive.bg_stroke.color);
        }
        _ => {}
    }
}

/// The canonical draft is unchanged while the controls are drawn.
/// Compare directly with it instead of cloning all strings a second time
/// merely to detect whether any widget was edited this frame.
fn collect_edits(form: &SettingsForm, page: usize, items: &[Item]) -> Vec<Edit> {
    let mut edits = Vec::new();
    for item in items {
        if item.target == Target::None || !item.enabled || item.read_only {
            continue;
        }
        let change = match item.target {
            Target::Row(i) => match form.tabs[page].get(i) {
                Some(Row::Check { value, .. }) if item.checked != *value => {
                    Some(EditValue::Check(item.checked))
                }
                Some(
                    Row::Text { value, .. }
                    | Row::Folder { value, .. }
                    | Row::Program { value, .. },
                ) if &item.value != value => Some(EditValue::Text(
                    if item.upper {
                        item.value.to_uppercase()
                    } else {
                        item.value.clone()
                    }
                    .chars()
                    .take(item.max)
                    .collect(),
                )),
                Some(Row::Combo { selected, .. }) if item.selected != selected_index(*selected) => {
                    Some(EditValue::Choice(item.selected))
                }
                Some(Row::Slider { value, .. }) if item.amount != *value => {
                    Some(EditValue::Amount(item.amount.round().clamp(
                        if item.key == "WindowAlpha" { 20.0 } else { 0.0 },
                        255.0,
                    )))
                }
                _ => None,
            },
            Target::ColorSelection
                if item.selected
                    != selected_index(form.color_selected.filter(|i| *i < item.choices.len())) =>
            {
                Some(EditValue::Choice(item.selected))
            }
            Target::FunctionSelection
                if item.selected != selected_index(form.function_keys.selected()) =>
            {
                Some(EditValue::Choice(item.selected))
            }
            _ => None,
        };
        if let Some(value) = change {
            edits.push(Edit {
                page,
                target: item.target,
                value,
            });
        }
    }
    edits
}

pub(super) fn render(
    ui: &mut egui::Ui,
    form: &mut SettingsForm,
    enter: bool,
    delete: bool,
) -> Option<SettingsAction> {
    let mut action = None;
    let interactive = ui.is_enabled();
    let popup_at_start = egui::Popup::is_any_open(ui.ctx());
    let count = form.tab_titles.len().min(form.tabs.len());
    if count == 0 {
        return None;
    }
    form.tab = form.tab.min(count - 1);
    let (previous, next) = if interactive && !popup_at_start {
        ui.input_mut(|i| {
            (
                i.consume_key(
                    egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
                    egui::Key::Tab,
                ),
                i.consume_key(egui::Modifiers::CTRL, egui::Key::Tab),
            )
        })
    } else {
        (false, false)
    };
    if previous {
        form.tab = (form.tab + count - 1) % count;
    } else if next {
        form.tab = (form.tab + 1) % count;
    }
    let screen = ui.ctx().content_rect();
    let width = (screen.width() - 36.0).clamp(120.0, 840.0);
    let base_height = (screen.height() - 145.0).clamp(64.0, 590.0);
    super::super::form_widgets::apply_style(ui, true);
    ui.set_width(width);
    ui.set_max_width(width);
    let [ok, cancel, apply] = form.button_captions.clone();
    for (text, act) in [
        (&ok, SettingsAction::Ok),
        (&cancel, SettingsAction::Cancel),
        (&apply, SettingsAction::Apply),
    ] {
        if interactive
            && !popup_at_start
            && take_dialog_char(ui.ctx(), Item::label(6, text).mnemonic)
        {
            action = Some(act);
        }
    }
    for (i, title) in form.tab_titles.iter().take(count).enumerate() {
        if interactive
            && !popup_at_start
            && take_dialog_char(ui.ctx(), Item::label(6, title).mnemonic)
        {
            form.tab = i;
        }
    }
    let captions: Vec<_> = form
        .tab_titles
        .iter()
        .take(count)
        .map(|s| caption(s))
        .collect();
    let tabs_height = draw_settings_tabs(ui, &captions, width, &mut form.tab);
    let footer_captions = [caption(&cancel), caption(&ok), caption(&apply)];
    let footer_measured = std::array::from_fn(|i| text_width(ui, &footer_captions[i]));
    let footer_sizes = footer_widths(footer_measured, width);
    let footer_h = footer_captions
        .iter()
        .zip(footer_sizes)
        .map(|(s, w)| wrap_height(ui, s, w - 14.0) + 10.0)
        .fold(33.0, f32::max);
    let height =
        (base_height - (tabs_height - 30.0).max(0.0) - (footer_h - 33.0).max(0.0)).max(48.0);
    let page = form.tab;
    let mut items = project_page(form, page, &form.tabs[page]);
    let content_width = (width - 24.0).max(1.0);
    let (slots, content_height) =
        responsive_page_for_view(ui, &mut items, content_width, page, height);
    let frame = egui::Frame::new()
        .fill(ui.visuals().window_fill())
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(3)
        .inner_margin(2);
    frame.show(ui, |ui| {
        // Area uses the preceding frame's size as its maximum rect.
        // Explicitly reserve the body: switching from a shorter tab or
        // resizing from a compact screen must not trap the next page in
        // that older scroll viewport or move the confirmation buttons.
        let body_size = egui::vec2((width - 6.0).max(1.0), height);
        ui.set_min_size(body_size);
        ui.set_max_size(body_size);
        egui::ScrollArea::vertical()
            .id_salt(("fluent-page", page))
            .max_width(body_size.x)
            .max_height(body_size.y)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let (area, _) = ui.allocate_exact_size(
                    egui::vec2(content_width, content_height),
                    egui::Sense::hover(),
                );
                for (i, item) in items.iter_mut().enumerate() {
                    let Some(slot) = slots[i] else {
                        continue;
                    };
                    let r = slot.rect.translate(area.min.to_vec2());
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .id_salt(("setting", page, i))
                            .max_rect(r)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    child.set_clip_rect(ui.clip_rect().intersect(r));
                    if !item.enabled {
                        child.disable();
                    }
                    child.spacing_mut().interact_size.y =
                        child.spacing().interact_size.y.min(r.height().max(16.0));
                    draw_item(&mut child, r, slot, item, &mut action);
                }
            });
    });
    let edits = collect_edits(form, page, &items);
    if popup_at_start && action == Some(SettingsAction::Ok) {
        action = None;
    }
    if !edits.is_empty() {
        let answer = Answer {
            page,
            edits,
            action,
        };
        if let Err(e) = apply_answer(form, &answer) {
            log::error!("Invalid preferences edit: {e}");
        }
    }
    ui.allocate_ui_with_layout(
        egui::vec2(width, footer_h),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for (i, (act, primary)) in [
                (SettingsAction::Cancel, false),
                (SettingsAction::Ok, true),
                (SettingsAction::Apply, false),
            ]
            .into_iter()
            .enumerate()
            {
                let (r, _) = ui.allocate_exact_size(
                    egui::vec2(footer_sizes[i], footer_h),
                    egui::Sense::hover(),
                );
                if button(ui, r, &footer_captions[i], primary).clicked() {
                    action = Some(act);
                }
            }
        },
    );
    if interactive && action.is_none() && !popup_at_start && !egui::Popup::is_any_open(ui.ctx()) {
        if delete && page == 6 && !ui.ctx().wants_keyboard_input() {
            action = Some(SettingsAction::ResetFunctionKey);
        } else if enter && !ui.ctx().wants_keyboard_input() {
            action = Some(if page == 6 {
                SettingsAction::EditFunctionKey
            } else {
                SettingsAction::Ok
            });
        }
    }
    if interactive { action } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn form(code: &str) -> SettingsForm {
        let resources = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Resources");
        let lang = compat::Language::load(&resources.join("Languages"), code);
        SettingsForm::new(&ndr::settings::Settings::default(), &lang, &resources)
    }
    fn locate(form: &SettingsForm, key: &str) -> (usize, usize) {
        form.tabs
            .iter()
            .enumerate()
            .find_map(|(p, rows)| {
                rows.iter()
                    .position(|r| row_key(r) == Some(key))
                    .map(|i| (p, i))
            })
            .expect("existing setting")
    }
    fn key(key: egui::Key, mods: egui::Modifiers) -> Vec<egui::Event> {
        [true, false]
            .into_iter()
            .map(|pressed| egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: mods,
            })
            .collect()
    }
    fn picker_frame(
        ctx: &egui::Context,
        item: &mut Item,
        events: Vec<egui::Event>,
        focus: bool,
    ) -> egui::Id {
        let mut id = egui::Id::NULL;
        let _ = ctx.run(
            egui::RawInput {
                focused: true,
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(640., 480.),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(240., 28.), egui::Sense::hover());
                    id = format_picker(ui, rect, item, focus).id;
                });
            },
        );
        id
    }
    #[test]
    fn batch3321_format_picker_keyboard_cancel_and_accept() {
        let ctx = egui::Context::default();
        let mut item = Item {
            kind: 3,
            label: "Date format".into(),
            value: "custom".into(),
            choices: vec![
                "yyyy/MM/dd".into(),
                "yyyy-MM-dd".into(),
                "dd-MMM-yyyy".into(),
            ],
            ..Default::default()
        };
        let id = picker_frame(&ctx, &mut item, vec![], true);
        picker_frame(&ctx, &mut item, vec![], false);
        let menu = id.with("suggestions");
        picker_frame(
            &ctx,
            &mut item,
            key(egui::Key::F4, egui::Modifiers::NONE),
            false,
        );
        assert!(
            egui::Popup::is_id_open(&ctx, menu),
            "F4 opens the format menu"
        );
        picker_frame(
            &ctx,
            &mut item,
            key(egui::Key::ArrowDown, egui::Modifiers::NONE),
            false,
        );
        assert_eq!(item.value, "custom", "arrow navigation must not edit text");
        picker_frame(
            &ctx,
            &mut item,
            key(egui::Key::Escape, egui::Modifiers::NONE),
            false,
        );
        assert!(!egui::Popup::is_id_open(&ctx, menu));
        assert_eq!(item.value, "custom", "Escape preserves custom format");
        picker_frame(&ctx, &mut item, vec![], true);
        picker_frame(
            &ctx,
            &mut item,
            key(egui::Key::F4, egui::Modifiers::NONE),
            false,
        );
        assert!(egui::Popup::is_id_open(&ctx, menu));
        picker_frame(
            &ctx,
            &mut item,
            key(egui::Key::ArrowDown, egui::Modifiers::NONE),
            false,
        );
        picker_frame(
            &ctx,
            &mut item,
            key(egui::Key::Enter, egui::Modifiers::NONE),
            false,
        );
        assert!(!egui::Popup::is_id_open(&ctx, menu));
        assert_eq!(item.value, "yyyy-MM-dd");
    }

    #[test]
    fn batch3322_disabled_settings_cannot_change_tab_or_accept() {
        let ctx = egui::Context::default();
        let mut form = form("en");
        let initial = form.commit().unwrap().values;
        let events = key(egui::Key::Tab, egui::Modifiers::CTRL);
        let _ = ctx.run(
            egui::RawInput {
                focused: true,
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1100., 800.),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.disable();
                    assert_eq!(render(ui, &mut form, true, true), None);
                });
            },
        );
        assert_eq!(form.tab, 0);
        assert_eq!(form.commit().unwrap().values, initial);
    }

    #[test]
    fn batch3323_settings_page_keyboard_cycles_both_directions() {
        let ctx = egui::Context::default();
        let mut form = form("en");
        let original = form.commit().unwrap().values;
        let mut frame = |events: Vec<egui::Event>| {
            let _ = ctx.run(
                egui::RawInput {
                    focused: true,
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1100., 800.),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        assert_eq!(render(ui, &mut form, false, false), None);
                    });
                },
            );
            form.tab
        };
        assert_eq!(frame(vec![]), 0);
        assert_eq!(frame(key(egui::Key::Tab, egui::Modifiers::CTRL)), 1);
        assert_eq!(
            frame(key(
                egui::Key::Tab,
                egui::Modifiers::CTRL | egui::Modifiers::SHIFT
            )),
            0
        );
        assert_eq!(
            frame(key(
                egui::Key::Tab,
                egui::Modifiers::CTRL | egui::Modifiers::SHIFT
            )),
            8
        );
        assert_eq!(frame(key(egui::Key::Tab, egui::Modifiers::CTRL)), 0);
        assert_eq!(form.commit().unwrap().values, original);
    }

    #[test]
    fn batch3324_accesskit_exports_settings_buttons_and_control_roles() {
        use egui::accesskit::Role;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut form = form("en");
        let cancel = caption(&form.button_captions[1]);
        for page in 0..form.tabs.len() {
            form.tab = page;
            let mut update = None;
            for _ in 0..3 {
                let out = ctx.run(
                    egui::RawInput {
                        focused: true,
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(1400., 850.),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            assert_eq!(render(ui, &mut form, false, false), None);
                        });
                    },
                );
                update = out.platform_output.accesskit_update;
            }
            let tree = update.expect("settings must produce an accessibility update");
            assert!(
                tree.nodes
                    .iter()
                    .any(|(_, n)| n.role() == Role::Button && n.label() == Some(cancel.as_str())),
                "Cancel missing on page {page}"
            );
            assert!(
                tree.nodes.iter().any(|(id, _)| *id == tree.focus),
                "focus node absent on page {page}"
            );
            if page == 0 {
                assert!(
                    tree.nodes.iter().any(|(_, n)| n.role() == Role::CheckBox),
                    "checkbox role missing"
                );
                assert!(
                    tree.nodes.iter().any(|(_, n)| n.role() == Role::TextInput),
                    "text edit role missing"
                );
            }
        }
    }

    #[test]
    fn batch3491_settings_edit_detection_preserves_unchanged_draft() {
        let mut form = form("en");
        for page in 0..form.tabs.len() {
            let items = project_page(&form, page, &form.tabs[page]);
            assert!(collect_edits(&form, page, &items).is_empty(), "page {page}");
        }
        let (page, row) = locate(&form, "ShowIcons");
        let mut items = project_page(&form, page, &form.tabs[page]);
        let check = items
            .iter_mut()
            .find(|item| item.target == Target::Row(row))
            .unwrap();
        check.checked = !check.checked;
        let expected = check.checked;
        let edits = collect_edits(&form, page, &items);
        assert_eq!(edits.len(), 1);
        apply_answer(
            &mut form,
            &Answer {
                page,
                edits,
                action: None,
            },
        )
        .unwrap();
        assert!(matches!(&form.tabs[page][row],Row::Check{value,..} if *value==expected));
        assert!(collect_edits(&form, page, &items).is_empty());
        let (page, row) = locate(&form, "DateFormat");
        let mut items = project_page(&form, page, &form.tabs[page]);
        let field = items
            .iter_mut()
            .find(|item| item.target == Target::Row(row))
            .unwrap();
        field.value = "yyyy.MM.dd".into();
        let edits = collect_edits(&form, page, &items);
        assert_eq!(edits.len(), 1);
        apply_answer(
            &mut form,
            &Answer {
                page,
                edits,
                action: None,
            },
        )
        .unwrap();
        assert!(matches!(&form.tabs[page][row],Row::Text{value,..} if value=="yyyy.MM.dd"));
    }

    #[test]
    fn batch3492_settings_modal_size_stable_across_pages_and_resize() {
        let ctx = egui::Context::default();
        let id = egui::Id::new("settings-size-regression");
        let mut form = form("en");
        let frame = |form: &mut SettingsForm, screen: egui::Vec2| {
            let mut rect = egui::Rect::NOTHING;
            let _ = ctx.run(
                egui::RawInput {
                    focused: true,
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
                    ..Default::default()
                },
                |ctx| {
                    rect = egui::Modal::new(id)
                        .show(ctx, |ui| {
                            render(ui, form, false, false);
                        })
                        .response
                        .rect;
                },
            );
            rect
        };
        let mut heights = Vec::new();
        for page in [1, 0, 8, 2, 6, 7, 0] {
            form.tab = page;
            frame(&mut form, egui::vec2(1400., 850.));
            let rect = frame(&mut form, egui::vec2(1400., 850.));
            heights.push(rect.height());
        }
        assert!(
            heights.iter().all(|h| (*h - heights[0]).abs() <= 2.0),
            "{heights:?}"
        );
        assert!(heights[0] > 610.0, "{heights:?}");
        frame(&mut form, egui::vec2(640., 480.));
        let small = frame(&mut form, egui::vec2(640., 480.));
        assert!(small.height() <= 480.0, "{small:?}");
        frame(&mut form, egui::vec2(1400., 850.));
        let grown = frame(&mut form, egui::vec2(1400., 850.));
        assert!(
            (grown.height() - heights[0]).abs() <= 2.0,
            "{grown:?}, {heights:?}"
        );
    }

    #[test]
    fn batch3781_compact_page_width_preserves_control_minimum() {
        for width in [560.0_f32, 604.0, 740.0, 840.0] {
            let x = page_scale(width);
            assert!(553.0 * x <= width - 6.0, "width={width}, scale={x}");
            assert!((145.0 - 62.0) * x >= 83.0);
        }
        assert_eq!(page_scale(300.0), 1.0);
        assert_eq!(footer_widths([20., 30., 40.], 560.), [96.; 3]);
        assert_eq!(footer_widths([20., 30., 150.], 560.), [96., 96., 168.]);
        let compact = footer_widths([20., 30., 150.], 250.);
        assert!(compact[2] > compact[1] && compact[1] > compact[0]);
        assert!(compact.iter().sum::<f32>() <= 234.01);
        assert!((page_scale(840.) - (840. - 22.) / 553.).abs() < 0.0001);
    }
    #[test]
    fn batch3782_wrapped_labels_respect_the_vertical_slot() {
        let ctx = egui::Context::default();
        let full = "A long translated label with several words that cannot fit in one line";
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let row = ui.text_style_height(&egui::TextStyle::Body);
                for count in [1, 2, 3] {
                    let rect = egui::Rect::from_min_size(
                        ui.cursor().min,
                        egui::vec2(90., row * count as f32 + 0.1),
                    );
                    let widget = bounded_wrap(ui, rect, full);
                    let response = put_left_centered(ui, rect, widget);
                    assert!(
                        response.rect.height() <= rect.height() + 1.0,
                        "{:?} {:?}",
                        response.rect,
                        rect
                    );
                }
            });
        });
    }
    #[test]
    fn responsive_settings_slots_do_not_overlap_or_drop_controls_all_locales() {
        for &(locale, _) in ndr::compat::BUILTIN_LANGUAGES {
            let form = form(locale);
            let ctx = egui::Context::default();
            super::super::super::set_app_fonts(&ctx, None, false, 1.0, locale);
            let _=ctx.run(egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1400.0,850.0))),..Default::default()},|ctx|{
                egui::CentralPanel::default().show(ctx,|ui|{
                    super::super::super::form_widgets::apply_style(ui,true);
                    let captions:Vec<_>=form.tab_titles.iter().map(|s|caption(s)).collect();
                    for width in [272.0,420.0,576.0,704.0,816.0]{
                        let plan=tab_strip(ui,&captions,width);
                        assert_eq!(plan.slots.len(),captions.len());
                        assert_eq!(plan.scroll,plan.width>width+0.1,"{locale}:{width}");
                        if !plan.scroll{assert!((plan.width-width).abs()<0.1,"{locale}:{width}");}
                        for (i,r) in plan.slots.iter().enumerate(){
                            assert_eq!(r.top(),0.0);assert_eq!(r.bottom(),plan.height);
                            assert!(r.width()<=width+0.1&&r.width()>=TAB_MIN_WIDTH-0.1);
                            assert!(r.height()+0.1>=tab_caption_height(ui,&captions[i],r.width()));
                            if !plan.scroll||tab_word_width(ui,&captions[i])<=width{assert!(r.width()+0.1>=tab_word_width(ui,&captions[i]),"{locale}:{width} word split: {}",captions[i]);}
                            if i>0{assert!((r.left()-plan.slots[i-1].right()-TAB_GAP).abs()<0.1);}
                        }
                        for page in 0..form.tabs.len(){
                            let mut items=project_page(&form,page,&form.tabs[page]);let (slots,height)=responsive_page_for_view(ui,&mut items,width,page,550.0);
                            for (i,item) in items.iter().enumerate(){
                                if item.kind==9{continue;}let slot=slots[i].unwrap();let r=slot.rect;
                                assert!(r.is_positive()&&r.left()>=0.0&&r.right()<=width+0.1&&r.bottom()<=height+0.1,"{locale}:{page}:{width} {} {r:?}",item.key);
                                for j in 0..i{let Some(other)=slots[j]else{continue;};let overlap=r.intersect(other.rect);
                                    if overlap.width()>0.1&&overlap.height()>0.1{
                                        assert!((item.kind==7&&r.contains_rect(other.rect))||(items[j].kind==7&&other.rect.contains_rect(r)),"{locale}:{page}:{width} {} {} {r:?} {:?}",item.label,items[j].label,other.rect);
                                    }
                                }
                                if slot.split>0.0{assert!(r.width()-slot.split>=99.0);}
                                if slot.aux_w>0.0{assert!(r.width()-slot.split-slot.aux_w>=111.0);}
                                if item.kind==2{assert!(r.height()+0.1>=wrap_height(ui,&item.label,r.width()-30.0)+2.0);}
                            }
                        }
                    }
                    let long=Item{kind:3,label:"An exceptionally long translated settings label with an unbroken word ".repeat(6),auxiliary:"Browse for a translated directory path ".repeat(3),geometry:[0.0,0.0,145.0,19.0,70.0],..Default::default()};
                    let slot=item_slot(ui,&long,200.0,25.0,70.0);assert_eq!(slot.split,0.0);assert!(slot.label_h>50.0&&slot.aux_h>30.0&&slot.rect.height()>=slot.label_h+FIELD_HEIGHT+slot.aux_h+5.0);
                });
            });
        }
    }

    #[test]
    fn settings_tab_strip_has_no_phantom_rows_and_keeps_selection_visible() {
        let ctx = egui::Context::default();
        let form = form("ru");
        super::super::super::set_app_fonts(&ctx, None, false, 1.0, "ru");
        let captions: Vec<_> = form.tab_titles.iter().map(|s| caption(s)).collect();
        let mut selected = 0;
        let mut last_id = egui::Id::NULL;
        let mut frame = |width: f32, selection: &mut usize, events: Vec<egui::Event>| {
            let _ = ctx.run(
                egui::RawInput {
                    focused: true,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width + 20.0, 480.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        super::super::super::form_widgets::apply_style(ui, true);
                        ui.set_width(width);
                        ui.set_max_width(width);
                        last_id = ui.make_persistent_id(("settings-tab", captions.len() - 1));
                        let plan = tab_strip(ui, &captions, width);
                        let before = ui.cursor().min.y;
                        let h = draw_settings_tabs(ui, &captions, width, selection);
                        let consumed = ui.cursor().min.y - before;
                        let gutter = if plan.scroll {
                            ui.spacing().scroll.bar_width
                                + ui.spacing().scroll.bar_inner_margin
                                + ui.spacing().scroll.bar_outer_margin
                                + 6.0
                        } else {
                            0.0
                        };
                        assert!(
                            consumed <= plan.height + gutter + ui.spacing().item_spacing.y + 1.0,
                            "width={width}, consumed={consumed}, planned={}",
                            plan.height
                        );
                        assert!(h >= plan.height - 0.1);
                    });
                },
            );
            ctx.read_response(last_id)
                .expect("last tab keeps stable response identity")
        };
        for _ in 0..3 {
            frame(840.0, &mut selected, vec![]);
        }
        selected = captions.len() - 1;
        let mut last = frame(444.0, &mut selected, vec![]);
        for _ in 0..4 {
            last = frame(444.0, &mut selected, vec![]);
        }
        assert!(
            last.interact_rect.contains_rect(last.rect),
            "selected tab not revealed: {:?} {:?}",
            last.rect,
            last.interact_rect
        );
        // The selected tab stays intact when expanding. Clicking it from a
        // different selection must still change the actual selected index.
        selected = 0;
        // Egui hit-testing uses the preceding completed frame. Settle the
        // expanded strip before using its new on-screen coordinates.
        let mut last = frame(840.0, &mut selected, vec![]);
        for _ in 0..3 {
            last = frame(840.0, &mut selected, vec![]);
        }
        assert!(
            last.rect.right() > 800.0 && last.interact_rect.contains_rect(last.rect),
            "expanded last tab: {:?} {:?}",
            last.rect,
            last.interact_rect
        );
        let point = last.rect.center();
        let pointer = |pressed| egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(
            840.0,
            &mut selected,
            vec![egui::Event::PointerMoved(point), pointer(true)],
        );
        frame(840.0, &mut selected, vec![pointer(false)]);
        assert_eq!(selected, captions.len() - 1);
    }

    #[test]
    fn settings_control_geometry_is_balanced() {
        let form = form("en");
        let items = project_page(&form, 0, &form.tabs[0]);
        let geometry = |key: &str| items.iter().find(|i| i.key == key).unwrap().geometry;
        let left = geometry("ListLineSpace");
        let right = geometry("ThumbnailSize");
        assert_eq!(
            &left[1..],
            &right[1..],
            "paired numeric controls must share the same height, span and label width"
        );
        for key in [
            "ViewStyle",
            "AlwaysShowFolderSize",
            "AutoFolderSize",
            "ScrollStep",
            "SortMode",
            "SortDescending",
            "ShowHiddenFiles",
            "ColumnCount",
        ] {
            let l = geometry(&format!("Left{key}"));
            let r = geometry(&format!("Right{key}"));
            assert_eq!(&l[1..], &r[1..], "paired pane rows: {key}");
        }
        let row = egui::Rect::from_min_size(egui::pos2(8.0, 12.0), egui::vec2(130.0, 40.0));
        let control = centered_height(row, FIELD_HEIGHT);
        assert_eq!(control.center(), row.center());
        assert_eq!(control.width(), row.width());
        assert_eq!(control.height(), FIELD_HEIGHT);
        assert!(row.contains_rect(control));
        assert_eq!(
            contrast_ink(egui::Color32::from_rgb(0x58, 0xa6, 0xff)),
            egui::Color32::from_gray(12)
        );
        assert_eq!(
            contrast_ink(egui::Color32::from_rgb(0x24, 0x5f, 0xad)),
            egui::Color32::WHITE
        );
    }

    #[test]
    fn settings_option_click_and_disabled_state() {
        let ctx = egui::Context::default();
        let id = egui::Id::new("polish-check-test");
        let pos = egui::pos2(48.0, 40.0);
        let rect = egui::Rect::from_min_size(egui::pos2(10.0, 25.0), egui::vec2(220.0, 30.0));
        let mut checked = false;
        let mut frame = |events: Vec<egui::Event>, enabled: bool| {
            let _ = ctx.run(
                egui::RawInput {
                    focused: true,
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(400.0, 200.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.add_enabled_ui(enabled, |ui| {
                            if option(ui, rect, "Show icons", checked, false, id).clicked() {
                                checked = !checked;
                            }
                        });
                    });
                },
            );
            checked
        };
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        assert!(!frame(vec![], true));
        assert!(!frame(
            vec![egui::Event::PointerMoved(pos), press(true)],
            true
        ));
        assert!(frame(vec![press(false)], true));
        assert!(frame(vec![], false));
        assert!(frame(
            vec![egui::Event::PointerMoved(pos), press(true)],
            false
        ));
        assert!(frame(vec![press(false)], false));
    }

    #[test]
    fn fluent_projection_covers_real_rows_all_languages() {
        let resources = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Resources");

        let languages = available_languages(&resources);
        assert_eq!(
            languages.len(),
            40,
            "all shipped language catalogs must be exercised"
        );
        for (code, _) in languages {
            let form = form(&code);
            let pages: Vec<_> = form
                .tabs
                .iter()
                .enumerate()
                .map(|(p, rows)| project_page(&form, p, rows))
                .collect();
            assert_eq!(pages.len(), 9, "{code}");
            assert_eq!(form.tab_titles.len(), 9, "{code}");
            // Test the actual Fluent projection, not just the settings
            // model: the old disabled archive controls were decorations.
            assert_eq!(
                pages[4].iter().filter(|i| i.kind == 7).count(),
                1,
                "{code}: obsolete group"
            );
            let programs: Vec<_> = pages[4].iter().filter(|i| i.kind == 3).collect();
            assert_eq!(programs.len(), 2, "{code}: obsolete archive path fields");
            assert!(
                programs.iter().all(|i| i.enabled
                    && !i.read_only
                    && i.geometry[1] < 100.0
                    && matches!(i.key.as_str(), "TextViewerPath" | "TextEditorPath")),
                "{code}: text programs must occupy the first group"
            );
            assert!(
                pages[3]
                    .iter()
                    .filter(|i| i.kind == 2)
                    .all(|i| i.target != Target::None),
                "{code}: obsolete disabled option"
            );
            assert_ne!(
                form.tab_titles[8], "NDR",
                "{code}: missing laboratory translation"
            );
            for (p, items) in pages.iter().enumerate() {
                for item in items {
                    let [x, y, w, h, label] = item.geometry;
                    assert!(
                        item.geometry.iter().all(|v| v.is_finite())
                            && x >= 0.0
                            && y >= 0.0
                            && w > 0.0
                            && h > 0.0
                            && label >= 0.0
                            && label <= w
                            && x + w <= 553.01,
                        "{code}: invalid page {p} geometry for {}: {:?}",
                        item.key,
                        item.geometry
                    );
                }
            }
            for (p, rows) in form.tabs.iter().enumerate() {
                for (i, row) in rows.iter().enumerate() {
                    if row_key(row).is_some_and(|key| key != "ExtensionColors") {
                        assert!(
                            pages[p].iter().any(|item| item.target == Target::Row(i)),
                            "{code}: page {p} row {i}"
                        );
                    }
                }
            }
            assert!(
                pages[2]
                    .iter()
                    .any(|item| item.action == Some(SettingsAction::ImportColors))
            );
            assert!(
                pages[6]
                    .iter()
                    .any(|item| item.action == Some(SettingsAction::EditFunctionKey))
            );
        }
    }
    #[test]
    fn fluent_edits_use_existing_commit_and_cancel_is_nonmutating() {
        let mut form = form("en");
        let baseline = form.commit().unwrap().values;
        let (p, i) = locate(&form, "ShowIcons");
        let old = match &form.tabs[p][i] {
            Row::Check { value, .. } => *value,
            _ => panic!(),
        };
        let mut answer = Answer {
            page: p,
            edits: vec![Edit {
                page: p,
                target: Target::Row(i),
                value: EditValue::Check(!old),
            }],
            action: Some(SettingsAction::Cancel),
        };
        apply_answer(&mut form, &answer).unwrap();
        assert_eq!(form.commit().unwrap().values, baseline);
        answer.action = Some(SettingsAction::Ok);
        apply_answer(&mut form, &answer).unwrap();
        let committed = form.commit().unwrap();
        assert_eq!(committed.flag("ShowIcons", old), !old);
        let mut expected = baseline;
        expected.insert("ShowIcons".into(), json!(!old));
        assert_eq!(committed.values, expected);
    }
    #[test]
    fn fluent_rejects_invalid_edit_before_mutating_any_row() {
        let mut form = form("en");
        let baseline = form.commit().unwrap().values;
        let (p, i) = locate(&form, "ShowIcons");
        let answer = Answer {
            page: p,
            edits: vec![
                Edit {
                    page: p,
                    target: Target::Row(i),
                    value: EditValue::Check(false),
                },
                Edit {
                    page: p,
                    target: Target::Row(i),
                    value: EditValue::Text("bad".into()),
                },
            ],
            action: Some(SettingsAction::Apply),
        };
        assert!(apply_answer(&mut form, &answer).is_err());
        assert_eq!(form.commit().unwrap().values, baseline);
    }
    #[test]
    fn fluent_preserves_shortcut_and_color_action_routes() {
        let mut form = form("en");
        let selected = Answer {
            page: 6,
            edits: vec![Edit {
                page: 6,
                target: Target::FunctionSelection,
                value: EditValue::Choice(3),
            }],
            action: Some(SettingsAction::EditFunctionKey),
        };
        apply_answer(&mut form, &selected).unwrap();
        assert_eq!(form.function_keys.selected(), Some(3));
        let invalid = Answer {
            page: 2,
            edits: vec![Edit {
                page: 2,
                target: Target::ColorSelection,
                value: EditValue::Choice(i32::MAX),
            }],
            action: Some(SettingsAction::ChangeColor),
        };
        assert!(apply_answer(&mut form, &invalid).is_err());
    }

    #[test]
    fn repeated_preferences_draft_commits_and_cancels_are_isolated() {
        let mut form = form("ko");
        let baseline = form.commit().unwrap().values;
        let (p, i) = locate(&form, "ShowIcons");
        let original = matches!(&form.tabs[p][i], Row::Check { value: true, .. });
        for round in 0..100 {
            let cancelled = round % 2 == 0;
            let answer = Answer {
                page: p,
                edits: vec![Edit {
                    page: p,
                    target: Target::Row(i),
                    value: EditValue::Check(!original),
                }],
                action: Some(if cancelled {
                    SettingsAction::Cancel
                } else {
                    SettingsAction::Apply
                }),
            };
            apply_answer(&mut form, &answer).unwrap();
            assert_eq!(
                form.commit().unwrap().flag("ShowIcons", original),
                if cancelled { original } else { !original }
            );
            apply_answer(
                &mut form,
                &Answer {
                    page: p,
                    edits: vec![Edit {
                        page: p,
                        target: Target::Row(i),
                        value: EditValue::Check(original),
                    }],
                    action: Some(SettingsAction::Apply),
                },
            )
            .unwrap();
            assert_eq!(form.commit().unwrap().values, baseline);
        }
    }
}
