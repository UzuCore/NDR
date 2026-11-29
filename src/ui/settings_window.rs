//! Moves the rows of C# SettingsWindow into the original TfPreferences ("options") page order (file list, folder tree, color, options, programs, paths, function keys, other) with [formPreferences] text,
//! and puts rows only in the C# version on a final "NDR" page. Each row keeps the C# key and default,
//! OK = Commit (the same conversion and range per key, a "preferences" warning box when invalid), cancel. Extension color import/export (.col/.json), function key edit button.
//! Applying after OK follows C# ShowOptionsAsync (language, menus, theme, both panes, view, refresh, save).
//! Difference (HANDOFF): an English UI shows all row names in English (C# only those in the language file); single instance, activation hotkey and window transparency changes take effect from the next start.
use super::original_dialogs::{DialogKind, DialogResult};
use super::*;
use ndr::msgbox::{IDYES, MB_ICONEXCLAMATION, MB_ICONQUESTION, MB_OK, MB_YESNO};
use serde_json::{Map, Value, json};

#[path = "fluent_settings.rs"]
pub(super) mod fluent;

fn display_setting_text(language: &compat::Language, key: &str, korean: &str, english: &str) -> String {
    language.localized(&format!("NDR.SETTINGS_DISPLAY_{}", key.to_ascii_uppercase()), korean, english)
}

/// One row (C# AddCheck/AddText/AddFolderPath/AddProgramPath/AddCombo/AddSlider/AddSection and notice text).
#[derive(Clone, Debug)]
pub(super) enum Row {
    Section(String),
    Note(String),
    Check { key: String, label: String, value: bool },
    Text { key: String, label: String, value: String, read_only: bool, max: usize, upper: bool },
    Folder { key: String, label: String, value: String, default: PathBuf },
    Program { key: String, label: String, value: String },
    /// (value, shown text) list and the chosen row. None when the value is not in the list (C# SelectedValue = null -> empty value).
    Combo { key: String, label: String, choices: Vec<(String, String)>, selected: Option<usize> },
    Slider { key: String, label: String, value: f32 },
    ColorButtons,
    FunctionKeys,
    /// Original btnListFont / btnTreeFont ("change font", TFontDialog). tree = folder tree font.
    FontButton { tree: bool, label: String },
}

pub(super) struct SettingsForm {
    language: compat::Language,
    pub tab: usize,
    pub tabs: Vec<Vec<Row>>,
    /// Page names (the 8 original TabSheet.ts* + "NDR").
    pub tab_titles: Vec<String>,
    /// C# _draft (a copy of the original settings). Function key editing and color table import change it directly.
    pub draft: ndr::settings::Settings,
    /// Color group chosen in the original lbExtColor (extensions sharing a color).
    pub color_selected: Option<usize>,
    /// Original TColorDialog.Color (last chosen color, COLORREF). Initial color when adding.
    pub last_color: u32,
    /// Original tsColor texts: lExtColor, btnAddColor, btnEditColor, btnDelColor, btnSaveColorMap, btnImportColor, lHelp, lBasicColor.
    color_captions: [String; 8],
    /// Original lbBasicColor rows (ListBox.lbBasicColor, 23 rows separated by ';': 0 and 16 headers, 15 an empty row).
    basic_items: Vec<String>,
    /// Original btnOk, btnCancel, btnApply texts.
    button_captions: [String; 3],
    /// Group and notice texts of the original TfPreferences (used when drawing pages at original positions).
    captions: std::collections::HashMap<&'static str, String>,
    browse_folder: String,
    browse_program: String,
    /// Original tsFunctionKey lvFunctionKey (F1-F12, ^F1-^F11).
    pub function_keys: super::function_key_editor::FunctionKeyEditorForm,
}

/// Original FUN_00450b94/0x44ed5c: lbBasicColor row index -> TNXBasicColor index (none for headers 0, 16 and the empty row 15).
pub(super) fn basic_color_index(row: usize) -> Option<usize> {
    match row {
        0 | 15 | 16 => None,
        1..=14 => Some(row - 1),
        _ => Some(row - 3),
    }
}

/// Base colors from the settings (NexusFileColorMapValues, otherwise the .col defaults). "RRGGBB".
pub(super) fn basic_color(draft: &ndr::settings::Settings, index: usize) -> Option<String> {
    let (key, default) = ndr::styles::DEFAULT_ELEMENTS.get(index)?;
    let stored=draft.flag("UseNexusFileColorMap",false).then(||draft.values.get("NexusFileColorMapValues")
        .and_then(|m|m.get(*key)).and_then(Value::as_str).and_then(ndr::styles::parse_color)).flatten();
    Some(stored.map(|[r,g,b,_]|format!("{r:02X}{g:02X}{b:02X}")).unwrap_or_else(||ndr::styles::theme_element_color(&draft.text("Theme",ndr::styles::DEFAULT_THEME),key).unwrap_or(default).to_owned()))
}

/// lbExtColor entries of the original TNXFileColorMap: extensions of one color on one row ("TXT;DOC", color), in first-appearance color order of the ExtensionColors text (".txt=#RRGGBB; ...").
pub(super) fn color_groups(text: &str) -> Vec<(String, Vec<String>)> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for (extension, color) in parse_extension_colors(text).unwrap_or_default() {
        let name = extension.trim_start_matches('.').to_uppercase();
        match groups.iter_mut().find(|(c, _)| c.eq_ignore_ascii_case(&color)) {
            Some((_, names)) => names.push(name),
            None => groups.push((color, vec![name])),
        }
    }
    groups
}

/// Turns the groups back into ExtensionColors text.
fn groups_text(groups: &[(String, Vec<String>)]) -> String {
    groups.iter().flat_map(|(color, names)| names.iter().map(move |n| format!(".{}={color}", n.to_lowercase()))).collect::<Vec<_>>().join("; ")
}

/// Original FUN_0044ee6c (split on ';', drop empty pieces). A leading dot is removed.
fn split_extensions(text: &str) -> Vec<String> {
    text.split(';').map(|s| s.trim().trim_start_matches('.').to_uppercase()).filter(|s| !s.is_empty()).collect()
}

/// "#RRGGBB" ↔ COLORREF(0x00BBGGRR).
pub(super) fn colorref_of(hex: &str) -> u32 {
    let value = u32::from_str_radix(hex.trim_start_matches('#'), 16).unwrap_or(0);
    ((value & 0xFF) << 16) | (value & 0xFF00) | ((value >> 16) & 0xFF)
}
pub(super) fn hex_of(colorref: u32) -> String {
    format!("#{:02X}{:02X}{:02X}", colorref & 0xFF, (colorref >> 8) & 0xFF, (colorref >> 16) & 0xFF)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum SettingsAction {
    BrowseFolder(usize),
    BrowseProgram(usize),
    ImportColors,
    ExportColors,
    /// Original btnAddColor, btnEditColor, btnDelColor and lbExtColor double click.
    AddColor,
    EditColor,
    DeleteColor,
    ChangeColor,
    /// Original lbBasicColorDblClick (0x44ed5c): change a base color (TNXBasicColor index).
    ChangeBasicColor(usize),
    /// Original btnFontClick (Tag 0 = file list, 1 = folder tree).
    ChooseFont(bool),
    /// Original btnBrowse1/2 (start folder "..."): picks a folder for the text row.
    BrowseText(usize),
    /// Original btnEditFunc (also lvFunctionKey double click): edits the chosen key with TfEditFunction.
    EditFunctionKey,
    /// Original btnFuncDelete: resets the chosen key to default.
    ResetFunctionKey,
    /// Original btnApplyClick: checks and applies like OK but keeps the window.
    Apply,
    Ok,
    Cancel,
}

/// A language appears only when the corresponding catalog is available.
pub(super) fn available_languages(resources: &Path) -> Vec<(String, String)> {
    let codes = compat::available_codes(&resources.join("Languages"));
    let mut list: Vec<_> = compat::BUILTIN_LANGUAGES.iter()
        .filter(|(code, _)| codes.iter().any(|file| file.eq_ignore_ascii_case(code)))
        .map(|(code, name)| ((*code).to_owned(), (*name).to_owned()))
        .collect();
    list.sort_by(|a, b| a.1.cmp(&b.1));
    list
}

/// C# ParseExtensionColors: ".ext=#RRGGBB" separated by semicolons, extensions lower case, colors upper case.
pub(super) fn parse_extension_colors(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut result: Vec<(String, String)> = Vec::new();
    for entry in text.split(';').map(str::trim).filter(|e| !e.is_empty()) {
        let Some(separator) = entry.find('=').filter(|s| *s > 0) else {
            return Err(format!("확장자 색상 규칙 형식이 잘못되었습니다: {entry}"));
        };
        let mut extension = entry[..separator].trim().trim_start_matches('*').to_owned();
        if !extension.starts_with('.') {
            extension.insert(0, '.');
        }
        let color = entry[separator + 1..].trim();
        let bad_name = extension.chars().any(|c| "\"<>|:*?\\/".contains(c) || (c as u32) < 32);
        if !(2..=32).contains(&extension.chars().count()) || bad_name || color.len() != 7 || !color.starts_with('#') || !color[1..].chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("확장자 색상 규칙은 .확장자=#RRGGBB 형식이어야 합니다: {entry}"));
        }
        let extension = extension.to_lowercase();
        result.retain(|(k, _)| *k != extension);
        result.push((extension, color.to_uppercase()));
    }
    Ok(result)
}

fn row_key(row: &Row) -> Option<&str> {
    match row {
        Row::Check { key, .. } | Row::Text { key, .. } | Row::Folder { key, .. } | Row::Program { key, .. } | Row::Combo { key, .. } | Row::Slider { key, .. } => Some(key),
        _ => None,
    }
}

fn relabel(mut row: Row, text: String) -> Row {
    if let Row::Check { label, .. } | Row::Text { label, .. } | Row::Folder { label, .. } | Row::Program { label, .. } | Row::Combo { label, .. } | Row::Slider { label, .. } = &mut row {
        *label = text;
    }
    row
}

/// Page order of the original TfPreferences (DFM -Tree): tsDisplay, tsTree, tsColor, tsOption, tsExtProgram, tsPath, tsFunctionKey, tsEtc.
/// Rows with the same setting in the original move to that page, order and text ([formPreferences] Caption.*, ComboBox.*); rows only in the C# version stay on the final "NDR" page
/// in their original order (headers and notices with no remaining rows are dropped).
fn original_pages(built: Vec<Vec<Row>>, language: &compat::Language, _ko: bool) -> (Vec<String>, Vec<Vec<Row>>) {
    let lang = |key: &str, fallback: &str| language.text(&format!("formPreferences.{key}"), fallback);
    let mut pool: Vec<Option<Row>> = built.into_iter().flatten().map(Some).collect();
    let mut take = |key: &str, label: Option<String>| -> Option<Row> {
        let index = pool.iter().position(|r| r.as_ref().and_then(row_key) == Some(key))?;
        let row = pool[index].take()?;
        Some(match label {
            Some(label) => relabel(row, label),
            None => row,
        })
    };
    // When the original ComboBox has the same number of entries, only the shown text becomes the original (values unchanged).
    let combo_texts = |row: Option<Row>, key: &str| -> Option<Row> {
        let mut row = row?;
        if let Row::Combo { choices, .. } = &mut row {
            let texts: Vec<String> = language.primary_raw(&format!("formPreferences.{key}")).unwrap_or_default().split(';').map(str::to_owned).collect();
            if texts.len() == choices.len() {
                for ((_, display), text) in choices.iter_mut().zip(texts) {
                    *display = text;
                }
            }
        }
        Some(row)
    };
    let section = |key: &str, fallback: &str| Some(Row::Section(lang(key, fallback).replace('&', "")));
    // Row names are the VCL Caption as is ('&' access key). Checkboxes are pressed with that letter, and '&' is removed when shown as text.
    let l = |key: &str, _fallback: &str| language.primary_raw(&format!("formPreferences.{key}")).map(str::to_owned);
    let mut file_list = vec![
        section("GroupBox.gbFont", "Font"),
        take("ListFont", l("Caption.lListFont", "File List:")),
        take("ListFontSize", None),
        Some(Row::FontButton { tree: false, label: lang("Caption.btnListFont", "Change Font").replace('&', "") }),
        section("RadioGroup.rgCharCase", "Charcase"),
        take("CharacterCase", l("RadioGroup.rgCharCase", "Charcase")),
        section("GroupBox.gbViewStyle", "File List"),
        take("ShowIcons", l("Caption.chkShowIcon", "Show Icon")),
        take("ShowDriveList", l("Caption.chkDriveList", "Show Drive List")),
        take("ShowColumnLines", l("Caption.chkShowColLine", "Show Grid Column Line")),
        take("ShowRowLines", l("Caption.chkShowRowLine", "Show Grid Row Line")),
        take("UseLogicalSort", l("Caption.chkUseLogicalSort", "Use logical sort in file list")),
        take("ListLineSpace", l("Caption.lLineSpace", "Line Space:")),
        take("ThumbnailSize", l("Caption.lThumbSize", "Thumb Size:")),
    ];
    for (side, n) in [("Left", "1"), ("Right", "2")] {
        file_list.push(section(&format!("Caption.lListView{n}"), if n == "1" { "Left Pane" } else { "Right Pane" }));
        let view = take(&format!("{side}ViewStyle"), l(&format!("Caption.lViewStyle{n}"), "List Style"));
        file_list.push(combo_texts(view, &format!("ComboBox.cbViewStyle{n}")));
        file_list.push(take(&format!("{side}AlwaysShowFolderSize"), l(&format!("Caption.chkAlwaysShowSize{n}"), "Always Show Size")));
        file_list.push(take(&format!("{side}AutoFolderSize"), None));
        file_list.push(take(&format!("{side}ScrollStep"), l(&format!("Caption.chkScrollStep{n}"), "Scroll by Page")));
        let sort = take(&format!("{side}SortMode"), l(&format!("Caption.lSort{n}"), "Sort"));
        file_list.push(combo_texts(sort, &format!("ComboBox.cbSort{n}")));
        file_list.push(take(&format!("{side}SortDescending"), l(&format!("Caption.chkSortDesc{n}"), "Descend")));
        file_list.push(take(&format!("{side}ShowHiddenFiles"), l(&format!("Caption.chkShowHidden{n}"), "Show Hidden Files")));
        // Original cbColumn1/2 ("자동;1열;...;6열"): the first 7 entries use the original text; NDR's own 7-19 columns use the same form (the "6" of "6열" replaced).
        let mut columns = take(&format!("{side}ColumnCount"), l(&format!("Caption.lColumn{n}"), "Column"));
        if let Some(Row::Combo { choices, .. }) = columns.as_mut() {
            let texts: Vec<String> = lang(&format!("ComboBox.cbColumn{n}"), "").split(';').map(str::to_owned).collect();
            if texts.len() == 7 {
                let pattern = texts[6].clone();
                for (index, (_, display)) in choices.iter_mut().enumerate() {
                    *display = texts.get(index).cloned().unwrap_or_else(|| pattern.replacen('6', &index.to_string(), 1));
                }
            }
        }
        file_list.push(columns);
    }
    file_list.extend([
        section("GroupBox.gbFormat", "Format"),
        take("DateFormat", l("Caption.lDateFormat", "Date Format:")),
        take("UseDateAge", l("Caption.chkUseDateAge", "Use Date Age")),
        take("TimeFormat", l("Caption.lTimeFormat", "Time Format:")),
        combo_texts(take("SizeUnit", l("Caption.lSizeFormat", "Size Format:")), "ComboBox.cbSizeFormat"),
        take("UseThousandsSeparator", l("Caption.chkThousandsSeparator", "Use Thousands Separator")),
        take("AttachExtensionToName", l("Caption.chkAttachExt", "Attach Extension to name")),
    ]);
    let tree = vec![
        take("TreeWindowMatchesMainSize", l("Caption.chkTreeMainWndSize", "Open folder tree window with size of main window")),
        take("SaveFolderTreeState", Some(language.localized("NDR.UI_SETTINGS_SAVE_THE_FOLDER_TREE_80D264", "폴더 트리 펼침 상태 저장 (NDR 사용자 설정에 보관)", "Save the folder tree expansion state (in NDR user settings)"))),
        take("ShowHiddenFoldersInTree", l("Caption.chkTreeShowHidden", "Show Hidden Folders")),
        take("ShowFolderTreeIcons", l("Caption.chkTreeShowIcon", "Show Icon")),
        take("FolderTreeItemWidth", l("Caption.lItemWidth", "Folder Name Width:")),
        section("GroupBox.gbTreeFont", "Font"),
        take("FolderTreeFont", l("Caption.lTreeFont", "Folder Tree:")),
        take("FolderTreeFontSize", None),
        Some(Row::FontButton { tree: true, label: lang("Caption.btnTreeFont", "Change Font").replace('&', "") }),
    ];
    let color = vec![take("UseNexusFileColorMap", None), take("ExtensionColors", None), Some(Row::ColorButtons)];
    let option = vec![
        take("SelectFolders", l("Caption.chkSelectAllFolder", "Select folder when select all")),
        take("UseExplorerMenu", l("Caption.chkExplorerMenu", "Use an explorer menu for right click")),

        take("RemoveReadOnlyWhenCopying", l("Caption.chkRemoveReadOnly", "Remove read only attribute when copying from CD/DVD")),
        take("SaveDriveFolders", l("Caption.chkDriveFolders", "Save last folder of each drive")),
        take("ConfirmDragDrop", l("Caption.chkConfirmDrop", "Confirm on drag and drop operation")),
        take("PlayCompletionSound", l("Caption.chkCompleteSound", "Play sound when operation is completed")),
        take("PlayWaveInProgram", l("Caption.chkPlayWave", "Play .wav(Wave Sound) file in this program.")),
        take("UseTabs", l("Caption.chkUseTab", "Use Tabs")),
        take("ShowDeleteButton", l("Caption.chkShowDeleteButton", "Show 'Delete' button on delete confirmation dialog")),
        take("DefaultDeleteButton", l("Caption.lDefDelBtn", "Default Button :")),
        take("EscapeKeyAction", l("Caption.lESC", "ESC function:")),
    ];
    // The original gbArchive (external archivers ARJ, RAR, 7Z, ALZ) was removed (user request: archives always use the bundled 7-Zip).
    let programs = vec![
        section("GroupBox.gbPrograms", "External Program"),
        take("TextViewerPath", l("Caption.lView", "View:")),
        take("TextEditorPath", l("Caption.lEdit", "Edit:")),
    ];
    let path = vec![
        section("GroupBox.gbMyFolders", "Paths"),
        Some(Row::Note(lang("Caption.lHelpPath", "Leave blank to use system default path"))),
        take("SpecialFolder:Documents", l("Caption.lMyDocuments", "Documents:")),
        take("SpecialFolder:Pictures", l("Caption.lMyPictures", "Pictures:")),
        take("SpecialFolder:Music", l("Caption.lMyMusic", "Music:")),
        take("SpecialFolder:Videos", l("Caption.lMyVideos", "Videos:")),
        take("SpecialFolder:Downloads", l("Caption.lPathDownloads", "Downloads:")),
        section("GroupBox.gbStartPath", "Start Folder"),
        Some(Row::Note(lang("Caption.lHelpStartPath", "Always start NexusFile  with following folders"))),
        take("LeftStartPathEnabled", l("Caption.chkStartPath1", "Left Pane:")),
        take("LeftStartPath", None),
        take("RightStartPathEnabled", l("Caption.chkStartPath2", "Right Pane:")),
        take("RightStartPath", None),
    ];
    let activation = format!("{} {}", lang("Caption.lActivateKey", "Bring NexusFile to front:").trim(), lang("Caption.lWinKey", "WinKey + ").trim());
    let etc = vec![
        take("MaxRecentFileCount", l("Caption.lMostUsedFolder", "The number of recent folder on Select Destination dialog:")),
        take("ExplorerShortcutKey", Some(activation)),
        Some(Row::Note(format!(
            "{} {}",
            lang("Caption.lApplyAfterRestart", "(Restart required)"),
            language.localized("NDR.UI_SETTINGS_LIKE_THE_ORIGINAL_ONLY_929B45", "원본처럼 Win+문자로만 등록합니다. 다른 프로그램이 그 조합을 쓰고 있으면 등록하지 않고 안내합니다.", "Like the original, only Win+letter is registered. If another program uses it, nothing is registered and a message is shown.")
        ))),
        take("CheckForUpdatesOnStartup", l("Caption.chkCheckUpdate", "Check update when program starts")),
        take("UseDescriptionFile", None),
        take("UseSingleInstance", l("Caption.chkRunOnce", "Allow only one NexusFile running")),
        take("UseAlternateDriveHandling", l("Caption.chkHanShiftDrive", "Use Shift + Drive Letter regardless of input mode")),
        take("HideWhenMinimized", l("Caption.chkHideWhenMinimized", "Hide when minimized")),
        section("GroupBox.gbAlpha", "Window Transparency"),
        take("UseWindowAlpha", l("Caption.chkAlphaWindow", "Use Transparent Window")),
        take("WindowAlpha", Some(format!("{} — {}", lang("Caption.lTransMin", "Transparent"), lang("Caption.lTransMax", "Opaque")))),
        take("UseMenuAlpha", l("Caption.chkMenuAlpha", "Use Transparent Menu")),
    ];
    let function_keys = {
        let index = pool.iter().position(|r| matches!(r, Some(Row::FunctionKeys)));
        vec![index.and_then(|i| pool[i].take())]
    };
    // These preferences already have a direct command in the original
    // View / Skin / Language menus. Keep the stored value intact and do
    // not offer a second UI for it in the NDR-only settings page.
    // ShowFavoritesBar is an old unused C# placeholder (no renderer).
    const REDUNDANT_NDR_ROWS: &[&str] = &[
        "DualPaneMode", "ShowToolBar", "ShowFunctionBar", "ShowVerticalBar",
        "ShowDriveButtons", "ShowFolderDiskInfoBar", "ShowFileInfoBar",
        "ShowExtensionInfoBar", "ShowLeftFolderTree", "ShowRightFolderTree",
        "Theme", "Language", "ShowFavoritesBar",
    ];
    for slot in &mut pool {
        if slot.as_ref().and_then(row_key).is_some_and(|key| REDUNDANT_NDR_ROWS.contains(&key)) {
            *slot = None;
        }
    }
    // Remaining rows are useful NDR-only preferences. Headers and notices
    // only survive when their group still contains settings.
    let mut rest = Vec::new();
    for (i, row) in pool.iter().enumerate() {
        let Some(row) = row else { continue };
        if matches!(row, Row::ColorButtons) {
            continue;
        }
        if matches!(row, Row::Note(_)) {
            let previous_stays = i > 0 && matches!(&pool[i - 1], Some(r) if !matches!(r, Row::Section(_) | Row::Note(_) | Row::ColorButtons));
            if !previous_stays {
                continue;
            }
        }
        if matches!(row, Row::Section(_)) {
            let alive = pool[i + 1..].iter().take_while(|r| !matches!(r, Some(Row::Section(_)))).any(|r| matches!(r, Some(row) if !matches!(row, Row::Note(_) | Row::Section(_) | Row::ColorButtons)));
            if !alive {
                continue;
            }
        }
        rest.push(row.clone());
    }
    let titles = [
        ("TabSheet.tsDisplay", "File List"),
        ("TabSheet.tsTree", "Folder Tree"),
        ("TabSheet.tsColor", "Color"),
        ("TabSheet.tsOption", "Option"),
        ("TabSheet.tsExtProgram", "Programs"),
        ("TabSheet.tsPath", "Path"),
        ("TabSheet.tsFunctionKey", "Function Key"),
        ("TabSheet.tsEtc", "Etc"),
    ]
    .iter()
    .map(|(key, fallback)| lang(key, fallback))
    .chain(std::iter::once(language.text("NDR.UI_SETTINGS_LABORATORY", "Laboratory")))
    .collect();
    let pages = [file_list, tree, color, option, programs, path, function_keys, etc].into_iter().map(|page| page.into_iter().flatten().collect()).chain(std::iter::once(rest)).collect();
    (titles, pages)
}

