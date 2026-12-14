//! Small in-window completion notices. No native windows, textures, timers or
//! background threads. Memory use is bounded to five short strings.
use super::*;

const MAX_TOASTS: usize = 5;
const VISIBLE: Duration = Duration::from_secs(4);
const FADE: Duration = Duration::from_millis(250);
use super::notice_layer::{self, Action, Layer, Status};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NoticeKind {
    Success,
    Warning,
    Error,
}

pub(super) struct Notice {
    pub title: String,
    pub detail: String,
    pub kind: NoticeKind,
    pub since: Instant,
    // Actionable validation failures must remain visible even when optional
    // completion notices are disabled.
    required: bool,
}

#[derive(Default)]
pub(super) struct Notices {
    pub entries: Vec<Notice>,
}

impl Notices {
    pub fn push_at(
        &mut self,
        title: impl Into<String>,
        detail: impl Into<String>,
        kind: NoticeKind,
        now: Instant,
    ) {
        let title: String = title.into();
        let detail: String = detail.into();
        let trimmed_title: String = title.chars().take(64).collect();
        let trimmed_detail: String = detail.chars().take(180).collect();
        if self.entries.len() == MAX_TOASTS {
            self.entries.remove(0);
        }
        self.entries.push(Notice {
            title: trimmed_title,
            detail: trimmed_detail,
            kind,
            since: now,
            required: false,
        });
    }

    pub fn prune(&mut self, now: Instant) {
        self.entries
            .retain(|item| now.saturating_duration_since(item.since) < VISIBLE + FADE);
    }
}

fn alpha(elapsed: Duration) -> f32 {
    if elapsed < VISIBLE {
        1.0
    } else {
        1.0 - (elapsed - VISIBLE).as_secs_f32() / FADE.as_secs_f32()
    }
}

impl App {
    #[cfg(test)]
    pub(super) fn completion_notice(&mut self, ko: &str, en: &str, detail: impl Into<String>) {
        self.push_notice(ko, en, detail, NoticeKind::Success);
    }

    pub(super) fn completion_notice_operation(&mut self, title: String, detail: impl Into<String>) {
        self.push_operation_notice(title, detail, NoticeKind::Success);
    }

    pub(super) fn warning_notice_operation(&mut self, title: String, detail: impl Into<String>) {
        self.push_operation_notice(title, detail, NoticeKind::Warning);
    }

    pub(super) fn error_notice_operation(&mut self, title: String, detail: impl Into<String>) {
        self.push_operation_notice(title, detail, NoticeKind::Error);
    }

    /// A rename collision is actionable input feedback, not a completion
    /// notification. It must never require acknowledging a modal error.
    pub(super) fn rename_collision_notice(&mut self, target: &str) {
        let title = self.root_text("TITLE_ERROR", "Error");
        let detail = self
            .language_pack
            .text(
                "NDR.OP_RENAME_EXISTS",
                "The target name is already in use: {0}",
            )
            .replace("{0}", target);
        self.completion_toasts
            .push_at(title, detail, NoticeKind::Error, Instant::now());
        if let Some(notice) = self.completion_toasts.entries.last_mut() {
            notice.required = true;
        }
        self.egui_ctx.request_repaint();
    }

    #[cfg(test)]
    fn push_notice(&mut self, ko: &str, en: &str, detail: impl Into<String>, kind: NoticeKind) {
        let title = self.tr(ko, en).into_owned();
        self.push_operation_notice(title, detail, kind);
    }

    fn push_operation_notice(
        &mut self,
        title: String,
        detail: impl Into<String>,
        kind: NoticeKind,
    ) {
        if !self.settings.flag("ShowCompletionToast", true) {
            return;
        }
        self.completion_toasts
            .push_at(title, detail, kind, Instant::now());
        self.egui_ctx.request_repaint();
    }

