//! Native Slint preferences for the real NDR dialog. Winit cannot host two
//! event loops in one process, so the same executable renders the owned
//! preferences window in an isolated child. The original SettingsForm and
//! SettingsAction are authoritative; no settings files are opened by the child.
use super::*;
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::{
    cell::RefCell, io::{BufRead, BufReader, BufWriter, Write}, process::{Child, Command, Stdio},
    rc::Rc, sync::mpsc::{self, Receiver, Sender, TryRecvError}, thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled};
use windows_sys::Win32::UI::WindowsAndMessaging::{IsWindow, GetWindowThreadProcessId, GetForegroundWindow, SetForegroundWindow, GetWindowRect};
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

slint::include_modules!();

#[path = "fluent_settings_layout.rs"]
mod legacy_layout;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
enum Target {
    #[default]
    None,
    Row(usize),
    ColorSelection,
    FunctionSelection,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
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
        Self { kind: 0, label: String::new(), value: String::new(), checked: false,
            choices: Vec::new(), selected: -1, amount: 0.0, read_only: false,
            auxiliary: String::new(), enabled: true, target: Target::None,
            action: None, max: usize::MAX, upper: false, mnemonic: None, key: String::new(),
            step_min: 0, step_max: 0, geometry: [0.0; 5], presentation: 0,
            swatches: Vec::new(), secondary: Vec::new(), tertiary: Vec::new(), headers: Vec::new() }
    }
}
impl Item {
    fn label(kind: i32, label: &str) -> Self {
        let (label, mnemonic) = ndr::msgbox::display_caption(label);
        let mnemonic = mnemonic.and_then(|i| label.chars().nth(i)).map(|c| c.to_ascii_lowercase());
        Self { kind, label, mnemonic, ..Default::default() }
    }
    fn button(label: &str, action: SettingsAction) -> Self {
        Self { action: Some(action), ..Self::label(6, label) }
    }
    fn slint(&self) -> SettingItem {
        SettingItem { kind: self.kind, label: super::numeric_caption(&self.key, &self.label).into(),
            unit: super::numeric_unit(&self.key).into(),
            value: self.value.as_str().into(), checked: self.checked,
            choices: string_model(&self.choices), selected: self.selected,
            amount: self.amount, read_only: self.read_only,
            auxiliary: self.auxiliary.as_str().into(), enabled: self.enabled,
            step_min: self.step_min, step_max: self.step_max,
            left: self.geometry[0], top: self.geometry[1], span: self.geometry[2], height_units: self.geometry[3],
            label_units: self.geometry[4], presentation: self.presentation,
            swatches: if self.swatches.is_empty() { ModelRc::default() } else { ModelRc::new(VecModel::from(self.swatches.iter().map(|s| {
                u32::from_str_radix(s.trim_start_matches('#'), 16).ok().map_or(slint::Color::from_argb_u8(0,0,0,0), |n|
                    slint::Color::from_rgb_u8((n >> 16) as u8, (n >> 8) as u8, n as u8))
            }).collect::<Vec<_>>())) }, secondary: string_model(&self.secondary), tertiary: string_model(&self.tertiary), headers: string_model(&self.headers) }
    }
}
fn caption(s: &str) -> String { ndr::msgbox::display_caption(s).0 }
fn string_model(items: &[String]) -> ModelRc<SharedString> {
    if items.is_empty() { return ModelRc::default(); }
    ModelRc::new(VecModel::from(items.iter().map(|s| SharedString::from(s.as_str())).collect::<Vec<_>>()))
}
fn selected_index(n: Option<usize>) -> i32 {
    n.and_then(|n| i32::try_from(n).ok()).unwrap_or(-1)
}
fn color_bytes(c: egui::Color32) -> [u8; 4] { c.to_array() }

