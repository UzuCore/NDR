//! C# AdvancedRenameWindow (advanced rename): choose an action -> target and values -> add, the applied list (delete/up/down), macros (advrename.save),
//! preview (first 500), rename after a confirmation box. Rules are compat::rename_with_rules (C# AdvancedRenameService.Preview).
use super::original_dialogs::{DialogKind, DialogResult, glyph_texture};
use super::*;
use compat::RenameRule;
use ndr::msgbox::{IDYES, MB_ICONEXCLAMATION, MB_ICONQUESTION, MB_OK, MB_YESNO};
use ndr::rename_macros::{self as macros, RenameMacro};

/// Glyph.Data of sbtnSave and sbtnDelete in the original TfAdvRename DFM (the BMP part of a TBitmap stream, 16x16, 8-bit).
const SAVE_GLYPH: &[u8] = include_bytes!("glyphs/advrename-save.bmp");
const DELETE_GLYPH: &[u8] = include_bytes!("glyphs/advrename-delete.bmp");

#[derive(Clone, Debug)]
pub(super) struct RenameForm {
    pub paths: Vec<PathBuf>,
    pub dirs: Vec<bool>,
    pub rules: Vec<RenameRule>,
    pub selected_rule: Option<usize>,
    pub editor: RenameRule,
    /// Text of the position, count, start, step and digits fields.
    pub numbers: [String; 5],
    pub macros: Vec<RenameMacro>,
    /// None = "Custom".
    pub macro_name: Option<String>,
    /// Row chosen in lvPreview (original lvPreviewKeyDown: Ctrl+C = that row's original name to the clipboard).
    pub preview_selected: Option<usize>,
    /// Selected section on a compact viewport; stays local to this dialog.
    pub compact_page: usize,
}

fn text(language: &compat::Language, key: &str, fallback: &str) -> String {
    language.text(&format!("formAdvRename.{key}"), fallback)
}

fn choices(
    language: &compat::Language,
    key: &str,
    fallback: &str,
    values: &[&'static str],
) -> Vec<(&'static str, String)> {
    let labels = text(language, key, fallback);
    let labels: Vec<&str> = labels.split(';').collect();
    values
        .iter()
        .enumerate()
        .map(|(i, v)| {
            (
                *v,
                labels
                    .get(i)
                    .map_or_else(|| (*v).to_owned(), |l| l.replace('&', "")),
            )
        })
        .collect()
}

fn action_choices(language: &compat::Language) -> Vec<(&'static str, String)> {
    [
        ("Insert", "TabSheet.tsInsert", "Insert"),
        ("Replace", "TabSheet.tsReplace", "Find/Replace"),
        ("Delete", "TabSheet.tsDelete", "Delete"),
        ("Case", "TabSheet.tsCase", "Case"),
        ("Number", "TabSheet.tsNumbering", "Numbering"),
        ("Extension", "TabSheet.tsExtension", "Extension"),
    ]
    .iter()
    .map(|(v, k, f)| (*v, text(language, k, f)))
    .collect()
}

/// PositionChoices.
fn position_choices(language: &compat::Language, action: &str) -> Vec<(&'static str, String)> {
    let item = |value: &'static str, key: &str, fallback: &str| {
        (value, text(language, key, fallback).replace('&', ""))
    };
    match action {
        "Insert" => vec![
            item("Prefix", "Caption.rbInsertLocFirst", "Prefix"),
            item("Suffix", "Caption.rbInsertLocLast", "Suffix"),
            item("Position", "Caption.rbInsertLocPos", "Position"),
        ],
        "Number" => vec![
            item("Prefix", "Caption.rbNumLocFirst", "Prefix"),
            item("Suffix", "Caption.rbNumLocLast", "Suffix"),
            item("Position", "Caption.rbNumLocPos", "Position"),
        ],
        _ => vec![
            item("First", "Caption.rbReplaceFirst", "First occurrence"),
            item("Last", "Caption.rbReplaceLast", "Last occurrence"),
            item("All", "Caption.rbReplaceAll", "All occurrences"),
        ],
    }
}

