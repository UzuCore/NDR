//! In-process preferences projection. Preserve the accepted Fluent geometry.
//! SettingsForm is the only authoritative draft; no child process or IPC.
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
}

fn caption(s: &str) -> String { ndr::msgbox::display_caption(s).0 }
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

}
#[derive(Clone, Debug)]
enum EditValue { Text(String), Check(bool), Choice(i32), Amount(f32) }
#[derive(Clone, Debug)]
struct Edit { page: usize, target: Target, value: EditValue }
#[derive(Clone, Debug)]
struct Answer { page: usize, edits: Vec<Edit>, action: Option<SettingsAction> }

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



use super::super::original_dialogs::{put_left_centered, take_dialog_char};

fn label(ui: &mut egui::Ui, rect: egui::Rect, text: &str) -> egui::Response {
    put_left_centered(ui, rect, egui::Label::new(text).truncate()).on_hover_text(text)
}

fn button(ui: &mut egui::Ui, rect: egui::Rect, text: &str, primary: bool) -> egui::Response {
    let mut widget = egui::Button::new(text).min_size(rect.size()).corner_radius(4).truncate();
    if primary {
        widget = widget.fill(ui.visuals().selection.bg_fill).stroke(ui.visuals().selection.stroke);
    }
    ui.put(rect, widget).on_hover_text(text)
}

fn format_picker(ui: &mut egui::Ui, rect: egui::Rect, item: &mut Item) {
    let arrow = rect.height().min(rect.width() * 0.30);
    let field = egui::Rect::from_min_max(rect.min, egui::pos2(rect.right()-arrow,rect.bottom()));
    let trigger = egui::Rect::from_min_max(egui::pos2(field.right(),rect.top()),rect.max);
    let id = ui.make_persistent_id("format-value");
    let edit = super::settings_edit(ui, field, egui::TextEdit::singleline(&mut item.value).id(id));
    let response = ui.put(trigger, egui::Button::new("").min_size(trigger.size()).corner_radius(4));
    let c=response.rect.center();
    let stroke=egui::Stroke::new(1.4_f32,ui.style().interact(&response).fg_stroke.color);
    ui.painter().line_segment([c+egui::vec2(-4.0,-2.0),c+egui::vec2(0.0,2.0)],stroke);
    ui.painter().line_segment([c+egui::vec2(0.0,2.0),c+egui::vec2(4.0,-2.0)],stroke);
    response.widget_info(||egui::WidgetInfo::labeled(egui::WidgetType::Button,ui.is_enabled(), &item.label));
    let popup = egui::Popup::menu(&response);
    let open = edit.has_focus() && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) || i.consume_key(egui::Modifiers::NONE, egui::Key::F4));
    if open { egui::Popup::open_id(ui.ctx(), popup.get_id()); }
    let popup_id=popup.get_id();
    popup.show(|ui| {
        ui.set_min_width(rect.width().max(190.0));
        for choice in &item.choices {
            if ui.selectable_label(item.value == *choice, choice).clicked() {
                item.value = choice.clone();
                edit.request_focus();
                ui.close();
            }
        }
    });
    super::super::keep_opaque(ui.ctx(),popup_id);
}

