//! Shared compact in-window notification layer, used by playback and task notices.
use super::*;

pub(super) const GAP: f32 = 9.0;
const MIN_WIDTH: f32 = 274.0;
const MAX_WIDTH: f32 = 420.0;

pub(super) fn bottom(function_bar: bool) -> f32 {
    27.0 + if function_bar { 20.0 } else { 0.0 }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Open,
    Close,
}
impl Action {
    pub(super) fn id(self, layer: egui::Id) -> egui::Id {
        layer.with(match self {
            Self::Open => "open",
            Self::Close => "close",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Status {
    Playing,
    Success,
    Warning,
    Error,
}

impl Status {
    fn color(self, visuals: &egui::Visuals) -> Color32 {
        match (self, visuals.dark_mode) {
            (Self::Playing, _) => visuals.selection.stroke.color,
            (Self::Success, true) => Color32::from_rgb(75, 190, 128),
            (Self::Success, false) => Color32::from_rgb(22, 128, 70),
            (Self::Warning, true) => Color32::from_rgb(240, 181, 76),
            (Self::Warning, false) => Color32::from_rgb(163, 101, 8),
            (Self::Error, true) => Color32::from_rgb(231, 100, 100),
            (Self::Error, false) => Color32::from_rgb(185, 46, 46),
        }
    }
    fn paint(self, ui: &mut egui::Ui) {
        let (r, _) = ui.allocate_exact_size(egui::vec2(12.0, 16.0), egui::Sense::hover());
        let color = self.color(ui.visuals());
        let stroke = egui::Stroke::new(1.7_f32, color);
        let point = |x, y| r.center() + egui::vec2(x, y);
        let painter = ui.painter();
        match self {
            Self::Playing => painter.add(egui::Shape::convex_polygon(
                vec![
                    r.left_top() + egui::vec2(2.0, 3.0),
                    r.left_bottom() + egui::vec2(2.0, -3.0),
                    r.right_center(),
                ],
                color,
                egui::Stroke::NONE,
            )),
            Self::Success => painter.add(egui::Shape::line(
                vec![point(-5.0, 0.0), point(-1.5, 3.5), point(5.0, -4.0)],
                stroke,
            )),
            Self::Warning => painter.line_segment([point(0.0, -5.0), point(0.0, 1.0)], stroke),
            Self::Error => painter.line_segment([point(-4.5, -4.5), point(4.5, 4.5)], stroke),
        };
        match self {
            Self::Warning => {
                painter.circle_filled(point(0.0, 4.7), 1.1, color);
            }
            Self::Error => {
                painter.line_segment([point(4.5, -4.5), point(-4.5, 4.5)], stroke);
            }
            _ => {}
        }
    }
}

pub(super) struct Layer<'a> {
    pub id: egui::Id,
    pub status: Status,
    pub title: &'a str,
    pub detail: &'a str,
    pub detail_tooltip: &'a str,
    pub open: Option<&'a str>,
    pub close: &'a str,
    pub bottom: f32,
    pub enabled: bool,
    pub opacity: f32,
    pub dismiss_on_body: bool,
}

/// Vector icon, no button frame/fill. A full 24px hit target and localized
/// tooltip/accessibility label remain, regardless of visible glyph size.
fn icon_button(
    ui: &mut egui::Ui,
    id: egui::Id,
    action: Action,
    label: &str,
    enabled: bool,
) -> bool {
    ui.add_enabled_ui(enabled, |ui| {
        let (_, rect) = ui.allocate_space(egui::vec2(24.0, 24.0));
        let response = ui.interact(rect, action.id(id), egui::Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, response.enabled(), label)
        });
        let stroke = egui::Stroke::new(1.6_f32, ui.style().interact(&response).fg_stroke.color);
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

impl Layer<'_> {
    /// Both notices share the exact same frame, type scale, status glyph
    /// footprint, button hit targets and right-bottom alignment.
    pub(super) fn show(self, ctx: &egui::Context) -> (f32, Option<Action>) {
        let font = egui::FontId::proportional(13.0);
        let label_width = ctx.fonts_mut(|f| {
            f.layout_no_wrap(self.title.to_owned(), font.clone(), Color32::WHITE)
                .size()
                .x
        });
        let action_width = if self.open.is_some() { 54.0 } else { 24.0 };
        let available = (ctx.content_rect().width() - 30.0).max(80.0);
        // The normal notice has the same 274pt width as the audio layer.
        // Keep long localized task titles compact rather than making a wide banner.
        let width = if self.status == Status::Playing {
            (label_width + action_width + 48.0)
                .max(MIN_WIDTH)
                .min(MAX_WIDTH)
        } else {
            MIN_WIDTH
        }
        .min(available);
        super::keep_opaque(ctx, self.id);
        let response = egui::Area::new(self.id)
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-15.0, -self.bottom))
            .interactable(self.enabled)
            .movable(false)
            .show(ctx, |ui| {
                ui.multiply_opacity(self.opacity.clamp(0.0, 1.0));
                let mut action = None;
                let body = egui::Frame::popup(ui.style())
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        let inner_width = (width - 20.0).max(1.0);
                        ui.set_width(inner_width);
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 3.0);
                        // Reserve the controls before laying out text, so even a long
                        // path or localized title cannot push the close icon out.
                        ui.horizontal(|ui| {
                            let text_width = (inner_width - action_width - 6.0).max(1.0);
                            ui.allocate_ui_with_layout(
                                egui::vec2(text_width, 24.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.set_width(text_width);
                                    self.status.paint(ui);
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(self.title)
                                                .font(font.clone())
                                                .strong(),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(self.title);
                                },
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if icon_button(
                                        ui,
                                        self.id,
                                        Action::Close,
                                        self.close,
                                        self.enabled,
                                    ) {
                                        action = Some(Action::Close);
                                    }
                                    if let Some(open) = self.open {
                                        if icon_button(
                                            ui,
                                            self.id,
                                            Action::Open,
                                            open,
                                            self.enabled,
                                        ) {
                                            action = Some(Action::Open);
                                        }
                                    }
                                },
                            );
                        });
                        if !self.detail.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(self.detail)
                                        .font(egui::FontId::proportional(12.0))
                                        .weak(),
                                )
                                .truncate(),
                            )
                            .on_hover_text(self.detail_tooltip);
                        }
                    });
                // Keep the previous click-to-dismiss behaviour for task notices,
                // but playback is stopped only via its actual controls.
                if self.dismiss_on_body
                    && self.enabled
                    && action.is_none()
                    && body.response.interact(egui::Sense::click()).clicked()
                {
                    action = Some(Action::Close);
                }
                action
            });
        (response.response.rect.height(), response.inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_frame(ctx: &egui::Context, status: Status, opacity: f32) -> egui::epaint::RectShape {
        let id = egui::Id::new("notice-theme-test");
        let mut output = None;
        // Advance synthetic time beyond egui's built-in Area fade-in so
        // the sampled frame reflects only the notification's own opacity.
        let start = ctx.input(|i| i.time);
        for step in 1..=5 {
            output = Some(ctx.run(
                egui::RawInput {
                    time: Some(start + f64::from(step) * 0.25),
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(960.0, 720.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    Layer {
                        id,
                        status,
                        title: "Status",
                        detail: "sample.txt",
                        detail_tooltip: "sample.txt",
                        open: (status == Status::Playing).then_some("Open"),
                        close: "Close",
                        bottom: 47.0,
                        enabled: true,
                        opacity,
                        dismiss_on_body: false,
                    }
                    .show(ctx);
                },
            ));
        }
        fn find(shape: &egui::Shape) -> Option<egui::epaint::RectShape> {
            match shape {
                egui::Shape::Rect(r)
                    if r.rect.width() >= 250.0
                        && r.rect.height() >= 36.0
                        && r.corner_radius == egui::CornerRadius::same(6)
                        && r.stroke.width > 0.0 =>
                {
                    Some(r.clone())
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(find),
                _ => None,
            }
        }
        output
            .unwrap()
            .shapes
            .iter()
            .find_map(|shape| find(&shape.shape))
            .expect("shared popup frame")
    }

    #[test]
    fn shared_notification_frame_uses_theme_and_fades_without_changing_geometry() {
        let ctx = egui::Context::default();
        for visuals in [egui::Visuals::dark(), egui::Visuals::light()] {
            ctx.set_visuals(visuals);
            let playback = render_frame(&ctx, Status::Playing, 1.0);
            assert_eq!(playback.fill, egui::Frame::popup(&ctx.style()).fill);
            for kind in [Status::Success, Status::Warning, Status::Error] {
                let notice = render_frame(&ctx, kind, 1.0);
                assert_eq!(notice.fill, playback.fill);
                assert_eq!(notice.stroke, playback.stroke);
                assert_eq!(notice.corner_radius, playback.corner_radius);
                assert_eq!(notice.rect.size(), playback.rect.size());
                let faded = render_frame(&ctx, kind, 0.5);
                assert!(faded.fill.a() < notice.fill.a());
                assert_eq!(faded.rect.size(), notice.rect.size());
            }
        }
    }
}
