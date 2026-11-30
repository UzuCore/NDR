//! Shared Fluent-style controls for internal NDR forms.
use eframe::egui;
const OPTION_SIZE: f32=16.0;
pub(super) fn mix(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    super::skin_pane::mix_color(b,a,t)
}

pub(super) fn ink(ui: &egui::Ui) -> egui::Color32 { ui.visuals().text_color() }
pub(super) fn accent(ui: &egui::Ui) -> egui::Color32 { ui.visuals().selection.stroke.color }
pub(super) fn outline(ui: &egui::Ui) -> egui::Color32 { ui.visuals().widgets.noninteractive.bg_stroke.color }
pub(super) fn panel(ui: &egui::Ui) -> egui::Color32 { ui.visuals().window_fill() }
pub(super) fn muted_ink(ui: &egui::Ui) -> egui::Color32 {
    if ui.is_enabled() { ink(ui) } else { mix(panel(ui),ink(ui),0.48) }
}
pub(super) fn contrast_ink(fill: egui::Color32) -> egui::Color32 {
    // Choose the more readable of dark ink and white for every skin accent.
    fn linear(c:u8)->f32 {
        let x=c as f32/255.0;
        if x<=0.04045 { x/12.92 } else { ((x+0.055)/1.055).powf(2.4) }
    }
    let l=0.2126*linear(fill.r())+0.7152*linear(fill.g())+0.0722*linear(fill.b());
    if l>0.179 { egui::Color32::from_gray(12) } else { egui::Color32::WHITE }
}
pub(super) fn option(ui:&mut egui::Ui,rect:egui::Rect,title:&str,checked:bool,radio:bool,id:egui::Id)->egui::Response {
    let r=ui.interact(rect,id,egui::Sense::click());
    paint_option(ui,rect,r,title,egui::WidgetText::from(egui::RichText::new(title).color(muted_ink(ui))),checked,radio)
}

/// Fixed-position original forms keep their auto ID, mnemonics and layout
/// registration; the indicator and baseline are shared with Preferences.
pub(super) fn mnemonic_option(ui:&mut egui::Ui,rect:egui::Rect,caption:&str,checked:bool,radio:bool)->(egui::Response,Option<char>){
    let title=ndr::msgbox::display_caption(caption).0;
    let (job,access)=super::original_dialogs::access_job_colored(ui,caption,Some(muted_ink(ui)));
    let response=ui.allocate_rect(rect,egui::Sense::click());
    (paint_option(ui,rect,response,&title,egui::WidgetText::from(job),checked,radio),access)
}

fn paint_option(ui:&egui::Ui,rect:egui::Rect,r:egui::Response,title:&str,text:egui::WidgetText,checked:bool,radio:bool)->egui::Response {
    let kind=if radio{egui::WidgetType::RadioButton}else{egui::WidgetType::Checkbox};
    r.widget_info(||egui::WidgetInfo::selected(kind,ui.is_enabled(),checked,title));
    let a=accent(ui);
    let fg=muted_ink(ui);
    let enabled=ui.is_enabled();
    if enabled&&r.hovered(){ui.painter().rect_filled(rect,3,mix(panel(ui),a,0.07));}
    if enabled&&r.has_focus(){ui.painter().rect_stroke(rect,3,egui::Stroke::new(1.0_f32,a),egui::StrokeKind::Inside);}
    let size=OPTION_SIZE.min((rect.height()-1.0).max(1.0));
    let icon=egui::Rect::from_center_size(egui::pos2(rect.left()+9.0,rect.center().y),egui::Vec2::splat(size));
    let border=if checked&&enabled{a}else{outline(ui)};
    let border=if enabled{border}else{mix(panel(ui),border,0.55)};
    if radio {
        ui.painter().circle_stroke(icon.center(),(size-1.0)*0.5,egui::Stroke::new(1.0_f32,border));
        if checked{ui.painter().circle_filled(icon.center(),size*0.25,if enabled{a}else{fg});}
    }else{
        let fill=if checked{if enabled{a}else{mix(panel(ui),a,0.4)}}else{panel(ui)};
        ui.painter().rect(icon,3,fill,egui::Stroke::new(1.0_f32,border),egui::StrokeKind::Inside);
        if checked{
            let c=icon.center();
            ui.painter().add(egui::Shape::line(vec![c+egui::vec2(-4.0,0.0),c+egui::vec2(-1.0,3.2),c+egui::vec2(4.5,-4.2)],egui::Stroke::new(1.6_f32,contrast_ink(fill))));
        }
    }
    let label_rect=egui::Rect::from_min_max(egui::pos2((rect.left()+24.0).min(rect.right()),rect.top()),rect.max);
    let galley=text.into_galley(ui,Some(egui::TextWrapMode::Truncate),label_rect.width().max(1.0),egui::TextStyle::Body);
    ui.painter_at(label_rect).galley(egui::pos2(label_rect.left(),label_rect.center().y-galley.size().y*0.5),galley,fg);
    if r.gained_focus(){r.scroll_to_me(None);}
    r.on_hover_text(title)
}
