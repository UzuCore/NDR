//! C# OriginalShortcutKeysWindow (F12, miShortcutClick 0x43c964) and OriginalEditShortcutDialog (fEditShortCut).
//! Difference: in the original and C# it is a separate floating tool window right of the main window; in Rust it is a window docked inside the main window on the right.
//! Pressing only modifiers does not change the text and only refreshes the remaining key list (the original also takes modifiers themselves as keys).
use super::original_dialogs::{DialogKind, DialogResult};
use super::*;
use ndr::shortcut_editor as editor;

/// F12 window state (only one opens).
#[derive(Default)]
pub(super) struct ShortcutWindow {
    pub filter: String,
    pub selected: Option<usize>,
    pub focus_search: bool,
    /// Whether this window is active (the last click was inside it). The original TfShortcut is a separate form, so FormShortCut takes Esc only while it is active.
    pub active: bool,
    cache_map: Option<Arc<compat::ShortcutMap>>,
    cache_language: String,
    cache_filter: String,
    cached_rows: Vec<editor::Row>,
}

impl ShortcutWindow {
    pub(super) fn invalidate_catalog(&mut self) {
        self.cache_map = None;
    }
}
/// fEditShortCut input.
#[derive(Clone, Debug)]
pub(super) struct EditShortcutForm {
    pub caption: String,
    pub original: String,
    pub text: String,
    pub last_state: Option<u8>,
    pub available: Vec<String>,
    pub chosen: Option<usize>,
}

/// egui key -> Windows virtual key code.
pub(super) fn virtual_key(key: egui::Key) -> Option<u16> {
    use egui::Key::*;
    Some(match key {
        ArrowDown => 0x28,
        ArrowLeft => 0x25,
        ArrowRight => 0x27,
        ArrowUp => 0x26,
        Escape => 0x1b,
        Tab => 0x09,
        Backspace => 0x08,
        Enter => 0x0d,
        Space => 0x20,
        Insert => 0x2d,
        Delete => 0x2e,
        Home => 0x24,
        End => 0x23,
        PageUp => 0x21,
        PageDown => 0x22,
        Minus => 0xbd,
        Plus | Equals => 0xbb,
        OpenBracket => 0xdb,
        CloseBracket => 0xdd,
        Backslash => 0xdc,
        Semicolon => 0xba,
        Quote => 0xde,
        Comma => 0xbc,
        Period => 0xbe,
        Slash => 0xbf,
        Backtick => 0xc0,
        other => {
            let name = other.name();
            if name.len() == 1 {
                let c = name.chars().next()?.to_ascii_uppercase();
                if c.is_ascii_alphanumeric() {
                    return Some(c as u16);
                }
            }
            if let Some(number) = name
                .strip_prefix('F')
                .and_then(|n| n.parse::<u16>().ok())
                .filter(|n| (1..=24).contains(n))
            {
                return Some(0x6f + number);
            }
            if let Some(digit) = name
                .strip_prefix("Num")
                .and_then(|n| n.parse::<u16>().ok())
                .filter(|n| *n <= 9)
            {
                return Some(0x30 + digit);
            }
            return None;
        }
    })
}

/// TShiftState bits (1 Shift, 2 Alt, 4 Ctrl).
pub(super) fn shift_state(modifiers: egui::Modifiers) -> u8 {
    u8::from(modifiers.shift) | (u8::from(modifiers.alt) << 1) | (u8::from(modifiers.ctrl) << 2)
}

impl App {
    /// The live map is shared by keyboard dispatch, menus and F12.
    /// Compare the actual stored text, including imported/reset settings,
    /// rather than relying on each caller to invalidate it manually.
    pub(super) fn shortcut_map(&self) -> Arc<compat::ShortcutMap> {
        let custom = self
            .settings
            .values
            .get("OriginalShortcutMapText")
            .and_then(|v| v.as_str());
        let mut cache = self.shortcut_map_cache.borrow_mut();
        if let Some((text, map)) = cache.as_ref() {
            if text.as_deref() == custom {
                return map.clone();
            }
        }
        let map = Arc::new(compat::ShortcutMap::parse_current(custom));
        *cache = Some((custom.map(str::to_owned), map.clone()));
        map
    }
    pub(super) fn shortcut_lines(&self) -> Vec<String> {
        self.shortcut_map().lines.clone()
    }