fn combo(
    ui: &mut egui::Ui,
    id: &str,
    value: &mut String,
    options: &[(&'static str, String)],
    width: f32,
) -> bool {
    let shown = options
        .iter()
        .find(|(v, _)| *v == value.as_str())
        .map_or_else(|| value.clone(), |(_, l)| l.clone());
    let mut changed = false;
    let response = egui::ComboBox::from_id_salt(id)
        .width(width)
        .selected_text(&shown)
        .truncate()
        .show_opaque(ui, |ui| {
            for (option, label) in options {
                if ui
                    .selectable_label(value.as_str() == *option, label)
                    .clicked()
                {
                    *value = (*option).to_owned();
                    changed = true;
                }
            }
        })
        .response;
    response.on_hover_text(shown);
    changed
}

/// Original FUN_0041830c (rule list row): "action (description)" + " - extension"/" - name". Action names are ADVRENAME_ACTIONS split on ';',
/// descriptions use the same translated field labels as the rule editor.
/// Numbering 0x46c170, ChangeExtension 0x46c7ec. Long text is cut with lstrcpynW and gets "..." when longer than the limit.
pub(super) fn rule_display(rule: &RenameRule, language: &compat::Language) -> String {
    let actions = language.text(
        "RES.ADVRENAME_ACTIONS",
        "Insert;Find/Replace;Delete;Case;Numbering;Change Extension",
    );
    let actions: Vec<&str> = actions.split(';').collect();
    let slot = match rule.action.as_str() {
        "Insert" => 0,
        "Replace" => 1,
        "Delete" => 2,
        "Case" => 3,
        "Number" => 4,
        _ => 5,
    };
    let action = actions.get(slot).copied().unwrap_or(rule.action.as_str());
    // lstrcpynW(buffer, text, n) copies up to n-1 characters; "..." when the original text is longer than limit characters.
    let clip = |value: &str, keep: usize, limit: usize| {
        let mut shown: String = value.chars().take(keep).collect();
        if value.chars().count() > limit {
            shown.push_str("...");
        }
        shown
    };
    let label = |key: &str, fallback: &str| {
        let raw = language
            .raw(&format!("formAdvRename.{key}"))
            .unwrap_or_else(|| fallback.to_owned());
        let text = raw
            .rsplit_once("(&")
            .filter(|(_, tail)| tail.chars().count() == 2 && tail.ends_with(')'))
            .map_or(raw.as_str(), |(head, _)| head);
        ndr::msgbox::display_caption(text)
            .0
            .trim_end_matches([':', '：'])
            .trim()
            .to_owned()
    };
    let del_from = language.text(
        "formAdvRename.ComboBox.cbDelFrom",
        "Position;Beginning;End;Delimiter",
    );
    let from_labels: Vec<&str> = del_from.split(';').collect();
    let from_label =
        |index: usize, fallback: &'static str| from_labels.get(index).copied().unwrap_or(fallback);
    let place = || match rule.position.as_str() {
        "Prefix" => label("Caption.rbInsertLocFirst", "Prepend"),
        "Suffix" => label("Caption.rbInsertLocLast", "Append"),
        _ => format!("{}: {}", from_label(0, "Position"), rule.index),
    };
    let detail = match rule.action.as_str() {
        "Insert" => format!("{}, {}", clip(&rule.text, 239, 240), place()),
        "Replace" => {
            let occurrence = match rule.position.as_str() {
                "First" => label("Caption.rbReplaceFirst", "First occurrence"),
                "Last" => label("Caption.rbReplaceLast", "Last occurrence"),
                _ => label("Caption.rbReplaceAll", "Every occurrence"),
            };
            format!(
                "{} -> {}, {occurrence}",
                clip(&rule.find, 95, 100),
                clip(&rule.replace, 95, 100)
            )
        }
        "Delete" => {
            let from = match rule.delete_from_mode.as_str() {
                "FromStart" => from_label(1, "Beginning").to_owned(),
                "FromEnd" => from_label(2, "End").to_owned(),
                "Delimiter" => format!("\"{}\"", clip(&rule.find, 99, 100)),
                _ => rule.index.to_string(),
            };
            let to = if rule.delete_to_mode == "Delimiter" && !rule.delete_to_delimiter.is_empty() {
                format!(
                    ", {}: {}",
                    label("Caption.rbToDelimiter", "Up to delimiter"),
                    clip(&rule.delete_to_delimiter, 99, 100)
                )
            } else {
                format!(
                    ", {}: {}",
                    label("Caption.rbDelCount", "Fixed count"),
                    rule.count
                )
            };
            let directions = language.text(
                "formAdvRename.ComboBox.cbDelDirection",
                "Right to left;Left to right",
            );
            let direction = directions
                .split(';')
                .nth(usize::from(rule.delete_direction != "RightToLeft"))
                .unwrap_or("");
            format!(
                "{}: {from}{to}, {direction}",
                label("Caption.lDelFrom", "Remove from")
            )
        }
        "Case" => match rule.case_mode.as_str() {
            "Upper" => label("Caption.rbCaseUpper", "Uppercase"),
            "Lower" => label("Caption.rbCaseLower", "Lowercase"),
            "WordFirst" => label("Caption.rbCaseWordFirst", "Capitalize each word"),
            _ => label("Caption.rbCaseFirstLetter", "Capitalize first character"),
        },
        "Number" => format!(
            "{}: {}, {}: {}, {}: {}, {}",
            label("Caption.lNumStart", "Start at"),
            rule.start,
            label("Caption.lNumStep", "Increment"),
            rule.step,
            label("Caption.lNumDigit", "Minimum digits"),
            rule.digits,
            place()
        ),
        _ => format!(
            "{}: {}",
            label("Caption.lExtText", "New extension"),
            rule.text
        ),
    };
    let target = if rule.target == "Extension" {
        label("Caption.rbApplyToExt", "Extension")
    } else {
        label("Caption.rbApplyToName", "Base name")
    };
    format!("{action} ({detail}) - {target}")
}

/// Preview: shows the original name even when a rule fails.
pub(super) fn preview_name(form: &RenameForm, index: usize) -> String {
    let name = form.paths[index]
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    compat::rename_with_rules(&name, &form.rules, index, form.dirs[index]).unwrap_or(name)
}

/// Original FUN_00469b64: the new name must be shorter than 0x105 (261) characters with no forbidden characters. A name whose rules fail counts as invalid.
pub(super) fn valid_new_name(form: &RenameForm, index: usize) -> bool {
    let name = form.paths[index]
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match compat::rename_with_rules(&name, &form.rules, index, form.dirs[index]) {
        Ok(new_name) => {
            new_name.encode_utf16().count() < 0x105
                && !new_name
                    .contains(|c| super::original_dialogs::INVALID_NAME_CHARACTERS.contains(c))
        }
        Err(_) => false,
    }
}

/// Compact alternative to the original three-column dialog. The existing
/// rule model, commit/confirmation handlers, macro format and preview
/// validation are shared; only the presentation changes.
fn compact_rename_ui(
    ui: &mut egui::Ui,
    form: &mut RenameForm,
    language: &compat::Language,
) -> Option<usize> {
    use super::original_dialogs::{compact_button_height, vcl_wrapped_button};
    let screen = ui.ctx().content_rect();
    // Reclaim the outer margin only on the smallest supported viewport.
    let width =
        (screen.width() - if screen.width() < 400.0 { 24.0 } else { 40.0 }).clamp(180.0, 650.0);
    let height =
        (screen.height() - if screen.height() < 300.0 { 44.0 } else { 54.0 }).clamp(180.0, 555.0);
    let mut selected_page = form.compact_page.min(2);
    let t = |key: &str, fallback: &str| text(language, key, fallback).replace('&', "");
    let raw = |key: &str, fallback: &str| {
        language
            .raw(&format!("formAdvRename.{key}"))
            .unwrap_or_else(|| fallback.to_owned())
    };
    let titles = [
        t("Caption.lAction", "1. Choose Action"),
        t("Caption.lApplyDest", "2. Apply Action"),
        t("Caption.lPreview", "3. Preview"),
    ];
    let footer = [
        raw("Caption.btnRun", "&Rename"),
        t("Caption.btnCancel", "Cancel"),
    ];
    let tab_width = (width - 14.0) / 3.0;
    let tab_height = compact_button_height(ui, &titles, tab_width);
    let button_width = (width - 14.0) / 2.0;
    let button_height = compact_button_height(ui, &footer, button_width);
    let (area, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let at = |x, y, w, h| egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h));
    for (i, title) in titles.iter().enumerate() {
        let rect = at(
            3.0 + i as f32 * (tab_width + 4.0),
            0.0,
            tab_width,
            tab_height,
        );
        if ui
            .put(
                rect,
                super::dialog_focus::Button::new(title)
                    .selected(selected_page == i)
                    .wrap(),
            )
            .clicked()
        {
            selected_page = i;
        }
    }
    let previous = form.editor.action.clone();
    let digit_keys = [
        egui::Key::Num1,
        egui::Key::Num2,
        egui::Key::Num3,
        egui::Key::Num4,
        egui::Key::Num5,
        egui::Key::Num6,
    ];
    if let Some(i) = ui.input(|i| {
        if i.modifiers.alt {
            digit_keys.iter().position(|k| i.key_pressed(*k))
        } else {
            None
        }
    }) {
        if let Some((value, _)) = action_choices(language).get(i) {
            form.editor.action = (*value).to_owned();
            selected_page = 0;
        }
    }
    // Keep the essential action(s) visible while the editor/rule list scrolls.
    // At the smallest window sizes, scrolling must not hide the Add/Save/Delete
    // commands or require a particular scroll offset after a language change.
    let add_caption = raw("Caption.btnAddAction", "&Add >");
    let macro_captions = [
        t("Button.btnSaveMacro", "Save Macro"),
        t("Button.btnDeleteMacro", "Delete Macro"),
    ];
    let action_height = match selected_page {
        0 => compact_button_height(ui, std::slice::from_ref(&add_caption), width - 6.0) + 5.0,
        1 => compact_button_height(ui, &macro_captions, button_width) + 5.0,
        _ => 0.0,
    };
    let body = at(
        3.0,
        tab_height + 5.0,
        width - 6.0,
        (height - tab_height - button_height - action_height - 15.0).max(24.0),
    );
    let mut choice = None;
    ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
        ui.set_clip_rect(ui.clip_rect().intersect(body));
        ui.push_id(selected_page, |ui| {
            if selected_page == 2 {
                let headers = t("ListViewCols.lvPreview", "Num;Original Name;New Name");
                let headers: Vec<_> = headers.split(';').collect();
                let preview_width = (body.width() - 13.0).max(100.0);
                let font = egui::FontId::proportional(13.0);
                let shown = form.paths.len().min(500);
                let more = form.paths.len() - shown;
                ui.add(
                    egui::Label::new(format!(
                        "{} → {}",
                        headers.get(1).copied().unwrap_or("Original Name"),
                        headers.get(2).copied().unwrap_or("New Name")
                    ))
                    .wrap(),
                );
                if let Some(row) = form
                    .preview_selected
                    .filter(|r| *r < shown && ui.ctx().memory(|m| m.focused().is_none()))
                {
                    if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::C))
                        || ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy)))
                    {
                        if let Some(name) = form.paths[row].file_name() {
                            ui.ctx().copy_text(name.to_string_lossy().into_owned());
                        }
                    }
                }
                let remaining = ui.available_height().max(24.0);
                egui::ScrollArea::vertical()
                    .id_salt("compact-rename-preview")
                    .max_height(remaining)
                    .min_scrolled_height(0.0)
                    .auto_shrink([false, false])
                    .show_rows(ui, 40.0, shown + usize::from(more > 0), |ui, range| {
                        for row in range {
                            let (rect, response) = ui.allocate_exact_size(
                                egui::vec2(preview_width, 40.0),
                                egui::Sense::click(),
                            );
                            if row < shown {
                                let old = form.paths[row]
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_default();
                                let new = preview_name(form, row);
                                if response.clicked() {
                                    form.preview_selected = Some(row);
                                }
                                if form.preview_selected == Some(row) {
                                    ui.painter().rect_filled(
                                        rect,
                                        2.0,
                                        ui.visuals().selection.bg_fill,
                                    );
                                }
                                let fg = ui.visuals().text_color();
                                let color = if valid_new_name(form, row) {
                                    fg
                                } else {
                                    Color32::RED
                                };
                                for (line, value, c) in [
                                    (0.0, format!("{}. {}", row + 1, old), fg),
                                    (19.0, format!("→ {new}"), color),
                                ] {
                                    let value = super::original_dialogs::path_ellipsis(
                                        ui,
                                        &value,
                                        rect.width() - 8.0,
                                        &font,
                                    );
                                    ui.painter().with_clip_rect(rect).text(
                                        rect.min + egui::vec2(4.0, line + 2.0),
                                        egui::Align2::LEFT_TOP,
                                        value,
                                        font.clone(),
                                        c,
                                    );
                                }
                                response.on_hover_text(format!("{old}\n→ {new}"));
                            } else {
                                let notice = super::file_commands::operation_format(
                                    language,
                                    "NDR.OP_RENAME_MORE_ITEMS",
                                    "{0} more items",
                                    &[&more],
                                );
                                ui.painter().with_clip_rect(rect).text(
                                    rect.min + egui::vec2(4.0, 2.0),
                                    egui::Align2::LEFT_TOP,
                                    notice,
                                    font.clone(),
                                    ui.visuals().text_color(),
                                );
                            }
                        }
                    });
                return;
            }
            egui::ScrollArea::vertical()
                .id_salt("compact-rename-body")
                .max_height(body.height())
                .min_scrolled_height(0.0)
                .max_width(body.width())
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // Reserve the scrollbar gutter before measuring wrapped labels.
                    // Otherwise adding the bar on the next pass can reflow the
                    // buttons beyond the initially calculated scroll content.
                    ui.set_width((body.width() - 12.0).max(80.0));
                    if selected_page == 0 {
                        responsive_editor(ui, form, language, &previous, true);
                    } else {
                        let selected = form.selected_rule.filter(|i| *i < form.rules.len());
                        let captions = [
                            raw("Caption.btnDeleteAction", "< &Delete"),
                            raw("Caption.btnUp", "Up"),
                            raw("Caption.btnDown", "Down"),
                        ];
                        let bw = (ui.available_width() - 8.0) / 3.0;
                        let bh = compact_button_height(ui, &captions, bw);
                        // When long captions need a taller button than the entire
                        // visible body, put each action on a full-width scroll row.
                        let vertical = bh + 4.0 > body.height();
                        let row = if vertical {
                            None
                        } else {
                            Some(
                                ui.allocate_exact_size(
                                    egui::vec2(ui.available_width(), bh),
                                    egui::Sense::hover(),
                                )
                                .0,
                            )
                        };
                        for (i, caption) in captions.iter().enumerate() {
                            let enabled = selected.is_some_and(|n| match i {
                                0 => true,
                                1 => n > 0,
                                _ => n + 1 < form.rules.len(),
                            });
                            let rect = if let Some(row) = row {
                                egui::Rect::from_min_size(
                                    row.min + egui::vec2(i as f32 * (bw + 4.0), 0.0),
                                    egui::vec2(bw, bh),
                                )
                            } else {
                                let w = ui.available_width();
                                let h = compact_button_height(ui, std::slice::from_ref(caption), w);
                                ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover())
                                    .0
                            };
                            if vcl_wrapped_button(ui, rect, enabled, caption).1 {
                                if let Some(index) = selected {
                                    if i == 0 {
                                        form.rules.remove(index);
                                        form.selected_rule =
                                            selection_after_remove(index, form.rules.len());
                                    } else {
                                        let next = if i == 1 { index - 1 } else { index + 1 };
                                        form.rules.swap(index, next);
                                        form.selected_rule = Some(next);
                                    }
                                }
                            }
                        }
                        let custom = text(language, "ComboBox.cbMacroList", "Custom");
                        let shown = form.macro_name.clone().unwrap_or_else(|| custom.clone());
                        let mut picked = None;
                        egui::ComboBox::from_id_salt("compact-rename-macros")
                            .width((ui.available_width() - 2.0).max(1.0))
                            .selected_text(&shown)
                            .truncate()
                            .show_opaque(ui, |ui| {
                                if ui
                                    .selectable_label(form.macro_name.is_none(), &custom)
                                    .clicked()
                                {
                                    picked = Some(None);
                                }
                                for item in &form.macros {
                                    if ui
                                        .selectable_label(
                                            form.macro_name.as_deref() == Some(item.name.as_str()),
                                            &item.name,
                                        )
                                        .clicked()
                                    {
                                        picked = Some(Some(item.name.clone()));
                                    }
                                }
                            })
                            .response
                            .on_hover_text(shown);
                        if let Some(name) = picked {
                            if let Some(found) = name.as_ref().and_then(|n| {
                                form.macros.iter().find(|m| m.name.eq_ignore_ascii_case(n))
                            }) {
                                form.rules = found.rules.clone();
                                form.selected_rule = None;
                            }
                            form.macro_name = name;
                        }
                        ui.separator();
                        ui.label(t("Caption.lAppliedList", "Applied Actions"));
                        for (index, rule) in form.rules.iter().enumerate() {
                            let description = rule_display(rule, language);
                            if ui
                                .add(
                                    egui::Button::selectable(
                                        form.selected_rule == Some(index),
                                        &description,
                                    )
                                    .wrap(),
                                )
                                .on_hover_text(&description)
                                .clicked()
                            {
                                form.selected_rule = Some(index);
                            }
                        }
                    }
                });
        });
    });
    form.compact_page = selected_page;
    let action_y = height - button_height - action_height - 3.0;
    if selected_page == 0 {
        if vcl_wrapped_button(
            ui,
            at(3.0, action_y, width - 6.0, action_height - 5.0),
            true,
            &add_caption,
        )
        .1
        {
            choice = Some(2);
        }
    } else if selected_page == 1 {
        let hints = [
            t("Caption.macroSaveTitle", "Save Rename Macro"),
            t("Caption.macroDeleteTitle", "Delete Rename Macro"),
        ];
        for (i, caption) in macro_captions.iter().enumerate() {
            let x = if i == 0 {
                3.0
            } else {
                width - button_width - 3.0
            };
            let enabled = if i == 0 {
                !form.rules.is_empty()
            } else {
                form.macro_name.is_some()
            };
            let (response, pressed) = vcl_wrapped_button(
                ui,
                at(x, action_y, button_width, action_height - 5.0),
                enabled,
                caption,
            );
            response.on_hover_text(&hints[i]);
            if pressed {
                choice = Some(3 + i);
            }
        }
    }
    if vcl_wrapped_button(
        ui,
        at(
            3.0,
            height - button_height - 3.0,
            button_width,
            button_height,
        ),
        true,
        &footer[0],
    )
    .1
    {
        choice = Some(0);
    }
    if ui
        .put(
            at(
                width - button_width - 3.0,
                height - button_height - 3.0,
                button_width,
                button_height,
            ),
            super::dialog_focus::Button::new(&footer[1]).wrap(),
        )
        .clicked()
    {
        choice = Some(1);
    }
    choice
}

