//! C# MainWindow.Toolbar: BuildMainToolbar (left group + right group, separators, quick search field, command buttons), GetToolbarLabel,
//! RefreshMainToolbarIcons (skin images 18x18, text when missing), ApplyMainToolbarButtonVisibility, ExecuteToolbarCommandAsync.
use super::*;
use ndr::commands::{ToolbarItem, ToolbarKind};

const LEGACY_TOOLBAR_CELLS: usize = 10;
const LEGACY_PLACEHOLDER_INDEX: usize = 9;

// Regenerated concept atlases include all eleven commands. Every theme
// uses the same artwork, including the separate Videos and Downloads cells.
const CONCEPT_ICON_NAMES: [&str; 11] = [
    "tb_back.png",
    "tb_forward.png",
    "tb_desktop.png",
    "tb_documents.png",
    "tb_pictures.png",
    "tb_music.png",
    "tb_videos.png",
    "tb_downloads.png",
    "tb_recyclebin.png",
    "tb_favorites.png",
    "tb_addpath.png",
];
const CONCEPT_CELL: usize = 32;
const CONCEPT_WIDTH: usize = CONCEPT_CELL * CONCEPT_ICON_NAMES.len();

pub(super) struct ToolbarSetTextures {
    id: u8,
    textures: Option<Vec<egui::TextureHandle>>,
}

fn concept_icon_index(icon: &str) -> Option<usize> {
    // An explicit custom path supplied by toolbar.xml keeps its own image.
    CONCEPT_ICON_NAMES
        .iter()
        .position(|name| name.eq_ignore_ascii_case(icon))
}

fn decode_concept_atlas(path: &Path) -> Result<Vec<Vec<u8>>, String> {
    let (w, h, rgba) = decode_png(path)?;
    if w != CONCEPT_WIDTH || h != CONCEPT_CELL {
        return Err("Invalid toolbar concept atlas dimensions".into());
    }
    let mut result = Vec::with_capacity(CONCEPT_ICON_NAMES.len());
    for i in 0..CONCEPT_ICON_NAMES.len() {
        let mut pixels = Vec::with_capacity(CONCEPT_CELL * CONCEPT_CELL * 4);
        for y in 0..CONCEPT_CELL {
            let start = (y * CONCEPT_WIDTH + i * CONCEPT_CELL) * 4;
            pixels.extend_from_slice(&rgba[start..start + CONCEPT_CELL * 4]);
        }
        if !pixels.chunks_exact(4).any(|p| p[3] >= 128) {
            return Err("Empty toolbar concept icon".into());
        }
        result.push(pixels);
    }
    Ok(result)
}

/// Entries of C# LanguageService.MenuKeys used by toolbar commands (createZip is not in the C# table).
fn menu_key(action: &str) -> Option<&'static str> {
    Some(match action {
        "historyBack" => "Menu.miHistoryBack",
        "historyForward" => "Menu.miHistoryForward",
        "goParent" => "Menu.miToParent",
        "newFolder" => "Menu.miNewFolder",
        "rename" => "Menu.miRename",
        "copyToOther" => "Menu.miCopyTo",
        "moveToOther" => "Menu.miMoveTo",
        "deleteRecycle" => "Menu.miDelete",
        "extractSelected" => "Menu.miArcExtract",
        "advancedRename" => "Menu.miAdvRename",
        "saveList" => "Menu.miSaveList",
        "split" => "Menu.miSplitFile",
        "join" => "Menu.miJoinFile",
        "desktop" => "Menu.miToDesktop",
        "documents" => "Menu.miToDocuments",
        "pictures" => "Menu.miToPictures",
        "music" => "Menu.miToMusic",
        "videos" => "Menu.miToVideos",
        "favorites" => "Menu.miFavorites",
        "addToFavorites" => "Menu.miAddToFavorites",
        "openRecycle" => "Menu.miRecycleBin",
        "search" => "Menu.miSearchFile",
        "browseFolder" => "Menu.miFolderTree",
        "toggleHidden" => "Menu.miShowHidden",
        "newTab" => "Menu.miNewTab",
        _ => return None,
    })
}

/// C# LanguageService.ToAccessText: "&&" -> '&', '&' -> '_' (access key), '_' -> "__".
pub(super) fn to_access_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                out.push('&');
            }
            '&' => out.push('_'),
            '_' => out.push_str("__"),
            other => out.push(other),
        }
    }
    out
}

/// How WPF access key text looks: the first '_' is only a marker, and "__" is one '_'.
pub(super) fn access_display(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    let mut marker_used = false;
    while let Some(c) = chars.next() {
        if c == '_' {
            if chars.peek() == Some(&'_') {
                chars.next();
                out.push('_');
                continue;
            }
            if !marker_used {
                marker_used = true;
                continue;
            }
        }
        out.push(c);
    }
    out
}

impl App {
    /// C# LanguageService.MenuText (section omitted): the language value (otherwise the fallback text) through ToAccessText.
    fn menu_access_text(&self, key: &str, fallback: &str) -> String {
        to_access_text(
            &self
                .language_pack
                .raw(key)
                .unwrap_or_else(|| fallback.to_owned()),
        )
    }