fn list(ui: &mut egui::Ui, rect: egui::Rect, item: &mut Item, action: &mut Option<SettingsAction>) {
    let header = if item.presentation == 3 { 24.0 } else { 23.0 };
    if item.presentation == 3 {
        let mut x = rect.left();
        for (i, title) in item.headers.iter().enumerate().take(3) {
            let w = rect.width() * [0.16,0.28,0.56][i];
            let r = egui::Rect::from_min_size(egui::pos2(x, rect.top()),egui::vec2(w,header));
            ui.painter().rect(r, 0, ui.visuals().widgets.inactive.bg_fill, ui.visuals().widgets.noninteractive.bg_stroke, egui::StrokeKind::Inside);
            label(ui, r.shrink2(egui::vec2(5.0,0.0)), title);
            x += w;
        }
    } else {
        label(ui, egui::Rect::from_min_size(rect.min,egui::vec2(rect.width(),header)), &item.label);
    }
    let body = egui::Rect::from_min_max(rect.min+egui::vec2(0.0,header),rect.max);
    ui.painter().rect(body, 3, ui.visuals().extreme_bg_color,ui.visuals().widgets.noninteractive.bg_stroke,egui::StrokeKind::Inside);
    let inner = body.shrink(2.0);
    let mut activate = None;
    ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
        ui.set_clip_rect(ui.clip_rect().intersect(inner));
        egui::ScrollArea::vertical().id_salt("rows").max_height(inner.height()).max_width(inner.width()).auto_shrink([false,false]).show(ui,|ui|{
            ui.spacing_mut().item_spacing.y=0.0;
            for (i, name) in item.choices.iter().enumerate() {
                let selected = item.selected == i as i32 && item.kind != 8;
                let (r, _) = ui.allocate_exact_size(egui::vec2((inner.width()-12.0).max(12.0),23.0),egui::Sense::hover());
                let id = ui.make_persistent_id(("row",i));
                let resp = ui.interact(r,id,egui::Sense::click());
                resp.widget_info(||egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, ui.is_enabled(), selected, name));
                if selected || resp.hovered() || resp.has_focus() {
                    let fill = if selected { ui.visuals().selection.bg_fill } else { ui.visuals().widgets.hovered.bg_fill };
                    ui.painter().rect_filled(r,3,fill);
                }
                let mut left = r.left()+4.0;
                if let Some(color) = item.swatches.get(i).and_then(|c| ndr::styles::parse_color(c)) {
                    let [red,green,blue,_] = color;
                    let swatch = egui::Rect::from_center_size(egui::pos2(left+7.0,r.center().y),egui::vec2(13.0,13.0));
                    ui.painter().rect(swatch,1,egui::Color32::from_rgb(red,green,blue),ui.visuals().widgets.noninteractive.bg_stroke,egui::StrokeKind::Inside);
                    left += 18.0;
                }
                if item.presentation == 3 {
                    let columns = [name.as_str(),item.secondary.get(i).map_or("",String::as_str),item.tertiary.get(i).map_or("",String::as_str)];
                    let mut x = r.left();
                    for (j, text) in columns.into_iter().enumerate() {
                        let w = r.width()*[0.16,0.28,0.56][j];
                        label(ui,egui::Rect::from_min_size(egui::pos2(x+4.0,r.top()),egui::vec2((w-8.0).max(1.0),r.height())),text);
                        x += w;
                    }
                } else {
                    label(ui,egui::Rect::from_min_max(egui::pos2(left,r.top()),r.max),name);
                }
                if resp.clicked() {
                    resp.request_focus();
                    if item.kind != 8 { item.selected = i as i32; }
                }
                if resp.double_clicked() || (resp.has_focus() && ui.input_mut(|input|input.consume_key(egui::Modifiers::NONE,egui::Key::Enter))) {
                    activate=Some(i);
                }
                if resp.has_focus() && item.kind != 8 {
                    let delta=ui.input_mut(|input| if input.consume_key(egui::Modifiers::NONE,egui::Key::ArrowUp){-1}else if input.consume_key(egui::Modifiers::NONE,egui::Key::ArrowDown){1}else{0});
                    if delta!=0 {
                        let next=(i as i32+delta).clamp(0,item.choices.len() as i32-1) as usize;
                        item.selected=next as i32;
                        ui.memory_mut(|m|m.request_focus(ui.make_persistent_id(("row",next))));
                    }
                }
            }
        });
    });
    if let Some(i) = activate {
        if item.kind==8 {
            *action=basic_color_index(i).map(SettingsAction::ChangeBasicColor);
        } else {
            item.selected=i as i32;
            *action=match item.target {
                Target::ColorSelection=>Some(SettingsAction::ChangeColor),
                Target::FunctionSelection=>Some(SettingsAction::EditFunctionKey),
                _=>None,
            };
        }
    }
}