/// Both sizes share one editor and the same action/position semantics.
fn responsive_editor(
    ui: &mut egui::Ui,
    form: &mut RenameForm,
    language: &compat::Language,
    previous: &str,
    choose: bool,
) {
    let t = |key: &str, fallback: &str| text(language, key, fallback).replace('&', "");
    let raw = |key: &str, fallback: &str| {
        language
            .raw(&format!("formAdvRename.{key}"))
            .unwrap_or_else(|| fallback.to_owned())
    };
    let field = |ui: &mut egui::Ui, label: &str, value: &mut String, enabled: bool| {
        let width = ui.available_width().max(1.0);
        let label_width = (super::form_widgets::text_width(ui, label) + 4.0).max(84.0);
        if width >= 250.0 && label_width <= width - 112.0 {
            ui.horizontal(|ui| {
                ui.add_sized([label_width, 23.0], egui::Label::new(label).wrap());
                ui.add_enabled_ui(enabled, |ui| {
                    let w = ui.available_width().max(1.0);
                    ui.add_sized(
                        [w, 23.0],
                        super::form_widgets::text_edit(value).desired_width(w),
                    );
                });
            });
        } else {
            ui.add(
                egui::Label::new(super::form_widgets::wrapped_job(
                    ui,
                    label,
                    width,
                    ui.visuals().text_color(),
                ))
                .wrap(),
            );
            ui.add_enabled_ui(enabled, |ui| {
                let w = ui.available_width().max(1.0);
                ui.add_sized(
                    [w, 23.0],
                    super::form_widgets::text_edit(value).desired_width(w),
                );
            });
        }
    };
    let radios = |ui: &mut egui::Ui, value: &mut String, options: &[(&str, String)]| {
        let labels: Vec<_> = options
            .iter()
            .map(|(_, s)| ndr::msgbox::display_caption(s).0)
            .collect();
        let width = ui.available_width().max(1.0);
        if choose {
            for ((option, caption), label) in options.iter().zip(labels) {
                let h =
                    (super::form_widgets::wrap_height(ui, &label, width - 32.0) + 4.0).max(22.0);
                let (rect, _) = ui.allocate_exact_size(egui::vec2(width, h), egui::Sense::hover());
                if super::form_widgets::wrapped_mnemonic_option(
                    ui,
                    rect,
                    caption,
                    value.as_str() == *option,
                    true,
                ) {
                    *value = (*option).to_owned();
                }
            }
        } else {
            let (slots, h) = super::form_widgets::flow_options(ui, &labels, width);
            let (area, _) = ui.allocate_exact_size(egui::vec2(width, h), egui::Sense::hover());
            for ((option, caption), r) in options.iter().zip(slots) {
                if super::form_widgets::wrapped_mnemonic_option(
                    ui,
                    r.translate(area.min.to_vec2()),
                    caption,
                    value.as_str() == *option,
                    true,
                ) {
                    *value = (*option).to_owned();
                }
            }
        }
    };
    let combo_field = |ui: &mut egui::Ui,
                       id: &str,
                       label: &str,
                       value: &mut String,
                       options: &[(&'static str, String)]| {
        let label_w = (super::form_widgets::text_width(ui, label) + 4.0).max(84.0);
        if !choose && label_w + 145.0 <= ui.available_width() {
            ui.horizontal(|ui| {
                ui.add_sized([label_w, 23.0], egui::Label::new(label).wrap());
                let w = ui.available_width() - 2.0;
                combo(ui, id, value, options, w.max(1.0))
            })
            .inner
        } else {
            ui.add(egui::Label::new(label).wrap());
            let w = ui.available_width() - 2.0;
            combo(ui, id, value, options, w.max(1.0))
        }
    };
    if choose {
        combo(
            ui,
            "compact-rename-action",
            &mut form.editor.action,
            &action_choices(language),
            (ui.available_width() - 2.0).max(1.0),
        );
    }
    if previous != form.editor.action
        && !position_choices(language, &form.editor.action)
            .iter()
            .any(|(v, _)| *v == form.editor.position)
    {
        form.editor.position = if form.editor.action == "Replace" {
            "All"
        } else {
            "Prefix"
        }
        .into();
    }
    let action = form.editor.action.clone();
    let editor = &mut form.editor;
    let numbers = &mut form.numbers;
    match action.as_str() {
        "Insert" | "Number" => {
            if action == "Insert" {
                field(
                    ui,
                    &t("Caption.lInsText", "A. Text:"),
                    &mut editor.text,
                    true,
                );
                ui.label(t("Caption.lInsLoc", "B. Insert Location:"));
            } else {
                ui.label(t("Caption.lNumFormat", "A. Format"));
                field(ui, &t("Caption.lNumStart", "Start:"), &mut numbers[2], true);
                field(ui, &t("Caption.lNumStep", "Step:"), &mut numbers[3], true);
                field(
                    ui,
                    &t("Caption.lNumDigit", "Digits:"),
                    &mut numbers[4],
                    true,
                );
                ui.label(t("Caption.lNumLoc", "B. Location"));
            }
            let keys = if action == "Insert" {
                [
                    "Caption.rbInsertLocPos",
                    "Caption.rbInsertLocFirst",
                    "Caption.rbInsertLocLast",
                ]
            } else {
                [
                    "Caption.rbNumLocPos",
                    "Caption.rbNumLocFirst",
                    "Caption.rbNumLocLast",
                ]
            };
            let positions = ["Position", "Prefix", "Suffix"]
                .into_iter()
                .enumerate()
                .map(|(i, v)| (v, raw(keys[i], v)))
                .collect::<Vec<_>>();
            radios(ui, &mut editor.position, &positions);
            if editor.position == "Position" {
                let w = ui.available_width();
                ui.add_sized(
                    [w, 23.0],
                    super::form_widgets::text_edit(&mut numbers[0]).desired_width(w),
                );
            }
        }
        "Replace" => {
            field(ui, &t("Caption.lRepFind", "Find:"), &mut editor.find, true);
            field(
                ui,
                &t("Caption.lRepReplace", "Replace with:"),
                &mut editor.replace,
                true,
            );
            let options = [
                ("All", "Caption.rbReplaceAll", "All occurrences"),
                ("First", "Caption.rbReplaceFirst", "First occurrence"),
                ("Last", "Caption.rbReplaceLast", "Last occurrence"),
            ]
            .map(|(v, k, s)| (v, raw(k, s)));
            radios(ui, &mut editor.position, &options);
        }
        "Delete" => {
            if combo_field(
                ui,
                "compact-delete-from",
                &t("Caption.lDelFrom", "A. From"),
                &mut editor.delete_from_mode,
                &choices(
                    language,
                    "ComboBox.cbDelFrom",
                    "Position;From Start;From End;Delimiter",
                    &["Position", "FromStart", "FromEnd", "Delimiter"],
                ),
            ) {
                match editor.delete_from_mode.as_str() {
                    "FromStart" => editor.delete_direction = "LeftToRight".into(),
                    "FromEnd" => editor.delete_direction = "RightToLeft".into(),
                    _ => {}
                }
            }
            match editor.delete_from_mode.as_str() {
                "Position" => {
                    ui.add_sized(
                        [ui.available_width(), 23.0],
                        super::form_widgets::text_edit(&mut numbers[0]),
                    );
                }
                "Delimiter" => {
                    ui.add_sized(
                        [ui.available_width(), 23.0],
                        super::form_widgets::text_edit(&mut editor.find),
                    );
                }
                _ => {}
            }
            combo_field(
                ui,
                "compact-delete-direction",
                &t("Caption.lDelDirection", "B. Direction"),
                &mut editor.delete_direction,
                &choices(
                    language,
                    "ComboBox.cbDelDirection",
                    "right-to-left;left-to-right",
                    &["RightToLeft", "LeftToRight"],
                ),
            );
            ui.add(egui::Label::new(t("Caption.lDelTo", "C. To")).wrap());
            radios(
                ui,
                &mut editor.delete_to_mode,
                &[
                    ("Count", raw("Caption.rbDelCount", "Count:")),
                    ("Delimiter", raw("Caption.rbToDelimiter", "Delimiter:")),
                ],
            );
            if editor.delete_to_mode == "Count" {
                field(
                    ui,
                    &t("Caption.lUnit", "character(s)"),
                    &mut numbers[1],
                    true,
                );
            } else {
                let w = ui.available_width();
                ui.add_sized(
                    [w, 23.0],
                    super::form_widgets::text_edit(&mut editor.delete_to_delimiter)
                        .desired_width(w),
                );
            }
        }
        "Case" => {
            let options = [
                ("Upper", "Caption.rbCaseUpper", "Upper case"),
                ("Lower", "Caption.rbCaseLower", "Lower case"),
                (
                    "WordFirst",
                    "Caption.rbCaseWordFirst",
                    "First of each word uppercase",
                ),
                (
                    "FirstLetter",
                    "Caption.rbCaseFirstLetter",
                    "First letter upper case",
                ),
            ]
            .map(|(v, k, s)| (v, raw(k, s)));
            radios(ui, &mut editor.case_mode, &options);
        }
        _ => field(
            ui,
            &t("Caption.lExtText", "New Extension:"),
            &mut editor.text,
            true,
        ),
    }
    ui.separator();
    ui.add_enabled_ui(action != "Extension", |ui| {
        radios(
            ui,
            &mut editor.target,
            &[
                ("Name", raw("Caption.rbApplyToName", "Name")),
                ("Extension", raw("Caption.rbApplyToExt", "Extension")),
            ],
        );
    });
}

/// Three columns consume exactly the row's usable width, including the
/// last name column; the only extra space is a real scrollbar gutter.
fn macro_slots(row: egui::Rect) -> [egui::Rect; 3] {
    let gap = 4.0;
    let button = 30.0_f32.min(row.width() / 4.0);
    let combo = egui::Rect::from_min_max(
        row.min,
        egui::pos2(row.right() - 2.0 * (button + gap), row.bottom()),
    );
    [
        combo,
        egui::Rect::from_min_size(
            egui::pos2(combo.right() + gap, row.top()),
            egui::vec2(button, row.height()),
        ),
        egui::Rect::from_min_size(
            egui::pos2(row.right() - button, row.top()),
            egui::vec2(button, row.height()),
        ),
    ]
}
fn preview_widths(width: f32, number: f32) -> [f32; 3] {
    let n = number.clamp(32.0, (width * 0.25).max(32.0)).min(width);
    let old = ((width - n) * 0.5).floor();
    [n, old, width - n - old]
}
fn rename_preview(
    ui: &mut egui::Ui,
    form: &mut RenameForm,
    language: &compat::Language,
    rect: egui::Rect,
) {
    use super::form_widgets::{text_width, wrap_height, wrapped_job};
    let stroke = ui.visuals().widgets.noninteractive.bg_stroke;
    let headers = text(
        language,
        "ListViewCols.lvPreview",
        "Num;Original Name;New Name",
    );
    let heads: Vec<_> = headers.split(';').collect();
    let titles = [
        heads.first().copied().unwrap_or("Num"),
        heads.get(1).copied().unwrap_or("Original Name"),
        heads.get(2).copied().unwrap_or("New Name"),
    ];
    let shown = form.paths.len().min(500);
    let more = form.paths.len() - shown;
    let count = shown + usize::from(more > 0);
    let row_h = 22.0;
    let inner = rect.shrink(2.0);
    let number = (text_width(ui, titles[0]) + 12.0).max(48.0);
    let full = preview_widths(inner.width(), number);
    let head_h = |widths: [f32; 3]| {
        titles
            .iter()
            .zip(widths)
            .map(|(s, w)| wrap_height(ui, s, w - 12.0) + 8.0)
            .fold(25.0, f32::max)
    };
    let mut header_h = head_h(full);
    let gutter = if count as f32 * row_h > inner.height() - header_h {
        ui.spacing().scroll.bar_width
            + ui.spacing().scroll.bar_inner_margin
            + ui.spacing().scroll.bar_outer_margin
            + 2.0
    } else {
        0.0
    };
    let row_w = (inner.width() - gutter).max(1.0);
    let widths = preview_widths(row_w, number);
    header_h = head_h(widths);
    ui.painter().rect(
        rect,
        3,
        ui.visuals().extreme_bg_color,
        stroke,
        egui::StrokeKind::Inside,
    );
    let font = egui::TextStyle::Body.resolve(ui.style());
    let mut x = inner.left();
    for (title, w) in titles.iter().zip(widths) {
        let cell = egui::Rect::from_min_size(egui::pos2(x, inner.top()), egui::vec2(w, header_h));
        ui.painter().rect(
            cell,
            0,
            ui.visuals().widgets.inactive.weak_bg_fill,
            stroke,
            egui::StrokeKind::Inside,
        );
        let color = ui.visuals().strong_text_color();
        let job = wrapped_job(ui, title, w - 12.0, color);
        let galley = ui.fonts_mut(|f| f.layout_job(job));
        ui.painter_at(cell).galley(
            egui::pos2(x + 6.0, cell.center().y - galley.size().y * 0.5),
            galley,
            color,
        );
        x += w;
    }
    if let Some(row) = form
        .preview_selected
        .filter(|r| *r < shown && ui.ctx().memory(|m| m.focused().is_none()))
    {
        if ui.input(|i| {
            i.modifiers.command && i.key_pressed(egui::Key::C)
                || i.events.iter().any(|e| matches!(e, egui::Event::Copy))
        }) {
            if let Some(name) = form.paths[row].file_name() {
                ui.ctx().copy_text(name.to_string_lossy().into_owned());
            }
        }
    }
    let rows =
        egui::Rect::from_min_max(egui::pos2(inner.left(), inner.top() + header_h), inner.max);
    ui.scope_builder(egui::UiBuilder::new().max_rect(rows), |ui| {
        ui.set_clip_rect(ui.clip_rect().intersect(rows));
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical()
            .id_salt("rename-preview")
            .max_height(rows.height())
            .max_width(rows.width())
            .auto_shrink([false, false])
            .show_rows(ui, row_h, count, |ui, range| {
                for row in range {
                    let (r, response) =
                        ui.allocate_exact_size(egui::vec2(row_w, row_h), egui::Sense::click());
                    if row < shown && response.clicked() {
                        form.preview_selected = Some(row);
                    }
                    if form.preview_selected == Some(row) {
                        ui.painter()
                            .rect_filled(r, 0, ui.visuals().selection.bg_fill);
                    }
                    let cells = if row < shown {
                        [
                            (row + 1).to_string(),
                            form.paths[row]
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default(),
                            preview_name(form, row),
                        ]
                    } else {
                        [
                            String::new(),
                            super::file_commands::operation_format(
                                language,
                                "NDR.OP_RENAME_MORE_ITEMS",
                                "{0} more items",
                                &[&more],
                            ),
                            String::new(),
                        ]
                    };
                    let invalid = row < shown && !valid_new_name(form, row);
                    let mut x = r.left();
                    for (i, (name, w)) in cells.iter().zip(widths).enumerate() {
                        let cell =
                            egui::Rect::from_min_size(egui::pos2(x, r.top()), egui::vec2(w, row_h));
                        let fg = if i == 2 && invalid {
                            Color32::RED
                        } else {
                            ui.visuals().text_color()
                        };
                        let shown = super::original_dialogs::path_ellipsis(
                            ui,
                            name,
                            (w - 12.0).max(1.0),
                            &font,
                        );
                        ui.painter_at(cell).text(
                            cell.left_center() + egui::vec2(6.0, 0.0),
                            egui::Align2::LEFT_CENTER,
                            shown,
                            font.clone(),
                            fg,
                        );
                        if i < 2 {
                            ui.painter().vline(cell.right(), cell.y_range(), stroke);
                        }
                        x += w;
                    }
                    ui.painter().hline(r.x_range(), r.bottom(), stroke);
                    response.on_hover_text(format!("{}\n{}", cells[1], cells[2]));
                }
            });
    });
}

/// Desktop forms use measured rows and two bounded groups. Only the body
/// scrolls; macro icons and the confirmation buttons never leave the frame.
pub(super) fn rename_ui(
    ui: &mut egui::Ui,
    form: &mut RenameForm,
    language: &compat::Language,
    _ko: bool,
) -> Option<usize> {
    use super::form_widgets::{flow_buttons, text_width, wrap_height, wrapped_job};
    use super::original_dialogs::{compact_button_height, vcl_wrapped_button};
    let screen = ui.ctx().content_rect();
    if screen.width() < 690.0 || screen.height() < 610.0 {
        return compact_rename_ui(ui, form, language);
    }
    let t = |key: &str, fallback: &str| text(language, key, fallback).replace('&', "");
    let raw = |key: &str, fallback: &str| {
        language
            .raw(&format!("formAdvRename.{key}"))
            .unwrap_or_else(|| fallback.to_owned())
    };
    let desired_tabs = action_choices(language)
        .iter()
        .map(|(_, s)| (text_width(ui, s) + 22.0).max(70.0) + 4.0)
        .sum::<f32>();
    let desired_width = (desired_tabs + 28.0).clamp(780.0, 900.0);
    let width = (screen.width() - 44.0).min(desired_width).max(640.0);
    let height = (screen.height() - 78.0).clamp(530.0, 680.0);
    ui.set_width(width);
    ui.set_max_width(width);
    let (area, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let at = |x, y, w, h| egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h));
    let previous = form.editor.action.clone();
    let digit_keys = [
        egui::Key::Num1,
        egui::Key::Num2,
        egui::Key::Num3,
        egui::Key::Num4,
        egui::Key::Num5,
        egui::Key::Num6,
    ];
    let options = action_choices(language);
    if let Some(i) = ui.input(|i| {
        if i.modifiers.alt {
            digit_keys.iter().position(|k| i.key_pressed(*k))
        } else {
            None
        }
    }) {
        form.editor.action = options[i].0.to_owned();
    }
    let labels: Vec<_> = options.iter().map(|(_, s)| s.replace('&', "")).collect();
    let (tabs, tab_h) = flow_buttons(ui, &labels, width - 12.0, 70.0, 26.0, 4.0);
    for (i, r) in tabs.iter().enumerate() {
        let r = r.translate(area.min.to_vec2() + egui::vec2(6.0, 2.0));
        if ui
            .put(
                r,
                super::dialog_focus::Button::new(&labels[i])
                    .selected(form.editor.action == options[i].0)
                    .wrap(),
            )
            .clicked()
        {
            form.editor.action = options[i].0.to_owned();
        }
    }
    let footer = [
        raw("Caption.btnRun", "&Rename"),
        raw("Caption.btnCancel", "Cancel"),
    ];
    let footer_w = footer
        .iter()
        .map(|s| text_width(ui, &s.replace('&', "")) + 24.0)
        .fold(114.0, f32::max)
        .min((width - 24.0) * 0.5);
    let footer_h = compact_button_height(ui, &footer, footer_w).max(30.0);
    let preview_title = t("Caption.lPreview", "3. Preview");
    let preview_title_h = wrap_height(ui, &preview_title, width - 12.0) + 5.0;
    let preview_h = ((height - tab_h - footer_h) * 0.34).clamp(120.0, 210.0);
    let group_top = tab_h + 9.0;
    let preview_top = height - footer_h - preview_h - preview_title_h - 16.0;
    let group_h = (preview_top - group_top - 6.0).max(150.0);
    let gap = 8.0;
    let left_w = ((width - 12.0 - gap) * 0.53).floor();
    let right_w = width - 12.0 - gap - left_w;
    let left = at(6.0, group_top, left_w, group_h);
    let right = at(6.0 + left_w + gap, group_top, right_w, group_h);
    let stroke = ui.visuals().widgets.noninteractive.bg_stroke;
    let mut choice = None;
    let title = |ui: &egui::Ui, rect: egui::Rect, s: &str| {
        let color = ui.visuals().hyperlink_color;
        let job = wrapped_job(ui, s, rect.width() - 12.0, color);
        let galley = ui.fonts_mut(|f| f.layout_job(job));
        let h = galley.size().y + 9.0;
        ui.painter_at(rect)
            .galley(rect.min + egui::vec2(6.0, 4.0), galley, color);
        h
    };
    for rect in [left, right] {
        ui.painter()
            .rect_stroke(rect, 4, stroke, egui::StrokeKind::Inside);
    }
    let editor_h = title(ui, left, &t("Caption.lAction", "1. Choose Action"));
    let add = raw("Caption.btnAddAction", "&Add >");
    let add_h =
        compact_button_height(ui, std::slice::from_ref(&add), left.width() - 12.0).max(28.0);
    let add_rect = egui::Rect::from_min_size(
        egui::pos2(left.left() + 6.0, left.bottom() - add_h - 6.0),
        egui::vec2(left.width() - 12.0, add_h),
    );
    let body = egui::Rect::from_min_max(
        left.min + egui::vec2(6.0, editor_h),
        egui::pos2(left.right() - 6.0, add_rect.top() - 5.0),
    );
    ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
        ui.set_clip_rect(ui.clip_rect().intersect(body));
        egui::ScrollArea::vertical()
            .id_salt("rename-editor")
            .max_height(body.height())
            .max_width(body.width())
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_width((body.width() - 14.0).max(1.0));
                ui.spacing_mut().item_spacing.y = 4.0;
                responsive_editor(ui, form, language, &previous, false);
            });
    });
    if vcl_wrapped_button(ui, add_rect, true, &add).1 {
        choice = Some(2);
    }
    let right_h = title(ui, right, &t("Caption.lAppliedList", "Applied Actions"));
    let actions = [
        raw("Caption.btnDeleteAction", "< &Delete"),
        raw("Caption.btnUp", "Up"),
        raw("Caption.btnDown", "Down"),
    ];
    let rule_width = (right.width() - 20.0) / 3.0;
    let rule_h = compact_button_height(ui, &actions, rule_width).max(26.0);
    let macro_h = 28.0;
    let macro_y = right.bottom() - macro_h - 6.0;
    let button_y = macro_y - rule_h - 6.0;
    let list = egui::Rect::from_min_max(
        right.min + egui::vec2(6.0, right_h),
        egui::pos2(right.right() - 6.0, button_y - 6.0),
    );
    ui.painter().rect(
        list,
        3,
        ui.visuals().extreme_bg_color,
        stroke,
        egui::StrokeKind::Inside,
    );
    ui.scope_builder(egui::UiBuilder::new().max_rect(list.shrink(2.0)), |ui| {
        ui.set_clip_rect(ui.clip_rect().intersect(list.shrink(2.0)));
        egui::ScrollArea::vertical()
            .id_salt("rename-rules")
            .max_height(list.height() - 4.0)
            .max_width(list.width() - 4.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_width((list.width() - 16.0).max(1.0));
                for (i, rule) in form.rules.iter().enumerate() {
                    let desc = rule_display(rule, language);
                    let job = wrapped_job(
                        ui,
                        &desc,
                        ui.available_width() - 20.0,
                        ui.visuals().text_color(),
                    );
                    if ui
                        .add(egui::Button::selectable(form.selected_rule == Some(i), job).wrap())
                        .on_hover_text(&desc)
                        .clicked()
                    {
                        form.selected_rule = Some(i);
                    }
                }
            });
    });
    let selected = form.selected_rule.filter(|i| *i < form.rules.len());
    for (i, caption) in actions.iter().enumerate() {
        let enabled = selected.is_some_and(|n| match i {
            0 => true,
            1 => n > 0,
            _ => n + 1 < form.rules.len(),
        });
        let rect = egui::Rect::from_min_size(
            egui::pos2(right.left() + 6.0 + i as f32 * (rule_width + 4.0), button_y),
            egui::vec2(rule_width, rule_h),
        );
        if vcl_wrapped_button(ui, rect, enabled, caption).1 {
            if let Some(index) = selected {
                if i == 0 {
                    form.rules.remove(index);
                    form.selected_rule = selection_after_remove(index, form.rules.len());
                } else {
                    let next = if i == 1 { index - 1 } else { index + 1 };
                    form.rules.swap(index, next);
                    form.selected_rule = Some(next);
                }
            }
        }
    }
    let macro_row = egui::Rect::from_min_size(
        egui::pos2(right.left() + 6.0, macro_y),
        egui::vec2(right.width() - 12.0, macro_h),
    );
    let macro_rects = macro_slots(macro_row);
    let combo_rect = macro_rects[0];
    let custom = text(language, "ComboBox.cbMacroList", "Custom");
    let shown = form.macro_name.clone().unwrap_or_else(|| custom.clone());
    let mut picked = None;
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(combo_rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(combo_rect));
            ui.set_max_width(combo_rect.width());
            ui.spacing_mut().interact_size.y = macro_h;
            egui::ComboBox::from_id_salt("rename-macros")
                .width(combo_rect.width())
                .selected_text(&shown)
                .truncate()
                .show_opaque(ui, |ui| {
                    if ui
                        .selectable_label(form.macro_name.is_none(), &custom)
                        .clicked()
                    {
                        picked = Some(None);
                    }
                    for item in &form.macros {
                        if ui
                            .selectable_label(
                                form.macro_name.as_deref() == Some(item.name.as_str()),
                                &item.name,
                            )
                            .clicked()
                        {
                            picked = Some(Some(item.name.clone()));
                        }
                    }
                })
                .response
                .on_hover_text(&shown);
        },
    );
    if let Some(name) = picked {
        if let Some(found) = name
            .as_ref()
            .and_then(|n| form.macros.iter().find(|m| m.name.eq_ignore_ascii_case(n)))
        {
            form.rules = found.rules.clone();
            form.selected_rule = None;
        }
        form.macro_name = name;
    }
    let ctx = ui.ctx().clone();
    for (i, (key, bmp, fallback, tip, enabled)) in [
        (
            "advrename-save",
            SAVE_GLYPH,
            "S",
            t("Caption.macroSaveTitle", "Save Rename Macro"),
            !form.rules.is_empty(),
        ),
        (
            "advrename-delete",
            DELETE_GLYPH,
            "X",
            t("Caption.macroDeleteTitle", "Delete Rename Macro"),
            form.macro_name.is_some(),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let image = glyph_texture(&ctx, key, bmp)
            .map(|t| egui::Image::new(&t).fit_to_exact_size(egui::vec2(16.0, 16.0)));
        let button = image.map_or_else(|| egui::Button::new(fallback), egui::Button::image);
        let rect = macro_rects[i + 1];
        let response = super::original_dialogs::put_enabled(ui, rect, enabled, button);
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled && ui.is_enabled(), &tip)
        });
        if response.on_hover_text(tip).clicked() {
            choice = Some(3 + i);
        }
    }
    let label = at(6.0, preview_top, width - 12.0, preview_title_h);
    title(ui, label, &preview_title);
    rename_preview(
        ui,
        form,
        language,
        at(6.0, preview_top + preview_title_h, width - 12.0, preview_h),
    );
    let y = height - footer_h - 5.0;
    if vcl_wrapped_button(
        ui,
        at(width - 12.0 - 2.0 * footer_w - 6.0, y, footer_w, footer_h),
        true,
        &footer[0],
    )
    .1
    {
        choice = Some(0);
    }
    if vcl_wrapped_button(
        ui,
        at(width - 12.0 - footer_w, y, footer_w, footer_h),
        true,
        &footer[1],
    )
    .1
    {
        choice = Some(1);
    }
    choice
}