    /// C# GetToolbarLabel. The returned text is the C# button text as is (including the '_' access key).
    pub(super) fn toolbar_label(&self, item: &ToolbarItem) -> String {
        let language = &self.language_pack;
        if !item.caption.is_empty() {
            return language.translate_pair(&item.caption, &item.caption);
        }
        if let Some(command) = item.action.strip_prefix("user:") {
            // A UserCommand without a name (<name>) follows the function key cell rule (FUN_00479970: the name of "[name]command", for a program the file name without extension).
            let resource = |name: &str| language.raw(&format!("RES.{name}"));
            return super::user_commands::original_function_key_caption(command, &resource);
        }
        if let Some(name) = item.action.strip_prefix("function:") {
            let id = format!("#{name}");
            if let Some((canonical_id, command)) = function_key_editor::INTERNAL_COMMANDS
                .iter()
                .find(|(candidate, _)| candidate.eq_ignore_ascii_case(&id))
            {
                if !command.trim().is_empty() {
                    return function_key_editor::internal_command_caption(
                        language,
                        canonical_id,
                        command,
                    );
                }
            }
        }
        let action = item.action.as_str();
        let (ko_fallback, en_fallback) = match action {
            "historyBack" => ("뒤로", "Back"),
            "historyForward" => ("앞으로", "Forward"),
            "goParent" => ("상위", "Parent folder"),
            "newFolder" => ("새 폴더", "New folder"),
            "rename" => ("이름 변경", "Rename"),
            "copyToOther" => ("복사", "Copy"),
            "moveToOther" => ("이동", "Move"),
            "deleteToolbar" => ("삭제", "Delete"),
            "extractToolbar" => ("압축 풀기", "Extract"),
            "createZip" => ("ZIP 만들기", "Create ZIP"),
            "batchRename" => ("일괄 변경", "Batch rename"),
            "saveList" => ("목록 저장", "Export file list"),
            "split" => ("분할", "Split"),
            "join" => ("합치기", "Join"),
            "desktop" => ("바탕 화면", "Desktop"),
            "documents" => ("문서", "Documents"),
            "pictures" => ("사진", "Pictures"),
            "music" => ("음악", "Music"),
            "videos" => ("동영상", "Videos"),
            "downloads" => ("다운로드", "Downloads"),
            "favorites" => ("즐겨찾기", "Favorites"),
            "openRecycle" => ("휴지통", "Recycle Bin"),
            "search" => ("찾기", "Search"),
            "browseFolder" => ("폴더 선택", "Choose a folder"),
            "toggleHidden" => ("숨김 파일", "Show hidden items"),
            "newTab" => ("새 탭", "New tab"),
            "closeTab" => ("탭 닫기", "Close tab"),
            other => (other, other),
        };
        let fallback = if language.code.eq_ignore_ascii_case("ko") {
            ko_fallback
        } else {
            en_fallback
        };
        let menu_action = match action {
            "deleteToolbar" => "deleteRecycle",
            "extractToolbar" => "extractSelected",
            "batchRename" => "advancedRename",
            other => other,
        };
        let mut text = match menu_action {
            "createZip" => self
                .language_pack
                .text("NDR.UI_TOOLS_TOOLBAR_CREATE_ZIP", "Create ZIP"),
            "downloads" => self.language_pack.text("RES.FUNC_GOTODOWNLOADS", fallback),
            "addToFavorites" => self.menu_access_text("Menu.miAddToFavorites", "Add to Favorites"),
            "newTab" => self.menu_access_text("Menu.pmiNewTab", fallback),
            "closeTab" => self.menu_access_text("Menu.pmiCloseTab", fallback),
            other => {
                let translated = language.translate_pair(ko_fallback, en_fallback);
                // C# Menu(): the fallback text as is when not in MenuKeys (no ToAccessText).
                match menu_key(other) {
                    Some(key) => self.menu_access_text(key, &translated),
                    None => translated,
                }
            }
        };
        text = text.replace('&', "");
        let chars: Vec<char> = text.chars().collect();
        if chars.len() >= 3 && chars[1] == '.' && chars[2] == ' ' && chars[0].is_alphanumeric() {
            text = chars[3..].iter().collect();
        }
        text
    }

    /// C# ApplyMainToolbarButtonVisibility.
    pub(super) fn toolbar_button_visible(&self, action: &str) -> bool {
        match action {
            "deleteToolbar" => self.settings.flag("ShowDeleteToolbarButton", true),
            "newTab" | "closeTab" => {
                self.settings.flag("UseTabs", true)
                    || !self.panes[self.active].remote_tabs.is_empty()
            }
            _ => true,
        }
    }

    /// Apply the View menu choice immediately without rebuilding the file
    /// panes, touching the customized toolbar, or waiting for Settings OK.
    pub(super) fn apply_toolbar_icon_set(&mut self, value: &str, ctx: &egui::Context) {
        if ndr::commands::toolbar_icon_set_id(value).is_none() {
            return;
        }
        if self
            .settings
            .text_ref("ToolbarIconSet", ndr::commands::DEFAULT_TOOLBAR_ICON_SET)
            == value
        {
            return;
        }
        self.settings.set_text("ToolbarIconSet", value);
        self.ensure_toolbar_set(ctx);
        self.save();
        ctx.request_repaint();
    }

    /// Keep a single canonical 32px texture per icon; size changes only
    /// affect layout and sampling, not the texture cache or file panes.
    pub(super) fn apply_toolbar_icon_size(&mut self, size: u32, ctx: &egui::Context) {
        if !matches!(size, 16 | 24 | 32) || self.settings.toolbar_icon_size() == size {
            return;
        }
        self.settings
            .values
            .insert("ToolbarIconSize".into(), serde_json::json!(size));
        self.save();
        ctx.request_repaint();
    }

