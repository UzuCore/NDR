//! Persistent, non-modal playback notice above the bottom function bar.
//! There is at most one preview; replacing or dropping it closes its device.
use super::*;

const POLL: Duration = Duration::from_millis(200);
const GAP: f32 = 9.0;
const LAYER_ID: &str = "ndr-wave-preview";

#[cfg(not(test))]
type Device = ndr::audio_preview::AudioDevice;

// UI tests never play real audio. The actual audio backends have separate,
// opt-in silent-fixture integration tests in the library.
#[cfg(test)]
struct Device {
    playing: bool,
}
#[cfg(test)]
impl Device {
    fn start(path: &Path) -> Result<Self, String> {
        if !path.is_file() {
            return Err("Missing preview file".into());
        }
        Ok(Self { playing: true })
    }
    fn is_playing(&self) -> Result<bool, String> {
        Ok(self.playing)
    }
}

struct Session {
    path: PathBuf,
    device: Device,
    next_poll: Instant,
}

#[derive(Default)]
pub(super) struct Preview {
    session: Option<Session>,
    layer_height: f32,
}

impl Preview {
    pub(super) fn stop(&mut self) {
        self.session = None;
        self.layer_height = 0.0;
    }
    pub(super) fn toast_offset(&self) -> f32 {
        if self.session.is_some() && self.layer_height > 0.0 {
            self.layer_height + GAP
        } else {
            0.0
        }
    }
    #[cfg(test)]
    pub(super) fn path(&self) -> Option<&Path> {
        self.session.as_ref().map(|s| s.path.as_path())
    }
    #[cfg(test)]
    pub(super) fn finish_for_test(&mut self) {
        if let Some(s) = self.session.as_mut() {
            s.device.playing = false;
            s.next_poll = Instant::now();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    Open,
    Close,
}

impl App {
    pub(super) fn start_audio_preview(&mut self, path: PathBuf) {
        self.audio_preview.stop();
        match Device::start(&path) {
            Ok(device) => {
                self.audio_preview.session = Some(Session {
                    path,
                    device,
                    next_poll: Instant::now(),
                });
            }
            Err(error) => self.audio_preview_error(error),
        }
        self.egui_ctx.request_repaint();
    }

    fn audio_preview_error(&mut self, error: String) {
        let title = self.catalog(
            "NDR.UI_AUDIO_FAILED",
            "음원 파일을 재생할 수 없습니다",
            "Could not play audio file",
        );
        self.status = format!("{title}: {error}");
    }

    fn audio_preview_action(&mut self, action: Action) {
        // Close the device BEFORE handing the same path to the external app.
        // Selection and pane navigation cannot change the path being opened.
        let path = self.audio_preview.session.as_ref().map(|s| s.path.clone());
        self.audio_preview.stop();
        if action == Action::Open
            && let Some(path) = path
        {
            if let Err(error) = (self.system.run_verb)(&path, "open") {
                self.status = error;
            }
        }
        self.egui_ctx.request_repaint();
    }

    pub(super) fn audio_preview_ui(&mut self, ctx: &egui::Context) {
        if !self.settings.flag("PlayWaveInProgram", true) {
            self.audio_preview.stop();
            return;
        }
        let Some(session) = self.audio_preview.session.as_mut() else {
            return;
        };
        let now = Instant::now();
        if now >= session.next_poll {
            match session.device.is_playing() {
                Ok(true) => session.next_poll = now + POLL,
                Ok(false) => {
                    self.audio_preview.stop();
                    return;
                }
                Err(error) => {
                    self.audio_preview.stop();
                    self.audio_preview_error(error);
                    return;
                }
            }
        }
        ctx.request_repaint_after(session.next_poll.saturating_duration_since(now));
        let path = session.path.clone();
        let title = self.catalog("NDR.UI_AUDIO_PLAYING", "재생 중", "Playing");
        let open = self.catalog("NDR.UI_AUDIO_OPEN", "열기", "Open");
        let close = self.catalog("NDR.UI_AUDIO_CLOSE", "닫기", "Close");
        // Keep modal input exclusive: preview remains visible, but its
        // buttons cannot bypass a dialog or an update confirmation.
        let enabled = !self.keyboard_blocked(ctx) && self.update_progress.is_none();
        let bottom =
            super::completion_toast::notice_bottom(self.settings.flag("ShowFunctionBar", true));
        let (height, action) = render(ctx, &path, &title, &open, &close, bottom, enabled);
        self.audio_preview.layer_height = height;
        if let Some(action) = action {
            self.audio_preview_action(action);
        }
    }
}

impl Action {
    fn id(self) -> egui::Id {
        egui::Id::new((
            LAYER_ID,
            match self {
                Self::Open => "open",
                Self::Close => "close",
            },
        ))
    }
}

/// Vector icon, no button frame/fill. A full 24px hit target and localized
/// tooltip/accessibility label remain, regardless of visible glyph size.
fn icon_button(ui: &mut egui::Ui, action: Action, label: &str, enabled: bool) -> bool {
    ui.add_enabled_ui(enabled, |ui| {
        let (_, rect) = ui.allocate_space(egui::vec2(24.0, 24.0));
        let response = ui.interact(rect, action.id(), egui::Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, response.enabled(), label)
        });
        let stroke = egui::Stroke::new(1.6, ui.style().interact(&response).fg_stroke.color);
        let center = rect.center();
        let p = |x: f32, y: f32| center + egui::vec2(x, y);
        let painter = ui.painter();
        match action {
            Action::Open => {
                painter.add(egui::Shape::line(
                    vec![
                        p(-1.0, -6.0),
                        p(-6.0, -6.0),
                        p(-6.0, 6.0),
                        p(6.0, 6.0),
                        p(6.0, 1.0),
                    ],
                    stroke,
                ));
                painter.line_segment([p(-0.5, 0.5), p(7.0, -7.0)], stroke);
                painter.add(egui::Shape::line(
                    vec![p(0.8, -7.0), p(7.0, -7.0), p(7.0, -0.8)],
                    stroke,
                ));
            }
            Action::Close => {
                painter.line_segment([p(-5.5, -5.5), p(5.5, 5.5)], stroke);
                painter.line_segment([p(5.5, -5.5), p(-5.5, 5.5)], stroke);
            }
        }
        response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(label)
            .clicked()
    })
    .inner
}