fn object(settings: &ndr::settings::Settings, key: &str) -> Map<String, Value> {
    settings.values.get(key).and_then(Value::as_object).cloned().unwrap_or_default()
}
fn text_of(settings: &ndr::settings::Settings, key: &str) -> String {
    match settings.values.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}
fn font_point_text(points: f64) -> String {
    let shown = format!("{points:.1}");
    shown.strip_suffix(".0").unwrap_or(&shown).to_owned()
}

fn number_text(settings: &ndr::settings::Settings, key: &str) -> String {
    settings.values.get(key).and_then(Value::as_f64).map(|v| if v.fract() == 0.0 { format!("{}", v as i64) } else { v.to_string() }).unwrap_or_default()
}

impl SettingsForm {
    pub(super) fn new(source: &ndr::settings::Settings, language: &compat::Language, resources: &Path) -> Self {
        let draft = source.clone();
        // The active catalog is authoritative, including --language overrides.
        // The saved draft can still have the previous language until Apply.
        let ko = language.code == "ko";
        let lang = |key: &str, fallback: &str| language.text(&format!("formPreferences.{key}"), fallback);
        let flag = |key: &str, default: bool| draft.flag(key, default);
        let check = |key: &str, label: String, default: bool| Row::Check { key: key.into(), label, value: draft.flag(key, default) };
        let text = |key: &str, label: String, value: String| Row::Text { key: key.into(), label, value, read_only: false, max: usize::MAX, upper: false };
        let combo = |key: &str, label: String, values: &[&str], selected: &str| {
            let choices: Vec<(String, String)> = values.iter().map(|v| {
                let label = if key == "Theme" {
                    // Theme identifiers are product names, not translated settings.
                    (*v).to_owned()
                } else {
                    match *v {
                        "Auto" => language.text("NDR.UI_SETTINGS_AUTO_44B5D1", v),
                        "Name" => language.text("RES.FIELD_NAME", v),
                        "Extension" => language.text("RES.FIELD_EXT", v),
                        "Size" => language.text("RES.FIELD_SIZE", v),
                        "Modified" => language.text("RES.FIELD_DATEMODIFIED", v),
                        "Attributes" => language.text("RES.FIELD_ATTR", v),
                        "None" | "Names" | "Details" | "Thumbnails" | "Time" | "Category" | "Color" =>
                            language.text(&format!("NDR.SETTINGS_CHOICE_{}", v.to_ascii_uppercase()), v),
                        _ => (*v).to_owned(),
                    }
                };
                ((*v).to_owned(), label)
            }).collect();
            let selected = choices.iter().position(|(v, _)| v == selected);
            Row::Combo { key: key.into(), label, choices, selected }
        };
        let choice_row = |key: &str, label: String, choices: Vec<(String, String)>, selected: &str| {
            let selected = choices.iter().position(|(v, _)| v == selected);
            Row::Combo { key: key.into(), label, choices, selected }
        };
        // General.
        let mut general = vec![
            check("DualPaneMode", language.localized("NDR.UI_SETTINGS_SHOW_TWO_PANES_FF5C36", "두 패널 표시", "Show two panes"), true),
            check("StartWithRightPaneActive", language.localized("NDR.UI_SETTINGS_ACTIVATE_THE_RIGHT_PANE_ACE5C1", "시작할 때 오른쪽 패널 활성화", "Activate the right pane at startup"), false),
            check("UseTabs", language.localized("NDR.UI_SETTINGS_USE_TABS_0B7EE8", "탭 사용", "Use tabs"), true),
            check("ShowToolBar", language.localized("NDR.UI_SETTINGS_SHOW_THE_MAIN_TOOLBAR_1B9356", "주요 도구 모음 표시", "Show the main toolbar"), true),
            check("ShowFunctionBar", language.localized("NDR.UI_SETTINGS_SHOW_FUNCTION_KEYS_345DD2", "기능키 표시", "Show function keys"), true),
            check("ShowVerticalBar", language.localized("NDR.UI_SETTINGS_SHOW_THE_VERTICAL_BAR_581B30", "수직 도구 모음 표시(작업 폴더 단추, FTP 전송 막대)", "Show the vertical bar (work folder buttons, FTP transfer bar)"), true),
            check("ShowAddressBar", language.localized("NDR.UI_SETTINGS_SHOW_THE_ADDRESS_BAR_F11EFC", "경로 표시", "Show the address bar"), true),
            check("ShowIcons", language.localized("NDR.UI_SETTINGS_SHOW_FILE_ICONS_29244C", "파일 아이콘 표시", "Show file icons"), true),
            check("UseOverlayIcons", lang("Caption.chkOverlayIcons", if ko { "셸 아이콘 오버레이 표시" } else { "Show Shell icon overlays" }), true),
            check("ConfirmDelete", language.localized("NDR.UI_SETTINGS_CONFIRM_BEFORE_DELETING_C13428", "삭제 전에 확인", "Confirm before deleting"), true),
            check("ConfirmDragDrop", language.localized("NDR.UI_SETTINGS_CONFIRM_DRAG_OPERATIONS_758376", "드래그 작업 확인", "Confirm drag operations"), true),
            check("SelectFolders", lang("Caption.chkSelectAllFolder", "Select folders when execute select all function"), false),
            check("ShowDeleteButton", lang("Caption.chkShowDeleteButton", "Show 'Delete' button on delete confirmation dialog"), true),
            Row::Check { key: "ShowDeleteToolbarButton".into(), label: language.localized("NDR.UI_SETTINGS_SHOW_THE_NDR_DELETE_F59DB8", "NDR 삭제 도구 버튼 표시", "Show the NDR delete toolbar button"), value: draft.values.get("ShowDeleteToolbarButton").and_then(Value::as_bool).unwrap_or(true) },
        ];
        let mut delete_labels: Vec<String> = lang("ComboBox.cbDefDelBtn", "Delete;Yes;No").split(';').map(|s| s.trim().to_owned()).collect();
        if delete_labels.len() != 3 {
            delete_labels = vec!["Delete".into(), "Yes".into(), "No".into()];
        }
        let delete_default = draft.values.get("DefaultDeleteButton").and_then(Value::as_i64).unwrap_or(2).clamp(0, 2).to_string();
        general.push(choice_row("DefaultDeleteButton", lang("Caption.lDefDelBtn", "Default button for a delete warning dialog:"), delete_labels.into_iter().enumerate().map(|(i, l)| (i.to_string(), l)).collect(), &delete_default));
        general.extend([
            check("UseRecycleBin", language.localized("NDR.UI_SETTINGS_DELETE_TO_THE_RECYCLE_B00473", "기본 삭제는 휴지통 사용", "Delete to the Recycle Bin by default"), true),
            check("UseDescriptionFile", language.localized("NDR.SETTINGS_READ_DESCRIPTION_FILE", "descript.ion 설명 읽기", "Read descript.ion comments"), true),
            check("UseContentComparison", language.localized("NDR.UI_SETTINGS_COMPARE_FILE_CONTENTS_IN_F5A20C", "폴더 비교에서 파일 내용 확인", "Compare file contents in folder comparison"), true),
            check("ShowHiddenFoldersInTree", language.localized("NDR.UI_SETTINGS_SHOW_HIDDEN_FOLDERS_IN_7A053E", "폴더 트리에서 숨김 폴더 표시", "Show hidden folders in the folder tree"), false),
            check("ShowFolderTreeIcons", language.localized("NDR.UI_SETTINGS_SHOW_FOLDER_TREE_ICONS_E752D8", "폴더 트리 아이콘 표시", "Show folder tree icons"), true),
            check("PlayCompletionSound", language.localized("NDR.UI_SETTINGS_PLAY_A_SOUND_WHEN_FFCBEC", "작업 완료 소리", "Play a sound when an operation completes"), true),
            check("ShowCompletionToast", language.localized("NDR.UI_SETTINGS_SHOW_ON_SCREEN_NOTIFICATIONS_462688", "작업 완료 알림 표시", "Show on-screen notifications when operations complete"), true),
            check("PlayWaveInProgram", lang("Caption.chkPlayWave", "Play .wav(Wave Sound) file in this program."), true),
            check("UseSingleInstance", language.localized("NDR.UI_SETTINGS_RUN_ONLY_ONE_NDR_4792BB", "한 번에 NDR 하나만 실행", "Run only one NDR at a time"), false),
        ]);
        let activation = format!("{} {}", lang("Caption.lActivateKey", "Program activation shortcut:").trim(), lang("Caption.lWinKey", "Windows key +").trim());
        general.push(Row::Text { key: "ExplorerShortcutKey".into(), label: activation, value: text_of(&draft, "ExplorerShortcutKey"), read_only: false, max: 1, upper: true });
        general.push(Row::Note(language.localized("NDR.UI_SETTINGS_LIKE_THE_ORIGINAL_ONLY_929B45", "원본처럼 Win+문자로만 등록합니다. 다른 프로그램이 그 조합을 쓰고 있으면 등록하지 않고 안내합니다.", "Like the original, only Win+letter is registered. If another program uses it, nothing is registered and a message is shown.")));
        general.extend([
            check("CheckForUpdatesOnStartup", language.localized("NDR.UI_SETTINGS_CHECK_THE_CONFIGURED_FEED_8A0D4C", "설정된 피드에서 시작 시 업데이트 확인", "Check the configured feed for updates at startup"), true),
            check("HideWhenMinimized", language.localized("NDR.UI_SETTINGS_HIDE_IN_THE_NOTIFICATION_BE1F1B", "최소화할 때 알림 영역으로 숨기기", "Hide in the notification area when minimized"), false),
            check("UseLogicalSort", language.localized("NDR.UI_SETTINGS_NATURAL_SORT_THAT_CONSIDERS_6AA921", "숫자를 고려한 자연 정렬", "Natural sort that considers numbers"), true),
            check("UseAlternateDriveHandling", lang("Caption.chkHanShiftDrive", "Use Shift+Drive Letter when the input language is not English"), false),
            check("SaveDriveFolders", lang("Caption.chkDriveFolders", "Save each drive's last folder at exit"), true),
            check("SaveFolderTreeState", language.localized("NDR.UI_SETTINGS_SAVE_THE_FOLDER_TREE_80D264", "폴더 트리 펼침 상태 저장 (NDR 사용자 설정에 보관)", "Save the folder tree expansion state (in NDR user settings)"), false),
            check("RemoveReadOnlyWhenCopying", language.localized("NDR.UI_SETTINGS_REMOVE_THE_READ_ONLY_F6122F", "CD/DVD에서 복사할 때 읽기 전용 속성 해제", "Remove the read-only attribute when copying from CD/DVD"), true),
            combo("Theme", language.localized("NDR.UI_SETTINGS_THEME_A980E4", "테마", "Theme"), &ndr::styles::THEMES, ndr::styles::canonical_theme_name(&draft.text("Theme", ndr::styles::DEFAULT_THEME))),
        ]);
        let escape_labels = [
            language.localized("NDR.SETTINGS_CHOICE_MINIMIZE", "최소화", "Minimize"),
            language.localized("NDR.SETTINGS_CHOICE_EXIT_NDR", "NDR 종료", "Exit NDR"),
            language.text("RES.TITLE_CMD", "Run a command"),
            language.localized("NDR.SETTINGS_CHOICE_CLEAR_SELECTION", "선택 해제", "Clear selection"),
            language.text("RES.FUNC_GOTOPARENT", "Parent folder"),
        ];
        let mut escape: Vec<(String, String)> = vec![("Disabled".into(), language.localized("NDR.UI_SETTINGS_DISABLED_D41047", "사용 안 함", "Disabled"))];
        escape.extend(escape_labels.into_iter().enumerate().map(|(i, label)| (i.to_string(), label)));
        let escape_selected = draft.values.get("EscapeKeyAction").and_then(Value::as_i64).filter(|v| (0..=4).contains(v)).map_or("Disabled".to_owned(), |v| v.to_string());
        general.push(choice_row("EscapeKeyAction", lang("Caption.lESC", "ESC Key Function"), escape, &escape_selected));
        let languages: Vec<(String, String)> = available_languages(resources).into_iter().map(|(code, name)| (code.clone(), format!("{code} — {name}"))).collect();
        let language_choice = language.code.clone();
        general.push(choice_row("Language", language.localized("NDR.UI_SETTINGS_LANGUAGE", "언어", "Language"), languages, &language_choice));

        // Display.
        let mut cases: Vec<String> = lang("RadioGroupItems.rgCharCase", "Normal;Lower Case;Upper Case;Capitalize First Letter").split(';').map(str::to_owned).collect();
        if cases.len() != 4 {
            cases = ["Normal", "Lower Case", "Upper Case", "Capitalize First Letter"].map(String::from).to_vec();
        }
        let case_index = draft.values.get("CharacterCase").and_then(Value::as_i64).unwrap_or(0).clamp(0, 3) as usize;
        let views = ["Auto", "Names", "Details", "Thumbnails"];
        let sorts = ["None", "Name", "Extension", "Size", "Modified", "Attributes", "Color"];
        let folder_sorts = ["Auto", "Name", "Extension", "Size", "Modified", "Attributes", "Color"];
        let groups = ["None", "Extension", "Size", "Time", "Category"];
        let categories = vec![("Auto".to_owned(), language.localized("NDR.UI_SETTINGS_AUTO_44B5D1", "자동", "Auto")), ("Default".to_owned(), language.localized("NDR.UI_SETTINGS_DEFAULT_0A5B1A", "기본값", "Default"))];
        let columns: Vec<&str> = vec!["Auto", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14", "15", "16", "17", "18", "19"];
        let column_value = |key: &str| draft.values.get(key).and_then(Value::as_i64).filter(|v| *v > 0).map_or("Auto".to_owned(), |v| v.to_string());
        let mut display = vec![
            Row::Combo { key: "CharacterCase".into(), label: lang("RadioGroup.rgCharCase", "Character Case"), choices: cases.iter().map(|c| (c.clone(), c.clone())).collect(), selected: Some(case_index) },
            check("AttachExtensionToName", lang("Caption.chkAttachExt", "Attach extension to the name"), false),
            text("ListLineSpace", lang("Caption.lLineSpace", "Line Space:"), number_text(&draft, "ListLineSpace")),
            combo("LeftViewStyle", language.localized("NDR.UI_SETTINGS_LEFT_DEFAULT_VIEW_9C33AE", "왼쪽 기본 보기", "Left default view"), &views, &draft.text("LeftViewStyle", "Auto")),
            combo("RightViewStyle", language.localized("NDR.UI_SETTINGS_RIGHT_DEFAULT_VIEW_3AC64A", "오른쪽 기본 보기", "Right default view"), &views, &draft.text("RightViewStyle", "Auto")),
            combo("LeftSortMode", language.localized("NDR.UI_SETTINGS_LEFT_SORT_4B7A0A", "왼쪽 정렬", "Left sort"), &sorts, &draft.text("LeftSortMode", "Name")),
            combo("RightSortMode", language.localized("NDR.UI_SETTINGS_RIGHT_SORT_4F5C88", "오른쪽 정렬", "Right sort"), &sorts, &draft.text("RightSortMode", "Name")),
            combo("LeftFolderSortMode", language.localized("NDR.UI_SETTINGS_LEFT_FOLDER_SORT_8A5480", "왼쪽 폴더 정렬", "Left folder sort"), &folder_sorts, &draft.text("LeftFolderSortMode", "Auto")),
            combo("RightFolderSortMode", language.localized("NDR.UI_SETTINGS_RIGHT_FOLDER_SORT_C83CFC", "오른쪽 폴더 정렬", "Right folder sort"), &folder_sorts, &draft.text("RightFolderSortMode", "Auto")),
            combo("LeftGroupMode", language.localized("NDR.UI_SETTINGS_LEFT_GROUPING_B67F4D", "왼쪽 그룹 기준", "Left grouping"), &groups, &draft.text("LeftGroupMode", "None")),
            combo("RightGroupMode", language.localized("NDR.UI_SETTINGS_RIGHT_GROUPING_7D4CA5", "오른쪽 그룹 기준", "Right grouping"), &groups, &draft.text("RightGroupMode", "None")),
            choice_row("LeftFolderCategoryMode", language.localized("NDR.UI_SETTINGS_LEFT_FOLDER_CATEGORY_E7CFAE", "왼쪽 폴더 범주", "Left folder category"), categories.clone(), &draft.text("LeftFolderCategoryMode", "Auto")),
            choice_row("RightFolderCategoryMode", language.localized("NDR.UI_SETTINGS_RIGHT_FOLDER_CATEGORY_0F2E06", "오른쪽 폴더 범주", "Right folder category"), categories, &draft.text("RightFolderCategoryMode", "Auto")),
            combo("LeftColumnCount", language.localized("NDR.UI_SETTINGS_LEFT_NAME_LIST_COLUMNS_866D26", "왼쪽 이름 목록 열 수", "Left name list columns"), &columns, &column_value("LeftColumnCount")),
            combo("RightColumnCount", language.localized("NDR.UI_SETTINGS_RIGHT_NAME_LIST_COLUMNS_960216", "오른쪽 이름 목록 열 수", "Right name list columns"), &columns, &column_value("RightColumnCount")),
        ];
        for (key, korean, english, default) in [
            ("LeftSortDescending", "왼쪽 내림차순", "Left descending", false),
            ("RightSortDescending", "오른쪽 내림차순", "Right descending", false),
            ("LeftShowHiddenFiles", "왼쪽 숨김 / 시스템 파일 표시", "Left: show hidden / system files", false),
            ("RightShowHiddenFiles", "오른쪽 숨김 / 시스템 파일 표시", "Right: show hidden / system files", false),
            ("LeftFolderSortDescending", "왼쪽 폴더 내림차순", "Left folders descending", false),
            ("RightFolderSortDescending", "오른쪽 폴더 내림차순", "Right folders descending", false),
            ("LeftAutoFolderSize", "폴더 용량 표시", "Show folder sizes", false),
            ("RightAutoFolderSize", "폴더 용량 표시", "Show folder sizes", false),
            // Original chkAlwaysShowSize1/2 (alwaysshowsize): the options page placed them, but the rows were missing, so the boxes never showed.
            ("LeftAlwaysShowFolderSize", "왼쪽 항상 파일크기 보기", "Left: always show size", false),
            ("RightAlwaysShowFolderSize", "오른쪽 항상 파일크기 보기", "Right: always show size", false),
        ] {
            let label = match key {
                "LeftAutoFolderSize" => language.text("NDRVault.AutoFolderSizeLeft", english),
                "RightAutoFolderSize" => language.text("NDRVault.AutoFolderSizeRight", english),
                _ => display_setting_text(language, key, korean, english),
            };
            display.push(check(key, label, default));
        }
        // Original chkScrollStep1/2 (0x44cfa2: on when the value is 2; 0x44da08: on = 2, off = 1).
        for (key, korean, english) in [("LeftScrollStep", "왼쪽 페이지 단위 스크롤", "Left: scroll by page"), ("RightScrollStep", "오른쪽 페이지 단위 스크롤", "Right: scroll by page")] {
            let by_page = draft.values.get(key).and_then(Value::as_i64).unwrap_or(2) != 1;
            display.push(Row::Check { key: key.into(), label: display_setting_text(language, key, korean, english), value: by_page });
        }
        for (key, korean, english, default) in [
            ("LeftGroupDescending", "왼쪽 그룹 역순", "Left groups reversed", false),
            ("RightGroupDescending", "오른쪽 그룹 역순", "Right groups reversed", false),
            ("LeftShowGroupName", "왼쪽 그룹 이름 표시", "Left: show group names", true),
            ("RightShowGroupName", "오른쪽 그룹 이름 표시", "Right: show group names", true),
            ("ShowDriveList", "드라이브 목록 보기(목록 끝·내 PC)", "Show drive list (list end, This PC)", true),
            ("ShowDriveButtons", "빠른 드라이브 버튼 표시", "Show quick drive buttons", false),
            ("ShowFileType", "파일 종류 열 표시", "Show the file type column", true),
            ("ShowFolderDiskInfoBar", "폴더/디스크 정보 표시줄", "Folder/disk information bar", true),
            ("ShowFileInfoBar", "파일 정보 표시줄", "File information bar", true),
            ("ShowExtensionInfoBar", "확장자 정보 표시줄", "Extension information bar", false),
            ("ShowColumnLines", "목록 열 구분선 표시", "Show list column lines", true),
            ("ShowRowLines", "목록 행 구분선 표시", "Show list row lines", false),
        ] {
            display.push(check(key, display_setting_text(language, key, korean, english), default));
        }
        display.push(check("UseMenuAlpha", lang("Caption.chkMenuAlpha", "Use Transparent Menu"), true));
        display.push(Row::Section(lang("GroupBox.gbAlpha", "Window Transparency")));
        display.push(check("UseWindowAlpha", lang("Caption.chkAlphaWindow", "Use Transparent Window"), false));
        let alpha = draft.values.get("WindowAlpha").and_then(Value::as_f64).unwrap_or(210.0).clamp(0.0, 255.0) as f32;
        display.push(Row::Slider { key: "WindowAlpha".into(), label: format!("{} — {}", lang("Caption.lTransMin", "Transparent"), lang("Caption.lTransMax", "Opaque")), value: alpha });
        display.extend([
            check("UseDateAge", language.localized("NDR.UI_SETTINGS_SHOW_RECENT_DATES_AS_B31039", "최근 날짜를 상대 시간으로 표시", "Show recent dates as relative times"), true),
            check("UseThousandsSeparator", language.localized("NDR.UI_SETTINGS_SHOW_THOUSANDS_SEPARATORS_IN_41AF28", "파일 크기에 천 단위 구분자 표시", "Show thousands separators in file sizes"), true),
            text("DateFormat", language.localized("NDR.UI_SETTINGS_DATE_FORMAT_31B392", "날짜 형식", "Date format"), draft.text("DateFormat", "yyyy-MM-dd")),
            text("TimeFormat", language.localized("NDR.UI_SETTINGS_TIME_FORMAT_8BE286", "시간 형식", "Time format"), draft.text("TimeFormat", "HH:mm")),
            combo("SizeUnit", language.localized("NDR.UI_SETTINGS_SIZE_UNIT_048CB0", "크기 단위", "Size unit"), &["Auto", "B", "KB", "MB", "GB"], &draft.text("SizeUnit", "Auto")),
            text("ListFont", language.localized("NDR.UI_SETTINGS_LIST_FONT_F8A5D7", "목록 글꼴", "List font"), text_of(&draft, "ListFont")),
            text("ListFontSize", format!("{} (pt)", language.localized("NDR.UI_SETTINGS_FONT_SIZE_54FFED", "글꼴 크기", "Font size")), font_point_text(ndr::settings::list_font_display_points(ndr::settings::list_font_pixels(&draft)))),
            text("ThumbnailSize", language.localized("NDR.UI_SETTINGS_THUMBNAIL_SIZE_PX_670BAF", "미리 보기 크기 (px)", "Thumbnail size (px)"), number_text(&draft, "ThumbnailSize")),
            check("UseNexusFileColorMap", language.localized("NDR.UI_SETTINGS_USE_NEXUSFILE_COL_COLOR_65185B", "NexusFile .col 색상표 적용", "Use NexusFile .col color map"), false),
        ]);
        let colors = object(&draft, "ExtensionColors").iter().map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or(""))).collect::<Vec<_>>().join("; ");
        display.push(text("ExtensionColors", language.localized("NDR.UI_SETTINGS_EXTENSION_TEXT_COLORS_ZIP_B1DE31", "확장자 글자색 (.zip=#F59E0B; .txt=#60A5FA)", "Extension text colors (.zip=#F59E0B; .txt=#60A5FA)"), colors));
        display.push(Row::ColorButtons);

