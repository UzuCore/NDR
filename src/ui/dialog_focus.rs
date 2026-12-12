//! Keyboard navigation for NDR's modal forms. Only enabled, registered
//! controls in the active dialog participate. Text editors, list/tree
//! navigation and open combo/menu popups retain their own keyboard input.
use eframe::egui;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Button,
    Option,
    Auxiliary,
    Text,
    Radio(egui::Id),
    Native,
}
#[derive(Clone, Copy)]
struct Target {
    id: egui::Id,
    rect: egui::Rect,
    role: Role,
    preferred: bool,
}
#[derive(Clone)]
struct History {
    id: egui::Id,
    targets: Vec<Target>,
    focus: Option<egui::Id>,
}
#[derive(Clone)]
struct Active {
    id: egui::Id,
    layer: egui::LayerId,
    targets: Vec<Target>,
    default_focus: bool,
    initial: bool,
    moved_to: Option<egui::Id>,
    owns_enter: bool,
}
const LIMIT: usize = 8;
fn active_id() -> egui::Id {
    egui::Id::new("ndr-active-dialog-focus")
}
pub(super) fn active_layer(ui: &egui::Ui) -> bool {
    let layer = ui.layer_id();
    ui.ctx().data_mut(|d| {
        d.get_temp_mut_or_default::<Option<Active>>(active_id())
            .as_ref()
            .is_some_and(|a| a.layer == layer)
    })
}
fn history_id() -> egui::Id {
    egui::Id::new("ndr-dialog-focus-history")
}

fn direction(key: egui::Key) -> Option<egui::Vec2> {
    Some(match key {
        egui::Key::ArrowLeft => egui::Vec2::LEFT,
        egui::Key::ArrowRight => egui::Vec2::RIGHT,
        egui::Key::ArrowUp => egui::Vec2::UP,
        egui::Key::ArrowDown => egui::Vec2::DOWN,
        _ => return None,
    })
}
fn next_target(targets: &[Target], current: egui::Id, dir: egui::Vec2) -> Option<egui::Id> {
    let source = *targets.iter().find(|t| t.id == current)?;
    if matches!(source.role, Role::Native | Role::Text) {
        return None;
    }
    let compatible = |t: &&Target| match source.role {
        Role::Radio(group) => t.role == Role::Radio(group),
        Role::Button | Role::Option | Role::Auxiliary => {
            matches!(t.role, Role::Button | Role::Option | Role::Auxiliary)
        }
        Role::Native | Role::Text => false,
    };
    let mut group: Vec<_> = targets.iter().filter(compatible).collect();
    // Spatial navigation first; allow a generous perpendicular offset so
    // buttons in wide columns, wrapped rows and RTL forms remain reachable.
    let mut best: Option<(f32, egui::Id)> = None;
    for t in group.iter().copied().filter(|t| t.id != current) {
        let delta = t.rect.center() - source.rect.center();
        let forward = delta.dot(dir);
        let cross = delta.dot(egui::vec2(dir.y, -dir.x)).abs();
        if forward > 1.0 && cross <= forward * 2.0 {
            let score = forward + cross * 2.0;
            if best.is_none_or(|(s, _)| score < s) {
                best = Some((score, t.id));
            }
        }
    }
    if let Some((_, id)) = best {
        return Some(id);
    }
    // A horizontal key should also work on a one-column decision list
    // (and vertical keys on a single row). At an edge keep the focus.
    group.sort_by(|a, b| {
        a.rect
            .center()
            .y
            .total_cmp(&b.rect.center().y)
            .then_with(|| a.rect.center().x.total_cmp(&b.rect.center().x))
    });
    let at = group.iter().position(|t| t.id == current)?;
    let forward = dir.x > 0.0 || dir.y > 0.0;
    let next = if forward {
        (at + 1).min(group.len() - 1)
    } else {
        at.saturating_sub(1)
    };
    Some(group[next].id)
}
fn focus_in_layer(ctx: &egui::Context, layer: egui::LayerId) -> Option<egui::Id> {
    let id = ctx.memory(|m| m.focused())?;
    ctx.read_response(id)
        .filter(|r| r.layer_id == layer && r.enabled())
        .map(|_| id)
}