fn render(
    ctx: &egui::Context,
    path: &Path,
    title: &str,
    open: &str,
    close: &str,
    bottom: f32,
    enabled: bool,
) -> (f32, Option<Action>) {
    let font = egui::FontId::proportional(13.0);
    let label_width = ctx.fonts_mut(|f| {
        f.layout_no_wrap(title.to_owned(), font.clone(), Color32::WHITE)
            .size()
            .x
    });
    let action_width = 54.0;
    let available = (ctx.content_rect().width() - 30.0).max(80.0);
    let width = (label_width + action_width + 48.0)
        .max(274.0)
        .min(available);
    let id = egui::Id::new(LAYER_ID);
    super::keep_opaque(ctx, id);
    let response = egui::Area::new(id)
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-15.0, -bottom))
        .interactable(enabled)
        .movable(false)
        .show(ctx, |ui| {
            let mut action = None;
            // Keep the same popup frame, margins and theme as the existing notice.
            egui::Frame::popup(ui.style())
                .corner_radius(6.0)
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    let inner_width = (width - 20.0).max(1.0);
                    ui.set_width(inner_width);
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 3.0);
                    let status = |ui: &mut egui::Ui| {
                        let (r, _) =
                            ui.allocate_exact_size(egui::vec2(12.0, 16.0), egui::Sense::hover());
                        let c = ui.visuals().selection.stroke.color;
                        ui.painter().add(egui::Shape::convex_polygon(
                            vec![
                                r.left_top() + egui::vec2(2.0, 3.0),
                                r.left_bottom() + egui::vec2(2.0, -3.0),
                                r.right_center(),
                            ],
                            c,
                            egui::Stroke::NONE,
                        ));
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(title).font(font.clone()).strong(),
                            )
                            .truncate(),
                        );
                    };
                    let mut controls = |ui: &mut egui::Ui| {
                        if icon_button(ui, Action::Close, close, enabled) {
                            action = Some(Action::Close);
                        }
                        if icon_button(ui, Action::Open, open, enabled) {
                            action = Some(Action::Open);
                        }
                    };
                    if inner_width >= label_width + action_width + 24.0 {
                        ui.horizontal(|ui| {
                            status(ui);
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                &mut controls,
                            );
                        });
                    } else {
                        ui.horizontal(status);
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            &mut controls,
                        );
                    }
                    let name = path
                        .file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy();
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(name.as_ref())
                                .font(egui::FontId::proportional(12.0))
                                .weak(),
                        )
                        .truncate(),
                    )
                    .on_hover_text(path.to_string_lossy());
                });
            action
        });
    (response.response.rect.height(), response.inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    thread_local! { static OPENED: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) }; }
    fn external(path: &Path, verb: &str) -> Result<(), String> {
        assert_eq!(verb, "open");
        OPENED.with(|v| v.borrow_mut().push(path.to_path_buf()));
        Ok(())
    }
    fn raw(size: egui::Vec2, events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            ..Default::default()
        }
    }
    fn labels(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn collect(
            shape: &egui::epaint::Shape,
            clip: egui::Rect,
            out: &mut Vec<(String, egui::Rect)>,
        ) {
            match shape {
                egui::epaint::Shape::Vec(shapes) => {
                    for s in shapes {
                        collect(s, clip, out);
                    }
                }
                egui::epaint::Shape::Text(t) => {
                    let r = t.visual_bounding_rect();
                    if r.is_positive() && clip.contains_rect(r) {
                        out.push((t.galley.job.text.clone(), r));
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for s in &output.shapes {
            collect(&s.shape, s.clip_rect, &mut out);
        }
        out
    }
    fn frame(app: &mut App, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
        ctx.run(raw(egui::vec2(960.0, 720.0), events), |ctx| {
            app.audio_preview_ui(ctx);
            app.completion_toasts_ui(ctx);
        })
    }
    fn click(app: &mut App, ctx: &egui::Context, action: Action) {
        for _ in 0..4 {
            let _ = frame(app, ctx, vec![]);
        }
        let at = ctx
            .read_response(action.id())
            .expect("icon hit region")
            .rect
            .center();
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = frame(app, ctx, vec![egui::Event::PointerMoved(at), button(true)]);
        let _ = frame(app, ctx, vec![button(false)]);
    }
    #[test]
    fn preview_open_close_replacement_and_natural_completion() {
        let (root, ctx, mut app) = super::super::tools_tests::fixture("wav-preview-controls", "ko");
        let a = root.join("left/first.wav");
        let b = root.join("right/second.MP3");
        std::fs::write(&a, b"RIFF").unwrap();
        std::fs::write(&b, b"RIFF").unwrap();
        app.system.run_verb = external;
        app.settings.set_flag("ShowCompletionToast", false);
        app.start_audio_preview(a.clone());
        assert_eq!(app.audio_preview.path(), Some(a.as_path()));
        app.active = 1;
        click(&mut app, &ctx, Action::Open);
        assert!(app.audio_preview.path().is_none());
        assert_eq!(
            OPENED.with(|v| std::mem::take(&mut *v.borrow_mut())),
            vec![a.clone()]
        );
        app.start_audio_preview(a.clone());
        app.start_audio_preview(b.clone());
        assert_eq!(app.audio_preview.path(), Some(b.as_path()));
        click(&mut app, &ctx, Action::Close);
        assert!(app.audio_preview.path().is_none());
        assert!(OPENED.with(|v| v.borrow().is_empty()));
        app.start_audio_preview(b.clone());
        let _ = frame(&mut app, &ctx, vec![]);
        app.audio_preview.finish_for_test();
        let output = frame(&mut app, &ctx, vec![]);
        assert!(app.audio_preview.path().is_none() && app.audio_preview.toast_offset() == 0.0);
        assert!(!labels(&output).iter().any(|(s, _)| s == "재생 중"));
        app.start_audio_preview(a.clone());
        app.settings.set_flag("PlayWaveInProgram", false);
        let _ = frame(&mut app, &ctx, vec![]);
        assert!(app.audio_preview.path().is_none());
        app.settings.set_flag("PlayWaveInProgram", true);
        app.start_audio_preview(root.join("missing.wav"));
        assert!(app.audio_preview.path().is_none() && app.status.contains("음원"));
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn preview_and_completion_notices_stack_without_overlap() {
        let (root, ctx, mut app) = super::super::tools_tests::fixture("wav-preview-stack", "en");
        let a = root.join("left/sample.wav");
        std::fs::write(&a, b"RIFF").unwrap();
        app.settings.set_flag("ShowFunctionBar", true);
        app.settings.set_flag("ShowCompletionToast", true);
        app.start_audio_preview(a);
        app.completion_toasts.push_at(
            "Completed",
            "Copied 4 files",
            super::super::completion_toast::NoticeKind::Success,
            Instant::now(),
        );
        for _ in 0..4 {
            let _ = frame(&mut app, &ctx, vec![]);
        }
        let preview = ctx
            .memory(|m| m.area_rect(egui::Id::new(LAYER_ID)))
            .unwrap();
        let toast = ctx
            .memory(|m| m.area_rect(egui::Id::new(("ndr_completion_toast", 0usize))))
            .unwrap();
        assert!((preview.bottom() - 673.0).abs() <= 2.0, "{preview:?}");
        assert!(
            (preview.top() - toast.bottom() - GAP).abs() <= 2.0,
            "{preview:?} {toast:?}"
        );
        assert!(
            preview.width() < 420.0 && preview.height() < 84.0,
            "{preview:?}"
        );
        app.audio_preview.stop();
        for _ in 0..4 {
            let _ = frame(&mut app, &ctx, vec![]);
        }
        let toast = ctx
            .memory(|m| m.area_rect(egui::Id::new(("ndr_completion_toast", 0usize))))
            .unwrap();
        assert!((toast.bottom() - 673.0).abs() <= 2.0, "{toast:?}");
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn preview_labels_fit_all_languages_at_normal_and_narrow_widths() {
        let (root, ctx, app) = super::super::tools_tests::fixture("wav-preview-locales", "en");
        for &(code, _) in compat::BUILTIN_LANGUAGES {
            let pack = compat::Language::load(&app.resources.join("Languages"), code);
            let title = pack.primary_raw("NDR.UI_AUDIO_PLAYING").unwrap();
            let open = pack.primary_raw("NDR.UI_AUDIO_OPEN").unwrap();
            let close = pack.primary_raw("NDR.UI_AUDIO_CLOSE").unwrap();
            for width in [960.0, 360.0] {
                let mut result = None;
                for _ in 0..4 {
                    result = Some(ctx.run(raw(egui::vec2(width, 720.0), vec![]), |ctx| { render(ctx, Path::new("C:/long folder/very long file name that should not stretch the layer.flac"), title, open, close, 47.0, true); }));
                }
                let area = ctx
                    .memory(|m| m.area_rect(egui::Id::new(LAYER_ID)))
                    .unwrap();
                assert!(
                    area.left() >= 0.0 && area.right() <= width && area.height() < 125.0,
                    "{code} {width}: {area:?}"
                );
                let painted = labels(&result.unwrap());
                assert!(
                    painted.iter().any(|(text, _)| text == title),
                    "{code} {width}: missing title"
                );
                assert!(
                    !painted
                        .iter()
                        .any(|(text, _)| text == open || text == close),
                    "icon buttons must not paint text labels"
                );
                let open_rect = ctx.read_response(Action::Open.id()).unwrap().rect;
                let close_rect = ctx.read_response(Action::Close.id()).unwrap().rect;
                assert!(
                    area.contains_rect(open_rect)
                        && area.contains_rect(close_rect)
                        && open_rect.right() <= close_rect.left(),
                    "{code} {width}: {area:?} {open_rect:?} {close_rect:?}"
                );
            }
        }
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }
}