        // Paths.
        let profile = PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default());
        let special = object(&draft, "SpecialFolderPaths");
        let special_value = |name: &str| special.get(name).and_then(Value::as_str).unwrap_or("").to_owned();
        let mut paths = vec![
            Row::Section(lang("GroupBox.gbMyFolders", "User Folders Location")),
        ];
        for (name, key, fallback, default) in [
            ("Documents", "Caption.lMyDocuments", "Documents:", native::documents_folder().unwrap_or_else(|| profile.join("Documents"))),
            ("Music", "Caption.lMyMusic", "Music:", profile.join("Music")),
            ("Pictures", "Caption.lMyPictures", "Pictures:", profile.join("Pictures")),
            ("Videos", "Caption.lMyVideos", "Videos:", profile.join("Videos")),
            ("Downloads", "Caption.lPathDownloads", "Downloads:", profile.join("Downloads")),
        ] {
            paths.push(Row::Folder { key: format!("SpecialFolder:{name}"), label: lang(key, fallback), value: special_value(name), default });
        }
        paths.push(Row::Note(lang("Caption.lHelpPath", "Leave blank to use the Windows default folder.")));
        let path_click = vec![
            ("0".to_owned(), language.localized("NDR.UI_SETTINGS_DEFAULT_BEHAVIOR_0_48A99C", "기본 동작 (0)", "Default behavior (0)")),
            ("1".to_owned(), language.localized("NDR.UI_SETTINGS_PATH_CLICKS_NAVIGATE_BLANK_F698D8", "경로 클릭 이동, 빈 공간은 즐겨찾기 (1)", "Path clicks navigate; blank area opens Favorites (1)")),
            ("2".to_owned(), language.localized("NDR.UI_SETTINGS_ANY_ADDRESS_BAR_CLICK_81173E", "주소 표시줄 클릭 시 즐겨찾기 (2)", "Any address-bar click opens Favorites (2)")),
        ];
        let path_click_value = draft.values.get("PathClickMode").and_then(Value::as_i64).unwrap_or(0).clamp(0, 2).to_string();
        paths.push(choice_row("PathClickMode", language.localized("NDR.UI_SETTINGS_ADDRESS_BAR_CLICK_BEHAVIOR_7F6E96", "주소 표시줄 클릭 동작", "Address bar click behavior"), path_click, &path_click_value));
        let destination = vec![("0".to_owned(), language.localized("NDR.UI_SETTINGS_OPPOSITE_PANE_FOLDER_0_7FE5A7", "반대 패널 경로 (0)", "Opposite pane folder (0)")), ("1".to_owned(), language.localized("NDR.UI_SETTINGS_CURRENT_DRIVE_ROOT_1_F0CD80", "현재 드라이브 루트 (1)", "Current drive root (1)"))];
        let destination_value = draft.values.get("DefaultDestinationMode").and_then(Value::as_i64).unwrap_or(0).clamp(0, 1).to_string();
        paths.push(choice_row("DefaultDestinationMode", language.localized("NDR.UI_SETTINGS_DEFAULT_DESTINATION_LOCATION_062904", "대상 선택 기본 위치", "Default destination location"), destination, &destination_value));
        paths.push(text("MaxRecentFileCount", lang("Caption.lMostUsedFolder", if ko { "대상 선택 창에 표시할 자주 쓰는 폴더 수" } else { "Most used destination folders in chooser" }), number_text(&draft, "MaxRecentFileCount")));
        paths.extend([
            check("ShowLeftFolderTree", language.localized("NDR.UI_SETTINGS_SHOW_THE_LEFT_FOLDER_C1E89F", "왼쪽 폴더 트리 표시", "Show the left folder tree"), false),
            check("ShowRightFolderTree", language.localized("NDR.UI_SETTINGS_SHOW_THE_RIGHT_FOLDER_B27A4D", "오른쪽 폴더 트리 표시", "Show the right folder tree"), false),
            check("UseExplorerMenu", language.localized("NDR.UI_SETTINGS_RIGHT_CLICK_USE_THE_7BFB18", "오른쪽버튼 클릭: 탐색기 메뉴 사용하기", "Right-click: use the Explorer menu"), false),
            text("LeftFolderTreeWidth", language.localized("NDR.UI_SETTINGS_LEFT_FOLDER_TREE_WIDTH_536287", "왼쪽 폴더 트리 너비", "Left folder tree width"), number_text(&draft, "LeftFolderTreeWidth")),
            text("RightFolderTreeWidth", language.localized("NDR.UI_SETTINGS_RIGHT_FOLDER_TREE_WIDTH_F7D983", "오른쪽 폴더 트리 너비", "Right folder tree width"), number_text(&draft, "RightFolderTreeWidth")),
            check("TreeWindowMatchesMainSize", language.localized("NDR.UI_SETTINGS_OPEN_THE_SEPARATE_FOLDER_9BFA18", "별도 폴더 트리 창을 메인 창 크기로 열기", "Open the separate folder tree window at the main window size"), false),
            check("LeftStartPathEnabled", language.localized("NDR.UI_SETTINGS_USE_A_FIXED_LEFT_99CCC9", "왼쪽 고정 시작 경로 사용", "Use a fixed left start path"), false),
            text("LeftStartPath", language.localized("NDR.UI_SETTINGS_FIXED_LEFT_START_PATH_23E79E", "왼쪽 고정 시작 경로", "Fixed left start path"), text_of(&draft, "LeftStartPath")),
            check("RightStartPathEnabled", language.localized("NDR.UI_SETTINGS_USE_A_FIXED_RIGHT_D7DEC1", "오른쪽 고정 시작 경로 사용", "Use a fixed right start path"), false),
            text("RightStartPath", language.localized("NDR.UI_SETTINGS_FIXED_RIGHT_START_PATH_5EB216", "오른쪽 고정 시작 경로", "Fixed right start path"), text_of(&draft, "RightStartPath")),
            Row::Section(language.localized("NDR.UI_SETTINGS_WORK_FOLDERS_1_5_C08C44", "작업 폴더 1–5", "Work folders 1–5")),
        ]);
        let work = draft.strings("WorkingFolders");
        for i in 0..5 {
            paths.push(text(&format!("WF{i}"), language.localized("NDR.UI_SETTINGS_WORK_FOLDER_NUMBER", "작업 폴더 {0}", "Work folder {0}").replace("{0}", &(i + 1).to_string()), work.get(i).cloned().unwrap_or_default()));
        }
        paths.extend([
            check("ShowFavoritesBar", language.localized("NDR.UI_SETTINGS_SHOW_THE_FAVORITES_BAR_8769EB", "즐겨찾기 바 표시", "Show the favorites bar"), true),
            text("FolderTreeDepth", language.localized("NDR.UI_SETTINGS_FOLDER_TREE_SCAN_DEPTH_AE4293", "폴더 트리 탐색 깊이 (1–64)", "Folder tree scan depth (1–64)"), number_text(&draft, "FolderTreeDepth")),
            text("FolderTreeFont", language.localized("NDR.UI_SETTINGS_FOLDER_TREE_FONT_9996B6", "폴더 트리 글꼴", "Folder tree font"), text_of(&draft, "FolderTreeFont")),
            text("FolderTreeFontSize", format!("{} (pt)", language.localized("NDR.UI_SETTINGS_FOLDER_TREE_FONT_SIZE_10701D", "폴더 트리 글꼴 크기", "Folder tree font size")), font_point_text(ndr::settings::tree_font_points(&draft))),
            text("FolderTreeItemWidth", language.localized("NDR.UI_SETTINGS_FOLDER_TREE_NAME_WIDTH_B9AB39", "폴더 트리 이름 너비 (px)", "Folder tree name width (px)"), number_text(&draft, "FolderTreeItemWidth")),
            text("TreeExcludedPaths", language.localized("NDR.UI_SETTINGS_FOLDER_TREE_EXCLUDED_PATHS_F8DB38", "폴더 트리 제외 경로 (세미콜론 구분)", "Folder tree excluded paths (semicolon separated)"), draft.strings("FolderTreeExcludedPaths").join(";")),
        ]);

        // External programs.
        // External archivers (original chkUseExtArcProgram, the C# per-format programs and arguments) are not used (user request).
        let mut programs = vec![
            check("UseCopyHandler", language.localized("NDR.UI_SETTINGS_USE_THE_REGISTERED_EXTERNAL_A57224", "등록한 외부 복사 프로그램 사용", "Use the registered external copy program"), false),
            Row::Program { key: "TextViewerPath".into(), label: language.localized("NDR.UI_SETTINGS_TEXT_VIEWER_PROGRAM_BF3C33", "텍스트 보기 프로그램", "Text viewer program"), value: text_of(&draft, "TextViewerPath") },
            Row::Program { key: "TextEditorPath".into(), label: language.localized("NDR.UI_SETTINGS_TEXT_EDITOR_PROGRAM_0EF879", "텍스트 편집 프로그램", "Text editor program"), value: text_of(&draft, "TextEditorPath") },
            Row::Program { key: "CopyHandlerPath".into(), label: language.text("NDRCopyHandler.Path", "External copy/move handler path (TeraCopy or KillCopy)"), value: text_of(&draft, "CopyHandlerPath") },
        ];
        programs.push(Row::Section(language.text("formPreferences.TabSheet.tsFunctionKey", "Function Keys")));
        programs.push(Row::Note(language.localized("NDR.UI_SETTINGS_EDIT_THE_DISPLAY_NAME_B78A0F", "F1–F12별 표시 이름, 내부 동작 또는 사용자 프로그램/문서와 실행 인자를 편집합니다. 기존 NexusFile 기능키 설정도 자동으로 불러옵니다.", "Edit the display name, internal action or user program/document, and launch parameters for F1–F12. Existing NexusFile function key settings are imported automatically.")));
        programs.push(Row::FunctionKeys);
        let _ = flag;
        let pref = |key: &str, ko_text: &str, en_text: &str| language.text(&format!("formPreferences.{key}"), if ko { ko_text } else { en_text });
        let color_captions = [
            pref("Caption.lExtColor", "확장자별 색", "Extension"),
            pref("Caption.btnAddColor", "추가", "Add"),
            pref("Caption.btnEditColor", "편집", "Edit"),
            pref("Caption.btnDelColor", "삭제", "Delete"),
            pref("Caption.btnSaveColorMap", "내보내기", "Export"),
            pref("Caption.btnImportColor", "가져오기", "Import"),
            pref("Caption.lHelp", "색을 바꾸려면 해당 항목에서 더블클릭해주세요.", "Double Click to change the color"),
            pref("Caption.lBasicColor", "기본 색", "Basic"),
        ];
        let basic_items = language
            .text(
                "formPreferences.ListBox.lbBasicColor",
                "[File List];Background;Foreground;Folder;Drive;Readonly Attr(File Size Color);Hidden Attr(File Size Color);Comment;MB(Size);GB(Size);Size;Time;Attributes;Selected;Column Line;;[Folder Tree];Background;Foreground;Opened;Selected;Line;Hint Text",
            )
            .split(';')
            .map(str::to_owned)
            .collect();
        let (tab_titles, mut tabs) = original_pages(vec![general, display, paths, programs], language, ko);
        if let Some(rows) = tabs.get_mut(8) {
            rows.push(Row::Section(language.text("NDRVault.SettingsSection", "Encrypted Folder (.ndr)")));
            rows.push(choice_row("VaultSessionPolicy", language.text("NDRVault.SessionPolicy", "Session retention"), vec![
                ("exit".into(), language.text("NDRVault.UntilExit", "Keep session until NDR exits")),
                ("elapsed".into(), language.text("NDRVault.Timed", "Keep session for a specified duration")),
            ], if draft.text("VaultSessionPolicy", "elapsed") == "exit" { "exit" } else { "elapsed" }));
            rows.push(Row::Text {
                key: "VaultSessionMinutes".into(),
                label: language.text("NDRVault.SessionMinutes", "Session duration (minutes, 1-1440)"),
                value: draft.values.get("VaultSessionMinutes").and_then(Value::as_i64).unwrap_or(10).to_string(),
                read_only: false, max: 4, upper: false,
            });
            rows.push(check("VaultLockOnMinimize", language.text("NDRVault.LockOnMinimize", "Lock when minimized"), false));
            rows.push(Row::Note(language.text("NDRVault.SessionNote", "Reopening during the session needs no password. When it expires, the password is required again.")));
        }
        let button_captions = [pref("Caption.btnOk", "확인(&O)", "&OK"), pref("Caption.btnCancel", "취소", "Cancel"), pref("Caption.btnApply", "적용(&A)", "&Apply")];
        let captions = [
            ("GroupBox.gbFont", "Font"),
            ("RadioGroup.rgCharCase", "Charcase"),
            ("GroupBox.gbViewStyle", "File List"),
            ("Caption.lListView1", "Left Pane"),
            ("Caption.lListView2", "Right Pane"),
            ("GroupBox.gbFormat", "Format"),
            ("Caption.TntLabel3", "pixel"),
            ("GroupBox.gbTreeFont", "Font"),
            ("GroupBox.gbArchive", "External Archive Programs"),
            ("Caption.chkUseExtArcProgram", "Use external archive programs"),
            ("GroupBox.gbPrograms", "External Program"),
            ("GroupBox.gbMyFolders", "Paths"),
            ("Caption.lHelpPath", "Leave blank to use system default path"),
            ("GroupBox.gbStartPath", "Start Folder"),
            ("Caption.lHelpStartPath", "Always start NexusFile  with following folders"),
            ("ListViewCols.lvFunctionKey", "Key;Name;Command"),
            ("Caption.TntLabel66", "^F1 = Ctrl + F1"),
            ("Caption.btnEditFunc", "Edit"),
            ("Caption.btnFuncDelete", "Delete"),
            ("Caption.lActivateKey", "Bring NexusFile to front:"),
            ("Caption.lWinKey", "WinKey + "),
            ("Caption.lApplyAfterRestart", "(Restart required)"),
            ("GroupBox.gbAlpha", "Window Transparency"),
            ("Caption.lTransMin", "Transparent"),
            ("Caption.lTransMax", "Opaque"),
        ]
        .into_iter()
        .map(|(key, fallback)| (key, lang(key, fallback)))
        .collect();
        let function_keys = super::function_key_editor::FunctionKeyEditorForm::new(&draft, ko);
        let browse_folder = language.localized("NDR.UI_SETTINGS_BROWSE_FOLDER", "찾아보기...", "Browse...");
        let browse_program = language.localized("NDR.UI_SETTINGS_BROWSE_PROGRAM", "찾아보기…", "Browse…");
        Self { language: language.clone(), tab: 0, tabs, tab_titles, draft, color_selected: None, last_color: 0, color_captions, basic_items, button_captions, captions, browse_folder, browse_program, function_keys }
    }

    /// After editing the function key list (original btnEditFunc, btnFuncDelete): like the C# version, changes FunctionKeyBindings of the settings copy and removes F1-F12 and ^F1-^F11 of the old FunctionKeys.
    pub(super) fn sync_function_keys(&mut self) {
        self.draft.values.insert("FunctionKeyBindings".into(), self.function_keys.result());
        let mut legacy = object(&self.draft, "FunctionKeys");
        legacy.retain(|key, _| !(1..=12).any(|n| key.eq_ignore_ascii_case(&format!("F{n}")) || (n <= 11 && key.eq_ignore_ascii_case(&format!("^F{n}")))));
        self.draft.values.insert("FunctionKeys".into(), Value::Object(legacy));
    }

    pub(super) fn row_mut(&mut self, key: &str) -> Option<&mut Row> {
        self.tabs.iter_mut().flatten().find(|row| match row {
            Row::Check { key: k, .. } | Row::Text { key: k, .. } | Row::Folder { key: k, .. } | Row::Program { key: k, .. } | Row::Combo { key: k, .. } | Row::Slider { key: k, .. } => k == key,
            _ => false,
        })
    }

    /// C# Commit: returns the copy after the same conversion per key. An invalid value returns its text (warning box).
    pub(super) fn commit(&self) -> Result<ndr::settings::Settings, String> {
        let mut draft = self.draft.clone();
        let values = &mut draft.values;
        let map_set = |values: &mut Map<String, Value>, name: &str, key: &str, value: &str, remove_empty: bool| {
            let mut map = values.get(name).and_then(Value::as_object).cloned().unwrap_or_default();
            if remove_empty && value.is_empty() {
                map.remove(key);
            } else {
                map.insert(key.into(), Value::String(value.into()));
            }
            values.insert(name.into(), Value::Object(map));
        };
        let full_paths = |text: &str, distinct: bool| -> Vec<String> {
            let mut list: Vec<String> = text
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    let expanded = native::expand_environment(s);
                    std::path::absolute(&expanded).map(|p| p.to_string_lossy().into_owned()).unwrap_or(expanded)
                })
                .collect();
            if distinct {
                let mut seen: Vec<String> = Vec::new();
                list.retain(|p| {
                    let lower = p.to_lowercase();
                    let fresh = !seen.contains(&lower);
                    seen.push(lower);
                    fresh
                });
            }
            list
        };
        for row in self.tabs.iter().flatten() {
            match row {
                Row::Check { key, value, .. } if key == "LeftScrollStep" || key == "RightScrollStep" => {
                    values.insert(key.clone(), json!(if *value { 2 } else { 1 }));
                }
                Row::Check { key, value, .. } => {
                    values.insert(key.clone(), Value::Bool(*value));
                }
                Row::Slider { key, value, .. } if key == "WindowAlpha" => {
                    values.insert(key.clone(), json!((value.round() as i64).clamp(0, 255)));
                }
                Row::Text { key, value, .. } | Row::Folder { key, value, .. } | Row::Program { key, value, .. } => {
                    let value = value.trim();
                    let int = |v: &str| v.parse::<i64>().ok();
                    let float = |v: &str| v.parse::<f64>().ok();
                    match key.as_str() {
                        "ExtensionColors" => {
                            let colors = parse_extension_colors(value)?;
                            values.insert(key.clone(), Value::Object(colors.into_iter().map(|(k, v)| (k, Value::String(v))).collect()));
                        }
                        "DateFormat" | "TimeFormat" | "ListFont" | "TextViewerPath" | "TextEditorPath" | "CopyHandlerPath" | "FolderTreeFont" => {
                            values.insert(key.clone(), Value::String(value.into()));
                        }
                        "LeftStartPath" | "RightStartPath" => {
                            values.insert(key.clone(), Value::String(native::expand_environment(value)));
                        }
                        "ExplorerShortcutKey" => {
                            let mut chars = value.chars();
                            let accepted = match (chars.next(), chars.next()) {
                                (None, _) => String::new(),
                                (Some(c), None) if c.is_ascii_alphanumeric() => c.to_ascii_uppercase().to_string(),
                                _ => return Err(self.language.localized("NDR.SETTINGS_INVALID_ACTIVATION_SHORTCUT", "활성화 단축키에는 영문자 또는 숫자 한 글자만 입력하세요.", "Enter one letter or digit for the activation shortcut.")),
                            };
                            values.insert(key.clone(), Value::String(accepted));
                        }
                        "TreeExcludedPaths" => {
                            values.insert("FolderTreeExcludedPaths".into(), json!(full_paths(value, true)));
                        }
                        "ListFontSize" | "FolderTreeFontSize" => {
                            if let Some(v) = float(value).filter(|v| v.is_finite()) {
                                let points = v.clamp(ndr::settings::MIN_FONT_POINTS, ndr::settings::MAX_FONT_POINTS);
                                if key == "ListFontSize" {
                                    let original = ndr::settings::list_font_pixels(&self.draft);
                                    // Apply/OK without a size edit must not change an
                                    // older profile's already-rendered pixel size.
                                    let pixels = if points == ndr::settings::list_font_display_points(original) {
                                        original
                                    } else { ndr::settings::font_layout_pixels(points) };
                                    values.insert(key.clone(), json!(pixels));
                                } else { values.insert(key.clone(), json!(points)); }
                            }
                        }
                        "LeftFolderTreeWidth" | "RightFolderTreeWidth" | "FolderTreeItemWidth" => {
                            if let Some(v) = float(value) {
                                values.insert(key.clone(), json!(v));
                            }
                        }
                        "ThumbnailSize" => {
                            if let Some(v) = int(value) {
                                values.insert(key.clone(), json!(v));
                            }
                        }
                        "ListLineSpace" => {
                            if let Some(v) = int(value) {
                                values.insert(key.clone(), json!(v.clamp(0, 32)));
                            }
                        }
                        "MaxRecentFileCount" => {
                            if let Some(v) = int(value) {
                                values.insert(key.clone(), json!(v.clamp(0, 1000)));
                            }
                        }
                        "VaultSessionMinutes" => {
                            let minutes = int(value).filter(|n| (1..=1440).contains(n)).ok_or_else(|| {
                                self.language.localized("NDR.SETTINGS_INVALID_SESSION_DURATION", "암호화 폴더 세션 시간은 1~1440분으로 입력하세요.", "Enter a session duration from 1 to 1440 minutes.")
                            })?;
                            values.insert(key.clone(), json!(minutes));
                        }
                        "FolderTreeDepth" => {
                            if let Some(v) = int(value) {
                                values.insert(key.clone(), json!(v.clamp(1, 64)));
                            }
                        }
                        other => {
                            if let Some(name) = other.strip_prefix("SpecialFolder:") {
                                map_set(values, "SpecialFolderPaths", name, value, true);
                            }
                        }
                    }
                }
                Row::Combo { key, choices, selected, .. } => {
                    let value = selected.and_then(|i| choices.get(i)).map(|(v, _)| v.clone()).unwrap_or_default();
                    match key.as_str() {
                        "LeftViewStyle" | "RightViewStyle" | "LeftSortMode" | "RightSortMode" | "LeftFolderSortMode" | "RightFolderSortMode" | "LeftGroupMode" | "RightGroupMode"
                        | "LeftFolderCategoryMode" | "RightFolderCategoryMode" | "SizeUnit" | "Language" | "VaultSessionPolicy" => {
                            values.insert(key.clone(), Value::String(value));
                        }
                        "LeftColumnCount" | "RightColumnCount" => {
                            let count = if value == "Auto" { 0 } else { value.parse::<i64>().unwrap_or(0).clamp(1, 19) };
                            values.insert(key.clone(), json!(count));
                        }
                        "DefaultDestinationMode" => {
                            values.insert(key.clone(), json!(value.parse::<i64>().map_or(0, |v| v.clamp(0, 1))));
                        }
                        "PathClickMode" => {
                            let mode = value.parse::<i64>().map_or(0, |v| v.clamp(0, 2));
                            values.insert(key.clone(), json!(mode));
                            values.insert("NavigateOnPathClick".into(), Value::Bool(mode == 1));
                        }
                        "CharacterCase" => {
                            values.insert(key.clone(), json!(selected.unwrap_or(0).min(3)));
                        }
                        "DefaultDeleteButton" => {
                            values.insert(key.clone(), json!(value.parse::<i64>().map_or(2, |v| v.clamp(0, 2))));
                        }
                        "EscapeKeyAction" => {
                            values.insert(key.clone(), value.parse::<i64>().ok().filter(|v| (0..=4).contains(v)).map_or(Value::Null, |v| json!(v)));
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        // Work folders 1-5 (leading and trailing spaces trimmed).
        let mut work = draft.strings("WorkingFolders");
        work.resize(5, String::new());
        for row in self.tabs.iter().flatten() {
            if let Row::Text { key, value, .. } = row {
                if let Some(index) = key.strip_prefix("WF").and_then(|n| n.parse::<usize>().ok()).filter(|i| *i < 5) {
                    work[index] = value.trim().to_owned();
                }
            }
        }
        draft.set_strings("WorkingFolders", work);
        if let Some(theme)=self.tabs.iter().find_map(|rows|combo_key(rows,"Theme")){draft.select_theme(&theme);}
        Ok(draft)
    }
}

fn index_of(rows: &[Row], key: &str) -> Option<usize> {
    rows.iter().position(|row| row_key(row) == Some(key))
}

fn label_of(rows: &[Row], key: &str) -> String {
    match index_of(rows, key).map(|i| &rows[i]) {
        Some(Row::Check { label, .. } | Row::Text { label, .. } | Row::Folder { label, .. } | Row::Program { label, .. } | Row::Combo { label, .. } | Row::Slider { label, .. }) => label.replace('&', ""),
        _ => String::new(),
    }
}

/// Current value of a text row (for showing the font name and size).
fn label_value(rows: &[Row], key: &str) -> String {
    match index_of(rows, key).map(|i| &rows[i]) {
        Some(Row::Text { value, .. }) => value.trim().to_owned(),
        _ => String::new(),
    }
}

/// Key of the value currently chosen in a choice row.
fn combo_key(rows: &[Row], key: &str) -> Option<String> {
    match index_of(rows, key).map(|i| &rows[i]) {
        Some(Row::Combo { choices, selected, .. }) => selected.and_then(|i| choices.get(i)).map(|(value, _)| value.clone()),
        _ => None,
    }
}

/// (ShowDeleteButton on, DefaultDeleteButton chosen index).
fn delete_button_state(rows: &[Row]) -> (bool, Option<usize>) {
    let shown = matches!(index_of(rows, "ShowDeleteButton").map(|i| &rows[i]), Some(Row::Check { value: true, .. }));
    let selected = match index_of(rows, "DefaultDeleteButton").map(|i| &rows[i]) {
        Some(Row::Combo { selected, .. }) => *selected,
        _ => None,
    };
    (shown, selected)
}

/// Original chkShowDeleteButtonClick (0x450b54) and cbDefDelBtnChange (0x450b14): when the 'Delete' button is hidden (+0x660 off) and the default button
/// is Delete (+0x668 ItemIndex 0), it becomes Yes (1) (so a hidden button is never the default).
pub(super) fn delete_button_rule(rows: &mut [Row]) {
    let shown = matches!(index_of(rows, "ShowDeleteButton").map(|i| &rows[i]), Some(Row::Check { value: true, .. }));
    if let (false, Some(Row::Combo { selected, .. })) = (shown, index_of(rows, "DefaultDeleteButton").map(|i| &mut rows[i])) {
        if *selected == Some(0) {
            *selected = Some(1);
        }
    }
}

// A 21-unit legacy edit is 24 logical pixels. Scale the entire form so
// larger controls cannot collide with their neighbours or group boundaries.
const SETTINGS_Y:f32=24.0/21.0;
const SETTINGS_FIELD_HEIGHT:f32=24.0;
fn settings_edit(ui:&mut egui::Ui,rect:egui::Rect,edit:egui::TextEdit<'_>)->egui::Response{
    ui.put(rect,edit.margin(egui::Margin::symmetric(5,2)).min_size(rect.size()).desired_width((rect.width()-10.0).max(1.0)))
}
fn put_label(ui: &mut egui::Ui, rect: egui::Rect, text: &str) {
    super::original_dialogs::put_left_centered(ui, rect, egui::Label::new(text.replace('&', "")).truncate());
}

fn put_check(ui: &mut egui::Ui, rows: &mut [Row], key: &str, rect: egui::Rect) {
    if let Some(Row::Check { label, value, .. }) = index_of(rows, key).map(|i| &mut rows[i]) {
        super::original_dialogs::access_checkbox_centered(ui, rect, value, label);
    }
}

/// In place of the original TEdit (text rows, folder and program path fields).
fn put_edit(ui: &mut egui::Ui, rows: &mut [Row], key: &str, rect: egui::Rect) {
    match index_of(rows, key).map(|i| &mut rows[i]) {
        Some(Row::Text { value, read_only: false, max, upper, .. }) => {
            if settings_edit(ui,rect,egui::TextEdit::singleline(value).char_limit(*max)).changed() && *upper {
                *value = value.to_uppercase();
            }
        }
        Some(Row::Folder { value, .. } | Row::Program { value, .. }) => {
            settings_edit(ui,rect,egui::TextEdit::singleline(value));
        }
        _ => {}
    }
}

/// In place of the original TComboBox (csDropDownList).
fn put_combo(ui: &mut egui::Ui, rows: &mut [Row], key: &str, rect: egui::Rect) {
    if let Some(Row::Combo { key: id, choices, selected, .. }) = index_of(rows, key).map(|i| &mut rows[i]) {
        let text = selected.and_then(|i| choices.get(i)).map(|(_, d)| d.clone()).unwrap_or_default();
        ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
            ui.spacing_mut().interact_size.y=rect.height();
            ui.spacing_mut().button_padding=egui::vec2(4.0,2.0);
            egui::ComboBox::from_id_salt(("settings-combo", id.as_str())).width((rect.width()-8.0).max(1.0)).selected_text(text).show_opaque(ui, |ui| {
                for (i, (_, display)) in choices.iter().enumerate() {
                    ui.selectable_value(selected, Some(i), display.as_str());
                }
            });
        });
    }
}

/// In place of the original TComboBox (csDropDown, text can be typed): a text field plus a button for the original Items list.
fn put_dropdown_edit(ui: &mut egui::Ui, rows: &mut [Row], key: &str, rect: egui::Rect, items: &[&str]) {
    let Some(Row::Text { value, .. }) = index_of(rows, key).map(|i| &mut rows[i]) else { return };
    let arrow=rect.height().min(rect.width()*0.35);
    let field=egui::Rect::from_min_max(rect.min,egui::pos2(rect.right()-arrow-2.0,rect.bottom()));
    let button=egui::Rect::from_min_max(egui::pos2(rect.right()-arrow,rect.top()),rect.max);
    settings_edit(ui,field,egui::TextEdit::singleline(value));
    let response=ui.scope(|ui|{
        ui.spacing_mut().button_padding=egui::vec2(2.0,1.0);
        ui.put(button,egui::Button::new(RichText::new("▼").size(9.0)))
    }).inner;
    egui::Popup::menu(&response).show(|ui|{
        for item in items{
            if ui.button(*item).clicked(){*value=(*item).to_owned();ui.close();}
        }
    });
}

/// Display units separately from the persisted numeric text in both renderers.
fn numeric_unit(key: &str) -> &'static str {
    match key {
        "ListLineSpace" | "ThumbnailSize" | "FolderTreeItemWidth" | "LeftFolderTreeWidth" | "RightFolderTreeWidth" => "px",
        "ListFontSize" | "FolderTreeFontSize" => "pt",
        "VaultSessionMinutes" => "min",
        _ => "",
    }
}
fn numeric_range(key: &str) -> (i32, i32) {
    match key {
        "ListLineSpace" => (0, 10),
        "ThumbnailSize" => (64, 300),
        "FolderTreeItemWidth" => (60, 400),
        "MaxRecentFileCount" => (0, 10),
        "LeftFolderTreeWidth" | "RightFolderTreeWidth" => (50, 600),
        "VaultSessionMinutes" => (1, 1440),
        _ => (0, 0),
    }
}
fn numeric_caption(key: &str, caption: &str) -> String {
    if numeric_unit(key).is_empty() { return caption.to_owned(); }
    let text = caption.trim_end();
    if key == "VaultSessionMinutes" {
        if let Some((name, range)) = text.rsplit_once(['(', '（']) {
            if range.contains("1440") { return format!("{} (1–1440)", name.trim_end()); }
        }
    }
    for suffix in ["(px)", "（px）", "(pt)", "（pt）"] {
        if let Some(base) = text.strip_suffix(suffix) { return base.trim_end().to_owned(); }
    }
    text.to_owned()
}