    fn main_form_raw(language: &compat::Language) -> impl Fn(&str) -> Option<String> + '_ {
        move |key: &str| match key {
            "Menu.miNDRCreateVault" => language.raw("NDRVault.MenuCreate"),
            "Menu.miNDRVaultCompact" => language.raw("NDR.UI_VAULT_COMPACT_MENU"),
            "Menu.miArcProperties" => language.raw("NDR.OP_ARCHIVE_ARCHIVE_PROPERTIES"),
            "Menu.miArcInstall" => Some(language.text(
                "NDR.UI_TOOLS_ARCHIVE_INSTALL_SELECT",
                "Select an archive to install.",
            )),
            "Menu.miCRC" | "Menu.miMD5" | "Menu.miSHA1" => language.raw("formMain.Menu.miChecksum"),
            _ => language.raw(&format!("formMain.{key}")),
        }
    }

    fn resource_text(language: &compat::Language) -> impl Fn(&str, &str) -> String + '_ {
        move |key: &str, fallback: &str| language.text(&format!("RES.{key}"), fallback)
    }

    /// miShortcutClick: does nothing when already open.
    pub(super) fn show_shortcut_window(&mut self) {
        if self.shortcut_window.is_none() {
            self.shortcut_window = Some(ShortcutWindow {
                focus_search: true,
                ..Default::default()
            });
        }
    }

    /// List rows (filter applied).
    pub(super) fn shortcut_rows(&self, filter: &str) -> Vec<editor::Row> {
        let raw = Self::main_form_raw(&self.language_pack);
        let resource = Self::resource_text(&self.language_pack);
        editor::rows(
            &self.shortcut_map().lines,
            filter,
            &editor::Texts {
                main_form_raw: &raw,
                resource: &resource,
            },
        )
    }

    pub(super) fn shortcut_window_ui(&mut self, ctx: &egui::Context) {
        let Some(mut state) = self.shortcut_window.take() else {
            return;
        };
        let title = self
            .language_pack
            .text("formShortcut.Form.Caption", "Shortcut Keys");
        let tip = self.language_pack.text(
            "formShortcut.Caption.lTip",
            "Double click to edit the shortcut key",
        );
        let headers = self
            .language_pack
            .text("formShortcut.ListViewCols.lvShortCut", "Command;Shortcut");
        let mut headers = headers.split(';').map(str::to_owned);
        let (command_header, key_header) = (
            headers.next().unwrap_or_else(|| "Command".into()),
            headers.next().unwrap_or_else(|| "Shortcut".into()),
        );
        let map = self.shortcut_map();
        let total = map.lines.len();
        if state
            .cache_map
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, &map))
            || state.cache_language != self.language
            || state.cache_filter != state.filter
        {
            state.cached_rows = self.shortcut_rows(&state.filter);
            state.cache_map = Some(map);
            state.cache_language = self.language.clone();
            state.cache_filter = state.filter.clone();
        }
        let rows = &state.cached_rows;
        let search_hint = self.language_pack.text("RES.SEARCH", "Search");
        let mut open = true;
        let mut edit = None;
        let mut close = false;
        // Keep the F12 list non-modal; the edit dialog owns keyboard input.
        let covered = self.modal_keyboard_blocked();
        let screen = ctx.content_rect();
        let font = egui::TextStyle::Body.resolve(&ctx.style());
        let bold_font = egui::FontId::new(
            font.size,
            egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into()),
        );
        let width = 560.0_f32.min((screen.width() - 40.0).max(120.0));
        let height = (screen.height() - 80.0).max(80.0);
        let compact_rows = screen.width() < 420.0;
        let galley = |text: &str, font: &egui::FontId, width: f32, max_rows: usize| {
            let mut job = egui::text::LayoutJob::simple(
                text.to_owned(),
                font.clone(),
                Color32::PLACEHOLDER,
                width.max(1.0),
            );
            job.wrap.break_anywhere = compact_rows;
            job.wrap.max_rows = max_rows;
            ctx.fonts_mut(|fonts| fonts.layout_job(job))
        };
        let window_id = egui::Id::new("ndr-shortcut-window");
        super::keep_opaque(ctx, window_id);
        egui::Window::new(&title)
            .id(window_id)
            .open(&mut open)
            .enabled(!covered)
            .title_bar(false)
            .frame(egui::Frame::popup(&ctx.style()))
            .collapsible(false)
            .resizable([false, true])
            .default_pos(egui::pos2(
                screen.right() - width - 10.0,
                screen.top() + 40.0,
            ))
            .min_width(width)
            .max_width(width)
            .max_height(height)
            .default_size(egui::vec2(width, height))
            .show(ctx, |ui| {
                ui.set_width(width);
                if super::popup_title_row(ui, &title, Some(width), true).0 {
                    close = true;
                }
                let row_font_height = ctx.fonts_mut(|f| f.row_height(&font));
                let count = format!("{}/{}", rows.len(), total);
                let count_width = ctx.fonts_mut(|f| {
                    f.layout_no_wrap(format!("{total}/{total}"), font.clone(), Color32::WHITE)
                        .size()
                        .x
                }) + 10.0;
                let count_width = count_width.min(width * 0.36);
                let spacing = ui.spacing().item_spacing.x;
                let search = ui
                    .horizontal(|ui| {
                        let search = ui.add_sized(
                            [
                                (width - count_width - spacing).max(40.0),
                                (row_font_height + 10.0).max(24.0),
                            ],
                            super::form_widgets::text_edit(&mut state.filter)
                                .hint_text(&search_hint),
                        );
                        ui.add_sized(
                            [count_width, search.rect.height()],
                            egui::Label::new(RichText::new(&count).weak()).truncate(),
                        )
                        .on_hover_text(&count);
                        search
                    })
                    .inner;
                if state.focus_search && !covered {
                    search.request_focus();
                    state.focus_search = false;
                    state.active = true;
                }
                if !covered && ui.input(|i| i.pointer.any_pressed()) {
                    state.active = ui
                        .ctx()
                        .pointer_interact_pos()
                        .is_some_and(|p| ui.ctx().layer_id_at(p) == Some(ui.layer_id()));
                }
                if !covered
                    && (state.active || search.has_focus() || search.lost_focus())
                    && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                {
                    close = true;
                }
                let tip_label = egui::Label::new(RichText::new(&tip).weak());
                ui.add(if compact_rows {
                    tip_label.truncate()
                } else {
                    tip_label.wrap()
                })
                .on_hover_text(&tip);

                // One dense list-view surface, matching the other NDR dialogs.
                // A reserved scrollbar gutter keeps headers and rows aligned,
                // including when filtering down to only one or zero matches.
                let visuals = ui.visuals().clone();
                let border = visuals.widgets.noninteractive.bg_stroke;
                let background = visuals.extreme_bg_color;
                let stripe = super::skin_pane::mix_color(visuals.window_fill(), background, 0.36);
                let header_fill = visuals.widgets.inactive.bg_fill;
                let grid = egui::Stroke::new(
                    1.0_f32,
                    super::skin_pane::mix_color(border.color, background, 0.40),
                );
                let row_height = if compact_rows {
                    (row_font_height * 2.0 + 6.0).ceil().max(32.0)
                } else {
                    (row_font_height + 7.0).ceil().max(23.0)
                };
                let frame = egui::Frame::new()
                    .fill(background)
                    .stroke(border)
                    .corner_radius(3)
                    .inner_margin(1);
                frame.show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.spacing_mut().scroll.floating = false;
                    let table_width = (width - 4.0).max(1.0);
                    ui.set_width(table_width);
                    let data_width = (table_width - ui.spacing().scroll.allocated_width()).max(1.0);
                    // Reserve a stable, translation-aware key column. The
                    // ordinary row gives more space to long command labels.
                    let heading_width = ctx.fonts_mut(|f| {
                        f.layout_no_wrap(key_header.clone(), bold_font.clone(), Color32::WHITE)
                            .size()
                            .x
                    }) + 18.0;
                    let key_width = if compact_rows {
                        data_width * 0.40
                    } else {
                        (data_width * 0.28)
                            .max(132.0)
                            .max(heading_width)
                            .min(data_width * 0.42)
                    };
                    let command_width = data_width - key_width;
                    let command_heading =
                        galley(&command_header, &bold_font, command_width - 14.0, 2);
                    let key_heading = galley(&key_header, &bold_font, key_width - 14.0, 2);
                    let heading_height =
                        (command_heading.size().y.max(key_heading.size().y) + 8.0).max(26.0);
                    let (header, _) = ui.allocate_exact_size(
                        egui::vec2(table_width, heading_height),
                        egui::Sense::hover(),
                    );
                    let header_color =
                        super::skin_pane::readable_color(visuals.text_color(), header_fill, 4.5);
                    let divider_x = header.left() + command_width;
                    let painter = ui.painter_at(header);
                    painter.rect_filled(header, 0.0, header_fill);
                    painter.vline(divider_x, header.y_range(), grid);
                    painter.hline(header.x_range(), header.bottom() - 0.5, border);
                    let cy = header.center().y;
                    painter.galley(
                        egui::pos2(header.left() + 7.0, cy - command_heading.size().y * 0.5),
                        command_heading,
                        header_color,
                    );
                    painter.galley(
                        egui::pos2(divider_x + 7.0, cy - key_heading.size().y * 0.5),
                        key_heading,
                        header_color,
                    );
                    // At the initial scroll offset show complete rows
                    // instead of a clipped baseline at the bottom edge.
                    let available = (ui.available_height() - 2.0).max(row_height);
                    let body_height = if screen.height() < 600.0 {
                        (available / row_height).floor().max(1.0) * row_height
                    } else {
                        available
                    };
                    let mut scroll = egui::ScrollArea::vertical()
                        .id_salt("shortcut-rows")
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                        )
                        .auto_shrink([false, false])
                        .max_width(table_width)
                        .max_height(body_height);
                    // A changed filter starts at the first matching row.
                    if search.changed() {
                        scroll = scroll.vertical_scroll_offset(0.0);
                    }
                    scroll.show_rows(ui, row_height, rows.len(), |ui, range| {
                        for index in range {
                            let row = &rows[index];
                            let selected = state.selected == Some(row.index);
                            let (rect, response) = ui
                                .push_id(row.index, |ui| {
                                    ui.allocate_exact_size(
                                        egui::vec2(data_width, row_height),
                                        egui::Sense::click(),
                                    )
                                })
                                .inner;
                            response.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::WidgetType::SelectableLabel,
                                    ui.is_enabled(),
                                    selected,
                                    &row.caption,
                                )
                            });
                            let fill = if selected {
                                visuals.selection.bg_fill
                            } else if response.hovered() {
                                visuals.widgets.hovered.weak_bg_fill
                            } else if index % 2 == 0 {
                                background
                            } else {
                                stripe
                            };
                            let text_color =
                                super::skin_pane::readable_color(visuals.text_color(), fill, 4.5);
                            let painter = ui.painter_at(rect);
                            painter.rect_filled(rect, 0.0, fill);
                            let x = rect.left() + command_width;
                            painter.vline(x, rect.y_range(), grid);
                            painter.hline(rect.x_range(), rect.bottom() - 0.5, grid);
                            let lines = if compact_rows { 2 } else { 1 };
                            let caption = galley(&row.caption, &font, command_width - 14.0, lines);
                            painter.galley(
                                egui::pos2(
                                    rect.left() + 7.0,
                                    rect.center().y - caption.size().y * 0.5,
                                ),
                                caption,
                                text_color,
                            );
                            if !row.key_text.is_empty() {
                                let key = galley(&row.key_text, &font, key_width - 22.0, lines);
                                let key_rect = egui::Rect::from_center_size(
                                    egui::pos2(
                                        x + 7.0 + (key.size().x + 10.0) * 0.5,
                                        rect.center().y,
                                    ),
                                    egui::vec2(
                                        key.size().x + 10.0,
                                        (key.size().y + 4.0).min(row_height - 2.0),
                                    ),
                                );
                                let key_fill = if selected { fill } else { header_fill };
                                let key_color =
                                    super::skin_pane::readable_color(text_color, key_fill, 4.5);
                                painter.rect(
                                    key_rect,
                                    3.0,
                                    key_fill,
                                    grid,
                                    egui::StrokeKind::Inside,
                                );
                                painter.galley(
                                    key_rect.center() - key.size() * 0.5,
                                    key,
                                    key_color,
                                );
                                if state.cache_map.as_ref().is_some_and(|map| {
                                    map.resolve(compat::text_to_shortcut(&row.key_text))
                                        .is_none_or(|name| !name.eq_ignore_ascii_case(&row.name))
                                }) {
                                    painter.line_segment(
                                        [
                                            key_rect.left_center() + egui::vec2(3.0, 0.0),
                                            key_rect.right_center() - egui::vec2(3.0, 0.0),
                                        ],
                                        egui::Stroke::new(1.0_f32, key_color),
                                    );
                                }
                            }
                            let response = response.on_hover_text(if row.key_text.is_empty() {
                                row.caption.clone()
                            } else {
                                format!("{}\n{}", row.caption, row.key_text)
                            });
                            if response.clicked() {
                                state.selected = Some(row.index);
                            }
                            if super::panes::windows_double_clicked(&response) {
                                state.selected = Some(row.index);
                                edit = Some(row.clone());
                            }
                        }
                    });
                });
            });
        if open && !close {
            self.shortcut_window = Some(state);
        }
        if let Some(row) = edit {
            self.edit_shortcut(row);
        }
    }

    /// lvShortCutDblClick: shows fEditShortCut and on OK changes and saves that row.
    pub(super) fn edit_shortcut(&mut self, row: editor::Row) {
        let title = self
            .language_pack
            .text("formEditShortCut.Form.Caption", "Edit Shortcut Key");
        let form = EditShortcutForm {
            caption: row.caption.clone(),
            original: row.key_text.clone(),
            text: row.key_text.clone(),
            last_state: None,
            available: vec![],
            chosen: None,
        };
        self.push_original_dialog(
            title,
            DialogKind::EditShortcut(form),
            move |app, result, _| {
                let DialogResult::EditShortcut(Some(text)) = result else {
                    return;
                };
                let updated = editor::set_line(&app.shortcut_lines(), row.index, &text);
                app.settings
                    .set_text("OriginalShortcutMapText", editor::to_file_text(&updated));
                app.save();
            },
        );
    }

    /// FormShortCut: refreshes the remaining keys when the modifier state changes, and puts the text of a pressed key in the field.
    pub(super) fn capture_shortcut_keys(&mut self, ctx: &egui::Context) {
        let lines = self.shortcut_lines();
        let raw = Self::main_form_raw(&self.language_pack);
        let Some(DialogKind::EditShortcut(form)) =
            self.original_dialogs.last_mut().map(|d| &mut d.kind)
        else {
            return;
        };
        let (modifiers, keys) = ctx.input(|input| {
            let keys: Vec<(egui::Key, egui::Modifiers)> = input
                .events
                .iter()
                .filter_map(|event| match event {
                    egui::Event::Key {
                        key,
                        pressed: true,
                        repeat: false,
                        modifiers,
                        ..
                    } => Some((*key, *modifiers)),
                    _ => None,
                })
                .collect();
            (input.modifiers, keys)
        });
        let state = shift_state(modifiers);
        if form.last_state != Some(state) {
            form.last_state = Some(state);
            form.available = editor::available_keys(&lines, state, &raw);
            form.chosen = None;
        }
        for (key, modifiers) in keys {
            if let Some(vk) = virtual_key(key) {
                let state = shift_state(modifiers);
                if form.last_state != Some(state) {
                    form.last_state = Some(state);
                    form.available = editor::available_keys(&lines, state, &raw);
                }
                form.text = editor::captured_text(vk, state);
            }
        }
        // Remove the pressed key so it does not go to other fields or buttons of the dialog (original: keys do not enter the field).
        ctx.input_mut(|input| {
            input
                .events
                .retain(|event| !matches!(event, egui::Event::Key { .. } | egui::Event::Text(_)))
        });
    }
}