    pub(super) fn toolbar_height(&self) -> f32 {
        self.settings.toolbar_icon_size() as f32 + 16.0
    }

    /// Cache one selected concept set only, sharing its textures across
    /// themes and releasing them when the style changes. A missing or
    /// damaged selected atlas falls back to style 01, never the retired
    /// legacy toolbar; keep the user's saved preference unchanged.
    fn ensure_toolbar_set(&mut self, ctx: &egui::Context) -> bool {
        let id = ndr::commands::toolbar_icon_set_id(
            self.settings
                .text_ref("ToolbarIconSet", ndr::commands::DEFAULT_TOOLBAR_ICON_SET),
        )
        .unwrap_or(1);
        if !self
            .toolbar_set_textures
            .as_ref()
            .is_some_and(|set| set.id == id)
        {
            let dir = self.resources.join("Skins").join("toolbar-sets");
            let tiles = decode_concept_atlas(&dir.join(format!("{id:02}.png"))).or_else(|error| {
                if id == 1 {
                    Err(error)
                } else {
                    decode_concept_atlas(&dir.join("01.png"))
                }
            });
            let textures = tiles.ok().map(|tiles| {
                tiles
                    .into_iter()
                    .enumerate()
                    .map(|(i, pixels)| {
                        ctx.load_texture(
                            format!("toolbar-concept:{id:02}:{i}"),
                            egui::ColorImage::from_rgba_unmultiplied(
                                [CONCEPT_CELL, CONCEPT_CELL],
                                &pixels,
                            ),
                            egui::TextureOptions::LINEAR,
                        )
                    })
                    .collect()
            });
            self.toolbar_set_textures = Some(ToolbarSetTextures { id, textures });
        }
        self.toolbar_set_textures
            .as_ref()
            .is_some_and(|set| set.textures.is_some())
    }