/// Horizontal minus/value/plus stepper within the original total footprint.
fn put_updown(ui: &mut egui::Ui, rows: &mut [Row], key: &str, edit: egui::Rect, min: i64, max: i64) {
    let Some(Row::Text { value, .. }) = index_of(rows, key).map(|i| &mut rows[i]) else { return };
    let whole = egui::Rect::from_min_max(edit.min, edit.max + egui::vec2(16.0,0.0));
    put_numeric_capsule(ui, key, value, whole, min, max);
}

fn put_numeric_capsule(ui: &mut egui::Ui, key: &str, value: &mut String, whole: egui::Rect, min: i64, max: i64) {
    let parts = super::numeric_stepper::CapsuleParts::new(whole);
    let id = ui.make_persistent_id(("settings-capsule",key));
    parts.paint(ui,ui.memory(|m| m.has_focus(id)));
    let unit = numeric_unit(key);
    let mut field = parts.field;
    let align = if unit.is_empty() { egui::Align::Center } else {
        let font = egui::FontId::proportional(12.0);
        let color = ui.visuals().text_color();
        let painter = ui.painter_at(parts.field);
        let suffix = painter.layout_no_wrap(unit.to_owned(), font.clone(), color);
        let digits = painter.layout_no_wrap(value.clone(), font, color).size().x;
        let digit_width = (digits+4.0).max(28.0).min((parts.field.width()-suffix.size().x-6.0).max(1.0));
        let group_width = digit_width + suffix.size().x + 3.0;
        field.min.x = parts.field.center().x - group_width/2.0;
        field.max.x = field.min.x + digit_width;
        painter.galley(egui::pos2(field.right()+3.0, field.center().y-suffix.size().y/2.0),suffix,color);
        egui::Align::Max
    };
    ui.put(field, egui::TextEdit::singleline(value).id(id).frame(false)
        .margin(egui::Margin::symmetric(1,2)).min_size(field.size())
        .desired_width((field.width()-2.0).max(1.0)).horizontal_align(align));
    let current = value.trim().parse::<f64>().ok().filter(|n| n.is_finite()).map(|n| n.round() as i64);
    for step in [-1i64, 1] {
        let enabled = current.is_none_or(|n| if step > 0 { n < max } else { n > min });
        let clicked = parts.button(ui,step>0,enabled).clicked();
        if clicked {
            *value = current.map_or(min, |v| v.saturating_add(step)).clamp(min, max).to_string();
        }
    }
}

