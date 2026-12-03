//! One slim C-style progress widget for every NDR task.
use super::egui;
use egui::Color32;

/// No denominator means no exact fraction. Stale totals are not completion.
pub(super) fn ratio(done: u64, total: u64) -> Option<f32> {
    (total > 0 && done <= total).then(|| (done as f64 / total as f64) as f32)
}

/// Retain the last measured position on a shrinking/stale denominator.
/// Reset the caller's state only when a new logical operation starts.
pub(super) fn advance(previous: f32, candidate: Option<f32>, complete: bool) -> f32 {
    if complete {
        return 1.0;
    }
    let previous = if previous.is_finite() {
        previous.clamp(0.0, 1.0)
    } else {
        0.0
    };
    previous.max(
        candidate
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
            .clamp(0.0, 0.999),
    )
}

/// The slim C-style track is centered in the existing control slot.
fn progress_track(rect: egui::Rect) -> egui::Rect {
    let height = rect.height().min(9.0);
    egui::Rect::from_center_size(rect.center(), egui::vec2(rect.width(), height))
}

fn progress_accent(visuals: &egui::Visuals) -> Color32 {
    let base = visuals.selection.stroke.color;
    // Keep the skin's hue, but lift the accent above the normal selection color.
    base.lerp_to_gamma(Color32::WHITE, if visuals.dark_mode { 0.26 } else { 0.10 })
}

/// A small bounded gradient mesh adds the glass-like surface and bright
/// leading edge without extra textures or a stationary zero-width dot.
fn progress_gloss(painter: &egui::Painter, fill: egui::Rect, accent: Color32) {
    let inner = fill.shrink(1.25);
    if inner.width() < 1.0 || inner.height() < 1.0 {
        return;
    }
    let xs = [
        inner.left(),
        (inner.right() - 14.0).max(inner.left()),
        inner.right(),
    ];
    let ys = [inner.top(), inner.center().y, inner.bottom()];
    let mut mesh = egui::epaint::Mesh::default();
    for (row, y) in ys.into_iter().enumerate() {
        let color = match row {
            0 => accent.lerp_to_gamma(Color32::WHITE, 0.38),
            1 => accent,
            _ => accent.gamma_multiply(0.85),
        };
        for (col, x) in xs.into_iter().enumerate() {
            let color = if col == 2 {
                color.lerp_to_gamma(Color32::WHITE, 0.56)
            } else {
                color
            };
            mesh.colored_vertex(egui::pos2(x, y), color);
        }
    }
    for row in 0..2 {
        for col in 0..2 {
            let i = row * 3 + col;
            mesh.add_triangle(i, i + 1, i + 3);
            mesh.add_triangle(i + 1, i + 4, i + 3);
        }
    }
    painter.add(egui::Shape::mesh(mesh));
}

/// Draw the shared C-style track. Unknown work is an empty track, not
/// an endlessly travelling segment. Labels live outside the slim bar.
pub(super) fn bar(fraction: Option<f32>, height: f32) -> impl egui::Widget {
    move |ui: &mut egui::Ui| {
        let fraction = fraction
            .filter(|n| n.is_finite())
            .map(|n| n.clamp(0.0, 1.0));
        let width = ui.available_size_before_wrap().x.max(1.0);
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
        response.widget_info(|| {
            let mut info = egui::WidgetInfo::new(egui::WidgetType::ProgressIndicator);
            info.value = fraction.map(|n| (n as f64 * 100.0).floor());
            info
        });
        if ui.is_rect_visible(rect) {
            let visuals = ui.visuals();
            let painter = ui.painter().with_clip_rect(rect);
            let rect = progress_track(rect);
            let radius = |r: egui::Rect| (r.height().min(r.width()) / 2.0).clamp(0.0, 3.0);
            painter.rect_filled(rect, radius(rect), visuals.extreme_bg_color);
            painter.rect_stroke(
                rect,
                radius(rect),
                egui::Stroke::new(
                    0.7_f32,
                    visuals
                        .widgets
                        .noninteractive
                        .bg_stroke
                        .color
                        .gamma_multiply(0.6),
                ),
                egui::StrokeKind::Inside,
            );
            let fill = match fraction {
                Some(n) if n > 0.0 => Some(egui::Rect::from_min_size(
                    rect.min,
                    egui::vec2(rect.width() * n, rect.height()),
                )),
                _ => None,
            };
            if let Some(fill) = fill.filter(|r| r.is_positive()) {
                let accent = progress_accent(visuals);
                painter.rect_filled(fill, radius(fill), accent);
                progress_gloss(&painter, fill, accent);
            }
        }
        response
    }
}