#[derive(Clone, Debug, Serialize, Deserialize)]
struct View {
    title: String,
    page: usize,
    titles: Vec<String>,
    buttons: [String; 3],
    button_mnemonics: [Option<char>; 3],
    tab_mnemonics: Vec<Option<char>>,
    dark: bool,
    colors: [[u8; 4]; 4],
    accent: [u8; 3],
    caption_colors: [[u8; 3]; 2],
    owner: isize,
    owner_pid: u32,
    pages: Vec<Vec<Item>>,
}
impl View {
    fn from_form(form: &SettingsForm, title: &str, dark: bool, owner: isize, ctx: &egui::Context) -> Self {
        let pages = form.tabs.iter().enumerate().map(|(tab, rows)| {
            let mut items = Vec::new();
            for (index, row) in rows.iter().enumerate() {
                let target = Target::Row(index);
                let mut item = match row {
                    Row::Section(s) => Item::label(0, s),
                    Row::Note(s) => Item::label(1, s),
                    Row::Check { label, value, .. } => Item { target, checked: *value, ..Item::label(2, label) },
                    Row::Text { key, label, value, read_only, max, upper } => {
                        // The original grouped color editor is represented by its
                        // actual group actions below, never by a raw replacement string.
                        if key == "ExtensionColors" { continue; }
                        let browse = matches!(key.as_str(), "LeftStartPath" | "RightStartPath");
                        let suggestions: &[&str] = match key.as_str() {
                            "DateFormat" => &["yyyy/MM/dd", "yyyy-MM-dd", "M/d/yyyy", "MM/dd/yyyy", "dd-MMM-yyyy", "MMM dd, yy"],
                            "TimeFormat" => &["HH:mm", "H:mm", "hh:mm tt", "h:mm tt", "HH:mm:ss", "H:mm:ss"],
                            _ => &[],
                        };
                        let (step_min, step_max) = super::numeric_range(key);
                        Item { target, value: value.clone(), read_only: *read_only, max: *max, upper: *upper,
                            choices: suggestions.iter().map(|s| (*s).to_owned()).collect(),
                            selected: selected_index(suggestions.iter().position(|s| *s == value.as_str())),
                            step_min, step_max,
                            auxiliary: if browse { caption(&form.browse_folder) } else { String::new() },
                            action: browse.then_some(SettingsAction::BrowseText(index)), ..Item::label(3, label) }
                    }
                    Row::Folder { label, value, .. } => Item { target, value: value.clone(),
                        auxiliary: caption(&form.browse_folder), action: Some(SettingsAction::BrowseFolder(index)),
                        ..Item::label(3, label) },
                    Row::Program { label, value, .. } => Item { target, value: value.clone(),
                        auxiliary: caption(&form.browse_program), action: Some(SettingsAction::BrowseProgram(index)),
                        ..Item::label(3, label) },
                    Row::Combo { label, choices, selected, .. } => Item { target,
                        choices: choices.iter().map(|(_, s)| caption(s)).collect(),
                        selected: selected_index(*selected), ..Item::label(4, label) },
                    Row::Slider { label, value, .. } => Item { target, amount: *value, ..Item::label(5, label) },
                    Row::FontButton { tree, label } => Item::button(label, SettingsAction::ChooseFont(*tree)),
                    Row::ColorButtons => {
                        let text = rows.iter().find_map(|r| match r {
                            Row::Text { key, value, .. } if key == "ExtensionColors" => Some(value.as_str()), _ => None,
                        }).unwrap_or_default();
                        let groups = color_groups(text);
                        items.push(Item { target: Target::ColorSelection,
                            choices: groups.iter().map(|(_, exts)| exts.join(";")).collect(),
                            swatches: groups.iter().map(|(c, _)| hex_of(colorref_of(c))).collect(),
                            selected: selected_index(form.color_selected.filter(|i| *i < groups.len())),
                            ..Item::label(4, &form.color_captions[0]) });
                        for (i, action) in [(1, SettingsAction::AddColor), (2, SettingsAction::EditColor),
                            (3, SettingsAction::DeleteColor), (4, SettingsAction::ExportColors),
                            (5, SettingsAction::ImportColors)] {
                            items.push(Item::button(&form.color_captions[i], action));
                        }
                        items.push(Item { choices: form.basic_items.clone(),
                            swatches: (0..form.basic_items.len()).map(|i| basic_color_index(i).and_then(|n| basic_color(&form.draft, n)).unwrap_or_default()).collect(),
                            ..Item::label(8, &form.color_captions[7]) });
                        continue;
                    }
                    Row::FunctionKeys => {
                        let rows: Vec<_> = (0..form.function_keys.bindings.len()).map(|i| form.function_keys.row(i)).collect();
                        let choices = rows.iter().map(|r| r[0].clone()).collect();
                        let headers = form.captions.get("ListViewCols.lvFunctionKey").map(String::as_str).unwrap_or("Key;Name;Command").split(';').map(str::to_owned).collect();
                        items.push(Item { target: Target::FunctionSelection, choices,
                            secondary: rows.iter().map(|r| r[1].clone()).collect(),
                            tertiary: rows.iter().map(|r| r[3].clone()).collect(), headers,
                            selected: selected_index(form.function_keys.selected()), ..Item::label(4, &form.tab_titles[tab]) });
                        items.push(Item::button(&form.language.text("formPreferences.Caption.btnEditFunc", "Edit"), SettingsAction::EditFunctionKey));
                        items.push(Item::button(&form.language.text("formPreferences.Caption.btnFuncDelete", "Delete"), SettingsAction::ResetFunctionKey));
                        continue;
                    }
                };
                if let Some(key) = row_key(row) { item.key = key.to_owned(); }
                items.push(item);
            }
            legacy_layout::arrange(form, tab, items)
        }).collect();
        let style = ctx.style();
        let v = &style.visuals;
        let palette = super::super::system_commands::theme_palette(&form.draft.text("Theme", ndr::styles::DEFAULT_THEME));
        Self { title: caption(title), page: form.tab.min(form.tabs.len().saturating_sub(1)),
            titles: form.tab_titles.iter().map(|s| caption(s)).collect(),
            buttons: form.button_captions.clone().map(|s| caption(&s)),
            button_mnemonics: form.button_captions.clone().map(|s| Item::label(6, &s).mnemonic),
            tab_mnemonics: form.tab_titles.iter().map(|s| Item::label(6, s).mnemonic).collect(),
            dark, owner, owner_pid: std::process::id(),
            colors: [color_bytes(v.panel_fill), color_bytes(v.window_fill),
                color_bytes(v.text_color()), color_bytes(v.widgets.noninteractive.bg_stroke.color)],
            accent: palette.accent, caption_colors: [palette.app, palette.text], pages }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum EditValue { Text(String), Check(bool), Choice(i32), Amount(f32) }
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Edit { page: usize, target: Target, value: EditValue }
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Answer { page: usize, edits: Vec<Edit>, action: Option<SettingsAction> }
#[derive(Debug, Serialize, Deserialize)]
enum Event { Ready, Answer(Answer), Error(String) }
#[derive(Debug, Serialize, Deserialize)]
enum Request { Show(View), Suspend }

/// Apply only explicitly edited rows, never a stale clone of settings.json.
/// All conversion, range validation and saving remain in SettingsForm::commit.
fn apply_answer(form: &mut SettingsForm, answer: &Answer) -> Result<(), String> {
    if answer.action == Some(SettingsAction::Cancel) { return Ok(()); }
    if answer.page >= form.tabs.len() { return Err("Invalid settings page".into()); }
    // Validate every edit before mutating any row.
    for edit in &answer.edits {
        let rows = form.tabs.get(edit.page).ok_or("Invalid settings page")?;
        let valid = match (edit.target, &edit.value) {
            (Target::Row(i), EditValue::Text(s)) => match rows.get(i) {
                Some(Row::Text { read_only: false, max, .. }) => s.chars().count() <= *max,
                Some(Row::Folder { .. } | Row::Program { .. }) => true, _ => false,
            },
            (Target::Row(i), EditValue::Check(_)) => matches!(rows.get(i), Some(Row::Check { .. })),
            (Target::Row(i), EditValue::Choice(n)) => match rows.get(i) {
                Some(Row::Combo { choices, .. }) => *n == -1 || (*n >= 0 && (*n as usize) < choices.len()), _ => false,
            },
            (Target::Row(i), EditValue::Amount(n)) => n.is_finite() && (0.0..=255.0).contains(n) && matches!(rows.get(i), Some(Row::Slider { .. })),
            (Target::ColorSelection, EditValue::Choice(n)) => edit.page == 2 && (*n == -1 || (*n >= 0 && rows.iter().find_map(|r| match r {
                Row::Text { key, value, .. } if key == "ExtensionColors" => Some(color_groups(value).len()), _ => None,
            }).is_some_and(|len| (*n as usize) < len))),
            (Target::FunctionSelection, EditValue::Choice(n)) => edit.page == 6 && *n >= 0 && (*n as usize) < form.function_keys.bindings.len(),
            _ => false,
        };
        if !valid { return Err("Invalid settings edit".into()); }
    }
    for edit in &answer.edits {
        match edit.target {
            Target::Row(i) => match (&mut form.tabs[edit.page][i], &edit.value) {
                (Row::Text { value, upper, .. }, EditValue::Text(s)) => *value = if *upper { s.to_uppercase() } else { s.clone() },
                (Row::Folder { value, .. } | Row::Program { value, .. }, EditValue::Text(s)) => *value = s.clone(),
                (Row::Check { value, .. }, EditValue::Check(b)) => *value = *b,
                (Row::Combo { selected, .. }, EditValue::Choice(n)) => *selected = usize::try_from(*n).ok(),
                (Row::Slider { value, .. }, EditValue::Amount(n)) => *value = *n,
                _ => unreachable!("validated row type"),
            },
            Target::ColorSelection => if let EditValue::Choice(n) = edit.value { form.color_selected = usize::try_from(n).ok(); },
            Target::FunctionSelection => if let EditValue::Choice(n) = edit.value {
                form.function_keys.grid.click(n as usize, egui::Modifiers::NONE, false);
            },
            Target::None => unreachable!("validated target"),
        }
    }
    if answer.edits.iter().any(|e| e.page == 3 && match e.target {
        Target::Row(i) => form.tabs[3].get(i).and_then(row_key).is_some_and(|key| matches!(key, "ShowDeleteButton" | "DefaultDeleteButton")),
        _ => false,
    }) { delete_button_rule(&mut form.tabs[3]); }
    if let Some(Row::Check { value, .. }) = form.row_mut("UseNexusFileColorMap") {
        let enabled = *value;
        form.draft.set_flag("UseNexusFileColorMap", enabled);
    }
    form.tab = answer.page;
    Ok(())
}

fn write_message(out: &mut impl Write, message: &impl Serialize) -> Result<(), String> {
    serde_json::to_writer(&mut *out, message).map_err(|e| e.to_string())?;
    out.write_all(b"\n").and_then(|_| out.flush()).map_err(|e| e.to_string())
}
fn send_event(event: &Event) -> Result<(), String> {
    write_message(&mut BufWriter::new(std::io::stdout().lock()), event)
}

struct Editor {
    view: View,
    edits: Vec<Edit>,
    active: bool,
}
impl Editor {
    fn set_page(&mut self, ui: &FluentSettings, page: usize) {
        if page >= self.view.pages.len() { return; }
        self.view.page = page;
        ui.set_page(page as i32);
        ui.set_page_height(self.view.pages[page].iter().map(|i| i.geometry[1] + i.geometry[3] + 4.0).fold(437.0_f32, f32::max));
        ui.set_items(ModelRc::new(VecModel::from(self.view.pages[page].iter().map(Item::slint).collect::<Vec<_>>())));
    }
    fn load(&mut self, ui: &FluentSettings, view: View) {
        self.view = view;
        self.edits.clear();
        self.apply_view(ui);
    }
    fn apply_view(&mut self, ui: &FluentSettings) {
        ui.set_heading(self.view.title.as_str().into());
        ui.set_pages(string_model(&self.view.titles));
        ui.set_ok_text(self.view.buttons[0].as_str().into());
        ui.set_cancel_text(self.view.buttons[1].as_str().into());
        ui.set_apply_text(self.view.buttons[2].as_str().into());
        ui.set_dark(self.view.dark);
        let [surface, panel, fg, border] = self.view.colors.map(|[r,g,b,a]| slint::Color::from_argb_u8(a,r,g,b));
        ui.set_surface(surface); ui.set_panel(panel); ui.set_foreground(fg); ui.set_border(border);
        let [r,g,b] = self.view.accent;
        ui.set_accent(slint::Color::from_rgb_u8(r,g,b));
        sync_theme_accent(ui);
        self.set_page(ui, self.view.page);
        self.active = true;
    }
    fn edit(&mut self, ui: &FluentSettings, index: i32, value: EditValue) {
        if !self.active { return; }
        let Ok(index) = usize::try_from(index) else { return };
        let Some(item) = self.view.pages[self.view.page].get_mut(index) else { return };
        if !item.enabled || item.read_only || item.target == Target::None { return; }
        let (value, refresh) = match value {
            EditValue::Text(s) if item.kind == 3 => {
                let normalized: String = if item.upper { s.to_uppercase() } else { s.clone() }.chars().take(item.max).collect();
                let refresh = normalized != s;
                item.value = normalized.clone();
                (EditValue::Text(normalized), refresh)
            }
            EditValue::Check(b) if item.kind == 2 => { item.checked = b; (EditValue::Check(b), true) }
            EditValue::Choice(n) if item.kind == 4 && n >= 0 && (n as usize) < item.choices.len() => {
                item.selected = n; (EditValue::Choice(n), item.presentation != 0)
            }
            EditValue::Amount(n) if item.kind == 5 && n.is_finite() => {
                item.amount = n.round().clamp(if item.key == "WindowAlpha" { 20.0 } else { 0.0 }, 255.0); (EditValue::Amount(item.amount), true)
            }
            _ => return,
        };
        let target = item.target;
        let delete_rule = matches!(item.key.as_str(), "ShowDeleteButton" | "DefaultDeleteButton");
        if refresh { ui.get_items().set_row_data(index, item.slint()); }
        let page = self.view.page;
        self.edits.retain(|e| !(e.page == page && e.target == target));
        self.edits.push(Edit { page, target, value });
        if delete_rule {
            let items = &mut self.view.pages[page];
            let visible = items.iter().find(|i| i.key == "ShowDeleteButton").is_some_and(|i| i.checked);
            if !visible {
                if let Some((index, item)) = items.iter_mut().enumerate().find(|(_, i)| i.key == "DefaultDeleteButton" && i.selected == 0) {
                    item.selected = 1;
                    let target = item.target;
                    ui.get_items().set_row_data(index, item.slint());
                    self.edits.retain(|e| !(e.page == page && e.target == target));
                    self.edits.push(Edit { page, target, value: EditValue::Choice(1) });
                }
            }
        }
    }
    fn replace_text(&mut self, ui: &FluentSettings, i: i32, text: String) {
        self.edit(ui, i, EditValue::Text(text));
        if let Some(item) = self.view.pages[self.view.page].get(i as usize) {
            ui.get_items().set_row_data(i as usize, item.slint());
        }
    }
    fn step_text(&mut self, ui: &FluentSettings, i: i32, delta: i32) -> SharedString {
        let Some(item) = self.view.pages[self.view.page].get(i as usize) else { return SharedString::default() };
        if !self.active || !item.enabled || item.read_only || item.step_max <= item.step_min || !matches!(delta, -1 | 1) { return item.value.as_str().into(); }
        let n = item.value.trim().parse::<f64>().ok().filter(|n| n.is_finite()).map_or(item.step_min, |n| (n.round() as i32).saturating_add(delta)).clamp(item.step_min, item.step_max);
        // Return the new authoritative value directly to the live text input.
        // A user edit can replace its one-way binding; do not depend on a model
        // row refresh to overwrite the edit buffer after clicking a stepper.
        let value = n.to_string();
        self.edit(ui, i, EditValue::Text(value.clone()));
        value.as_str().into()
    }
    fn finish(&mut self, ui: &FluentSettings, action: Option<SettingsAction>) {
        if !self.active { return; }
        self.active = false;
        // Restore the verified owner before hiding the foreground dialog.
        // Never steal focus from an unrelated app.
        unsafe {
            let owner = self.view.owner as _;
            let mut owner_pid = 0;
            let mut foreground_pid = 0;
            GetWindowThreadProcessId(owner, &mut owner_pid);
            GetWindowThreadProcessId(GetForegroundWindow(), &mut foreground_pid);
            if IsWindow(owner) != 0 && owner_pid == self.view.owner_pid {
                EnableWindow(owner, 1);
                if foreground_pid == std::process::id() { SetForegroundWindow(owner); }
            }
        }
        let _ = ui.hide();
        if send_event(&Event::Answer(Answer { page: self.view.page, edits: std::mem::take(&mut self.edits), action })).is_err() {
            let _ = slint::quit_event_loop();
        }
    }
}

// Slint 1.19.1's public Palette accent is read-only. Use the exact-version
// core context to supply NDR's skin accent instead of the Windows accent.
// This process is dedicated to the preferences dialog; no OS setting changes.
fn sync_theme_accent(ui: &FluentSettings) {
    let color = ui.get_accent();
    let _ = i_slint_core::context::with_existing_context(|ctx| {
        if ctx.accent_color() != color { ctx.set_accent_color(color); }
    });
}

// Keep the main window's actual small icon, including its Windows-selected
// raster size. Duplicate the borrowed handle locally, so its lifetime does
// not depend on the owner's icon cache. A PNG fallback is set by Winit.
struct OwnerCaptionIcon(windows_sys::Win32::UI::WindowsAndMessaging::HICON);
impl OwnerCaptionIcon {
    fn copy_from(owner: isize) -> Option<Self> {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CopyIcon, SendMessageTimeoutW, ICON_SMALL, SMTO_ABORTIFHUNG, WM_GETICON,
        };
        let mut source = 0usize;
        unsafe {
            if SendMessageTimeoutW(owner as _, WM_GETICON, ICON_SMALL as usize, 0,
                SMTO_ABORTIFHUNG, 200, &mut source) == 0 || source == 0 {
                return None;
            }
            let handle = CopyIcon(source as _);
            if handle.is_null() { None } else { Some(Self(handle)) }
        }
    }
    fn apply(&self, window: &winit::window::Window) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, ICON_SMALL, WM_SETICON};
        if let Ok(handle) = window.window_handle() {
            if let RawWindowHandle::Win32(handle) = handle.as_raw() {
                unsafe { SendMessageW(handle.hwnd.get() as _, WM_SETICON, ICON_SMALL as usize, self.0 as isize); }
            }
        }
    }
}
impl Drop for OwnerCaptionIcon {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon(self.0); }
    }
}