/// Original TListBox box: background and border.
fn list_frame(ui: &egui::Ui, rect: egui::Rect) {
    ui.painter().rect(rect, 0.0, ui.visuals().extreme_bg_color, ui.visuals().widgets.noninteractive.bg_stroke, egui::StrokeKind::Inside);
}

/// One original page (TabSheet background = origin). Positions as in the DFM; positions inside a group add the group's Left/Top.
fn original_page(ui: &mut egui::Ui, form: &mut SettingsForm, tab: usize, origin: egui::Pos2, scale_x: f32, enter: bool, delete: bool) -> Option<SettingsAction> {
    use super::original_dialogs::{group_box, put_left};
    let at = |x: f32, y: f32, w: f32, h: f32| egui::Rect::from_min_size(origin+egui::vec2(x*scale_x,y*SETTINGS_Y),egui::vec2(w*scale_x,h*SETTINGS_Y));
    let captions = form.captions.clone();
    let cap = |key: &str, fallback: &str| captions.get(key).cloned().unwrap_or_else(|| fallback.to_owned()).replace('&', "");
    let stroke = ui.visuals().widgets.noninteractive.bg_stroke;
    let blue = Color32::from_rgb(0x3a, 0x8a, 0xde);
    let mut action = None;
    match tab {
        // tsDisplay: gbFont(10,7 208×94), rgCharCase(7,107 208×112), gbFormat(10,225 208×199), gbViewStyle(224,8 320×415).
        0 => {
            group_box(ui, at(10.0, 7.0, 208.0, 94.0), &cap("GroupBox.gbFont", "Font"));
            // lListFont (34,29) + lListFontValue (81,29) positions inside the group: Korean text is wider than the original cells, so they join on one line.
            // Original FUN_0044cd58: wsprintfW("\"%s\",%d,%d", name, size, style (TFontStyles byte)).
            let style = form.draft.values.get("ListFontStyle").and_then(Value::as_i64).unwrap_or(0) & 0x0F;
            let rows = &mut form.tabs[tab];
            // Keep size visible even when the face name is very long.
            let size = format!("{} pt - {}", label_value(rows, "ListFontSize"), label_of(rows, "ListFont"));
            let font = format!("{} ({style})", label_value(rows, "ListFont"));
            put_label(ui, at(22.0, 26.0, 184.0, 15.0), &size);
            put_label(ui, at(22.0, 43.0, 184.0, 15.0), &font);
            if let Some(Row::FontButton { label, .. }) = rows.iter().find(|r| matches!(r, Row::FontButton { tree: false, .. })) {
                if ui.put(at(51.0, 62.0, 140.0, 25.0), egui::Button::new(label.as_str())).clicked() {
                    action = Some(SettingsAction::ChooseFont(false));
                }
            }
            // Original TRadioGroup: items spread evenly below the caption (112 - 16 = 96, 24 per item).
            group_box(ui, at(7.0, 107.0, 208.0, 112.0), &cap("RadioGroup.rgCharCase", "Charcase"));
            if let Some(Row::Combo { choices, selected, .. }) = index_of(rows, "CharacterCase").map(|i| &mut rows[i]) {
                for (i, (_, display)) in choices.iter().enumerate() {
                    if super::original_dialogs::put_left_centered(ui, at(15.0, 107.0 + 20.0 + i as f32 * 24.0, 196.0, 17.0), egui::RadioButton::new(*selected == Some(i), display.as_str())).clicked() {
                        *selected = Some(i);
                    }
                }
            }
            let (fx, fy) = (10.0, 225.0);
            group_box(ui, at(fx, fy, 208.0, 199.0), &cap("GroupBox.gbFormat", "Format"));
            put_label(ui, at(fx + 10.0, fy + 28.0, 88.0, 15.0), &label_of(rows, "DateFormat"));
            put_dropdown_edit(ui, rows, "DateFormat", at(fx + 101.0, fy + 25.0, 96.0, 21.0), &["yyyy/MM/dd", "yyyy-MM-dd", "M/d/yyyy", "MM/dd/yyyy", "dd-MMM-yyyy", "MMM dd, yy"]);
            put_check(ui, rows, "UseDateAge", at(fx + 10.0, fy + 50.0, 195.0, 17.0));
            put_label(ui, at(fx + 10.0, fy + 77.0, 88.0, 15.0), &label_of(rows, "TimeFormat"));
            put_dropdown_edit(ui, rows, "TimeFormat", at(fx + 101.0, fy + 74.0, 96.0, 21.0), &["HH:mm", "H:mm", "hh:mm tt", "h:mm tt", "HH:mm:ss", "H:mm:ss"]);
            put_label(ui, at(fx + 10.0, fy + 109.0, 88.0, 15.0), &label_of(rows, "SizeUnit"));
            put_combo(ui, rows, "SizeUnit", at(fx + 101.0, fy + 106.0, 96.0, 21.0));
            put_check(ui, rows, "UseThousandsSeparator", at(fx + 10.0, fy + 135.0, 195.0, 17.0));
            put_check(ui, rows, "AttachExtensionToName", at(fx + 10.0, fy + 169.0, 195.0, 17.0));
            let (vx, vy) = (224.0, 8.0);
            group_box(ui, at(vx, vy, 320.0, 415.0), &cap("GroupBox.gbViewStyle", "File List"));
            for (top, key) in [(23.0, "ShowIcons"), (42.0, "ShowDriveList"), (61.0, "ShowColumnLines"), (81.0, "ShowRowLines"), (102.0, "UseLogicalSort")] {
                put_check(ui, rows, key, at(vx + 12.0, vy + top, 300.0, 17.0));
            }
            let spacing_caption = numeric_caption("ListLineSpace", &label_of(rows, "ListLineSpace"));
            super::original_dialogs::put_left_centered(ui, at(vx + 12.0, vy + 121.0, 64.0, 36.0), egui::Label::new(&spacing_caption).wrap()).on_hover_text(&spacing_caption);
            put_updown(ui, rows, "ListLineSpace", at(vx + 78.0, vy + 128.0, 67.0, 21.0), 0, 10);
            let thumbnail_caption = numeric_caption("ThumbnailSize", &label_of(rows, "ThumbnailSize"));
            super::original_dialogs::put_left_centered(ui, at(vx + 166.0, vy + 121.0, 65.0, 36.0), egui::Label::new(&thumbnail_caption).wrap()).on_hover_text(&thumbnail_caption);
            put_updown(ui, rows, "ThumbnailSize", at(vx + 233.0, vy + 128.0, 71.0, 21.0), 64, 300);
            ui.painter().hline(origin.x + (vx + 10.0) * scale_x..=origin.x + (vx + 304.0) * scale_x, origin.y+(vy+160.0)*SETTINGS_Y, stroke);
            ui.painter().vline(origin.x + (vx + 160.0) * scale_x, origin.y+(vy+166.0)*SETTINGS_Y..=origin.y+(vy+405.0)*SETTINGS_Y, stroke);
            for (side, n, x) in [("Left", "1", 10.0), ("Right", "2", 167.0)] {
                let title = cap(&format!("Caption.lListView{n}"), if n == "1" { "Left Pane" } else { "Right Pane" });
                put_left(ui, at(vx + x, vy + 164.0, 140.0, 16.0), egui::Label::new(RichText::new(title).strong().family(egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into())).color(blue)));
                put_label(ui, at(vx + x, vy + 184.0, 140.0, 15.0), &label_of(rows, &format!("{side}ViewStyle")));
                put_combo(ui, rows, &format!("{side}ViewStyle"), at(vx + x, vy + 203.0, 126.0, 21.0));
                // Original cbViewStyle1/2 OnChange (0x451118, 0x45116c): chkAlwaysShowSize is enabled only for Auto (0), chkScrollStep only when not
                // Thumbnails (3).
                let view = combo_key(rows, &format!("{side}ViewStyle")).unwrap_or_default();
                ui.add_enabled_ui(view == "Auto", |ui| put_check(ui, rows, &format!("{side}AlwaysShowFolderSize"), at(vx + x, vy + 230.0, 146.0, 17.0)));
                put_check(ui, rows, &format!("{side}AutoFolderSize"), at(vx + x, vy + 251.0, 146.0, 17.0));
                ui.add_enabled_ui(view != "Thumbnails", |ui| put_check(ui, rows, &format!("{side}ScrollStep"), at(vx + x, vy + 272.0, 146.0, 17.0)));
                put_label(ui, at(vx + x, vy + 292.0, 140.0, 15.0), &label_of(rows, &format!("{side}SortMode")));
                put_combo(ui, rows, &format!("{side}SortMode"), at(vx + x, vy + 309.0, 126.0, 21.0));
                put_check(ui, rows, &format!("{side}SortDescending"), at(vx + x, vy + 334.0, 143.0, 17.0));
                put_check(ui, rows, &format!("{side}ShowHiddenFiles"), at(vx + x, vy + 354.0, 143.0, 17.0));
                put_label(ui, at(vx + x, vy + 374.0, 140.0, 15.0), &label_of(rows, &format!("{side}ColumnCount")));
                put_combo(ui, rows, &format!("{side}ColumnCount"), at(vx + x, vy + 390.0, 126.0, 21.0));
            }
        }
        // tsTree: checkboxes (32, 24/47/70/93), lItemWidth (32,138) eTreeItemWidth (169,135 65) + udTreeItemWidth, "pixel" (257,138), gbTreeFont (32,173 225x96).
        1 => {
            let rows = &mut form.tabs[tab];
            for (top, key) in [(24.0, "TreeWindowMatchesMainSize"), (47.0, "SaveFolderTreeState"), (70.0, "ShowHiddenFoldersInTree"), (93.0, "ShowFolderTreeIcons")] {
                put_check(ui, rows, key, at(32.0, top, 470.0, 17.0));
            }
            let tree_width_label = numeric_caption("FolderTreeItemWidth", &label_of(rows, "FolderTreeItemWidth"));
            let tree_label_width = ((super::original_dialogs::caption_width(ui, &tree_width_label) + 8.0) / scale_x).max(135.0).min(365.0);
            put_label(ui, at(32.0, 138.0, tree_label_width, 15.0), &tree_width_label);
            put_updown(ui, rows, "FolderTreeItemWidth", at(34.0 + tree_label_width, 135.0, 98.0, 21.0), 60, 400);
            group_box(ui, at(32.0, 173.0, 225.0, 96.0), &cap("GroupBox.gbTreeFont", "Font"));
            let tree_style = form.draft.values.get("FolderTreeFontStyle").and_then(Value::as_i64).unwrap_or(0) & 0x0F;
            let size = format!("{} pt - {}", label_value(rows, "FolderTreeFontSize"), label_of(rows, "FolderTreeFont"));
            let font = format!("{} ({tree_style})", label_value(rows, "FolderTreeFont"));
            put_label(ui, at(44.0, 192.0, 201.0, 15.0), &size);
            put_label(ui, at(44.0, 209.0, 201.0, 15.0), &font);
            if let Some(Row::FontButton { label, .. }) = rows.iter().find(|r| matches!(r, Row::FontButton { tree: true, .. })) {
                if ui.put(at(73.0, 232.0, 140.0, 25.0), egui::Button::new(label.as_str())).clicked() {
                    action = Some(SettingsAction::ChooseFont(true));
                }
            }
        }
        // tsColor: lBasicColor(12,17) lbBasicColor(12,36 165×349), lExtColor(193,17) lbExtColor(193,36 265×349),
        // btnAddColor·btnEditColor·btnDelColor(467,36/67/98) btnSaveColorMap·btnImportColor(467,281/312) 81×25, lHelp(12,399).
        // lbExtColor items come from FUN_0044e93c ("color=ext" grouped by color) and lbExtColorDrawItem (0x450ea4) draws a 10 px swatch at
        // (left+2, top+2)-(left+12, bottom-2) with a black frame and the extensions at left+16 in that color (selected: highlight colors).
        2 => {
            let color_text = form.tabs[tab].iter().find_map(|row| match row {
                Row::Text { key, value, .. } if key == "ExtensionColors" => Some(value.clone()),
                _ => None,
            });
            let groups = color_groups(color_text.as_deref().unwrap_or(""));
            let mut color_selected = form.color_selected.filter(|i| *i < groups.len());
            let captions = form.color_captions.clone();
            put_label(ui, at(12.0, 17.0, 165.0, 15.0), &captions[7]);
            let basic = at(12.0, 36.0, 165.0, 349.0);
            list_frame(ui, basic);
            ui.scope_builder(egui::UiBuilder::new().max_rect(basic.shrink(2.0)), |ui| {
                egui::ScrollArea::vertical().id_salt("settings-basic-colors").auto_shrink([false, false]).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    for (row, text) in form.basic_items.iter().enumerate() {
                        match basic_color_index(row).and_then(|index| basic_color(&form.draft, index).map(|color| (index, color))) {
                            Some((index, color)) => {
                                let rgb = u32::from_str_radix(&color, 16).unwrap_or(0);
                                let fill = Color32::from_rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8);
                                let response = ui
                                    .horizontal(|ui| {
                                        let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 12.0), egui::Sense::hover());
                                        ui.painter().rect_filled(rect, 0.0, fill);
                                        ui.painter().rect_stroke(rect, 0.0, egui::Stroke::new(1.0_f32, Color32::BLACK), egui::StrokeKind::Inside);
                                        ui.add(egui::Button::new(text.as_str()).frame(false))
                                    })
                                    .inner;
                                if super::panes::windows_double_clicked(&response) {
                                    action = Some(SettingsAction::ChangeBasicColor(index));
                                }
                            }
                            // Original: rows 0 and 16 (headers) are blue text (0xFF0000 BGR), 15 is an empty row. NDR blue so it stays readable on dark backgrounds.
                            None => {
                                ui.label(RichText::new(text.as_str()).color(blue));
                            }
                        }
                    }
                });
            });
            put_label(ui, at(193.0, 17.0, 265.0, 15.0), &captions[0]);
            let extensions = at(193.0, 36.0, 265.0, 349.0);
            list_frame(ui, extensions);
            ui.scope_builder(egui::UiBuilder::new().max_rect(extensions.shrink(2.0)), |ui| {
                egui::ScrollArea::vertical().id_salt("settings-ext-colors").auto_shrink([false, false]).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    for (i, (color, names)) in groups.iter().enumerate() {
                        let rgb = colorref_of(color);
                        let fill = Color32::from_rgb((rgb & 0xFF) as u8, ((rgb >> 8) & 0xFF) as u8, ((rgb >> 16) & 0xFF) as u8);
                        let response = ui
                            .horizontal(|ui| {
                                let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 12.0), egui::Sense::hover());
                                ui.painter().rect_filled(rect, 0.0, fill);
                                ui.painter().rect_stroke(rect, 0.0, egui::Stroke::new(1.0_f32, Color32::BLACK), egui::StrokeKind::Inside);
                                ui.add(egui::Button::selectable(color_selected == Some(i), RichText::new(names.join(";")).color(fill)).truncate())
                            })
                            .inner;
                        if response.clicked() {
                            color_selected = Some(i);
                        }
                        if super::panes::windows_double_clicked(&response) {
                            color_selected = Some(i);
                            action = Some(SettingsAction::ChangeColor);
                        }
                    }
                });
            });
            for (top, caption, act) in [
                (36.0, &captions[1], SettingsAction::AddColor),
                (67.0, &captions[2], SettingsAction::EditColor),
                (98.0, &captions[3], SettingsAction::DeleteColor),
                (281.0, &captions[4], SettingsAction::ExportColors),
                (312.0, &captions[5], SettingsAction::ImportColors),
            ] {
                if ui.put(at(467.0, top, 81.0, 25.0), egui::Button::new(caption.replace('&', ""))).clicked() {
                    action = Some(act);
                }
            }
            put_left(ui, at(12.0, 395.0, 175.0, 36.0), egui::Label::new(captions[6].replace('&', "")).wrap());
            // "Apply NexusFile .col color table", only in the C# version (the original always applies it): below the extension list.
            put_check(ui, &mut form.tabs[tab], "UseNexusFileColorMap", at(193.0, 397.0, 265.0, 17.0));
            if let Some(Row::Check{value,..})=form.row_mut("UseNexusFileColorMap"){
                let enabled=*value;
                form.draft.set_flag("UseNexusFileColorMap",enabled);
            }
            form.color_selected = color_selected;
        }
        // tsOption: checkboxes (24, 16/38/61/84/107/129/152/175, 198/224), lDefDelBtn (46,253) cbDefDelBtn (46,270 101), lESC (24,310) cbESC (24,327 145).
        3 => {
            let rows = &mut form.tabs[tab];
            let before_delete = delete_button_state(rows);
            for (top, key) in [
                (16.0, "SelectFolders"),
                (38.0, "UseExplorerMenu"),

                (84.0, "RemoveReadOnlyWhenCopying"),
                (107.0, "SaveDriveFolders"),
                (129.0, "ConfirmDragDrop"),
                (152.0, "PlayCompletionSound"),
                (175.0, "PlayWaveInProgram"),
                (201.0, "UseTabs"),
                (227.0, "ShowDeleteButton"),
            ] {
                put_check(ui, rows, key, at(24.0, top, 505.0, 17.0));
            }
            // Original chkUseExtArcProgram (24,61): NDR uses only the built-in 7-Zip (user decision), so it is shown greyed out and unchecked.
            // Previously the row was left out, leaving a gap.
            ui.add_enabled_ui(false, |ui| {
                let mut unused = false;
                super::original_dialogs::access_checkbox_centered(ui, at(24.0, 61.0, 505.0, 17.0), &mut unused, &cap("Caption.chkUseExtArcProgram", "Use external archive programs"));
            });
            put_label(ui, at(46.0, 253.0, 300.0, 15.0), &label_of(rows, "DefaultDeleteButton"));
            put_combo(ui, rows, "DefaultDeleteButton", at(46.0, 270.0, 101.0, 21.0));
            // The original changes these only in the OnClick/OnChange of the two controls.
            let after = delete_button_state(rows);
            if after != before_delete {
                delete_button_rule(rows);
            }
            put_label(ui, at(24.0, 310.0, 300.0, 15.0), &label_of(rows, "EscapeKeyAction"));
            put_combo(ui, rows, "EscapeKeyAction", at(24.0, 327.0, 145.0, 21.0));
        }
        // tsExtProgram: gbArchive (32,24 481x170: ARJ/RAR/7Z/ALZ rows 29/65/101/137, fields 77 356, "..." 439) and gbPrograms (32,208 481x101)
        // view and edit (fields 123 316). NDR uses only the built-in 7-Zip (user decision), so gbArchive is shown greyed out and empty.
        // Previously gbArchive was left out.
        4 => {
            let rows = &mut form.tabs[tab];
            group_box(ui, at(32.0, 24.0, 481.0, 170.0), &cap("GroupBox.gbArchive", "External Archiver"));
            ui.add_enabled_ui(false, |ui| {
                for (ly, label) in [(29.0, "ARJ:"), (65.0, "RAR:"), (101.0, "7Z:"), (137.0, "ALZ:")] {
                    put_label(ui, at(32.0 + 26.0, 24.0 + ly, 50.0, 15.0), label);
                    let mut empty = String::new();
                    settings_edit(ui,at(32.0+77.0,24.0+ly-4.0,356.0,21.0),egui::TextEdit::singleline(&mut empty));
                    let _ = ui.put(at(32.0 + 439.0, 24.0 + ly - 6.0, 30.0, 23.0), egui::Button::new("..."));
                }
            });
            group_box(ui, at(32.0, 208.0, 481.0, 101.0), &cap("GroupBox.gbPrograms", "External Program"));
            for (ly, key) in [(29.0, "TextViewerPath"), (65.0, "TextEditorPath")] {
                put_label(ui, at(42.0, 208.0 + ly, 110.0, 15.0), &label_of(rows, key));
                put_edit(ui, rows, key, at(32.0 + 123.0, 208.0 + ly - 4.0, 316.0, 21.0));
                if let Some(index) = index_of(rows, key) {
                    if ui.put(at(32.0 + 439.0, 208.0 + ly - 6.0, 30.0, 23.0), egui::Button::new("...")).clicked() {
                        action = Some(SettingsAction::BrowseProgram(index));
                    }
                }
            }
        }
        // tsPath: gbMyFolders (24,16 501x209) lHelpPath (16,28), documents/pictures/music/videos/downloads rows (fields 133 327, "..." 463 30x25),
        // gbStartPath(24,240 501×125) lHelpStartPath(17,24), chkStartPath1/2(17,55/91) eStartPath1/2(124,53/89 336) btnBrowse1/2(463,52/88).
        5 => {
            let rows = &mut form.tabs[tab];
            group_box(ui, at(24.0, 16.0, 501.0, 209.0), &cap("GroupBox.gbMyFolders", "Paths"));
            put_label(ui, at(40.0, 44.0, 460.0, 15.0), &cap("Caption.lHelpPath", "Leave blank to use system default path"));
            for (ly, ey, by, name) in [(60.0, 57.0, 55.0, "Documents"), (88.0, 85.0, 83.0, "Pictures"), (116.0, 113.0, 111.0, "Music"), (144.0, 141.0, 140.0, "Videos"), (174.0, 171.0, 170.0, "Downloads")] {
                let key = format!("SpecialFolder:{name}");
                put_label(ui, at(40.0, 16.0 + ly, 110.0, 15.0), &label_of(rows, &key));
                put_edit(ui, rows, &key, at(24.0 + 133.0, 16.0 + ey, 327.0, 21.0));
                if let Some(index) = index_of(rows, &key) {
                    if ui.put(at(24.0 + 463.0, 16.0 + by, 30.0, 25.0), egui::Button::new("...")).clicked() {
                        action = Some(SettingsAction::BrowseFolder(index));
                    }
                }
            }
            group_box(ui, at(24.0, 240.0, 501.0, 125.0), &cap("GroupBox.gbStartPath", "Start Folder"));
            put_label(ui, at(41.0, 264.0, 460.0, 15.0), &cap("Caption.lHelpStartPath", "Always start NexusFile  with following folders"));
            for (y, side) in [(55.0, "Left"), (91.0, "Right")] {
                put_check(ui, rows, &format!("{side}StartPathEnabled"), at(41.0, 240.0 + y, 104.0, 17.0));
                put_edit(ui, rows, &format!("{side}StartPath"), at(24.0 + 124.0, 240.0 + y - 2.0, 336.0, 21.0));
                if let Some(index) = index_of(rows, &format!("{side}StartPath")) {
                    if ui.put(at(24.0 + 463.0, 240.0 + y - 3.0, 30.0, 25.0), egui::Button::new("...")).clicked() {
                        action = Some(SettingsAction::BrowseText(index));
                    }
                }
            }
        }
        // tsFunctionKey: lvFunctionKey (20,31 504x360: key, name 120, command 300), TntLabel66 "^F1 = Ctrl + F1" (20,399), btnEditFunc (368,399) and btnFuncDelete (449,399) 75x25.
        6 => {
            let headers: Vec<String> = cap("ListViewCols.lvFunctionKey", "Key;Name;Command").split(';').map(str::to_owned).collect();
            let header = |i: usize, fallback: &str| headers.get(i).cloned().unwrap_or_else(|| fallback.into());
            let key_header = header(0, "Key");
            let key_width = (super::original_dialogs::caption_width(ui, &key_header) + 16.0).max(60.0);
            let columns = [super::grid::Column::text(key_header, key_width), super::grid::Column::text(header(1, "Name"), 120.0), super::grid::Column::text(header(2, "Command"), (360.0 - key_width).max(200.0))];
            let keys = &mut form.function_keys;
            let rows: Vec<[String; 5]> = (0..keys.bindings.len()).map(|i| keys.row(i)).collect();
            let mut double_clicked = false;
            ui.scope_builder(egui::UiBuilder::new().max_rect(at(20.0, 31.0, 504.0, 360.0)), |ui| {
                let view = super::grid::GridView { id: "settings-function-keys", columns: &columns, height: 330.0, enabled: true, sortable: false, multi_select: false, keyboard: true, context_menu: None, row_color: None, background: None, cell_tooltips: false };
                let events = super::grid::show(ui, &view, &mut keys.grid, &|row, column| rows[row][[0, 1, 3][column]].clone(), &|_| false);
                double_clicked = events.double_clicked.is_some();
            });
            if double_clicked {
                action = Some(SettingsAction::EditFunctionKey);
            }
            // Original lvFunctionKey OnKeyDown: Enter = edit, Delete = delete (this page has no text field, so the list takes keys).
            if !ui.ctx().wants_keyboard_input() {
                if enter {
                    action = Some(SettingsAction::EditFunctionKey);
                } else if delete {
                    action = Some(SettingsAction::ResetFunctionKey);
                }
            }
            put_label(ui, at(20.0, 399.0, 200.0, 15.0), &cap("Caption.TntLabel66", "^F1 = Ctrl + F1"));
            if ui.put(at(368.0, 399.0, 75.0, 25.0), egui::Button::new(cap("Caption.btnEditFunc", "Edit"))).clicked() {
                action = Some(SettingsAction::EditFunctionKey);
            }
            if ui.put(at(449.0, 399.0, 75.0, 25.0), egui::Button::new(cap("Caption.btnFuncDelete", "Delete"))).clicked() {
                action = Some(SettingsAction::ResetFunctionKey);
            }
        }
        // tsEtc: lMostUsedFolder(24,21) eMostUsedFolder(377,18 49)+ud, lActivateKey(24,56) lWinKey(221,56) eActivateKey(293,51 25) lApplyAfterRestart(324,54),
        // Checkboxes (24, 84/104/125/145/166), gbAlpha (24,210 211x157): chkAlphaWindow (16,34) tbAlphaValue (11,60 189x36) lTransMin (19,96) lTransMax (153,96) chkMenuAlpha (16,126).
        _ => {
            let rows = &mut form.tabs[tab];
            put_label(ui, at(24.0, 21.0, 350.0, 15.0), &label_of(rows, "MaxRecentFileCount"));
            put_updown(ui, rows, "MaxRecentFileCount", at(377.0, 18.0, 49.0, 21.0), 0, 10);
            put_label(ui, at(24.0, 56.0, 195.0, 15.0), &cap("Caption.lActivateKey", "Bring NexusFile to front:"));
            let win_key = cap("Caption.lWinKey", "WinKey + ");
            let win_width = ((super::original_dialogs::caption_width(ui, &win_key) + 8.0) / scale_x).max(70.0).min(155.0);
            let delta = win_width - 70.0;
            put_label(ui, at(221.0, 56.0, win_width, 15.0), &win_key);
            put_edit(ui, rows, "ExplorerShortcutKey", at(293.0 + delta, 51.0, 25.0, 21.0));
            let restart = cap("Caption.lApplyAfterRestart", "(Restart required)");
            if super::original_dialogs::caption_width(ui, &restart) <= (225.0 - delta) * scale_x - 4.0 {
                put_label(ui, at(324.0 + delta, 54.0, 225.0 - delta, 15.0), &restart);
            } else {
                put_label(ui, at(221.0, 72.0, 328.0, 15.0), &restart);
            }
            for (top, key) in [(87.0, "CheckForUpdatesOnStartup"), (107.0, "UseDescriptionFile"), (128.0, "UseSingleInstance"), (148.0, "UseAlternateDriveHandling"), (169.0, "HideWhenMinimized")] {
                put_check(ui, rows, key, at(24.0, top, 505.0, 17.0));
            }
            let minimum = cap("Caption.lTransMin", "Transparent");
            let maximum = cap("Caption.lTransMax", "Opaque");
            let measure = |s: &str| super::original_dialogs::caption_width(ui, s);
            let min_width = (measure(&minimum) + 10.0) / scale_x;
            let max_width = (measure(&maximum) + 10.0) / scale_x;
            let alpha_width = (min_width + max_width + 54.0).max(250.0).max((measure(&label_of(rows, "UseWindowAlpha")).max(measure(&label_of(rows, "UseMenuAlpha"))) + 54.0) / scale_x).min(505.0);
            group_box(ui, at(24.0, 210.0, alpha_width, 157.0), &cap("GroupBox.gbAlpha", "Window Transparency"));
            put_check(ui, rows, "UseWindowAlpha", at(40.0, 244.0, alpha_width - 32.0, 17.0));
            if let Some(Row::Slider { value, .. }) = index_of(rows, "WindowAlpha").map(|i| &mut rows[i]) {
                ui.scope_builder(egui::UiBuilder::new().max_rect(at(35.0, 270.0, alpha_width - 22.0, 36.0)), |ui| {
                    ui.spacing_mut().slider_width = (alpha_width - 36.0) * scale_x;
                    ui.add(egui::Slider::new(value, 20.0..=255.0).step_by(1.0).show_value(false));
                });
            }
            put_label(ui, at(43.0, 306.0, min_width, 15.0), &minimum);
            put_label(ui, at(24.0 + alpha_width - 17.0 - max_width, 306.0, max_width, 15.0), &maximum);
            put_check(ui, rows, "UseMenuAlpha", at(40.0, 336.0, alpha_width - 32.0, 17.0));
        }
    }
    action
}