fn draw_item(ui: &mut egui::Ui, rect: egui::Rect, xs: f32, item: &mut Item, action: &mut Option<SettingsAction>) {
    let title = super::numeric_caption(&item.key, &item.label);
    let [_,_,_,_,label_units] = item.geometry;
    let split = label_units*xs;
    let mut control=rect;
    let mut label_id=None;
    if (3..=5).contains(&item.kind) && item.presentation == 0 {
        if split > 0.0 {
            label_id=Some(label(ui,egui::Rect::from_min_max(rect.min,egui::pos2(rect.left()+split-4.0,rect.bottom())),&title).id);
            control.min.x += split;
        } else {
            label_id=Some(label(ui,egui::Rect::from_min_size(rect.min,egui::vec2(rect.width(),18.0)),&title).id);
            control.min.y += 18.0;
        }
    }
    let mnemonic = ui.is_enabled() && item.enabled && take_dialog_char(ui.ctx(),item.mnemonic);
    match item.kind {
        0 | 1 | 10 => {
            let text = if item.kind == 1 { egui::RichText::new(&title) } else { egui::RichText::new(&title).strong() };
            put_left_centered(ui,rect,egui::Label::new(text).wrap());
        }
        2 => {
            if mnemonic { item.checked = !item.checked; }
            super::super::original_dialogs::access_checkbox_centered(ui,rect,&mut item.checked,&title);
        }
        3 if item.presentation==4 => {
            let unit=super::numeric_unit(&item.key);
            let text=if unit.is_empty(){format!("{} {}",item.value,title)}else{format!("{} {} - {}",item.value,unit,title)};
            label(ui,rect,&text);
        }
        3 => {
            if item.presentation==5 {control=rect;}
            let mut field=control;
            if !item.auxiliary.is_empty() {
                let text_width=ui.fonts_mut(|f|f.layout_no_wrap(item.auxiliary.clone(),egui::FontId::proportional(12.0),egui::Color32::WHITE).size().x);
                let w=(text_width+26.0).max(86.0).min(field.width()*0.38);
                let browse=egui::Rect::from_min_max(egui::pos2(field.right()-w,field.top()),field.max);
                field.max.x-=w+5.0;
                if button(ui,browse,&item.auxiliary,false).clicked(){*action=item.action;}
            }
            if item.step_max>item.step_min {
                let h=field.height().min(30.0);
                let field=egui::Rect::from_center_size(field.center(),egui::vec2(field.width(),h));
                super::put_numeric_capsule(ui,&item.key,&mut item.value,field,item.step_min as i64,item.step_max as i64);
            } else if !item.choices.is_empty() {
                format_picker(ui,field,item);
            } else {
                let response=super::settings_edit(ui,field,egui::TextEdit::singleline(&mut item.value).interactive(!item.read_only).char_limit(item.max).id_salt("value"));
                if let Some(id)=label_id{response.clone().labelled_by(id);}
                if mnemonic {response.request_focus();}
            }
        }
        4 if item.presentation==0 => {
            let shown=usize::try_from(item.selected).ok().and_then(|i|item.choices.get(i)).map_or("",String::as_str);
            ui.scope_builder(egui::UiBuilder::new().max_rect(control).layout(egui::Layout::top_down(egui::Align::Min)),|ui|{
                ui.spacing_mut().interact_size.y=control.height().max(18.0);
                let response=egui::ComboBox::from_id_salt("choice").width((control.width()-12.0).max(1.0)).selected_text(shown).show_opaque(ui,|ui|{
                    for (i,choice) in item.choices.iter().enumerate(){
                        ui.selectable_value(&mut item.selected,i as i32,choice);
                    }
                }).response;
                if let Some(id)=label_id{response.clone().labelled_by(id);}
                if mnemonic{response.request_focus();}
            });
        }
        4 if item.presentation==1 => {
            let h=rect.height()/item.choices.len().max(1) as f32;
            for (i,choice) in item.choices.iter().enumerate(){
                let r=egui::Rect::from_min_size(rect.min+egui::vec2(0.0,h*i as f32),egui::vec2(rect.width(),h));
                if super::super::original_dialogs::access_radio(ui,r,item.selected==i as i32,choice){item.selected=i as i32;}
            }
        }
        5 => {
            let minimum=if item.key=="WindowAlpha"{20.0}else{0.0};
            ui.spacing_mut().slider_width=control.width();
            let r=ui.put(control,egui::Slider::new(&mut item.amount,minimum..=255.0).integer().show_value(false));
            if let Some(id)=label_id{r.labelled_by(id);}
        }
        6 => { if button(ui,rect,&title,false).clicked() || mnemonic {*action=item.action;} }
        7 => {
            let outline=egui::Rect::from_min_max(rect.min+egui::vec2(0.0,7.0),rect.max);
            ui.painter().rect_stroke(outline,3,ui.visuals().widgets.noninteractive.bg_stroke,egui::StrokeKind::Inside);
            let galley=ui.painter().layout_no_wrap(title.clone(),egui::TextStyle::Body.resolve(ui.style()),ui.visuals().text_color());
            let cap=egui::Rect::from_min_size(rect.min+egui::vec2(9.0,0.0),egui::vec2((galley.size().x+10.0).min(rect.width()-18.0).max(1.0),16.0));
            ui.painter().rect_filled(cap,0,ui.visuals().window_fill());
            label(ui,cap.shrink2(egui::vec2(5.0,0.0)),&title);
        }
        8 | 4 => list(ui,rect,item,action),
        9 => {ui.painter().rect_filled(rect,0,ui.visuals().widgets.noninteractive.bg_stroke.color);}
        _ => {}
    }
}