/// Called before drawing any controls, so an Enter immediately following
/// an arrow operates on the newly focused action, not the old one.
/// Returns whether the focused control (rather than a default handler)
/// owns Enter this frame.
pub(super) fn begin(
    ui: &egui::Ui,
    id: egui::Id,
    enabled: bool,
    first: bool,
    default_focus: bool,
) -> bool {
    let ctx = ui.ctx();
    ctx.data_mut(|d| d.remove::<Option<Active>>(active_id()));
    if !enabled {
        return false;
    }
    let layer = ui.layer_id();
    // egui keeps the former top modal until end_pass. On the first
    // frame after its dismissal the revealed parent may still be
    // non-interactive. Preserve its previous real focus until it can
    // register widgets again; don't replace it with an empty history.
    if !first && !ctx.memory(|m| m.allows_interaction(layer)) {
        ctx.request_repaint();
        return true;
    }
    let previous = ctx
        .data_mut(|d| {
            let history = d.get_temp_mut_or_default::<Vec<History>>(history_id());
            history
                .iter()
                .position(|h| h.id == id)
                .map(|i| history.remove(i))
        })
        .filter(|_| !first);
    let initial = previous.is_none();
    let nested = egui::Popup::is_any_open(ctx);
    let mut moved_to = None;
    let mut owns_enter = nested;
    if !nested {
        // Restore the actual previous focus after a covering message box;
        // never resurrect a previous instance when a singleton is reopened.
        if !initial && focus_in_layer(ctx, layer).is_none() {
            if let Some(focus) = previous.as_ref().and_then(|h| h.focus) {
                ctx.memory_mut(|m| m.request_focus(focus));
            }
        }
        // A mnemonic or restored focus can set the text field before
        // its native EventFilter has been installed in this pass. Keep
        // the arrow event for the editor, but cancel spatial focus moves.
        if let Some(id)=focus_in_layer(ctx,layer) && egui::TextEdit::load_state(ctx,id).is_some() && ctx.input(|i| !i.key_pressed(egui::Key::Tab) && i.events.iter().any(|e| matches!(e,egui::Event::Key{key,pressed:true,..} if direction(*key).is_some()))) {
            ctx.memory_mut(|m|m.move_focus(egui::FocusDirection::None));
        }
        if let Some(previous) = previous.as_ref() {
            let focused = ctx.memory(|m| m.focused());
            if let Some(mut current) =
                focused.filter(|id| previous.targets.iter().any(|t| t.id == *id))
            {
                let arrows = ctx.input(|i| {
                    if i.key_pressed(egui::Key::Tab) || i.key_pressed(egui::Key::Escape) {
                        return Vec::new();
                    }
                    i.events
                        .iter()
                        .take_while(|e| {
                            !matches!(
                                e,
                                egui::Event::Key {
                                    key: egui::Key::Enter | egui::Key::Space,
                                    pressed: true,
                                    ..
                                }
                            )
                        })
                        .filter_map(|e| match e {
                            egui::Event::Key {
                                key,
                                pressed: true,
                                modifiers,
                                ..
                            } if *modifiers == egui::Modifiers::NONE => {
                                direction(*key).map(|dir| (*key, dir))
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                });
                // A later arrow must not move an earlier activation to
                // a different (possibly destructive) button.
                let mut handled = previous.targets.iter().find(|t|t.id==current).is_some_and(|t|!matches!(t.role,Role::Native|Role::Text)) && ctx.input(|i| !i.key_pressed(egui::Key::Tab) && !i.key_pressed(egui::Key::Escape) && i.events.iter().any(|e|matches!(e,egui::Event::Key{key,pressed:true,modifiers,..} if *modifiers==egui::Modifiers::NONE && direction(*key).is_some())));
                for (_, dir) in &arrows {
                    if let Some(next) = next_target(&previous.targets, current, *dir) {
                        handled = true;
                        if next != current {
                            moved_to = Some(next);
                            current = next;
                        }
                    }
                }
                if handled {
                    ctx.input_mut(|i|i.events.retain(|e|!matches!(e,egui::Event::Key{key,pressed:true,modifiers,..} if *modifiers==egui::Modifiers::NONE && direction(*key).is_some())));
                    ctx.memory_mut(|m| {
                        m.move_focus(egui::FocusDirection::None);
                        m.request_focus(current);
                    });
                    ctx.request_repaint();
                }
                owns_enter = previous
                    .targets
                    .iter()
                    .find(|t| t.id == current)
                    .is_some_and(|t| !matches!(t.role, Role::Option | Role::Text));
            }
        }
    }
    ctx.data_mut(|d| {
        d.insert_temp(
            active_id(),
            Some(Active {
                id,
                layer,
                targets: Vec::new(),
                default_focus,
                initial,
                moved_to,
                owns_enter,
            }),
        )
    });
    owns_enter
}

fn register(response: &egui::Response, role: Role, preferred: bool) -> bool {
    if !response.enabled()
        || !response.sense.senses_click()
        || !response.interact_rect.is_positive()
    {
        return false;
    }
    response.ctx.data_mut(|d| {
        let Some(active) = d
            .get_temp_mut_or_default::<Option<Active>>(active_id())
            .as_mut()
        else {
            return false;
        };
        if active.layer != response.layer_id || (role == Role::Option && !active.default_focus) {
            return false;
        }
        if let Some(old) = active.targets.iter_mut().find(|t| t.id == response.id) {
            old.preferred |= preferred;
            if !matches!(role, Role::Option) {
                old.role = role;
            }
        } else {
            active.targets.push(Target {
                id: response.id,
                rect: response.rect,
                role,
                preferred,
            });
        }
        active.moved_to == Some(response.id)
    })
}
pub(super) fn prefer(response: &egui::Response) {
    register(response, Role::Button, true);
}
pub(super) fn option(response: &egui::Response) {
    register(response, Role::Option, false);
}
pub(super) fn native(response: &egui::Response) {
    register(response, Role::Native, false);
}
pub(super) fn radio(response: &egui::Response, group: egui::Id) -> bool {
    register(response, Role::Radio(group), false)
}
pub(super) fn auxiliary(response: &egui::Response) {
    register(response, Role::Auxiliary, false);
}
pub(super) fn prefer_input(response: &egui::Response) {
    register(response, Role::Text, true);
}
fn outline(ui: &egui::Ui, response: &egui::Response) {
    if response.enabled() && response.has_focus() && ui.is_rect_visible(response.rect) {
        let active = response.ctx.data_mut(|d| {
            d.get_temp_mut_or_default::<Option<Active>>(active_id())
                .as_ref()
                .is_some_and(|a| a.layer == response.layer_id)
        });
        if active {
            ui.painter().rect_stroke(
                response.rect.shrink(1.0),
                3.0,
                egui::Stroke::new(1.3_f32, ui.visuals().selection.stroke.color),
                egui::StrokeKind::Inside,
            );
        }
    }
}

pub(super) fn default_enter(ui: &egui::Ui) -> bool {
    ui.input(|i| i.key_pressed(egui::Key::Enter))
        && ui.ctx().memory(|m| m.allows_interaction(ui.layer_id()))
        && !egui::Popup::is_any_open(ui.ctx())
        && !ui.ctx().data_mut(|d| {
            d.get_temp_mut_or_default::<Option<Active>>(active_id())
                .as_ref()
                .is_some_and(|a| a.owns_enter)
        })
}
pub(super) fn finish(ui: &egui::Ui) {
    let ctx = ui.ctx();
    let Some(active) = ctx.data_mut(|d| d.remove_temp::<Option<Active>>(active_id()).flatten())
    else {
        return;
    };
    if active.layer != ui.layer_id() {
        return;
    }
    let mut focus = focus_in_layer(ctx, active.layer);
    let explicit_navigation =
        ctx.input(|i| i.key_pressed(egui::Key::Tab) || i.key_pressed(egui::Key::Escape));
    if !egui::Popup::is_any_open(ctx) && !explicit_navigation {
        if focus.is_none() && (active.default_focus || active.initial) {
            if let Some(target) = active
                .targets
                .iter()
                .find(|t| t.preferred && t.role == Role::Text)
                .or_else(|| active.targets.iter().find(|t| t.preferred))
                .or_else(|| {
                    active
                        .default_focus
                        .then(|| active.targets.iter().find(|t| t.role == Role::Button))
                        .flatten()
                })
            {
                ctx.memory_mut(|m| {
                    m.move_focus(egui::FocusDirection::None);
                    m.request_focus(target.id);
                });
                focus = Some(target.id);
                ctx.request_repaint();
            }
        }
    }
    ctx.data_mut(|d| {
        let history = d.get_temp_mut_or_default::<Vec<History>>(history_id());
        history.retain(|h| h.id != active.id);
        history.push(History {
            id: active.id,
            targets: active.targets,
            focus,
        });
        if history.len() > LIMIT {
            history.remove(0);
        }
    });
}

/// Preserve the native button's rendering and widget ID. Only register
/// actual modal responses; ordinary toolbar/menu uses remain unchanged.
pub(super) struct Button<'a> {
    inner: egui::Button<'a>,
    preferred: bool,
}
impl<'a> Button<'a> {
    pub(super) fn new(atoms: impl egui::IntoAtoms<'a>) -> Self {
        Self {
            inner: egui::Button::new(atoms),
            preferred: false,
        }
    }
    pub(super) fn preferred(mut self) -> Self {
        self.preferred = true;
        self
    }
    pub(super) fn wrap(mut self) -> Self {
        self.inner = self.inner.wrap();
        self
    }
    pub(super) fn truncate(mut self) -> Self {
        self.inner = self.inner.truncate();
        self
    }
    pub(super) fn min_size(mut self, size: egui::Vec2) -> Self {
        self.inner = self.inner.min_size(size);
        self
    }
    pub(super) fn frame(mut self, frame: bool) -> Self {
        self.inner = self.inner.frame(frame);
        self
    }
    pub(super) fn selected(mut self, selected: bool) -> Self {
        self.inner = self.inner.selected(selected);
        self
    }
    pub(super) fn shortcut_text(mut self, text: impl Into<egui::Atom<'a>>) -> Self {
        self.inner = self.inner.shortcut_text(text);
        self
    }
}
impl egui::Widget for Button<'_> {
    fn ui(self, ui: &mut egui::Ui) -> egui::Response {
        let response = ui.add(self.inner);
        register(&response, Role::Button, self.preferred);
        outline(ui, &response);
        response
    }
}
pub(super) trait ButtonUi {
    fn dialog_button<'a>(&mut self, text: impl egui::IntoAtoms<'a>) -> egui::Response;
}
impl ButtonUi for egui::Ui {
    fn dialog_button<'a>(&mut self, text: impl egui::IntoAtoms<'a>) -> egui::Response {
        self.add(Button::new(text))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        App,
        file_operation::ConflictForm,
        original_dialogs::{DialogKind, DialogResult},
    };
    use super::*;
    use std::{cell::Cell, fs, path::PathBuf, rc::Rc};
    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }
    fn frame(app: &mut App, ctx: &egui::Context, size: egui::Vec2, events: Vec<egui::Event>) {
        let modifiers = events
            .iter()
            .rev()
            .find_map(|e| {
                if let egui::Event::Key { modifiers, .. } = e {
                    Some(*modifiers)
                } else {
                    None
                }
            })
            .unwrap_or_default();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                modifiers,
                events,
                ..Default::default()
            },
            |ctx| {
                app.keyboard(ctx);
                app.original_dialog_ui(ctx);
                app.msgbox_ui(ctx);
            },
        );
    }
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn warm(app: &mut App, ctx: &egui::Context, size: egui::Vec2) {
        for _ in 0..3 {
            frame(app, ctx, size, vec![]);
        }
    }
    fn history(ctx: &egui::Context) -> History {
        ctx.data(|d| {
            d.get_temp::<Vec<History>>(history_id())
                .unwrap()
                .last()
                .unwrap()
                .clone()
        })
    }
    fn focused(ctx: &egui::Context) -> egui::Id {
        ctx.memory(|m| m.focused()).expect("actual focus")
    }
    fn action_targets(ctx: &egui::Context) -> Vec<Target> {
        history(ctx)
            .targets
            .into_iter()
            .filter(|t| t.role == Role::Button)
            .collect()
    }
    fn conflict(same: bool) -> ConflictForm {
        ConflictForm {
            source: PathBuf::from(r"C:\source\file.txt"),
            destination: if same {
                PathBuf::from(r"C:\source\file.txt")
            } else {
                PathBuf::from(r"C:\dest\file.txt")
            },
            source_dir: false,
            destination_dir: false,
            source_size: Some(10),
            destination_size: Some(20),
            source_modified: None,
            destination_modified: None,
            allow_resume: true,
            remote: false,
            apply_all: false,
            icons: [None, None],
            textures: [None, None],
        }
    }
    fn open_conflict(app: &mut App, same: bool) -> Rc<Cell<Option<ndr::fsops::ConflictChoice>>> {
        let answer = Rc::new(Cell::new(None));
        let result = answer.clone();
        app.push_original_dialog(
            "Conflict".into(),
            DialogKind::FileConflict(Box::new(conflict(same))),
            move |_, r, _| {
                if let DialogResult::FileConflict(Some((choice, all))) = r {
                    assert!(!all);
                    result.set(Some(choice));
                }
            },
        );
        answer
    }
    #[test]
    fn attributes_focus_ok_and_preserve_keyboard_navigation() {
        use super::super::original_dialogs::AttributeAction;
        for (lang, size) in [
            ("ko", egui::vec2(1280., 900.)),
            ("en", egui::vec2(1280., 900.)),
            ("ko", egui::vec2(420., 300.)),
            ("de", egui::vec2(420., 300.)),
        ] {
            let (root, ctx, mut app) =
                super::super::tools_tests::fixture("attribute-default-focus", lang);
            let _cleanup = Cleanup(root.clone());
            let path = root.join("left").join("owned-attribute.txt");
            fs::write(&path, b"preserve this file").unwrap();
            let open = |app: &mut App| {
                let answer = Rc::new(Cell::new(None));
                let result = answer.clone();
                app.attribute_dialog(&path.to_string_lossy(), move |_, action, _, _| {
                    result.set(Some(action));
                });
                answer
            };
            let answer = open(&mut app);
            warm(&mut app, &ctx, size);
            let buttons = action_targets(&ctx);
            assert_eq!(buttons.len(), 4, "{lang} {size:?}");
            assert!(buttons[2].preferred);
            assert_eq!(focused(&ctx), buttons[2].id, "initial focus is OK");
            frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
            assert_eq!(answer.get(), Some(AttributeAction::Apply));
            warm(&mut app, &ctx, size);
            let answer = open(&mut app);
            warm(&mut app, &ctx, size);
            let buttons = action_targets(&ctx);
            assert_eq!(focused(&ctx), buttons[2].id, "reopen resets focus");
            frame(&mut app, &ctx, size, vec![key(egui::Key::ArrowRight)]);
            assert_eq!(focused(&ctx), buttons[3].id);
            assert!(answer.get().is_none(), "arrow does not apply changes");
            frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
            assert_eq!(answer.get(), Some(AttributeAction::Cancel));
            warm(&mut app, &ctx, size);
            let answer = open(&mut app);
            warm(&mut app, &ctx, size);
            let ok = action_targets(&ctx)[2].id;
            frame(&mut app, &ctx, size, vec![key(egui::Key::Tab)]);
            assert_ne!(focused(&ctx), ok, "Tab leaves OK");
            assert!(answer.get().is_none());
            frame(&mut app, &ctx, size, vec![key(egui::Key::Escape)]);
            assert_eq!(answer.get(), Some(AttributeAction::Skip));
            assert_eq!(fs::read(&path).unwrap(), b"preserve this file");
        }
    }
    #[test]
    fn popup_focus_conflict_default_arrows_and_disabled_choices() {
        for size in [egui::vec2(1280., 900.), egui::vec2(480., 310.)] {
            let (root, ctx, mut app) =
                super::super::tools_tests::fixture("popup-conflict-focus", "ko");
            let _cleanup = Cleanup(root);
            let result = open_conflict(&mut app, false);
            warm(&mut app, &ctx, size);
            let buttons = action_targets(&ctx);
            assert_eq!(buttons.len(), 5, "only enabled actions");
            assert!(buttons[0].preferred);
            assert_eq!(focused(&ctx), buttons[0].id);
            let key_dir = if size.x > 610. {
                egui::Key::ArrowDown
            } else {
                egui::Key::ArrowRight
            };
            frame(&mut app, &ctx, size, vec![key(key_dir)]);
            assert!(result.get().is_none());
            assert_eq!(focused(&ctx), buttons[1].id);
            frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
            assert_eq!(result.get(), Some(ndr::fsops::ConflictChoice::Skip));
            let result = open_conflict(&mut app, true);
            warm(&mut app, &ctx, size);
            let buttons = action_targets(&ctx);
            assert_eq!(buttons.len(), 3);
            assert!(buttons[0].preferred);
            assert_eq!(focused(&ctx), buttons[0].id);
            frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
            assert_eq!(result.get(), Some(ndr::fsops::ConflictChoice::Skip));
        }
    }
    #[test]
    fn popup_focus_msgbox_flags_and_nested_restore() {
        let (root, ctx, mut app) = super::super::tools_tests::fixture("popup-nested-focus", "en");
        let _cleanup = Cleanup(root);
        let size = egui::vec2(1280., 900.);
        let conflict_result = open_conflict(&mut app, false);
        warm(&mut app, &ctx, size);
        frame(&mut app, &ctx, size, vec![key(egui::Key::ArrowDown)]);
        let skip = focused(&ctx);
        let result = Rc::new(Cell::new(0));
        let answer = result.clone();
        app.system_box(
            "Confirm",
            "Choose",
            ndr::msgbox::MB_YESNO | 0x100,
            move |_, id, _| answer.set(id),
        );
        warm(&mut app, &ctx, size);
        let ids = app.msgboxes[0].layout.as_ref().unwrap().slot_ids;
        let yes = ids[1].unwrap();
        let no = ids[2].unwrap();
        assert_eq!(focused(&ctx), no);
        frame(&mut app, &ctx, size, vec![key(egui::Key::ArrowLeft)]);
        assert_eq!(focused(&ctx), yes);
        assert_eq!(result.get(), 0);
        // Arrow and Enter in one frame must activate the newly focused No.
        frame(
            &mut app,
            &ctx,
            size,
            vec![key(egui::Key::ArrowRight), key(egui::Key::Enter)],
        );
        assert_eq!(result.get(), ndr::msgbox::IDNO);
        assert!(conflict_result.get().is_none());
        warm(&mut app, &ctx, size);
        assert_eq!(focused(&ctx), skip);
        frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
        assert_eq!(
            conflict_result.get(),
            Some(ndr::fsops::ConflictChoice::Skip)
        );
    }
    #[test]
    fn popup_focus_archive_default_cancel_radio_and_text_edit() {
        for size in [egui::vec2(1280., 900.), egui::vec2(480., 350.)] {
            let (root, ctx, mut app) =
                super::super::tools_tests::fixture("popup-archive-focus", "en");
            let _cleanup = Cleanup(root.clone());
            app.panes[0].cursor = app.panes[0]
                .entries
                .iter()
                .position(|e| e.name == "alpha.txt")
                .unwrap();
            app.dispatch("createArchive", &ctx);
            warm(&mut app, &ctx, size);
            let buttons = action_targets(&ctx);
            let preferred = buttons.iter().find(|t| t.preferred).unwrap();
            assert_eq!(focused(&ctx), preferred.id);
            let radio_targets = history(&ctx)
                .targets
                .into_iter()
                .filter(|t| matches!(t.role, Role::Radio(_)))
                .collect::<Vec<_>>();
            assert!(radio_targets.len() >= 2);
            ctx.memory_mut(|m| m.request_focus(radio_targets[0].id));
            frame(&mut app, &ctx, size, vec![key(egui::Key::ArrowRight)]);
            let Some(DialogKind::ArchiveCreate(form)) =
                app.original_dialogs.last().map(|d| &d.kind)
            else {
                panic!("archive remains open")
            };
            assert!(form.file_name.ends_with(".7z"), "{}", form.file_name);
            assert_eq!(focused(&ctx), radio_targets[1].id);
            let name = egui::Id::new("archive-file-name");
            ctx.memory_mut(|m| m.request_focus(name));
            frame(&mut app, &ctx, size, vec![key(egui::Key::ArrowLeft)]);
            assert_eq!(focused(&ctx), name);
            // Return to the primary action, then navigate to Cancel.
            ctx.memory_mut(|m| m.request_focus(preferred.id));
            frame(&mut app, &ctx, size, vec![key(egui::Key::ArrowRight)]);
            assert_ne!(focused(&ctx), preferred.id);
            frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
            assert!(app.original_dialogs.is_empty());
            assert!(app.job.is_none());
            assert!(root.join("left/alpha.txt").is_file());
        }
    }
    #[test]
    fn popup_focus_prompt_cancel_does_not_submit_and_tab_is_native() {
        let (root, ctx, mut app) = super::super::tools_tests::fixture("popup-prompt-focus", "en");
        let _cleanup = Cleanup(root);
        let size = egui::vec2(1280., 900.);
        let called = Rc::new(Cell::new(false));
        let cancelled = Rc::new(Cell::new(false));
        let a = called.clone();
        let b = cancelled.clone();
        app.prompt(
            "Rename",
            "Name",
            "keep",
            None,
            false,
            move |_, result, _| {
                a.set(true);
                b.set(result.is_none());
            },
        );
        warm(&mut app, &ctx, size);
        let edit = focused(&ctx);
        assert!(egui::TextEdit::load_state(&ctx, edit).is_some());
        frame(&mut app, &ctx, size, vec![key(egui::Key::ArrowLeft)]);
        assert_eq!(focused(&ctx), edit);
        frame(&mut app, &ctx, size, vec![key(egui::Key::Tab)]);
        frame(&mut app, &ctx, size, vec![]);
        let targets = action_targets(&ctx);
        let ok = targets
            .iter()
            .min_by(|a, b| a.rect.center().x.total_cmp(&b.rect.center().x))
            .unwrap();
        assert_eq!(focused(&ctx), ok.id);
        frame(&mut app, &ctx, size, vec![key(egui::Key::ArrowRight)]);
        assert_ne!(focused(&ctx), ok.id);
        assert!(!called.get());
        frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
        assert!(called.get() && cancelled.get());
    }
    #[test]
    fn popup_focus_choice_and_permission_preserve_explicit_defaults() {
        use super::super::original_dialogs::ChoiceForm;
        use super::super::remote_window::{PermissionAction, PermissionForm};
        for size in [egui::vec2(1280., 900.), egui::vec2(480., 350.)] {
            let (root, ctx, mut app) =
                super::super::tools_tests::fixture("popup-choice-permission", "en");
            let _cleanup = Cleanup(root);
            let cancelled = Rc::new(Cell::new(false));
            let result = cancelled.clone();
            app.push_original_dialog(
                "Choice".into(),
                DialogKind::Choice(ChoiceForm {
                    message: "Choose".into(),
                    options: vec!["first".into(), "second".into()],
                    selected: 1,
                }),
                move |_, r, _| result.set(matches!(r, DialogResult::Choice(None))),
            );
            warm(&mut app, &ctx, size);
            let targets = action_targets(&ctx);
            let primary = targets.iter().find(|t| t.preferred).unwrap();
            assert_eq!(focused(&ctx), primary.id);
            frame(&mut app, &ctx, size, vec![key(egui::Key::ArrowRight)]);
            frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
            assert!(cancelled.get());
            for all in [false, true] {
                let result = Rc::new(Cell::new(None));
                let answer = result.clone();
                app.push_original_dialog(
                    "Permissions".into(),
                    DialogKind::RemotePermissions(Box::new(PermissionForm::new(
                        0o644,
                        "file.txt",
                        "/file.txt",
                    ))),
                    move |_, r, _| {
                        if let DialogResult::RemotePermissions(Some((action, mode))) = r {
                            assert_eq!(mode, 0o644);
                            answer.set(Some(action));
                        }
                    },
                );
                warm(&mut app, &ctx, size);
                let targets = action_targets(&ctx);
                let primary = targets.iter().find(|t| t.preferred).unwrap();
                assert_eq!(focused(&ctx), primary.id);
                let event = egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: if all {
                        egui::Modifiers::SHIFT
                    } else {
                        egui::Modifiers::NONE
                    },
                };
                frame(&mut app, &ctx, size, vec![event]);
                assert_eq!(
                    result.get(),
                    Some(if all {
                        PermissionAction::ApplyAllRemaining
                    } else {
                        PermissionAction::ApplyCurrent
                    })
                );
            }
        }
    }
    #[test]
    fn popup_focus_combo_keyboard_commits_only_the_selected_row() {
        use super::super::original_dialogs::ChoiceForm;
        for size in [egui::vec2(1280., 900.), egui::vec2(480., 350.)] {
            let (root, ctx, mut app) = super::super::tools_tests::fixture("popup-combo-keys", "en");
            let _cleanup = Cleanup(root);
            let result = Rc::new(Cell::new(None));
            let answer = result.clone();
            app.push_original_dialog(
                "Choice".into(),
                DialogKind::Choice(ChoiceForm {
                    message: "Choose a value".into(),
                    options: (0..64).map(|i| format!("Option {i:02}")).collect(),
                    selected: 35,
                }),
                move |_, r, _| {
                    if let DialogResult::Choice(value) = r {
                        answer.set(value);
                    }
                },
            );
            let current = |app: &App| match &app
                .original_dialogs
                .last()
                .expect("parent dialog remains open")
                .kind
            {
                DialogKind::Choice(form) => form.selected,
                _ => panic!("wrong form"),
            };
            warm(&mut app, &ctx, size);
            let combo = history(&ctx)
                .targets
                .iter()
                .find(|t| t.role == Role::Native)
                .unwrap()
                .id;
            let primary = action_targets(&ctx)
                .into_iter()
                .find(|t| t.preferred)
                .unwrap()
                .id;
            ctx.memory_mut(|m| m.request_focus(combo));
            frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
            warm(&mut app, &ctx, size);
            let popup = combo.with("popup");
            assert!(
                egui::Popup::is_id_open(&ctx, popup),
                "Enter opens list, not parent OK"
            );
            let rows = super::super::combo_focus::drawn_rows(&ctx);
            assert_eq!(rows.len(), 64);
            assert_eq!(
                focused(&ctx),
                rows[35],
                "selected row receives initial focus"
            );
            assert!(
                super::super::combo_focus::row_visible(&ctx, rows[35]),
                "opening reveals a scrolled selection"
            );
            frame(&mut app, &ctx, size, vec![key(egui::Key::ArrowDown)]);
            assert_eq!(focused(&ctx), rows[36]);
            assert_eq!(current(&app), 35);
            frame(&mut app, &ctx, size, vec![key(egui::Key::End)]);
            assert_eq!(focused(&ctx), rows[63]);
            warm(&mut app, &ctx, size);
            assert!(
                super::super::combo_focus::row_visible(&ctx, rows[63]),
                "End reveals the last row"
            );
            frame(&mut app, &ctx, size, vec![key(egui::Key::PageUp)]);
            let earlier = rows.iter().position(|id| *id == focused(&ctx)).unwrap();
            assert!(earlier < 63);
            frame(&mut app, &ctx, size, vec![key(egui::Key::PageDown)]);
            assert_eq!(focused(&ctx), rows[63]);
            assert_eq!(current(&app), 35);
            frame(&mut app, &ctx, size, vec![key(egui::Key::Escape)]);
            assert!(!egui::Popup::is_id_open(&ctx, popup));
            assert_eq!(focused(&ctx), combo);
            assert_eq!(current(&app), 35);
            frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
            warm(&mut app, &ctx, size);
            let rows = super::super::combo_focus::drawn_rows(&ctx);
            assert_eq!(focused(&ctx), rows[35]);
            frame(&mut app, &ctx, size, vec![key(egui::Key::Home)]);
            assert_eq!(focused(&ctx), rows[0]);
            frame(&mut app, &ctx, size, vec![key(egui::Key::Tab)]);
            assert_eq!(focused(&ctx), rows[1]);
            frame(
                &mut app,
                &ctx,
                size,
                vec![egui::Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::SHIFT,
                }],
            );
            assert_eq!(focused(&ctx), rows[0]);
            frame(
                &mut app,
                &ctx,
                size,
                vec![
                    key(egui::Key::ArrowDown),
                    key(egui::Key::Enter),
                    key(egui::Key::ArrowDown),
                ],
            );
            assert!(!egui::Popup::is_id_open(&ctx, popup));
            assert_eq!(current(&app), 1);
            assert_eq!(focused(&ctx), combo);
            assert_eq!(result.get(), None);
            ctx.memory_mut(|m| m.request_focus(primary));
            frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
            assert!(app.original_dialogs.is_empty());
            assert_eq!(result.get(), Some(1));
        }
    }
    #[test]
    fn popup_focus_all_catalogs_compact_and_wide_decisions() {
        let codes = ndr::compat::available_codes(&super::super::resource_dir().join("Languages"));
        assert_eq!(codes.len(), 40);
        let mut cases = 0;
        for code in codes {
            let (root, ctx, mut app) =
                super::super::tools_tests::fixture("popup-language-matrix", &code);
            let _cleanup = Cleanup(root.clone());
            for size in [egui::vec2(1280., 900.), egui::vec2(480., 350.)] {
                let result = open_conflict(&mut app, false);
                warm(&mut app, &ctx, size);
                let buttons = action_targets(&ctx);
                assert_eq!(buttons.len(), 5, "{code} {size:?}");
                assert!(buttons[0].preferred);
                assert_eq!(focused(&ctx), buttons[0].id, "{code} conflict default");
                let delta = buttons[1].rect.center() - buttons[0].rect.center();
                let direction = if delta.x.abs() > delta.y.abs() {
                    egui::Key::ArrowRight
                } else {
                    egui::Key::ArrowDown
                };
                frame(&mut app, &ctx, size, vec![key(direction)]);
                assert_eq!(
                    focused(&ctx),
                    buttons[1].id,
                    "{code} conflict skip {size:?}"
                );
                assert!(result.get().is_none());
                frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
                assert_eq!(
                    result.get(),
                    Some(ndr::fsops::ConflictChoice::Skip),
                    "{code} conflict enter"
                );
                let result = Rc::new(Cell::new(0));
                let answer = result.clone();
                app.system_box(
                    "Confirm",
                    "Choose",
                    ndr::msgbox::MB_YESNO | 0x100,
                    move |_, id, _| answer.set(id),
                );
                warm(&mut app, &ctx, size);
                let slots = app.msgboxes[0].layout.as_ref().unwrap().slot_ids;
                assert_eq!(focused(&ctx), slots[2].unwrap(), "{code} message default");
                frame(&mut app, &ctx, size, vec![key(egui::Key::ArrowLeft)]);
                assert_eq!(focused(&ctx), slots[1].unwrap(), "{code} message direction");
                frame(&mut app, &ctx, size, vec![key(egui::Key::ArrowRight)]);
                assert_eq!(focused(&ctx), slots[2].unwrap(), "{code} message return");
                frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
                assert_eq!(result.get(), ndr::msgbox::IDNO, "{code} message answer");
                app.panes[0].cursor = app.panes[0]
                    .entries
                    .iter()
                    .position(|e| e.name == "alpha.txt")
                    .unwrap();
                app.dispatch("createArchive", &ctx);
                warm(&mut app, &ctx, size);
                let targets = action_targets(&ctx);
                let primary = targets.iter().find(|t| t.preferred).unwrap();
                assert_eq!(focused(&ctx), primary.id, "{code} archive default");
                frame(&mut app, &ctx, size, vec![key(egui::Key::ArrowRight)]);
                assert_ne!(focused(&ctx), primary.id, "{code} archive right");
                frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
                assert!(
                    app.original_dialogs.is_empty() && app.job.is_none(),
                    "{code} archive cancel {size:?}"
                );
                assert!(root.join("left/alpha.txt").is_file());
                cases += 3;
            }
        }
        assert_eq!(cases, 240);
        println!("POPUP_LOCALE_MATRIX cases={cases} languages=40 sizes=2");
    }
    #[test]
    fn popup_focus_combo_archive_level_and_ftp_protocol() {
        use super::super::ftp_pane::FtpQuickForm;
        for size in [egui::vec2(1280., 900.), egui::vec2(480., 350.)] {
            let (root, ctx, mut app) =
                super::super::tools_tests::fixture("popup-combo-forms", "ko");
            let _cleanup = Cleanup(root);
            app.panes[0].cursor = app.panes[0]
                .entries
                .iter()
                .position(|e| e.name == "alpha.txt")
                .unwrap();
            app.dispatch("createArchive", &ctx);
            warm(&mut app, &ctx, size);
            let (old_format, old_preset, last) = match &app.original_dialogs.last().unwrap().kind {
                DialogKind::ArchiveCreate(f) => (f.format, f.preset, f.preset_labels.len() - 1),
                _ => panic!("archive"),
            };
            let combo = history(&ctx)
                .targets
                .iter()
                .find(|t| t.role == Role::Native)
                .unwrap()
                .id;
            ctx.memory_mut(|m| m.request_focus(combo));
            frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
            warm(&mut app, &ctx, size);
            let rows = super::super::combo_focus::drawn_rows(&ctx);
            assert_eq!(rows.len(), last + 1);
            assert_eq!(focused(&ctx), rows[old_preset]);
            frame(&mut app, &ctx, size, vec![key(egui::Key::End)]);
            frame(&mut app, &ctx, size, vec![key(egui::Key::Space)]);
            assert!(!egui::Popup::is_id_open(&ctx, combo.with("popup")));
            assert_eq!(focused(&ctx), combo);
            let DialogKind::ArchiveCreate(f) = &app.original_dialogs.last().unwrap().kind else {
                panic!("archive remains open")
            };
            assert_eq!((f.format, f.preset), (old_format, last));
            assert!(app.job.is_none());
            frame(&mut app, &ctx, size, vec![key(egui::Key::Escape)]);
            assert!(app.original_dialogs.is_empty());
            let called = Rc::new(Cell::new(false));
            let result = called.clone();
            app.push_original_dialog(
                "Connect".into(),
                DialogKind::FtpQuickConnect(Box::new(FtpQuickForm {
                    protocol: "FTP".into(),
                    host: "localhost".into(),
                    port: "21".into(),
                    user: "test".into(),
                    password: String::new(),
                    passive: true,
                    add_to_sites: false,
                    recent_hosts: Vec::new(),
                    pane: 0,
                })),
                move |_, _, _| result.set(true),
            );
            warm(&mut app, &ctx, size);
            let combo = history(&ctx)
                .targets
                .iter()
                .find(|t| t.role == Role::Native)
                .unwrap()
                .id;
            ctx.memory_mut(|m| m.request_focus(combo));
            frame(&mut app, &ctx, size, vec![key(egui::Key::Enter)]);
            warm(&mut app, &ctx, size);
            let rows = super::super::combo_focus::drawn_rows(&ctx);
            assert_eq!(rows.len(), 3);
            assert_eq!(focused(&ctx), rows[0]);
            frame(
                &mut app,
                &ctx,
                size,
                vec![key(egui::Key::End), key(egui::Key::Enter)],
            );
            let DialogKind::FtpQuickConnect(f) = &app.original_dialogs.last().unwrap().kind else {
                panic!("connect remains open")
            };
            assert_eq!(f.protocol, "SFTP");
            assert_eq!(f.port, "22");
            assert!(!called.get());
            assert_eq!(focused(&ctx), combo);
            frame(&mut app, &ctx, size, vec![key(egui::Key::Escape)]);
            assert!(app.original_dialogs.is_empty());
            assert!(called.get());
        }
    }
}