/// The "NDR" page of rows only in the C# version: laid out top to bottom (C# OptionsWindow).
fn list_page(ui: &mut egui::Ui, form: &mut SettingsForm) -> Option<SettingsAction> {
    let mut action = None;
    let browse_folder = form.browse_folder.as_str();
    let browse_program = form.browse_program.as_str();
    let tab = form.tab;
    ui.spacing_mut().interact_size.y=SETTINGS_FIELD_HEIGHT;
    ui.spacing_mut().item_spacing.y=5.0;
    egui::ScrollArea::vertical().id_salt(("settings-tab", tab)).auto_shrink([false, false]).show(ui, |ui| {
        let label_width = (ui.available_width() * 0.42).clamp(120.0, 280.0);
        let label_cell = |ui: &mut egui::Ui, text: &str| {
            ui.allocate_ui_with_layout(egui::vec2(label_width, SETTINGS_FIELD_HEIGHT), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.set_width(label_width);
                ui.set_max_width(label_width);
                ui.add(egui::Label::new(text.replace('&', "")).wrap());
            });
        };
        for (index, row) in form.tabs[tab].iter_mut().enumerate() {
            match row {
                Row::Section(title) => {
                    ui.add_space(8.0);
                    ui.label(RichText::new(title.as_str()).strong().family(egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into())).color(Color32::from_rgb(0x3a, 0x8a, 0xde)));
                    ui.add_space(2.0);
                }
                Row::Note(text) => {
                    ui.add(egui::Label::new(RichText::new(text.as_str()).weak()).wrap());
                }
                Row::Check { label, value, .. } => {
                    ui.checkbox(value, label.replace('&', ""));
                }
                Row::Text { key, label, value, read_only, max, upper, .. } => {
                    ui.horizontal(|ui| {
                        label_cell(ui, &numeric_caption(key, label));
                        let (minimum, maximum) = numeric_range(key);
                        if !*read_only && maximum > minimum {
                            let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width().min(225.0), SETTINGS_FIELD_HEIGHT), egui::Sense::hover());
                            put_numeric_capsule(ui, key, value, rect, minimum as i64, maximum as i64);
                        } else if *read_only {
                            ui.add(egui::TextEdit::singleline(&mut value.as_str()).min_size(egui::vec2(0.0,SETTINGS_FIELD_HEIGHT)).margin(egui::Margin::symmetric(5,2)).desired_width(f32::INFINITY));
                        } else if ui.add(egui::TextEdit::singleline(value).min_size(egui::vec2(0.0,SETTINGS_FIELD_HEIGHT)).margin(egui::Margin::symmetric(5,2)).char_limit(*max).desired_width(f32::INFINITY)).changed() && *upper {
                            *value = value.to_uppercase();
                        }
                    });
                }
                Row::Folder { label, value, .. } => {
                    ui.horizontal(|ui| {
                        label_cell(ui, label);
                        ui.add(egui::TextEdit::singleline(value).min_size(egui::vec2(0.0,SETTINGS_FIELD_HEIGHT)).margin(egui::Margin::symmetric(5,2)).desired_width(ui.available_width() - 96.0));
                        if ui.button(browse_folder).clicked() {
                            action = Some(SettingsAction::BrowseFolder(index));
                        }
                    });
                }
                Row::Program { label, value, .. } => {
                    ui.horizontal(|ui| {
                        label_cell(ui, label);
                        ui.add(egui::TextEdit::singleline(value).min_size(egui::vec2(0.0,SETTINGS_FIELD_HEIGHT)).margin(egui::Margin::symmetric(5,2)).desired_width(ui.available_width() - 96.0));
                        if ui.button(browse_program).clicked() {
                            action = Some(SettingsAction::BrowseProgram(index));
                        }
                    });
                }
                Row::Combo { key, label, choices, selected } => {
                    ui.horizontal(|ui| {
                        label_cell(ui, label);
                        let text = selected.and_then(|i| choices.get(i)).map(|(_, d)| d.clone()).unwrap_or_default();
                        egui::ComboBox::from_id_salt(("settings-combo", key.as_str())).width((ui.available_width() - 8.0).max(60.0)).height(340.0).selected_text(text).show_opaque(ui, |ui| {
                            for (i, (_, display)) in choices.iter().enumerate() {
                                ui.selectable_value(selected, Some(i), display.as_str());
                            }
                        });
                    });
                }
                Row::Slider { label, value, .. } => {
                    ui.horizontal(|ui| {
                        label_cell(ui, label);
                        ui.add(egui::Slider::new(value, 0.0..=255.0).step_by(1.0).show_value(false));
                    });
                }
                Row::FontButton { tree, label } => {
                    if ui.button(label.as_str()).clicked() {
                        action = Some(SettingsAction::ChooseFont(*tree));
                    }
                }
                Row::ColorButtons | Row::FunctionKeys => {}
            }
        }
    });
    action
}