pub(super) fn render(ui: &mut egui::Ui, form: &mut SettingsForm, enter: bool, delete: bool) -> Option<SettingsAction> {
    let mut action=None;
    let count=form.tab_titles.len().min(form.tabs.len());
    if count==0{return None;}
    form.tab=form.tab.min(count-1);
    let (previous,next)=ui.input_mut(|i|(i.consume_key(egui::Modifiers::CTRL|egui::Modifiers::SHIFT,egui::Key::Tab),i.consume_key(egui::Modifiers::CTRL,egui::Key::Tab)));
    if previous {form.tab=(form.tab+count-1)%count;}
    else if next {form.tab=(form.tab+1)%count;}
    let screen=ui.ctx().content_rect();
    let width=(screen.width()-36.0).clamp(120.0,840.0);
    let height=(screen.height()-145.0).clamp(64.0,568.0);
    let style=ui.style_mut();
    for font in style.text_styles.values_mut(){font.size=12.0;}
    style.spacing.interact_size.y=25.0;
    style.spacing.button_padding=egui::vec2(8.0,3.0);
    style.spacing.icon_width=16.0;
    style.spacing.icon_width_inner=10.0;
    style.spacing.icon_spacing=7.0;
    style.spacing.slider_rail_height=4.0;
    style.spacing.item_spacing=egui::vec2(5.0,5.0);
    for w in [&mut style.visuals.widgets.inactive,&mut style.visuals.widgets.hovered,&mut style.visuals.widgets.active] {
        w.corner_radius=egui::CornerRadius::same(4);
        w.expansion=0.0;
        w.bg_stroke.width=1.0;
    }
    ui.set_width(width);
    ui.set_max_width(width);
    let [ok,cancel,apply]=form.button_captions.clone();
    for (text,act) in [(&ok,SettingsAction::Ok),(&cancel,SettingsAction::Cancel),(&apply,SettingsAction::Apply)] {
        if take_dialog_char(ui.ctx(),Item::label(6,text).mnemonic){action=Some(act);}
    }
    for (i,title) in form.tab_titles.iter().enumerate(){
        if take_dialog_char(ui.ctx(),Item::label(6,title).mnemonic){form.tab=i;}
    }
    let reveal_id=ui.id().with("settings-selected-tab");
    let selected=form.tab;
    let reveal=ui.ctx().data_mut(|d|{
        let old=d.get_temp::<usize>(reveal_id);
        d.insert_temp(reveal_id,selected);
        old!=Some(selected)
    });
    egui::ScrollArea::horizontal().id_salt("fluent-tabs").max_width(width).max_height(34.0).auto_shrink([false,true]).animated(false).show(ui,|ui|{
        ui.horizontal(|ui|{
            ui.spacing_mut().item_spacing.x=2.0;
            for (i,title) in form.tab_titles.iter().enumerate(){
                let b=egui::Button::new(caption(title)).min_size(egui::vec2(0.0,30.0)).corner_radius(4).selected(i==form.tab);
                let r=ui.add(b);
                if reveal&&i==selected{r.scroll_to_me(Some(egui::Align::Center));}
                if r.clicked(){form.tab=i;}
            }
        });
    });
    let page=form.tab;
    let mut items=project_page(form,page,&form.tabs[page]);
    let before=items.iter().map(|item|(item.value.clone(),item.checked,item.selected,item.amount)).collect::<Vec<_>>();
    let xs=1.50_f32.max((width-8.0)/553.0);
    let content_height=items.iter().map(|i|i.geometry[1]+i.geometry[3]+4.0).fold(437.0,f32::max)*1.30;
    let frame=egui::Frame::new().fill(ui.visuals().window_fill()).stroke(ui.visuals().widgets.noninteractive.bg_stroke).corner_radius(3).inner_margin(2);
    frame.show(ui,|ui|{
        egui::ScrollArea::both().id_salt(("fluent-page",page)).max_width((width-6.0).max(1.0)).max_height(height).auto_shrink([false,false]).show(ui,|ui|{
            let (area,_)=ui.allocate_exact_size(egui::vec2(553.0*xs,content_height),egui::Sense::hover());
            for (i,item) in items.iter_mut().enumerate(){
                let [x,y,w,h,_]=item.geometry;
                let r=egui::Rect::from_min_size(area.min+egui::vec2(x*xs,y*1.30),egui::vec2(w*xs,h*1.30));
                let mut child=ui.new_child(egui::UiBuilder::new().id_salt(("setting",page,i)).max_rect(r).layout(egui::Layout::top_down(egui::Align::Min)));
                child.set_clip_rect(ui.clip_rect().intersect(r));
                if !item.enabled{child.disable();}
                draw_item(&mut child,r,xs,item,&mut action);
            }
        });
    });
    let mut edits=Vec::new();
    for (item,(value,checked,selected,amount)) in items.iter().zip(before){
        if item.target==Target::None || !item.enabled || item.read_only {continue;}
        let change=match item.kind {
            2 if item.checked!=checked=>Some(EditValue::Check(item.checked)),
            3 if item.value!=value=>Some(EditValue::Text(if item.upper{item.value.to_uppercase()}else{item.value.clone()}.chars().take(item.max).collect())),
            4 if item.selected!=selected=>Some(EditValue::Choice(item.selected)),
            5 if item.amount!=amount=>Some(EditValue::Amount(item.amount.round().clamp(if item.key=="WindowAlpha"{20.0}else{0.0},255.0))),
            _=>None,
        };
        if let Some(value)=change{edits.push(Edit{page,target:item.target,value});}
    }
    if !edits.is_empty() {
        let answer=Answer{page,edits,action};
        if let Err(e)=apply_answer(form,&answer){log::error!("Invalid preferences edit: {e}");}
    }
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui|{
        ui.spacing_mut().item_spacing.x=6.0;
        for (text,act,primary) in [(cancel,SettingsAction::Cancel,false),(ok,SettingsAction::Ok,true),(apply,SettingsAction::Apply,false)]{
            let w=96.0_f32.min((width-16.0)/3.0).max(24.0);
            let (r,_)=ui.allocate_exact_size(egui::vec2(w,33.0),egui::Sense::hover());
            if button(ui,r,&caption(&text),primary).clicked(){action=Some(act);}
        }
    });
    if action.is_none() && !egui::Popup::is_any_open(ui.ctx()){
        if delete&&page==6&&!ui.ctx().wants_keyboard_input(){action=Some(SettingsAction::ResetFunctionKey);}
        else if enter&&!ui.ctx().wants_keyboard_input(){action=Some(if page==6{SettingsAction::EditFunctionKey}else{SettingsAction::Ok});}
    }
    action
}