/// Original btnDeleteActionClick (0x4187bc) selection after removing the action at `index` (`remaining` actions left):
/// the item now at that index, the new last item when the last was removed, nothing when the list is empty.
pub(super) fn selection_after_remove(index: usize, remaining: usize) -> Option<usize> {
    (remaining > 0).then(|| index.min(remaining - 1))
}
/// Checks of C# BuildPlan: overlapping results, unusable names, existing destinations. On success the list of names to change.
pub(super) fn build_plan(
    form: &RenameForm,
    language: &compat::Language,
) -> Result<Vec<String>, String> {
    let mut raw: Vec<String> = Vec::new();
    for (i, path) in form.paths.iter().enumerate() {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        raw.push(
            match compat::rename_with_rules(&name, &form.rules, i, form.dirs[i]) {
                Ok(value) => value,
                Err(error) => {
                    return Err(super::file_commands::operation_format(
                        language,
                        "NDR.OP_RENAME_INVALID_RESULT",
                        "The resulting name cannot be used: {0} ({1})",
                        &[&name, &error],
                    ));
                }
            },
        );
    }
    let changed: Vec<usize> = (0..raw.len())
        .filter(|i| {
            form.paths[*i]
                .file_name()
                .map(|n| n.to_string_lossy() != raw[*i].as_str())
                .unwrap_or(true)
        })
        .collect();
    let key = |i: usize| {
        form.paths[i]
            .parent()
            .map(|p| p.join(&raw[i]))
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase()
    };
    let mut duplicates = Vec::new();
    for (position, a) in changed.iter().enumerate() {
        if changed[position + 1..].iter().any(|b| key(*a) == key(*b))
            && !duplicates.contains(&raw[*a])
        {
            duplicates.push(raw[*a].clone());
        }
    }
    if !duplicates.is_empty() {
        let list = duplicates
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        return Err(super::file_commands::operation_format(
            language,
            "NDR.OP_RENAME_DUPLICATE_RESULT",
            "Two or more items would get the same name: {0}",
            &[&list],
        ));
    }
    let sources: Vec<String> = changed
        .iter()
        .map(|i| form.paths[*i].to_string_lossy().to_lowercase())
        .collect();
    for i in &changed {
        let target = form.paths[*i]
            .parent()
            .map(|p| p.join(&raw[*i]))
            .unwrap_or_default();
        if target.exists() && !sources.contains(&target.to_string_lossy().to_lowercase()) {
            return Err(super::file_commands::operation_format(
                language,
                "NDR.OP_RENAME_EXISTS",
                "The target name is already in use: {0}",
                &[&target.display()],
            ));
        }
    }
    Ok(raw)
}