// Reuse the main window's DWM caption palette, not the OS accent.
// Older Windows retains the skin's native light/dark fallback.
fn apply_preferences_caption(window: &winit::window::Window, colors: [[u8; 3]; 2]) {
    if let Ok(handle) = window.window_handle() {
        if let RawWindowHandle::Win32(handle) = handle.as_raw() {
            let _ = native::set_window_caption_colors(handle.hwnd.get(), colors[0], colors[1]);
        }
    }
}

// Centre the owned preferences on its main window, clamped to that monitor's
// work area. All geometry is in physical desktop pixels (including negatives).
fn owner_bounds(owner: isize) -> Option<(RECT, RECT)> {
    let hwnd = owner as _;
    let mut rect = RECT::default();
    unsafe {
        if IsWindow(hwnd) == 0 || GetWindowRect(hwnd, &mut rect) == 0 { return None; }
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if monitor.is_null() || GetMonitorInfoW(monitor, &mut info) == 0 { return None; }
        Some((rect, info.rcWork))
    }
}

fn centered_axis(a: i32, b: i32, size: u32, low: i32, high: i32) -> i32 {
    let (a,b,size,low,high) = (a as i64,b as i64,size as i64,low as i64,high as i64);
    ((a+b-size)/2).clamp(low, (high-size).max(low)) as i32
}

