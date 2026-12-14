//! Panel parts of the original skin themes (black, classic).
//! - Address bar: original FUN_00481978 (a TNXPaintPanel of height 19 holding a TNXPathLabel plus two addressbtns.png buttons, width 20) and
//!   TNXPathLabel.Paint(0x7c9714)·DrawDivider(0x7c9694)·UpdateDisplayInfo(0x7c8c20, segment width = text width + 4).
//! - Panel border: skin [List] lframelocal·lframenet·lframearc·lframeftp·lframeinactive, lframewidth.
use super::pane_chrome::CrumbTarget;
use super::*;
use ndr::styles::Skin;

/// One address-bar segment: the visible text, where clicking it goes, and the local folder whose subfolders the chevron (>) shows (None if there is none).
pub(super) struct CrumbSegment {
    pub label: String,
    pub target: CrumbTarget,
    pub folder: Option<PathBuf>,
}

/// Original address-bar height (FUN_00481978 SetHeight 0x13) and end-button width (0x14).
pub(super) const ADDRESS_BAR_HEIGHT: f32 = 19.0;
const ADDRESS_BUTTON_WIDTH: f32 = 20.0;

/// The authoring files define component colors; incomplete skins still inherit
/// NDR's native app palette without getting old product colors.
pub(super) fn skin_color(skin: &Skin, key: &str, fallback: Color32) -> Color32 {
    let palette = super::system_commands::theme_palette(skin.theme_name());
    let color = match key {
        "ldrivesback" | "laback" | "lfileback" => palette.panel,
        "lfolderback" | "lback" | "tabback" => palette.app,
        "ldrivestext" | "lacurr" | "lfiletext" | "lfoldertext" | "tabhot" | "tabactive" => {
            palette.text
        }
        "ldriveshot" | "laover" | "lfilesubtext1" | "lfoldersubtext1" | "lselinfotext"
        | "lframelocal" | "lframenet" | "lframearc" | "lframeftp" => palette.accent,
        "latext" | "ldisksubtext1" | "tabtext" => palette.muted,
        "ldrivesframe" | "ladivider" | "lfolderdivider" | "lframeinactive" | "lframetree" => {
            palette.border
        }
        "lafocus" => palette.raised,
        _ => [fallback.r(), fallback.g(), fallback.b()],
    };
    skin.color("List", key)
        .map(|c| Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3]))
        .unwrap_or_else(|| Color32::from_rgb(color[0], color[1], color[2]))
}

fn menu_color(skin: &Skin, key: &str, fallback: Color32) -> Color32 {
    let palette = super::system_commands::theme_palette(skin.theme_name());
    let color = match key {
        "mmainback" => palette.app,
        "mback" | "mrback" => palette.panel,
        "mhighlight" | "mmainoverback" => palette.raised,
        "mmaintext" | "mmainover" | "mtext" | "mover" => palette.text,
        "mdisabled" | "mrtext" => palette.muted,
        "mrover" => palette.accent,
        "mborder" | "mdivider" => palette.border,
        _ => [fallback.r(), fallback.g(), fallback.b()],
    };
    let [r, g, b, _] = skin
        .color("Menu", key)
        .unwrap_or([color[0], color[1], color[2], 255]);
    Color32::from_rgb(r, g, b)
}

/// Original dropdown menu drawing (MenuDrawItem 0x42e518): background mback, text mtext, the selected row uses background mhighlight and text mover, disabled text mdisabled,
/// divider mdivider, shortcut text mrtext (selected row mrover), border mborder. Corners are square.
pub(super) fn skin_menu_style(skin: &Skin) -> egui::style::StyleModifier {
    let back = menu_color(skin, "mback", Color32::from_gray(0x14));
    let text = menu_color(skin, "mtext", Color32::from_gray(0xB4));
    let high = menu_color(skin, "mhighlight", Color32::from_gray(0xE6));
    let over = menu_color(skin, "mover", Color32::BLACK);
    let disabled = menu_color(skin, "mdisabled", Color32::from_gray(0x64));
    let divider = menu_color(skin, "mdivider", Color32::from_gray(0x30));
    let border = menu_color(skin, "mborder", Color32::from_gray(0x5F));
    let shortcut = menu_color(skin, "mrtext", Color32::from_gray(0xC8));
    egui::style::StyleModifier::new(move |style| {
        egui::containers::menu::menu_style(style);
        // Original MenuDrawItem: text starts at the row's left + 0x10 (the 16 pixels before it are the checkmark slot). MenuMeasureItem's width is also text + 0x20,
        // so there is 16 on the right too. Fix: previously the egui menu padding was 2 pixels, so text hugged the left and only check items were pushed by the box width.
        style.spacing.button_padding.x = MENU_GUTTER;
        let v = &mut style.visuals;
        v.override_text_color = None;
        v.window_fill = back;
        v.panel_fill = back;
        v.window_stroke = egui::Stroke::new(1.0_f32, border);
        v.menu_corner_radius = egui::CornerRadius::ZERO;
        v.weak_text_color = Some(shortcut);
        v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, divider);
        v.widgets.noninteractive.fg_stroke.color = disabled;
        v.widgets.inactive.fg_stroke.color = text;
        for state in [
            &mut v.widgets.hovered,
            &mut v.widgets.active,
            &mut v.widgets.open,
        ] {
            state.bg_fill = high;
            state.weak_bg_fill = high;
            state.fg_stroke.color = over;
            state.corner_radius = egui::CornerRadius::ZERO;
        }
        v.widgets.inactive.corner_radius = egui::CornerRadius::ZERO;
        // The NDR menu (PopupMenu) row chosen with the keyboard (Button::selected) also uses the original selected-row color.
        v.selection.bg_fill = high;
        v.selection.stroke.color = over;
    })
}

/// Menu-local hover memory. Only a primary click that starts and ends in
/// an actual interior gap may select the last enabled, hovered leaf. A
/// disabled row, a submenu row, leaving the menu, or reopening clears it.
#[derive(Clone, Default)]
struct MenuGapState {
    frame: u64,
    last: Option<egui::Id>,
    armed: Option<egui::Id>,
}
pub(super) struct MenuGap {
    key: egui::Id,
    rows: Vec<(egui::Rect, Option<egui::Id>)>,
}
impl MenuGap {
    pub(super) fn new(ui: &egui::Ui, scope: impl std::hash::Hash) -> Self {
        Self {
            key: ui.id().with(("ndr-menu-gap", scope)),
            rows: Vec::new(),
        }
    }
    pub(super) fn row(&mut self, response: &egui::Response, key: egui::Id, enabled: bool) {
        let rect = response.rect.intersect(response.interact_rect);
        if rect.is_positive() {
            self.rows.push((rect, enabled.then_some(key)));
        }
    }
    pub(super) fn block(&mut self, rect: egui::Rect) {
        self.rows.push((rect, None));
    }
    pub(super) fn finish(self, ui: &egui::Ui, allowed: bool, direct: bool) -> Option<egui::Id> {
        let frame = ui.ctx().cumulative_frame_nr();
        let mut state = ui
            .data(|d| d.get_temp::<MenuGapState>(self.key))
            .filter(|s| s.frame.saturating_add(1) >= frame)
            .unwrap_or_default();
        state.frame = frame;
        let bounds = self
            .rows
            .iter()
            .fold(egui::Rect::NOTHING, |area, (rect, _)| area.union(*rect));
        let (pointer, press, click, down, reopen) = ui.input(|i| {
            (
                i.pointer.hover_pos(),
                i.pointer.primary_pressed(),
                i.pointer.primary_clicked(),
                i.pointer.primary_down(),
                i.pointer.secondary_clicked(),
            )
        });
        let inside = allowed
            && !direct
            && !reopen
            && self.rows.len() > 1
            && pointer.is_some_and(|p| bounds.contains(p))
            && ui.rect_contains_pointer(bounds);
        let mut result = None;
        if inside {
            let point = pointer.unwrap();
            if let Some((_, id)) = self.rows.iter().find(|(rect, _)| rect.contains(point)) {
                state.last = *id;
                state.armed = None;
            } else if self
                .rows
                .iter()
                .any(|(r, _)| r.left() <= point.x && point.x <= r.right() && r.bottom() <= point.y)
                && self
                    .rows
                    .iter()
                    .any(|(r, _)| r.left() <= point.x && point.x <= r.right() && r.top() >= point.y)
            {
                // Verify the remembered identity is still enabled in the
                // CURRENT menu, not a stale row index from an old selection.
                let valid = |id| self.rows.iter().any(|(_, row)| *row == Some(id));
                state.last = state.last.filter(|&id| valid(id));
                if press {
                    state.armed = state.last;
                }
                if click {
                    result = state
                        .armed
                        .filter(|&id| valid(id) && Some(id) == state.last);
                }
                if !down || click {
                    state.armed = None;
                }
            } else {
                state.last = None;
                state.armed = None;
            }
        } else {
            state.last = None;
            state.armed = None;
        }
        if result.is_some() {
            state.last = None;
            state.armed = None;
        }
        ui.data_mut(|d| d.insert_temp(self.key, state));
        result
    }
}

/// Shared command selection for nested menus. The command value, not the
/// row index, is used to validate a remembered hover after a redraw.
pub(super) struct MenuChoices<T> {
    gap: MenuGap,
    items: Vec<(egui::Id, T)>,
    chosen: Option<T>,
}
impl<T: std::hash::Hash + Clone> MenuChoices<T> {
    pub(super) fn new(ui: &egui::Ui, scope: impl std::hash::Hash) -> Self {
        Self {
            gap: MenuGap::new(ui, scope),
            items: Vec::new(),
            chosen: None,
        }
    }
    pub(super) fn item(&mut self, response: &egui::Response, value: T, hit: bool) {
        let key = egui::Id::new(&value);
        let enabled = response.enabled();
        self.gap.row(response, key, enabled);
        if enabled {
            if hit && self.chosen.is_none() {
                self.chosen = Some(value.clone());
            }
            self.items.push((key, value));
        }
    }
    pub(super) fn block(&mut self, response: &egui::Response) {
        let rect = response.rect.intersect(response.interact_rect);
        if rect.is_positive() {
            self.gap.block(rect);
        }
    }
    pub(super) fn finish(self, ui: &mut egui::Ui) -> Option<T> {
        let gap = self.gap.finish(ui, true, self.chosen.is_some());
        let chosen = self.chosen.or_else(|| {
            gap.and_then(|id| {
                self.items
                    .into_iter()
                    .find(|(key, _)| *key == id)
                    .map(|(_, value)| value)
            })
        });
        if chosen.is_some() {
            ui.close();
        }
        chosen
    }
}

const MENU_STYLE_ID: &str = "ndr-skin-menu-style";

/// Left padding of the original dropdown menu row (MenuDrawItem: text = row left + 0x10).
pub(super) const MENU_GUTTER: f32 = 16.0;

/// Paint NDR's own checkmark or filled radio dot in the reserved 16-point gutter.
pub(super) fn paint_menu_check(ui: &egui::Ui, item: egui::Rect, radio: bool, selected: bool) {
    let color = if selected {
        ui.visuals().widgets.hovered.fg_stroke.color
    } else {
        ui.visuals().widgets.inactive.fg_stroke.color
    };
    let origin = egui::pos2(item.left(), item.center().y);
    if radio {
        ui.painter()
            .circle_filled(origin + egui::vec2(8.0, 0.0), 2.4, color);
    } else {
        let points = [(3.5, -0.3), (6.5, 2.6), (12.3, -3.1)];
        ui.painter().add(egui::Shape::line(
            points.map(|(x, y)| origin + egui::vec2(x, y)).to_vec(),
            egui::Stroke::new(1.8_f32, color),
        ));
    }
}

/// Check/radio menu item (original TMenuItem Checked·RadioItem): the same button as a normal item, just with the check graphic added.
pub(super) fn menu_check_button(
    ui: &mut egui::Ui,
    enabled: bool,
    checked: bool,
    radio: bool,
    button: egui::Button<'_>,
) -> egui::Response {
    let response = ui.add_enabled(enabled, button);
    if checked {
        paint_menu_check(
            ui,
            response.rect,
            radio,
            response.hovered() || response.has_focus(),
        );
    }
    response
}

/// The shortcut cell of the original MenuDrawItem: background mrback (+0x48, width = shortcut text width), text mrtext (+0x4c), selected row mrover (+0x50).
pub(super) fn skin_menu_shortcut_colors(skin: &Skin) -> (Color32, Color32, Color32) {
    (
        menu_color(skin, "mrback", Color32::BLACK),
        menu_color(skin, "mrtext", Color32::from_gray(0xC8)),
        menu_color(skin, "mrover", Color32::from_rgb(0x55, 0x77, 0xEE)),
    )
}

/// Shortcut text of a skin menu item (original DrawTextW DT_RIGHT, cell right − 4): normal mrtext, selected row mrover. Returns the text width.
pub(super) fn paint_menu_shortcut(
    ui: &egui::Ui,
    item: egui::Rect,
    shortcut: &str,
    colors: (Color32, Color32, Color32),
    selected: bool,
) -> f32 {
    if shortcut.is_empty() {
        return 0.0;
    }
    let font = egui::TextStyle::Button.resolve(ui.style());
    let color = if selected { colors.2 } else { colors.1 };
    let galley = ui.fonts_mut(|f| f.layout_no_wrap(shortcut.to_owned(), font, color));
    let width = galley.size().x;
    ui.painter().galley(
        egui::pos2(
            item.right() - 4.0 - width,
            item.center().y - galley.size().y / 2.0,
        ),
        galley,
        color,
    );
    width
}

/// Original MenuMeasureItem(0x42df68)·MenuDrawItem: shortcut cell width = the widest shortcut text in that menu (first 8) + 0xe, and every row (dividers included)
/// is filled with mrback on the right. `slot` is the space reserved before drawing the menu (so it is drawn behind the items).
pub(super) fn fill_menu_shortcut_column(
    ui: &egui::Ui,
    slot: egui::layers::ShapeIdx,
    widest: f32,
    colors: (Color32, Color32, Color32),
) {
    let area = ui.min_rect();
    let column = egui::Rect::from_min_max(
        egui::pos2(area.right() - (widest.max(8.0) + 14.0), area.top()),
        area.max,
    );
    ui.painter()
        .set(slot, egui::Shape::rect_filled(column, 0.0, colors.0));
}

/// Store this scene's dropdown menu appearance (skin_menu_style for a skin theme, otherwise none) in ctx. The right-click menu and NDR menu read it.
#[derive(Clone)]
struct CachedMenuStyle {
    skin: Skin,
    background: Color32,
    bar: egui::style::StyleModifier,
    popup: egui::style::StyleModifier,
}
/// Reuse immutable menu modifiers until the loaded skin actually changes.
/// Both the bar and the popup use the same snapshot.
pub(super) fn prepare_menu_style(
    ctx: &egui::Context,
    skin: Option<&Skin>,
) -> Option<(
    Color32,
    egui::style::StyleModifier,
    egui::style::StyleModifier,
)> {
    let cache_id = egui::Id::new("ndr-skin-menu-cache");
    let popup_id = egui::Id::new(MENU_STYLE_ID);
    ctx.data_mut(|d| {
        let Some(skin) = skin else {
            d.remove::<CachedMenuStyle>(cache_id);
            d.remove::<Option<egui::style::StyleModifier>>(popup_id);
            return None;
        };
        if let Some(old) = d.get_temp::<CachedMenuStyle>(cache_id) {
            if old.skin.theme_name() == skin.theme_name()
                && std::sync::Arc::ptr_eq(&old.skin.colors, &skin.colors)
            {
                return Some((old.background, old.bar, old.popup));
            }
        }
        let (background, bar) = skin_menu_bar_style(skin);
        let popup = skin_menu_style(skin);
        d.insert_temp(popup_id, Some(popup.clone()));
        d.insert_temp(
            cache_id,
            CachedMenuStyle {
                skin: skin.clone(),
                background,
                bar: bar.clone(),
                popup: popup.clone(),
            },
        );
        Some((background, bar, popup))
    })
}

