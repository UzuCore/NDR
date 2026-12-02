//! Checks C# SettingsWindow (Commit rules, extension color import/export) and FunctionKeyEditorWindow/FunctionKeyEditWindow in the Rust UI.
//! Korean and English only. Only an isolated profile and isolated folders are used; file dialogs are fakes.
use super::original_dialogs::{DialogKind, DialogResult};
use super::settings_window::{Row, SettingsAction};
use super::*;
use std::{cell::RefCell, fs};

thread_local! {
    static PICK: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    static COLOR: RefCell<Option<u32>> = const { RefCell::new(None) };
}
fn pick_color(_: u32) -> Option<u32> {
    COLOR.with(|c| *c.borrow())
}
fn open_pick(_: &str, _: Option<&Path>, _: &str, _: &[(&str, &str)]) -> Option<PathBuf> {
    PICK.with(|p| p.borrow().clone())
}
fn save_pick(
    _: &str,
    _: Option<&Path>,
    _: &str,
    _: &[(&str, &str)],
    _: &str,
    _: bool,
) -> Option<PathBuf> {
    PICK.with(|p| p.borrow().clone())
}

fn fixture(label: &str, language: &str) -> (PathBuf, egui::Context, App) {
    let root = std::env::temp_dir().join(format!(
        "ndr-settings-{}-{}-{label}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("left")).unwrap();
    fs::create_dir_all(root.join("right")).unwrap();
    let ctx = egui::Context::default();
    let options = Options {
        profile: Some(root.join("profile")),
        left: Some(root.join("left")),
        right: Some(root.join("right")),
        language: Some(language.into()),
        ..Default::default()
    };
    let mut app = App::from_context(&ctx, options);
    app.open_dialog = open_pick;
    app.save_dialog = save_pick;
    app.folder_picker = |_, _| None;
    (root, ctx, app)
}
fn set_text(app: &mut App, key: &str, text: &str) {
    match app.settings_form().unwrap().row_mut(key) {
        Some(Row::Text { value, .. } | Row::Folder { value, .. } | Row::Program { value, .. }) => {
            *value = text.into()
        }
        other => panic!("{key}: {other:?}"),
    }
}
fn set_combo(app: &mut App, key: &str, wanted: &str) {
    match app.settings_form().unwrap().row_mut(key) {
        Some(Row::Combo {
            choices, selected, ..
        }) => *selected = choices.iter().position(|(v, _)| v == wanted),
        other => panic!("{key}: {other:?}"),
    }
}
fn text_of(app: &mut App, key: &str) -> String {
    match app.settings_form().unwrap().row_mut(key) {
        Some(Row::Text { value, .. }) => value.clone(),
        other => panic!("{key}: {other:?}"),
    }
}

#[test]
fn extension_colors_follow_the_original_color_page() {
    let (root, ctx, mut app) = fixture("colors", "en");
    app.color_picker = pick_color;
    app.dispatch("options", &ctx);
    set_text(
        &mut app,
        "ExtensionColors",
        ".txt=#FF0000; .doc=#FF0000; .zip=#00FF00",
    );
    let groups =
        |app: &mut App| super::settings_window::color_groups(&text_of(app, "ExtensionColors"));
    let row = |color: &str, names: &[&str]| {
        (
            color.to_owned(),
            names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>(),
        )
    };
    // Original lbExtColor: extensions of the same color on one row ("TXT;DOC").
    assert_eq!(
        groups(&mut app),
        vec![row("#FF0000", &["TXT", "DOC"]), row("#00FF00", &["ZIP"])]
    );
    // Add (0x44f360): PREF_TITLE_ADDEXTS -> choose color -> for a color already in use PREF_SETCOLOR / PREF_COLOREXISTS; yes merges them.
    COLOR.with(|c| *c.borrow_mut() = Some(0x0000FF));
    app.settings_action(SettingsAction::AddColor, &ctx);
    assert_eq!(
        app.original_dialogs.last().unwrap().title,
        app.language_pack.text("RES.PREF_TITLE_ADDEXTS", "?")
    );
    app.answer_dialog(DialogResult::Text(Some("log;.ini".into())), &ctx);
    let question = app
        .msgboxes
        .first()
        .map(|m| (m.title.clone(), m.text.clone()))
        .expect("the merge question");
    assert_eq!(
        question,
        (
            app.language_pack.text("RES.PREF_SETCOLOR", "?"),
            app.language_pack.text("RES.PREF_COLOREXISTS", "?")
        )
    );
    app.answer_message_box(ndr::msgbox::IDYES, &ctx);
    assert_eq!(
        groups(&mut app)[0],
        row("#FF0000", &["TXT", "DOC", "LOG", "INI"])
    );
    // Edit (0x44f7c0): PREF_TITLE_EDITEXTS removes the old extensions and adds the new ones with the same color.
    app.settings_form().unwrap().color_selected = Some(1);
    app.settings_action(SettingsAction::EditColor, &ctx);
    assert_eq!(
        app.original_dialogs.last().unwrap().title,
        app.language_pack.text("RES.PREF_TITLE_EDITEXTS", "?")
    );
    app.answer_dialog(DialogResult::Text(Some("ZIP;7Z".into())), &ctx);
    assert_eq!(groups(&mut app)[1], row("#00FF00", &["ZIP", "7Z"]));
    // Double click (0x44ef68): an unused color changes without asking.
    COLOR.with(|c| *c.borrow_mut() = Some(0xFF0000));
    app.settings_form().unwrap().color_selected = Some(1);
    app.settings_action(SettingsAction::ChangeColor, &ctx);
    assert!(app.msgboxes.is_empty());
    assert_eq!(groups(&mut app)[1], row("#0000FF", &["ZIP", "7Z"]));
    // Delete (0x44fb98): removes all extensions of that row without asking. OK saves to ExtensionColors.
    app.settings_form().unwrap().color_selected = Some(0);
    app.settings_action(SettingsAction::DeleteColor, &ctx);
    assert_eq!(groups(&mut app), vec![row("#0000FF", &["ZIP", "7Z"])]);
    draw_settings(&mut app, &ctx);
    // Base colors (lbBasicColor 0x44ed5c): row 1 = file list background (NXBACK), row 17 = folder tree background (NXTBACK). Rows 0, 15, 16 have no color.
    assert_eq!(
        [0, 1, 14, 15, 16, 17, 22].map(super::settings_window::basic_color_index),
        [None, Some(0), Some(13), None, None, Some(14), Some(19)]
    );
    COLOR.with(|c| *c.borrow_mut() = Some(0x00336699));
    app.settings_action(SettingsAction::ChangeBasicColor(14), &ctx);
    assert_eq!(
        super::settings_window::basic_color(&app.settings_form().unwrap().draft, 14).as_deref(),
        Some("996633")
    );
    assert!(
        app.settings_form()
            .unwrap()
            .draft
            .flag("UseNexusFileColorMap", false)
    );
    app.settings_action(SettingsAction::Ok, &ctx);
    assert_eq!(
        app.settings.values["NexusFileColorMapValues"]["NXTBACK"].as_str(),
        Some("996633")
    );
    let saved = app
        .settings
        .values
        .get("ExtensionColors")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    assert_eq!(saved.get(".zip").and_then(|v| v.as_str()), Some("#0000FF"));
    assert_eq!(saved.get(".7z").and_then(|v| v.as_str()), Some("#0000FF"));
    assert!(!saved.contains_key(".txt"));
    fs::remove_dir_all(root).unwrap();
}
fn draw_settings(app: &mut App, ctx: &egui::Context) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 850.0),
        )),
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let form = app.settings_form().unwrap();
            form.tab = 2;
            let _ = super::settings_window::settings_ui(ui, form, false, false);
        });
    });
}

