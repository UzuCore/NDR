//! Shared Fluent-style controls for internal NDR forms.
use eframe::egui;
const OPTION_SIZE: f32 = 16.0;
pub(super) fn mix(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    super::skin_pane::mix_color(b, a, t)
}

pub(super) fn ink(ui: &egui::Ui) -> egui::Color32 {
    ui.visuals().text_color()
}
pub(super) fn accent(ui: &egui::Ui) -> egui::Color32 {
    ui.visuals().selection.stroke.color
}
pub(super) fn outline(ui: &egui::Ui) -> egui::Color32 {
    ui.visuals().widgets.noninteractive.bg_stroke.color
}
pub(super) fn panel(ui: &egui::Ui) -> egui::Color32 {
    ui.visuals().window_fill()
}
pub(super) fn muted_ink(ui: &egui::Ui) -> egui::Color32 {
    if ui.is_enabled() {
        ink(ui)
    } else {
        mix(panel(ui), ink(ui), 0.48)
    }
}
pub(super) fn contrast_ink(fill: egui::Color32) -> egui::Color32 {
    // Choose the more readable of dark ink and white for every skin accent.
    fn linear(c: u8) -> f32 {
        let x = c as f32 / 255.0;
        if x <= 0.04045 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    }
    let l = 0.2126 * linear(fill.r()) + 0.7152 * linear(fill.g()) + 0.0722 * linear(fill.b());
    if l > 0.179 {
        egui::Color32::from_gray(12)
    } else {
        egui::Color32::WHITE
    }
}
pub(super) fn option(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    title: &str,
    checked: bool,
    radio: bool,
    id: egui::Id,
) -> egui::Response {
    let r = ui.interact(rect, id, egui::Sense::click());
    paint_option(
        ui,
        rect,
        r,
        title,
        egui::WidgetText::from(egui::RichText::new(title).color(muted_ink(ui))),
        checked,
        radio,
        false,
    )
}

/// Fixed-position original forms keep their auto ID, mnemonics and layout
/// registration; the indicator and baseline are shared with Preferences.
pub(super) fn mnemonic_option(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    caption: &str,
    checked: bool,
    radio: bool,
) -> (egui::Response, Option<char>) {
    let title = ndr::msgbox::display_caption(caption).0;
    let (job, access) =
        super::original_dialogs::access_job_colored(ui, caption, Some(muted_ink(ui)));
    let response = ui.allocate_rect(rect, egui::Sense::click());
    (
        paint_option(
            ui,
            rect,
            response,
            &title,
            egui::WidgetText::from(job),
            checked,
            radio,
            false,
        ),
        access,
    )
}