/// Apply this scene's dropdown menu appearance to `ui` (leaves it as-is if none).
pub(super) fn apply_menu_style(ui: &mut egui::Ui) {
    if let Some(style) = ui
        .ctx()
        .data(|d| d.get_temp::<Option<egui::style::StyleModifier>>(egui::Id::new(MENU_STYLE_ID)))
        .flatten()
    {
        style.apply(ui.style_mut());
    }
}

/// Same as `Response::context_menu`, but uses the original menu colors (skin_menu_style) for a skin theme.
pub(super) fn context_menu(
    response: &egui::Response,
    add: impl FnOnce(&mut egui::Ui),
) -> Option<egui::InnerResponse<()>> {
    let style = response
        .ctx
        .data(|d| d.get_temp::<Option<egui::style::StyleModifier>>(egui::Id::new(MENU_STYLE_ID)))
        .flatten();
    // A second right click while this popup was already visible both reopens it and registers
    // as an egui "any_click". Ignore close-on-click only on the opening frame, or egui closes
    // the freshly reopened popup immediately instead of keeping the context menu visible.
    let popup =
        egui::Popup::context_menu(response).close_behavior(if response.secondary_clicked() {
            egui::PopupCloseBehavior::IgnoreClicks
        } else {
            egui::PopupCloseBehavior::CloseOnClick
        });
    match style {
        Some(style) => popup.style(style),
        None => popup,
    }
    .show(add)
}

/// Open the list right-click menu (original pmMain, TPopupMenu.Popup) on this frame. `pane_menu` does the opening.
pub(super) fn request_pane_menu(ctx: &egui::Context, index: usize) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::new(("ndr-list-menu-open", index)), true));
}

/// Whether this frame requested the list right-click menu to open (reading it once clears it).
pub(super) fn take_pane_menu_request(ctx: &egui::Context, index: usize) -> bool {
    ctx.data_mut(|d| d.remove_temp::<bool>(egui::Id::new(("ndr-list-menu-open", index))))
        .unwrap_or(false)
}

/// List right-click menu: one per panel (original menu colors for a skin theme). If open_at is set, it opens at that position on this frame
/// (the click position, or the bottom-left of the cursor item's cell for the keyboard). The position is remembered while open.
/// Fix: when the menu was attached to the response of the clicked row, on a frame that did not draw that row (layout fit, list reload, etc.) egui
/// treated it as a discarded menu and closed it, so it vanished at once. Now the panel draws the menu every frame.
pub(super) fn pane_menu(
    ui: &egui::Ui,
    index: usize,
    open_at: Option<egui::Pos2>,
    add: impl FnOnce(&mut egui::Ui),
) -> Option<egui::InnerResponse<()>> {
    let ctx = ui.ctx().clone();
    let at_id = egui::Id::new(("ndr-list-menu-at", index));
    if let Some(at) = open_at {
        ctx.data_mut(|d| d.insert_temp(at_id, at));
    }
    let at = ctx
        .data(|d| d.get_temp::<egui::Pos2>(at_id))
        .unwrap_or_default();
    let style = ctx
        .data(|d| d.get_temp::<Option<egui::style::StyleModifier>>(egui::Id::new(MENU_STYLE_ID)))
        .flatten();
    // The native NexusFile menu remains displayed when right-clicking another row. Reopening
    // the same egui popup must not also consume that right-click as a dismissal: Popup::show
    // otherwise sees the previous frame's popup and its default CloseOnClick shuts it at once.
    let popup = egui::Popup::new(
        egui::Id::new(("ndr-list-menu", index)),
        ctx,
        egui::PopupAnchor::Position(at),
        ui.layer_id(),
    )
    .kind(egui::PopupKind::Menu)
    .layout(egui::Layout::top_down_justified(egui::Align::Min))
    .gap(0.0)
    .open_memory(open_at.map(|_| egui::SetOpenCommand::Bool(true)))
    .close_behavior(if open_at.is_some() {
        egui::PopupCloseBehavior::IgnoreClicks
    } else {
        egui::PopupCloseBehavior::CloseOnClick
    });
    match style {
        Some(style) => popup.style(style),
        None => popup.style(egui::containers::menu::menu_style),
    }
    .show(add)
}

/// Same as `Popup::menu` (dropdown below a button), but uses the original menu colors for a skin theme.
/// Original TNXPngButton with a DropDownMenu: MouseDown 0x7cc31c (left button, enabled) → DropDown 0x7ccc38 → Click 0x7cca74 shows the menu
/// with TrackPopupMenuEx at the button's bottom-left on the press itself; a press on the button while the menu is open only closes it
/// (the menu takes that click and RemoveClicks 0x7cc8e0 drops the rest). Previously the menu opened on release.
pub(super) fn menu_popup(response: &egui::Response) -> egui::Popup<'_> {
    let style = response
        .ctx
        .data(|d| d.get_temp::<Option<egui::style::StyleModifier>>(egui::Id::new(MENU_STYLE_ID)))
        .flatten();
    let pressed = (response.is_pointer_button_down_on() || response.clicked())
        && response.ctx.input(|i| i.pointer.primary_pressed());
    let opened_id = response.id.with("ndr-menu-opened-by-press");
    let opened = response
        .ctx
        .data(|d| d.get_temp::<bool>(opened_id))
        .unwrap_or(false);
    // Until the opening press has ended (egui may deliver the release a frame later), its release is not a click outside the menu.
    let settled = response
        .ctx
        .input(|i| !i.pointer.any_down() && !i.pointer.any_released() && !i.pointer.any_click());
    let release = (opened || pressed) && !settled;
    if pressed || (opened && settled) {
        response.ctx.data_mut(|d| d.insert_temp(opened_id, pressed));
    }
    let mut popup =
        egui::Popup::menu(response).open_memory(pressed.then_some(egui::SetOpenCommand::Toggle));
    if release {
        popup = popup.close_behavior(egui::PopupCloseBehavior::IgnoreClicks);
    }
    match style {
        Some(style) => popup.style(style),
        None => popup,
    }
}

/// Original menu bar row (tbMainMenuAdvancedCustomDraw·…DrawButton 0x430e74·0x430cb4): background mmainback, text mmaintext,
/// the hovered/opened button uses background mmainoverback and text mmainover. Returns (background color, button style).
pub(super) fn skin_menu_bar_style(skin: &Skin) -> (Color32, egui::style::StyleModifier) {
    let back = menu_color(skin, "mmainback", Color32::from_gray(0x2A));
    let text = menu_color(skin, "mmaintext", Color32::from_gray(0x9F));
    let over_back = menu_color(skin, "mmainoverback", Color32::from_gray(0x5A));
    let over = menu_color(skin, "mmainover", Color32::WHITE);
    let style = egui::style::StyleModifier::new(move |style| {
        egui::containers::menu::menu_style(style);
        let v = &mut style.visuals;
        v.override_text_color = None;
        v.widgets.inactive.fg_stroke.color = text;
        for state in [
            &mut v.widgets.hovered,
            &mut v.widgets.active,
            &mut v.widgets.open,
        ] {
            state.bg_fill = over_back;
            state.weak_bg_fill = over_back;
            state.fg_stroke.color = over;
            state.corner_radius = egui::CornerRadius::ZERO;
        }
    });
    (back, style)
}

/// Original tab bar height (FUN_00481fb8 SetHeight 0x18) and tab button (TNXPngButton) width 12.
pub(super) const TAB_SET_HEIGHT: f32 = 24.0;
const TAB_BUTTON_WIDTH: f32 = 12.0;
/// Original folder info bar height (FUN_00482700 SetHeight 0x14).
pub(super) const FOLDER_INFO_HEIGHT: f32 = 20.0;
/// Original drive button bar height (FUN_004825d8 SetHeight 0x16).
pub(super) const DRIVE_BAR_HEIGHT: f32 = 22.0;

/// Original FUN_007d7e6c(a, b, t): per channel Round(a × t + b × (1 − t)). t is the original's single constant (0.3·0.4·0.6).
pub(super) fn mix_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = f64::from(t);
    let channel = |x: u8, y: u8| {
        (f64::from(x) * t + f64::from(y) * (1.0 - t))
            .round_ties_even()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgb(
        channel(a.r(), b.r()),
        channel(a.g(), b.g()),
        channel(a.b(), b.b()),
    )
}

pub(super) fn classic_text_color(fore: Color32, back: Color32, minimum: f64) -> Color32 {
    let [r, g, b, _] = ndr::styles::classic_text_on(
        [fore.r(), fore.g(), fore.b(), 255],
        [back.r(), back.g(), back.b(), 255],
        minimum,
    );
    Color32::from_rgb(r, g, b)
}
pub(super) fn readable_color(fore: Color32, back: Color32, minimum: f64) -> Color32 {
    let rgba = |c: Color32| [c.r(), c.g(), c.b(), 255];
    let [r, g, b, _] = ndr::styles::readable_on(rgba(fore), rgba(back), minimum);
    Color32::from_rgb(r, g, b)
}

const HLSMAX: f64 = 240.0;
const RGBMAX: f64 = 255.0;

/// VCL GraphUtil.ColorRGBToHLS (original FUN_00652150, HLSMAX 240): (hue, luminance, saturation). An achromatic color is hue 160, saturation 0.
pub(super) fn rgb_to_hls(color: Color32) -> (u16, u16, u16) {
    let (r, g, b) = (
        f64::from(color.r()),
        f64::from(color.g()),
        f64::from(color.b()),
    );
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let luminance = (((max + min) * HLSMAX + RGBMAX) / (2.0 * RGBMAX)).trunc() as u16;
    if max == min {
        return (160, luminance, 0);
    }
    let saturation = if f64::from(luminance) <= HLSMAX / 2.0 {
        ((max - min) * HLSMAX + (max + min) / 2.0) / (max + min)
    } else {
        ((max - min) * HLSMAX + (2.0 * RGBMAX - max - min) / 2.0) / (2.0 * RGBMAX - max - min)
    };
    let delta = |x: f64| (((max - x) * (HLSMAX / 6.0) + (max - min) / 2.0) / (max - min)).trunc();
    let (rd, gd, bd) = (delta(r), delta(g), delta(b));
    let mut hue = if r == max {
        bd - gd
    } else if g == max {
        HLSMAX / 3.0 + rd - bd
    } else {
        2.0 * HLSMAX / 3.0 + gd - rd
    };
    if hue < 0.0 {
        hue += HLSMAX;
    }
    if hue > HLSMAX {
        hue -= HLSMAX;
    }
    (
        hue.round_ties_even() as u16,
        luminance,
        saturation.trunc() as u16,
    )
}

/// VCL GraphUtil.ColorHLSToRGB (original FUN_006525c4).
pub(super) fn hls_to_rgb(hue: u16, luminance: u16, saturation: u16) -> Color32 {
    let round = |v: f64| {
        if v > 255.0 {
            255
        } else {
            v.round_ties_even().max(0.0) as u8
        }
    };
    let (h, l, s) = (f64::from(hue), f64::from(luminance), f64::from(saturation));
    if saturation == 0 {
        let v = round(l * RGBMAX / HLSMAX);
        return Color32::from_rgb(v, v, v);
    }
    let magic2 = if l <= HLSMAX / 2.0 {
        (l * (HLSMAX + s) + HLSMAX / 2.0) / HLSMAX
    } else {
        l + s - (l * s + HLSMAX / 2.0) / HLSMAX
    };
    let magic1 = 2.0 * l - magic2;
    let hue_to_rgb = |mut hue: f64| {
        if hue < 0.0 {
            hue += HLSMAX;
        }
        if hue > HLSMAX {
            hue -= HLSMAX;
        }
        let value = if hue < HLSMAX / 6.0 {
            magic1 + ((magic2 - magic1) * hue + HLSMAX / 12.0) / (HLSMAX / 6.0)
        } else if hue < HLSMAX / 2.0 {
            magic2
        } else if hue < HLSMAX * 2.0 / 3.0 {
            magic1
                + ((magic2 - magic1) * (HLSMAX * 2.0 / 3.0 - hue) + HLSMAX / 12.0) / (HLSMAX / 6.0)
        } else {
            magic1
        };
        value.round_ties_even()
    };
    let channel = |offset: f64| round((hue_to_rgb(h + offset) * RGBMAX + HLSMAX / 2.0) / HLSMAX);
    Color32::from_rgb(channel(HLSMAX / 3.0), channel(0.0), channel(-HLSMAX / 3.0))
}

/// Original cursor/selection bar colors (DrawFocus): a top-to-bottom vertical gradient, plus a 1-pixel line at the top and bottom edges for the cursor row.
#[derive(Debug, PartialEq)]
pub(super) struct FocusBar {
    pub top: Color32,
    pub bottom: Color32,
    pub lines: Option<Color32>,
}

/// Original TNXFileListView.DrawFocus(0x7d7f54, Details/List view) and SetCanvasColor(0x7d8e80).
/// Background color: a selected non-cursor item is NXSELECT, the cursor item is its own item color. If luminance (HLS 0~240) is below 20, raise the top by +20, otherwise lower the bottom by −20;
/// the line is +30 below 30, otherwise −30. If the list has focus, the cursor row stays as-is (text NXBACK) and a selected row is mixed with NXBACK at 0.15·0.15·line 0.2.
/// Without focus, the cursor row is a 0.06 flat fill with the line at item color 0.25, and a selected row is 0.1·0.1·0.15.
pub(super) fn focus_bar(
    item: Color32,
    back: Color32,
    select: Color32,
    cursor: bool,
    selected: bool,
    list_focused: bool,
) -> FocusBar {
    let base = if !cursor && selected { select } else { item };
    let (h, l, s) = rgb_to_hls(base);
    let (mut top, mut bottom) = (base, base);
    if l < 20 {
        top = hls_to_rgb(h, l + 20, s);
    } else {
        bottom = hls_to_rgb(h, l - 20, s);
    }
    let line = if l < 30 {
        hls_to_rgb(h, l + 30, s)
    } else {
        hls_to_rgb(h, l - 30, s)
    };
    let (top, bottom, line) = match (list_focused, cursor) {
        (true, true) => (top, bottom, line),
        (true, false) => (
            mix_color(top, back, 0.15),
            mix_color(bottom, back, 0.15),
            mix_color(line, back, 0.2),
        ),
        (false, true) => {
            let flat = mix_color(top, back, 0.06);
            (flat, flat, mix_color(item, back, 0.25))
        }
        (false, false) => (
            mix_color(top, back, 0.1),
            mix_color(bottom, back, 0.1),
            mix_color(line, back, 0.15),
        ),
    };
    FocusBar {
        top,
        bottom,
        lines: cursor.then_some(line),
    }
}

/// Bar shape: a GDI+ vertical gradient fill (top = top, bottom = bottom) plus the top-edge/bottom-edge lines of the cursor row (left ~ right − 1).
pub(super) fn focus_bar_shapes(rect: egui::Rect, bar: &FocusBar) -> Vec<egui::Shape> {
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), bar.top);
    mesh.colored_vertex(rect.right_top(), bar.top);
    mesh.colored_vertex(rect.right_bottom(), bar.bottom);
    mesh.colored_vertex(rect.left_bottom(), bar.bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    let mut shapes = vec![egui::Shape::mesh(mesh)];
    if let Some(line) = bar.lines {
        let stroke = egui::Stroke::new(1.0_f32, line);
        shapes.push(egui::Shape::hline(
            rect.left()..=rect.right() - 1.0,
            rect.top() + 0.5,
            stroke,
        ));
        shapes.push(egui::Shape::hline(
            rect.left()..=rect.right() - 1.0,
            rect.bottom() - 0.5,
            stroke,
        ));
    }
    shapes
}