/// Draws the assignment window. Some(0) OK, Some(1) cancel.
pub(super) fn edit_shortcut_ui(
    ui: &mut egui::Ui,
    form: &mut EditShortcutForm,
    language: &compat::Language,
    lines: &[String],
) -> Option<usize> {
    let raw = App::main_form_raw(language);
    let resource = |key: &str, fallback: &str| language.text(&format!("RES.{key}"), fallback);
    let validation = editor::validate(
        &form.text,
        &form.original,
        lines,
        &editor::Texts {
            main_form_raw: &raw,
            resource: &resource,
        },
    );
    let text =
        |key: &str, fallback: &str| language.text(&format!("formEditShortCut.{key}"), fallback);
    let mut choice = None;
    let screen = ui.ctx().content_rect();
    // Keep the capture field, validation, list and all three actions usable
    // when the original 290x383 dialog cannot fit the viewport. The full-size
    // DFM geometry below is unchanged.
    if screen.width() < 335.0 || screen.height() < 440.0 {
        let width = (screen.width() - 40.0).clamp(120.0, 290.0);
        ui.set_width(width);
        ui.set_max_width(width);
        let ok_label = text("Caption.btnOk", "OK");
        let cancel_label = text("Caption.btnCancel", "Cancel");
        let remove_label = text("Caption.btnRemove", "Remove");
        let button_width = ((width - 2.0 * ui.spacing().item_spacing.x) / 3.0).max(32.0);
        let font = egui::TextStyle::Button.resolve(ui.style());
        let button_height = [&ok_label, &cancel_label, &remove_label]
            .into_iter()
            .map(|label| {
                ui.fonts_mut(|fonts| {
                    fonts
                        .layout(
                            label.to_string(),
                            font.clone(),
                            Color32::PLACEHOLDER,
                            (button_width - 2.0 * ui.spacing().button_padding.x).max(1.0),
                        )
                        .size()
                        .y
                })
            })
            .fold(25.0_f32, |h, text_height| h.max(text_height + 8.0));
        let body_height = (screen.height() - button_height - 72.0).max(48.0);
        egui::ScrollArea::vertical()
            .id_salt("compact-shortcut-editor")
            .max_width(width)
            .max_height(body_height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(&form.caption)
                            .strong()
                            .family(egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into())),
                    )
                    .wrap(),
                );
                ui.add(
                    super::form_widgets::text_edit(&mut form.text.clone())
                        .desired_width(ui.available_width())
                        .interactive(false),
                );
                if !validation.tip.is_empty() {
                    ui.add(
                        egui::Label::new(RichText::new(&validation.tip).color(Color32::RED)).wrap(),
                    );
                }
                if !validation.tip2.is_empty() {
                    ui.add(egui::Label::new(&validation.tip2).wrap());
                }
                ui.add(egui::Label::new(text("Caption.lAvailableKeys", "Available Keys")).wrap());
                for (index, item) in form.available.iter().enumerate() {
                    if ui
                        .selectable_label(form.chosen == Some(index), item)
                        .clicked()
                    {
                        form.chosen = Some(index);
                        form.text = editor::replace_key_part(&form.text, item);
                    }
                }
            });
        ui.separator();
        ui.horizontal(|ui| {
            let size = [button_width, button_height];
            if ui
                .add_enabled_ui(validation.ok_enabled, |ui| {
                    ui.add_sized(size, super::dialog_focus::Button::new(&ok_label).wrap())
                })
                .inner
                .clicked()
            {
                choice = Some(0);
            }
            if ui
                .add_sized(size, super::dialog_focus::Button::new(&cancel_label).wrap())
                .clicked()
            {
                choice = Some(1);
            }
            if ui
                .add_sized(size, super::dialog_focus::Button::new(&remove_label).wrap())
                .clicked()
            {
                form.text.clear();
            }
        });
        return choice;
    }
    // Normal-size editor: put the captured gesture across the full width,
    // organize available keys into a compact grid and align all actions at
    // the bottom. Keep the small-screen path above for extreme viewports.
    let width = (screen.width() - 40.0).min(340.0);
    ui.set_width(width);
    ui.set_max_width(width);
    let bold = egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into());
    ui.add(egui::Label::new(RichText::new(&form.caption).strong().family(bold.clone())).wrap());
    ui.add_sized(
        [width, 28.0],
        super::form_widgets::text_edit(&mut form.text.clone()).interactive(false),
    );
    if !validation.tip.is_empty() {
        let color = super::skin_pane::readable_color(
            ui.visuals().error_fg_color,
            ui.visuals().window_fill(),
            4.5,
        );
        ui.add(egui::Label::new(RichText::new(&validation.tip).color(color)).wrap());
    }
    if !validation.tip2.is_empty() {
        ui.add(egui::Label::new(&validation.tip2).wrap());
    }
    ui.add_space(3.0);
    ui.add(
        egui::Label::new(
            RichText::new(text("Caption.lAvailableKeys", "Available Keys"))
                .strong()
                .family(bold),
        )
        .wrap(),
    );
    let frame = egui::Frame::new()
        .fill(ui.visuals().extreme_bg_color)
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .inner_margin(4)
        .corner_radius(3);
    let body_height = (screen.height() - 265.0).clamp(84.0, 190.0);
    frame.show(ui, |ui| {
        ui.set_width((width - 10.0).max(1.0));
        let spacing = ui.spacing().item_spacing.x;
        ui.spacing_mut().scroll.floating = false;
        let cell_width =
            ((ui.available_width() - ui.spacing().scroll.allocated_width() - 2.0 * spacing) / 3.0)
                .max(1.0);
        egui::ScrollArea::vertical()
            .id_salt("remain-keys")
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
            .auto_shrink([false, false])
            .max_height(body_height)
            .show(ui, |ui| {
                for (group, items) in form.available.chunks(3).enumerate() {
                    ui.horizontal(|ui| {
                        for (col, item) in items.iter().enumerate() {
                            let index = group * 3 + col;
                            if ui
                                .add_sized(
                                    [cell_width, 23.0],
                                    egui::Button::selectable(form.chosen == Some(index), item)
                                        .truncate(),
                                )
                                .on_hover_text(item)
                                .clicked()
                            {
                                form.chosen = Some(index);
                                form.text = editor::replace_key_part(&form.text, item);
                            }
                        }
                    });
                }
            });
    });
    ui.separator();
    let ok_label = text("Caption.btnOk", "OK");
    let cancel_label = text("Caption.btnCancel", "Cancel");
    let remove_label = text("Caption.btnRemove", "Remove");
    let button_width = ((width - 2.0 * ui.spacing().item_spacing.x) / 3.0).max(1.0);
    let font = egui::TextStyle::Button.resolve(ui.style());
    let button_height = [&ok_label, &cancel_label, &remove_label]
        .into_iter()
        .map(|label| {
            ui.fonts_mut(|fonts| {
                fonts
                    .layout(
                        label.to_string(),
                        font.clone(),
                        Color32::PLACEHOLDER,
                        (button_width - 2.0 * ui.spacing().button_padding.x).max(1.0),
                    )
                    .size()
                    .y
            })
        })
        .fold(28.0_f32, |h, text_height| h.max(text_height + 8.0));
    ui.horizontal(|ui| {
        let size = [button_width, button_height];
        if ui
            .add_enabled_ui(validation.ok_enabled, |ui| {
                ui.add_sized(size, super::dialog_focus::Button::new(&ok_label).wrap())
            })
            .inner
            .clicked()
        {
            choice = Some(0);
        }
        if ui
            .add_sized(size, super::dialog_focus::Button::new(&cancel_label).wrap())
            .clicked()
        {
            choice = Some(1);
        }
        if ui
            .add_sized(size, super::dialog_focus::Button::new(&remove_label).wrap())
            .clicked()
        {
            form.text.clear();
        }
    });
    choice
}