fn position_preferences(ui: &FluentSettings, native: &winit::window::Window, owner: isize, initial: bool) {
    let Some((parent, work)) = owner_bounds(owner) else { return };
    let outer = native.outer_size();
    let inner = native.inner_size();
    let scale = native.scale_factor();
    let frame_w = outer.width.saturating_sub(inner.width);
    let frame_h = outer.height.saturating_sub(inner.height);
    let available_w = ((work.right-work.left).max(1) as u32).saturating_sub(frame_w).max(1);
    let available_h = ((work.bottom-work.top).max(1) as u32).saturating_sub(frame_h).max(1);
    // Let the scrollable form fit a small physical work area at high DPI.
    ui.set_min_dialog_width(logical_dialog_minimum(580.0, available_w, scale));
    ui.set_min_dialog_height(logical_dialog_minimum(410.0, available_h, scale));
    let wanted_w = if initial { (860.0*scale).round() as u32 } else { inner.width };
    let wanted_h = if initial { (675.0*scale).round() as u32 } else { inner.height };
    let size = slint::PhysicalSize::new(wanted_w.min(available_w), wanted_h.min(available_h));
    ui.window().set_size(size);
    let outer = native.outer_size();
    native.set_outer_position(winit::dpi::PhysicalPosition::new(
        centered_axis(parent.left,parent.right,outer.width,work.left,work.right),
        centered_axis(parent.top,parent.bottom,outer.height,work.top,work.bottom),
    ));
}

fn logical_dialog_minimum(preferred: f32, available: u32, scale: f64) -> f32 {
    preferred.min((f64::from(available) / scale.max(0.01)).floor().max(1.0) as f32)
}

// Await creation of the hidden native window (where Winit reads the OS
// accent) and install the skin accent before its very first visible frame.
fn show_themed(ui: &FluentSettings, owner: isize, initial: bool, caption_colors: [[u8; 3]; 2], owner_icon: Option<Rc<OwnerCaptionIcon>>) {
    let weak = ui.as_weak();
    if let Err(e) = slint::spawn_local(async move {
        let Some(ui) = weak.upgrade() else { return };
        let result = async {
            let native = ui.window().winit_window().await?;
            native.set_theme(Some(if ui.get_dark() { winit::window::Theme::Dark } else { winit::window::Theme::Light }));
            sync_theme_accent(&ui);
            apply_preferences_caption(&native, caption_colors);
            if let Some(icon) = owner_icon.as_ref() { icon.apply(&native); }
            position_preferences(&ui, &native, owner, initial);
            ui.show()?;
            Ok::<(), slint::PlatformError>(())
        }.await;
        match result {
            Ok(()) => { let _ = send_event(&Event::Ready); }
            Err(e) => { let _ = send_event(&Event::Error(e.to_string())); let _ = slint::quit_event_loop(); }
        }
    }) {
        let _ = send_event(&Event::Error(e.to_string()));
        let _ = slint::quit_event_loop();
    }
}