/// Original FUN_007cdfc0 (clockwise)·FUN_007ce0e4 (counterclockwise) 90°-rotated image: rotates the `uv` region and draws it into `dest` (dest width = original height).
pub(super) fn rotated_image(
    painter: &egui::Painter,
    texture: egui::TextureId,
    dest: egui::Rect,
    uv: egui::Rect,
    clockwise: bool,
) {
    let (l, t, r, b) = (uv.min.x, uv.min.y, uv.max.x, uv.max.y);
    // Corner order: top-left, top-right, bottom-right, bottom-left.
    let corners = if clockwise {
        [(l, b), (l, t), (r, t), (r, b)]
    } else {
        [(r, t), (r, b), (l, b), (l, t)]
    };
    let mut mesh = egui::Mesh::with_texture(texture);
    for (pos, (u, v)) in [
        dest.left_top(),
        dest.right_top(),
        dest.right_bottom(),
        dest.left_bottom(),
    ]
    .into_iter()
    .zip(corners)
    {
        mesh.vertices.push(egui::epaint::Vertex {
            pos,
            uv: egui::pos2(u, v),
            color: Color32::WHITE,
        });
    }
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(mesh));
}

/// Original DrawFocus style 3 (thumbnail preview, 0x7d87a1). The background/line color is the NXSELECT that DrawThumbnailItem put in the pen/brush, and
/// if luminance (HLS 0~240) is below 50 the top is raised by +50, otherwise the bottom is lowered by −50. Then it is mixed with NXBACK (top·bottom, line):
/// drop target 0.5·1.0; with focus, cursor 0.4·(0.9 if also marked, otherwise 0.6), marked only 0.2·0.4;
/// without focus, cursor 0.2·(0.7 if marked, otherwise 0.4), marked only 0.1·0.3. Returns (top, bottom, line).
pub(super) fn thumbnail_focus(
    select: Color32,
    back: Color32,
    cursor: bool,
    marked: bool,
    drop: bool,
    list_focused: bool,
) -> (Color32, Color32, Color32) {
    let (h, l, s) = rgb_to_hls(select);
    let (mut top, mut bottom) = (select, select);
    if l < 50 {
        top = hls_to_rgb(h, l + 50, s);
    } else {
        bottom = hls_to_rgb(h, l - 50, s);
    }
    let (fill, line) = if drop {
        (0.5, 1.0)
    } else {
        match (list_focused, cursor) {
            (true, true) => (0.4, if marked { 0.9 } else { 0.6 }),
            (true, false) => (0.2, 0.4),
            (false, true) => (0.2, if marked { 0.7 } else { 0.4 }),
            (false, false) => (0.1, 0.3),
        }
    };
    (
        mix_color(top, back, fill),
        mix_color(bottom, back, fill),
        mix_color(select, back, line),
    )
}

/// The bar position of the original DrawThumbnailItem(0x7da1c4): left = cell left + (cell width − size − 12) div 2 + 1, top = cell top + 1,
/// width = size + 10, height = size + 12 (item height +0x340) + that item's text height (GetThumbnailTextHeight) − 2.
pub(super) fn thumbnail_focus_rect(cell: egui::Rect, thumb: f32, text_height: f32) -> egui::Rect {
    let left = cell.left() + ((cell.width() - thumb - 12.0) / 2.0).trunc() + 1.0;
    let top = cell.top() + 1.0;
    egui::Rect::from_min_size(
        egui::pos2(left, top),
        egui::vec2(thumb + 10.0, thumb + 12.0 + text_height - 2.0),
    )
}

/// Fills the original FUN_007d7b3c (a rounded rectangle path with radius 4) with a vertical gradient brush and strokes it with a 1-pixel pen (GDI+ anti-aliasing).
pub(super) fn rounded_gradient_shapes(
    rect: egui::Rect,
    radius: f32,
    top: Color32,
    bottom: Color32,
    line: Color32,
) -> Vec<egui::Shape> {
    if top == bottom {
        return vec![
            egui::Shape::rect_filled(rect, radius, top),
            egui::Shape::rect_stroke(
                rect,
                radius,
                egui::Stroke::new(1.0_f32, line),
                egui::StrokeKind::Inside,
            ),
        ];
    }
    let lerp = |y: f32| {
        let t = if rect.height() > 0.0 {
            ((y - rect.top()) / rect.height()).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let channel =
            |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8;
        Color32::from_rgb(
            channel(top.r(), bottom.r()),
            channel(top.g(), bottom.g()),
            channel(top.b(), bottom.b()),
        )
    };
    let r = radius
        .min(rect.width() / 2.0)
        .min(rect.height() / 2.0)
        .max(0.0);
    let corners = [
        (egui::pos2(rect.left() + r, rect.top() + r), 180.0f32),
        (egui::pos2(rect.right() - r, rect.top() + r), 270.0),
        (egui::pos2(rect.right() - r, rect.bottom() - r), 0.0),
        (egui::pos2(rect.left() + r, rect.bottom() - r), 90.0),
    ];
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.center(), lerp(rect.center().y));
    for (center, start) in corners {
        for step in 0..=6 {
            let angle = (start + 90.0 * step as f32 / 6.0).to_radians();
            let p = center + egui::vec2(angle.cos(), angle.sin()) * r;
            mesh.colored_vertex(p, lerp(p.y));
        }
    }
    let n = mesh.vertices.len() as u32 - 1;
    for i in 1..=n {
        mesh.add_triangle(0, i, if i == n { 1 } else { i + 1 });
    }
    vec![
        egui::Shape::mesh(mesh),
        egui::Shape::rect_stroke(
            rect,
            egui::CornerRadius::same(radius as u8),
            egui::Stroke::new(1.0_f32, line),
            egui::StrokeKind::Inside,
        ),
    ]
}

/// The ▶ of the original InitSelMarkBitmap(0x7db878, 6×10, color NXSELECT): for each column x (1~4), rows x ~ 8 − x. Drawn at row left + 2, vertically centered.
pub(super) fn selection_mark_shapes(rect: egui::Rect, color: Color32) -> Vec<egui::Shape> {
    let origin = egui::pos2(
        rect.left() + 2.0,
        rect.top() + ((rect.height() - 10.0) / 2.0).floor(),
    );
    (1..=4)
        .map(|x| {
            let column = egui::Rect::from_min_max(
                origin + egui::vec2(x as f32, x as f32),
                origin + egui::vec2(x as f32 + 1.0, (9 - x) as f32),
            );
            egui::Shape::rect_filled(column, 0.0, color)
        })
        .collect()
}

/// Original list row colors (skin theme, DrawListItem·DrawFocus·InitSelMarkBitmap): NX default colors.
#[derive(Clone, Copy)]
pub(super) struct ListColors {
    pub flat: bool,
    pub back: Color32,
    pub select: Color32,
    pub size: Color32,
    pub readonly: Color32,
    pub hidden: Color32,
    pub mb: Color32,
    pub gb: Color32,
    pub time: Color32,
    pub attr: Color32,
    pub desc: Color32,
}

impl ListColors {
    /// The GitHub skin uses one solid fill, without emboss lighting.
    /// Keep the focus/mark distinctions and ensure inverted cursor text remains readable.
    pub(super) fn focus(
        &self,
        item: Color32,
        cursor: bool,
        selected: bool,
        focused: bool,
    ) -> FocusBar {
        if !self.flat {
            return focus_bar(item, self.back, self.select, cursor, selected, focused);
        }
        let base = if !cursor && selected {
            self.select
        } else {
            item
        };
        let fill = match (focused, cursor) {
            (true, true) => readable_color(base, self.back, 4.5),
            (true, false) => mix_color(base, self.back, 0.15),
            (false, true) => mix_color(base, self.back, 0.06),
            (false, false) => mix_color(base, self.back, 0.10),
        };
        FocusBar {
            top: fill,
            bottom: fill,
            lines: cursor.then(|| {
                if focused {
                    mix_color(self.back, fill, 0.20)
                } else {
                    mix_color(item, self.back, 0.25)
                }
            }),
        }
    }
    pub(super) fn focus_shapes(&self, rect: egui::Rect, bar: &FocusBar) -> Vec<egui::Shape> {
        if !self.flat {
            return focus_bar_shapes(rect, bar);
        }
        let mut shapes = vec![egui::Shape::rect_filled(rect, 0.0, bar.top)];
        if let Some(line) = bar.lines {
            shapes.push(egui::Shape::rect_stroke(
                rect,
                0.0,
                egui::Stroke::new(1.0_f32, line),
                egui::StrokeKind::Inside,
            ));
        }
        shapes
    }
    pub(super) fn thumbnail_focus(
        &self,
        cursor: bool,
        marked: bool,
        focused: bool,
    ) -> (Color32, Color32, Color32) {
        if !self.flat {
            return thumbnail_focus(self.select, self.back, cursor, marked, false, focused);
        }
        let (fill, line) = match (focused, cursor) {
            (true, true) => (0.4, if marked { 0.9 } else { 0.6 }),
            (true, false) => (0.2, 0.4),
            (false, true) => (0.2, if marked { 0.7 } else { 0.4 }),
            (false, false) => (0.1, 0.3),
        };
        let color = mix_color(self.select, self.back, fill);
        (color, color, mix_color(self.select, self.back, line))
    }
    /// Cell text color of the original DrawListItem: for the cursor row, NXBACK if focused (SetCanvasColor inverts it), otherwise the item color.
    /// Otherwise size NXSIZE (read-only NXREADONLY, hidden NXHIDDEN), date NXTIME, attributes NXATTR, description NXDESC, and the rest the item color.
    pub(super) fn cell(
        &self,
        column: super::list_view::DetailColumn,
        item: Color32,
        attributes: u32,
        cursor: bool,
        focused: bool,
    ) -> Color32 {
        use super::list_view::DetailColumn as C;
        if cursor {
            return if focused { self.back } else { item };
        }
        match column {
            C::Size if attributes & 2 != 0 => self.hidden,
            C::Size if attributes & 1 != 0 => self.readonly,
            C::Size => self.size,
            C::Modified => self.time,
            C::Attributes => self.attr,
            C::Description => self.desc,
            _ => item,
        }
    }
}

/// Original size cell (DrawListItem cell 3): the leading number (0~9 . ,) and the rest (the unit). The rest is NXGB if the whole text has a G, or NXMB if it has an M.
pub(super) fn split_size_text(text: &str) -> (&str, &str) {
    let end = text
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_digit() || *c == '.' || *c == ','))
        .map_or(text.len(), |(i, _)| i);
    text.split_at(end)
}

/// Original TNXScrollBar.UpdateThumbWidth·RecalcThumbPos(0x7cfdf0·0x7cfe90): usable length = track length − button × 2,
/// thumb length = usable length × visible amount / total (not below the track thickness or 20, and not above the usable length), position = button + (usable length − thumb) × current / (total − visible amount).
/// SetParams 0x7cfd48 / SetPageSize 0x7cfb9c (page not above max) recompute the thumb, and Change 0x7cfcbc re-clamps the position.
/// Returns (top of track to top of thumb, thumb length).
pub(super) fn scrollbar_thumb(
    track: f32,
    thickness: f32,
    button: f32,
    offset: f32,
    content: f32,
    viewport: f32,
) -> (f32, f32) {
    let usable = (track - 2.0 * button).max(0.0);
    let mut length = if content > 0.0 {
        (usable * viewport / content).floor()
    } else {
        usable
    };
    length = length.max(thickness).max(20.0).min(usable);
    let range = (content - viewport).max(1.0);
    let position = ((usable - length) * (offset / range).clamp(0.0, 1.0))
        .floor()
        .min(usable - length)
        .max(0.0);
    (button + position, length)
}

/// What a held scroll bar press does this frame.
#[derive(Debug, PartialEq)]
pub(super) enum HoldStep {
    /// Nothing is held: the repeat timing resets.
    None,
    /// Held, but the original timer is off (pointer away from the pressed area): no step, the timing is kept.
    Paused,
    /// A held arrow button: one line step.
    Step(f32),
    /// A held track: one page toward the pointer.
    Track,
}

/// Original TNXScrollBar areas (GetAreaAt 0x7ceb88: 1 thumb, 2 first button, 3 second button, 4 track, 0 outside) and repeat rules:
/// MouseDown (0x7ce8b8) steps once and starts the 300 ms timer (thumb: starts the drag instead); MouseMove (0x7cea58) turns the timer
/// off when the area under the pointer differs from the pressed one and back on only for buttons (2, 3) when it matches again;
/// DoScrollTimer (0x7ce734, then 80 ms) pages the track toward the pointer and stops once the thumb covers it. So a held arrow pauses
/// while the pointer is off it and resumes on return, and a held track stops for the rest of the press once the pointer leaves the
/// track or the thumb reaches it. Fixed earlier NDR behavior that kept repeating wherever the held pointer went.
/// Constructor (0x7ce368): range 0..100, position 0, buttons 16 px at 96 DPI (MulDiv by the screen DPI), the repeat timer created off at 80 ms.
pub(super) fn scroll_hold(
    ui: &egui::Ui,
    id: egui::Id,
    buttons: [(&egui::Response, f32); 2],
    track: &egui::Response,
    thumb: egui::Rect,
    pointer: Option<egui::Pos2>,
) -> HoldStep {
    let stopped_id = id.with("track-stopped");
    if let Some((button, step)) = buttons.iter().find(|(r, _)| r.is_pointer_button_down_on()) {
        return if pointer.is_some_and(|p| button.rect.contains(p)) {
            HoldStep::Step(*step)
        } else {
            HoldStep::Paused
        };
    }
    // The thumb is registered after the track, so a press on the thumb belongs to the thumb (drag) and never reaches here.
    if track.is_pointer_button_down_on() {
        let stopped = ui.data(|d| d.get_temp::<bool>(stopped_id)).unwrap_or(false);
        let in_track = pointer.is_some_and(|p| {
            track.rect.contains(p)
                && !thumb.contains(p)
                && !buttons.iter().any(|(b, _)| b.rect.contains(p))
        });
        if stopped || !in_track {
            ui.data_mut(|d| d.insert_temp(stopped_id, true));
            return HoldStep::Paused;
        }
        return HoldStep::Track;
    }
    ui.data_mut(|d| d.remove::<bool>(stopped_id));
    HoldStep::None
}

/// TNXLabel markup (skin theme): text with no color tag uses the label text color; &lt;b&gt; is a bold face of the same size (Segoe UI Bold·Malgun Gothic Bold).
fn skin_markup_job(text: &str, base: Color32, back: Color32) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    for span in ndr::markup::render(text) {
        let family = if span.bold {
            egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into())
        } else {
            egui::FontFamily::Proportional
        };
        let color = if ndr::styles::luminance([back.r(), back.g(), back.b(), 255]) > 0.5 {
            classic_text_color(
                span.color
                    .map_or(base, |(r, g, b)| Color32::from_rgb(r, g, b)),
                back,
                5.5,
            )
        } else {
            span.color
                .map_or(base, |(r, g, b)| Color32::from_rgb(r, g, b))
        };
        let underline = if span.underline {
            egui::Stroke::new(1.0_f32, color)
        } else {
            egui::Stroke::NONE
        };
        job.append(
            &span.text,
            0.0,
            egui::TextFormat {
                font_id: egui::FontId::new(super::BASE_TEXT_SIZE, family),
                color,
                italics: span.italic,
                underline,
                ..Default::default()
            },
        );
    }
    job
}

/// Result of the original TNXTabSet.CalcTabWidth(0x7d0858).
#[derive(Debug, PartialEq)]
pub(super) struct TabSetLayout {
    pub tab_width: i32,
    /// Visible tabs at once (+0x2cc).
    pub visible: usize,
    /// They do not all fit, so scroll buttons (《 》) are shown. Then tabs start at 32 (otherwise at 16).
    pub scroll: bool,
}

