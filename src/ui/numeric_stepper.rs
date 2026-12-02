//! Shared capsule geometry and painting for the original egui forms.
//! Preferences and other forms share the same connected geometry.
use eframe::egui;

pub(super) struct CapsuleParts {
    pub minus: egui::Rect,
    pub field: egui::Rect,
    pub plus: egui::Rect,
    whole: egui::Rect,
}

impl CapsuleParts {
    pub(super) fn new(rect: egui::Rect) -> Self {
        let end = (rect.height() * 0.92).min(rect.width() * 0.23);
        Self {
            whole: rect,
            minus: egui::Rect::from_min_max(rect.min, egui::pos2(rect.left() + end, rect.bottom())),
            field: egui::Rect::from_min_max(
                egui::pos2(rect.left() + end, rect.top()),
                egui::pos2(rect.right() - end, rect.bottom()),
            ),
            plus: egui::Rect::from_min_max(egui::pos2(rect.right() - end, rect.top()), rect.max),
        }
    }

    pub(super) fn paint(&self, ui: &egui::Ui, focused: bool) {
        let v = ui.visuals();
        let painter = ui.painter_at(self.whole);
        let radius = self.whole.height() / 2.0;
        let outline = v.widgets.inactive.bg_stroke;
        painter.rect_filled(self.whole, radius, v.widgets.inactive.bg_fill);
        // Paint the central segment and both seams from the very same bounds.
        // The dividers run all the way to the outer stroke, with no inset gap.
        let ppp = painter.pixels_per_point();
        let snap = |n: f32| (n * ppp).round() / ppp;
        let inner = egui::Rect::from_min_max(
            egui::pos2(snap(self.field.left()), self.whole.top() + 1.0),
            egui::pos2(snap(self.field.right()), self.whole.bottom() - 1.0),
        );
        painter.rect_filled(inner, 0.0, v.extreme_bg_color);
        let seam_width = (outline.width * ppp).round().max(1.0) / ppp;
        for x in [inner.left(), inner.right() - seam_width] {
            painter.rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(x, inner.top()),
                    egui::vec2(seam_width, inner.height()),
                ),
                0.0,
                outline.color,
            );
        }
        painter.rect_stroke(
            self.whole,
            radius,
            if focused { v.selection.stroke } else { outline },
            egui::StrokeKind::Inside,
        );
    }

    pub(super) fn button(
        &self,
        ui: &mut egui::Ui,
        increment: bool,
        enabled: bool,
    ) -> egui::Response {
        let mut rect = if increment { self.plus } else { self.minus };
        // Preserve the existing hit region and rounded outside edge, but keep
        // the inside edge square and flush with its adjoining field.
        rect.min.y += 1.0;
        rect.max.y -= 1.0;
        if increment {
            rect.max.x -= 1.0;
        } else {
            rect.min.x += 1.0;
        }
        let radius = (rect.height() / 2.0).round() as u8;
        let corners = if increment {
            egui::CornerRadius {
                nw: 0,
                sw: 0,
                ne: radius,
                se: radius,
            }
        } else {
            egui::CornerRadius {
                nw: radius,
                sw: radius,
                ne: 0,
                se: 0,
            }
        };
        ui.scope(|ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(rect));
            ui.spacing_mut().button_padding = egui::Vec2::ZERO;
            ui.spacing_mut().interact_size = egui::Vec2::ZERO;
            ui.visuals_mut().widgets.hovered.expansion = 0.0;
            ui.visuals_mut().widgets.active.expansion = 0.0;
            ui.add_enabled_ui(enabled, |ui| {
                ui.put(
                    rect,
                    egui::Button::new(
                        egui::RichText::new(if increment { "+" } else { "−" }).size(14.0),
                    )
                    .frame_when_inactive(false)
                    .stroke(egui::Stroke::NONE)
                    .corner_radius(corners),
                )
            })
            .inner
        })
        .inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connected_capsule_segments_cover_the_original_bounds() {
        for size in [
            egui::vec2(56.0, 24.0),
            egui::vec2(125.0, 32.0),
            egui::vec2(145.0, 21.0),
        ] {
            let rect = egui::Rect::from_min_size(egui::pos2(8.0, 10.0), size);
            let p = CapsuleParts::new(rect);
            assert_eq!(p.minus.left(), rect.left());
            assert_eq!(p.plus.right(), rect.right());
            assert_eq!(p.minus.right(), p.field.left());
            assert_eq!(p.field.right(), p.plus.left());
            assert!((p.minus.width() - p.plus.width()).abs() < 0.001);
            assert!(p.field.width() >= size.x * 0.5);
            assert_eq!(p.field.height(), size.y);
        }
    }
}
