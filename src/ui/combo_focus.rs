//! Keyboard ownership of an open form combo box. Native egui paints the
//! controls and handles pointer clicks. Keep the pending keyboard selection
//! separate from the actual value until Enter/Space activates that row.
use eframe::egui;

#[derive(Clone, Copy)]
struct Row {
    id: egui::Id,
    rect: egui::Rect,
    selected: bool,
    visible: bool,
}
#[derive(Clone)]
struct List {
    layer: egui::LayerId,
    pass: u64,
    rows: Vec<Row>,
    focus: Option<egui::Id>,
    reveal: Option<(egui::Id, u8)>,
    activated: bool,
}
fn state_id() -> egui::Id {
    egui::Id::new("ndr-combo-keyboard")
}
fn take(ctx: &egui::Context) -> Option<List> {
    ctx.data_mut(|d| d.remove_temp::<Option<List>>(state_id()).flatten())
}
fn put(ctx: &egui::Context, list: List) {
    ctx.data_mut(|d| d.insert_temp(state_id(), Some(list)));
}
fn navigation(key: egui::Key) -> bool {
    matches!(
        key,
        egui::Key::ArrowUp
            | egui::Key::ArrowDown
            | egui::Key::ArrowLeft
            | egui::Key::ArrowRight
            | egui::Key::Home
            | egui::Key::End
            | egui::Key::PageUp
            | egui::Key::PageDown
            | egui::Key::Tab
    )
}

/// Run inside the actual popup ScrollArea, before drawing its rows.
/// Only one combo popup can be open; the previous row IDs are discarded
/// when the layer changes or a pass was skipped.
pub(super) fn show<R>(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let ctx = ui.ctx().clone();
    let layer = ui.layer_id();
    let pass = ctx.cumulative_pass_nr();
    let previous =
        take(&ctx).filter(|s| s.layer == layer && s.pass.saturating_add(1) >= pass && !s.activated);
    let escape = ctx.input(|i| i.key_pressed(egui::Key::Escape));
    let mut focus = None;
    let mut reveal = None;
    if !escape {
        if let Some(previous) = previous.as_ref().filter(|s| !s.rows.is_empty()) {
            let current = ctx.memory(|m| m.focused()).or(previous.focus);
            let mut index = current
                .and_then(|id| previous.rows.iter().position(|r| r.id == id))
                .or_else(|| previous.rows.iter().position(|r| r.selected))
                .unwrap_or(0);
            let before = index;
            let last = previous.rows.len() - 1;
            let page = previous
                .rows
                .first()
                .map(|r| {
                    (ui.clip_rect().height() / r.rect.height().max(1.0))
                        .floor()
                        .max(1.0) as usize
                })
                .unwrap_or(1);
            let mut handled = false;
            ctx.input(|i| {
                for event in &i.events {
                    let egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } = event
                    else {
                        continue;
                    };
                    if matches!(key, egui::Key::Enter | egui::Key::Space) {
                        break;
                    }
                    if modifiers.alt
                        || modifiers.ctrl
                        || modifiers.command
                        || modifiers.shift && *key != egui::Key::Tab
                    {
                        continue;
                    }
                    index = match key {
                        egui::Key::ArrowUp | egui::Key::ArrowLeft => index.saturating_sub(1),
                        egui::Key::ArrowDown | egui::Key::ArrowRight => (index + 1).min(last),
                        egui::Key::Home => 0,
                        egui::Key::End => last,
                        egui::Key::PageUp => index.saturating_sub(page),
                        egui::Key::PageDown => index.saturating_add(page).min(last),
                        egui::Key::Tab if modifiers.shift => {
                            if index == 0 {
                                last
                            } else {
                                index - 1
                            }
                        }
                        egui::Key::Tab => {
                            if index == last {
                                0
                            } else {
                                index + 1
                            }
                        }
                        _ => continue,
                    };
                    handled = true;
                }
            });
            // Prevent the native spatial search from leaving the popup or
            // applying arrows after a same-frame Enter to a different row.
            let navigation_pressed=ctx.input(|i|i.events.iter().any(|e|matches!(e,egui::Event::Key{key,pressed:true,modifiers,..} if navigation(*key)&&!modifiers.ctrl&&!modifiers.alt&&!modifiers.command&&(!modifiers.shift||*key==egui::Key::Tab))));
            let id = previous.rows[index].id;
            if navigation_pressed {
                ctx.input_mut(|i|i.events.retain(|e|!matches!(e,egui::Event::Key{key,pressed:true,modifiers,..} if navigation(*key)&&!modifiers.ctrl&&!modifiers.alt&&!modifiers.command&&(!modifiers.shift||*key==egui::Key::Tab))));
                ctx.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
            }
            if handled || current != Some(id) {
                ctx.memory_mut(|m| m.request_focus(id));
            }
            focus = Some(id);
            reveal = if before != index || current != Some(id) {
                Some((id, 4))
            } else {
                previous.reveal.filter(|(target, _)| *target == id)
            };
        }
    }
    put(
        &ctx,
        List {
            layer,
            pass,
            rows: Vec::new(),
            focus,
            reveal,
            activated: false,
        },
    );
    let result = contents(ui);
    if let Some(mut list) = take(&ctx) {
        if !escape && !list.activated {
            let focused = ctx.memory(|m| m.focused());
            // Keep native pointer focus if it belongs to a current row.
            if let Some(row) = list
                .rows
                .iter()
                .find(|r| Some(r.id) == focused)
                .or_else(|| list.rows.iter().find(|r| r.selected))
                .or_else(|| list.rows.first())
            {
                if focused != Some(row.id) {
                    ctx.memory_mut(|m| {
                        m.move_focus(egui::FocusDirection::None);
                        m.request_focus(row.id);
                    });
                    list.reveal = Some((row.id, 4));
                    ctx.request_repaint();
                }
                list.focus = Some(row.id);
                // Opening can have an invisible sizing pass. Retry the
                // reveal against the actual scroll viewport, not only the
                // pre-layout rectangle. Do not fight later mouse scrolling.
                if let Some((id, attempts)) = list.reveal.take()
                    && id == row.id
                    && !row.visible
                    && attempts > 0
                {
                    ui.scroll_to_rect_animation(
                        row.rect,
                        None,
                        egui::style::ScrollAnimation::none(),
                    );
                    list.reveal = Some((id, attempts - 1));
                    ctx.request_repaint();
                }
            }
        }
        put(&ctx, list);
    }
    result
}