#[test]
fn retired_privileged_index_setting_migrates_without_touching_other_values() {
    let (root, ctx, mut app) = fixture("retired-ntfs-option", "ko");
    let key = "UseNtfsMftFolderIndex";
    assert!(!app.settings.values.contains_key(key));
    let mut old = app.settings.clone();
    old.values.insert(key.into(), serde_json::json!(true));
    old.values
        .insert("FutureSetting".into(), serde_json::json!({"keep":true}));
    let saved = root.join("old-profile.json");
    fs::write(&saved, serde_json::to_vec(&old.values).unwrap()).unwrap();
    let loaded = ndr::settings::Settings::load(&saved).unwrap();
    assert!(!loaded.values.contains_key(key));
    assert_eq!(
        loaded.values.get("FutureSetting"),
        old.values.get("FutureSetting")
    );
    loaded.save(&saved).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&saved).unwrap()).unwrap();
    assert!(json.get(key).is_none());
    assert_eq!(json["FutureSetting"], old.values["FutureSetting"]);
    app.settings = loaded;
    app.dispatch("options", &ctx);
    assert!(app.settings_form().unwrap().row_mut(key).is_none());
    drop(app);
    let _ = fs::remove_dir_all(root);
}
#[test]
fn encrypted_folder_options_persist_with_required_password_reauthentication() {
    let (root, ctx, mut app) = fixture("vault-options", "ko");
    assert_eq!(
        ndr::vault::SessionPolicy::from_settings(&app.settings),
        ndr::vault::SessionPolicy::Elapsed(Duration::from_secs(600))
    );
    app.dispatch("options", &ctx);
    assert!(matches!(
        app.settings_form().unwrap().row_mut("VaultLockOnMinimize"),
        Some(Row::Check { value: false, .. })
    ));
    assert!(
        matches!(app.settings_form().unwrap().row_mut("VaultSessionMinutes"), Some(Row::Text { value, .. }) if value == "10")
    );
    assert!(
        matches!(app.settings_form().unwrap().row_mut("VaultSessionPolicy"), Some(Row::Combo { choices, .. }) if choices.len() == 2)
    );
    set_combo(&mut app, "VaultSessionPolicy", "elapsed");
    set_text(&mut app, "VaultSessionMinutes", "30");
    app.settings_action(SettingsAction::Ok, &ctx);
    assert_eq!(app.settings.text("VaultSessionPolicy", ""), "elapsed");
    assert_eq!(
        app.settings.values.get("VaultSessionMinutes"),
        Some(&serde_json::json!(30))
    );
    assert_eq!(
        ndr::vault::SessionPolicy::from_settings(&app.settings),
        ndr::vault::SessionPolicy::Elapsed(Duration::from_secs(1800))
    );
    assert!(!app.settings.flag("VaultLockOnMinimize", false));
    app.dispatch("options", &ctx);
    set_combo(&mut app, "VaultSessionPolicy", "exit");
    app.settings_action(SettingsAction::Ok, &ctx);
    assert_eq!(
        ndr::vault::SessionPolicy::from_settings(&app.settings),
        ndr::vault::SessionPolicy::UntilExit
    );
    drop(app);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn settings_window_commits_like_csharp() {
    let (root, ctx, mut app) = fixture("ko", "ko");
    app.dispatch("options", &ctx);
    assert_eq!(
        app.original_dialogs.last().unwrap().title,
        "NDR 설정",
        "[formPreferences] Form.Caption"
    );
    // Original btnApply: applying keeps the window open.
    app.settings_action(SettingsAction::Apply, &ctx);
    assert!(app.settings_form().is_some());
    // Original btnListFont (change font): the name and size chosen in the font box go to the row, the style (TFontStyles byte) to ListFontStyle.
    // The list's stored layout is 16 pixels (12pt); both the summary and the picker now show points.
    app.font_picker = |name, size, style| {
        assert_eq!(
            (name, size, style),
            ("Segoe UI", 12.0, 0),
            "the current font goes in as points"
        );
        Some(("Tahoma".into(), 12.0, 3))
    };
    app.settings_action(SettingsAction::ChooseFont(false), &ctx);
    assert_eq!(
        (
            text_of(&mut app, "ListFont"),
            text_of(&mut app, "ListFontSize")
        ),
        ("Tahoma".to_owned(), "12".to_owned()),
        "the summary matches the picker in points"
    );
    assert_eq!(
        app.settings_form()
            .unwrap()
            .draft
            .values
            .get("ListFontStyle"),
        Some(&serde_json::json!(3))
    );
    app.font_picker = |_, size, style| {
        assert_eq!(
            (size, style),
            (9.0, 0),
            "the folder tree size stays in points"
        );
        Some(("Gulim".into(), 9.0, 4))
    };
    app.settings_action(SettingsAction::ChooseFont(true), &ctx);
    assert_eq!(
        (
            text_of(&mut app, "FolderTreeFont"),
            text_of(&mut app, "FolderTreeFontSize")
        ),
        ("Gulim".to_owned(), "9".to_owned())
    );
    app.font_picker = |name, size, style| {
        assert_eq!(
            (name, size, style),
            ("Tahoma", 12.0, 3),
            "the chosen font comes back in"
        );
        None
    };
    app.settings_action(SettingsAction::ChooseFont(false), &ctx);
    {
        let form = app.settings_form().unwrap();
        // Original TfPreferences pages (file list ... other) + the "NDR" page for rows only in the C# version.
        assert_eq!(
            form.tab_titles,
            [
                "파일 목록",
                "폴더 트리",
                "색상",
                "동작",
                "외부 프로그램",
                "경로",
                "기능키",
                "기타",
                "실험실"
            ]
        );
        assert_eq!(form.tabs.len(), 9);
        assert!(
            matches!(&form.tabs[0][1], Row::Text { key, label, .. } if key == "ListFont" && label == "목록 글꼴")
        );
        assert!(
            matches!(&form.tabs[3][0], Row::Check { key, label, .. } if key == "SelectFolders" && label == "모두 선택할 때 폴더 포함")
        );
        assert!(
            form.tabs[2]
                .iter()
                .any(|row| matches!(row, Row::ColorButtons))
        );
        assert!(
            form.tabs[6]
                .iter()
                .any(|row| matches!(row, Row::FunctionKeys))
        );
        assert!(
            form.row_mut("DualPaneMode").is_none(),
            "the View menu owns this setting"
        );
        assert!(
            form.tabs[8]
                .iter()
                .any(|r| matches!(r, Row::Check{key,..} if key=="ShowCompletionToast"))
        );
        // Original ComboBox text (values unchanged): cbSort1.
        assert!(form.tabs[0].iter().any(|row| matches!(row, Row::Combo { key, choices, .. } if key == "LeftSortMode" && choices[1] == ("Name".to_owned(), "이름".to_owned()))));
        // Original cbColumn1: "자동;1열;...;6열", and the NDR-only 7-19 columns use the same form.
        assert!(form.tabs[0].iter().any(|row| matches!(row, Row::Combo { key, choices, .. } if key == "LeftColumnCount"
            && choices[0] == ("Auto".to_owned(), "자동".to_owned()) && choices[6] == ("6".to_owned(), "6열".to_owned()) && choices[19] == ("19".to_owned(), "19열".to_owned()))));
        // Every row appears exactly once.
        let mut keys: Vec<String> = form
            .tabs
            .iter()
            .flatten()
            .filter_map(|row| match row {
                Row::Check { key, .. }
                | Row::Text { key, .. }
                | Row::Folder { key, .. }
                | Row::Program { key, .. }
                | Row::Combo { key, .. }
                | Row::Slider { key, .. } => Some(key.clone()),
                _ => None,
            })
            .collect();
        let count = keys.len();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), count, "no duplicated rows");
    }
    // Activation hotkey: one English letter or digit only.
    set_text(&mut app, "ExplorerShortcutKey", "ab");
    app.settings_action(SettingsAction::Ok, &ctx);
    assert_eq!(
        app.msgboxes
            .first()
            .map(|m| (m.title.clone(), m.text.clone())),
        Some((
            "환경 설정".to_owned(),
            "활성화 단축키에는 영문자 또는 숫자 한 글자만 입력하세요.".to_owned()
        ))
    );
    app.answer_message_box(1, &ctx);
    assert!(
        app.settings_form().is_some(),
        "an invalid value keeps the window open"
    );
    set_text(&mut app, "ExplorerShortcutKey", "w");
    // Range and conversion rules.
    set_text(&mut app, "ListLineSpace", "99");
    set_text(&mut app, "MaxRecentFileCount", "5000");
    // Original chkScrollStep1: turning "scroll by page" off gives 1 (by line), on gives 2.
    let scroll_label = app
        .language_pack
        .text("formPreferences.Caption.chkScrollStep1", "?");
    match app.settings_form().unwrap().row_mut("LeftScrollStep") {
        Some(Row::Check { value, label, .. }) => {
            assert!(*value, "the original default 2 (page) shows checked");
            assert_eq!(*label, scroll_label);
            *value = false;
        }
        other => panic!("LeftScrollStep: {other:?}"),
    }
    set_text(&mut app, "FolderTreeDepth", "abc");
    set_text(&mut app, "ExtensionColors", "zip=#abcdef; *.TXT=#112233");
    set_text(&mut app, "SpecialFolder:Music", "D:\\Music");
    // There is no external archiver row (user request).
    assert!(
        app.settings_form()
            .unwrap()
            .row_mut("Archive:zip")
            .is_none()
            && app
                .settings_form()
                .unwrap()
                .row_mut("UseExternalArchivePrograms")
                .is_none()
    );
    // There is no Disk Cleanup field either (Disk Cleanup was removed per user request).
    assert!(
        app.settings_form()
            .unwrap()
            .row_mut("CleanupLocations")
            .is_none()
            && app
                .settings_form()
                .unwrap()
                .row_mut("UserDefinedCleanupExtensions")
                .is_none()
    );
    set_text(&mut app, "WF0", "  C:\\work  ");
    set_combo(&mut app, "LeftColumnCount", "3");
    set_combo(&mut app, "EscapeKeyAction", "3");
    set_combo(&mut app, "PathClickMode", "1");
    let depth_before = app.settings.values.get("FolderTreeDepth").cloned();
    app.settings_action(SettingsAction::Ok, &ctx);
    assert!(app.original_dialogs.is_empty(), "OK closes the window");
    let s = &app.settings;
    assert_eq!(s.text("ExplorerShortcutKey", ""), "W");
    assert_eq!(
        (
            s.values["ListLineSpace"].as_i64(),
            s.values["MaxRecentFileCount"].as_i64(),
            s.values["LeftScrollStep"].as_i64()
        ),
        (Some(32), Some(1000), Some(1))
    );
    assert_eq!(
        s.values.get("FolderTreeDepth").cloned(),
        depth_before,
        "an unparsable number keeps the old value"
    );
    assert_eq!(
        s.values["ExtensionColors"],
        serde_json::json!({".zip": "#ABCDEF", ".txt": "#112233"})
    );
    assert_eq!(s.values["SpecialFolderPaths"]["Music"], "D:\\Music");
    assert_eq!(s.strings("WorkingFolders")[0], "C:\\work");
    assert_eq!(
        (
            s.values["LeftColumnCount"].as_i64(),
            s.values["EscapeKeyAction"].as_i64(),
            s.values["PathClickMode"].as_i64()
        ),
        (Some(3), Some(3), Some(1))
    );
    assert_eq!(s.values["NavigateOnPathClick"], true);
    // An invalid extension color shows a warning box; cancel changes nothing.
    app.dispatch("options", &ctx);
    set_text(&mut app, "ExtensionColors", "zip=red");
    app.settings_action(SettingsAction::Ok, &ctx);
    assert_eq!(
        app.msgboxes.first().map(|m| m.text.clone()),
        Some("확장자 색상 규칙은 .확장자=#RRGGBB 형식이어야 합니다: zip=red".to_owned())
    );
    app.answer_message_box(1, &ctx);
    set_combo(&mut app, "EscapeKeyAction", "Disabled");
    app.settings_action(SettingsAction::Cancel, &ctx);
    assert_eq!(
        app.settings.values["EscapeKeyAction"].as_i64(),
        Some(3),
        "Cancel keeps the settings"
    );
    // Import a color table (.json) and export it (.col).
    app.dispatch("options", &ctx);
    let json = root.join("colors.json");
    fs::write(&json, r##"{".log": "#00FF00"}"##).unwrap();
    PICK.with(|p| *p.borrow_mut() = Some(json));
    app.settings_action(SettingsAction::ImportColors, &ctx);
    assert_eq!(text_of(&mut app, "ExtensionColors"), ".log=#00FF00");
    let col = root.join("out.col");
    PICK.with(|p| *p.borrow_mut() = Some(col.clone()));
    app.settings_action(SettingsAction::ExportColors, &ctx);
    let bytes = fs::read(&col).unwrap();
    assert!(
        bytes.starts_with(&[0xFF, 0xFE]),
        "Unicode with a BOM like the original SaveToFile"
    );
    let units: Vec<u16> = bytes[2..]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let written = String::from_utf16(&units).unwrap();
    assert!(
        written.starts_with("[NEXUSFILECOLOR5]\r\nNXBACK=")
            && written.contains("[Ext]\r\nLOG=00FF00"),
        "{written}"
    );
    app.settings_action(SettingsAction::Cancel, &ctx);
    fs::remove_dir_all(root).unwrap();
}