    /// C# RefreshMainToolbarIcons: images from the current theme's skin (NexusFileSkinService.LoadImage); None when missing or unreadable (text button).
    pub(super) fn toolbar_icon(
        &mut self,
        ctx: &egui::Context,
        icon: &str,
    ) -> Option<egui::TextureHandle> {
        if icon.is_empty() {
            return None;
        }
        if let Some(index) = concept_icon_index(icon) {
            if self.ensure_toolbar_set(ctx) {
                if let Some(texture) = self
                    .toolbar_set_textures
                    .as_ref()
                    .and_then(|set| set.textures.as_ref())
                    .and_then(|textures| textures.get(index))
                {
                    return Some(texture.clone());
                }
            }
            // Do not resurrect the removed default style. The caller may
            // use a neutral missing-icon placeholder or the command label.
            return None;
        }
        let theme = self.settings.text("Theme", ndr::styles::DEFAULT_THEME);
        let key = format!("{theme}|{icon}");
        if let Some(cached) = self.toolbar_icons.get(&key) {
            return cached.clone();
        }
        let skin = self.current_skin();
        let texture = if icon.eq_ignore_ascii_case("tb_noimage.png") {
            // The legacy strip remains a compatibility resource for
            // custom commands without artwork. Decode only its placeholder,
            // not the other nine retired toolbar icons.
            skin.as_ref()
                .and_then(|s| s.image_path("toolbar-icons.png"))
                .and_then(|p| decode_png(&p).ok())
                .and_then(|(w, h, rgba)| {
                    if w == 0 || h == 0 || w % LEGACY_TOOLBAR_CELLS != 0 {
                        return None;
                    }
                    let cell = w / LEGACY_TOOLBAR_CELLS;
                    let mut pixels = Vec::with_capacity(cell * h * 4);
                    for y in 0..h {
                        let start = (y * w + LEGACY_PLACEHOLDER_INDEX * cell) * 4;
                        pixels.extend_from_slice(&rgba[start..start + cell * 4]);
                    }
                    Some(ctx.load_texture(
                        format!("toolbar:{key}"),
                        normalized_placeholder_icon(cell, h, &pixels),
                        egui::TextureOptions::LINEAR,
                    ))
                })
        } else {
            skin.and_then(|s| s.image_path(icon))
                .and_then(|p| decode_png(&p).ok())
                .map(|(w, h, rgba)| {
                    ctx.load_texture(
                        format!("toolbar:{key}"),
                        egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba),
                        egui::TextureOptions::LINEAR,
                    )
                })
        };
        self.toolbar_icons.insert(key, texture.clone());
        texture
    }

    /// Original skin of the current theme (black, classic). conf.ini is reread only when the theme changes. For names that are not original skins or unreadable skins,
    /// the original default black (Black) is used.
    pub(super) fn current_skin(&mut self) -> Option<ndr::styles::Skin> {
        let theme = self.settings.text_ref("Theme", ndr::styles::DEFAULT_THEME);
        if self.skin_cache.as_ref().map(|(name, _)| name.as_str()) != Some(theme) {
            let folder = self.resources.join("Skins");
            let skin = ndr::styles::Skin::load(&folder, theme)
                .ok()
                .or_else(|| ndr::styles::Skin::load(&folder, "Nexus").ok());
            self.skin_cache = Some((theme.to_owned(), skin));
        }
        self.skin_cache.as_ref().and_then(|(_, skin)| skin.clone())
    }

    /// BMP images of the original skin (tbbackimg, bbbackimg, bbdividerimg). None when missing or unreadable.
    pub(super) fn skin_bitmap(
        &mut self,
        ctx: &egui::Context,
        file: &str,
    ) -> Option<egui::TextureHandle> {
        let theme = self.settings.text("Theme", ndr::styles::DEFAULT_THEME);
        let key = format!("bmp|{theme}|{file}");
        if let Some(cached) = self.toolbar_icons.get(&key) {
            return cached.clone();
        }
        let texture = self
            .current_skin()
            .and_then(|skin| skin.image_path(file))
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| ndr::styles::decode_bmp(&bytes).ok())
            .map(|(width, height, rgba)| {
                ctx.load_texture(
                    format!("skin:{key}"),
                    egui::ColorImage::from_rgba_unmultiplied([width, height], &rgba),
                    egui::TextureOptions::NEAREST,
                )
            });
        self.toolbar_icons.insert(key, texture.clone());
        texture
    }

    /// Original pToolbar (skin theme, FUN_00444710): tiles the background tbbackimg horizontally, and places buttons (TNXImageButton, Stretch)
    /// as tbbtnwidth x tbbtnheight at top tbtopoffset (default 4). Separator cells are 15. Items without an image use the skin tb_noimage.png.
    pub(super) fn skin_toolbar(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        skin: &ndr::styles::Skin,
    ) {
        let rect = ui.max_rect();
        if skin.theme_name() == "GitHub" {
            // Solid chrome removes the old tiled relief and replaces hundreds
            // of identical background draw shapes with a single rectangle.
            let fill = skin
                .color("Menu", "mmainback")
                .map(|[r, g, b, a]| Color32::from_rgba_unmultiplied(r, g, b, a))
                .unwrap_or(Color32::from_rgb(0x21, 0x26, 0x2D));
            ui.painter().rect_filled(rect, 0.0, fill);
        } else if let Some(back) = skin
            .values
            .get("toolbar.tbbackimg")
            .cloned()
            .and_then(|file| self.skin_bitmap(ctx, &file))
        {
            let tile_width = back.size_vec2().x.max(1.0);
            let mut x = rect.left();
            while x < rect.right() {
                let tile = egui::Rect::from_min_size(
                    egui::pos2(x, rect.top()),
                    egui::vec2(tile_width, rect.height()),
                );
                ui.painter().image(
                    back.id(),
                    tile,
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
                x += tile_width;
            }
        }
        self.ensure_toolbar_set(ctx);
        let mut items: Vec<ToolbarItem> = self
            .toolbar
            .items
            .iter()
            .filter(|item| {
                item.kind != ToolbarKind::Command || self.toolbar_button_visible(&item.action)
            })
            .cloned()
            .collect();
        // The supplied board includes a Plus for adding the current path.
        // All 30 supported designs include Plus. Never rewrite an existing
        // customized toolbar.xml or its commands.
        if self.toolbar.items == ndr::commands::default_toolbar().items {
            items.push(ToolbarItem {
                kind: ToolbarKind::Command,
                action: "addToFavorites".into(),
                icon: "tb_addpath.png".into(),
                caption: String::new(),
                align_right: true,
                width: 1.0,
                children: Vec::new(),
            });
        }
        let icon_size = self.settings.toolbar_icon_size() as f32;
        let button = egui::Vec2::splat(icon_size + 8.0);
        let needed: f32 = items
            .iter()
            .map(|item| match item.kind {
                ToolbarKind::Separator => 15.0,
                ToolbarKind::QuickSearch => item.width as f32,
                ToolbarKind::Command => button.x,
            })
            .sum::<f32>()
            + 4.0 * items.len() as f32
            + 10.0;
        if needed > rect.width() {
            // Oversized customized toolbars scroll instead of overlapping
            // or silently changing the selected icon size.
            ui.scope(|ui| {
                // A floating thumb makes overflow discoverable and draggable
                // without changing the chosen icon size or normal toolbar.
                ui.spacing_mut().scroll.floating = true;
                egui::ScrollArea::horizontal()
                    .id_salt("ndr-toolbar-overflow")
                    .scroll_bar_visibility(
                        egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                    )
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let area = egui::Rect::from_min_size(
                            ui.cursor().min,
                            egui::vec2(needed, rect.height()),
                        );
                        ui.allocate_space(area.size());
                        self.draw_toolbar_items(ui, ctx, items, area, icon_size);
                    });
            });
        } else {
            self.draw_toolbar_items(ui, ctx, items, rect, icon_size);
        }
    }

    fn draw_toolbar_items(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        items: Vec<ToolbarItem>,
        rect: egui::Rect,
        icon_size: f32,
    ) {
        let button = egui::Vec2::splat(icon_size + 8.0);
        let top = ((rect.height() - button.y) * 0.5).max(0.0);
        let width_of = |item: &ToolbarItem| match item.kind {
            ToolbarKind::Separator => 15.0,
            ToolbarKind::QuickSearch => item.width as f32,
            ToolbarKind::Command => button.x,
        };
        let (left, right): (Vec<ToolbarItem>, Vec<ToolbarItem>) =
            items.into_iter().partition(|item| !item.align_right);
        let (left_x, right_x) = toolbar_slots(
            &left.iter().map(width_of).collect::<Vec<_>>(),
            &right.iter().map(width_of).collect::<Vec<_>>(),
            rect.width(),
        );
        let mut clicked = None;
        let mut favorites_at = None;
        let mut container_at = None;
        self.favorites_button = None;
        for (item, x) in left.iter().zip(left_x).chain(right.iter().zip(right_x)) {
            let slot = egui::Rect::from_min_size(
                egui::pos2(rect.left() + x, rect.top() + top),
                egui::vec2(width_of(item), button.y),
            );
            if item.action == "favorites" {
                self.favorites_button = Some(slot.left_bottom());
            }
            let before = clicked.is_some();
            // Avoid laying out hidden command icons on a scrolled custom
            // toolbar. Keep the text field alive to preserve keyboard focus.
            if ui.is_rect_visible(slot) || item.kind == ToolbarKind::QuickSearch {
                self.skin_toolbar_item(ui, ctx, item, slot, icon_size, &mut clicked);
            }
            if !before && clicked.as_deref() == Some("favorites") {
                favorites_at = Some(slot.left_bottom());
            }
            if !before {
                if let Some(index) = clicked
                    .as_deref()
                    .and_then(|a| a.strip_prefix("container:"))
                    .and_then(|n| n.parse::<usize>().ok())
                {
                    container_at = Some((index, slot.left_bottom()));
                }
            }
        }
        // Original FUN_00444710: kind 3 (Container) has DropDownMenu = pmToolBar (+0x874). A sub-item menu below the button.
        if let Some((index, position)) = container_at {
            return self.show_toolbar_container(index, Some(position));
        }
        // Original FUN_00444710: a button whose command is Favorites has DropDownMenu = pmFavorites (+0x404). Clicking opens the favorites menu below the button.
        if let Some(position) = favorites_at {
            self.show_favorites_menu();
            if let Some(popup) = self.popup.as_mut() {
                popup.position = Some(position);
            }
            return;
        }
        if let Some(action) = clicked {
            self.toolbar_command(&action, ctx);
        }
    }

    fn skin_toolbar_item(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        item: &ToolbarItem,
        slot: egui::Rect,
        icon_size: f32,
        clicked: &mut Option<String>,
    ) {
        match item.kind {
            ToolbarKind::Separator => {}
            ToolbarKind::QuickSearch => {
                let field =
                    egui::Rect::from_center_size(slot.center(), egui::vec2(slot.width(), 21.0));
                let response = ui.put(
                    field,
                    egui::TextEdit::singleline(&mut self.toolbar_query)
                        .id(egui::Id::new("ndr-toolbar-query"))
                        .char_limit(1024),
                );
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    let text = self.toolbar_query.clone();
                    self.quick_filter(self.active, &text);
                }
            }
            ToolbarKind::Command => {
                let label = access_display(&self.toolbar_label(item));
                let icon = self
                    .toolbar_icon(ctx, &item.icon)
                    .or_else(|| self.toolbar_icon(ctx, "tb_noimage.png"));
                // Original FUN_00444710: Back and Forward buttons (+0xd70, +0xd74) have Enabled = False without history. TNXImageButton.Paint
                // draws a disabled button with constant alpha 0x82 (cell 2 when there are three or more cells), and it cannot be clicked.
                let enabled = match item.action.as_str() {
                    "historyBack" => !self.panes[self.active].back.is_empty(),
                    "historyForward" => !self.panes[self.active].forward.is_empty(),
                    _ => true,
                };
                let sense = if enabled {
                    egui::Sense::click()
                } else {
                    egui::Sense::hover()
                };
                let response = ui.interact(
                    slot,
                    egui::Id::new(("ndr-skin-toolbar", item.action.as_str(), slot.left() as i32)),
                    sense,
                );
                let drop_down = item.action == "favorites" || item.action.starts_with("container:");
                let pressed = enabled
                    && (response.is_pointer_button_down_on() || response.clicked())
                    && ui.input(|i| i.pointer.primary_pressed());
                match icon {
                    Some(texture) => {
                        // Original TNXImageButton.Paint (0x7c3adc): with a single image cell (toolbar image) hovering changes nothing,
                        // and pressing darkens each cell color via FUN_007c39e4: color x 6 / 10 + black x 4 / 10.
                        let tint = if !enabled {
                            Color32::WHITE.gamma_multiply(130.0 / 255.0)
                        } else if response.is_pointer_button_down_on() && response.hovered() {
                            Color32::from_gray(153)
                        } else {
                            Color32::WHITE
                        };
                        // Render a square canonical canvas at the requested
                        // size. Non-square custom images retain their aspect
                        // ratio and are centered in the same padded button.
                        let size = texture.size_vec2();
                        let draw = egui::Rect::from_center_size(
                            slot.center(),
                            size * (icon_size / size.x.max(size.y)),
                        );
                        ui.painter().image(
                            texture.id(),
                            draw,
                            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                            tint,
                        );
                    }
                    None => {
                        ui.painter().text(
                            slot.center(),
                            egui::Align2::CENTER_CENTER,
                            &label,
                            egui::FontId::proportional(11.0),
                            ui.visuals().text_color(),
                        );
                    }
                }
                // The ordinary Recycle Bin click keeps its original
                // modifier-dependent delete command. Only a secondary
                // click opens the two shell actions, without deleting
                // the selection or dispatching the primary command.
                if item.action == "deleteToolbar" && response.secondary_clicked() {
                    // Anchor below the icon so the pointer does not
                    // accidentally highlight the destructive menu row.
                    self.show_recycle_toolbar_menu(slot.left_bottom());
                    return;
                }
                if response
                    .on_hover_text(self.toolbar_hint(&item.action, &label))
                    .clicked()
                    && !drop_down
                {
                    *clicked = Some(item.action.clone());
                }
                // Original TNXImageButton with a DropDownMenu (Favorites, Container): MouseDown 0x7c45b8 → DropDown 0x7c49ac → Click 0x7c4860
                // pops the menu up at the button's bottom left on the press itself. While another menu is open that press only closes it.
                if drop_down && pressed && self.popup.is_none() {
                    *clicked = Some(item.action.clone());
                }
            }
        }
    }

    /// Button tooltips: BACKHINT / FORWARDHINT of original FUN_00486694 ("Back (%s)", %s = the path the button opens). Others use the button text.
    pub(super) fn toolbar_hint(&self, action: &str, label: &str) -> String {
        let pane = &self.panes[self.active];
        let (key, fallback, target) = match action {
            "historyBack" => ("RES.BACKHINT", "Back (%s)", pane.back.last()),
            "historyForward" => ("RES.FORWARDHINT", "Foward (%s)", pane.forward.last()),
            "deleteToolbar" => return self.language_pack.text("RES.RECYCLEBIN_HINT", "Click: Send to RecycleBin\nShift+Click: Delete\nShift+Ctrl+Click:Shred\nCtrl+Alt+Click:Open RecycleBin"),
            _ => return label.to_owned(),
        };
        match target {
            Some(path) => self
                .language_pack
                .text(key, fallback)
                .replace("%s", &path.to_string_lossy()),
            None => label.to_owned(),
        }
    }

    /// C# ExecuteToolbarCommandAsync: "function:name" is an internal command (ExecuteFunctionKeyMacroAsync), the rest are menu commands.
    pub(super) fn toolbar_command(&mut self, action: &str, ctx: &egui::Context) {
        if let Some(name) = action.strip_prefix("function:") {
            let id = format!("#{name}");
            if !function_key_editor::INTERNAL_COMMANDS
                .iter()
                .any(|(candidate, _)| candidate.eq_ignore_ascii_case(&id))
                || !self.original_internal(name, ctx)
            {
                self.warn_operation(&self.language_pack.text(
                    "NDR.UI_TOOLS_TOOLBAR_COMMAND_UNAVAILABLE",
                    "toolbar.xml refers to an unavailable internal command.",
                ));
            }
            return;
        }
        if let Some(command) = action.strip_prefix("user:") {
            // Original FUN_0044381c (form, command, not internal): runs like a function key user command ("[name]program arguments", macros).
            let binding = ndr::commands::FunctionBinding {
                name: String::new(),
                command: command.to_owned(),
                parameters: String::new(),
                internal: false,
                legacy: true,
            };
            self.run_binding(&binding, ctx);
            return;
        }
        if let Some(index) = action
            .strip_prefix("container:")
            .and_then(|n| n.parse::<usize>().ok())
        {
            return self.show_toolbar_container(index, None);
        }
        self.dispatch(action, ctx);
    }

    /// Use the same keyboard-operable, theme-aware popup renderer and
    /// localized shell commands as the main Windows menu. Opening the
    /// menu never calls either shell operation.
    fn show_recycle_toolbar_menu(&mut self, position: egui::Pos2) {
        use super::favorites_dialog::{PopupAction, PopupItem, PopupMenu, access_key};
        let items = [
            ("Menu.miRecycleBin", "Open Recycle Bin", "openRecycle"),
            (
                "Menu.miEmptyRecycleBin",
                "Empty Recycle Bin...",
                "emptyRecycle",
            ),
        ]
        .into_iter()
        .map(|(key, fallback, command)| {
            let (label, access) = access_key(&self.language_pack.text(key, fallback));
            PopupItem::Entry {
                label,
                access,
                gesture: String::new(),
                enabled: true,
                checked: false,
                action: PopupAction::Toolbar(command.into()),
            }
        })
        .collect();
        self.popup = Some(PopupMenu {
            items,
            position: Some(position),
            highlight: Some(0),
            opened: true,
        });
    }

    /// Original pmToolBarPopup (FUN_00444e60): one menu row (name) per sub-item of a Container button, Separator as a separator.
    /// Clicking runs FUN_00444e04 = FUN_0044381c(form, command, kind == InternalCommand). Opens below the button (`position`).
    pub(super) fn show_toolbar_container(&mut self, index: usize, position: Option<egui::Pos2>) {
        let Some(container) = self.toolbar.items.get(index) else {
            return;
        };
        let mut items = Vec::new();
        for child in &container.children {
            if child.kind == ToolbarKind::Separator {
                items.push(super::favorites_dialog::PopupItem::Separator);
                continue;
            }
            let (label, access) = super::favorites_dialog::access_key(&self.toolbar_label(child));
            items.push(super::favorites_dialog::PopupItem::Entry {
                label,
                access,
                gesture: String::new(),
                enabled: true,
                checked: false,
                action: super::favorites_dialog::PopupAction::Toolbar(child.action.clone()),
            });
        }
        if items.is_empty() {
            return;
        }
        self.popup = Some(super::favorites_dialog::PopupMenu {
            items,
            position,
            highlight: None,
            opened: true,
        });
    }
}