/// Called after ComboBox::show_ui. Restore its opener after choosing a
/// row or escaping; an outside pointer click must retain its own focus.
pub(super) fn after(owner: &egui::Response) {
    let ctx = &owner.ctx;
    let popup = owner.id.with("popup");
    if egui::Popup::is_id_open(ctx, popup) {
        return;
    }
    let list = ctx.data_mut(|d| {
        let state = d.get_temp_mut_or_default::<Option<List>>(state_id());
        if state.as_ref().is_some_and(|s| s.layer.id == popup) {
            state.take()
        } else {
            None
        }
    });
    if let Some(list) = list {
        if list.activated || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            if owner.enabled() {
                ctx.memory_mut(|m| {
                    m.move_focus(egui::FocusDirection::None);
                    m.request_focus(owner.id);
                });
                ctx.request_repaint();
            }
        }
    }
}

pub(super) trait ComboRowUi {
    fn combo_label<'a>(&mut self, selected: bool, text: impl egui::IntoAtoms<'a>)
    -> egui::Response;
    fn combo_value<'a, T: PartialEq>(
        &mut self,
        value: &mut T,
        choice: T,
        text: impl egui::IntoAtoms<'a>,
    ) -> egui::Response;
}
impl ComboRowUi for egui::Ui {
    fn combo_label<'a>(
        &mut self,
        selected: bool,
        text: impl egui::IntoAtoms<'a>,
    ) -> egui::Response {
        let response = self.selectable_label(selected, text);
        let clicked = response.clicked();
        let pass = response.ctx.cumulative_pass_nr();
        let active = if response.enabled() {
            response.ctx.data_mut(|d| {
                let Some(list) = d
                    .get_temp_mut_or_default::<Option<List>>(state_id())
                    .as_mut()
                else {
                    return false;
                };
                if list.layer != response.layer_id || list.pass != pass {
                    return false;
                };
                list.rows.push(Row {
                    id: response.id,
                    rect: response.rect,
                    selected,
                    visible: response.interact_rect.is_positive(),
                });
                list.activated |= clicked;
                true
            })
        } else {
            false
        };
        if active {
            if clicked {
                self.close();
            }
            if response.has_focus() && self.is_rect_visible(response.rect) {
                self.painter().rect_stroke(
                    response.rect.shrink(1.0),
                    3.0,
                    egui::Stroke::new(1.3_f32, self.visuals().selection.stroke.color),
                    egui::StrokeKind::Inside,
                );
            }
        }
        response
    }
    fn combo_value<'a, T: PartialEq>(
        &mut self,
        value: &mut T,
        choice: T,
        text: impl egui::IntoAtoms<'a>,
    ) -> egui::Response {
        let mut response = self.combo_label(*value == choice, text);
        if response.clicked() && *value != choice {
            *value = choice;
            response.mark_changed();
        }
        response
    }
}

#[cfg(test)]
pub(super) fn drawn_rows(ctx: &egui::Context) -> Vec<egui::Id> {
    ctx.data(|d| {
        d.get_temp::<Option<List>>(state_id())
            .flatten()
            .map_or_else(Vec::new, |s| s.rows.into_iter().map(|r| r.id).collect())
    })
}

#[cfg(test)]
pub(super) fn row_visible(ctx: &egui::Context, id: egui::Id) -> bool {
    // Read the response recorded during the actual drawing pass; egui's
    // read_response can still expose the pre-scroll registered widget rect.
    ctx.data(|d| {
        d.get_temp::<Option<List>>(state_id())
            .flatten()
            .is_some_and(|s| s.rows.iter().any(|r| r.id == id && r.visible))
    })
}