/// Original ParameterClick (0x41fed0): inserts the item text up to its first ")" at the cursor and moves the cursor after it.
#[test]
fn function_key_parameter_menu_inserts_macros_like_the_original() {
    use super::function_key_editor::{PARAMETER_MENU, insert_parameter};
    assert_eq!(PARAMETER_MENU.len(), 18);
    let mut text = String::from("/a 끝");
    let caret = insert_parameter(&mut text, 3, PARAMETER_MENU[0]);
    assert_eq!((text.as_str(), caret), ("/a $(SELECTED)끝", 14));
    let caret = insert_parameter(&mut text, caret, PARAMETER_MENU[4]);
    assert_eq!((text.as_str(), caret), ("/a $(SELECTED)$(PATH1)끝", 22));
    let caret = insert_parameter(&mut text, 999, PARAMETER_MENU[15]);
    assert_eq!(
        (text.as_str(), caret),
        ("/a $(SELECTED)$(PATH1)끝$(EXTENSION)", 35)
    );
}

#[test]
fn function_key_editor_follows_csharp_in_english() {
    let (root, ctx, mut app) = fixture("en", "en");
    app.settings.values.insert(
        "FunctionKeys".into(),
        serde_json::json!({"F5": "#Refresh", "F9": "notepad.exe", "^F3": "calc.exe"}),
    );
    app.dispatch("options", &ctx);
    {
        // Original tsFunctionKey lvFunctionKey: the list inside the preferences window.
        let editor = &mut app.settings_form().unwrap().function_keys;
        assert_eq!(
            editor.row(3),
            [
                "F5".to_owned(),
                "F5".to_owned(),
                "Internal".to_owned(),
                "#Refresh".to_owned(),
                String::new()
            ],
            "legacy FunctionKeys are read"
        );
        assert_eq!(
            editor.row(0)[..4],
            [
                "F2".to_owned(),
                String::new(),
                "Default".to_owned(),
                "#Rename".to_owned()
            ],
            "an unassigned F2-F8 shows the original default command"
        );
        // Original list: F2-F8, then ^F1-^F11 (Ctrl+F1-F11). F9 (C# only) is not listed but kept.
        assert_eq!(editor.bindings.len(), 18);
        assert_eq!(editor.row(7)[0], "^F1");
        assert_eq!(
            editor.row(9)[..4],
            [
                "^F3".to_owned(),
                "^F3".to_owned(),
                "User command".to_owned(),
                "calc.exe".to_owned()
            ]
        );
        assert_eq!(editor.row(17)[0], "^F11");
        editor.grid.click(0, egui::Modifiers::NONE, false);
    }
    // Edit F2: user command. Original btnOkClick silently uses the command file name (without extension) when the name is empty.
    app.settings_action(SettingsAction::EditFunctionKey, &ctx);
    assert_eq!(
        app.original_dialogs.last().unwrap().title,
        "Assign a function key — F2"
    );
    if let Some(DialogKind::FunctionKeyEdit(edit)) =
        app.original_dialogs.last_mut().map(|d| &mut d.kind)
    {
        assert_eq!(edit.name, "F2");
        edit.set_internal(true);
        assert!(
            edit.name.is_empty() && edit.command.is_empty(),
            "rbCommandTypeClick clears the fields"
        );
        edit.set_internal(false);
        (edit.name, edit.command, edit.parameters) =
            ("  ".into(), r"C:\Tools\Notes.exe".into(), " %P ".into());
        assert_eq!(edit.result().unwrap().name, "Notes");
    }
    assert!(app.msgboxes.is_empty());
    // Original cbCommandChange (0x41fc30): for a user command, text typed in the command field goes into the name field as is.
    {
        let mut form =
            super::function_key_editor::FunctionKeyEditForm::new("F9", &Default::default(), false);
        form.internal = false;
        let id = egui::Id::new("ndr-function-key-command");
        let run = |events: Vec<egui::Event>,
                   form: &mut super::function_key_editor::FunctionKeyEditForm| {
            let input = egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    super::function_key_editor::function_key_edit_ui(
                        ui,
                        form,
                        &app.language_pack,
                        false,
                    )
                });
            });
        };
        run(vec![], &mut form);
        ctx.memory_mut(|m| m.request_focus(id));
        run(vec![], &mut form);
        run(vec![egui::Event::Text("calc.exe".into())], &mut form);
        assert_eq!(
            (form.command.as_str(), form.name.as_str()),
            ("calc.exe", "calc.exe")
        );
    }
    if let Some(DialogKind::FunctionKeyEdit(edit)) =
        app.original_dialogs.last_mut().map(|d| &mut d.kind)
    {
        (edit.name, edit.internal, edit.command, edit.parameters) = (
            " Notes ".into(),
            false,
            " notepad.exe ".into(),
            " %P ".into(),
        );
    }
    app.function_key_edit_done(true, &ctx);
    // After resetting F5, OK -> FunctionKeyBindings of the settings copy; the old F1-F12 are removed.
    app.settings_form()
        .unwrap()
        .function_keys
        .grid
        .click(3, egui::Modifiers::NONE, false);
    app.settings_action(SettingsAction::ResetFunctionKey, &ctx);
    app.settings_action(SettingsAction::Ok, &ctx);
    assert_eq!(
        app.settings.values["FunctionKeyBindings"],
        serde_json::json!({
            "F2": {"Name": "Notes", "Command": "notepad.exe", "Parameters": "%P", "IsInternalCommand": false},
            "F9": {"Name": "F9", "Command": "notepad.exe", "Parameters": "", "IsInternalCommand": false},
            "^F3": {"Name": "^F3", "Command": "calc.exe", "Parameters": "", "IsInternalCommand": false}
        })
    );
    assert_eq!(app.settings.values["FunctionKeys"], serde_json::json!({}));
    fs::remove_dir_all(root).unwrap();
}