/// Original FUN_00444710 (constructor 0x47d7ac: left margin 4, right margin 6): left items start at 4, right (align=right) items at
/// (width - 6 - sum(width + 4)); in both, the next item comes width + 4 later. Returns each item's left x (relative to the toolbar).
pub(super) fn toolbar_slots(left: &[f32], right: &[f32], width: f32) -> (Vec<f32>, Vec<f32>) {
    let place = |widths: &[f32], start: f32| {
        let mut x = start;
        widths
            .iter()
            .map(|w| {
                let at = x;
                x += w + 4.0;
                at
            })
            .collect::<Vec<_>>()
    };
    (
        place(left, 4.0),
        place(
            right,
            width - 6.0 - right.iter().map(|w| w + 4.0).sum::<f32>(),
        ),
    )
}

/// Normalize the retained custom-command placeholder without changing the
/// source PNG. A 26px content box with 3px transparent margins matches
/// the concept atlases. Bilinear interpolation in premultiplied color
/// prevents colored/black fringes around transparent pixels.
fn normalized_placeholder_icon(w: usize, h: usize, rgba: &[u8]) -> egui::ColorImage {
    let original = egui::ColorImage::from_rgba_unmultiplied([w, h], rgba);
    let mut out = egui::ColorImage::filled([CONCEPT_CELL, CONCEPT_CELL], Color32::TRANSPARENT);
    let (dw, dh) = if w >= h {
        (26, (h * 26 + w / 2) / w)
    } else {
        ((w * 26 + h / 2) / h, 26)
    };
    let (dw, dh) = (dw.max(1), dh.max(1));
    let (ox, oy) = ((CONCEPT_CELL - dw) / 2, (CONCEPT_CELL - dh) / 2);
    for y in 0..dh {
        for x in 0..dw {
            let sx = ((x as f32 + 0.5) * w as f32 / dw as f32 - 0.5).clamp(0.0, (w - 1) as f32);
            let sy = ((y as f32 + 0.5) * h as f32 / dh as f32 - 0.5).clamp(0.0, (h - 1) as f32);
            let (x0, y0) = (sx.floor() as usize, sy.floor() as usize);
            let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
            let (a, b) = (sx - x0 as f32, sy - y0 as f32);
            let samples = [
                (original.pixels[y0 * w + x0], (1.0 - a) * (1.0 - b)),
                (original.pixels[y0 * w + x1], a * (1.0 - b)),
                (original.pixels[y1 * w + x0], (1.0 - a) * b),
                (original.pixels[y1 * w + x1], a * b),
            ];
            let mut channels = [0.0f32; 4];
            for (pixel, weight) in samples {
                for (c, v) in channels.iter_mut().zip(pixel.to_array()) {
                    *c += v as f32 * weight;
                }
            }
            let [r, g, b, a] = channels.map(|v| v.round() as u8);
            out.pixels[(oy + y) * CONCEPT_CELL + ox + x] =
                Color32::from_rgba_premultiplied(r, g, b, a);
        }
    }
    out
}