#[test]
fn common_progress_bar_paints_only_measured_fill() {
    // Verify the actual painted shapes, including zero and unknown totals.
    fn collect(shape: &egui::Shape, color: egui::Color32, rects: &mut Vec<egui::Rect>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect(shape, color, rects);
                }
            }
            egui::Shape::Rect(r) if r.fill == color => rects.push(r.rect),
            _ => {}
        }
    }
    let base = egui::Color32::from_rgb(19, 181, 107);
    let track = egui::Color32::from_rgb(71, 82, 93);
    let mut visuals = egui::Visuals::dark();
    visuals.selection.bg_fill = base;
    visuals.selection.stroke.color = base;
    let accent = progress_accent(&visuals);
    for fraction in [None, Some(0.0), Some(0.01), Some(0.5), Some(1.0)] {
        let ctx = egui::Context::default();
        ctx.set_visuals(visuals.clone());
        let mut bar_rect = egui::Rect::NOTHING;
        let output = ctx.run(
            egui::RawInput {
                time: Some(0.8),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 160.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.visuals_mut().selection.bg_fill = base;
                    ui.visuals_mut().selection.stroke.color = base;
                    ui.visuals_mut().extreme_bg_color = track;
                    bar_rect = ui.add_sized([320.0, 14.0], bar(fraction, 14.0)).rect;
                });
            },
        );
        let bar_rect = progress_track(bar_rect);
        let mut fills = vec![];
        let mut tracks = vec![];
        for shape in &output.shapes {
            collect(&shape.shape, accent, &mut fills);
            collect(&shape.shape, track, &mut tracks);
        }
        assert_eq!(
            tracks,
            vec![bar_rect],
            "exactly one background: {fraction:?}"
        );
        match fraction {
            None | Some(0.0) => assert!(fills.is_empty(), "unknown or zero must be empty"),
            Some(n) => {
                assert_eq!(fills.len(), 1);
                assert_eq!(fills[0].left(), bar_rect.left());
                assert!((fills[0].width() - bar_rect.width() * n).abs() < 0.01);
            }
        }
    }
}

#[test]
fn progress_state_is_monotonic_until_completion() {
    assert_eq!(ratio(0, 0), None);
    assert_eq!(ratio(12, 10), None);
    assert_eq!(ratio(25, 100), Some(0.25));
    let p = advance(0.0, ratio(25, 100), false);
    assert_eq!(advance(p, None, false), p);
    assert_eq!(advance(p, ratio(25, 200), false), p);
    assert_eq!(advance(p, Some(f32::NAN), false), p);
    assert!(advance(p, Some(1.0), false) < 1.0);
    assert_eq!(advance(p, None, true), 1.0);
}

#[test]
fn all_task_progress_uses_the_shared_painter() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui");
    // All immediate UI modules, including newly added ones, must use the
    // common painter. Spinners and disk-usage charts are not progress bars.
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|s| s.to_str()) != Some("rs")
            || path.file_name().and_then(|s| s.to_str()) == Some("progress_bar.rs")
        {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        assert!(
            !source.contains(concat!("Progress", "Bar::new")),
            "{path:?} bypasses the progress painter"
        );
        assert!(
            !source.contains(concat!("indeterminate_", "segment")),
            "{path:?} reintroduces looping progress"
        );
    }
}