/// Original TfPreferences (ClientWidth 577 x ClientHeight 512): TntPageControl (7,8 561x465, 8 pages + the "NDR" page of C#-only rows),
/// btnApply (321,480), btnOk (405,480), btnCancel (488,480) 79x25. The page background is inside the PageControl (4,24) and positions within a page follow the DFM.
pub(super) fn settings_ui(ui: &mut egui::Ui, form: &mut SettingsForm, enter: bool, delete: bool) -> Option<SettingsAction> {
    let mut action = None;
    // Keep the original grouped layout, but size its columns from the
    // translated labels rather than assuming Korean/English text widths.
    let measure = |s: &str| super::original_dialogs::caption_width(ui, s);
    let tab_width = form.tab_titles.iter().map(|t| measure(t) + 12.0).sum::<f32>() + 24.0;
    let mut required = tab_width.max(577.0);
    if let Some(rows) = form.tabs.first() {
        for row in rows {
            let (key, label, cell, extra) = match row {
                Row::Check { key, label, .. } => {
                    let cell = if key.starts_with("Left") || key.starts_with("Right") { 143.0 }
                        else if matches!(key.as_str(), "UseDateAge" | "UseThousandsSeparator" | "AttachExtensionToName") { 195.0 }
                        else { 300.0 };
                    (key, label, cell, 26.0)
                }
                Row::Text { key, label, .. } if matches!(key.as_str(), "DateFormat" | "TimeFormat" | "ListLineSpace" | "ThumbnailSize") => (key, label, 82.0, 6.0),
                Row::Combo { key, label, .. } if key == "SizeUnit" => (key, label, 88.0, 6.0),
                _ => continue,
            };
            let _ = key;
            required = required.max(577.0 * (measure(label) + extra) / cell);
        }
    }
    let screen_width = (ui.ctx().content_rect().width() - 36.0).max(577.0);
    let width = required.min(screen_width).max(577.0);
    let scale_x = width / 577.0;
    let reflow_display = required > screen_width;
    // TPageControl: Ctrl+Tab selects the next page and Ctrl+Shift+Tab the previous one, wrapping around (seen in the running original).
    // The keys are consumed so egui does not move the focus instead. Previously Ctrl+Tab only moved the focus between the page tabs.
    let count = form.tab_titles.len();
    if count > 0 {
        // consume_key ignores Shift when the pattern has none, so the Shift pattern goes first.
        let (previous, next) = ui.input_mut(|i| (i.consume_key(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, egui::Key::Tab), i.consume_key(egui::Modifiers::CTRL, egui::Key::Tab)));
        if previous {
            form.tab = (form.tab + count - 1) % count;
        } else if next {
            form.tab = (form.tab + 1) % count;
        }
    }
    // On a small logical viewport, scroll the page instead of hiding the
    // footer outside the modal. Desktop layouts retain the original geometry.
    let screen = ui.ctx().content_rect();
    if screen.width() < 620.0 || screen.height() < 660.0 {
        let viewport_width = (screen.width() - 40.0).max(120.0).min(width);
        let viewport_height = (screen.height()-155.0).clamp(60.0,437.0*SETTINGS_Y);
        ui.set_width(viewport_width);
        ui.set_max_width(viewport_width);
        // Follow keyboard tab changes (and the initial selected tab), but
        // do not fight a user's deliberate horizontal scrolling.
        let selected_tab = form.tab;
        let tab_id = ui.id().with("settings-compact-selected-tab");
        let reveal_tab = ui.ctx().data_mut(|d| {
            let previous = d.get_temp::<usize>(tab_id);
            d.insert_temp(tab_id, selected_tab);
            previous != Some(selected_tab)
        });
        egui::ScrollArea::horizontal().id_salt("settings-compact-tabs").max_width(viewport_width).max_height(28.0).auto_shrink([false, true]).animated(false).show(ui, |ui| {
            ui.horizontal(|ui| {
                for (index, title) in form.tab_titles.iter().enumerate() {
                    let response = ui.selectable_label(form.tab == index, title.replace('&', ""));
                    if reveal_tab && index == selected_tab { response.scroll_to_me(Some(egui::Align::Center)); }
                    if response.clicked() {
                        form.tab = index;
                    }
                }
            });
        });
        let tab = form.tab.min(form.tabs.len().saturating_sub(1));
        if tab < 8 && !(tab == 0 && reflow_display) {
            action = egui::ScrollArea::both().id_salt(("settings-compact-page", tab)).max_width(viewport_width).max_height(viewport_height).auto_shrink([false, false]).show(ui, |ui| {
                let (page, _) = ui.allocate_exact_size(egui::vec2(553.0*scale_x,437.0*SETTINGS_Y), egui::Sense::hover());
                original_page(ui, form, tab, page.min, scale_x, enter, delete)
            }).inner;
        } else {
            // The dynamic page can exceed its requested width when a long
            // localized combo or label is laid out. Contain that expansion
            // inside a horizontal scroller, not the modal's outer bounds.
            action = egui::ScrollArea::horizontal().id_salt(("settings-compact-list", tab)).max_width(viewport_width).max_height(viewport_height).auto_shrink([false, false]).show(ui, |ui| {
                let (page, _) = ui.allocate_exact_size(egui::vec2(viewport_width, viewport_height), egui::Sense::hover());
                ui.scope_builder(egui::UiBuilder::new().max_rect(page), |ui| list_page(ui, form)).inner
            }).inner;
        }
        ui.separator();
        let [ok, cancel, apply] = form.button_captions.clone();
        ui.horizontal_wrapped(|ui| {
            for (caption, act) in [(apply, SettingsAction::Apply), (ok, SettingsAction::Ok), (cancel, SettingsAction::Cancel)] {
                if ui.add(egui::Button::new(caption.replace('&', "")).min_size(egui::vec2(70.0, 25.0))).clicked() {
                    action = Some(act);
                }
            }
        });
        if enter && action.is_none() && !ui.ctx().wants_keyboard_input() {
            action = Some(SettingsAction::Ok);
        }
        return action;
    }
    let (area, _) = ui.allocate_exact_size(egui::vec2(width,512.0*SETTINGS_Y), egui::Sense::hover());
    let at = |x: f32, y: f32, w: f32, h: f32| egui::Rect::from_min_size(area.min+egui::vec2(x*scale_x,y*SETTINGS_Y),egui::vec2(w*scale_x,h*SETTINGS_Y));
    ui.scope_builder(egui::UiBuilder::new().max_rect(at(9.0, 8.0, 557.0, 22.0)), |ui| {
        egui::ScrollArea::horizontal().id_salt("settings-tabs").max_height(22.0*SETTINGS_Y).auto_shrink([false, true]).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 1.0;
                for (index, title) in form.tab_titles.iter().enumerate() {
                    if ui.selectable_label(form.tab == index, title.replace('&', "")).clicked() {
                        form.tab = index;
                    }
                }
            });
        });
    });
    ui.painter().rect_stroke(at(7.0, 30.0, 561.0, 443.0), 2.0, ui.visuals().widgets.noninteractive.bg_stroke, egui::StrokeKind::Inside);
    let tab = form.tab.min(form.tabs.len().saturating_sub(1));
    let page = at(11.0, 32.0, 553.0, 437.0);
    let chosen = if tab < 8 && !(tab == 0 && reflow_display) { original_page(ui, form, tab, page.min, scale_x, enter, delete) } else { ui.scope_builder(egui::UiBuilder::new().max_rect(page.shrink(4.0)), |ui| list_page(ui, form)).inner };
    if chosen.is_some() {
        action = chosen;
    }
    let [ok, cancel, apply] = form.button_captions.clone();
    for (left, caption, act) in [(321.0, apply, SettingsAction::Apply), (405.0, ok, SettingsAction::Ok), (488.0, cancel, SettingsAction::Cancel)] {
        if ui.put(at(left, 480.0, 79.0, 25.0), egui::Button::new(caption.replace('&', ""))).clicked() {
            action = Some(act);
        }
    }
    if enter && action.is_none() && !ui.ctx().wants_keyboard_input() {
        action = Some(SettingsAction::Ok);
    }
    action
}

impl App {
    pub(super) fn settings_form(&mut self) -> Option<&mut SettingsForm> {
        self.original_dialogs.iter_mut().rev().find_map(|d| match &mut d.kind {
            DialogKind::Settings(form) => Some(form.as_mut()),
            _ => None,
        })
    }

    /// C# ShowOptionsAsync: the preferences window.
    pub(super) fn open_settings_window(&mut self) {
        #[cfg(feature = "allocation-audit")]
        crate::allocation_audit::sample(self.options.profile.as_deref(), "before-form");
        let mut form = SettingsForm::new(&self.settings, &self.language_pack, &self.resources);
        // The "default/internal command/user command" texts of the function key list use the current UI language (like C# FunctionKeyEditorWindow).
        form.function_keys = super::function_key_editor::FunctionKeyEditorForm::new(&self.settings, self.language == "ko");
        // Original TfPreferences title ([formPreferences] Form.Caption, Korean "옵션").
        let title = self.language_pack.text("formPreferences.Form.Caption", "Options");
        self.push_original_dialog(title, DialogKind::Settings(Box::new(form)), |app, result, _| {
            if let DialogResult::Settings(Some(settings)) = result {
                app.apply_settings(settings);
            }
        });
        #[cfg(feature = "allocation-audit")]
        crate::allocation_audit::sample(self.options.profile.as_deref(), "after-form");
    }

    /// After OK (the rest of C# ShowOptionsAsync): normalize, language, theme, both panes, hidden display, view, save, refresh both panes.
    pub(super) fn apply_settings(&mut self, settings: ndr::settings::Settings) {
        let previous_single = self.settings.flag("UseSingleInstance", false);
        // The observations store bytes, not formatted labels. Unrelated
        // settings changes must not discard them or blank the folder column.
        let changed_units = settings.text("SizeUnit", "Auto") != self.settings.text("SizeUnit", "Auto")
            || settings.flag("UseThousandsSeparator", true) != self.settings.flag("UseThousandsSeparator", true);
        for index in 0..2 {
            if !settings.flag(if index==0{"LeftAutoFolderSize"}else{"RightAutoFolderSize"},false) {
                self.clear_automatic_folder_sizes(index);
            }
            if changed_units {
                let pane=&mut self.panes[index];
                for (path,bytes) in pane.folder_bytes.iter().chain(&pane.folder_hint_bytes) {
                    pane.folder_sizes.insert(path.clone(),Some(ndr::parity::size_to_str(
                        *bytes,&settings.text("SizeUnit","Auto"),settings.flag("UseThousandsSeparator",true))));
                }
            }
        }
        if !settings.flag("LeftAutoFolderSize", false) && !settings.flag("RightAutoFolderSize", false) {
            self.folder_size_cache.clear();
            self.folder_size_hints.clear();
            self.folder_hint_checked.clear();
            self.folder_hint_epoch=self.folder_hint_epoch.wrapping_add(1);
            self.folder_size_purge.fetch_add(1, Ordering::Relaxed);
            self.folder_size_queue.1.notify_all();
        }
        self.settings = settings;
        self.settings.normalize();
        let requested = self.settings.text("Language", &self.language);
        let code = compat::resolve_language_code(&self.resources.join("Languages"), &requested);
        if self.language_pack.code != code {
            self.refresh_language(&code);
        }
        self.settings.set_text("Language", &code);

        // C# ShowOptionsAsync: when UseSingleInstance changes, ApplySingleInstanceModeAsync. On failure revert to the previous value and notify.
        let wanted_single = self.settings.flag("UseSingleInstance", false);
        if wanted_single != previous_single && !self.apply_single_instance(wanted_single) {
            self.settings.set_flag("UseSingleInstance", previous_single);
            let text = self.language_pack.text(
                "NDRCompatibility.SingleInstanceConflict",
                "Another NDR instance already uses this user data directory, or single-instance mode could not be enabled. The previous setting was kept.",
            );
            self.system_box("NDR", &text, ndr::msgbox::MB_OK | ndr::msgbox::MB_ICONASTERISK, |_, _, _| {});
        }
        self.dark = super::system_commands::theme_palette(&self.settings.text("Theme", ndr::styles::DEFAULT_THEME)).dark();
        self.dual = self.settings.flag("DualPaneMode", true);
        self.profile_load_error = false;
        self.preferences_dirty = true;
        self.save();
        for index in 0..2 {
            self.panes[index].show_hidden = self.settings.flag(if index == 0 { "LeftShowHiddenFiles" } else { "RightShowHiddenFiles" }, false);
            self.refresh(index);
        }
    }

    pub(super) fn settings_action(&mut self, action: SettingsAction, ctx: &egui::Context) {
        let ko = self.language == "ko";
        match action {
            SettingsAction::Ok => {
                let Some(form) = self.settings_form() else { return };
                match form.commit() {
                    Ok(settings) => self.answer_dialog(DialogResult::Settings(Some(settings)), ctx),
                    Err(error) => {
                        let caption = self.language_pack.localized("NDR.UI_SETTINGS_CAPTION", "환경 설정", "Settings");
                        self.system_box(&caption, &error, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
                    }
                }
            }
            SettingsAction::Cancel => self.answer_dialog(DialogResult::Settings(None), ctx),
            SettingsAction::Apply => {
                let Some(form) = self.settings_form() else { return };
                match form.commit() {
                    Ok(settings) => {
                        let tab = form.tab;
                        self.apply_settings(settings);
                        // Rebuild the labels from the newly active catalog while keeping the page open.
                        let mut refreshed = SettingsForm::new(&self.settings, &self.language_pack, &self.resources);
                        refreshed.tab = tab.min(refreshed.tabs.len().saturating_sub(1));
                        let title = self.language_pack.text("formPreferences.Form.Caption", "Options");
                        if let Some(dialog) = self.original_dialogs.last_mut() {
                            if let DialogKind::Settings(form) = &mut dialog.kind {
                                **form = refreshed;
                                dialog.title = title;
                            }
                        }
                    }
                    Err(error) => {
                        let caption = self.language_pack.localized("NDR.UI_SETTINGS_CAPTION", "환경 설정", "Settings");
                        self.system_box(&caption, &error, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
                    }
                }
            }
            SettingsAction::BrowseFolder(index) => {
                let Some(form) = self.settings_form() else { return };
                let tab = form.tab;
                let Some(Row::Folder { label, value, default, .. }) = form.tabs[tab].get(index).cloned() else { return };
                let configured = PathBuf::from(native::expand_environment(value.trim().trim_matches('"')));
                let profile = PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default());
                let initial = if configured.is_dir() { configured } else if default.is_dir() { default } else { profile };
                let title = label.trim_end_matches([':', ' ']).to_owned();
                if let Some(path) = (self.folder_picker)(&title, Some(&initial)) {
                    if let Some(Row::Folder { value, .. }) = self.settings_form().and_then(|f| f.tabs[tab].get_mut(index)) {
                        *value = path.to_string_lossy().into_owned();
                    }
                }
            }
            SettingsAction::BrowseProgram(index) => {
                let Some(form) = self.settings_form() else { return };
                let tab = form.tab;
                let Some(Row::Program { value, .. }) = form.tabs[tab].get(index).cloned() else { return };
                let current = PathBuf::from(native::expand_environment(value.trim().trim_matches('"')));
                let mut initial = if current.is_file() { current.parent().map(Path::to_path_buf).unwrap_or_default() } else { current.clone() };
                if !initial.is_dir() {
                    initial = PathBuf::from(std::env::var_os("ProgramFiles").unwrap_or_default());
                }
                let name = if current.is_file() { current.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() } else { String::new() };
                let filters = super::original_dialogs::program_filter(&self.language_pack);
                let filters: Vec<(&str, &str)> = filters.iter().map(|(n, p)| (n.as_str(), p.as_str())).collect();
                let title = self.catalog("NDR.UI_SETTINGS_CHOOSE_PROGRAM", "프로그램 선택", "Select a program");
                if let Some(path) = (self.open_dialog)(&title, Some(&initial), &name, &filters) {
                    if let Some(Row::Program { value, .. }) = self.settings_form().and_then(|f| f.tabs[tab].get_mut(index)) {
                        *value = path.to_string_lossy().into_owned();
                    }
                }
            }
            SettingsAction::ImportColors => self.import_extension_colors(),
            SettingsAction::ExportColors => self.export_extension_colors(),
            SettingsAction::AddColor => self.add_extension_color(),
            SettingsAction::EditColor => self.edit_extension_color(),
            SettingsAction::DeleteColor => self.change_color_groups(|groups, selected| {
                // Original btnDelColorClick (0x44fb98): removes all extensions of the chosen row (without asking).
                if selected < groups.len() {
                    groups.remove(selected);
                }
            }),
            SettingsAction::ChangeColor => self.change_extension_color(),
            SettingsAction::ChangeBasicColor(index) => self.change_basic_color(index),
            SettingsAction::ChooseFont(tree) => self.choose_settings_font(tree),
            SettingsAction::EditFunctionKey => {
                let Some(form) = self.settings_form() else { return };
                let Some(index) = form.function_keys.selected() else { return };
                let (key, current) = form.function_keys.bindings[index].clone();
                let current = current.unwrap_or(super::function_key_editor::Binding { name: key.clone(), ..Default::default() });
                let edit = super::function_key_editor::FunctionKeyEditForm::new(&key, &current, ko);
                let title = format!("{} — {key}", self.language_pack.text("formEditFunction.Form.Caption", "Edit Function Key"));
                self.push_original_dialog(title, DialogKind::FunctionKeyEdit(Box::new(edit)), move |app, result, _| {
                    let DialogResult::FunctionKeyEdit(Some(binding)) = result else { return };
                    if let Some(form) = app.settings_form() {
                        form.function_keys.bindings[index].1 = Some(binding);
                        form.sync_function_keys();
                    }
                });
            }
            SettingsAction::ResetFunctionKey => {
                let Some(form) = self.settings_form() else { return };
                if let Some(index) = form.function_keys.selected() {
                    form.function_keys.bindings[index].1 = None;
                    form.sync_function_keys();
                }
            }
            SettingsAction::BrowseText(index) => {
                let Some(form) = self.settings_form() else { return };
                let tab = form.tab;
                let Some(Row::Text { label, value, .. }) = form.tabs[tab].get(index).cloned() else { return };
                let configured = PathBuf::from(native::expand_environment(value.trim().trim_matches('"')));
                let initial = if configured.is_dir() { configured } else { PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default()) };
                let title = label.trim_end_matches([':', ' ']).to_owned();
                if let Some(path) = (self.folder_picker)(&title, Some(&initial)) {
                    if let Some(Row::Text { value, .. }) = self.settings_form().and_then(|f| f.tabs[tab].get_mut(index)) {
                        *value = path.to_string_lossy().into_owned();
                    }
                }
            }
        }
    }