fn child_main() -> Result<(), String> {
    let mut reader = BufReader::new(std::io::stdin());
    let mut line = String::new();
    if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 { return Err("Missing owner".into()); }
    let Request::Show(view) = serde_json::from_str(&line).map_err(|e| e.to_string())? else { return Err("Missing initial settings view".into()); };
    let owner = view.owner;
    let dark = view.dark;
    let caption_colors = view.caption_colors;
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(owner as _, &mut pid); }
    if owner == 0 || pid == 0 || pid != view.owner_pid { return Err("Invalid NDR preferences owner".into()); }
    use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
    let owner_icon = OwnerCaptionIcon::copy_from(owner).map(Rc::new);
    // Use the same embedded PNG as the eframe main viewport. Winit owns
    // the icon handles; the child remains an owned, non-taskbar dialog.
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../../assets/ndr-icon.png"))
        .map_err(|e| format!("Invalid embedded NDR icon: {e}"))?;
    let icon = winit::window::Icon::from_rgba(icon.rgba, icon.width, icon.height)
        .map_err(|e| format!("Invalid NDR window icon: {e}"))?;
    slint::BackendSelector::new().backend_name("winit".into()).renderer_name("software".into())
        .with_winit_window_attributes_hook(move |a| {
            let a = a.with_owner_window(owner as _).with_skip_taskbar(true).with_visible(false)
                .with_window_icon(Some(icon.clone())).with_taskbar_icon(Some(icon.clone()))
                .with_theme(Some(if dark { winit::window::Theme::Dark } else { winit::window::Theme::Light }));
            // Create on the correct monitor before querying the DPI or sizing.
            if let Some((_, work)) = owner_bounds(owner) {
                a.with_position(winit::dpi::PhysicalPosition::new(work.left+1,work.top+1))
            } else { a }
        })
        .select().map_err(|e| e.to_string())?;
    let ui = FluentSettings::new().map_err(|e| e.to_string())?;
    let state = Rc::new(RefCell::new(Editor { view, edits: Vec::new(), active: false }));
    let weak = ui.as_weak();
    let chrome_state = state.clone();
    ui.window().on_winit_window_event(move |window, event| {
        use winit::{event::{ElementState, WindowEvent}, keyboard::{Key, NamedKey}};
        if let WindowEvent::KeyboardInput { event, .. } = event {
            if event.logical_key == Key::Named(NamedKey::Escape) {
                if event.state == ElementState::Pressed && !event.repeat {
                    let inner = i_slint_core::window::WindowInner::from_pub(window);
                    let popup_open = !inner.active_popups().is_empty();
                    if popup_open {
                        inner.close_top_popup();
                    } else if let Some(ui) = weak.upgrade() {
                        ui.invoke_finish(0);
                    }
                }
                return EventResult::PreventDefault;
            }
        }
        if let Some(ui) = weak.upgrade() { sync_theme_accent(&ui); }
        if matches!(event, winit::event::WindowEvent::ThemeChanged(_)) {
            if let Ok(editor) = chrome_state.try_borrow() {
                let _ = window.with_winit_window(|native| apply_preferences_caption(native, editor.view.caption_colors));
            }
            EventResult::PreventDefault
        } else { EventResult::Propagate }
    });
    state.borrow_mut().apply_view(&ui);
    let weak = ui.as_weak();
    let s = state.clone();
    ui.on_select_page(move |p| { if let Some(ui) = weak.upgrade() { s.borrow_mut().set_page(&ui, p.max(0) as usize); } });
    macro_rules! on_edit {
        ($register:ident, $convert:expr) => {{
            let weak = ui.as_weak(); let state = state.clone();
            ui.$register(move |i, v| { if let Some(ui) = weak.upgrade() { state.borrow_mut().edit(&ui, i, ($convert)(v)); } });
        }};
    }
    on_edit!(on_edit_text, |v: SharedString| EditValue::Text(v.to_string()));
    on_edit!(on_edit_check, EditValue::Check);
    on_edit!(on_edit_choice, EditValue::Choice);
    on_edit!(on_edit_amount, EditValue::Amount);
    let weak = ui.as_weak(); let s = state.clone();
    ui.on_suggest_text(move |i, v| { if let Some(ui) = weak.upgrade() { s.borrow_mut().replace_text(&ui, i, v.to_string()); } });
    let weak = ui.as_weak(); let s = state.clone();
    ui.on_step_text(move |i, v| weak.upgrade().map_or_else(SharedString::default, |ui| s.borrow_mut().step_text(&ui, i, v)));
    let weak = ui.as_weak(); let s = state.clone();
    ui.on_row_action(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        let action = { let s = s.borrow(); s.view.pages[s.view.page].get(i as usize).and_then(|item| item.action) };
        if let Some(action) = action { s.borrow_mut().finish(&ui, Some(action)); }
    });
    let weak = ui.as_weak(); let s = state.clone();
    ui.on_activate_list(move |i, row| {
        let Some(ui) = weak.upgrade() else { return };
        let mut state = s.borrow_mut();
        let Some(item) = state.view.pages[state.view.page].get(i as usize) else { return };
        if row < 0 || row as usize >= item.choices.len() { return; }
        let action = if item.kind == 8 {
            basic_color_index(row as usize).map(SettingsAction::ChangeBasicColor)
        } else {
            let action = match item.target { Target::ColorSelection => SettingsAction::ChangeColor, Target::FunctionSelection => SettingsAction::EditFunctionKey, _ => return };
            state.edit(&ui, i, EditValue::Choice(row));
            Some(action)
        };
        if action.is_some() { state.finish(&ui, action); }
    });
    let weak = ui.as_weak(); let s = state.clone();
    ui.on_edit_function(move || {
        if let Some(ui) = weak.upgrade() {
            let mut state = s.borrow_mut();
            if state.view.page == 6 { state.finish(&ui, Some(SettingsAction::EditFunctionKey)); }
        }
    });
    let weak = ui.as_weak(); let s = state.clone();
    ui.on_finish(move |n| { if let Some(ui) = weak.upgrade() { s.borrow_mut().finish(&ui, Some(match n { 1 => SettingsAction::Ok, 2 => SettingsAction::Apply, _ => SettingsAction::Cancel })); } });
    let weak = ui.as_weak(); let s = state.clone();
    ui.on_accelerator(move |key| {
        let Some(ui) = weak.upgrade() else { return false };
        let Some(key) = key.chars().next().map(|c| c.to_ascii_lowercase()) else { return false };
        let mut state = s.borrow_mut();
        if let Some(i) = state.view.button_mnemonics.iter().position(|m| *m == Some(key)) {
            state.finish(&ui, Some([SettingsAction::Ok, SettingsAction::Cancel, SettingsAction::Apply][i]));
            return true;
        }
        if let Some(i) = state.view.tab_mnemonics.iter().position(|m| *m == Some(key)) {
            state.set_page(&ui, i);
            return true;
        }
        let items = &state.view.pages[state.view.page];
        let Some(index) = items.iter().position(|item| item.mnemonic == Some(key) && item.enabled) else { return false };
        let item = &items[index];
        if item.kind == 2 {
            let checked = !item.checked;
            state.edit(&ui, index as i32, EditValue::Check(checked));
            ui.get_items().set_row_data(index, state.view.pages[state.view.page][index].slint());
            true
        } else if item.kind == 6 {
            let action = item.action;
            if action.is_some() { state.finish(&ui, action); true } else { false }
        } else { false }
    });
    let weak = ui.as_weak(); let s = state.clone();
    ui.on_reset_function(move || {
        if let Some(ui) = weak.upgrade() {
            let mut state = s.borrow_mut();
            if state.view.page == 6 { state.finish(&ui, Some(SettingsAction::ResetFunctionKey)); }
        }
    });
    let weak = ui.as_weak(); let s = state.clone();
    ui.window().on_close_requested(move || {
        if let Some(ui) = weak.upgrade() { s.borrow_mut().finish(&ui, Some(SettingsAction::Cancel)); }
        slint::CloseRequestResponse::HideWindow
    });
    let (tx, rx) = mpsc::channel::<Request>();
    let weak = ui.as_weak(); let s = state.clone();
    let reload_icon = owner_icon.clone();
    ui.on_reload(move || {
        if let Some(ui) = weak.upgrade() {
            match rx.try_recv() {
                Ok(Request::Show(view)) => {
                    let caption_colors = view.caption_colors;
                    s.borrow_mut().load(&ui, view);
                    show_themed(&ui, owner, false, caption_colors, reload_icon.clone());
                }
                Ok(Request::Suspend) => s.borrow_mut().finish(&ui, None),
                Err(_) => {}
            }
        }
    });
    let weak = ui.as_weak();
    thread::spawn(move || {
        for line in reader.lines() {
            let Ok(line) = line else { break };
            let Ok(request) = serde_json::from_str::<Request>(&line) else { break };
            if tx.send(request).is_err() { break; }
            let weak = weak.clone();
            if slint::invoke_from_event_loop(move || { if let Some(ui) = weak.upgrade() { ui.invoke_reload(); } }).is_err() { break; }
        }
        let _ = slint::quit_event_loop();
    });
    show_themed(&ui, owner, true, caption_colors, owner_icon.clone());
    slint::run_event_loop_until_quit().map_err(|e| e.to_string())
}
pub(crate) fn run_child() {
    if let Err(e) = child_main() { let _ = send_event(&Event::Error(e)); }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase { Starting, Visible, Hiding, Suspended }

// Keep two lightweight pipe workers for the lifetime of the owner process.
// A session owns all of its pipes, messages and completion receivers; an
// idle worker holds none of them. Repeated preferences no longer create
// two Windows threads (and their per-thread heap state) on every open.
type PipeJob = Box<dyn FnOnce() + Send + 'static>;
struct PipeWorkers { reader: Sender<PipeJob>, writer: Sender<PipeJob> }
impl PipeWorkers {
    fn start(name: &str) -> Result<Sender<PipeJob>, String> {
        let (send, receive) = mpsc::channel::<PipeJob>();
        thread::Builder::new().name(name.into()).spawn(move || {
            for job in receive { job(); }
        }).map_err(|e| e.to_string())?;
        Ok(send)
    }
    fn shared() -> Result<&'static Self, String> {
        static WORKERS: std::sync::OnceLock<Result<PipeWorkers, String>> = std::sync::OnceLock::new();
        WORKERS.get_or_init(|| Ok(Self { reader: Self::start("ndr-preferences-read")?, writer: Self::start("ndr-preferences-write")? })).as_ref().map_err(Clone::clone)
    }
    fn submit(worker: &Sender<PipeJob>, job: impl FnOnce() + Send + 'static) -> Result<Receiver<()>, String> {
        let (done, receive) = mpsc::sync_channel(1);
        worker.send(Box::new(move || { job(); let _ = done.send(()); })).map_err(|_| "Preferences pipe worker stopped".to_owned())?;
        Ok(receive)
    }
}