    pub(super) fn completion_toasts_ui(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        self.completion_toasts.prune(now);
        if !self.settings.flag("ShowCompletionToast", true) {
            self.completion_toasts
                .entries
                .retain(|notice| notice.required);
        }
        let len = self.completion_toasts.entries.len();
        let mut dismiss = None;
        let mut next_repaint = Duration::from_secs(5);
        // Anchor above the function-key row and leave a little breathing
        // room. New notices stack upward using their actual painted height.
        let mut bottom = notice_layer::bottom(self.settings.flag("ShowFunctionBar", true))
            + self.audio_preview.toast_offset();
        let close = self.catalog("NDR.UI_AUDIO_CLOSE", "\u{b2eb}\u{ae30}", "Close");
        let enabled = !self.keyboard_blocked(ctx) && self.update_progress.is_none();
        for position in (0..len).rev() {
            let notice = &self.completion_toasts.entries[position];
            let elapsed = now.saturating_duration_since(notice.since);
            let opacity = alpha(elapsed).clamp(0.0, 1.0);
            if elapsed >= VISIBLE {
                next_repaint = next_repaint.min(Duration::from_millis(33));
            } else {
                next_repaint = next_repaint.min(VISIBLE - elapsed);
            }
            let status = match notice.kind {
                NoticeKind::Success => Status::Success,
                NoticeKind::Warning => Status::Warning,
                NoticeKind::Error => Status::Error,
            };
            let (height, action) = Layer {
                id: egui::Id::new(("ndr_completion_toast", position)),
                status,
                title: &notice.title,
                detail: &notice.detail,
                detail_tooltip: &notice.detail,
                open: None,
                close: &close,
                bottom,
                enabled,
                opacity,
                dismiss_on_body: true,
            }
            .show(ctx);
            if action == Some(Action::Close) {
                dismiss = Some(position);
            }
            bottom += height + notice_layer::GAP;
        }
        if let Some(index) = dismiss {
            self.completion_toasts.entries.remove(index);
            ctx.request_repaint();
        }
        if !self.completion_toasts.entries.is_empty() {
            ctx.request_repaint_after(next_repaint);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_stack_newest_at_bottom_and_bound_memory() {
        let now = Instant::now();
        let mut queue = Notices::default();
        for i in 0..9 {
            queue.push_at(format!("job {i}"), "done", NoticeKind::Success, now);
        }
        assert_eq!(queue.entries.len(), 5);
        assert_eq!(queue.entries[0].title, "job 4");
        assert_eq!(queue.entries[4].title, "job 8");
    }
    #[test]
    fn notices_expire_independently_oldest_first() {
        let now = Instant::now();
        let mut queue = Notices::default();
        queue.push_at("old", "finished", NoticeKind::Success, now);
        queue.push_at(
            "new",
            "finished",
            NoticeKind::Success,
            now + Duration::from_secs(2),
        );
        queue.prune(now + Duration::from_secs(5));
        assert_eq!(queue.entries.len(), 1);
        assert_eq!(queue.entries[0].title, "new");
        queue.prune(now + Duration::from_secs(7));
        assert!(queue.entries.is_empty());
        assert_eq!(alpha(VISIBLE + FADE), 0.0);
    }
    #[test]
    fn long_text_is_bounded_without_allocating_unbounded_items() {
        let mut queue = Notices::default();
        queue.push_at(
            "이".repeat(500),
            "x".repeat(1000),
            NoticeKind::Warning,
            Instant::now(),
        );
        assert_eq!(queue.entries[0].title.chars().count(), 64);
        assert_eq!(queue.entries[0].detail.chars().count(), 180);
    }
}

#[cfg(test)]
mod shared_layer_tests {
    use super::*;
    fn raw(events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(960.0, 720.0),
            )),
            events,
            ..Default::default()
        }
    }
    fn frame(app: &mut App, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
        ctx.run(raw(events), |ctx| {
            app.audio_preview_ui(ctx);
            app.completion_toasts_ui(ctx);
        })
    }
    fn click(app: &mut App, ctx: &egui::Context, at: egui::Pos2) {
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
    fn notification_icons_dismiss_only_target_and_match_playback_geometry() {
        let (root, ctx, mut app) =
            super::super::tools_tests::fixture("shared-notice-controls", "en");
        let audio = root.join("left/sample.mp3");
        std::fs::write(&audio, b"fixture").unwrap();
        app.settings.set_flag("ShowCompletionToast", true);
        app.settings.set_flag("ShowFunctionBar", true);
        app.start_audio_preview(audio.clone());
        let now = Instant::now();
        app.completion_toasts
            .push_at("Copied", "4 files", NoticeKind::Success, now);
        app.completion_toasts.push_at(
            "Warning",
            "A long path with Unicode: \u{d55c}\u{ae00}/".repeat(10),
            NoticeKind::Warning,
            now,
        );
        app.completion_toasts
            .push_at("Error", "Could not open file", NoticeKind::Error, now);
        let preview_id = egui::Id::new("ndr-wave-preview");
        let id = |n: usize| egui::Id::new(("ndr_completion_toast", n));
        for _ in 0..4 {
            let _ = frame(&mut app, &ctx, vec![]);
        }
        let preview = ctx.memory(|m| m.area_rect(preview_id)).unwrap();
        let rects = (0..3)
            .map(|i| ctx.memory(|m| m.area_rect(id(i))).unwrap())
            .collect::<Vec<_>>();
        let playback_x = ctx
            .read_response(Action::Close.id(preview_id))
            .unwrap()
            .rect;
        for (i, rect) in rects.iter().enumerate() {
            assert!(
                (rect.width() - preview.width()).abs() <= 1.0,
                "{rect:?} {preview:?}"
            );
            assert!(
                (rect.height() - preview.height()).abs() <= 1.0,
                "{rect:?} {preview:?}"
            );
            assert!((rect.right() - preview.right()).abs() <= 1.0);
            let close = ctx.read_response(Action::Close.id(id(i))).unwrap().rect;
            assert!(
                (close.center().x - playback_x.center().x).abs() <= 1.0
                    && rect.contains_rect(close)
            );
            assert_eq!(close.size(), egui::vec2(24.0, 24.0));
            assert!(ctx.read_response(Action::Open.id(id(i))).is_none());
        }
        let close = ctx
            .read_response(Action::Close.id(id(1)))
            .unwrap()
            .rect
            .center();
        click(&mut app, &ctx, close);
        assert_eq!(
            app.completion_toasts
                .entries
                .iter()
                .map(|n| n.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Copied", "Error"]
        );
        assert_eq!(app.audio_preview.path(), Some(audio.as_path()));
        for _ in 0..4 {
            let _ = frame(&mut app, &ctx, vec![]);
        }
        let r = ctx.memory(|m| m.area_rect(id(1))).unwrap();
        click(&mut app, &ctx, r.left_bottom() + egui::vec2(5.0, -5.0));
        assert_eq!(
            app.completion_toasts.entries.len(),
            1,
            "body click still dismisses the notice"
        );
        assert_eq!(app.audio_preview.path(), Some(audio.as_path()));
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }
}