    /// Extension color groups (lbExtColor) of the settings window and the chosen row.
    fn color_state(&mut self) -> Option<(Vec<(String, Vec<String>)>, Option<usize>)> {
        let form = self.settings_form()?;
        let selected = form.color_selected;
        let Some(Row::Text { value, .. }) = form.row_mut("ExtensionColors") else { return None };
        Some((color_groups(value), selected))
    }

    /// With a chosen row, edits the groups and writes them back to the ExtensionColors text (original FUN_0044fd48: refills the list, no chosen row).
    fn change_color_groups(&mut self, change: impl FnOnce(&mut Vec<(String, Vec<String>)>, usize)) {
        let Some((mut groups, Some(selected))) = self.color_state() else { return };
        change(&mut groups, selected);
        self.store_color_groups(groups);
    }

    fn store_color_groups(&mut self, mut groups: Vec<(String, Vec<String>)>) {
        groups.retain(|(_, names)| !names.is_empty());
        let Some(form) = self.settings_form() else { return };
        if let Some(Row::Text { value, .. }) = form.row_mut("ExtensionColors") {
            *value = groups_text(&groups);
        }
        form.color_selected = None;
    }

    /// TNXFileColorMap.Add/SetExtension: removes that extension from other color groups and puts it in this color group (a new row when none).
    fn put_extensions(groups: &mut Vec<(String, Vec<String>)>, names: &[String], color: &str) {
        for name in names {
            for (_, existing) in groups.iter_mut() {
                existing.retain(|n| n != name);
            }
            match groups.iter_mut().find(|(c, _)| c.eq_ignore_ascii_case(color)) {
                Some((_, existing)) => existing.push(name.clone()),
                None => groups.push((color.to_owned(), vec![name.clone()])),
            }
        }
    }

    /// Original PREF_COLOREXISTS: when extensions already use that color, asks with TfMsgBox(PREF_SETCOLOR, PREF_COLOREXISTS, yes/no) whether to merge.
    /// apply on yes or when no extension uses it.
    fn confirm_color_merge(&mut self, groups: &[(String, Vec<String>)], color: &str, apply: impl FnOnce(&mut App) + 'static) {
        if !groups.iter().any(|(c, names)| c.eq_ignore_ascii_case(color) && !names.is_empty()) {
            return apply(self);
        }
        let title = self.language_pack.text("RES.PREF_SETCOLOR", "Color Setting");
        let text = self.language_pack.text("RES.PREF_COLOREXISTS", "There are extensions with specified color. You want to merge with those extensions?");
        self.message_box(&title, "", &text, MB_YESNO | MB_ICONQUESTION, move |app, answer, _| {
            if answer == IDYES {
                apply(app);
            }
        });
    }

    /// Original btnAddColorClick (0x44f360): takes extensions (';'-separated) with TfGetText(PREF_TITLE_ADDEXTS, PREF_MSG_ADDEXTS) and, when not empty,
    /// opens the color picker (TColorDialog, initial color = last color). If extensions use that color, asks whether to merge and adds only on yes.
    fn add_extension_color(&mut self) {
        let title = self.language_pack.text("RES.PREF_TITLE_ADDEXTS", "Add Extentions");
        let message = self.language_pack.text("RES.PREF_MSG_ADDEXTS", "Type extensions to add with semi-colon separator.\n(ex: TXT;DOC;XLS)");
        self.prompt(&title, &message, "", None, false, |app, value, _| {
            let Some(value) = value.filter(|v| !v.is_empty()) else { return };
            let names = split_extensions(&value);
            let Some(initial) = app.settings_form().map(|f| f.last_color) else { return };
            let Some(color) = (app.color_picker)(initial) else { return };
            if let Some(form) = app.settings_form() {
                form.last_color = color;
            }
            let Some((groups, _)) = app.color_state() else { return };
            let hex = hex_of(color);
            let check = hex.clone();
            app.confirm_color_merge(&groups, &check, move |app| {
                let Some((mut groups, _)) = app.color_state() else { return };
                Self::put_extensions(&mut groups, &names, &hex);
                app.store_color_groups(groups);
            });
        });
    }

    /// Original btnEditColorClick (0x44f7c0): edits the chosen row's extension text with TfGetText(PREF_TITLE_EDITEXTS, PREF_MSG_EDITEXTS, initial value = that text),
    /// and on OK removes the old extensions and adds the new ones with the same color.
    fn edit_extension_color(&mut self) {
        let Some((groups, Some(selected))) = self.color_state() else { return };
        let Some((color, names)) = groups.get(selected).cloned() else { return };
        let title = self.language_pack.text("RES.PREF_TITLE_EDITEXTS", "Edit Extensions");
        let message = self.language_pack.text("RES.PREF_MSG_EDITEXTS", "Type extensions with semi-colon separator.\n(ex: TXT;DOC;XLS)");
        self.prompt(&title, &message, &names.join(";"), None, false, move |app, value, _| {
            let Some(value) = value else { return };
            let Some((mut groups, _)) = app.color_state() else { return };
            for (_, existing) in groups.iter_mut() {
                existing.retain(|n| !names.contains(n));
            }
            Self::put_extensions(&mut groups, &split_extensions(&value), &color);
            app.store_color_groups(groups);
        });
    }

    /// Original lbExtColorDblClick (0x44ef68): opens the color picker with the chosen row's color and on OK (after asking to merge when extensions use that color) changes that row's color.
    fn change_extension_color(&mut self) {
        let Some((groups, Some(selected))) = self.color_state() else { return };
        let Some((color, names)) = groups.get(selected).cloned() else { return };
        let Some(chosen) = (self.color_picker)(colorref_of(&color)) else { return };
        if let Some(form) = self.settings_form() {
            form.last_color = chosen;
        }
        let hex = hex_of(chosen);
        let check = hex.clone();
        self.confirm_color_merge(&groups, &check, move |app| {
            let Some((mut groups, _)) = app.color_state() else { return };
            Self::put_extensions(&mut groups, &names, &hex);
            app.store_color_groups(groups);
        });
    }

    /// Original lbBasicColorDblClick (0x44ed5c): opens the color picker with that base color and on OK does SetBasic. NDR stores it in NexusFileColorMapValues and
    /// turns on the color table (UseNexusFileColorMap) (the original always uses base colors).
    fn change_basic_color(&mut self, index: usize) {
        let Some((key, _)) = ndr::styles::DEFAULT_ELEMENTS.get(index) else { return };
        let Some(current) = self.settings_form().and_then(|f| basic_color(&f.draft, index)) else { return };
        let rgb = u32::from_str_radix(&current, 16).unwrap_or(0);
        let colorref = ((rgb & 0xFF) << 16) | (rgb & 0xFF00) | ((rgb >> 16) & 0xFF);
        let Some(chosen) = (self.color_picker)(colorref) else { return };
        let Some(form) = self.settings_form() else { return };
        form.last_color = chosen;
        let mut values = object(&form.draft, "NexusFileColorMapValues");
        values.insert((*key).to_owned(), Value::String(hex_of(chosen).trim_start_matches('#').to_owned()));
        form.draft.values.insert("NexusFileColorMapValues".into(), Value::Object(values));
        form.draft.set_flag("UseNexusFileColorMap", true);
        if let Some(Row::Check { value, .. }) = form.row_mut("UseNexusFileColorMap") {
            *value = true;
        }
    }

    /// Original btnFontClick: opens the font box (initially the current name, size and style) and on OK changes the name/size row and the style (original TFontStyles byte).
    fn choose_settings_font(&mut self, tree: bool) {
        let (name_key, size_key, style_key) = if tree { ("FolderTreeFont", "FolderTreeFontSize", "FolderTreeFontStyle") } else { ("ListFont", "ListFontSize", "ListFontStyle") };
        let Some(form) = self.settings_form() else { return };
        let read = |form: &mut SettingsForm, key: &str| match form.row_mut(key) {
            Some(Row::Text { value, .. }) => value.clone(),
            _ => String::new(),
        };
        let name = read(form, name_key);
        let size = read(form, size_key).trim().parse::<f32>().unwrap_or(0.0);
        // Both settings rows and the Windows font box use points. Only
        // the persisted file-list layout value is expressed in pixels.
        let style = (form.draft.values.get(style_key).and_then(Value::as_i64).unwrap_or(0) & 0x0F) as u8;
        let Some((name, size, style)) = (self.font_picker)(name.trim(), size, style) else { return };
        if !size.is_finite() { return; }
        let size = (size as f64).clamp(ndr::settings::MIN_FONT_POINTS, ndr::settings::MAX_FONT_POINTS);
        let Some(form) = self.settings_form() else { return };
        if let Some(Row::Text { value, .. }) = form.row_mut(name_key) {
            *value = name;
        }
        if let Some(Row::Text { value, .. }) = form.row_mut(size_key) {
            *value = font_point_text(size);
        }
        form.draft.values.insert(style_key.into(), Value::from(style & 0x0F));
    }

    /// C# ImportExtensionColors.
    /// Original btnImportColorClick (0x44fe94): OpenDialog with InitialDir = <program folder>\colors (the bundled color maps), then
    /// TNXFileColorMap.LoadFromFile.
    fn import_extension_colors(&mut self) {
        let col = self.catalog("NDR.UI_SETTINGS_COLOR_FILTER_COL", "NexusFile 색상표 (*.col)", "NexusFile color map (*.col)");
        let json = self.catalog("NDR.UI_SETTINGS_COLOR_FILTER_JSON", "NDR 색상표 (*.json)", "NDR color map (*.json)");
        let all = self.catalog("NDR.UI_SETTINGS_COLOR_FILTER_ALL", "모든 파일 (*.*)", "All files (*.*)");
        let filters = [(col.as_str(), "*.col"), (json.as_str(), "*.json"), (all.as_str(), "*.*")];
        let colors_dir = super::resource_dir().join("Colors");
        let Some(path) = (self.open_dialog)("", Some(colors_dir.as_path()).filter(|d| d.is_dir()), "", &filters) else { return };
        let result: Result<(), String> = (|| {
            let Some(form) = self.settings_form() else { return Ok(()) };
            let colors: Vec<(String, String)> = if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("col")) {
                let map = ndr::styles::ColorMap::load(&path)?;
                let hex = |c: &[u8; 4]| format!("{:02X}{:02X}{:02X}", c[0], c[1], c[2]);
                let elements: Map<String, Value> = map.elements.iter().map(|(k, c)| (k.clone(), Value::String(hex(c)))).collect();
                let used = !elements.is_empty();
                form.draft.values.insert("NexusFileColorMapValues".into(), Value::Object(elements));
                form.draft.set_flag("UseNexusFileColorMap", used);
                if let Some(Row::Check { value, .. }) = form.row_mut("UseNexusFileColorMap") {
                    *value = used;
                }
                map.extensions.iter().map(|(k, c)| (k.clone(), format!("#{}", hex(c)))).collect()
            } else {
                let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                let parsed: Map<String, Value> = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?;
                form.draft.values.insert("NexusFileColorMapValues".into(), Value::Object(Map::new()));
                form.draft.set_flag("UseNexusFileColorMap", false);
                if let Some(Row::Check { value, .. }) = form.row_mut("UseNexusFileColorMap") {
                    *value = false;
                }
                parsed.into_iter().map(|(k, v)| (k, v.as_str().unwrap_or("").to_owned())).collect()
            };
            let text = colors.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ");
            parse_extension_colors(&text)?;
            if let Some(Row::Text { value, .. }) = form.row_mut("ExtensionColors") {
                *value = text;
            }
            Ok(())
        })();
        if let Err(error) = result {
            let title = format!("NDR {}", self.language_pack.localized("NDR.UI_SETTINGS_CAPTION", "환경 설정", "Settings"));
            let text = self.catalog("NDR.UI_SETTINGS_COLOR_IMPORT_ERROR", "색상표를 읽을 수 없습니다: {0}", "The color map could not be read: {0}").replace("{0}", &error);
            self.system_box(&title, &text, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
        }
    }

    /// C# ExportExtensionColors.
    fn export_extension_colors(&mut self) {
        let title = format!("NDR {}", self.language_pack.localized("NDR.UI_SETTINGS_CAPTION", "환경 설정", "Settings"));
        let fail = |app: &mut App, error: String| {
            let text = app.catalog("NDR.UI_SETTINGS_COLOR_EXPORT_ERROR", "색상표를 내보낼 수 없습니다: {0}", "The color map could not be exported: {0}").replace("{0}", &error);
            app.system_box(&title, &text, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
        };
        let Some(form) = self.settings_form() else { return };
        let text = match form.tabs.iter().flatten().find_map(|r| match r {
            Row::Text { key, value, .. } if key == "ExtensionColors" => Some(value.clone()),
            _ => None,
        }) {
            Some(text) => text,
            None => String::new(),
        };
        let colors = match parse_extension_colors(&text) {
            Ok(colors) => colors,
            Err(error) => return fail(self, error),
        };
        let elements:Map<String,Value>=ndr::styles::DEFAULT_ELEMENTS.iter().enumerate()
            .filter_map(|(i,(key,_))|basic_color(&form.draft,i).map(|color|((*key).to_owned(),json!(color))))
            .collect();
        let col = self.catalog("NDR.UI_SETTINGS_COLOR_FILTER_COL", "NexusFile 색상표 (*.col)", "NexusFile color map (*.col)");
        let json = self.catalog("NDR.UI_SETTINGS_COLOR_FILTER_JSON", "NDR 색상표 (*.json)", "NDR color map (*.json)");
        let filters = [(col.as_str(), "*.col"), (json.as_str(), "*.json")];
        let colors_dir = super::resource_dir().join("Colors");
        // Original btnSaveColorMapClick (0x44fd68): SaveDialog (DefaultExt col, ofOverwritePrompt) with InitialDir = <program folder>\colors.
        let Some(path) = (self.save_dialog)("", Some(colors_dir.as_path()).filter(|d| d.is_dir()), "NDR-extension-colors.col", &filters, "col", true) else { return };
        let body = if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("col")) {
            let mut map = ndr::styles::ColorMap::default();
            for (key, value) in &elements {
                if let Some(color) = value.as_str().and_then(ndr::styles::parse_color) {
                    map.elements.insert(key.to_ascii_uppercase(), color);
                }
            }
            for (extension, color) in &colors {
                if let Some(color) = ndr::styles::parse_color(color) {
                    map.extensions.insert(extension.clone(), color);
                }
            }
            // Original SaveToFile 0x7d4194 writes the color map as Unicode (UTF-16 LE with a BOM). Previously UTF-8 was written.
            let text = map.serialize();
            let mut bytes = vec![0xFF, 0xFE];
            bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
            bytes
        } else {
            serde_json::to_string_pretty(&Value::Object(colors.into_iter().map(|(k, v)| (k, Value::String(v))).collect())).unwrap_or_default().into_bytes()
        };
        if let Err(error) = std::fs::write(&path, body) {
            fail(self, error.to_string());
        }
    }
}


#[cfg(test)]
mod delete_button_tests {
    use super::*;

    /// Original chkShowDeleteButtonClick (0x450b54) and cbDefDelBtnChange (0x450b14).
    #[test]
    fn hiding_the_delete_button_moves_the_default_to_yes() {
        let choices: Vec<(String, String)> = ["0", "1", "2"].iter().map(|v| (v.to_string(), v.to_string())).collect();
        let rows = |shown: bool, selected: usize| vec![
            Row::Check { key: "ShowDeleteButton".into(), label: String::new(), value: shown },
            Row::Combo { key: "DefaultDeleteButton".into(), label: String::new(), choices: choices.clone(), selected: Some(selected) },
        ];
        for (shown, selected, expected) in [(false, 0, 1), (false, 2, 2), (true, 0, 0)] {
            let mut rows = rows(shown, selected);
            delete_button_rule(&mut rows);
            assert_eq!(delete_button_state(&rows), (shown, Some(expected)), "shown {shown}, selected {selected}");
        }
    }
}