#[cfg(test)]
mod tests { use super::*;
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
    fn fluent_projection_covers_real_rows_all_languages() {
        let resources = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Resources");

        let languages = available_languages(&resources);
        assert_eq!(languages.len(), 40, "all shipped language catalogs must be exercised");
        for (code, _) in languages {
            let form = form(&code);
            let pages: Vec<_> = form.tabs.iter().enumerate().map(|(p, rows)| project_page(&form,p,rows)).collect();
            assert_eq!(pages.len(), 9, "{code}");
            assert_eq!(form.tab_titles.len(), 9, "{code}");
            assert_ne!(form.tab_titles[8], "NDR", "{code}: missing laboratory translation");
            for (p, items) in pages.iter().enumerate() {
                for item in items {
                    let [x,y,w,h,label] = item.geometry;
                    assert!(item.geometry.iter().all(|v| v.is_finite()) && x >= 0.0 && y >= 0.0 && w > 0.0 && h > 0.0 && label >= 0.0 && label <= w && x+w <= 553.01, "{code}: invalid page {p} geometry for {}: {:?}", item.key, item.geometry);
                }
            }
            for (p, rows) in form.tabs.iter().enumerate() {
                for (i, row) in rows.iter().enumerate() {
                    if row_key(row).is_some_and(|key| key != "ExtensionColors") {
                        assert!(pages[p].iter().any(|item| item.target == Target::Row(i)), "{code}: page {p} row {i}");
                    }
                }
            }
            assert!(pages[2].iter().any(|item| item.action == Some(SettingsAction::ImportColors)));
            assert!(pages[6].iter().any(|item| item.action == Some(SettingsAction::EditFunctionKey)));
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