fn paint_option(
    ui: &egui::Ui,
    rect: egui::Rect,
    r: egui::Response,
    title: &str,
    text: egui::WidgetText,
    checked: bool,
    radio: bool,
    wrap: bool,
) -> egui::Response {
    let kind = if radio {
        egui::WidgetType::RadioButton
    } else {
        egui::WidgetType::Checkbox
    };
    r.widget_info(|| egui::WidgetInfo::selected(kind, ui.is_enabled(), checked, title));
    super::dialog_focus::option(&r);
    let a = accent(ui);
    let fg = muted_ink(ui);
    let enabled = ui.is_enabled();
    if enabled && r.hovered() {
        ui.painter().rect_filled(rect, 3, mix(panel(ui), a, 0.07));
    }
    if enabled && r.has_focus() {
        ui.painter().rect_stroke(
            rect,
            3,
            egui::Stroke::new(1.0_f32, a),
            egui::StrokeKind::Inside,
        );
    }
    let size = OPTION_SIZE.min((rect.height() - 1.0).max(1.0));
    let icon = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 9.0, rect.center().y),
        egui::Vec2::splat(size),
    );
    let border = if checked && enabled { a } else { outline(ui) };
    let border = if enabled {
        border
    } else {
        mix(panel(ui), border, 0.55)
    };
    if radio {
        ui.painter().circle_stroke(
            icon.center(),
            (size - 1.0) * 0.5,
            egui::Stroke::new(1.0_f32, border),
        );
        if checked {
            ui.painter()
                .circle_filled(icon.center(), size * 0.25, if enabled { a } else { fg });
        }
    } else {
        let fill = if checked {
            if enabled { a } else { mix(panel(ui), a, 0.4) }
        } else {
            panel(ui)
        };
        ui.painter().rect(
            icon,
            3,
            fill,
            egui::Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        if checked {
            let c = icon.center();
            ui.painter().add(egui::Shape::line(
                vec![
                    c + egui::vec2(-4.0, 0.0),
                    c + egui::vec2(-1.0, 3.2),
                    c + egui::vec2(4.5, -4.2),
                ],
                egui::Stroke::new(1.6_f32, contrast_ink(fill)),
            ));
        }
    }
    let label_rect = egui::Rect::from_min_max(
        egui::pos2((rect.left() + 24.0).min(rect.right()), rect.top()),
        rect.max,
    );
    // Some localized glyphs have a negative left bearing. Give wrapped
    // captions explicit ink margins so those pixels stay inside the slot.
    let pad = if wrap { 3.0 } else { 0.0 };
    let galley = text.into_galley(
        ui,
        Some(if wrap {
            egui::TextWrapMode::Wrap
        } else {
            egui::TextWrapMode::Truncate
        }),
        (label_rect.width() - 2.0 * pad).max(1.0),
        egui::TextStyle::Body,
    );
    ui.painter_at(label_rect).galley(
        egui::pos2(
            label_rect.left() + pad,
            label_rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        fg,
    );
    if r.gained_focus() {
        r.scroll_to_me(None);
    }
    r.on_hover_text(title)
}

/// The accepted Preferences palette is also the source of every form's
/// widget appearance. Fixed legacy dialogs keep their compact slot sizes;
/// Preferences retains its larger layout and dedicated text sizing.
pub(super) fn apply_style(ui: &mut egui::Ui, preferences: bool) {
    let style = ui.style_mut();
    if preferences {
        for font in style.text_styles.values_mut() {
            font.size = 12.0;
        }
        style.wrap_mode = Some(egui::TextWrapMode::Truncate);
        style.spacing.item_spacing = egui::vec2(5.0, 5.0);
    }
    style.spacing.interact_size.y = if preferences { 24.0 } else { 21.0 };
    style.spacing.button_padding = egui::vec2(8.0, if preferences { 3.0 } else { 2.0 });
    style.spacing.icon_width = 16.0;
    style.spacing.icon_width_inner = 10.0;
    style.spacing.icon_spacing = 7.0;
    style.spacing.slider_rail_height = 4.0;
    let colors = &mut style.visuals;
    colors.handle_shape = egui::style::HandleShape::Circle;
    let ink = colors.text_color();
    let panel = colors.window_fill();
    let accent = colors.selection.stroke.color;
    let border = colors.widgets.noninteractive.bg_stroke.color;
    let button_fill = mix(panel, ink, if colors.dark_mode { 0.055 } else { 0.025 });
    for (w, fill, stroke) in [
        (&mut colors.widgets.inactive, button_fill, border),
        (
            &mut colors.widgets.hovered,
            mix(button_fill, accent, 0.08),
            border,
        ),
        (
            &mut colors.widgets.active,
            mix(button_fill, accent, 0.15),
            accent,
        ),
        (
            &mut colors.widgets.open,
            mix(button_fill, accent, 0.10),
            accent,
        ),
    ] {
        w.corner_radius = egui::CornerRadius::same(4);
        w.expansion = 0.0;
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = egui::Stroke::new(1.0_f32, stroke);
    }
}
/// Shared single-line editor, preserving the caller's ID, password mode,
/// width, character limit and focus behavior.
pub(super) fn text_edit(text: &mut dyn egui::TextBuffer) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text)
        .margin(egui::Margin::symmetric(8, 2))
        .vertical_align(egui::Align::Center)
}
/// Flow-layout forms use the very same indicator painter as fixed forms.
pub(super) fn checkbox(
    ui: &mut egui::Ui,
    value: &mut bool,
    title: impl AsRef<str>,
) -> egui::Response {
    let (id, rect) = ui.allocate_space(egui::vec2(
        ui.available_width(),
        ui.spacing().interact_size.y,
    ));
    let mut response = option(ui, rect, title.as_ref(), *value, false, id);
    if response.clicked() {
        *value = !*value;
        response.mark_changed();
    }
    response
}
pub(super) fn radio_value<T: PartialEq>(
    ui: &mut egui::Ui,
    value: &mut T,
    choice: T,
    title: impl AsRef<str>,
) -> egui::Response {
    let (id, rect) = ui.allocate_space(egui::vec2(
        ui.available_width(),
        ui.spacing().interact_size.y,
    ));
    let mut response = option(ui, rect, title.as_ref(), *value == choice, true, id);
    if response.clicked() && *value != choice {
        *value = choice;
        response.mark_changed();
    }
    response
}

