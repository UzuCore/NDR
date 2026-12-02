//! Animated loading indicator with a bounded animation cadence. egui's
//! default Spinner requests an immediate repaint on every paint; an
//! offscreen or unthrottled renderer can draw hundreds of frames/second
//! while a large directory is still being read. Worker results continue
//! to request immediate repaint independently of this animation.
use super::egui;
use std::time::Duration;

pub(super) fn paint(ui: &egui::Ui, rect: egui::Rect) {
    if !ui.is_rect_visible(rect) {
        return;
    }
    ui.ctx().request_repaint_after(Duration::from_millis(33));
    let radius = (rect.height().min(rect.width()) / 2.0 - 2.0).max(0.0);
    let n = (radius.round() as usize).clamp(8, 128);
    let time = ui.input(|i| i.time);
    let start = time * std::f64::consts::TAU;
    let sweep = 240f64.to_radians() * time.sin();
    let points = (0..n)
        .map(|i| {
            let angle = start + sweep * i as f64 / n as f64;
            let (sin, cos) = angle.sin_cos();
            rect.center() + radius * egui::vec2(cos as f32, sin as f32)
        })
        .collect();
    ui.painter().add(egui::Shape::line(
        points,
        egui::Stroke::new(3.0_f32, ui.visuals().strong_text_color()),
    ));
}

pub(super) fn show(ui: &mut egui::Ui) {
    let size = ui.spacing().interact_size.y;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::new(egui::WidgetType::ProgressIndicator));
    paint(ui, rect);
}