/// Toolbar image (PNG) -> (width, height, RGBA).
fn decode_png(path: &Path) -> Result<(usize, usize, Vec<u8>), String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let size = reader.output_buffer_size().ok_or("PNG is too large")?;
    let mut buffer = vec![0; size];
    let info = reader.next_frame(&mut buffer).map_err(|e| e.to_string())?;
    let (width, height) = (info.width as usize, info.height as usize);
    if width == 0 || height == 0 || width > 512 || height > 512 {
        return Err("Unsupported toolbar image size".into());
    }
    let pixels = &buffer[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => pixels.to_vec(),
        png::ColorType::Rgb => pixels
            .chunks_exact(3)
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => pixels
            .chunks_exact(2)
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Grayscale => pixels.iter().flat_map(|g| [*g, *g, *g, 255]).collect(),
        png::ColorType::Indexed => return Err("Indexed PNG was not expanded".into()),
    };
    Ok((width, height, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_text_follows_wpf() {
        assert_eq!(to_access_text("&C. Copy && paste_x"), "_C. Copy & paste__x");
        assert_eq!(access_display("_C. Copy & paste__x"), "C. Copy & paste_x");
        assert_eq!(access_display("plain"), "plain");
    }

    #[test]
    fn all_concept_atlases_are_complete_distinct_and_transparent() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Resources/Skins/toolbar-sets");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        use sha2::{Digest, Sha256};
        assert_eq!(manifest["schema"], 2);
        assert_eq!(manifest["order_version"], 2);
        assert_eq!(manifest["cell"], serde_json::json!([32, 32]));
        let order: Vec<_> = CONCEPT_ICON_NAMES
            .iter()
            .map(|n| n.trim_start_matches("tb_").trim_end_matches(".png"))
            .collect();
        assert_eq!(manifest["order"], serde_json::json!(order));
        let sets = manifest["sets"].as_array().unwrap();
        assert_eq!(sets.len(), 30);
        let mut distinct = std::collections::HashSet::new();
        for id in 1..=30 {
            assert_eq!(
                ndr::commands::toolbar_icon_set_id(&format!("{id:02}")),
                Some(id)
            );
            let record = &sets[usize::from(id) - 1];
            assert_eq!(record["id"], id);
            assert_eq!(
                record["name"],
                ndr::commands::TOOLBAR_ICON_SET_NAMES[usize::from(id) - 1]
            );
            assert_eq!(
                record["source_id"],
                if id == 1 {
                    25
                } else if id <= 25 {
                    id - 1
                } else {
                    id
                }
            );
            assert_eq!(record["asset"], format!("{id:02}.png"));
            assert!(!dir.join(format!("{id:02}-light.png")).exists());
            assert!(!dir.join(format!("{id:02}-dark.png")).exists());
            let path = dir.join(format!("{id:02}.png"));
            let bytes = std::fs::read(&path).unwrap();
            assert_eq!(record["sha256"], format!("{:x}", Sha256::digest(&bytes)));
            assert!(distinct.insert(bytes));
            let tiles = decode_concept_atlas(&path).unwrap();
            assert_eq!(tiles.len(), 11);
            for (i, tile) in tiles.iter().enumerate() {
                assert_eq!(tile.len(), 4096);
                assert_eq!(record["icons"][i]["name"], order[i]);
                let (mut x0, mut y0, mut x1, mut y1) = (32, 32, 0, 0);
                for (j, pixel) in tile.chunks_exact(4).enumerate() {
                    if pixel[3] > 0 {
                        let (x, y) = (j % 32, j / 32);
                        x0 = x0.min(x);
                        y0 = y0.min(y);
                        x1 = x1.max(x + 1);
                        y1 = y1.max(y + 1);
                    }
                }
                assert!(x0 >= 3 && y0 >= 3 && x1 <= 29 && y1 <= 29 && x0 < x1 && y0 < y1);
                assert_eq!(
                    record["icons"][i]["bounds"],
                    serde_json::json!([x0, y0, x1, y1])
                );
            }
        }
        for invalid in ["default", "0", "00", "31", "../01", "1", "001", "+1", "-1"] {
            assert_eq!(ndr::commands::toolbar_icon_set_id(invalid), None);
        }
        assert_eq!(concept_icon_index("tb_videos.png"), Some(6));
        assert_eq!(concept_icon_index("tb_downloads.png"), Some(7));
        assert_eq!(concept_icon_index("tb_recyclebin.png"), Some(8));
        assert_eq!(concept_icon_index("tb_favorites.png"), Some(9));
        assert_eq!(concept_icon_index("tb_addpath.png"), Some(10));
        assert_eq!(concept_icon_index("tb_noimage.png"), None);
        assert_eq!(concept_icon_index("custom/tb_back.png"), None);
    }

    #[test]
    fn legacy_custom_placeholder_preserves_aspect_and_transparent_padding() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("Resources/Skins/black/toolbar-icons.png");
        let (w, h, rgba) = decode_png(&path).unwrap();
        let cell = w / LEGACY_TOOLBAR_CELLS;
        for i in [LEGACY_PLACEHOLDER_INDEX] {
            let mut tile = Vec::new();
            for y in 0..h {
                let start = (y * w + i * cell) * 4;
                tile.extend_from_slice(&rgba[start..start + cell * 4]);
            }
            let image = normalized_placeholder_icon(cell, h, &tile);
            assert_eq!(image.size, [32, 32]);
            assert!(image.pixels.iter().any(|c| c.a() >= 128));
            for (j, c) in image.pixels.iter().enumerate() {
                let (x, y) = (j % 32, j / 32);
                if x < 3 || x >= 29 || y < 3 || y >= 29 {
                    assert_eq!(c.a(), 0, "{i}:{x},{y}");
                }
            }
        }
        let src = vec![255u8; 20 * 10 * 4];
        let wide = normalized_placeholder_icon(20, 10, &src);
        let points: Vec<_> = wide
            .pixels
            .iter()
            .enumerate()
            .filter(|(_, c)| c.a() > 0)
            .map(|(i, _)| (i % 32, i / 32))
            .collect();
        assert_eq!(
            points.iter().map(|p| p.0).max().unwrap() - points.iter().map(|p| p.0).min().unwrap()
                + 1,
            26
        );
        assert_eq!(
            points.iter().map(|p| p.1).max().unwrap() - points.iter().map(|p| p.1).min().unwrap()
                + 1,
            13
        );
    }

    #[test]
    fn toolbar_icons_from_the_shipped_skins_decode() {
        let skins = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("Resources")
            .join("Skins");
        for (theme, cell) in [("Nexus", 20), ("Classic", 20), ("GitHub", 20)] {
            let skin = ndr::styles::Skin::load(&skins, theme).unwrap();
            let path = skin
                .image_path("toolbar-icons.png")
                .expect("the toolbar strip ships in the skin");
            let (width, height, rgba) = decode_png(&path).unwrap();
            assert_eq!(
                (width, height, rgba.len()),
                (cell * LEGACY_TOOLBAR_CELLS, cell, width * height * 4)
            );
            let (w, h, pixels) = decode_png(&skin.image_path("tb_downloads.png").unwrap()).unwrap();
            assert_eq!(
                (w, h),
                (cell, cell),
                "{theme}: Downloads icon uses the same logical size"
            );
            assert!(pixels.chunks_exact(4).any(|p| p[3] != 0));
            assert!(
                !path.with_file_name("tb_noimage.png").exists(),
                "{theme}: placeholder is still in the compatibility strip"
            );
        }
    }
}
