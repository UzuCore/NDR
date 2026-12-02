use serde_json::{Map, Value, json};
use std::path::Path;

pub const CURRENT_SCHEMA_VERSION: i64 = 9;
pub const DEFAULT_TOOLBAR_ICON_SIZE: u32 = 24;

/// Minimum normal main-window outer size in logical 96-DPI pixels.
pub const MAIN_WINDOW_MIN_WIDTH: f64 = 960.0;
pub const MAIN_WINDOW_MIN_HEIGHT: f64 = 720.0;

/// Default file list (pane) font size (ListFontSize, pixels). User decision: 16 px (the original default\nexusfile.ini has "Segoe UI",9 = 12 px).
pub const DEFAULT_LIST_FONT_PIXELS: f64 = 16.;
pub const MIN_FONT_POINTS: f64 = 6.0;
pub const MAX_FONT_POINTS: f64 = 30.0;
pub const MIN_LIST_FONT_PIXELS: f64 = MIN_FONT_POINTS * 96.0 / 72.0;
pub const MAX_LIST_FONT_PIXELS: f64 = MAX_FONT_POINTS * 96.0 / 72.0;

/// Logical 96-DPI pixels for egui, without rounding away the selected
/// point size. The legacy INI importer retains its historical rounding.
pub fn font_layout_pixels(points: f64) -> f64 {
    points * 96.0 / 72.0
}

/// Existing JSON values are logical pixels. Keep the historical
/// half-point convention for legacy integral pixel values. New fractional
/// values round-trip to the Windows dialog's tenth-point precision.
pub fn list_font_display_points(pixels: f64) -> f64 {
    if pixels.fract() == 0.0 {
        font_pixels_to_points(pixels)
    } else {
        (pixels * 72.0 / 96.0 * 10.0).round() / 10.0
    }
}

pub fn list_font_pixels(settings: &Settings) -> f64 {
    settings
        .values
        .get("ListFontSize")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_LIST_FONT_PIXELS)
        .clamp(MIN_LIST_FONT_PIXELS, MAX_LIST_FONT_PIXELS)
}

pub fn tree_font_points(settings: &Settings) -> f64 {
    settings
        .values
        .get("FolderTreeFontSize")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(9.0)
        .clamp(MIN_FONT_POINTS, MAX_FONT_POINTS)
}

/// Original font size (points, TFont.Size) to pixels: original FUN_00644e70 Height = MulDiv(size, PixelsPerInch 96, 72) (rounded).
pub fn font_points_to_pixels(points: f64) -> f64 {
    (points * 96. / 72.).round()
}