pub(in crate::ui) struct Session {
    serial: u64,
    child: Child,
    tx: Option<Sender<Request>>,
    rx: Receiver<Event>,
    owner: isize,
    owner_disabled: bool,
    owner_pid: u32,
    phase: Phase,
    started: Instant,
    pending_action: Option<SettingsAction>,
    closing: std::sync::Arc<std::sync::atomic::AtomicBool>,
    completions: [Option<Receiver<()>>; 2],
}
impl Session {
    fn spawn(serial: u64, view: View, ctx: &egui::Context) -> Result<Self, String> {
        let workers = PipeWorkers::shared()?;
        let mut child = Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
            .arg("--ndr-fluent-settings-child")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
            .spawn().map_err(|e| e.to_string())?;
        let mut stdin = BufWriter::with_capacity(32 * 1024, child.stdin.take().expect("piped stdin"));
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, input) = mpsc::channel::<Request>();
        let (output, rx) = mpsc::channel::<Event>();
        let wake = ctx.clone();
        let closing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_closing = closing.clone();
        let mut session = Self { serial, child, tx: Some(tx), rx, owner: view.owner, owner_pid: view.owner_pid, owner_disabled: false, phase: Phase::Suspended, started: Instant::now(), pending_action: None, closing, completions: [None, None] };
        session.completions[0] = Some(PipeWorkers::submit(&workers.reader, move || {
            for line in BufReader::new(stdout).lines() {
                if reader_closing.load(std::sync::atomic::Ordering::Acquire) { return; }
                let event = match line {
                    Ok(line) => serde_json::from_str::<Event>(&line).unwrap_or_else(|e| Event::Error(e.to_string())),
                    Err(e) => Event::Error(e.to_string()),
                };
                if output.send(event).is_err() { return; }
                if !reader_closing.load(std::sync::atomic::Ordering::Acquire) { wake.request_repaint(); }
            }
            if !reader_closing.load(std::sync::atomic::Ordering::Acquire) {
                let _ = output.send(Event::Error("Preferences renderer exited".into()));
                wake.request_repaint();
            }
        })?);
        session.completions[1] = Some(PipeWorkers::submit(&workers.writer, move || {
            for request in input {
                if write_message(&mut stdin, &request).is_err() { break; }
            }
        })?);
        session.send(view)?;
        Ok(session)
    }
    fn owns_window(&self) -> bool {
        let mut pid = 0;
        unsafe { IsWindow(self.owner as _) != 0 && GetWindowThreadProcessId(self.owner as _, &mut pid) != 0 && pid == self.owner_pid && pid != 0 }
    }
    fn disable_owner(&mut self) {
        if !self.owner_disabled && self.owns_window() && unsafe { IsWindowEnabled(self.owner as _) != 0 } {
            unsafe { EnableWindow(self.owner as _, 0); }
            self.owner_disabled = true;
        }
    }
    fn enable_owner(&mut self) {
        if self.owner_disabled {
            if self.owns_window() { unsafe { EnableWindow(self.owner as _, 1); } }
            self.owner_disabled = false;
        }
    }
    fn send(&mut self, view: View) -> Result<(), String> {
        if view.owner != self.owner || view.owner_pid != self.owner_pid || !self.owns_window() {
            return Err("Preferences owner changed".into());
        }
        self.disable_owner();
        if let Err(e) = self.send_request(Request::Show(view)) { self.enable_owner(); return Err(e); }
        self.phase = Phase::Starting;
        self.started = Instant::now();
        Ok(())
    }
    fn send_request(&self, request: Request) -> Result<(), String> {
        self.tx.as_ref().ok_or_else(|| "Preferences pipe closed".to_owned())?.send(request).map_err(|e| e.to_string())
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        // Only this explicitly spawned child can be terminated, never other NDR instances.
        self.closing.store(true, std::sync::atomic::Ordering::Release);
        // Release the sender before waiting for the blocked writer. Child
        // exit closes both pipes; idle workers retain no session context.
        drop(self.tx.take());
        self.enable_owner();
        // EOF on the request pipe already tells the child to quit its Slint
        // event loop. On a normal completed dialog let it destroy its native
        // window and accessibility resources before the process disappears.
        // Never wait indefinitely for a stuck or failed renderer.
        let graceful = match self.child.try_wait() {
            Ok(Some(_)) => true,
            Ok(None) if self.phase == Phase::Suspended => {
                use std::os::windows::io::AsRawHandle;
                use windows_sys::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject};
                let signaled = unsafe { WaitForSingleObject(self.child.as_raw_handle(), 200) } == WAIT_OBJECT_0;
                signaled && self.child.wait().is_ok()
            }
            _ => false,
        };
        let exited = graceful || if self.child.kill().is_ok() { self.child.wait().is_ok() } else { matches!(self.child.try_wait(), Ok(Some(_))) };
        #[cfg(feature = "allocation-audit")]
        crate::allocation_audit::record_retirement(graceful, exited);
        if exited {
            for done in &mut self.completions {
                if let Some(done) = done.take() {
                    if done.recv_timeout(Duration::from_secs(2)).is_err() { log::warn!("Preferences pipe retirement delayed"); }
                }
            }
        }
    }
}