/// Original CalcTabWidth: usable width = width − 16, tab width = longest text + 28. If it overflows, use + 14; if it still overflows,
/// split evenly if that can be wider than the minimum width (SetMinTabWidth 60), otherwise subtract 32 for the scroll buttons and split into as many 60-wide tabs as fit.
pub(super) fn tab_set_layout(text_widths: &[i32], width: i32) -> TabSetLayout {
    const MIN_TAB_WIDTH: i32 = 60;
    let count = text_widths.len() as i32;
    let widest = text_widths.iter().copied().max().unwrap_or(0);
    let mut available = width - 16;
    let mut tab = widest + 28;
    if count > 0 && count * tab > available {
        tab = widest + 14;
        if count * tab > available {
            if MIN_TAB_WIDTH < available / count {
                tab = available / count;
            } else {
                available -= 32;
                tab = available / (available / MIN_TAB_WIDTH).max(1);
            }
        }
    }
    let tab = tab.max(1);
    TabSetLayout {
        tab_width: tab,
        visible: (available / tab).max(0) as usize,
        scroll: available < count * tab,
    }
}

/// Original SetTabIndex (0x7d13b4) and TabsChanged first-tab alignment: keep the current tab visible and leave no empty space at the end.
/// Geometry shared by the selected tab and the panel frame. The panel's
/// top edge has an open span exactly between the selected tab's sides.
#[derive(Clone, Copy, Debug)]
pub(super) struct TabConnection {
    pub outline: egui::Rect,
    pub fill: Color32,
}

pub(super) fn connected_frame_outline(
    rect: egui::Rect,
    tab: TabConnection,
    stroke: egui::Stroke,
) -> Vec<egui::Pos2> {
    let ring = rect.shrink(stroke.width * 0.5);
    let left = tab.outline.left().clamp(ring.left(), ring.right());
    let right = tab.outline.right().clamp(left, ring.right());
    vec![
        egui::pos2(right, tab.outline.bottom()),
        egui::pos2(right, ring.top()),
        ring.right_top(),
        ring.right_bottom(),
        ring.left_bottom(),
        ring.left_top(),
        egui::pos2(left, ring.top()),
        egui::pos2(left, tab.outline.bottom()),
    ]
}

/// The scroll buttons follow SetFirstIndex (0x7d1514): left enabled when first > 0, right when first < count − visible.
pub(super) fn tab_first_index(first: usize, active: usize, visible: usize, count: usize) -> usize {
    let visible = visible.max(1);
    let mut first = first.min(active);
    if first + visible <= active {
        first = active + 1 - visible;
    }
    first.min(count.saturating_sub(visible))
}

/// Original TNXPathLabel.UpdateDisplayInfo(0x7c8c20): segment width = text width + 4. Usable width = label width − 16, first-segment share = first text + 20.
/// 1 segment: if wider than the usable width, label width − 32. 2 segments: set the last to usable width − (first text + 36). 3 or more: keep the first and last, and
/// the middle segments share (usable width − last text − 20 − first share − (count × 16 − 32)). Segments narrower than their share stay, the rest shrink to the same share.
/// If shrinking all middle segments to "..." (text + 4) still does not fit, shrink the last to (usable width − first share − ("..." + 20) × middle count − 16). Division is Delphi div.
pub(super) fn path_label_widths(text: &[i32], dots: i32, width: i32) -> Vec<i32> {
    let mut w: Vec<i32> = text.iter().map(|t| t + 4).collect();
    let n = w.len();
    if n == 0 {
        return w;
    }
    let avail = width - 16;
    let first = text[0] + 20;
    match n {
        1 => {
            if avail < first {
                w[0] = width - 32;
            }
        }
        2 => {
            if avail < text[1] + 20 + first {
                w[1] = avail - (text[0] + 36);
            }
        }
        _ => {
            let middle_count = n as i32 - 2;
            let dividers = n as i32 * 16 - 32;
            let mut rest = avail - (text[n - 1] + 20 + first) - dividers;
            if (dots + 4) * middle_count > rest {
                let last = avail - first - (dots + 20) * middle_count - 16;
                w[n - 1] = last;
                rest = avail - (last + first) - dividers;
            }
            let share = rest / middle_count;
            let mut small = 0;
            for width in &w[1..n - 1] {
                if *width < share {
                    small += 1;
                    rest -= width;
                }
            }
            if small < middle_count {
                let each = rest / (middle_count - small);
                for width in &mut w[1..n - 1] {
                    if *width > each {
                        *width = each;
                    }
                }
            }
        }
    }
    w
}

impl App {
    /// Original panel border (FUN_00483300, drawing the frame panel +0x330): the color depends on the location kind (local lframelocal, network lframenet, archive lframearc,
    /// FTP lframeftp). NDR adds pink for an unlocked encrypted .ndr folder. If the list has focus, use that color as-is; otherwise mix it with the frame background (lback) (background 40% + border 60%, integer division).
    /// The width is lframewidth (every bundled skin set uses 1, so a single inner ring).
    pub(super) fn skin_frame_stroke(&self, skin: &Skin, index: usize) -> egui::Stroke {
        let pane = &self.panes[index];
        let key = if pane.vault.is_some() {
            None // Encrypted container: show a pink frame irrespective of skin.
        } else if pane.remote.is_some() {
            Some("lframeftp")
        } else if pane.archive.is_some() {
            Some("lframearc")
        } else if pane.path.to_string_lossy().starts_with("\\\\") {
            Some("lframenet")
        } else {
            Some("lframelocal")
        };
        let width = skin.positive_integer("List", "lframewidth", 1) as f32;
        let frame = key.map_or(Color32::from_rgb(0xFF, 0x69, 0xB4), |key| {
            skin_color(skin, key, Color32::from_rgb(0x30, 0x5B, 0x91))
        });
        let color = if self.active == index {
            frame
        } else {
            let back = skin_color(skin, "lback", Color32::from_gray(0x14));
            let ring = |b: u8, f: u8| ((u32::from(b) * 40 + 60 * u32::from(f)) / 100) as u8;
            Color32::from_rgb(
                ring(back.r(), frame.r()),
                ring(back.g(), frame.g()),
                ring(back.b(), frame.b()),
            )
        };
        egui::Stroke::new(width, color)
    }

    /// Address-bar segments (original TNXPathLabel.SetPath): FTP = "ftp://host" + folders, archive = archive file folders + archive name + inner folders,
    /// My Computer = a single MYCOMPUTER, local = from the root down to the current folder.
    /// SetPath 0x7c855c: separator '\' (+0x1d8); a path starting with "\\" is UNC (+0x21c = 1, first segment = PathStripToRoot without the
    /// trailing '\'), one starting with '/' uses '/' (+0x21c = 2); then one segment per text between separators, empty ones skipped.
    /// The constructor (0x7c8050) only sets defaults (separator, colors, the folder icon image list, a 10 ms OnDrawTimer).
    /// PathOfLevel 0x7ca1c8 joins segments 0..=level with the separator (a UNC path gets its leading "\\" back), GetPath 0x7c84d8 is the
    /// last level, and MenuClick 0x7c9560 passes the clicked level's path plus the chosen subfolder to OnPathClick (`CrumbSegment.folder`).
    pub(super) fn crumb_segments(&self, index: usize) -> Vec<CrumbSegment> {
        let pane = &self.panes[index];
        let mut segments = Vec::new();
        if let Some(remote) = &pane.remote {
            // Original FUN_0048c548 (FTP mode 2, level > 0): the ">" after a segment lists that remote folder's subfolders through the
            // enumerator (TNXFTPEnumerator slot +0x1c = FUN_0045c948). `folder` carries the remote path ("/" for the host segment).
            segments.push(CrumbSegment {
                label: remote.endpoint(),
                target: CrumbTarget::Remote("/".into()),
                folder: Some(PathBuf::from("/")),
            });
            let mut path = String::new();
            for part in remote.path.split('/').filter(|p| !p.is_empty()) {
                path.push('/');
                path.push_str(part);
                segments.push(CrumbSegment {
                    label: part.to_owned(),
                    target: CrumbTarget::Remote(path.clone()),
                    folder: Some(PathBuf::from(&path)),
                });
            }
            return segments;
        }
        // The first segment (root) drops the trailing '\' like the original TNXPathLabel ("C:\" → "C:").
        let local = |path: &Path, first: bool| CrumbSegment {
            label: if first {
                let root = path.to_string_lossy();
                let trimmed = root.trim_end_matches('\\');
                if trimmed.is_empty() {
                    root.into_owned()
                } else {
                    trimmed.to_owned()
                }
            } else {
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            },
            target: CrumbTarget::Local(path.to_path_buf()),
            folder: Some(path.to_path_buf()),
        };
        if let Some(vault) = &pane.vault {
            let full = std::path::absolute(&vault.file).unwrap_or_else(|_| vault.file.clone());
            let mut folders: Vec<_> = full
                .parent()
                .map(|p| p.ancestors().map(Path::to_path_buf).collect())
                .unwrap_or_default();
            folders.reverse();
            segments.extend(
                folders
                    .iter()
                    .enumerate()
                    .map(|(i, path)| local(path, i == 0)),
            );
            for (depth, (folder, name)) in vault.stack.iter().enumerate() {
                let label = if depth == 0 {
                    vault
                        .file
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                } else {
                    name.clone()
                };
                segments.push(CrumbSegment {
                    label,
                    target: CrumbTarget::Vault {
                        file: vault.file.clone(),
                        depth,
                        folder: *folder,
                    },
                    folder: None,
                });
            }
            return segments;
        }
        if let Some(location) = &pane.archive {
            let full =
                std::path::absolute(&location.file).unwrap_or_else(|_| location.file.clone());
            let mut folders: Vec<PathBuf> = full
                .parent()
                .map(|p| p.ancestors().map(Path::to_path_buf).collect())
                .unwrap_or_default();
            folders.reverse();
            segments.extend(
                folders
                    .iter()
                    .enumerate()
                    .map(|(i, folder)| local(folder, i == 0)),
            );
            let name = location
                .file
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            segments.push(CrumbSegment {
                label: name,
                target: CrumbTarget::Archive(String::new()),
                folder: None,
            });
            let mut prefix = String::new();
            for part in location.prefix.split('/').filter(|p| !p.is_empty()) {
                prefix += part;
                prefix.push('/');
                segments.push(CrumbSegment {
                    label: part.to_owned(),
                    target: CrumbTarget::Archive(prefix.clone()),
                    folder: None,
                });
            }
            return segments;
        }
        if super::panes::is_drives(&pane.path) {
            segments.push(CrumbSegment {
                label: self.language_pack.text("RES.MYCOMPUTER", "My Computer"),
                target: CrumbTarget::Local(PathBuf::from(super::remote_window::DRIVES)),
                folder: None,
            });
            return segments;
        }
        let full = std::path::absolute(&pane.path).unwrap_or_else(|_| pane.path.clone());
        let mut components: Vec<PathBuf> = full.ancestors().map(Path::to_path_buf).collect();
        components.reverse();
        segments.extend(
            components
                .iter()
                .enumerate()
                .map(|(i, path)| local(path, i == 0)),
        );
        segments
    }