/// Pixel font size to points for the Windows font box (rounded to 0.5).
pub fn font_pixels_to_points(pixels: f64) -> f64 {
    (pixels * 72. / 96. * 2.).round() / 2.
}
#[derive(Clone, Debug)]
pub struct Settings {
    pub values: Map<String, Value>,
}
impl Default for Settings {
    fn default() -> Self {
        let mut settings = Self { values: Map::new() };
        settings.normalize();
        settings
    }
}
impl Settings {
    pub fn load(path: &Path) -> Result<Self, String> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
        let values = serde_json::from_slice(bytes)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let mut settings = Self { values };
        settings.normalize();
        Ok(settings)
    }
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let mut normalized = self.clone();
        normalized.normalize();
        let bytes =
            serde_json::to_vec_pretty(&normalized.values).map_err(|error| error.to_string())?;
        atomic_write(path, &bytes)
    }
    pub fn text_ref<'a>(&'a self, key: &str, default: &'a str) -> &'a str {
        self.values
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or(default)
    }
    pub fn text(&self, key: &str, default: &str) -> String {
        self.text_ref(key, default).to_owned()
    }
    pub fn flag(&self, key: &str, default: bool) -> bool {
        self.values
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(default)
    }
    pub fn set_text(&mut self, key: &str, value: impl Into<String>) {
        let value = value.into();
        // All live/programmatic skin switches go through the same palette
        // transition. Old-profile migration below runs before schema 7.
        if key == "Theme"
            && self.integer("SchemaVersion", 0) >= 7
            && self.values.contains_key("Theme")
        {
            self.select_theme(&value);
        } else {
            self.values.insert(key.to_owned(), Value::String(value));
        }
    }

    /// Keep the active legacy fields for .col editing/export and older
    /// readers. Only an edited palette needs a saved per-skin snapshot.
    pub fn select_theme(&mut self, theme: &str) {
        let current =
            crate::styles::canonical_theme_name(&self.text("Theme", crate::styles::DEFAULT_THEME));
        let next = crate::styles::canonical_theme_name(theme);
        if current == next {
            self.values.insert("Theme".into(), json!(next));
            return;
        }
        let extensions = self
            .values
            .get("ExtensionColors")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| default_extension_palette(current));
        let elements = self
            .values
            .get("NexusFileColorMapValues")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let enabled = self.flag("UseNexusFileColorMap", false);
        let mut stored = self
            .values
            .get("SkinColorOverrides")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if !enabled && elements.is_empty() && extensions == default_extension_palette(current) {
            stored.remove(current);
        } else {
            stored.insert(
                current.into(),
                json!({
                    "ExtensionColors":extensions,
                    "NexusFileColorMapValues":elements,
                    "UseNexusFileColorMap":enabled
                }),
            );
        }
        let target = stored.get(next);
        let extensions = target
            .and_then(|s| s.get("ExtensionColors"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| default_extension_palette(next));
        let elements = target
            .and_then(|s| s.get("NexusFileColorMapValues"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let enabled = target
            .and_then(|s| s.get("UseNexusFileColorMap"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.values.insert("Theme".into(), json!(next));
        self.values
            .insert("ExtensionColors".into(), Value::Object(extensions));
        self.values
            .insert("NexusFileColorMapValues".into(), Value::Object(elements));
        self.values
            .insert("UseNexusFileColorMap".into(), json!(enabled));
        self.values
            .insert("SkinColorOverrides".into(), Value::Object(stored));
    }
    pub fn set_flag(&mut self, key: &str, value: bool) {
        self.values.insert(key.to_owned(), Value::Bool(value));
    }
    pub fn strings(&self, key: &str) -> Vec<String> {
        self.values
            .get(key)
            .and_then(Value::as_array)
            .map(|v| {
                v.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }
    pub fn set_strings(&mut self, key: &str, value: Vec<String>) {
        self.values.insert(key.to_owned(), serde_json::json!(value));
    }
    /// Validated display size of the shared toolbar icon canvas.
    pub fn toolbar_icon_size(&self) -> u32 {
        match self.values.get("ToolbarIconSize").and_then(Value::as_u64) {
            Some(16) => 16,
            Some(32) => 32,
            _ => DEFAULT_TOOLBAR_ICON_SIZE,
        }
    }

    /// Original schema migrations and essential bounds, retaining unknown keys and dictionary contents.
    pub fn normalize(&mut self) {
        use serde_json::json;
        // Retire the experimental privileged indexing option without
        // altering unrelated settings or requiring a schema reset.
        self.values.remove("UseNtfsMftFolderIndex");
        let original_schema = self.integer("SchemaVersion", 0);
        self.values
            .insert("ToolbarIconSize".into(), json!(self.toolbar_icon_size()));
        // Migrate display IDs only once. Retain the selected artwork, not
        // the old number. The removed legacy default now selects Isometric.
        let order = self
            .values
            .get("ToolbarIconOrderVersion")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let saved = crate::commands::toolbar_icon_set_id(self.text_ref("ToolbarIconSet", ""));
        let selected = match (order < crate::commands::TOOLBAR_ICON_ORDER_VERSION, saved) {
            (true, Some(25)) => 1,
            (true, Some(id @ 1..=24)) => id + 1,
            (_, Some(id)) => id,
            _ => 1,
        };
        self.values
            .insert("ToolbarIconSet".into(), json!(format!("{selected:02}")));
        self.values.insert(
            "ToolbarIconOrderVersion".into(),
            json!(order.max(crate::commands::TOOLBAR_ICON_ORDER_VERSION)),
        );
        let mut path_click = self.integer("PathClickMode", 0);
        if path_click == 0 && self.flag("NavigateOnPathClick", false) {
            path_click = 1;
        }
        path_click = path_click.clamp(0, 2);
        self.values
            .insert("PathClickMode".into(), json!(path_click));
        self.set_flag("NavigateOnPathClick", path_click == 1);
        if self
            .values
            .get("ShowDeleteToolbarButton")
            .and_then(Value::as_bool)
            .is_none()
        {
            self.set_flag(
                "ShowDeleteToolbarButton",
                if original_schema < 2 {
                    self.flag("ShowDeleteButton", true)
                } else {
                    true
                },
            );
            if original_schema < 2 {
                self.set_flag("ShowDeleteButton", true);
            }
        }
        for (key, default) in [
            ("ShowDeleteButton", true),
            ("UseLogicalSort", true),
            ("LogicalSort", true),
            ("DualPaneMode", true),
            ("ConfirmDelete", true),
            ("ConfirmDragDrop", true),
            ("UseRecycleBin", true),
            ("UseDescriptionFile", true),
        ] {
            self.set_flag(key, self.flag(key, default));
        }
        if original_schema < 1 && self.flag("ShowHiddenFiles", false) {
            self.set_flag("LeftShowHiddenFiles", true);
            self.set_flag("RightShowHiddenFiles", true);
        }
        for key in [
            "LeftShowHiddenFiles",
            "RightShowHiddenFiles",
            "ShowLeftFolderTree",
            "ShowRightFolderTree",
        ] {
            self.set_flag(key, self.flag(key, false));
        }
        self.set_flag(
            "ShowHiddenFiles",
            self.flag("LeftShowHiddenFiles", false) || self.flag("RightShowHiddenFiles", false),
        );
        if self.flag("ShowFolderTree", false)
            && !self.flag("ShowLeftFolderTree", false)
            && !self.flag("ShowRightFolderTree", false)
        {
            self.set_flag("ShowLeftFolderTree", true);
            self.set_flag("ShowRightFolderTree", true);
        }
        self.set_flag(
            "ShowFolderTree",
            self.flag("ShowLeftFolderTree", false) || self.flag("ShowRightFolderTree", false),
        );
        if original_schema < 3
            && self
                .text("Theme", "")
                .eq_ignore_ascii_case("NexusFile Color Map")
        {
            self.set_flag("UseNexusFileColorMap", true);
            self.set_text("Theme", "Dark");
        }
        // The existing black resource directory keeps older updater installs compatible.
        let theme = self.text("Theme", crate::styles::DEFAULT_THEME);
        self.set_text("Theme", crate::styles::canonical_theme_name(&theme));
        let language = self.text("Language", "ko");
        self.set_text(
            "Language",
            if language.trim().is_empty() {
                "ko"
            } else {
                &language
            },
        );
        for (key, default, min, max) in [
            ("FolderTreeDepth", 10, 1, 64),
            ("DefaultDeleteButton", 2, 0, 2),
            ("MaxRecentFileCount", 10, 0, 1000),
            ("DefaultDestinationMode", 0, 0, 1),
            ("DefaultArchiveFormatIndex", 1, 0, 128),
            ("DefaultArchiveCompressionLevel", 2, 0, 9),
            // Original TNXScrollStep (default 2 at 0x46f20f): 1 = line, 2 = page.
            ("ScrollStep", 2, 1, 2),
            ("LeftScrollStep", 2, 1, 2),
            ("RightScrollStep", 2, 1, 2),
            ("ThumbnailSize", 120, 32, 512),
            ("LeftColumnCount", 0, 0, 19),
            ("RightColumnCount", 0, 0, 19),
            ("CharacterCase", 0, 0, 3),
            ("ListLineSpace", 0, 0, 32),
            ("WindowAlpha", 210, 0, 255),
        ] {
            let value = self.integer(key, default).clamp(min, max);
            self.values.insert(key.into(), json!(value));
        }
        if !self
            .values
            .get("DefaultArchiveCompressionPresetIndex")
            .is_none_or(Value::is_null)
        {
            let value = self
                .integer("DefaultArchiveCompressionPresetIndex", 1)
                .clamp(0, 2);
            self.values
                .insert("DefaultArchiveCompressionPresetIndex".into(), json!(value));
        }
        if let Some(value) = self.values.get("EscapeKeyAction")
            && !value.is_null()
            && !(0..=4).contains(&self.integer("EscapeKeyAction", -1))
        {
            self.values.insert("EscapeKeyAction".into(), Value::Null);
        }
        // Original default (default/nexusfile.ini esckey=0, constructor +0xd8 = 0): Esc = minimize. 0 when never chosen.
        if !self.values.contains_key("EscapeKeyAction") {
            self.values.insert("EscapeKeyAction".into(), json!(0));
        }
        for (key, default, min, max) in [
            // Original pane folder tree width (ini treewidth1/2 default 120, divider MinSize 50, FUN_0048da38).
            ("LeftFolderTreeWidth", 120., 50., 600.),
            ("RightFolderTreeWidth", 120., 50., 600.),
            ("LeftPaneWidth", 50., 20., 80.),
            ("RightPaneWidth", 50., 20., 80.),
            // Main-window dimensions include the title bar and borders.
            (
                "WindowWidth",
                MAIN_WINDOW_MIN_WIDTH,
                MAIN_WINDOW_MIN_WIDTH,
                8192.,
            ),
            (
                "WindowHeight",
                MAIN_WINDOW_MIN_HEIGHT,
                MAIN_WINDOW_MIN_HEIGHT,
                8192.,
            ),
            ("WindowLeft", 10., -16384., 16384.),
            ("WindowTop", 10., -16384., 16384.),
            ("TreeWindowLeft", 10., -16384., 16384.),
            ("TreeWindowTop", 10., -16384., 16384.),
            ("TreeWindowWidth", 800., 400., 8192.),
            ("TreeWindowHeight", 600., 300., 8192.),
            ("FolderTreeFontSize", 9., MIN_FONT_POINTS, MAX_FONT_POINTS),
            ("FolderTreeItemWidth", 130., 32., 4096.),
            (
                "ListFontSize",
                DEFAULT_LIST_FONT_PIXELS,
                MIN_LIST_FONT_PIXELS,
                MAX_LIST_FONT_PIXELS,
            ),
        ] {
            let value = self
                .values
                .get(key)
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
                .unwrap_or(default)
                .clamp(min, max);
            self.values.insert(key.into(), json!(value));
        }
        for key in [
            "Favorites",
            "FavoriteNames",
            "LeftTabs",
            "RightTabs",
            "CommandHistory",
            "ExecutableHistory",
            "RecentRemoteHosts",
            "FolderTreeExcludedPaths",
            "LeftFolderTreeExpandedPaths",
            "RightFolderTreeExpandedPaths",
            "SavedSearchLocations",
            "SavedSearchPatterns",
        ] {
            let values = self.strings(key);
            self.set_strings(key, values);
        }
        let working = self.values.get("WorkingFolders").and_then(Value::as_array);
        let working = (0..5)
            .map(|index| {
                working
                    .and_then(|v| v.get(index))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            })
            .collect();
        self.set_strings("WorkingFolders", working);
        for key in [
            "RemoteSites",
            "AdvancedRenameMacros",
            "MostUsedDestinations",
        ] {
            let values = self
                .values
                .get(key)
                .and_then(Value::as_array)
                .map(|values| {
                    values
                        .iter()
                        .filter(|v| v.is_object())
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            self.values.insert(key.into(), json!(values));
        }
        let missing_extensions = !self
            .values
            .get("ExtensionColors")
            .is_some_and(Value::is_object);
        for key in [
            "FunctionKeys",
            "FunctionKeyBindings",
            "KeyboardShortcuts",
            "LegacyIniValues",
            "SpecialFolderPaths",
            "LastFoldersByDrive",
            "ExtensionColors",
            "NexusFileColorMapValues",
            "SkinColorOverrides",
        ] {
            if !self.values.get(key).is_some_and(Value::is_object) {
                self.values.insert(key.into(), json!({}));
            }
        }
        // Migrate only exact historical stock palettes. An edited or
        // intentionally empty map stays attached to the currently chosen
        // skin. Explicit imported base roles are never discarded.
        let extensions = self
            .values
            .get("ExtensionColors")
            .and_then(Value::as_object);
        let no_import = !self.flag("UseNexusFileColorMap", false)
            && self
                .values
                .get("NexusFileColorMapValues")
                .and_then(Value::as_object)
                .is_some_and(Map::is_empty);
        if missing_extensions
            || (original_schema < 4 && extensions.is_some_and(Map::is_empty))
            || (original_schema < 7 && no_import && extensions.is_some_and(is_legacy_stock_palette))
        {
            let colors =
                default_extension_palette(&self.text("Theme", crate::styles::DEFAULT_THEME));
            self.values
                .insert("ExtensionColors".into(), Value::Object(colors));
        }
        // Only replace the exact old stock map. Imported base roles,
        // deliberately empty maps and even a single edited value survive.
        if original_schema < 8 {
            let old = Value::Object(extension_palette(Some(&BUILD48_CLASSIC_EXTENSION_SWATCHES)));
            let new = Value::Object(default_extension_palette("Classic"));
            if self.text_ref("Theme", crate::styles::DEFAULT_THEME) == "Classic"
                && no_import
                && self.values.get("ExtensionColors") == Some(&old)
            {
                self.values.insert("ExtensionColors".into(), new.clone());
            }
            if let Some(stored) = self
                .values
                .get_mut("SkinColorOverrides")
                .and_then(Value::as_object_mut)
            {
                let stock = stored.get("Classic").is_some_and(|s| {
                    s.get("ExtensionColors") == Some(&old)
                        && s.get("UseNexusFileColorMap").and_then(Value::as_bool) != Some(true)
                        && s.get("NexusFileColorMapValues")
                            .and_then(Value::as_object)
                            .is_none_or(Map::is_empty)
                });
                if stock {
                    stored.remove("Classic");
                }
            }
        }
        // The two dark skins use the same Nexus stock font colors.
        // Only exact old GitHub defaults are migrated, never custom data.
        if original_schema < 9 {
            // A legacy settings-dialog switch could carry an unedited
            // stock palette across themes. Repair only exact stock maps.
            let known = [
                Value::Object(extension_palette(Some(&BUILD49_GITHUB_EXTENSION_SWATCHES))),
                Value::Object(default_extension_palette("Nexus")),
                Value::Object(default_extension_palette("Classic")),
                Value::Object(extension_palette(Some(&BUILD48_CLASSIC_EXTENSION_SWATCHES))),
            ];
            if no_import
                && self
                    .values
                    .get("ExtensionColors")
                    .is_some_and(|m| known.contains(m))
            {
                let defaults =
                    default_extension_palette(self.text_ref("Theme", crate::styles::DEFAULT_THEME));
                self.values
                    .insert("ExtensionColors".into(), Value::Object(defaults));
            }
            if let Some(stored) = self
                .values
                .get_mut("SkinColorOverrides")
                .and_then(Value::as_object_mut)
            {
                for theme in crate::styles::THEMES {
                    let stock = stored.get(theme).is_some_and(|s| {
                        s.get("ExtensionColors").is_some_and(|m| known.contains(m))
                            && s.get("UseNexusFileColorMap").and_then(Value::as_bool) != Some(true)
                            && s.get("NexusFileColorMapValues")
                                .and_then(Value::as_object)
                                .is_none_or(Map::is_empty)
                    });
                    if stock {
                        stored.remove(theme);
                    }
                }
            }
        }
        for (key, default) in [
            ("LastDestination", ""),
            ("LeftStartPath", ""),
            ("RightStartPath", ""),
            ("OpenWithParameters", ""),
            ("ExplorerShortcutKey", "Q"),
        ] {
            if !self.values.get(key).is_some_and(Value::is_string) {
                self.set_text(key, default);
            }
        }
        for key in ["ListFontStyle", "FolderTreeFontStyle"] {
            let style = self.values.get(key).and_then(Value::as_i64).unwrap_or(0) & 0x0F;
            self.values.insert(key.into(), json!(style));
        }
        for key in ["ListFont", "FolderTreeFont"] {
            let font = self.text(key, "Segoe UI");
            self.set_text(
                key,
                if font.trim().is_empty() {
                    "Segoe UI"
                } else {
                    font.trim()
                },
            );
        }
        for key in ["LeftGroupMode", "RightGroupMode"] {
            let mode = self.text(key, "None");
            self.set_text(
                key,
                if matches!(
                    mode.as_str(),
                    "None" | "Extension" | "Size" | "Time" | "Category"
                ) {
                    mode.as_str()
                } else {
                    "None"
                },
            );
        }
        for key in ["LeftFolderSortMode", "RightFolderSortMode"] {
            let mut mode = self.text(key, "Auto");
            // Schema 5: folder sort "Auto" (original foldersort 0, see listing::effective_folder_sort) became the default. Earlier settings stored
            // the old default "Name" on every save (the original has no folder sort option in its menus or preferences), so it is reset once.
            if original_schema < 5 && mode == "Name" {
                mode = "Auto".into();
            }
            self.set_text(
                key,
                if matches!(
                    mode.as_str(),
                    "Auto"
                        | "None"
                        | "Name"
                        | "Extension"
                        | "Size"
                        | "Modified"
                        | "Attributes"
                        | "Color"
                ) {
                    mode.as_str()
                } else {
                    "Auto"
                },
            );
        }
        for key in ["LeftFolderCategoryMode", "RightFolderCategoryMode"] {
            let mode = self.text(key, "Auto");
            self.set_text(
                key,
                if matches!(mode.as_str(), "Default" | "Normal") {
                    "Default"
                } else {
                    "Auto"
                },
            );
        }
        for key in ["SavedSearchPatterns", "RecentRemoteHosts"] {
            let mut seen = std::collections::HashSet::new();
            let values = self
                .strings(key)
                .into_iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty() && seen.insert(s.to_lowercase()))
                .take(20)
                .collect();
            self.set_strings(key, values);
        }
        let favorites = self.strings("Favorites");
        let mut names = self.strings("FavoriteNames");
        if names.len() != favorites.len() {
            names = (0..favorites.len())
                .map(|index| {
                    names.get(index).cloned().unwrap_or_else(|| {
                        Path::new(favorites[index].trim_end_matches(['\\', '/']))
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    })
                })
                .collect();
            self.set_strings("FavoriteNames", names);
        }
        self.values
            .insert("SchemaVersion".into(), json!(CURRENT_SCHEMA_VERSION));
    }
    fn integer(&self, key: &str, default: i64) -> i64 {
        self.values
            .get(key)
            .and_then(|value| {
                value.as_i64().or_else(|| {
                    value
                        .as_f64()
                        .filter(|v| {
                            v.is_finite()
                                && v.fract() == 0.
                                && *v >= i64::MIN as f64
                                && *v <= i64::MAX as f64
                        })
                        .map(|v| v as i64)
                })
            })
            .unwrap_or(default)
    }
}

/// Commit through a unique same-directory file. A failed replacement leaves the old file intact.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    atomic_write_with(path, |file| file.write_all(bytes))
}

/// Stream into the same-directory staging file. The destination is replaced
/// only after all data has been written and flushed successfully.
pub(crate) fn atomic_write_with(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<(), String> {
    use std::{
        fs::OpenOptions,
        sync::atomic::{AtomicU64, Ordering},
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut temporary;
    let mut file;
    loop {
        temporary = parent.join(format!(
            ".ndr-save-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(opened) => {
                file = opened;
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    let result = (|| {
        write(&mut file)?;
        file.sync_all()?;
        drop(file);
        replace_file(&temporary, path)
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("{}: {error}", path.display()));
    }
    Ok(())
}

#[cfg(windows)]
fn replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let destination: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(not(windows))]
fn replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::fs::rename(source, destination)
}

// The build-16 defaults used the same extension groups in this order.
const BUILD16_EXTENSION_SWATCHES: [&str; 14] = [
    "#D75F3A", "#E0A7EE", "#75C49A", "#A6BCAD", "#C78D48", "#C49CF5", "#A2B8FC", "#F2AB82",
    "#B6D668", "#7BD28A", "#EAAA72", "#7CB6CC", "#81B5E2", "#EFC961",
];

// r126 used the same memberships with these exact swatches. Match the
// entire map, not just a few sample extensions, before migrating.
const R126_EXTENSION_SWATCHES: [&str; 14] = [
    "#E10000", "#D857EA", "#408080", "#808080", "#804000", "#FF00FF", "#8080FF", "#FF8040",
    "#EFF41C", "#00FF40", "#D65A36", "#0B8AB5", "#5FA7DC", "#808000",
];
const BUILD49_GITHUB_EXTENSION_SWATCHES: [&str; 14] = [
    "#FF7B72", "#D2A8FF", "#7EE787", "#8B949E", "#E3B341", "#BC8CFF", "#79C0FF", "#FFA657",
    "#F2CC60", "#3FB950", "#F0883E", "#56D4DD", "#A5D6FF", "#D29922",
];
// Exact Build 48 stock map, for non-destructive schema-8 migration.
const BUILD48_CLASSIC_EXTENSION_SWATCHES: [&str; 14] = [
    "#A12626", "#7936A5", "#22665B", "#56595E", "#865315", "#8C258B", "#4248A3", "#9B4A19",
    "#695908", "#176D36", "#A2432B", "#17637E", "#245C8D", "#71610D",
];

fn extension_palette(swatches: Option<&[&str; 14]>) -> Map<String, Value> {
    crate::listing::DEFAULT_EXTENSION_COLORS
        .iter()
        .enumerate()
        .flat_map(|(i, (nexus, exts))| {
            let color = swatches.map_or(*nexus, |s| s[i]);
            exts.iter().map(move |e| (format!(".{e}"), json!(color)))
        })
        .collect()
}

pub fn default_extension_palette(theme: &str) -> Map<String, Value> {
    match crate::styles::canonical_theme_name(theme) {
        "Classic" => extension_palette(Some(&["#202020"; 14])),
        _ => extension_palette(None),
    }
}

fn is_legacy_stock_palette(map: &Map<String, Value>) -> bool {
    map == &extension_palette(None)
        || map == &extension_palette(Some(&BUILD16_EXTENSION_SWATCHES))
        || map == &extension_palette(Some(&R126_EXTENSION_SWATCHES))
}

#[cfg(test)]
mod tests {

    #[test]
    fn toolbar_display_order_migration_preserves_artwork_and_explicit_sizes() {
        use super::*;
        let mut defaults = Settings::default();
        assert_eq!(defaults.text_ref("ToolbarIconSet", ""), "01");
        assert_eq!(defaults.toolbar_icon_size(), 24);
        assert_eq!(defaults.values["ToolbarIconOrderVersion"], 2);
        for old in 1..=30 {
            for size in [16, 24, 32] {
                let mut settings = Settings { values: Map::new() };
                settings
                    .values
                    .insert("ToolbarIconSet".into(), json!(format!("{old:02}")));
                settings
                    .values
                    .insert("ToolbarIconSize".into(), json!(size));
                let expected = if old == 25 {
                    1
                } else if old < 25 {
                    old + 1
                } else {
                    old
                };
                for _ in 0..3 {
                    settings.normalize();
                    assert_eq!(
                        settings.text_ref("ToolbarIconSet", ""),
                        format!("{expected:02}")
                    );
                    assert_eq!(settings.toolbar_icon_size(), size);
                    assert_eq!(settings.values["ToolbarIconOrderVersion"], 2);
                }
            }
        }
        for invalid in ["", "default", "31", "00", "../01"] {
            let mut settings = Settings { values: Map::new() };
            settings
                .values
                .insert("ToolbarIconSet".into(), json!(invalid));
            settings.normalize();
            assert_eq!(settings.text_ref("ToolbarIconSet", ""), "01");
            assert_eq!(settings.toolbar_icon_size(), 24);
        }
        defaults.set_text("ToolbarIconSet", "25");
        defaults.normalize();
        assert_eq!(
            defaults.text_ref("ToolbarIconSet", ""),
            "25",
            "new IDs are never migrated twice"
        );
    }
    #[test]
    fn skin_defaults_migrate_exact_legacy_sets_and_keep_edits() {
        for theme in crate::styles::THEMES {
            let defaults = default_extension_palette(theme);
            assert_eq!(defaults.len(), 85);
            for old in [
                extension_palette(None),
                extension_palette(Some(&BUILD16_EXTENSION_SWATCHES)),
                extension_palette(Some(&R126_EXTENSION_SWATCHES)),
            ] {
                let mut s = Settings {
                    values: serde_json::from_value(
                        json!({"SchemaVersion":6,"Theme":theme,"ExtensionColors":old}),
                    )
                    .unwrap(),
                };
                s.normalize();
                assert_eq!(s.values["ExtensionColors"], Value::Object(defaults.clone()));
                let once = s.values.clone();
                s.normalize();
                assert_eq!(s.values, once);
            }
            if theme == "Classic" {
                let bg = crate::styles::theme_element_color(theme, "NXBACK")
                    .and_then(crate::styles::parse_color)
                    .unwrap();
                for color in defaults.values() {
                    let c = crate::styles::parse_color(color.as_str().unwrap()).unwrap();
                    assert!(
                        crate::styles::contrast_ratio(c, bg) >= 5.5,
                        "{theme} {color}"
                    );
                }
            }
        }
        let mut custom = extension_palette(Some(&R126_EXTENSION_SWATCHES));
        custom.insert(".jpg".into(), json!("#123456"));
        let mut s = Settings {
            values: serde_json::from_value(
                json!({"SchemaVersion":6,"Theme":"Classic","ExtensionColors":custom}),
            )
            .unwrap(),
        };
        s.normalize();
        assert_eq!(s.values["ExtensionColors"], Value::Object(custom));
        let mut imported=Settings{values:serde_json::from_value(json!({"SchemaVersion":6,"Theme":"GitHub","UseNexusFileColorMap":true,"NexusFileColorMapValues":{"NXBACK":"112233"},"ExtensionColors":extension_palette(None)})).unwrap()};
        imported.normalize();
        assert_eq!(
            imported.values["ExtensionColors"],
            Value::Object(extension_palette(None))
        );
    }

    #[test]
    fn batch1412_classic_stock_migrates_without_editing_custom_colors() {
        let old = extension_palette(Some(&BUILD48_CLASSIC_EXTENSION_SWATCHES));
        let mut stock = Settings::default();
        stock.set_text("Theme", "Classic");
        stock.values.insert("SchemaVersion".into(), json!(7));
        stock.values.insert("ExtensionColors".into(), json!(old));
        stock.normalize();
        assert_eq!(
            stock.values["ExtensionColors"],
            json!(default_extension_palette("Classic"))
        );
        assert!(
            default_extension_palette("Classic")
                .values()
                .all(|v| v == "#202020")
        );
        let mut custom = old.clone();
        custom.insert(".jpg".into(), json!("#123456"));
        stock.values.insert("SchemaVersion".into(), json!(7));
        stock.values.insert("ExtensionColors".into(), json!(custom));
        stock.normalize();
        assert_eq!(stock.values["ExtensionColors"], json!(custom));
        stock.set_text("Theme", "GitHub");
        stock.values.insert("SchemaVersion".into(), json!(7));
        stock.values["SkinColorOverrides"]["Classic"] = json!({"ExtensionColors":old,"NexusFileColorMapValues":{},"UseNexusFileColorMap":false});
        stock.normalize();
        stock.set_text("Theme", "Classic");
        assert_eq!(
            stock.values["ExtensionColors"],
            json!(default_extension_palette("Classic"))
        );
        let once = stock.values.clone();
        stock.normalize();
        assert_eq!(stock.values, once);
    }
    #[test]
    fn batch1511_shared_dark_stock_migrates_and_preserves_custom_maps() {
        assert_eq!(
            default_extension_palette("GitHub"),
            default_extension_palette("Nexus")
        );
        let old = extension_palette(Some(&BUILD49_GITHUB_EXTENSION_SWATCHES));
        let mut stock = Settings::default();
        stock.values.insert("SchemaVersion".into(), json!(8));
        stock.values.insert("ExtensionColors".into(), json!(old));
        stock.normalize();
        assert_eq!(
            stock.values["ExtensionColors"],
            json!(default_extension_palette("Nexus"))
        );
        stock.set_text("Theme", "Classic");
        stock.values.insert("SchemaVersion".into(), json!(8));
        stock.values.insert(
            "ExtensionColors".into(),
            json!(default_extension_palette("Nexus")),
        );
        stock.normalize();
        assert_eq!(
            stock.values["ExtensionColors"],
            json!(default_extension_palette("Classic"))
        );
        stock.set_text("Theme", "GitHub");
        let mut custom = old.clone();
        custom.insert(".jpg".into(), json!("#123456"));
        stock.values.insert("SchemaVersion".into(), json!(8));
        stock.values.insert("ExtensionColors".into(), json!(custom));
        stock.normalize();
        assert_eq!(stock.values["ExtensionColors"], json!(custom));
        stock.set_text("Theme", "Nexus");
        stock.values.insert("SchemaVersion".into(), json!(8));
        stock.values["SkinColorOverrides"]["GitHub"] = json!({"ExtensionColors":old,"NexusFileColorMapValues":{},"UseNexusFileColorMap":false});
        stock.normalize();
        stock.set_text("Theme", "GitHub");
        assert_eq!(
            stock.values["ExtensionColors"],
            json!(default_extension_palette("Nexus"))
        );
    }
    #[test]
    fn skin_palette_overrides_survive_switch_restart_and_empty_maps() {
        let mut s = Settings::default();
        let github = default_extension_palette("GitHub");
        assert_eq!(s.values["ExtensionColors"], Value::Object(github.clone()));
        s.set_text("Theme", "Classic");
        assert_eq!(
            s.values["ExtensionColors"],
            Value::Object(default_extension_palette("Classic"))
        );
        s.values.insert("ExtensionColors".into(), json!({}));
        s.values
            .insert("NexusFileColorMapValues".into(), json!({"NXFORE":"010203"}));
        s.set_flag("UseNexusFileColorMap", false);
        s.set_text("Theme", "Black");
        assert_eq!(s.text("Theme", ""), "Nexus");
        assert_eq!(
            s.values["ExtensionColors"],
            Value::Object(default_extension_palette("Nexus"))
        );
        s.values
            .insert("ExtensionColors".into(), json!({".zip":"#ABCDEF"}));
        s.values
            .insert("NexusFileColorMapValues".into(), json!({"NXBACK":"123456"}));
        s.set_flag("UseNexusFileColorMap", true);
        s.set_text("Theme", "GitHub");
        assert_eq!(s.values["ExtensionColors"], Value::Object(github));
        assert!(!s.flag("UseNexusFileColorMap", false));
        assert!(
            s.values["NexusFileColorMapValues"]
                .as_object()
                .unwrap()
                .is_empty()
        );
        let root =
            std::env::temp_dir().join(format!("ndr-skin-palette-restart-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("settings.json");
        s.save(&path).unwrap();
        let mut s = Settings::load(&path).unwrap();
        s.set_text("Theme", "Classic");
        assert_eq!(s.values["ExtensionColors"], json!({}));
        assert_eq!(
            s.values["NexusFileColorMapValues"],
            json!({"NXFORE":"010203"})
        );
        assert!(!s.flag("UseNexusFileColorMap", true));
        s.set_text("Theme", "Nexus");
        assert_eq!(s.values["ExtensionColors"], json!({".zip":"#ABCDEF"}));
        assert_eq!(
            s.values["NexusFileColorMapValues"],
            json!({"NXBACK":"123456"})
        );
        assert!(s.flag("UseNexusFileColorMap", false));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn nexus_migrates_only_the_complete_unedited_build16_swatch_set() {
        let build16: Map<String, Value> = crate::listing::DEFAULT_EXTENSION_COLORS
            .iter()
            .zip(BUILD16_EXTENSION_SWATCHES)
            .flat_map(|((_, extensions), color)| {
                extensions
                    .iter()
                    .map(move |ext| (format!(".{ext}"), serde_json::json!(color)))
            })
            .collect();
        let mut stock = Settings::default();
        stock
            .values
            .insert("SchemaVersion".into(), serde_json::json!(5));
        stock.set_text("Theme", "Black");
        stock
            .values
            .insert("ExtensionColors".into(), Value::Object(build16.clone()));
        stock.normalize();
        assert_eq!(stock.text("Theme", ""), "Nexus");
        assert_ne!(
            stock.values["ExtensionColors"],
            Value::Object(build16.clone())
        );
        let mut customized = build16;
        customized.insert(".jpg".into(), serde_json::json!("#221144"));
        let mut profile = Settings::default();
        profile
            .values
            .insert("SchemaVersion".into(), serde_json::json!(5));
        profile
            .values
            .insert("ExtensionColors".into(), Value::Object(customized.clone()));
        profile.normalize();
        assert_eq!(profile.values["ExtensionColors"], Value::Object(customized));
    }

    use super::*;
    #[test]
    fn unknown_fields_survive_save_and_malformed_input_is_reported() {
        let root = std::env::temp_dir().join(format!("ndr-settings-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("settings.json");
        std::fs::write(
            &path,
            br#"{"FutureField":{"Nested":[1,true]},"LeftPath":"old"}"#,
        )
        .unwrap();
        let mut settings = Settings::load(&path).unwrap();
        settings.set_text("LeftPath", "한글");
        settings.save(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert_eq!(
            loaded.values["FutureField"],
            serde_json::json!({"Nested":[1,true]})
        );
        assert_eq!(loaded.text("LeftPath", ""), "한글");
        std::fs::write(&path, b"{bad").unwrap();
        assert!(Settings::load(&path).is_err());
        std::fs::write(&path, b"[]").unwrap();
        assert!(Settings::load(&path).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn failed_atomic_save_preserves_old_data_and_removes_temporary_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = std::env::temp_dir().join(format!("ndr-settings-locked-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("settings.json");
        std::fs::write(&path, b"{\"Keep\":true}").unwrap();
        let guard = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let mut settings = Settings::default();
        settings.set_flag("Keep", false);
        assert!(settings.save(&path).is_err());
        drop(guard);
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"Keep\":true}");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn defaults_follow_the_original_default_ini_and_color_map() {
        // New profiles use the GitHub theme and the standard NDR file categories.
        let fresh = Settings::default();
        assert_eq!(fresh.text("Theme", ""), "GitHub");
        assert_eq!(fresh.values["ExtensionColors"][".zip"], "#808005");
        assert_eq!(fresh.values["ExtensionColors"][".jpg"], "#D658E6");
        assert_eq!(
            fresh.values["ExtensionColors"],
            Value::Object(default_extension_palette("Nexus"))
        );
        assert_eq!(
            fresh.values["ExtensionColors"].as_object().unwrap().len(),
            85
        );
        // Default pane (file list) font 16 px. Original points (MulDiv(size, 96, 72)): 12pt = 16px, 9pt = 12px.
        assert_eq!(fresh.values["ListFontSize"].as_f64(), Some(16.0));
        assert_eq!(
            (
                font_points_to_pixels(12.),
                font_points_to_pixels(9.),
                font_points_to_pixels(10.5)
            ),
            (16., 12., 14.)
        );
        assert_eq!(
            (font_pixels_to_points(14.), font_pixels_to_points(16.)),
            (10.5, 12.)
        );
        // The C# default Dark from before schema 4 becomes Black once; extension colors the user chose stay.
        let mut old = Settings { values: serde_json::from_value(serde_json::json!({"SchemaVersion": 3, "Theme": "Dark", "ExtensionColors": {".txt": "#112233"}})).unwrap() };
        old.normalize();
        assert_eq!(old.text("Theme", ""), "Nexus");
        assert_eq!(
            old.values["ExtensionColors"],
            serde_json::json!({".txt": "#112233"})
        );
        // Themes are only original skins: a previously chosen C# theme Dark becomes Black too. Emptied extension colors stay empty.
        let mut chosen = Settings {
            values: serde_json::from_value(
                serde_json::json!({"SchemaVersion": 4, "Theme": "Dark", "ExtensionColors": {}}),
            )
            .unwrap(),
        };
        chosen.normalize();
        assert_eq!(chosen.text("Theme", ""), "Nexus");
        assert!(
            chosen.values["ExtensionColors"]
                .as_object()
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    fn schema_migrations_preserve_original_toolbar_hidden_tree_and_theme_behavior() {
        let mut settings=Settings{values:serde_json::from_value(serde_json::json!({"SchemaVersion":0,"ShowDeleteButton":false,"ShowHiddenFiles":true,"ShowFolderTree":true,"NavigateOnPathClick":true,"Theme":"NexusFile Color Map","UseLogicalSort":false,"LogicalSort":true,"Future":{"Keep":[1,2]},"ExternalPrograms":{"rar":"C:\\Tools\\rar.exe"}})).unwrap()};
        settings.normalize();
        assert_eq!(settings.values["SchemaVersion"], CURRENT_SCHEMA_VERSION);
        assert_eq!(
            settings.text("LeftFolderSortMode", ""),
            "Auto",
            "original default foldersort=0"
        );
        // Schema 5: the old stored default "Name" becomes "Auto" once; a choice saved after that stays.
        let mut old = Settings { values: serde_json::from_value(serde_json::json!({"SchemaVersion": 4, "LeftFolderSortMode": "Name", "RightFolderSortMode": "Size"})).unwrap() };
        old.normalize();
        assert_eq!(
            (
                old.text("LeftFolderSortMode", ""),
                old.text("RightFolderSortMode", "")
            ),
            ("Auto".to_owned(), "Size".to_owned())
        );
        old.set_text("LeftFolderSortMode", "Name");
        old.normalize();
        assert_eq!(old.text("LeftFolderSortMode", ""), "Name");
        assert!(!settings.flag("ShowDeleteToolbarButton", true));
        assert!(settings.flag("ShowDeleteButton", false));
        assert!(settings.flag("LeftShowHiddenFiles", false));
        assert!(settings.flag("RightShowHiddenFiles", false));
        assert!(settings.flag("ShowLeftFolderTree", false));
        assert!(settings.flag("ShowRightFolderTree", false));
        assert_eq!(settings.values["PathClickMode"], 1);
        assert_eq!(
            settings.values["EscapeKeyAction"], 0,
            "original default ini esckey=0 (minimize)"
        );
        assert!(settings.flag("UseNexusFileColorMap", false));
        assert_eq!(settings.text("Theme", ""), "Nexus");
        assert!(!settings.flag("UseLogicalSort", true));
        assert!(settings.flag("LogicalSort", false));
        assert_eq!(settings.values["Future"]["Keep"], serde_json::json!([1, 2]));
        assert_eq!(
            settings.values["ExternalPrograms"]["rar"],
            r"C:\Tools\rar.exe"
        );
    }
    #[test]
    fn main_window_minimum_normalizes_defaults_and_old_saved_bounds() {
        let mut settings = Settings::default();
        assert_eq!(settings.values["WindowWidth"].as_f64(), Some(960.0));
        assert_eq!(settings.values["WindowHeight"].as_f64(), Some(720.0));
        settings.set_flag("HasWindowBounds", true);
        settings.set_flag("WindowMaximized", true);
        settings.values.insert("WindowWidth".into(), json!(800.0));
        settings.values.insert("WindowHeight".into(), json!(600.0));
        settings.values.insert("WindowLeft".into(), json!(120.0));
        settings.normalize();
        assert_eq!(settings.values["WindowWidth"].as_f64(), Some(960.0));
        assert_eq!(settings.values["WindowHeight"].as_f64(), Some(720.0));
        assert_eq!(settings.values["WindowLeft"].as_f64(), Some(120.0));
        assert!(settings.flag("WindowMaximized", false));
        settings.values.insert("WindowWidth".into(), json!(1500.0));
        settings.values.insert("WindowHeight".into(), json!(900.0));
        settings.normalize();
        assert_eq!(settings.values["WindowWidth"].as_f64(), Some(1500.0));
        assert_eq!(settings.values["WindowHeight"].as_f64(), Some(900.0));
    }
    #[test]
    fn normalization_handles_wrong_shapes_and_bounds_without_losing_unknown_objects() {
        let mut settings=Settings{values:serde_json::from_value(serde_json::json!({"SchemaVersion":3,"ShowDeleteToolbarButton":false,"WindowWidth":1,"WindowHeight":99999,"FolderTreeDepth":0,"LeftColumnCount":99,"ThumbnailSize":4,"Language":" ","WorkingFolders":[null,7,"C:\\docs"],"Favorites":["C:\\first",null],"FavoriteNames":null,"ExternalPrograms":{"future":{"args":["keep"]}},"CommandHistory":{"bad":true},"RemoteSites":null,"WindowTop":{},"FunctionKeys":[]})).unwrap()};
        settings.normalize();
        assert_eq!(
            settings.values["WindowWidth"].as_f64(),
            Some(MAIN_WINDOW_MIN_WIDTH)
        );
        assert_eq!(settings.values["WindowHeight"].as_f64(), Some(8192.));
        assert_eq!(settings.values["FolderTreeDepth"], 1);
        assert_eq!(settings.values["LeftColumnCount"], 19);
        assert_eq!(settings.values["ThumbnailSize"], 32);
        assert_eq!(
            settings.strings("WorkingFolders"),
            ["", "", r"C:\docs", "", ""]
        );
        assert_eq!(settings.strings("FavoriteNames"), ["first"]);
        assert_eq!(settings.text("Language", ""), "ko");
        assert!(settings.values["CommandHistory"].is_array());
        assert!(settings.values["RemoteSites"].is_array());
        assert!(settings.values["FunctionKeys"].is_object());
        assert_eq!(
            settings.values["ExternalPrograms"]["future"]["args"],
            serde_json::json!(["keep"])
        );
        let once = settings.values.clone();
        settings.normalize();
        assert_eq!(settings.values, once);
    }
}