impl App {
    pub(in crate::ui) fn fluent_settings_ui(&mut self, ctx: &egui::Context) -> bool {
        // The existing screenshot/regression harness is retained until its
        // separate native-window capture is migrated. No changes to installed settings.
        if self.options.smoke_seconds.is_some() || self.hwnd == 0 { return false; }
        let serial = self.original_dialogs.iter().rev().find_map(|d| matches!(d.kind, DialogKind::Settings(_)).then_some(d.serial));
        if self.fluent_settings.as_ref().is_some_and(|s| Some(s.serial) != serial) { self.fluent_settings = None; }
        let Some(serial) = serial else { return false };
        if self.fluent_settings_failed == Some(serial) { return false; }
        let mut session = self.fluent_settings.take();
        let mut fail = None;
        if let Some(s) = session.as_mut() {
            loop {
                match s.rx.try_recv() {
                    Ok(Event::Ready) => { if s.phase == Phase::Starting { s.phase = Phase::Visible; } }
                    Ok(Event::Answer(answer)) => {
                        s.phase = Phase::Suspended;
                        s.enable_owner();
                        let result = self.settings_form().ok_or_else(|| "Missing settings form".to_string()).and_then(|f| apply_answer(f, &answer));
                        match result {
                            Ok(()) => s.pending_action = answer.action,
                            Err(e) => { fail = Some(e); break; }
                        }
                    }
                    Ok(Event::Error(e)) => { fail = Some(e); break; }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => { fail = Some("Preferences pipe disconnected".into()); break; }
                }
            }
            if matches!(s.phase, Phase::Starting | Phase::Hiding) && s.started.elapsed() > Duration::from_secs(10) { fail = Some("Preferences renderer response timeout".into()); }
        }
        if let Some(error) = fail {
            log::warn!("Fluent preferences fallback: {error}");
            self.fluent_settings_failed = Some(serial);
            drop(session);
            return false;
        }
        if !self.original_dialogs.iter().any(|d| d.serial == serial) { drop(session); return false; }
        let can_show = self.original_dialogs.last().is_some_and(|d| d.serial == serial) && self.msgboxes.is_empty() && !self.job.as_ref().is_some_and(|j| j.modal.is_some());
        if !can_show {
            if let Some(s) = session.as_mut() {
                if matches!(s.phase, Phase::Starting | Phase::Visible) {
                    if s.send_request(Request::Suspend).is_err() {
                        self.fluent_settings_failed = Some(serial);
                        drop(session);
                        return false;
                    }
                    s.phase = Phase::Hiding;
                    s.started = Instant::now();
                }
                if s.phase == Phase::Hiding { ctx.request_repaint_after(Duration::from_millis(100)); }
            }
            self.fluent_settings = session;
            return false;
        }
        if let Some(action) = session.as_mut().and_then(|s| s.pending_action.take()) {
            self.settings_action(action, ctx);
            if !self.original_dialogs.iter().any(|d| d.serial == serial) {
                drop(session);
                #[cfg(feature = "allocation-audit")]
                crate::allocation_audit::sample(self.options.profile.as_deref(), "after-close");
                return false;
            }
            if !self.original_dialogs.last().is_some_and(|d| d.serial == serial) || !self.msgboxes.is_empty() {
                self.fluent_settings = session;
                return false;
            }
        }
        let dialog = self.original_dialogs.last().expect("settings on top");
        let DialogKind::Settings(form) = &dialog.kind else { return false };
        if session.as_ref().is_none_or(|s| s.phase == Phase::Suspended) {
            let view = View::from_form(form, &dialog.title, self.dark, self.hwnd, ctx);
            let result = if let Some(s) = session.as_mut() { s.send(view) } else {
                Session::spawn(serial, view, ctx).map(|s| session = Some(s))
            };
            if let Err(error) = result {
                log::warn!("Fluent preferences unavailable: {error}");
                self.fluent_settings_failed = Some(serial);
                drop(session);
                return false;
            }
        }
        // Pipe readers already wake the owner for every Ready/Answer/Error.
        // Keep a watchdog only during transitions; an idle modal must not
        // force the disabled main window to repaint four times per second.
        if session.as_ref().is_some_and(|s| matches!(s.phase, Phase::Starting | Phase::Hiding)) {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        self.fluent_settings = session;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reusable_pipe_worker_runs_jobs_on_one_thread_and_releases_captures() {
        let worker = PipeWorkers::start("preferences-test-worker").unwrap();
        let (tx, rx) = mpsc::channel();
        let mut thread_id = None;
        for _ in 0..100 {
            let data = std::sync::Arc::new(vec![0u8; 4096]);
            let capture = data.clone();
            let tx = tx.clone();
            let done = PipeWorkers::submit(&worker, move || {
                assert_eq!(capture.len(), 4096);
                tx.send(thread::current().id()).unwrap();
            }).unwrap();
            done.recv_timeout(Duration::from_secs(2)).unwrap();
            let id = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(*thread_id.get_or_insert(id), id);
            assert_eq!(std::sync::Arc::strong_count(&data), 1);
        }
    }

    #[test]
    fn high_dpi_minimum_never_exceeds_available_physical_space() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            for available in [320, 480, 640, 800, 1080, 1920] {
                for preferred in [410.0, 580.0] {
                    let minimum = logical_dialog_minimum(preferred, available, scale);
                    assert!(minimum <= preferred);
                    assert!(f64::from(minimum) * scale <= f64::from(available));
                }
            }
        }
    }