impl App {
    fn rename_title(&self) -> String {
        self.language_pack
            .text("formAdvRename.Form.Caption", "Advanced Rename")
    }

    fn rename_form(&mut self) -> Option<&mut RenameForm> {
        match self.original_dialogs.last_mut().map(|d| &mut d.kind) {
            Some(DialogKind::AdvancedRename(form)) => Some(form),
            _ => None,
        }
    }

    /// C# ShowAdvancedRenameAsync: opens the window with the chosen items (otherwise the cursor item). Macros are read from advrename.save.
    pub(super) fn advanced_rename(&mut self) {
        let i = self.active;
        if self.panes[i].archive.is_some() {
            return self.warn_operation(&self.language_pack.text(
                "NDR.OP_RENAME_ADVANCED_RENAME_IS_NOT_AVAILABLE_INSIDE_AN_ARCHIVE_OR",
                "Advanced rename is not available inside an archive or a remote folder.",
            ));
        }
        let paths = self.command_targets(i);
        if paths.is_empty() {
            return;
        }
        let title = self.rename_title();
        let configured: Vec<RenameMacro> = self
            .settings
            .values
            .get("AdvancedRenameMacros")
            .and_then(|v| serde_json::from_value::<Vec<compat::RenamePreset>>(v.clone()).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|p| RenameMacro {
                name: p.name,
                rules: p.rules,
                legacy_rows: vec![],
            })
            .collect();
        let executable = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_default();
        let loaded = match macros::load(&self.profile, &executable, configured.clone()) {
            Ok(list) => list,
            Err(error) => {
                self.system_box(&title, &error, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
                configured
            }
        };
        let dirs = paths.iter().map(|p| p.is_dir()).collect();
        // Original DFM: pcAction.ActivePage = tsInsert, rbInsertLocPos.Checked (going to the replace page, UpdateEditor resets to the rbReplaceAll default).
        let editor = RenameRule {
            action: "Insert".into(),
            position: "Position".into(),
            ..RenameRule::default()
        };
        let form = RenameForm {
            paths,
            dirs,
            rules: vec![],
            selected_rule: None,
            editor,
            numbers: ["1".into(), "0".into(), "1".into(), "1".into(), "1".into()],
            macros: loaded,
            macro_name: None,
            preview_selected: None,
            compact_page: 0,
        };
        self.push_original_dialog(
            title,
            DialogKind::AdvancedRename(Box::new(form)),
            move |app, result, _| {
                if let DialogResult::AdvancedRename(true) = result {
                    app.refresh(i);
                }
            },
        );
    }

    /// AddRule: checks integers and ranges, then builds the action from the current input.
    pub(super) fn add_rename_rule(&mut self) {
        let title = self.rename_title();
        let range = self.language_pack.text("formAdvRename.Caption.numericRangeError", "Position: 1-255, count: up to 255, start: up to 999999, step: -999999 to 999999, digits: 1-250.");
        let Some(form) = self.rename_form() else {
            return;
        };
        let parsed: Vec<Option<i64>> = form
            .numbers
            .iter()
            .map(|v| v.trim().parse::<i32>().ok().map(i64::from))
            .collect();
        let [
            Some(index),
            Some(count),
            Some(start),
            Some(step),
            Some(digits),
        ] = parsed[..]
        else {
            let message = self.language_pack.text(
                "NDR.OP_RENAME_WHOLE_NUMBERS",
                "Enter whole numbers for positions and numbering.",
            );
            return self.system_box(
                &title,
                &message,
                MB_OK | ndr::msgbox::MB_ICONASTERISK,
                |_, _, _| {},
            );
        };
        if !(1..=255).contains(&index)
            || !(0..=255).contains(&count)
            || start > 999_999
            || !(-999_999..=999_999).contains(&step)
            || !(1..=250).contains(&digits)
        {
            return self.system_box(
                &title,
                &range,
                MB_OK | ndr::msgbox::MB_ICONASTERISK,
                |_, _, _| {},
            );
        }
        let mut rule = form.editor.clone();
        (rule.index, rule.count, rule.start, rule.step, rule.digits) =
            (index, count, start, step, digits as usize);
        form.rules.push(rule);
        form.compact_page = 1;
    }

    /// Original sbtnSaveClick (0x418c7c): TfGetText(window title, RES NAME "Name", empty text) first; then, with no rules, nothing happens; a
    /// section "[name]" already in advrename.save (TStringList.IndexOf, case-insensitive) asks TfMsgBox(window title, MSG_SAMENAME, yes/no)
    /// and replaces its lines, otherwise the section is appended; the file is saved and the macro combo selects the name.
    /// Fixed: an empty name stored a nameless "[]" section; it is ignored. (The 64-character limit and the notices of the C# port are gone.)
    pub(super) fn save_rename_macro(&mut self) {
        let title = self.rename_title();
        if self.rename_form().is_none() {
            return;
        }
        let prompt = self.language_pack.text("RES.NAME", "Name");
        self.prompt(&title, &prompt, "", None, false, move |app, value, _| {
            let Some(name) = value.map(|v| v.trim().to_owned()) else {
                return;
            };
            if name.is_empty() || app.rename_form().is_none_or(|f| f.rules.is_empty()) {
                return;
            }
            let lower = name.to_lowercase();
            let exists = app
                .rename_form()
                .is_some_and(|f| f.macros.iter().any(|m| m.name.to_lowercase() == lower));
            if exists {
                let title = app.rename_title();
                let text = app.language_pack.text(
                    "RES.MSG_SAMENAME",
                    "Same name already exists. Do you want to replace it?",
                );
                app.message_box(
                    &title,
                    "",
                    &text,
                    MB_YESNO | MB_ICONQUESTION,
                    move |app, result, _| {
                        if result == IDYES {
                            app.store_rename_macro(name);
                        }
                    },
                );
            } else {
                app.store_rename_macro(name);
            }
        });
    }

    fn store_rename_macro(&mut self, name: String) {
        let path = self.profile.join(macros::FILE_NAME);
        let title = self
            .language_pack
            .text("formAdvRename.Caption.macroSaveTitle", "Save Rename Macro");
        let Some(form) = self.rename_form() else {
            return;
        };
        let mut updated = form.macros.clone();
        let rules = form.rules.clone();
        match updated
            .iter_mut()
            .find(|m| m.name.to_lowercase() == name.to_lowercase())
        {
            Some(existing) => {
                existing.rules = rules;
                existing.legacy_rows.clear();
            }
            None => updated.push(RenameMacro {
                name: name.clone(),
                rules,
                legacy_rows: vec![],
            }),
        }
        // C# SaveSelectedMacro: warns macroFormatUnsupported(value) when not CanSave, and macroSettingsSyncFailed when the settings save fails after the file save.
        if let Err(value) = macros::can_save(&updated) {
            let text = self
                .language_pack
                .text(
                    "formAdvRename.Caption.macroFormatUnsupported",
                    "NexusFile macros cannot store semicolons or line breaks in action values: {0}",
                )
                .replace("{0}", &value);
            return self.system_box(&title, &text, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
        }
        match macros::save(&path, &updated) {
            Ok(()) => {
                self.sync_rename_macros(&updated, &title);
                if let Some(form) = self.rename_form() {
                    form.macros = updated;
                    form.macro_name = Some(name);
                }
            }
            Err(error) => self.system_box(&title, &error, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {}),
        }
    }

    /// DeleteSelectedMacro: deletes after TfMsgBox(window title, MSG_DELETEITEM, yes/no, question).
    pub(super) fn delete_rename_macro(&mut self) {
        let title = self.rename_title();
        let Some(name) = self.rename_form().and_then(|f| f.macro_name.clone()) else {
            return;
        };
        let text = self.language_pack.text(
            "RES.MSG_DELETEITEM",
            "Are you sure you want to delete a selected item?",
        );
        self.message_box(&title, "", &text, MB_YESNO | MB_ICONQUESTION, move |app, result, _| {
            if result != IDYES {
                return;
            }
            let path = app.profile.join(macros::FILE_NAME);
            let Some(form) = app.rename_form() else { return };
            let updated: Vec<RenameMacro> = form.macros.iter().filter(|m| !m.name.eq_ignore_ascii_case(&name)).cloned().collect();
            let title = app.language_pack.text("formAdvRename.Caption.macroDeleteTitle", "Delete Rename Macro");
            // C# DeleteSelectedMacro: warns macroFormatUnsupported when the remaining macros cannot be written in the original format.
            if let Err(value) = macros::can_save(&updated) {
                let text = app.language_pack.text("formAdvRename.Caption.macroFormatUnsupported", "NexusFile macros cannot store semicolons or line breaks in action values: {0}").replace("{0}", &value);
                return app.system_box(&title, &text, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
            }
            match macros::save(&path, &updated) {
                Ok(()) => {
                    app.sync_rename_macros(&updated, &title);
                    if let Some(form) = app.rename_form() {
                        form.macros = updated;
                        form.macro_name = None;
                    }
                }
                Err(error) => {
                    app.system_box(&title, &error, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
                }
            }
        });
    }

    /// Keeps the settings copy (AdvancedRenameMacros) in sync and saves. A failed save warns macroSettingsSyncFailed(error) like the C# version (title = the save/delete window title).
    fn sync_rename_macros(&mut self, list: &[RenameMacro], title: &str) {
        let presets: Vec<compat::RenamePreset> = list
            .iter()
            .map(|m| compat::RenamePreset {
                name: m.name.clone(),
                rules: m.rules.clone(),
            })
            .collect();
        self.settings.values.insert(
            "AdvancedRenameMacros".into(),
            serde_json::to_value(presets).unwrap_or_default(),
        );
        if let Err(error) = self.try_save() {
            let text = self
                .language_pack
                .text(
                    "formAdvRename.Caption.macroSettingsSyncFailed",
                    "The macro file was updated, but the settings copy could not be updated: {0}",
                )
                .replace("{0}", &error);
            self.system_box(title, &text, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
        }
    }

    /// Commit: a notice without actions, plan checks, a yes/no box showing the first 12, and on yes renames and closes.
    pub(super) fn commit_advanced_rename(&mut self) {
        let language = self.language_pack.clone();
        let title = self.rename_title();
        let Some(form) = self.rename_form() else {
            return;
        };
        if form.rules.is_empty() {
            let message = language.text(
                "NDR.OP_RENAME_NO_ACTIONS",
                "Add at least one rename action.",
            );
            return self.system_box(&title, &message, MB_OK, |_, _, _| {});
        }
        // Original FUN_0046d000: if any new name is unusable (FUN_00469b64), only MessageBoxW(REN_INVALIDNAMES, REN_TITLE,
        // MB_ICONASTERISK) shows and nothing is renamed.
        let invalid = form.paths.iter().enumerate().any(|(i, path)| {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            compat::rename_with_rules(&name, &form.rules, i, form.dirs[i]).is_err()
        });
        if invalid {
            let caption = self.language_pack.text("RES.REN_TITLE", "NexusFile Rename");
            let text = self.language_pack.text("RES.REN_INVALIDNAMES", "There are invalid file names.\nFile names with red color are invalid names. Please, correct names then try again.");
            return self.system_box(
                &caption,
                &text,
                MB_OK | ndr::msgbox::MB_ICONASTERISK,
                |_, _, _| {},
            );
        }
        let plan = match build_plan(form, &language) {
            Ok(plan) => plan,
            Err(error) => {
                return self.system_box(&title, &error, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
            }
        };
        let paths = form.paths.clone();
        let mut display: Vec<String> = paths
            .iter()
            .zip(&plan)
            .take(12)
            .map(|(p, n)| {
                format!(
                    "{}  →  {n}",
                    p.file_name()
                        .map(|f| f.to_string_lossy().into_owned())
                        .unwrap_or_default()
                )
            })
            .collect();
        if plan.len() > 12 {
            display.push(super::file_commands::operation_format(
                &language,
                "NDR.OP_RENAME_MORE_ITEMS",
                "{0} more items",
                &[&(plan.len() - 12)],
            ));
        }
        let text = super::file_commands::operation_format(
            &language,
            "NDR.OP_RENAME_CONFIRM",
            "{0}\n\nRename these items?",
            &[&display.join("\r\n")],
        );
        self.system_box(
            &title.clone(),
            &text,
            MB_YESNO | MB_ICONQUESTION,
            move |app, result, ctx| {
                if result != IDYES {
                    return;
                }
                let mut mutations = paths.clone();
                mutations.extend(
                    paths
                        .iter()
                        .zip(&plan)
                        .filter_map(|(path, name)| path.parent().map(|parent| parent.join(name))),
                );
                if !app.mutation_paths_available(&mutations) {
                    return;
                }
                match compat::apply_renames(&paths, &plan) {
                    Ok(()) => app.answer_dialog(DialogResult::AdvancedRename(true), ctx),
                    Err(error) => {
                        app.system_box(&title, &error, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {})
                    }
                }
            },
        );
    }
}

#[cfg(test)]
mod glyph_tests {
    use super::*;

    /// Original btnDeleteActionClick (0x4187bc): the item now at the removed index, the new last item, or nothing when the list is empty.
    #[test]
    fn deleting_an_action_selects_the_next_one() {
        assert_eq!(
            selection_after_remove(1, 3),
            Some(1),
            "the next item moves into the removed slot"
        );
        assert_eq!(
            selection_after_remove(3, 3),
            Some(2),
            "the last one was removed"
        );
        assert_eq!(selection_after_remove(0, 0), None, "nothing left");
    }

    #[test]
    fn responsive_rename_slots_fill_preview_and_reserve_macro_icons() {
        for width in [180.0, 240.0, 320.0, 400.0, 630.0, 780.0, 900.0] {
            let row = egui::Rect::from_min_size(egui::pos2(12.0, 20.0), egui::vec2(width, 28.0));
            let slots = macro_slots(row);
            assert!(
                slots
                    .iter()
                    .all(|r| row.contains_rect(*r) && r.is_positive())
            );
            assert!(slots.windows(2).all(|r| r[0].right() + 3.9 <= r[1].left()));
            assert_eq!(slots[2].right(), row.right());
            for number in [32.0, 48.0, 120.0, 500.0] {
                let w = preview_widths(width, number);
                assert!((w.iter().sum::<f32>() - width).abs() < 0.001);
                assert!(w.iter().all(|w| *w > 0.0));
                assert!((w[1] - w[2]).abs() <= 1.0);
            }
        }
    }

    /// NDR action glyphs retain the 16px sizing and bitmap transparency convention.
    #[test]
    fn macro_buttons_use_distinct_ndr_glyphs() {
        assert_ne!(SAVE_GLYPH, DELETE_GLYPH);
        for bmp in [SAVE_GLYPH, DELETE_GLYPH] {
            let image = super::super::original_dialogs::decode_glyph(bmp).expect("decodable BMP");
            assert_eq!(image.size, [16, 16]);
            assert_eq!(
                image.pixels[15 * 16],
                Color32::TRANSPARENT,
                "bottom-left is the transparent colour"
            );
            let drawn = image
                .pixels
                .iter()
                .filter(|p| **p != Color32::TRANSPARENT)
                .count();
            assert!(drawn > 30 && drawn < 256, "{drawn} drawn pixels");
        }
        let delete = super::super::original_dialogs::decode_glyph(DELETE_GLYPH).unwrap();
        assert!(
            delete
                .pixels
                .iter()
                .any(|p| p.r() > 0xC0 && p.g() < 0x60 && p.b() < 0x80),
            "the red delete icon"
        );
    }
}