/// Original tsFunctionKey lvFunctionKey OnKeyDown: Enter = edit (not OK), Delete = delete.
#[test]
fn function_key_tab_keys_follow_the_original_list() {
    let (root, ctx, mut app) = fixture("ko", "ko");
    app.dispatch("options", &ctx);
    let mut actions = Vec::new();
    for (enter, delete) in [(true, false), (false, true)] {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 850.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let form = app.settings_form().unwrap();
                form.tab = 6;
                actions.push(super::settings_window::settings_ui(ui, form, enter, delete));
            });
        });
    }
    assert_eq!(
        actions,
        [
            Some(SettingsAction::EditFunctionKey),
            Some(SettingsAction::ResetFunctionKey)
        ]
    );
    fs::remove_dir_all(root).unwrap();
}

thread_local! {
    static CARET_RUNS: std::cell::RefCell<Vec<(PathBuf, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}
fn record_caret_run(path: &Path, arguments: &str, _: &Path) -> Result<(), String> {
    CARET_RUNS.with(|r| {
        r.borrow_mut()
            .push((path.to_path_buf(), arguments.to_owned()))
    });
    Ok(())
}

/// Original [FuncKey] "^F1"-"^F11" ("^F%d" of the TfPreferences list 0x44cd58): Ctrl+F3 runs the "^F3" assignment. F3 alone does not.
#[test]
fn ctrl_function_keys_run_the_original_caret_bindings() {
    let (root, ctx, mut app) = fixture("ctrl-f", "ko");
    app.shell_runner = record_caret_run;
    app.settings.values.insert(
        "FunctionKeys".into(),
        serde_json::json!({"^F3": "calc.exe"}),
    );
    let ctrl = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    assert!(app.shortcut_key(egui::Key::F3, ctrl, &ctx));
    assert_eq!(
        CARET_RUNS.with(|r| r.borrow().clone()),
        vec![(PathBuf::from("calc.exe"), String::new())]
    );
    CARET_RUNS.with(|r| r.borrow_mut().clear());
    let _ = app.shortcut_key(egui::Key::F3, egui::Modifiers::NONE, &ctx);
    assert!(
        CARET_RUNS.with(|r| r.borrow().is_empty()),
        "plain F3 keeps its own meaning"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn list_font_size_only_sizes_the_file_list_like_csharp() {
    let (root, ctx, mut app) = fixture("list-font-size", "en");
    // C# version grid.FontSize = ListFontSize: lists only. Other text such as menus and windows stays at 12 px.
    app.settings
        .values
        .insert("ListFontSize".into(), serde_json::json!(20));
    app.apply_preferences(&ctx);
    assert_eq!(app.list_font_size, 20.0);
    let body = ctx.style().text_styles[&egui::TextStyle::Body].size;
    assert_eq!(body, super::BASE_TEXT_SIZE);
    app.settings
        .values
        .insert("ListFontSize".into(), serde_json::json!(99));
    app.apply_preferences(&ctx);
    assert_eq!(app.list_font_size, 40.0);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn font_settings_roundtrip_points_apply_cancel_restart_and_independent_tree() {
    let (root, ctx, mut app) = fixture("font-roundtrip", "ko");
    app.apply_preferences(&ctx);
    assert_eq!(app.list_font_size, 16.0);
    assert_eq!(app.tree_font_size, 12.0);
    app.dispatch("options", &ctx);
    assert_eq!(text_of(&mut app, "ListFontSize"), "12");
    app.font_picker = |name, size, style| {
        assert_eq!((name, size, style), ("Segoe UI", 12.0, 0));
        Some(("Tahoma".into(), 9.0, 7))
    };
    app.settings_action(SettingsAction::ChooseFont(false), &ctx);
    assert_eq!(text_of(&mut app, "ListFontSize"), "9");
    assert_eq!(
        app.list_font_size, 16.0,
        "draft must not affect the live list"
    );
    app.settings_action(SettingsAction::Apply, &ctx);
    app.apply_preferences(&ctx);
    assert_eq!(app.list_font_size, 12.0);
    assert_eq!(app.list_font_style, 7);
    assert_eq!(app.tree_font_size, 12.0);
    assert_eq!(app.settings.values["ListFontSize"].as_f64(), Some(12.0));
    assert_eq!(text_of(&mut app, "ListFontSize"), "9");
    app.font_picker = |name, size, style| {
        assert_eq!((name, size, style), ("Tahoma", 9.0, 7));
        Some(("Tahoma".into(), 11.0, 7))
    };
    app.settings_action(SettingsAction::ChooseFont(false), &ctx);
    app.settings_action(SettingsAction::Apply, &ctx);
    app.apply_preferences(&ctx);
    assert_eq!(text_of(&mut app, "ListFontSize"), "11");
    assert!((app.list_font_size - 14.666667).abs() < 0.001);
    app.font_picker = |_, size, style| {
        assert_eq!((size, style), (11.0, 7));
        None
    };
    app.settings_action(SettingsAction::ChooseFont(false), &ctx);
    assert_eq!(text_of(&mut app, "ListFontSize"), "11");
    app.font_picker = |_, size, style| {
        assert_eq!((size, style), (9.0, 0));
        Some(("Gulim".into(), 18.0, 12))
    };
    app.settings_action(SettingsAction::ChooseFont(true), &ctx);
    app.settings_action(SettingsAction::Apply, &ctx);
    app.apply_preferences(&ctx);
    assert_eq!(app.tree_font_size, 24.0);
    assert_eq!(app.tree_font_style, 12);
    assert!((app.list_font_size - 14.666667).abs() < 0.001);
    assert_eq!(text_of(&mut app, "FolderTreeFontSize"), "18");
    assert_eq!(
        app.settings.values["FolderTreeFontSize"].as_f64(),
        Some(18.0)
    );
    app.font_picker = |_, _, _| Some(("Segoe UI".into(), 30.0, 0));
    app.settings_action(SettingsAction::ChooseFont(false), &ctx);
    app.settings_action(SettingsAction::Cancel, &ctx);
    app.apply_preferences(&ctx);
    assert_eq!(app.settings.text("ListFont", ""), "Tahoma");
    assert!((app.list_font_size - 14.666667).abs() < 0.001);
    let saved = ndr::settings::Settings::load(&root.join("profile/settings.json")).unwrap();
    assert_eq!(saved.text("FolderTreeFont", ""), "Gulim");
    assert_eq!(saved.values["FolderTreeFontSize"].as_f64(), Some(18.0));
    assert_eq!(
        ndr::settings::list_font_display_points(ndr::settings::list_font_pixels(&saved)),
        11.0
    );
    drop(app);
    let restarted = egui::Context::default();
    let mut app = App::from_context(
        &restarted,
        Options {
            profile: Some(root.join("profile")),
            language: Some("ko".into()),
            ..Default::default()
        },
    );
    app.apply_preferences(&restarted);
    assert!((app.list_font_size - 14.666667).abs() < 0.001);
    assert_eq!(app.tree_font_size, 24.0);
    assert_eq!((app.list_font_style, app.tree_font_style), (7, 12));
    app.dispatch("options", &restarted);
    assert_eq!(text_of(&mut app, "ListFontSize"), "11");
    assert_eq!(text_of(&mut app, "FolderTreeFontSize"), "18");
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn font_settings_all_sizes_preserve_units_and_legacy_appearance() {
    let (root, ctx, mut app) = fixture("font-size-range", "en");
    // Every tenth-point choice accepted by the native picker, including
    // former clamping failures (6-7pt tree, 25-30pt list).
    for step in 60..=300 {
        let points = step as f64 / 10.0;
        let text = points.to_string();
        app.dispatch("options", &ctx);
        set_text(&mut app, "ListFontSize", &text);
        set_text(&mut app, "FolderTreeFontSize", &text);
        let mut committed = app.settings_form().unwrap().commit().unwrap();
        committed.normalize();
        let pixels = ndr::settings::list_font_pixels(&committed);
        assert_eq!(
            ndr::settings::list_font_display_points(pixels),
            points,
            "{points}pt"
        );
        assert!((pixels - ndr::settings::font_layout_pixels(points)).abs() < 0.0001);
        assert_eq!(ndr::settings::tree_font_points(&committed), points);
        app.settings_action(SettingsAction::Cancel, &ctx);
    }
    for px in [8.0, 9.0, 13.0, 15.0, 16.0, 20.0, 32.0] {
        app.settings
            .values
            .insert("ListFontSize".into(), serde_json::json!(px));
        app.dispatch("options", &ctx);
        let saved = app.settings_form().unwrap().commit().unwrap();
        assert_eq!(
            saved.values["ListFontSize"].as_f64(),
            Some(px),
            "unchanged old profile"
        );
        app.settings_action(SettingsAction::Cancel, &ctx);
    }
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn font_settings_rendered_summary_shows_points_not_pixels() {
    let (root, ctx, mut app) = fixture("font-summary-render", "ko");
    app.apply_preferences(&ctx);
    app.dispatch("options", &ctx);
    app.font_picker = |_, _, _| Some(("A very long installed font family name".into(), 9.0, 3));
    app.settings_action(SettingsAction::ChooseFont(false), &ctx);
    app.font_picker = |_, _, _| Some(("Tahoma".into(), 18.0, 0));
    app.settings_action(SettingsAction::ChooseFont(true), &ctx);
    fn collect(shape: &egui::Shape, texts: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(t) => texts.push(t.galley.job.text.clone()),
            egui::Shape::Vec(v) => {
                for s in v {
                    collect(s, texts)
                }
            }
            _ => {}
        }
    }
    for (tab, size) in [(0, "9 pt"), (1, "18 pt")] {
        app.settings_form().unwrap().tab = tab;
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1600., 950.),
            )),
            ..Default::default()
        };
        let output = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                super::settings_window::settings_ui(ui, app.settings_form().unwrap(), false, false);
            });
        });
        let mut texts = Vec::new();
        for c in output.shapes {
            collect(&c.shape, &mut texts);
        }
        // The centered Fluent summary restores the original label-first layout.
        // Check the exact displayed point value independently of label order.
        assert!(
            texts.iter().any(|t| t.ends_with(&format!(" {size}"))),
            "{size}: {texts:?}"
        );
    }
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn font_settings_real_families_and_tree_render_metrics_are_independent() {
    let (root, ctx, mut app) = fixture("font-real-families", "ko");
    app.system.font_file = native::font_file;
    // Exercise an actual installed English face and a Korean family alias.
    app.settings.set_text("ListFont", "Tahoma");
    app.settings
        .values
        .insert("ListFontSize".into(), serde_json::json!(12.0));
    app.settings
        .values
        .insert("ListFontStyle".into(), serde_json::json!(1));
    let tree_family = if native::font_file("Malgun Gothic").is_some() {
        "맑은 고딕"
    } else {
        "Tahoma"
    };
    app.settings.set_text("FolderTreeFont", tree_family);
    app.settings
        .values
        .insert("FolderTreeFontSize".into(), serde_json::json!(24.0));
    app.settings
        .values
        .insert("FolderTreeFontStyle".into(), serde_json::json!(12));
    app.apply_preferences(&ctx);
    assert!(app.prepared_list_font.as_ref().unwrap().data.is_some());
    assert!(
        app.prepared_tree_font.as_ref().unwrap().data.is_some(),
        "localized installed family must resolve"
    );
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900., 700.),
        )),
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| {
        let list = egui::FontId::new(
            app.list_font_size,
            egui::FontFamily::Name(super::LIST_FONT_FAMILY.into()),
        );
        let tree = egui::FontId::new(
            app.tree_font_size,
            egui::FontFamily::Name(super::TREE_FONT_FAMILY.into()),
        );
        ctx.fonts_mut(|fonts| {
            assert!(fonts.row_height(&tree) > fonts.row_height(&list));
            let a = fonts.layout_no_wrap("Abc".into(), list, Color32::WHITE);
            let b = fonts.layout_no_wrap("Abc".into(), tree, Color32::WHITE);
            assert!(b.size().x > a.size().x && b.size().y > a.size().y);
        });
        assert_eq!(
            ctx.style().text_styles[&egui::TextStyle::Body].size,
            super::BASE_TEXT_SIZE
        );
        let form = super::folder_tree_dialog::FolderTreeForm::new(
            &app.settings,
            &app.profile,
            vec![],
            vec![],
        );
        assert_eq!(form.font_size, 32.0);
        assert_eq!(form.font_style, 12);
    });
    assert_eq!(app.list_font_size, 12.0);
    assert_eq!(app.tree_font_size, 32.0);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn title_bar_follows_skin_with_opposite_system_theme() {
    use windows_sys::Win32::{
        Foundation::{HWND, RECT},
        Graphics::{
            Dwm::DwmFlush,
            Gdi::{
                BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
                DIB_RGB_COLORS, DeleteDC, DeleteObject, GetPixel, HDC, SelectObject,
            },
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GetWindowRect, SW_SHOWNOACTIVATE, ShowWindow,
            WS_EX_NOACTIVATE, WS_OVERLAPPEDWINDOW,
        },
    };
    // Test-only: windows-sys exposes PrintWindow under the XPS feature; the app
    // otherwise needs no XPS APIs.
    #[link(name = "user32")]
    unsafe extern "system" {
        fn PrintWindow(hwnd: HWND, dc: HDC, flags: u32) -> i32;
    }
    struct TestWindow(HWND);
    impl Drop for TestWindow {
        fn drop(&mut self) {
            // SAFETY: the off-screen, test-owned window is destroyed by its creating thread.
            unsafe { DestroyWindow(self.0) };
        }
    }

    let class: Vec<_> = "STATIC\0".encode_utf16().collect();
    // SAFETY: CreateWindow uses a NUL-terminated system class and no optional pointers.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE,
            class.as_ptr(),
            std::ptr::null(),
            WS_OVERLAPPEDWINDOW,
            -30000,
            -30000,
            320,
            240,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    assert!(!hwnd.is_null(), "test window must exist");
    let hwnd = TestWindow(hwnd);
    let caption_color = || {
        use std::ptr::null_mut;
        // SAFETY: only bounded GDI calls against test-owned window and bitmap;
        // the original DC object is restored before releasing resources.
        unsafe {
            let mut rect = RECT::default();
            assert_ne!(GetWindowRect(hwnd.0, &mut rect), 0);
            let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = null_mut();
            let dc = CreateCompatibleDC(null_mut());
            assert!(!dc.is_null());
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            assert!(!bitmap.is_null());
            let previous = SelectObject(dc, bitmap);
            DwmFlush();
            let rendered = PrintWindow(hwnd.0, dc, 2); // PW_RENDERFULLCONTENT includes the DWM frame.
            let pixel = GetPixel(dc, width / 2, 18);
            SelectObject(dc, previous);
            DeleteObject(bitmap);
            DeleteDC(dc);
            assert_ne!(rendered, 0);
            pixel
        }
    };
    let dwm_colors_supported =
        native::set_window_caption_colors(hwnd.0 as isize, [18, 52, 86], [255; 3]);
    // SAFETY: the test owns the live off-screen window; this does not activate it.
    unsafe { ShowWindow(hwnd.0, SW_SHOWNOACTIVATE) };
    if dwm_colors_supported {
        assert_eq!(
            caption_color(),
            0x0056_3412,
            "capture must include the actual title bar"
        );
    }
    let (root, ctx, mut app) = fixture("title-bar-skin", "en");
    app.hwnd = hwnd.0 as isize;
    for (skin, expected, system, background, via_settings) in [
        (
            "Black",
            egui::Theme::Dark,
            egui::Theme::Light,
            0x002E_2C2B,
            false,
        ),
        (
            "Classic",
            egui::Theme::Light,
            egui::Theme::Dark,
            0x00ED_EBEB,
            true,
        ),
        (
            "Black",
            egui::Theme::Dark,
            egui::Theme::Light,
            0x002E_2C2B,
            false,
        ),
    ] {
        let input = egui::RawInput {
            system_theme: Some(system),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            app.preferences_dirty = false;
            if via_settings {
                // The theme selector now belongs only to the Skin menu.
                // Retain coverage of the settings application/import path.
                let mut settings = app.settings.clone();
                settings.set_text("Theme", skin);
                app.apply_settings(settings);
            } else {
                app.apply_theme(skin);
            }
            assert!(app.preferences_dirty);
            app.apply_preferences(ctx);
            assert_eq!(ctx.system_theme(), Some(system));
            assert_eq!(
                ctx.theme(),
                expected,
                "only the NDR skin controls app visuals"
            );
        });
        if dwm_colors_supported {
            assert_eq!(caption_color(), background, "{skin} caption");
        } else {
            let native_theme = if expected == egui::Theme::Dark {
                egui::SystemTheme::Dark
            } else {
                egui::SystemTheme::Light
            };
            assert!(output.viewport_output[&egui::ViewportId::ROOT].commands.iter().any(
                |cmd| matches!(cmd, egui::ViewportCommand::SetTheme(theme) if *theme == native_theme)
            ));
        }
        assert_eq!(
            app.settings.text("Theme", ""),
            ndr::styles::canonical_theme_name(skin)
        );
    }
    app.hwnd = 0;
    fs::remove_dir_all(root).unwrap();
}