    /// Original address bar (skin theme). Refresh (FUN_0048ce78) then, at the right edge, the path history dropdown (FUN_0048ced4),
    /// center TNXPathLabel: background laback, a leading ▼ (DrawDivider, click for the drive list), segment text (latext, current folder lacurr,
    /// a hovered segment is laover text + lafocus background), a ">" line after each segment (ladivider, click for that folder's subfolders).
    pub(super) fn skin_address_bar(
        &mut self,
        ui: &mut egui::Ui,
        index: usize,
        ctx: &egui::Context,
        skin: &Skin,
    ) {
        if !self.settings.flag("ShowAddressBar", true) {
            return;
        }
        let (rect, background) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), ADDRESS_BAR_HEIGHT),
            egui::Sense::click(),
        );
        let painter = ui.painter().with_clip_rect(rect);
        // Original FUN_004896d8: laback (0x141414 if missing) is used for the frame (TNXPaintPanel) and the label background.
        painter.rect_filled(
            rect,
            0.0,
            skin_color(skin, "laback", Color32::from_gray(0x14)),
        );
        // The two end buttons (TNXImageButton, addressbtns.png: columns = buttons (0 ▼ history, 1 ↺ refresh), rows = normal·hovered).
        // Original FUN_00481978: both buttons have Align = alRight(4), width 0x14; refresh (+0x328, OnClick FUN_0048ce78 -> FUN_00487ce8) and
        // path history (+0x324, OnClick FUN_0048ced4). The running original (captured window) shows [refresh ↺][history ▼] at the right edge,
        // and the TNXPathLabel (alClient) fills the rest. Fixed: NDR had the two swapped ([▼][↺]).
        // Fix (user-reported): previously the path history ▼ was placed at the left edge, so it appeared side by side with the label's drive ▼ (two ▼).
        let buttons = skin
            .values
            .get("list.labtnimgs")
            .cloned()
            .and_then(|file| self.toolbar_icon(ctx, &file));
        let right_button = egui::Rect::from_min_size(
            egui::pos2(rect.right() - ADDRESS_BUTTON_WIDTH, rect.top()),
            egui::vec2(ADDRESS_BUTTON_WIDTH, rect.height()),
        );
        let left_button = egui::Rect::from_min_size(
            egui::pos2(right_button.left() - ADDRESS_BUTTON_WIDTH, rect.top()),
            egui::vec2(ADDRESS_BUTTON_WIDTH, rect.height()),
        );
        // Where the history menu opens when the keyboard asks for it (ShowPathHistory, Alt+Down): under this ▼ button, like the original.
        ui.data_mut(|d| {
            d.insert_temp(
                egui::Id::new(("ndr-history-anchor", index)),
                right_button.left_bottom(),
            )
        });
        let mut clicked_button = None;
        for (cell, slot) in [(1usize, left_button), (0, right_button)] {
            let response = ui.interact(
                slot,
                egui::Id::new(("ndr-skin-address-button", index, cell)),
                egui::Sense::click(),
            );
            if let Some(texture) = &buttons {
                let row = usize::from(response.hovered());
                let uv = egui::Rect::from_min_max(
                    egui::pos2(cell as f32 / 2.0, row as f32 / 2.0),
                    egui::pos2((cell + 1) as f32 / 2.0, (row + 1) as f32 / 2.0),
                );
                let size = texture.size_vec2() / 2.0;
                // Original TNXImageButton: if there are fewer than 4 columns, color × 0.6 while held (FUN_007c39e4).
                let tint = if response.is_pointer_button_down_on() && response.hovered() {
                    Color32::from_gray(153)
                } else {
                    Color32::WHITE
                };
                painter.image(
                    texture.id(),
                    egui::Rect::from_center_size(slot.center(), size),
                    uv,
                    tint,
                );
            }
            let tip = if cell == 0 {
                self.language_pack.text(
                    "RES.FUNC_SHOWPATHHISTORY",
                    if self.language.eq_ignore_ascii_case("ko") {
                        "경로 기록"
                    } else {
                        "Path history"
                    },
                )
            } else {
                self.catalog(
                    "NDR.UI_PANE_REFRESH_FOLDER",
                    "현재 폴더 새로 고침",
                    "Refresh the current folder",
                )
            };
            if response.on_hover_text(tip).clicked() {
                clicked_button = Some((cell, slot.left_bottom()));
            }
        }
        if self.panes[index].address_editing {
            // Original address edit (FocusAddressBar, Alt+`): a standard white edit box over the path label, left of the two end buttons, which stay
            // visible (captured original: 0x646464 1 px frame at the bar edge, white field, black text, whole path selected). Previously NDR used the
            // dark egui field and hid the buttons.
            let id = egui::Id::new(("ndr-address", index));
            let field =
                egui::Rect::from_min_max(rect.min, egui::pos2(left_button.left(), rect.bottom()));
            ui.painter().rect(
                field,
                0.0,
                Color32::WHITE,
                egui::Stroke::new(1.0_f32, Color32::from_gray(0x64)),
                egui::StrokeKind::Inside,
            );
            let edit = egui::TextEdit::singleline(&mut self.panes[index].address)
                .id(id)
                .frame(false)
                .text_color(Color32::BLACK)
                .margin(egui::Margin {
                    left: 3,
                    right: 2,
                    top: 0,
                    bottom: 0,
                })
                .vertical_align(egui::Align::Center)
                .desired_width(f32::INFINITY);
            let response = ui
                .scope(|ui| {
                    let visuals = ui.visuals_mut();
                    visuals.selection.bg_fill = Color32::from_rgb(0x00, 0x78, 0xD7);
                    visuals.selection.stroke.color = Color32::WHITE;
                    visuals.text_cursor.stroke.color = Color32::BLACK;
                    ui.put(field.shrink(1.0), edit)
                })
                .inner;
            if response.lost_focus() {
                let go = ui.input(|i| i.key_pressed(egui::Key::Enter));
                let text = self.panes[index].address.clone();
                self.end_address_edit(index);
                if go {
                    self.original_address_enter(index, &text);
                }
            } else if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.end_address_edit(index);
            }
            match clicked_button {
                Some((0, position)) => {
                    self.active = index;
                    self.show_history_menu(index, Some(position));
                }
                Some(_) => {
                    self.active = index;
                    self.refresh(index);
                }
                None => {}
            }
            return;
        }
        // The center path text (TNXPathLabel).
        let label = egui::Rect::from_min_max(
            egui::pos2(rect.left(), rect.top()),
            egui::pos2(left_button.left(), rect.bottom()),
        );
        let painter = ui.painter().with_clip_rect(label);
        let font = egui::FontId::proportional(super::BASE_TEXT_SIZE);
        // Original FUN_004896d8 (the values used when a skin conf.ini [List] key is missing): latext → Font.Color 0x646464, lacurr → SetLastFolderColor
        // TColor 0x9696B4 (= RGB B4 96 96), laover → SetHighlightColor 0x969696, lafocus → SetFocusBackColor 0x323232,
        // ladivider → SetDividerColor 0x141414. Fix: previously the black-skin values were used as defaults, so a skin without these keys got different colors.
        let (text, current, over, focus, divider) = (
            skin_color(skin, "latext", Color32::from_gray(0x64)),
            skin_color(skin, "lacurr", Color32::from_rgb(0xB4, 0x96, 0x96)),
            skin_color(skin, "laover", Color32::from_gray(0x96)),
            skin_color(skin, "lafocus", Color32::from_gray(0x32)),
            skin_color(skin, "ladivider", Color32::from_gray(0x14)),
        );
        let pointer = ui
            .input(|i| i.pointer.hover_pos())
            .filter(|p| label.contains(*p));
        let clicked = ui.input(|i| i.pointer.primary_clicked());
        // Original MouseDown (0x7c9d94): pressing a divider (GetDividerIndexAt) opens DropDownMenu at once; a folder segment only
        // remembers the pressed index (+0x208) and MouseUp (0x7c9f80) goes there when released on the same segment (egui click).
        let pressed = ui.input(|i| i.pointer.primary_pressed());
        if self.skin_crumb_press
            && !ui.input(|i| i.pointer.primary_down() || i.pointer.primary_released())
        {
            self.skin_crumb_press = false;
        }
        let (top, height) = (label.top(), label.height());
        let mut action: Option<(Option<CrumbTarget>, Option<(PathBuf, bool, egui::Pos2)>)> = None;
        // DrawDivider: a ▼ made of 4 rows (8, 6, 4, 2 pixels) starting at x + 4. Click for the drive list.
        // GetDividerIndexAt (0x7c8b30): the lead divider is the 16 px after the optional icon/caption, then one 16 px divider after each segment.
        // (AdjustBounds 0x7ca068 sizes the label to the same sum only when AutoSize is on; the panel label fills its panel instead.)
        let mut x = label.left();
        let lead = egui::Rect::from_min_size(egui::pos2(x, top), egui::vec2(16.0, height));
        let lead_hot = pointer.is_some_and(|p| lead.contains(p));
        let (glyph_x, glyph_y) = (x + 4.0, (top + (height - 4.0) / 2.0).floor());
        for i in 0..4 {
            let y = glyph_y + i as f32 + 0.5;
            painter.line_segment(
                [
                    egui::pos2(glyph_x + i as f32, y),
                    egui::pos2(glyph_x + 8.0 - i as f32, y),
                ],
                egui::Stroke::new(1.0_f32, if lead_hot { over } else { divider }),
            );
        }
        if lead_hot && pressed {
            action = Some((None, Some((PathBuf::new(), true, lead.left_bottom()))));
        }
        x += 16.0;
        let mut segments = self.crumb_segments(index);
        // A deeply nested encrypted path must never lose its current folder
        // just because legacy ancestor slots exhaust the available width.
        if self.panes[index].vault.is_some() {
            let budget = (label.width() - 32.0).max(0.0);
            while segments.len() > 1 {
                let first = ui.fonts_mut(|f| {
                    f.layout_no_wrap(segments[0].label.clone(), font.clone(), text)
                        .size()
                        .x
                });
                let needed = first + 4.0 + (segments.len() - 1) as f32 * 36.0;
                if needed <= budget {
                    break;
                }
                segments.remove(0);
            }
        }
        let count = segments.len();
        // Original UpdateDisplayInfo: segment widths are set to fit the label width, and shrunken segments are drawn with DrawTextW(DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).
        let (naturals, dots) = ui.fonts_mut(|f| {
            let mut measure = |s: &str| {
                f.layout_no_wrap(s.to_owned(), font.clone(), text)
                    .size()
                    .x
                    .round() as i32
            };
            let naturals = segments
                .iter()
                .map(|s| measure(&s.label))
                .collect::<Vec<_>>();
            (naturals, measure("..."))
        });
        let mut widths = path_label_widths(&naturals, dots, label.width() as i32);
        if self.panes[index].vault.is_some() && !widths.is_empty() {
            let budget = (label.width() as i32 - 16 - (count as i32) * 16).max(0);
            let mut left = budget;
            for i in 0..count {
                let reserve = if i + 1 < count {
                    (count - i - 1) as i32 * 8
                } else {
                    0
                };
                widths[i] = widths[i].max(0).min((left - reserve).max(0));
                left -= widths[i];
            }
            if let Some(last) = widths.last_mut() {
                *last = (*last + left).min(naturals[count - 1] + 4);
            }
        }
        for (i, segment) in segments.into_iter().enumerate() {
            let width = widths[i].max(0) as f32;
            let galley = if widths[i] < naturals[i] + 4 {
                let mut job = egui::text::LayoutJob::simple_singleline(
                    segment.label.clone(),
                    font.clone(),
                    text,
                );
                job.wrap = egui::text::TextWrapping {
                    max_width: (width - 2.0).max(0.0),
                    max_rows: 1,
                    break_anywhere: true,
                    overflow_character: Some('…'),
                };
                ui.fonts_mut(|f| f.layout_job(job))
            } else {
                ui.fonts_mut(|f| f.layout_no_wrap(segment.label.clone(), font.clone(), text))
            };
            let cell = egui::Rect::from_min_size(egui::pos2(x, top), egui::vec2(width, height));
            let hot = pointer.is_some_and(|p| cell.contains(p));
            if hot {
                // Original hover = FocusBackColor fill at once. OnDrawTimer (0x7ca34c) would fade Color -> FocusBackColor over 100 steps of 10 ms
                // into the rect +0x23c, but its timer (+0x238) is created disabled and nothing enables it, so it never runs.
                painter.rect_filled(cell, 0.0, focus);
                // Original MouseMove(0x7c9e30): hovering a segment shows a tooltip with Hint = PathOfLevel (the path joined by separators up to that segment).
                let path_of_level = match &segment.target {
                    CrumbTarget::Local(path) => {
                        let text = path.to_string_lossy().into_owned();
                        if text.len() == 3 && text.ends_with('\\') {
                            text.trim_end_matches('\\').to_owned()
                        } else {
                            text
                        }
                    }
                    CrumbTarget::Archive(inner) | CrumbTarget::Remote(inner) => inner.clone(),
                    CrumbTarget::Vault { file, depth, .. } => {
                        let mut path = file.clone();
                        if let Some(v) =
                            self.panes[index].vault.as_ref().filter(|v| v.file == *file)
                        {
                            for (_, name) in v.stack.iter().take(depth + 1).skip(1) {
                                path.push(name);
                            }
                        }
                        path.to_string_lossy().into_owned()
                    }
                };
                ui.interact(
                    cell,
                    egui::Id::new(("ndr-skin-crumb-tip", index, i)),
                    egui::Sense::hover(),
                )
                .on_hover_text(path_of_level);
            }
            let color = if i + 1 == count {
                current
            } else if hot {
                over
            } else {
                text
            };
            // Keep text-segment pressed styling separate from the MouseDown
            // event used by the adjacent chevron. Shadowing `pressed` here
            // made `pressed && arrow_hot` impossible (disjoint hit rectangles).
            let segment_down = hot && ui.input(|i| i.pointer.primary_down());
            let offset = if segment_down && i + 1 != count {
                1.0
            } else {
                0.0
            };
            painter.galley_with_override_text_color(
                egui::pos2(
                    x + 2.0 + offset,
                    top + ((height - galley.size().y) / 2.0).floor() + offset,
                ),
                galley,
                color,
            );
            // The ">" after a segment: lines converging from the top and bottom edges to the center (right + 10).
            let right = cell.right();
            let middle = top + (height / 2.0).floor();
            let arrow = egui::Rect::from_min_max(
                egui::pos2(right, top),
                egui::pos2(right + 16.0, top + height),
            );
            let arrow_hot = segment.folder.is_some() && pointer.is_some_and(|p| arrow.contains(p));
            let stroke = egui::Stroke::new(1.0_f32, if arrow_hot { over } else { divider });
            if i + 1 != count || segment.folder.is_some() {
                painter.line_segment(
                    [
                        egui::pos2(right + 2.0, top),
                        egui::pos2(right + 10.0, middle + 1.0),
                    ],
                    stroke,
                );
                painter.line_segment(
                    [
                        egui::pos2(right + 2.0, top + height),
                        egui::pos2(right + 10.0, middle),
                    ],
                    stroke,
                );
            }
            if clicked && hot {
                action = Some((Some(segment.target), None));
            } else if pressed && arrow_hot {
                let drive_root = i == 0 && count == 1;
                action = Some((
                    None,
                    segment
                        .folder
                        .map(|folder| (folder, drive_root, arrow.left_bottom())),
                ));
            }
            x = right + 16.0;
        }
        // Original pmAddressBar: right-clicking shows the copy/edit address and favorites menu. Double-clicking empty space enters the path directly.
        if let Some(position) = ui
            .input(|i| {
                i.pointer
                    .secondary_clicked()
                    .then(|| i.pointer.interact_pos())
                    .flatten()
            })
            .filter(|p| label.contains(*p))
        {
            return self.show_address_bar_menu(index, position);
        }
        // Original pathclick (ini [Operation], setting +0xf8, not in the preferences window): with 2, clicking a segment, ">" or ▼ (FUN_0048bfa8, FUN_0048c548),
        // and with 1 or 2, clicking empty space (FUN_0048c9b8), opens the address bar menu (FUN_0048d10c) at the click. With 0, the behavior below.
        let path_click = self
            .settings
            .values
            .get("PathClickMode")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let menu_at = pointer.unwrap_or(label.left_bottom());
        if path_click == 2 && action.is_some() {
            self.skin_crumb_press |= pressed;
            return self.show_address_bar_menu(index, menu_at);
        }
        // One click on empty space beside the path segments starts typing a path. Clicks on segments, ">", ▼ or the end buttons do their own action.
        // The release of a press that opened a menu is not a click on empty space.
        if (background.clicked() || super::panes::windows_double_clicked(&background))
            && action.is_none()
            && clicked_button.is_none()
            && !self.skin_crumb_press
        {
            self.active = index;
            if matches!(path_click, 1 | 2) {
                return self.show_address_bar_menu(index, menu_at);
            }
            return self.begin_address_edit(index, ctx);
        }
        let mut just_opened = false;
        match (clicked_button, action) {
            (Some((0, position)), _) => {
                self.active = index;
                self.show_history_menu(index, Some(position));
            }
            (Some((_, _)), _) => {
                self.active = index;
                self.refresh(index);
            }
            (None, Some((Some(target), _))) => {
                self.active = index;
                self.go_crumb(index, target);
            }
            (None, Some((None, Some((folder, drives, position))))) => {
                self.active = index;
                self.crumb_cache.cancel_read();
                self.skin_crumb_menu = Some((index, folder, drives, position));
                self.skin_crumb_press = pressed;
                just_opened = true;
            }
            _ => {}
        }
        // Never build a second foreground Area while the address-bar
        // MouseDown handler is still constructing its own UI hierarchy.
        // Schedule the popup for the following frame instead. This also
        // preserves the pressed state for press-drag-release selection.
        if just_opened {
            ctx.request_repaint();
        } else {
            self.skin_crumb_menu_ui(ctx, index, false);
        }
    }

    /// Original tab row (skin theme, FUN_00481fb8 + TNXTabSet). Visible only with two or more tabs (Visible = tab count > 1).
    /// Colors from FUN_00489048: background tabback, text tabtext, hover tabhot, current tab tabactive. Tab image tabimgs (three rows: current, normal, hover),
    /// button image tabbtnimgs (12x12 cells: ≡ 《 》 ×, the lower row for hover).
    /// Paint (0x7d0c28): per tab a left 5 + middle 10 each + right 5 image; text from left + 7 to right - 7 (the current tab at top 0 and right - 17, others top + 3).
    /// A left click goes to that tab (MouseDown), hovering shows a balloon tooltip with the full path, the right button opens pmTab (FUN_0048a534).
    /// Constructor 0x7d02c0: height 0x18, four 12-pixel TNXPngButtons (close = CloseTabClick, the ≡ list with the MenuPopup drop-down menu,
    /// LeftScroll, RightScroll), TabsChanged on the tab list; the destructor 0x7d0664 only frees them.
    pub(super) fn skin_tab_set(
        &mut self,
        ui: &mut egui::Ui,
        index: usize,
        ctx: &egui::Context,
        skin: &Skin,
    ) -> Option<TabConnection> {
        let count = self.panes[index].tabs.len();
        let network_tabs = !self.panes[index].remote_tabs.is_empty();
        if (!self.settings.flag("UseTabs", true) && !network_tabs) || (count < 2 && !network_tabs) {
            return None;
        }
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), TAB_SET_HEIGHT),
            egui::Sense::click(),
        );
        let painter = ui.painter().with_clip_rect(rect);
        painter.rect_filled(rect, 0.0, skin_color(skin, "tabback", Color32::BLACK));
        let my_computer = self.language_pack.text("RES.MYCOMPUTER", "My Computer");
        let names: Vec<String> = (0..count)
            .map(|t| self.panes[index].network_tab_caption(t, &my_computer))
            .collect();
        let font = egui::FontId::proportional(super::BASE_TEXT_SIZE);
        let widths: Vec<i32> = names
            .iter()
            .map(|n| {
                ui.fonts_mut(|f| f.layout_no_wrap(n.clone(), font.clone(), Color32::WHITE))
                    .size()
                    .x
                    .ceil() as i32
            })
            .collect();
        let layout = tab_set_layout(&widths, rect.width() as i32);
        let active = self.panes[index].tab.min(count - 1);
        let first_id = egui::Id::new(("ndr-tab-first", index));
        let first = tab_first_index(
            ui.data(|d| d.get_temp::<usize>(first_id)).unwrap_or(0),
            active,
            layout.visible,
            count,
        );
        ui.data_mut(|d| d.insert_temp(first_id, first));
        let lead = if layout.scroll { 32.0 } else { 16.0 };
        let tab_width = layout.tab_width as f32;
        let shown = layout.visible.min(count - first);
        // Buttons (registered later so they take the pointer before the tab row).
        let buttons = skin
            .values
            .get("list.tabbtnimgs")
            .cloned()
            .and_then(|file| self.toolbar_icon(ctx, &file));
        // Fixed: button images are drawn after the tab images (previously the current tab image covered the close button × so it was invisible). Original buttons are child windows above the tabs.
        let button_paints =
            std::cell::RefCell::new(
                Vec::<(egui::TextureId, egui::Rect, egui::Rect, Color32)>::new(),
            );
        let button =
            |ui: &mut egui::Ui, column: usize, slot: egui::Rect, enabled: bool, salt: &str| {
                let response = ui.interact(
                    slot,
                    egui::Id::new(("ndr-skin-tab-button", index, salt)),
                    if enabled {
                        egui::Sense::click()
                    } else {
                        egui::Sense::hover()
                    },
                );
                if let Some(texture) = &buttons {
                    let row = usize::from(enabled && response.hovered());
                    let uv = egui::Rect::from_min_max(
                        egui::pos2(column as f32 / 4.0, row as f32 / 2.0),
                        egui::pos2((column + 1) as f32 / 4.0, (row + 1) as f32 / 2.0),
                    );
                    // Original TNXPngButton.Paint (0x7cb700): a disabled button draws its image at half alpha (FUN_007cb3ec).
                    let tint = if enabled {
                        Color32::WHITE
                    } else {
                        Color32::WHITE.gamma_multiply(0.5)
                    };
                    button_paints.borrow_mut().push((
                        texture.id(),
                        egui::Rect::from_center_size(slot.center(), egui::vec2(12.0, 12.0)),
                        uv,
                        tint,
                    ));
                }
                response
            };
        let slot = |x: f32, top: f32| {
            egui::Rect::from_min_size(
                egui::pos2(x, top),
                egui::vec2(TAB_BUTTON_WIDTH, TAB_SET_HEIGHT),
            )
        };
        let mut command = None;
        let mut new_first = None;
        let menu = button(ui, 0, slot(rect.left(), rect.top()), true, "menu");
        let mut over_button = menu.hovered();
        // Original UpdateMenu (0x7d182c): "&%d. %s" (1-9), then "&%c. %s" (A-), the current tab checked (MenuPopup 0x7d19c4). Typing that letter while the menu is open goes to that tab (Windows menu access letter).
        menu_popup(&menu).show(|ui| {
            for (t, name) in names.iter().enumerate() {
                let key = if t < 9 {
                    Some(char::from(b'1' + t as u8))
                } else if t < 35 {
                    Some(char::from(b'A' + (t - 9) as u8))
                } else {
                    None
                };
                let ordinal = key
                    .map(|k| k.to_string())
                    .unwrap_or_else(|| (t + 1).to_string());
                let item = ui.add(egui::Button::selectable(
                    t == active,
                    egui::RichText::new(format!("{ordinal}. {name}")),
                ));
                if item.clicked()
                    || self.note_menu_target(key.map(|k| k.to_ascii_lowercase()), &item)
                {
                    command = Some(format!("tab:{t}"));
                    ui.close();
                }
            }
        });
        if layout.scroll {
            // Original LeftScroll/RightScroll (0x7d1780: SetFirstIndex(first + 1), then SetTabIndex(new first + visible − 1)): shifts the first tab by one and switches to the tab at that end.
            let left = button(
                ui,
                1,
                slot(rect.left() + 16.0, rect.top()),
                first > 0,
                "left",
            );
            let right = button(
                ui,
                2,
                slot(rect.right() - TAB_BUTTON_WIDTH - 2.0, rect.top()),
                first + layout.visible < count,
                "right",
            );
            over_button |= left.hovered() || right.hovered();
            if left.clicked() {
                new_first = Some(first - 1);
                command = Some(format!("tab:{}", first - 1));
            } else if right.clicked() {
                new_first = Some(first + 1);
                command = Some(format!("tab:{}", (first + layout.visible).min(count - 1)));
            }
        }
        // Keep the original active-tab close button. Remote tabs also
        // have their own close button when inactive, including pending
        // logins which have not replaced the visible file list.
        let close_tip = self.language_pack.text(
            "formMain.Menu.pmiCloseTab",
            if self.language == "ko" {
                "\u{d0ed} \u{b2eb}\u{ae30}"
            } else {
                "Close Tab"
            },
        );
        for t in first..first + shown {
            let remote_tab = self.panes[index]
                .remote_tabs
                .contains_key(&self.panes[index].tabs[t]);
            if t != active && !remote_tab {
                continue;
            }
            let x =
                rect.left() + lead + ((t - first + 1) as f32) * tab_width - TAB_BUTTON_WIDTH - 4.0;
            let salt = format!("close-{t}");
            let top = rect.top() + if t == active { 1.0 } else { 3.0 };
            let close = button(ui, 3, slot(x, top), true, &salt);
            over_button |= close.hovered();
            if close.on_hover_text(close_tip.clone()).clicked() {
                command = Some(format!("closeTab:{t}"));
            }
        }
        // IndexOfTabAt (0x7d1314): outside the leading area (16 or 32), (x - leading area) / tab width + first tab; -1 past the last or the visible count.
        // MouseMove (0x7d114c) keeps the hovered index (+0x2c4) for the hot tab image and shows the hint for it.
        let tab_at = |p: egui::Pos2| -> Option<usize> {
            let x = p.x - rect.left();
            if !rect.contains(p) || x < lead {
                return None;
            }
            let offset = ((x - lead) / tab_width) as usize;
            (offset < layout.visible && first + offset < count).then_some(first + offset)
        };
        let pointer = ui.input(|i| i.pointer.hover_pos());
        let hot = pointer
            .filter(|_| !over_button && response.hovered())
            .and_then(tab_at);
        let frame = self.skin_frame_stroke(skin, index);
        let panel_fill = if self.settings.flag("ShowDriveButtons", false) {
            skin_color(skin, "ldrivesback", Color32::from_gray(0x20))
        } else if self.settings.flag("ShowAddressBar", true) {
            skin_color(skin, "laback", Color32::from_gray(0x14))
        } else if self.settings.flag("ShowFolderDiskInfoBar", true) {
            skin_color(skin, "lfolderback", Color32::BLACK)
        } else {
            self.basic_list_color("NXBACK")
        };
        let base = skin_color(skin, "tabback", Color32::BLACK);
        let mut connection = None;
        let (text, hot_text, active_text) = (
            skin_color(skin, "tabtext", Color32::from_gray(0x66)),
            skin_color(skin, "tabhot", Color32::from_gray(0xCC)),
            skin_color(skin, "tabactive", Color32::WHITE),
        );
        for offset in 0..shown {
            let t = first + offset;
            let x = rect.left() + lead + offset as f32 * tab_width;
            let right = x + tab_width;
            let color = if t == active {
                active_text
            } else if Some(t) == hot {
                hot_text
            } else {
                text
            };
            let half = frame.width * 0.5;
            let outline = egui::Rect::from_min_max(
                egui::pos2(
                    x + 1.0 + half,
                    rect.top() + half + if t == active { 0.0 } else { 3.0 },
                ),
                egui::pos2(right - 1.0 - half, rect.bottom()),
            );
            let fill = if t == active {
                panel_fill
            } else {
                base.lerp_to_gamma(panel_fill, if Some(t) == hot { 0.8 } else { 0.4 })
            };
            let edge = if t == active {
                frame.color
            } else {
                base.lerp_to_gamma(text, if Some(t) == hot { 0.6 } else { 0.35 })
            };
            if outline.width() > 2.0 {
                painter.rect_filled(outline, 0.0, fill);
                // Open bottom: the pane itself supplies the one baseline.
                painter.add(egui::Shape::line(
                    vec![
                        outline.left_bottom(),
                        outline.left_top(),
                        outline.right_top(),
                        outline.right_bottom(),
                    ],
                    egui::Stroke::new(frame.width, edge),
                ));
                if t == active {
                    connection = Some(TabConnection { outline, fill });
                }
            }
            let has_close = t == active
                || self.panes[index]
                    .remote_tabs
                    .contains_key(&self.panes[index].tabs[t]);
            let top = rect.top() + if t == active { 0.0 } else { 3.0 };
            let text_right = right - if has_close { 19.0 } else { 7.0 };
            let mut job =
                egui::text::LayoutJob::simple_singleline(names[t].clone(), font.clone(), color);
            job.wrap = egui::text::TextWrapping {
                max_width: (text_right - x - 7.0).max(0.0),
                max_rows: 1,
                break_anywhere: true,
                overflow_character: Some('…'),
            };
            let galley = ui.fonts_mut(|f| f.layout_job(job));
            let y = top + ((rect.bottom() - top - galley.size().y) / 2.0).floor();
            painter.galley(egui::pos2(x + 7.0, y), galley, color);
        }
        for (texture, at, uv, tint) in button_paints.take() {
            painter.image(texture, at, uv, tint);
        }
        // Original MouseDown (0x7d1100): a left press on a tab (IndexOfTabAt != -1) switches to it at once (SetTabIndex).
        if response.hovered() && !over_button && ui.input(|i| i.pointer.primary_pressed()) {
            if let Some(t) = hot {
                command = Some(format!("tab:{t}"));
            }
        }
        if response.hovered()
            && !over_button
            && ui.input(|i| i.pointer.button_clicked(egui::PointerButton::Middle))
        {
            if let Some(t) = hot {
                command = Some(format!("closeTab:{t}"));
            }
        }
        let menu_tab = egui::Id::new(("ndr-tab-menu-tab", index));
        if response.secondary_clicked() {
            let under = pointer.and_then(tab_at);
            ui.data_mut(|d| d.insert_temp(menu_tab, under));
        }
        context_menu(&response, |ui| {
            let under = ui.data(|d| d.get_temp::<Option<usize>>(menu_tab)).flatten();
            if let Some(action) = self.tab_actions(ui, index, under) {
                command = Some(action);
            }
        });
        if let Some(t) = hot {
            let path = self.panes[index].network_tab_tooltip(t);
            response.on_hover_text(path);
        }
        if let Some(first) = new_first {
            ui.data_mut(|d| d.insert_temp(first_id, first));
        }
        if let Some(command) = command {
            self.active = index;
            self.tab_command(index, &command, ctx);
        }
        connection
    }

    /// Original folder info bar (skin theme, FUN_00482700 + colors FUN_00489b24 + drawing FUN_0048bb74). Height 20, below the address bar (right above the list),
    /// background lfolderback, bottom line lfolderdivider, inner left/right margin 6. FOLDERINFO on the left (text lfoldertext, the &lt;c000000&gt; spots in lfoldersubtext1),
    /// at the right end the free disk space (&lt;c000000&gt; = ldisksubtext1) or selection info (lselinfotext), with the drive text before it (emptied when short of room, FUN_0048b500).
    /// Clicking FOLDERINFO opens the shell properties of the current folder, clicking the drive text or free space those of the drive root (FUN_0048bc24, FUN_0048bca8, local only).
    pub(super) fn skin_folder_info_bar(&mut self, ui: &mut egui::Ui, index: usize, skin: &Skin) {
        if !self.settings.flag("ShowFolderDiskInfoBar", true) {
            return;
        }
        self.ensure_info_data(index);
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), FOLDER_INFO_HEIGHT),
            egui::Sense::hover(),
        );
        let painter = ui.painter().with_clip_rect(rect);
        let back = skin_color(skin, "lfolderback", Color32::BLACK);
        painter.rect_filled(rect, 0.0, back);
        painter.hline(
            rect.x_range(),
            rect.bottom() - 0.5,
            egui::Stroke::new(
                1.0_f32,
                skin_color(skin, "lfolderdivider", Color32::from_gray(0x3C)),
            ),
        );
        let base = skin_color(skin, "lfoldertext", Color32::from_gray(0xC0));
        let hex = |key: &str| {
            skin.color("List", key)
                .map(|c| format!("<c{:02X}{:02X}{:02X}>", c[0], c[1], c[2]))
                .unwrap_or_else(|| "<c000000>".into())
        };
        let drives = super::panes::is_drives(&self.panes[index].path);
        // Original FUN_0048aa30: My PC also uses FOLDERINFO (folders = kind 1, files = kind 3 counts and size sum) without counting drive items (kind 4), and
        // FUN_0048b500 cannot find a root, so the disk text is empty. Fixed: previously the C# text "::drives:: · N drives" showed.
        let (counts, drive, right, hint) = if drives {
            (
                self.folder_info(index).0,
                String::new(),
                String::new(),
                String::new(),
            )
        } else {
            self.folder_info(index)
        };
        let selected = !self.panes[index].selected.is_empty();
        let counts = counts.replace("<c000000>", &hex("lfoldersubtext1"));
        let (right, right_color) = if selected {
            (right, skin_color(skin, "lselinfotext", base))
        } else {
            (right.replace("<c000000>", &hex("ldisksubtext1")), base)
        };
        let inner = rect.shrink2(egui::vec2(6.0, 0.0));
        let (left, mut drive_galley, right) = ui.fonts_mut(|fonts| {
            (
                fonts.layout_job(skin_markup_job(&counts, base, back)),
                fonts.layout_no_wrap(
                    drive.clone(),
                    egui::FontId::proportional(super::BASE_TEXT_SIZE),
                    base,
                ),
                fonts.layout_job(skin_markup_job(&right, right_color, back)),
            )
        });
        if inner.width() - left.size().x - right.size().x - 18.0 <= drive_galley.size().x {
            drive_galley = ui.fonts_mut(|fonts| {
                fonts.layout_no_wrap(
                    String::new(),
                    egui::FontId::proportional(super::BASE_TEXT_SIZE),
                    base,
                )
            });
        }
        let middle = |height: f32| rect.top() + ((rect.height() - 1.0 - height) / 2.0).floor();
        let right_rect = egui::Rect::from_min_size(
            egui::pos2(inner.right() - 3.0 - right.size().x, middle(right.size().y)),
            right.size(),
        );
        let drive_rect = egui::Rect::from_min_size(
            egui::pos2(
                right_rect.left() - 6.0 - drive_galley.size().x,
                middle(drive_galley.size().y),
            ),
            drive_galley.size(),
        );
        let left_rect =
            egui::Rect::from_min_size(egui::pos2(inner.left(), middle(left.size().y)), left.size());
        // Fixed: on a narrow pane FOLDERINFO was drawn over the free space text on the right. It is clipped before the right text (before the drive text when present).
        let left_limit = if drive_galley.size().x > 0.0 {
            drive_rect.left()
        } else {
            right_rect.left()
        } - 6.0;
        let left_clip = egui::Rect::from_min_max(
            rect.min,
            egui::pos2(left_limit.max(rect.left()), rect.bottom()),
        )
        .intersect(rect);
        let left_rect = left_rect.intersect(left_clip);
        painter.with_clip_rect(left_clip).galley(
            egui::pos2(inner.left(), middle(left.size().y)),
            left,
            base,
        );
        // Original +0x344 (FUN_00482700 red bold, FUN_00487588): "H" when this pane shows hidden files (setting +0x130 + side), otherwise empty.
        // Position = FOLDERINFO left + width + 1. Bold face ("bold" family, Segoe UI Bold).
        if self.panes[index].show_hidden {
            let galley = ui.fonts_mut(|fonts| {
                fonts.layout_no_wrap(
                    "H".into(),
                    egui::FontId::new(
                        super::BASE_TEXT_SIZE,
                        egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into()),
                    ),
                    Color32::from_rgb(0xFF, 0, 0),
                )
            });
            painter.galley(
                egui::pos2(left_rect.right() + 1.0, middle(galley.size().y)),
                galley,
                Color32::from_rgb(0xFF, 0, 0),
            );
        }
        painter.galley(drive_rect.min, drive_galley, base);
        painter.galley(right_rect.min, right, right_color);
        let local =
            !drives && self.panes[index].archive.is_none() && self.panes[index].remote.is_none();
        let sense = if local {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let folder = ui
            .interact(
                left_rect,
                egui::Id::new(("ndr-skin-folder-info", index)),
                sense,
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let disk = ui
            .interact(
                drive_rect.union(right_rect),
                egui::Id::new(("ndr-skin-disk-info", index)),
                sense,
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let disk = if hint.is_empty() {
            disk
        } else {
            disk.on_hover_text(hint)
        };
        let target = if folder.clicked() {
            Some(self.panes[index].path.clone())
        } else if disk.clicked() {
            self.panes[index]
                .path
                .ancestors()
                .last()
                .map(Path::to_path_buf)
        } else {
            None
        };
        if let Some(target) = target {
            self.active = index;
            if let Err(error) = (self.system.run_verb)(&target, "properties") {
                self.status = error;
            }
        }
    }

    /// Width of the skin vertical bar (original FUN_00486eec: bar width = scrollbg image width). Used only when all three images (scrollbg, scrollbtn, scrollthumb) exist.
    pub(super) fn skin_scrollbar_width(&mut self, ctx: &egui::Context, skin: &Skin) -> Option<f32> {
        let file = |key: &str| skin.values.get(&format!("list.{key}")).cloned();
        let background = self.toolbar_icon(ctx, &file("scrollbg")?)?;
        let _ = self.toolbar_icon(ctx, &file("scrollbtn")?)?;
        let _ = self.toolbar_icon(ctx, &file("scrollthumb")?)?;
        Some(background.size_vec2().x)
    }

    /// Original TNXScrollBar.Paint (0x7cec0c, vertical): stretches the scrollbg background over the whole bar; the up/down buttons are scrollbtn (left half normal, right half pressed,
    /// flipped for the down button, length = image height); the thumb is scrollthumb top 8, middle 8 repeated, bottom 8. Buttons move one line, the track outside the thumb one page,
    /// repeating every 80 ms while held (DoScrollTimer), and the thumb is dragged. Returns the changed position.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn skin_vertical_scrollbar(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        skin: &Skin,
        id: egui::Id,
        rect: egui::Rect,
        offset: f32,
        content: f32,
        viewport: f32,
        line: f32,
    ) -> Option<f32> {
        let file = |key: &str| skin.values.get(&format!("list.{key}")).cloned();
        let background = self.toolbar_icon(ctx, &file("scrollbg")?)?;
        let buttons = self.toolbar_icon(ctx, &file("scrollbtn")?)?;
        let thumb = self.toolbar_icon(ctx, &file("scrollthumb")?)?;
        let painter = ui.painter().with_clip_rect(rect);
        let whole = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
        painter.image(background.id(), rect, whole, Color32::WHITE);
        let button = buttons.size_vec2().y;
        let half = buttons.size_vec2().x / 2.0;
        let max = (content - viewport).max(0.0);
        let (thumb_top, length) = scrollbar_thumb(
            rect.height(),
            rect.width(),
            button,
            offset,
            content,
            viewport,
        );
        let thumb_rect = egui::Rect::from_min_size(
            egui::pos2(rect.left(), rect.top() + thumb_top),
            egui::vec2(rect.width(), length),
        );
        // Register the track first and the buttons and thumb later so they take the pointer first.
        let track = ui.interact(rect, id.with("track"), egui::Sense::click_and_drag());
        let up = ui.interact(
            egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), button)),
            id.with("up"),
            egui::Sense::click_and_drag(),
        );
        let down = ui.interact(
            egui::Rect::from_min_size(
                egui::pos2(rect.left(), rect.bottom() - button),
                egui::vec2(rect.width(), button),
            ),
            id.with("down"),
            egui::Sense::click_and_drag(),
        );
        let grip = ui.interact(thumb_rect, id.with("thumb"), egui::Sense::drag());
        for (response, flip) in [(&up, false), (&down, true)] {
            let pressed = response.is_pointer_button_down_on() && response.hovered();
            let (u0, u1) = if pressed { (0.5, 1.0) } else { (0.0, 0.5) };
            let uv = if flip {
                egui::Rect::from_min_max(egui::pos2(u0, 1.0), egui::pos2(u1, 0.0))
            } else {
                egui::Rect::from_min_max(egui::pos2(u0, 0.0), egui::pos2(u1, 1.0))
            };
            painter.image(
                buttons.id(),
                egui::Rect::from_min_size(response.rect.min, egui::vec2(half, button)),
                uv,
                Color32::WHITE,
            );
        }
        let size = thumb.size_vec2();
        let piece = |source: f32, height: f32, at: f32| {
            let uv = egui::Rect::from_min_max(
                egui::pos2(0.0, source / size.y),
                egui::pos2(1.0, (source + height) / size.y),
            );
            painter.image(
                thumb.id(),
                egui::Rect::from_min_size(
                    egui::pos2(rect.left(), thumb_rect.top() + at),
                    egui::vec2(size.x, height),
                ),
                uv,
                Color32::WHITE,
            );
        };
        if length > 16.0 {
            if length < 24.0 {
                piece(8.0, length - 16.0, 8.0);
            } else {
                let mut at = 8.0;
                while at <= length - 16.0 {
                    piece(8.0, 8.0, at);
                    at += 8.0;
                }
                piece(8.0, 8.0, length - 16.0);
            }
        }
        piece(0.0, 8.0, 0.0);
        piece(size.y - 8.0, 8.0, length - 8.0);
        // Drag: keeps the grab offset (from the thumb top to the pointer) and moves the thumb position.
        // Original ThumbMoved 0x7cf9f4: thumb top = pointer − grab, kept between the buttons; position = range × offset / (usable length)
        // with integer division (truncated), the far end giving the last position; Scroll 0x7cfc14 clamps it to [min, max − page + 1].
        // Previously the position was rounded.
        let grab_id = id.with("grab");
        let pointer = ui.input(|i| i.pointer.interact_pos());
        if grip.drag_started() {
            if let Some(p) = pointer {
                ui.data_mut(|d| d.insert_temp(grab_id, p.y - thumb_rect.top()));
            }
        }
        if grip.dragged() {
            let grab = ui
                .data(|d| d.get_temp::<f32>(grab_id))
                .unwrap_or(length / 2.0);
            let usable = rect.height() - 2.0 * button - length;
            if let (Some(p), true) = (pointer, usable > 0.0) {
                let fraction = ((p.y - grab - rect.top() - button) / usable).clamp(0.0, 1.0);
                return Some((fraction * max).floor());
            }
            return None;
        }
        // Buttons and track: once on press, then every 80 ms after 300 ms while held. Fixed: previously every 80 ms from the start, which scrolled too fast.
        let repeat_id = id.with("repeat");
        let held = match scroll_hold(
            ui,
            id,
            [(&up, -line), (&down, line)],
            &track,
            thumb_rect,
            pointer,
        ) {
            HoldStep::Paused => return None,
            HoldStep::Step(step) => Some(step),
            HoldStep::Track => pointer.map(|p| {
                if p.y < thumb_rect.top() {
                    -viewport
                } else {
                    viewport
                }
            }),
            HoldStep::None => None,
        };
        let Some(step) = held else {
            ui.data_mut(|d| d.remove::<(f64, bool)>(repeat_id));
            return None;
        };
        // TNXScrollBar MouseDown(0x7ce8b8): one step at once, timer 300 ms; DoScrollTimer(0x7ce734) then 80 ms.
        let now = ui.input(|i| i.time);
        let state = ui.data(|d| d.get_temp::<(f64, bool)>(repeat_id));
        let wait = if state.is_some_and(|(_, repeated)| repeated) {
            0.08
        } else {
            0.3
        };
        let due = state.is_none_or(|(last, _)| now - last >= wait);
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs_f64(wait));
        if !due {
            return None;
        }
        ui.data_mut(|d| d.insert_temp(repeat_id, (now, state.is_some())));
        let next = (offset + step).clamp(0.0, max);
        (next != offset).then_some(next)
    }

    /// Original TNXScrollBar.Paint (0x7cec0c, horizontal): the background tiles scrollbg rotated clockwise along the bar (FUN_007cdfc0),
    /// the left button rotates half of scrollbtn counterclockwise (FUN_007ce0e4) and the right button clockwise (pressed uses the right half).
    /// The thumb is rotated clockwise too, so the image top 8 ends up at the right end and the bottom 8 at the left end. One button press = `line`, the track = `viewport`, the thumb drags.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn skin_horizontal_scrollbar(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        skin: &Skin,
        id: egui::Id,
        rect: egui::Rect,
        offset: f32,
        content: f32,
        viewport: f32,
        line: f32,
    ) -> Option<f32> {
        let file = |key: &str| skin.values.get(&format!("list.{key}")).cloned();
        let background = self.toolbar_icon(ctx, &file("scrollbg")?)?;
        let buttons = self.toolbar_icon(ctx, &file("scrollbtn")?)?;
        let thumb = self.toolbar_icon(ctx, &file("scrollthumb")?)?;
        let painter = ui.painter().with_clip_rect(rect);
        let whole = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
        let bg = background.size_vec2();
        let mut x = rect.left();
        while x < rect.right() && bg.y > 0.0 {
            rotated_image(
                &painter,
                background.id(),
                egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(bg.y, bg.x)),
                whole,
                true,
            );
            x += bg.y;
        }
        let button = buttons.size_vec2().y;
        let half = buttons.size_vec2().x / 2.0;
        let max = (content - viewport).max(0.0);
        let (thumb_left, length) = scrollbar_thumb(
            rect.width(),
            rect.height(),
            button,
            offset,
            content,
            viewport,
        );
        let thumb_rect = egui::Rect::from_min_size(
            egui::pos2(rect.left() + thumb_left, rect.top()),
            egui::vec2(length, rect.height()),
        );
        let track = ui.interact(rect, id.with("track"), egui::Sense::click_and_drag());
        let left = ui.interact(
            egui::Rect::from_min_size(rect.min, egui::vec2(button, rect.height())),
            id.with("left"),
            egui::Sense::click_and_drag(),
        );
        let right = ui.interact(
            egui::Rect::from_min_size(
                egui::pos2(rect.right() - button, rect.top()),
                egui::vec2(button, rect.height()),
            ),
            id.with("right"),
            egui::Sense::click_and_drag(),
        );
        let grip = ui.interact(thumb_rect, id.with("thumb"), egui::Sense::drag());
        for (response, clockwise) in [(&left, false), (&right, true)] {
            let pressed = response.is_pointer_button_down_on() && response.hovered();
            let uv = if pressed {
                egui::Rect::from_min_max(egui::pos2(0.5, 0.0), egui::pos2(1.0, 1.0))
            } else {
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(0.5, 1.0))
            };
            rotated_image(
                &painter,
                buttons.id(),
                egui::Rect::from_min_size(response.rect.min, egui::vec2(button, half)),
                uv,
                clockwise,
            );
        }
        let size = thumb.size_vec2();
        let piece = |source: f32, width: f32, at: f32| {
            let uv = egui::Rect::from_min_max(
                egui::pos2(0.0, source / size.y),
                egui::pos2(1.0, (source + width) / size.y),
            );
            rotated_image(
                &painter,
                thumb.id(),
                egui::Rect::from_min_size(
                    egui::pos2(thumb_rect.left() + at, rect.top()),
                    egui::vec2(width, size.x),
                ),
                uv,
                true,
            );
        };
        if length > 16.0 {
            if length < 24.0 {
                piece(8.0, length - 16.0, 8.0);
            } else {
                let mut at = 8.0;
                while at <= length - 16.0 {
                    piece(8.0, 8.0, at);
                    at += 8.0;
                }
                piece(8.0, 8.0, length - 16.0);
            }
        }
        piece(size.y - 8.0, 8.0, 0.0);
        piece(0.0, 8.0, length - 8.0);
        let grab_id = id.with("grab");
        let pointer = ui.input(|i| i.pointer.interact_pos());
        if grip.drag_started() {
            if let Some(p) = pointer {
                ui.data_mut(|d| d.insert_temp(grab_id, p.x - thumb_rect.left()));
            }
        }
        if grip.dragged() {
            let grab = ui
                .data(|d| d.get_temp::<f32>(grab_id))
                .unwrap_or(length / 2.0);
            let usable = rect.width() - 2.0 * button - length;
            if let (Some(p), true) = (pointer, usable > 0.0) {
                let fraction = ((p.x - grab - rect.left() - button) / usable).clamp(0.0, 1.0);
                // Same as the vertical bar: ThumbMoved 0x7cf9f4 truncates.
                return Some((fraction * max).floor());
            }
            return None;
        }
        let repeat_id = id.with("repeat");
        let held = match scroll_hold(
            ui,
            id,
            [(&left, -line), (&right, line)],
            &track,
            thumb_rect,
            pointer,
        ) {
            HoldStep::Paused => return None,
            HoldStep::Step(step) => Some(step),
            HoldStep::Track => pointer.map(|p| {
                if p.x < thumb_rect.left() {
                    -viewport
                } else {
                    viewport
                }
            }),
            HoldStep::None => None,
        };
        let Some(step) = held else {
            ui.data_mut(|d| d.remove::<(f64, bool)>(repeat_id));
            return None;
        };
        // TNXScrollBar MouseDown(0x7ce8b8): one step at once, timer 300 ms; DoScrollTimer(0x7ce734) then 80 ms.
        let now = ui.input(|i| i.time);
        let state = ui.data(|d| d.get_temp::<(f64, bool)>(repeat_id));
        let wait = if state.is_some_and(|(_, repeated)| repeated) {
            0.08
        } else {
            0.3
        };
        let due = state.is_none_or(|(last, _)| now - last >= wait);
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs_f64(wait));
        if !due {
            return None;
        }
        ui.data_mut(|d| d.insert_temp(repeat_id, (now, state.is_some())));
        let next = (offset + step).clamp(0.0, max);
        (next != offset).then_some(next)
    }

    /// Original list row color set (skin theme).
    pub(super) fn original_list_colors(&self) -> ListColors {
        let c = |key: &str| self.basic_list_color(key);
        ListColors {
            flat: self.settings.text_ref("Theme", ndr::styles::DEFAULT_THEME) == "GitHub",
            back: c("NXBACK"),
            select: c("NXSELECT"),
            size: c("NXSIZE"),
            readonly: c("NXREADONLY"),
            hidden: c("NXHIDDEN"),
            mb: c("NXMB"),
            gb: c("NXGB"),
            time: c("NXTIME"),
            attr: c("NXATTR"),
            desc: c("NXDESC"),
        }
    }

    /// Use the configured palette slot, falling back to NDR’s native palette.
    pub(super) fn basic_list_color(&self, key: &str) -> Color32 {
        let color = self.raw_basic_list_color(key);
        // Preserve user maps on disk and the chosen surface. Adapt only
        // text roles in Classic; structural colors remain user-defined.
        if ndr::styles::canonical_theme_name(
            self.settings.text_ref("Theme", ndr::styles::DEFAULT_THEME),
        ) == "Classic"
        {
            let bg = match key {
                "NXFORE" | "NXFOLDER" | "NXDRIVE" | "NXREADONLY" | "NXHIDDEN" | "NXDESC"
                | "NXMB" | "NXGB" | "NXSIZE" | "NXTIME" | "NXATTR" => Some("NXBACK"),
                "NXTFORE" | "NXTOPENED" | "NXTFOCUSED" | "NXTHINT" => Some("NXTBACK"),
                _ => None,
            };
            if let Some(bg) = bg {
                return classic_text_color(color, self.raw_basic_list_color(bg), 5.5);
            }
        }
        color
    }

    fn raw_basic_list_color(&self, key: &str) -> Color32 {
        let (_, nexus) = self.color_maps();
        nexus
            .and_then(|map| map.get(key))
            .and_then(|v| v.as_str())
            .and_then(ndr::styles::parse_color)
            .or_else(|| {
                ndr::styles::theme_element_color(
                    self.settings.text_ref("Theme", ndr::styles::DEFAULT_THEME),
                    key,
                )
                .and_then(ndr::styles::parse_color)
            })
            .map(|[r, g, b, _]| Color32::from_rgb(r, g, b))
            .unwrap_or(Color32::BLACK)
    }

    /// Original TNXFileListView.DrawListHeader (0x7e2274, Details): height = list font height + 8 (CMFontChanged), background is the list color,
    /// column names from left + 5 (one line, ellipsis on overflow) in NXFORE x 0.4 + NXBACK x 0.6; the sort column uses x 0.6 with a 5x3 triangle at the top center
    /// (descending ▼, ascending ▲, x 0.3). A vertical line NXLINE x 0.3 + NXBACK x 0.7 at each column's right end. Returns the sort mode of the clicked column
    /// (original Click 0x7e28bc: in Details, a click above the header bottom (+0x3b4) walks the visible columns from GetListHeaderWidth − scroll (+0x378)
    /// and fires OnHeaderClick (+0x2f0) with the column under the pointer).
    pub(super) fn skin_list_header(
        &self,
        ui: &mut egui::Ui,
        index: usize,
        columns: &[(super::list_view::DetailColumn, String, f32)],
        widths: &[Option<f32>],
        font: egui::FontId,
        scroll_x: f32,
    ) -> Option<&'static str> {
        let (back, fore, line) = (
            self.basic_list_color("NXBACK"),
            self.basic_list_color("NXFORE"),
            self.basic_list_color("NXLINE"),
        );
        // Font height = Canvas.TextHeight (GDI tmHeight, see list_text_height): Tahoma 16 px gives 19 + 8 = 27 like the captured original (was 28).
        let gdi = self
            .list_text_height()
            .filter(|_| (font.size - self.list_font_size).abs() < 0.01);
        let height = gdi.unwrap_or_else(|| ui.fonts_mut(|f| f.row_height(&font)).ceil()) + 8.0;
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), height),
            egui::Sense::hover(),
        );
        let painter = ui.painter().with_clip_rect(rect);
        painter.rect_filled(rect, 0.0, back);
        let current = self.side_text(index, "SortMode", "Name");
        let descending = self.side_flag(index, "SortDescending", false);
        // Original DrawListHeader (0x7e2274): columns start at GetListHeaderWidth - horizontal position (0x378).
        let mut x = rect.left() - scroll_x;
        let mut clicked = None;
        // The original draws the header from GetListHeaderWidth. The NDR name cell contains that head, so the name cell text goes after the head width + 5 (same spot as the name text).
        let lead = Self::list_header_width(self.settings.flag("ShowIcons", true));
        for (i, ((column, title, _), width)) in columns.iter().zip(widths).enumerate() {
            let Some(width) = *width else { continue };
            let cell = egui::Rect::from_min_max(
                egui::pos2(x, rect.top()),
                egui::pos2(x + width, rect.bottom()),
            );
            let start = if *column == super::list_view::DetailColumn::Name {
                lead
            } else {
                0.0
            };
            let text = egui::Rect::from_min_max(egui::pos2(x + start + 5.0, rect.top()), cell.max);
            let mode = column.sort_mode();
            let sorted = mode.is_some() && mode == Some(current.as_str());
            let color = mix_color(fore, back, if sorted { 0.6 } else { 0.4 });
            let color = if ndr::styles::canonical_theme_name(
                self.settings.text_ref("Theme", ndr::styles::DEFAULT_THEME),
            ) == "Classic"
            {
                classic_text_color(color, back, 5.5)
            } else {
                color
            };
            if sorted {
                let mark = mix_color(fore, back, 0.3);
                let x0 = (text.left() + ((text.width() as i32) >> 1) as f32 - 2.0).floor();
                for row in 0..3 {
                    let (start, count) = (row as f32, 5 - 2 * row);
                    let y = if descending {
                        rect.top() + row as f32
                    } else {
                        rect.top() + 2.0 - row as f32
                    };
                    painter.rect_filled(
                        egui::Rect::from_min_size(
                            egui::pos2(x0 + start, y),
                            egui::vec2(count as f32, 1.0),
                        ),
                        0.0,
                        mark,
                    );
                }
            }
            let mut job =
                egui::text::LayoutJob::simple_singleline(title.clone(), font.clone(), color);
            job.wrap = egui::text::TextWrapping {
                max_width: text.width().max(0.0),
                max_rows: 1,
                break_anywhere: true,
                overflow_character: Some('…'),
            };
            let galley = ui.fonts_mut(|f| f.layout_job(job));
            painter.galley(
                egui::pos2(
                    text.left(),
                    rect.top() + ((rect.height() - galley.size().y) / 2.0).floor(),
                ),
                galley,
                color,
            );
            painter.vline(
                cell.right() - 0.5,
                rect.y_range(),
                egui::Stroke::new(1.0_f32, mix_color(line, back, 0.3)),
            );
            let hit = cell.intersect(rect);
            if hit.width() > 0.0
                && ui
                    .interact(
                        hit,
                        egui::Id::new(("ndr-skin-header", index, i)),
                        egui::Sense::click(),
                    )
                    .clicked()
            {
                clicked = mode;
            }
            x = cell.right();
        }
        clicked
    }

    /// Original drive button row (skin theme, sdrivebtns: FUN_004825d8 height 22, buttons FUN_00483108, colors FUN_004895fc, drawing FUN_0048bbcc).
    /// Background ldrivesback, bottom line ldrivesframe, per drive a TNXImageButton (left = index x 36, width 36, height 20) with the small shell icon and "C:",
    /// text ldrivestext, hover ldriveshot. A click moves this pane to that drive (FUN_0048bdb4).
    pub(super) fn skin_drive_bar(
        &mut self,
        ui: &mut egui::Ui,
        index: usize,
        ctx: &egui::Context,
        skin: &Skin,
    ) {
        if !self.settings.flag("ShowDriveButtons", false) {
            return;
        }
        let drives = self.drive_button_list();
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), DRIVE_BAR_HEIGHT),
            egui::Sense::hover(),
        );
        let painter = ui.painter().with_clip_rect(rect);
        painter.rect_filled(
            rect,
            0.0,
            skin_color(skin, "ldrivesback", Color32::from_gray(0x20)),
        );
        painter.hline(
            rect.x_range(),
            rect.bottom() - 0.5,
            egui::Stroke::new(
                1.0_f32,
                skin_color(skin, "ldrivesframe", Color32::from_gray(0x1A)),
            ),
        );
        let (text, hot) = (
            skin_color(skin, "ldrivestext", Color32::from_gray(0xCC)),
            skin_color(skin, "ldriveshot", Color32::WHITE),
        );
        let mut chosen = None;
        for (i, (root, tip)) in drives.iter().enumerate() {
            let button = egui::Rect::from_min_size(
                rect.min + egui::vec2(i as f32 * 36.0, 0.0),
                egui::vec2(36.0, 20.0),
            );
            let response = ui.interact(
                button,
                egui::Id::new(("ndr-skin-drive", index, i)),
                egui::Sense::click(),
            );
            let label = root
                .to_string_lossy()
                .trim_end_matches(['\\', '/'])
                .to_owned();
            let font = egui::FontId::proportional(super::BASE_TEXT_SIZE);
            let label_color = if response.hovered() { hot } else { text };
            let caption =
                ui.fonts_mut(|f| f.layout_no_wrap(label.clone(), font.clone(), label_color));
            // Original TNXImageButton.Paint (text layout 1, spacing +0x1f4 = 2, image 16x16): image x = (width - (spacing + text width + image width)) div 2,
            // text x = image x + image width + spacing, both vertically centered ((height - height) div 2). Without an image the image width is 0.
            let icon = self.drive_icon(ctx, root);
            let icon_width = if icon.is_some() { 16.0 } else { 0.0 };
            let image_x = button.left()
                + ((button.width() - (2.0 + caption.size().x.round() + icon_width)) / 2.0).trunc();
            if let Some(icon) = icon {
                let whole = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
                // Original TNXImageButton: while pressed only the image is x 0.6 (the text is drawn after it).
                let tint = if response.is_pointer_button_down_on() && response.hovered() {
                    Color32::from_gray(153)
                } else {
                    Color32::WHITE
                };
                painter.image(
                    icon.id(),
                    egui::Rect::from_min_size(
                        egui::pos2(
                            image_x,
                            button.top() + ((button.height() - 16.0) / 2.0).trunc(),
                        ),
                        egui::vec2(16.0, 16.0),
                    ),
                    whole,
                    tint,
                );
            }
            let text_pos = egui::pos2(
                image_x + icon_width + 2.0,
                button.top() + ((button.height() - caption.size().y) / 2.0).trunc(),
            );
            painter.galley(text_pos, caption, label_color);
            let response = response.on_hover_text(tip);
            if response.secondary_clicked() {
                self.active = index;
                self.request_shell_menu(ctx, vec![root.clone()]);
            } else if response.clicked() {
                chosen = Some(root.clone());
            }
        }
        if let Some(root) = chosen {
            self.active = index;
            self.navigate_drive(index, root);
        }
    }

    /// Height of the original file info bar (FUN_00482d44): 0 when hidden, 40 with the extension info row (sextinfobar), otherwise 20.
    pub(super) fn skin_file_info_height(&self) -> f32 {
        if !self.settings.flag("ShowFileInfoBar", true) {
            0.0
        } else if self.settings.flag("ShowExtensionInfoBar", false) {
            40.0
        } else {
            20.0
        }
    }

    /// Original file info bar (skin theme, FUN_00482d44 + colors FUN_00489c54): below the list, background lfileback, text lfiletext,
    /// first row label (0x34c) at left 6, top 3, height 14; second row (0x350) at top 22.
    pub(super) fn skin_file_info_bar(&mut self, ui: &mut egui::Ui, index: usize, skin: &Skin) {
        let height = self.skin_file_info_height();
        if height == 0.0 {
            return;
        }
        // Only the focused-file line is drawn by this skin.
        let texts = self.info_texts_for(index, [false, true, false]);
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), height),
            egui::Sense::hover(),
        );
        let painter = ui.painter().with_clip_rect(rect);
        let back = skin_color(skin, "lfileback", Color32::from_gray(0x3C));
        painter.rect_filled(rect, 0.0, back);
        let base = skin_color(skin, "lfiletext", Color32::from_gray(0xA2));
        let width = (rect.width() - 12.0).max(0.0);
        let mut job = skin_markup_job(&texts[1], base, back);
        job.wrap = egui::text::TextWrapping {
            max_width: width,
            max_rows: 1,
            break_anywhere: true,
            overflow_character: Some('…'),
        };
        let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
        let at = egui::pos2(
            rect.left() + 6.0,
            rect.top() + 3.0 + ((14.0 - galley.size().y) / 2.0).floor(),
        );
        let line = egui::Rect::from_min_size(at, egui::vec2(width, 14.0));
        painter.galley(at, galley, base);
        ui.interact(
            line,
            egui::Id::new(("ndr-skin-file-info", index)),
            egui::Sense::hover(),
        )
        .on_hover_text(ndr::markup::plain_text(&texts[1]));
    }

    /// Subfolder (or drive) list after clicking an address bar ">" or the leading ▼. An outside click or Esc closes it.
    fn skin_crumb_menu_ui(&mut self, ctx: &egui::Context, index: usize, just_opened: bool) {
        let Some((pane, folder, drives, position)) = self.skin_crumb_menu.clone() else {
            return;
        };
        if pane != index {
            return;
        }
        let children = self.poll_crumb_children(index, &folder, drives);
        // A remote cache miss may take a round trip. Keep the normal menu
        // open with a small loading row, instead of blocking input or
        // showing a misleading empty directory before the worker returns.
        if children.as_ref().is_some_and(|rows| rows.is_empty()) {
            self.close_crumb_menu(index);
            return;
        }
        // A breadcrumb popup is a fast list of subfolders, not an Explorer
        // thumbnail view. Avoid synchronous icon/COM/shell lookups for every
        // entry on the UI thread merely because the user clicked ">".
        let mut chosen = None;
        // Opened by a press that is still held (TrackPopupMenu from MouseDown): releasing over an item chooses it, releasing elsewhere keeps the menu.
        let (press_open, released) = (
            self.skin_crumb_press,
            ctx.input(|i| i.pointer.primary_released()),
        );
        // The original path label menu does not use the translucency of the TfMain menus (WS_EX_LAYERED in MenuDrawItem 0x42e518).
        super::keep_opaque(ctx, egui::Id::new(("ndr-skin-crumb-menu", index)));
        let area = egui::Area::new(egui::Id::new(("ndr-skin-crumb-menu", index)))
            .order(egui::Order::Foreground)
            .fixed_pos(position)
            .show(ctx, |ui| {
                // Original MenuMeasureItem (0x7ca4dc) and MenuDrawItem (0x7ca540): regardless of the skin, white background (0xFFFFFF) with text 0x0A0A0A; the selected row
                // has a gray (0x808080) background with white text. The icon (small shell icon) at left + 4, text at left + 4 + 0x14 (DT_SINGLELINE | DT_VCENTER),
                // width = text width + 0x1C. The border is the Windows menu border.
                let font = egui::TextStyle::Button.resolve(ui.style());
                let widest = children
                    .as_ref()
                    .map_or(100.0, |rows| rows.menu_width(ui, &font));
                let item_width = (widest + 28.0).ceil();
                let item_height = (ui.fonts_mut(|f| f.row_height(&font)) + 6.0)
                    .ceil()
                    .max(20.0);
                egui::Frame::new()
                    .fill(Color32::WHITE)
                    .stroke(egui::Stroke::new(1.0_f32, Color32::from_gray(0xA0)))
                    .inner_margin(egui::Margin::same(2))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        if let Some(children) = children.as_ref() {
                            egui::ScrollArea::vertical().max_height(400.0).show_rows(
                                ui,
                                item_height,
                                children.len(),
                                |ui, range| {
                                    for (child, header) in &children[range] {
                                        let (rect, response) = ui.allocate_exact_size(
                                            egui::vec2(item_width, item_height),
                                            egui::Sense::click(),
                                        );
                                        let selected = response.hovered();
                                        let (back, fore) = if selected {
                                            (Color32::from_gray(0x80), Color32::WHITE)
                                        } else {
                                            (Color32::WHITE, Color32::from_gray(0x0A))
                                        };
                                        ui.painter().rect_filled(rect, 0.0, back);
                                        let galley = ui.fonts_mut(|f| {
                                            f.layout_no_wrap(header.clone(), font.clone(), fore)
                                        });
                                        ui.painter().galley(
                                            egui::pos2(
                                                rect.left() + 24.0,
                                                rect.center().y - galley.size().y / 2.0,
                                            ),
                                            galley,
                                            fore,
                                        );
                                        if response.clicked()
                                            || (press_open && released && response.hovered())
                                        {
                                            chosen = Some(child.clone());
                                        }
                                    }
                                },
                            );
                        } else {
                            ui.allocate_ui_with_layout(
                                egui::vec2(item_width, item_height),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add_space(8.0);
                                    ui.add(
                                        egui::Spinner::new().size(14.0).color(Color32::DARK_GRAY),
                                    );
                                    ui.label(egui::RichText::new("...").color(Color32::DARK_GRAY));
                                },
                            );
                        }
                    });
            });
        let outside = !just_opened
            && !press_open
            && ctx.input(|i| i.pointer.any_click())
            && !area.response.hovered()
            && !area
                .response
                .rect
                .contains(ctx.input(|i| i.pointer.interact_pos()).unwrap_or(position));
        if let Some(child) = chosen {
            self.close_crumb_menu(index);
            let target = if self.panes[index].remote.is_some() {
                CrumbTarget::Remote(child.to_string_lossy().into_owned())
            } else {
                CrumbTarget::Local(child)
            };
            self.go_crumb(index, target);
        } else if outside || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.close_crumb_menu(index);
        }
    }
}