/// Shared measurement uses the active UI font and DPI, not character
/// counts or a language-specific guess. Long unbroken words may wrap.
pub(super) fn measured_text(
    ui: &egui::Ui,
    text: &str,
    width: f32,
    font: egui::FontId,
) -> egui::Vec2 {
    let mut job =
        egui::text::LayoutJob::simple(text.to_owned(), font, egui::Color32::WHITE, width.max(1.0));
    job.wrap.break_anywhere = true;
    ui.fonts_mut(|f| f.layout_job(job).size())
}
pub(super) fn text_width(ui: &egui::Ui, text: &str) -> f32 {
    ui.fonts_mut(|f| {
        f.layout_no_wrap(
            text.to_owned(),
            egui::TextStyle::Body.resolve(ui.style()),
            egui::Color32::WHITE,
        )
        .size()
        .x
    })
}
pub(super) fn wrap_height(ui: &egui::Ui, text: &str, width: f32) -> f32 {
    measured_text(ui, text, width, egui::TextStyle::Body.resolve(ui.style()))
        .y
        .ceil()
}
pub(super) fn wrapped_job(
    ui: &egui::Ui,
    text: &str,
    width: f32,
    color: egui::Color32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::simple(
        text.to_owned(),
        egui::TextStyle::Body.resolve(ui.style()),
        color,
        width.max(1.0),
    );
    job.wrap.break_anywhere = true;
    job
}
/// Pack natural-width buttons into as many rows as needed. The last row
/// is not stretched and every slot is inside the supplied content width.
pub(super) fn flow_buttons(
    ui: &egui::Ui,
    labels: &[String],
    width: f32,
    min_width: f32,
    min_height: f32,
    gap: f32,
) -> (Vec<egui::Rect>, f32) {
    let pad = 2.0 * ui.spacing().button_padding.x + 4.0;
    flow_slots(
        ui,
        labels,
        width,
        min_width,
        min_height,
        gap,
        pad,
        2.0 * ui.spacing().button_padding.y + 4.0,
    )
}
pub(super) fn flow_options(ui: &egui::Ui, labels: &[String], width: f32) -> (Vec<egui::Rect>, f32) {
    flow_slots(ui, labels, width, 56.0, 22.0, 4.0, 34.0, 4.0)
}
fn flow_slots(
    ui: &egui::Ui,
    labels: &[String],
    width: f32,
    min_width: f32,
    min_height: f32,
    gap: f32,
    pad: f32,
    vertical_pad: f32,
) -> (Vec<egui::Rect>, f32) {
    let width = width.max(1.0);
    let mut out = Vec::with_capacity(labels.len());
    let mut x = 0.0;
    let mut y = 0.0;
    let mut row_height = 0.0;
    let mut start = 0;
    for text in labels {
        let w = (text_width(ui, text) + pad)
            .max(min_width)
            .min(width)
            .ceil()
            .min(width);
        let h = (wrap_height(ui, text, w - pad) + vertical_pad).max(min_height);
        if x > 0.0 && x + w > width + 0.01 {
            for r in &mut out[start..] {
                let r: &mut egui::Rect = r;
                r.max.y = r.min.y + row_height;
            }
            y += row_height + gap;
            x = 0.0;
            row_height = 0.0;
            start = out.len();
        }
        out.push(egui::Rect::from_min_size(
            egui::pos2(x, y),
            egui::vec2(w, h),
        ));
        x += w + gap;
        row_height = row_height.max(h);
    }
    for r in &mut out[start..] {
        r.max.y = r.min.y + row_height;
    }
    (out, y + row_height)
}
pub(super) fn wrapped_option(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    title: &str,
    checked: bool,
    radio: bool,
    id: egui::Id,
) -> egui::Response {
    let r = ui.interact(rect, id, egui::Sense::click());
    let job = wrapped_job(ui, title, (rect.width() - 30.0).max(1.0), muted_ink(ui));
    paint_option(
        ui,
        rect,
        r,
        title,
        egui::WidgetText::from(job),
        checked,
        radio,
        true,
    )
}

pub(super) fn wrapped_mnemonic_option(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    caption: &str,
    checked: bool,
    radio: bool,
) -> bool {
    let title = ndr::msgbox::display_caption(caption).0;
    let (mut job, access) =
        super::original_dialogs::access_job_colored(ui, caption, Some(muted_ink(ui)));
    job.wrap.max_width = (rect.width() - 30.0).max(1.0);
    job.wrap.break_anywhere = true;
    let response = ui.allocate_rect(rect, egui::Sense::click());
    let response = paint_option(
        ui,
        rect,
        response,
        &title,
        egui::WidgetText::from(job),
        checked,
        radio,
        true,
    );
    response.clicked()
        || (ui.is_enabled() && super::original_dialogs::take_dialog_char(ui.ctx(), access))
}