thread_local! {
    static FONT_LOOKUPS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Original ListFont "\"name\",size,style": bold and italic of the style (TFontStyles byte) pick that face's font file, underline and strikeout are applied to list text.
#[test]
fn list_font_style_picks_the_styled_font_file_like_the_original() {
    let (root, ctx, mut app) = fixture("list-font-style", "en");
    app.apply_preferences(&ctx);
    app.system.font_file = |name| {
        FONT_LOOKUPS.with(|l| l.borrow_mut().push(name.to_owned()));
        None
    };
    app.settings.set_text("ListFont", "Tahoma");
    app.settings
        .values
        .insert("ListFontStyle".into(), serde_json::json!(1 | 2 | 4));
    app.apply_preferences(&ctx);
    assert_eq!(
        FONT_LOOKUPS.with(|l| l.take()),
        [
            "Tahoma Bold Italic",
            "Tahoma Bold",
            "Tahoma Italic",
            "Tahoma"
        ]
    );
    assert_eq!(app.list_font_style, 7);
    // When only the underline changes, the font file is not looked up again.
    app.settings
        .values
        .insert("ListFontStyle".into(), serde_json::json!(3 | 8));
    app.apply_preferences(&ctx);
    assert!(FONT_LOOKUPS.with(|l| l.take()).is_empty());
    assert_eq!(app.list_font_style, 11);
    let mut job = egui::text::LayoutJob::default();
    super::list_text("a", 4 | 8).append_to(
        &mut job,
        &ctx.style(),
        egui::FontSelection::Default,
        egui::Align::LEFT,
    );
    assert!(
        job.sections[0].format.underline.width > 0.0
            && job.sections[0].format.strikethrough.width > 0.0
    );
    assert_eq!(ndr::native::styled_font_names("Segoe UI", 0), ["Segoe UI"]);
    assert_eq!(
        ndr::native::styled_font_names("Segoe UI", 2),
        ["Segoe UI Italic", "Segoe UI"]
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn skin_color_page_and_export_follow_active_palette() {
    let (root, ctx, mut app) = fixture("skin-colors-page", "en");
    for theme in ndr::styles::THEMES {
        app.apply_theme(theme);
        app.dispatch("options", &ctx);
        let form = app.settings_form().unwrap();
        for (i, (key, _)) in ndr::styles::DEFAULT_ELEMENTS.iter().enumerate() {
            assert_eq!(
                super::settings_window::basic_color(&form.draft, i).as_deref(),
                ndr::styles::theme_element_color(theme, key)
            );
        }
        let ext =
            super::settings_window::parse_extension_colors(&text_of(&mut app, "ExtensionColors"))
                .unwrap();
        let expected = ndr::settings::default_extension_palette(theme);
        let ext: serde_json::Map<String, serde_json::Value> = ext
            .into_iter()
            .map(|(k, v)| (k, serde_json::Value::String(v)))
            .collect();
        assert_eq!(ext, expected);
        let path = root.join(format!("{theme}.col"));
        PICK.with(|p| *p.borrow_mut() = Some(path.clone()));
        app.settings_action(SettingsAction::ExportColors, &ctx);
        let map = ndr::styles::ColorMap::load(&path).unwrap();
        assert_eq!(map.elements.len(), 20);
        assert_eq!(map.extensions.len(), 85);
        for (key, _) in ndr::styles::DEFAULT_ELEMENTS {
            assert_eq!(
                map.element(key),
                ndr::styles::theme_element_color(theme, key).and_then(ndr::styles::parse_color)
            );
        }
        for (ext, c) in expected {
            assert_eq!(
                map.extensions.get(&ext).copied(),
                c.as_str().and_then(ndr::styles::parse_color)
            );
        }
        app.settings_action(SettingsAction::Cancel, &ctx);
    }
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch1513_skin_menu_and_settings_use_the_shared_dark_palette() {
    let (root, ctx, mut app) = fixture("dark-palette-switch", "en");
    let dark = ndr::settings::default_extension_palette("Nexus");
    let roles = [
        "NXFORE",
        "NXFOLDER",
        "NXDRIVE",
        "NXREADONLY",
        "NXHIDDEN",
        "NXDESC",
        "NXMB",
        "NXGB",
        "NXSIZE",
        "NXTIME",
        "NXATTR",
        "NXTFORE",
        "NXTOPENED",
        "NXTFOCUSED",
        "NXTHINT",
    ];
    app.apply_theme("Nexus");
    let ink = roles.map(|r| app.basic_list_color(r));
    for theme in ["GitHub", "Nexus", "Classic", "GitHub"] {
        app.apply_theme(theme);
        app.dispatch("options", &ctx);
        let result = app.settings_form().unwrap().commit().unwrap();
        let expected = if theme == "Classic" {
            ndr::settings::default_extension_palette("Classic")
        } else {
            dark.clone()
        };
        assert_eq!(result.text("Theme", ""), theme);
        assert_eq!(
            result.values["ExtensionColors"],
            serde_json::json!(expected)
        );
        if theme != "Classic" {
            assert_eq!(roles.map(|r| app.basic_list_color(r)), ink);
        }
        assert!(app.settings_form().unwrap().row_mut("Theme").is_none());
        app.settings_action(SettingsAction::Cancel, &ctx);
    }
    app.apply_theme("Classic");
    app.dispatch("options", &ctx);
    set_text(&mut app, "ExtensionColors", ".txt=#123456");
    app.settings_action(SettingsAction::Ok, &ctx);
    app.apply_theme("Nexus");
    assert_eq!(
        app.settings.values["ExtensionColors"],
        serde_json::json!(dark)
    );
    app.apply_theme("Classic");
    assert_eq!(
        app.settings.values["ExtensionColors"],
        serde_json::json!({".txt":"#123456"})
    );
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch1292_classic_dialog_and_file_map_contrast_are_independent() {
    let (root, ctx, mut app) = fixture("classic-contrast", "en");
    let ratio = |a: Color32, b: Color32| {
        ndr::styles::contrast_ratio([a.r(), a.g(), a.b(), 255], [b.r(), b.g(), b.b(), 255])
    };
    app.settings.set_text("Theme", "Classic");
    app.settings.values.insert(
        "ExtensionColors".into(),
        serde_json::json!({".bat":"#ECF020",".jpg":"#D658E6",".txt":"#191A1B"}),
    );
    app.settings.values.insert("NexusFileColorMapValues".into(),serde_json::json!({"NXBACK":"101010","NXFORE":"101010","NXTBACK":"101010","NXTFORE":"101010"}));
    app.settings.set_flag("UseNexusFileColorMap", false);
    let original = app.settings.values.clone();
    let back = app.basic_list_color("NXBACK");
    assert_eq!(back, Color32::from_rgb(250, 250, 251));
    let tree = super::folder_tree_dialog::TreeColors::read(&app.settings);
    assert_eq!(tree.back, back);
    assert!(ratio(tree.fore, tree.back) >= 4.5);
    let plan = super::list_view::ViewPlan::capture(&app, 0);
    let cloned = plan.clone();
    assert!(std::sync::Arc::ptr_eq(
        plan.extension_colors.as_ref().unwrap(),
        cloned.extension_colors.as_ref().unwrap()
    ));
    for value in plan.extension_colors.unwrap().values() {
        let [r, g, b, _] = ndr::styles::parse_color(value.as_str().unwrap()).unwrap();
        assert_eq!(r, g);
        assert_eq!(g, b);
        assert!(ratio(Color32::from_rgb(r, g, b), back) >= 5.5);
    }
    assert_eq!(app.settings.values, original);
    let output=ctx.run(egui::RawInput::default(),|ctx|{
        app.settings.set_flag("UseNexusFileColorMap",true);
        app.apply_preferences(ctx);
        let visuals=&ctx.style().visuals;
        assert_eq!(ctx.theme(),egui::Theme::Light);
        assert!(ratio(visuals.text_color(),visuals.window_fill())>=4.5);
        assert!(ratio(visuals.text_color(),visuals.selection.bg_fill)>=4.5);
        assert_eq!(app.basic_list_color("NXBACK"),Color32::from_gray(16));
        assert!(ratio(app.basic_list_color("NXFORE"),app.basic_list_color("NXBACK"))>=5.5);
        let tree=super::folder_tree_dialog::TreeColors::read(&app.settings);
        assert!(ratio(tree.fore,tree.back)>=5.5);
        let job=super::original_dialogs::markup_job("<b>Bold</b> regular <c0000FF>blue</c> <cFF0000>red</c> <c666666>muted</c> <c000000>plain</c>",13.,visuals.text_color(),visuals.window_fill(),300.);
        assert!(job.sections.iter().all(|part|{let c=part.format.color;c.r()==c.g()&&c.g()==c.b()&&ratio(c,visuals.window_fill())>=5.5}));
    });
    drop(output);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn line_space_and_grid_lines_follow_the_original_file_list() {
    let (root, ctx, mut app) = fixture("grid-lines", "en");
    // Original SetLineSpace (+0x364): 0-32 px.
    assert_eq!(app.list_line_space(), 0.0);
    app.settings
        .values
        .insert("ListLineSpace".into(), serde_json::json!(6));
    assert_eq!(app.list_line_space(), 6.0);
    app.settings
        .values
        .insert("ListLineSpace".into(), serde_json::json!(99));
    assert_eq!(app.list_line_space(), 32.0);
    // The line color is GetBasic(13) NXLINE (when the color table is used).
    let mut color = None;
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let theme = app.grid_line_color(ui);
            app.settings.set_flag("UseNexusFileColorMap", true);
            app.settings.values.insert(
                "NexusFileColorMapValues".into(),
                serde_json::json!({ "NXLINE": "123456" }),
            );
            color = Some((theme, app.grid_line_color(ui)));
        });
    });
    let (theme, mapped) = color.unwrap();
    assert_eq!(mapped, Color32::from_rgb(0x12, 0x34, 0x56));
    assert_ne!(theme, mapped);
    // Row line position: the center of the original bottom + LineSpace / 2 - 1 pixel row (integer division), always aligned to a screen pixel center (so a 1 px line never smears over two rows
    // with odd line spacing or fractional list positions and scales).
    for ppp in [1.0f32, 1.25, 1.5, 2.0] {
        let raw = egui::RawInput {
            viewports: std::iter::once((
                egui::ViewportId::ROOT,
                egui::ViewportInfo {
                    native_pixels_per_point: Some(ppp),
                    ..Default::default()
                },
            ))
            .collect(),
            ..Default::default()
        };
        let mut checked = 0;
        let _ = ctx.run(raw, |ctx| {
            let painter = egui::Painter::new(
                ctx.clone(),
                egui::LayerId::background(),
                egui::Rect::EVERYTHING,
            );
            assert_eq!(painter.pixels_per_point(), ppp);
            for (bottom, space) in [
                (20.0f32, 0.0f32),
                (20.0, 1.0),
                (20.0, 5.0),
                (20.0, 6.0),
                (20.3, 5.0),
                (37.75, 3.0),
            ] {
                let y = App::row_line_y(&painter, bottom, space);
                let physical = y * ppp;
                assert!(
                    (physical - (physical.floor() + 0.5)).abs() < 1e-3,
                    "ppp {ppp}, bottom {bottom}, space {space}: y {y} is not a pixel center"
                );
                let expected = bottom + (space / 2.0).floor() - 0.5;
                assert!(
                    (y - expected).abs() <= 0.5 / ppp + 1e-3,
                    "ppp {ppp}: y {y} stays at the original row ({expected})"
                );
                checked += 1;
            }
        });
        assert_eq!(checked, 6);
    }
    let raw = egui::RawInput {
        viewports: std::iter::once((
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                native_pixels_per_point: Some(1.0),
                ..Default::default()
            },
        ))
        .collect(),
        ..Default::default()
    };
    let mut ys = None;
    let _ = ctx.run(raw, |ctx| {
        let painter = egui::Painter::new(
            ctx.clone(),
            egui::LayerId::background(),
            egui::Rect::EVERYTHING,
        );
        ys = Some((
            App::row_line_y(&painter, 20.0, 5.0),
            App::row_line_y(&painter, 20.0, 6.0),
            App::row_line_y(&painter, 20.0, 0.0),
        ));
    });
    assert_eq!(ys, Some((21.5, 22.5, 19.5)));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn applying_options_on_a_fresh_profile_keeps_default_on_settings() {
    let (root, ctx, mut app) = fixture("fresh-defaults", "ko");
    // Settings whose C# NdrSettings and original ini default is on stay on when the window is applied unchanged (previously the window default was off, so applying turned them off).
    let keys = [
        "UseTabs",
        "RemoveReadOnlyWhenCopying",
        "ShowColumnLines",
        "ShowDeleteButton",
    ];
    let menu_keys = ["ShowFolderDiskInfoBar", "ShowFileInfoBar"];
    for key in keys {
        app.settings.values.remove(key);
    }
    for key in menu_keys {
        app.settings.set_flag(key, false);
    }
    app.settings.set_flag("ShowFavoritesBar", false);
    app.dispatch("options", &ctx);
    app.settings_action(SettingsAction::Apply, &ctx);
    for key in keys {
        assert!(app.settings.flag(key, false), "{key} stays on");
    }
    for key in menu_keys {
        assert!(!app.settings.flag(key, true), "{key} remains off");
    }
    assert!(
        !app.settings.flag("ShowFavoritesBar", true),
        "unused setting is not rewritten"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn ndr_page_does_not_expose_internal_update_feed_or_last_pane_paths() {
    let (root, _ctx, app) = fixture("ndr-no-debug-options", "ko");
    let mut form = super::settings_window::SettingsForm::new(
        &app.settings,
        &app.language_pack,
        &app.resources,
    );
    for key in [
        "UpdateManifestUrl",
        "LeftPath",
        "RightPath",
        "DualPaneMode",
        "ShowToolBar",
        "ShowFunctionBar",
        "ShowVerticalBar",
        "ShowDriveButtons",
        "ShowFolderDiskInfoBar",
        "ShowFileInfoBar",
        "ShowExtensionInfoBar",
        "ShowLeftFolderTree",
        "ShowRightFolderTree",
        "Theme",
        "Language",
        "ShowFavoritesBar",
    ] {
        assert!(form.row_mut(key).is_none(), "{key}");
    }
    for key in [
        "LeftStartPathEnabled",
        "LeftStartPath",
        "RightStartPathEnabled",
        "RightStartPath",
        "LeftAutoFolderSize",
        "RightAutoFolderSize",
        "CheckForUpdatesOnStartup",
        "ShowCompletionToast",
        "FolderTreeDepth",
        "VaultSessionPolicy",
        "VaultSessionMinutes",
        "VaultLockOnMinimize",
        "ShowDeleteToolbarButton",
        "UseOverlayIcons",
        "UseContentComparison",
        "LeftGroupMode",
        "RightGroupMode",
        "LeftFolderSortMode",
        "RightFolderSortMode",
        "CopyHandlerPath",
        "TreeExcludedPaths",
    ] {
        assert!(form.row_mut(key).is_some(), "{key}");
    }
    drop(app);
    let _ = fs::remove_dir_all(root);
}