    #[test]
    fn buffered_preferences_messages_preserve_unicode_and_frame_boundaries() {
        #[derive(Default)]
        struct Counter { writes: usize, bytes: Vec<u8> }
        impl Write for Counter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.writes += 1;
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let text = "\u{d55c}\u{ae00}\n\u{65e5}\u{672c}\u{8a9e}".repeat(200);
        let events = [Event::Ready, Event::Error(text.clone())];
        let mut writer = BufWriter::with_capacity(32 * 1024, Counter::default());
        for event in &events { write_message(&mut writer, event).unwrap(); }
        assert_eq!(writer.get_ref().writes, events.len());
        let mut lines = writer.get_ref().bytes.as_slice().lines();
        assert!(matches!(serde_json::from_str::<Event>(&lines.next().unwrap().unwrap()).unwrap(), Event::Ready));
        assert!(matches!(serde_json::from_str::<Event>(&lines.next().unwrap().unwrap()).unwrap(), Event::Error(s) if s == text));
        assert!(lines.next().is_none());
    }

    fn form(code: &str) -> SettingsForm {
        let resources = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Resources");
        let lang = compat::Language::load(&resources.join("Languages"), code);
        SettingsForm::new(&ndr::settings::Settings::default(), &lang, &resources)
    }
    fn locate(form: &SettingsForm, key: &str) -> (usize, usize) {
        form.tabs.iter().enumerate().find_map(|(p, rows)|
            rows.iter().position(|r| row_key(r) == Some(key)).map(|i| (p, i)))
            .expect("existing setting")
    }
    #[test]
    fn fluent_projection_covers_real_rows_and_roundtrips_all_languages() {
        let resources = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Resources");
        let ctx = egui::Context::default();
        let languages = available_languages(&resources);
        assert_eq!(languages.len(), 40, "all shipped language catalogs must be exercised");
        for (code, _) in languages {
            let form = form(&code);
            let view = View::from_form(&form, "Options", true, 0, &ctx);
            let encoded = serde_json::to_string(&view).unwrap();
            let decoded: View = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded.pages.len(), 9, "{code}");
            assert_eq!(decoded.titles.len(), 9, "{code}");
            assert_ne!(decoded.titles[8], "NDR", "{code}: missing laboratory translation");
            for (p, items) in decoded.pages.iter().enumerate() {
                for item in items {
                    let [x,y,w,h,label] = item.geometry;
                    assert!(item.geometry.iter().all(|v| v.is_finite()) && x >= 0.0 && y >= 0.0 && w > 0.0 && h > 0.0 && label >= 0.0 && label <= w && x+w <= 553.01, "{code}: invalid page {p} geometry for {}: {:?}", item.key, item.geometry);
                }
            }
            for (p, rows) in form.tabs.iter().enumerate() {
                for (i, row) in rows.iter().enumerate() {
                    if row_key(row).is_some_and(|key| key != "ExtensionColors") {
                        assert!(decoded.pages[p].iter().any(|item| item.target == Target::Row(i)), "{code}: page {p} row {i}");
                    }
                }
            }
            assert!(decoded.pages[2].iter().any(|item| item.action == Some(SettingsAction::ImportColors)));
            assert!(decoded.pages[6].iter().any(|item| item.action == Some(SettingsAction::EditFunctionKey)));
        }
    }
    #[test]
    fn fluent_edits_use_existing_commit_and_cancel_is_nonmutating() {
        let mut form = form("en");
        let baseline = form.commit().unwrap().values;
        let (p, i) = locate(&form, "ShowIcons");
        let old = match &form.tabs[p][i] { Row::Check { value, .. } => *value, _ => panic!() };
        let mut answer = Answer { page: p, edits: vec![Edit { page: p, target: Target::Row(i), value: EditValue::Check(!old) }], action: Some(SettingsAction::Cancel) };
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
        let answer = Answer { page: p, edits: vec![
            Edit { page: p, target: Target::Row(i), value: EditValue::Check(false) },
            Edit { page: p, target: Target::Row(i), value: EditValue::Text("bad".into()) },
        ], action: Some(SettingsAction::Apply) };
        assert!(apply_answer(&mut form, &answer).is_err());
        assert_eq!(form.commit().unwrap().values, baseline);
    }
    #[test]
    fn fluent_preserves_shortcut_and_color_action_routes() {
        let mut form = form("en");
        let selected = Answer { page: 6, edits: vec![
            Edit { page: 6, target: Target::FunctionSelection, value: EditValue::Choice(3) },
        ], action: Some(SettingsAction::EditFunctionKey) };
        apply_answer(&mut form, &selected).unwrap();
        assert_eq!(form.function_keys.selected(), Some(3));
        let invalid = Answer { page: 2, edits: vec![
            Edit { page: 2, target: Target::ColorSelection, value: EditValue::Choice(i32::MAX) },
        ], action: Some(SettingsAction::ChangeColor) };
        assert!(apply_answer(&mut form, &invalid).is_err());
    }

    #[test]
    fn preferences_centering_handles_negative_monitor_origins_and_small_work_areas() {
        assert_eq!(centered_axis(100, 1100, 600, 0, 1920), 300);
        assert_eq!(centered_axis(-1800, -800, 600, -1920, 0), -1600);
        assert_eq!(centered_axis(-2100, -1500, 860, -1920, 0), -1920);
        assert_eq!(centered_axis(1700, 2100, 860, 0, 1920), 1060);
        assert_eq!(centered_axis(0, 600, 860, 0, 640), 0);
        for scale in [1.0_f64, 1.25, 1.5, 1.75, 2.0] {
            let width = (860.0 * scale).round() as u32;
            let origin = centered_axis(-1800, -200, width, -1920, 0);
            assert!(origin >= -1920 && origin + width as i32 <= 0);
        }
    }

    #[test]
    fn repeated_preferences_draft_commits_and_cancels_are_isolated() {
        let mut form = form("ko");
        let baseline = form.commit().unwrap().values;
        let (p, i) = locate(&form, "ShowIcons");
        let original = matches!(&form.tabs[p][i], Row::Check { value: true, .. });
        for round in 0..100 {
            let cancelled = round % 2 == 0;
            let answer = Answer { page: p, edits: vec![Edit { page: p, target: Target::Row(i), value: EditValue::Check(!original) }], action: Some(if cancelled { SettingsAction::Cancel } else { SettingsAction::Apply }) };
            apply_answer(&mut form, &answer).unwrap();
            assert_eq!(form.commit().unwrap().flag("ShowIcons", original), if cancelled { original } else { !original });
            apply_answer(&mut form, &Answer { page: p, edits: vec![Edit { page: p, target: Target::Row(i), value: EditValue::Check(original) }], action: Some(SettingsAction::Apply) }).unwrap();
            assert_eq!(form.commit().unwrap().values, baseline);
        }
    }
}
