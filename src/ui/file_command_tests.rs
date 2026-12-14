//! Checks the C# NDR name, description, open, delete and shred flows (original FUN_00432378, FUN_00434630, FUN_004351cc, FUN_0040c31c, FUN_00432958,
//! FUN_00431dd4, FUN_0042c734) in the Rust UI. Only Korean and English are checked.
//! Only isolated temp folders are used. Answers that send to the Recycle Bin (Yes in Recycle Bin mode) are never chosen. No real programs start (shell_runner is replaced).
use super::original_dialogs::{
    DeleteConfirmChoice, DeleteWarningChoice, DeleteWarningMode, DialogKind, DialogResult,
};
use super::*;
use ndr::msgbox::{MB_ICONHAND, MB_OK, MB_YESNO};
use std::{cell::RefCell, fs};

thread_local! {
    static LAUNCHED: RefCell<Vec<(PathBuf, String, PathBuf)>> = const { RefCell::new(Vec::new()) };
    static PASTE_FILES: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}
fn capture_launch(path: &Path, parameters: &str, directory: &Path) -> Result<(), String> {
    LAUNCHED.with(|l| {
        l.borrow_mut().push((
            path.to_path_buf(),
            parameters.to_owned(),
            directory.to_path_buf(),
        ))
    });
    Ok(())
}

fn fixture(label: &str, language: &str) -> (PathBuf, egui::Context, App) {
    let root = super::test_support::owned_root("files", label);
    let left = root.join("left");
    let right = root.join("right");
    fs::create_dir_all(left.join("folder1")).unwrap();
    fs::create_dir_all(right.join("FOLDER1")).unwrap();
    for name in ["alpha.txt", "Alphabet.doc", "beta.txt", "gamma.log"] {
        fs::write(left.join(name), name).unwrap();
    }
    let ctx = egui::Context::default();
    let options = Options {
        profile: Some(root.join("profile")),
        left: Some(left),
        right: Some(right),
        language: Some(language.into()),
        ..Default::default()
    };
    let mut app = App::from_context(&ctx, options);
    app.clipboard_writer = |_| Ok(());
    app.shell_runner = capture_launch;
    wait_listing(&mut app, &ctx);
    (root, ctx, app)
}
#[test]
fn operation_targets_never_fall_back_to_cursor_when_explicit_marks_are_stale() {
    let (root, _ctx, mut app) = fixture("stale-target-marks", "en");
    let pane = &mut app.panes[0];
    let a = pane
        .entries
        .iter()
        .position(|e| e.name == "alpha.txt")
        .unwrap();
    let b = pane
        .entries
        .iter()
        .position(|e| e.name == "beta.txt")
        .unwrap();
    let parent = pane.entries.iter().position(Entry::is_parent).unwrap();
    let stale = pane.entries.len() + 100;
    pane.cursor = a;
    pane.selected = [stale].into_iter().collect();
    assert!(app.panes[0].targets().is_empty());
    assert!(app.target_entries(0).is_empty());
    assert!(app.displayed_target_entries(0).is_empty());
    assert!(app.command_targets(0).is_empty());
    // No delete or shred request can target the unrelated cursor row.
    app.active = 0;
    app.delete_items(false);
    app.shred_items();
    assert!(app.original_dialogs.is_empty());
    assert!(app.delete_preparation.is_none());
    assert!(app.job.is_none());
    assert!(root.join("left/alpha.txt").exists());
    app.panes[0].selected = [b, parent, stale].into_iter().collect();
    let expected = vec![root.join("left/beta.txt")];
    assert_eq!(app.panes[0].targets(), expected);
    assert_eq!(
        app.target_entries(0)
            .into_iter()
            .map(|e| e.path)
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(app.command_targets(0), expected);
    app.panes[0].loading = true;
    assert!(app.panes[0].targets().is_empty());
    assert!(app.target_entries(0).is_empty());
    assert_eq!(
        app.displayed_target_entries(0)
            .into_iter()
            .map(|e| e.path)
            .collect::<Vec<_>>(),
        expected
    );
    app.panes[0].loading = false;
    app.panes[0].selected.clear();
    assert_eq!(app.command_targets(0), vec![root.join("left/alpha.txt")]);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

fn wait_listing(app: &mut App, ctx: &egui::Context) {
    let end = Instant::now() + Duration::from_secs(10);
    while app.panes.iter().any(|p| p.loading) {
        assert!(Instant::now() < end, "listing timeout");
        app.poll(ctx);
        thread::sleep(Duration::from_millis(5));
    }
}
fn wait_job(app: &mut App, ctx: &egui::Context) {
    let end = Instant::now() + Duration::from_secs(30);
    while app.job.as_ref().is_some_and(|j| !j.finished) {
        assert!(Instant::now() < end, "job timeout");
        app.poll(ctx);
        thread::sleep(Duration::from_millis(5));
    }
    wait_listing(app, ctx);
}
/// The protected item check runs separately, so wait until a dialog or job appears.
fn wait_dialog_or_job(app: &mut App, ctx: &egui::Context) {
    let end = Instant::now() + Duration::from_secs(10);
    while app.delete_preparation.is_some()
        || (app.original_dialogs.is_empty()
            && app.job.as_ref().is_none_or(|j| j.finished)
            && app.background_jobs.is_empty())
    {
        assert!(Instant::now() < end, "protected-item scan timeout");
        app.poll(ctx);
        thread::sleep(Duration::from_millis(5));
    }
}
fn frame(app: &mut App, ctx: &egui::Context, events: Vec<egui::Event>) {
    let raw = egui::RawInput {
        events,
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 850.0),
        )),
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| {
        app.original_dialog_ui(ctx);
        app.msgbox_ui(ctx);
    });
}
fn key(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}
fn row(app: &App, pane: usize, name: &str) -> usize {
    app.panes[pane]
        .entries
        .iter()
        .position(|e| e.name == name)
        .unwrap_or_else(|| panic!("{name} not listed"))
}
fn cursor_name(app: &App, pane: usize) -> String {
    app.panes[pane].entries[app.panes[pane].cursor].name.clone()
}
fn root_text(app: &App, key: &str) -> String {
    app.language_pack.text(&format!("RES.{key}"), "?")
}
fn prompt_of(app: &App) -> (String, String, String) {
    let dialog = app.original_dialogs.first().expect("a dialog is open");
    match &dialog.kind {
        DialogKind::Prompt { message, value, .. } => {
            (dialog.title.clone(), message.clone(), value.clone())
        }
        _ => panic!("not a TfGetText dialog"),
    }
}
fn answer_text(app: &mut App, ctx: &egui::Context, value: Option<&str>) {
    app.answer_dialog(DialogResult::Text(value.map(str::to_owned)), ctx);
}
fn answer_warning(app: &mut App, ctx: &egui::Context, choice: DeleteWarningChoice) {
    assert!(matches!(
        app.original_dialogs.first().map(|d| &d.kind),
        Some(DialogKind::DeleteWarning { .. })
    ));
    app.answer_dialog(DialogResult::DeleteWarning(choice), ctx);
}
fn system_error_text(error: u32) -> String {
    ndr::names::system_message(error).unwrap()
}

fn paste_pending_destination_case(archive: bool) {
    let label = if archive {
        "archive-paste-pending-destination"
    } else {
        "paste-pending-destination"
    };
    let (root, ctx, mut app) = fixture(label, "en");
    let name = "clipboard-proof.txt";
    let source = root.join(name);
    let payload = b"paste into the committed destination only";
    fs::write(&source, payload).unwrap();
    let previous = app.panes[0].path.clone();
    let output = root.join("pending-output");
    fs::create_dir(&output).unwrap();
    let zip = root.join("clipboard.zip");
    let stage = root.join("clipboard-stage");
    let sequence = 0x4508_0001;
    if archive {
        ndr::archive::create(
            std::slice::from_ref(&source),
            &zip,
            None,
            &AtomicBool::new(false),
        )
        .unwrap();
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join(name), payload).unwrap();
        app.archive_clipboard = Some(ArchiveClipboard {
            location: ArchiveLocation {
                file: zip.clone(),
                prefix: String::new(),
                password: String::new(),
            },
            keys: vec![name.into()],
            stage: stage.clone(),
            sequence,
            moving: false,
            revision: None,
        });
    } else {
        app.clipboard = Some((vec![source.clone()], false));
        app.clipboard_sequence = Some(sequence);
    }
    // Neither blocked route may inspect the OS clipboard. The successful
    // ordinary paste below uses thread-local fixture paths, so clipboard
    // changes from other applications cannot affect the test or its data.
    app.clipboard_files_reader = || panic!("pending paste read the clipboard");
    app.active = 0;
    app.shortcut_routing = true;
    app.defer_test_new_tab(0, output.clone());
    assert!(app.panes[0].loading && app.panes[0].pending_local_navigation.is_some());
    assert_eq!(app.panes[0].path, previous);
    let unchanged = |app: &App| {
        assert!(
            app.job.is_none() && app.background_jobs.is_empty(),
            "pending destination cannot start a paste job"
        );
        assert!(!previous.join(name).exists() && !output.join(name).exists());
        assert_eq!(fs::read(&source).unwrap(), payload);
        assert_eq!(
            app.status,
            app.language_pack.text(
                "NDR.OP_JOB_FINISH_FIRST",
                "Finish the current operation first."
            )
        );
        if archive {
            let clip = app
                .archive_clipboard
                .as_ref()
                .expect("blocked paste keeps archive clipboard");
            assert_eq!(clip.location.file, zip);
            assert!(clip.location.prefix.is_empty() && clip.location.password.is_empty());
            assert_eq!(clip.keys, vec![name.to_owned()]);
            assert_eq!(clip.stage, stage);
            assert_eq!(clip.sequence, sequence);
            assert!(!clip.moving);
            assert_eq!(fs::read(stage.join(name)).unwrap(), payload);
        } else {
            assert_eq!(app.clipboard, Some((vec![source.clone()], false)));
            assert_eq!(app.clipboard_sequence, Some(sequence));
        }
    };
    for command in ["paste", "contextPaste"] {
        app.dispatch(command, &ctx);
        unchanged(&app);
    }
    let request = app.panes[0].pending_local_navigation.take().unwrap();
    let generation = app.panes[0].generation;
    app.panes[0].loading = false;
    app.navigation_auth_pending.push((0, generation, request));
    for command in ["paste", "contextPaste"] {
        app.dispatch(command, &ctx);
        unchanged(&app);
    }
    let (_, _, request) = app.navigation_auth_pending.pop().unwrap();
    let stale_request = request.clone();
    app.panes[0].pending_local_navigation = Some(request);
    app.panes[0].loading = true;
    wait_listing(&mut app, &ctx);
    assert_eq!(app.panes[0].path, output);

    app.refresh_after_startup(0);
    assert!(app.panes[0].loading && app.panes[0].pending_local_navigation.is_none());
    // An obsolete credential request must not block the committed folder.
    app.navigation_auth_pending
        .push((0, app.panes[0].generation.wrapping_sub(1), stale_request));
    if !archive {
        PASTE_FILES.with(|paths| *paths.borrow_mut() = vec![source.clone()]);
        app.clipboard_files_reader =
            || Ok((PASTE_FILES.with(|paths| paths.borrow().clone()), false));
    }
    app.dispatch("contextPaste", &ctx);
    assert!(
        app.job.is_some(),
        "same-folder refresh permits paste into the committed destination"
    );
    app.navigation_auth_pending.clear();
    wait_job(&mut app, &ctx);
    assert_eq!(fs::read(output.join(name)).unwrap(), payload);
    assert!(!previous.join(name).exists());
    assert_eq!(fs::read(&source).unwrap(), payload);
    PASTE_FILES.with(|paths| paths.borrow_mut().clear());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn ordinary_paste_waits_for_committed_local_destination() {
    paste_pending_destination_case(false);
}

#[test]
fn archive_paste_waits_for_committed_local_destination() {
    paste_pending_destination_case(true);
}

#[test]
fn removed_shortcut_paste_cannot_read_clipboard_or_create_links() {
    let (root, ctx, mut app) = fixture("removed-shortcut-paste", "en");
    app.clipboard_files_reader = || panic!("retired command read the clipboard");
    app.system.create_shortcut = |_, _| panic!("retired command created a link");
    app.dispatch("pasteShortcut", &ctx);
    assert!(app.completion_toasts.entries.is_empty());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

/// All 26 retained legacy resource keys must resolve in all 40 catalogs,
/// including user-supplied captions imported through the real toolbar XML
/// parser. The old label is not a request to restore its removed command.
#[test]
fn legacy_compatibility_catalogs_and_imported_toolbar_captions_are_complete() {
    const KEYS: &[&str] = &[
        "formcleanup.caption.btndeselectall",
        "formcleanup.caption.chkinternetcookie",
        "formcleanup.caption.chkinternettemp",
        "formcleanup.caption.chkrecyclebin",
        "formcleanup.caption.chktemp",
        "formcleanup.caption.chkuserdefined",
        "formcleanup.caption.lblcanceling",
        "formcleanup.caption.lblmatches",
        "formcleanup.caption.lblscanned",
        "formcleanup.caption.lblscantitle",
        "formcleanup.caption.lextensions",
        "formcleanup.caption.llocation",
        "formcleanup.caption.lresult",
        "formcleanup.form.caption",
        "formcleanup.listviewcols.lvresult",
        "formmain.menu.pmiclosealltab",
        "formmain.toolbutton.tbdonation",
        "formpreferences.caption.chkuseion",
        "formpreferences.combobox.cbesc",
        "ndr.ui_settings_shortcut_fallback",
        "res.emailcopied",
        "res.lang_applynexttime",
        "res.msg_cleanup",
        "res.msg_cleanup_done",
        "res.msg_pay",
        "res.title_pay",
    ];
    let (root, _ctx, mut app) = fixture("legacy-caption-completeness", "en");
    let languages = app.resources.join("Languages");
    let english = compat::Language::load(&languages, "en");
    let korean = compat::Language::load(&languages, "ko");
    let mut xml = String::from("<toolbar>");
    let mut captions = Vec::new();
    for &key in KEYS {
        for (source, base) in [("en", &english), ("ko", &korean)] {
            let caption = base
                .primary_raw(key)
                .unwrap_or_else(|| panic!("{source} {key} missing"))
                .to_owned();
            let escaped = caption
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            xml.push_str(&format!("<item type=\"InternalCommand\"><command>Back</command><caption>{escaped}</caption></item>"));
            captions.push((key, source, caption));
        }
    }
    xml.push_str("</toolbar>");
    let toolbar = ndr::commands::parse_toolbar(xml.as_bytes()).expect("real legacy toolbar import");
    assert_eq!(toolbar.items.len(), 52);
    let mut direct_count = 0;
    let mut imported_count = 0;
    let mut after = Vec::new();
    let mut before = Vec::new();
    // Optional diagnostic compares the verified pre-change snapshot using
    // the exact same Rust lookup and parser, not a guessed reverse index.
    let audit = std::env::var_os("NDR_LEGACY_AUDIT_DIR").map(PathBuf::from);
    let baseline: Option<serde_json::Value> = audit.as_ref().map(|p| {
        serde_json::from_slice(&fs::read(p.join("qa64-legacy-audit.json")).unwrap()).unwrap()
    });
    for &(locale, _) in compat::BUILTIN_LANGUAGES {
        app.language_pack = compat::Language::load(&languages, locale);
        for &key in KEYS {
            let raw = app
                .language_pack
                .primary_raw(key)
                .unwrap_or_else(|| panic!("{locale}: {key}"));
            assert!(!raw.trim().is_empty());
            match key {
                "formcleanup.listviewcols.lvresult" => {
                    assert_eq!(raw.split(';').count(), 3, "{locale}")
                }
                "formpreferences.combobox.cbesc" => {
                    assert_eq!(raw.split(';').count(), 5, "{locale}")
                }
                _ => {}
            }
            direct_count += 1;
        }
        for ((key, source, caption), item) in captions.iter().zip(&toolbar.items) {
            assert_eq!(&item.caption, caption, "XML decoded source caption");
            let winner = if *key == "formmain.toolbutton.tbdonation" {
                "res.title_pay"
            } else {
                key
            };
            let expected = app.language_pack.text(winner, "");
            #[cfg(debug_assertions)]
            compat::begin_locale_lookup_audit();
            let actual = app.toolbar_label(item);
            #[cfg(debug_assertions)]
            let trace = compat::end_locale_lookup_audit();
            assert_eq!(actual, expected, "{locale}: {source}: {key}");
            #[cfg(debug_assertions)]
            {
                assert!(
                    trace
                        .iter()
                        .any(|(_, k, s, _)| k == winner && s == "primary"),
                    "{locale}: {source}: {key}: {trace:?}"
                );
                assert!(
                    !trace
                        .iter()
                        .any(|(_, _, s, _)| s.contains("fallback") || s.contains("missing")),
                    "{locale}: {trace:?}"
                );
            }
            after.push(serde_json::json!({"locale":locale,"key":key,"source":source,"input":caption,"winner":winner,"output":actual}));
            imported_count += 1;
        }
        // Preserve the legacy resource for imported toolbar captions,
        // but do not advertise an unimplemented legacy tab action in F12.
        app.settings.set_text(
            "OriginalShortcutMapText",
            "NEXUSFILESHORTCUT1.0\r\npmiCloseAllTab=Ctrl+Shift+1\r\n",
        );
        let rows = app.shortcut_rows("");
        assert!(
            rows.iter().all(|row| row.name != "pmiCloseAllTab"),
            "{locale}"
        );
        assert!(
            app.shortcut_map()
                .resolve(compat::text_to_shortcut("Ctrl+Shift+1"))
                .is_none()
        );
        let vault = rows
            .iter()
            .find(|row| row.name == "miNDRCreateVault")
            .unwrap();
        assert_ne!(vault.caption, vault.name);
        assert!(!vault.caption.is_empty());

        if let (Some(dir), Some(evidence)) = (&audit, &baseline) {
            app.language_pack = compat::Language::load(&dir.join("batch64-original"), locale);
            for row in evidence["rows"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r["locale"].as_str() == Some(locale))
            {
                let key = row["key"].as_str().unwrap();
                assert!(
                    app.language_pack.primary_raw(key).is_none(),
                    "{locale}: {key} must be absent in the original snapshot"
                );
                for ((item_key, source, caption), item) in captions
                    .iter()
                    .zip(&toolbar.items)
                    .filter(|((k, _, _), _)| *k == key)
                {
                    let winner = row["reverse_winners"][*source].as_str().unwrap();
                    assert!(app.language_pack.primary_raw(winner).is_none());
                    #[cfg(debug_assertions)]
                    compat::begin_locale_lookup_audit();
                    let actual = app.toolbar_label(item);
                    #[cfg(debug_assertions)]
                    let trace = compat::end_locale_lookup_audit();
                    assert_eq!(
                        &actual, caption,
                        "{locale}: original imported {source} {item_key}"
                    );
                    #[cfg(debug_assertions)]
                    assert!(
                        trace
                            .iter()
                            .any(|(_, k, s, _)| k == winner && s == "pair-fallback"),
                        "{locale}: {source} {item_key}: {trace:?}"
                    );
                    before.push(serde_json::json!({"locale":locale,"key":key,"source":source,"winner":winner,"input":caption,"output":actual}));
                }
            }
        }
    }
    assert_eq!(direct_count, 1040);
    assert_eq!(imported_count, 2080);
    if let Some(dir) = audit {
        assert_eq!(before.len(), 1538);
        fs::write(dir.join("qa64-import-runtime.json"), serde_json::to_vec_pretty(&serde_json::json!({
            "direct_primary":direct_count, "imported_primary":imported_count, "shortcut_import":40,
            "baseline_fallback":before.len(), "before":before, "after":after
        })).unwrap()).unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn new_folder_and_empty_file_follow_the_original() {
    let (root, ctx, mut app) = fixture("create", "ko");
    let left = root.join("left");
    app.dispatch("newFolder", &ctx);
    let (title, message, value) = prompt_of(&app);
    assert_eq!(
        (title, message),
        (
            root_text(&app, "TITLE_NEWFOLDER"),
            root_text(&app, "MSG_NEWFOLDER")
        )
    );
    assert_eq!(
        value,
        ndr::names::new_folder_default_name(),
        "short date with '-' for '\\' and '/'"
    );
    answer_text(&mut app, &ctx, Some(""));
    assert!(
        app.original_dialogs.is_empty() && app.msgboxes.is_empty() && !app.panes[0].loading,
        "empty input does nothing"
    );
    app.dispatch("newFolder", &ctx);
    answer_text(&mut app, &ctx, Some("새 폴더"));
    wait_listing(&mut app, &ctx);
    assert!(left.join("새 폴더").is_dir());
    assert_eq!(
        cursor_name(&app, 0),
        "새 폴더",
        "the new folder gets the cursor"
    );

    app.dispatch("newFolder", &ctx);
    answer_text(&mut app, &ctx, Some("새 폴더"));
    assert_eq!(
        app.msgboxes.len(),
        1,
        "CreateDirectoryW fails on an existing name"
    );
    assert!(app.msgboxes[0].system);
    assert_eq!(app.msgboxes[0].title, root_text(&app, "TITLE_ERROR"));
    assert_eq!(app.msgboxes[0].flags, MB_OK | MB_ICONHAND);
    assert_eq!(app.msgboxes[0].text, system_error_text(183));
    assert!(!app.panes[0].loading, "no refresh after a failure");
    app.answer_message_box(1, &ctx);
    app.dispatch("newFolder", &ctx);
    answer_text(&mut app, &ctx, None);
    assert!(app.original_dialogs.is_empty() && app.msgboxes.is_empty());
    app.dispatch("newFolder", &ctx);
    answer_text(&mut app, &ctx, Some("a\\b\\c"));
    assert_eq!(
        app.msgboxes[0].text,
        system_error_text(3),
        "no intermediate folders (ERROR_PATH_NOT_FOUND)"
    );
    app.answer_message_box(1, &ctx);
    // Original TfGetText flags 1 (FUN_00432378) -> btnOKClick (0x428c64): forbidden characters on OK show MSG_INVALID_FILENAME and the window stays.
    app.dispatch("newFolder", &ctx);
    if let Some(DialogKind::Prompt { value, .. }) =
        app.original_dialogs.last_mut().map(|d| &mut d.kind)
    {
        *value = "a:b".into();
    }
    frame(&mut app, &ctx, vec![]);
    frame(&mut app, &ctx, vec![key(egui::Key::Enter)]);
    assert_eq!(app.msgboxes.len(), 1);
    assert_eq!(
        app.msgboxes[0].text,
        app.language_pack.text("RES.MSG_INVALID_FILENAME", "?")
    );
    assert!(
        matches!(
            app.original_dialogs.last().map(|d| &d.kind),
            Some(DialogKind::Prompt {
                file_name: true,
                ..
            })
        ),
        "the input box stays open"
    );
    assert!(!left.join("a:b").exists());
    app.answer_message_box(1, &ctx);
    app.answer_dialog(DialogResult::Text(None), &ctx);

    app.dispatch("newEmpty", &ctx);
    let (title, message, value) = prompt_of(&app);
    assert_eq!(
        (title, message, value),
        (
            root_text(&app, "TITLE_CREATEEMPTYFILE"),
            root_text(&app, "MSG_CREATEEMPTYFILE"),
            String::new()
        )
    );
    answer_text(&mut app, &ctx, Some("빈 파일.txt"));
    wait_listing(&mut app, &ctx);
    assert_eq!(fs::metadata(left.join("빈 파일.txt")).unwrap().len(), 0);
    assert_eq!(cursor_name(&app, 0), "빈 파일.txt");
    fs::write(left.join("빈 파일.txt"), b"keep").unwrap();
    app.panes[0].cursor = 0;
    app.dispatch("newEmpty", &ctx);
    answer_text(&mut app, &ctx, Some("빈 파일.txt"));
    assert_eq!(
        app.msgboxes[0].text,
        system_error_text(80),
        "approved fix: CREATE_NEW failure is reported"
    );
    assert_eq!(
        fs::read(left.join("빈 파일.txt")).unwrap(),
        b"keep",
        "an existing file is never truncated"
    );
    app.answer_message_box(1, &ctx);
    wait_listing(&mut app, &ctx);
    assert_eq!(
        cursor_name(&app, 0),
        "빈 파일.txt",
        "refresh and focus still happen after the error"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn literal_ntfs_rename_ui_preserves_native_source_and_comment() {
    let (root, ctx, mut app) = fixture("literal-rename-ui", "en");
    let left = root.join("left");
    let mut exact_root = std::ffi::OsString::from(r"\\?\");
    exact_root.push(root.as_os_str());
    let exact_root = PathBuf::from(exact_root);
    let exact_left = exact_root.join("left");
    fs::write(exact_left.join("nul"), [7; 54]).unwrap();
    fs::write(left.join("tail"), b"ordinary").unwrap();
    fs::write(exact_left.join("tail."), b"special").unwrap();
    compat::set_description(&left, "nul", "reserved comment", true).unwrap();
    app.refresh(0);
    wait_listing(&mut app, &ctx);
    app.panes[0].cursor = row(&app, 0, "nul");
    app.dispatch("rename", &ctx);
    app.set_dialog_text("restored", "bin");
    app.submit_rename(&ctx);
    wait_listing(&mut app, &ctx);
    assert_eq!(fs::read(left.join("restored.bin")).unwrap(), [7; 54]);
    assert!(!exact_left.join("nul").exists());
    assert_eq!(cursor_name(&app, 0), "restored.bin");
    let comments = compat::read_descriptions(&left, true).unwrap();
    assert_eq!(
        comments.get("restored.bin").map(String::as_str),
        Some("reserved comment")
    );
    assert!(!comments.contains_key("nul"));
    app.panes[0].cursor = row(&app, 0, "tail.");
    app.dispatch("rename", &ctx);
    app.set_dialog_text("dot-renamed", "");
    app.submit_rename(&ctx);
    wait_listing(&mut app, &ctx);
    assert_eq!(fs::read(left.join("dot-renamed")).unwrap(), b"special");
    assert_eq!(fs::read(left.join("tail")).unwrap(), b"ordinary");
    assert!(!exact_left.join("tail.").exists());
    assert_eq!(cursor_name(&app, 0), "dot-renamed");
    drop(app);
    fs::remove_dir_all(&exact_root).unwrap();
}

#[test]
fn rename_asks_once_per_item_and_moves_comments() {
    let (root, ctx, mut app) = fixture("rename", "en");
    let left = root.join("left");
    compat::set_description(&left, "alpha.txt", "comment A", true).unwrap();
    app.panes[0].cursor = row(&app, 0, "alpha.txt");
    app.panes[0].selected = [row(&app, 0, "beta.txt"), row(&app, 0, "alpha.txt")]
        .into_iter()
        .collect();
    app.dispatch("rename", &ctx);
    let dialog = &app.original_dialogs[0];
    assert_eq!(dialog.title, root_text(&app, "RENAME"));
    let template = root_text(&app, "MSG_RENAME");
    match &dialog.kind {
        DialogKind::Rename {
            message,
            name,
            extension,
        } => {
            assert_eq!((name.as_str(), extension.as_str()), ("alpha", "txt"));
            assert_eq!(
                message,
                &ndr::markup::substitute(&template, &["alpha.txt", "1", "2"]),
                "list order, index / count"
            );
        }
        _ => panic!("TfRename expected"),
    }
    app.set_dialog_text("omega", "md");
    app.submit_rename(&ctx);
    match &app.original_dialogs[0].kind {
        DialogKind::Rename { message, name, .. } => {
            assert_eq!(name, "beta");
            assert_eq!(
                message,
                &ndr::markup::substitute(&template, &["beta.txt", "2", "2"])
            );
        }
        _ => panic!("second TfRename expected"),
    }
    app.set_dialog_text("bad:name", "");
    app.submit_rename(&ctx);
    assert_eq!(
        app.msgboxes.len(),
        1,
        "forbidden characters: MessageBoxW and the dialog stays"
    );
    assert_eq!(
        app.msgboxes[0].text,
        root_text(&app, "MSG_INVALID_FILENAME")
    );
    assert_eq!(
        (app.msgboxes[0].title.as_str(), app.msgboxes[0].flags),
        ("", MB_OK),
        "NULL caption, MB_OK"
    );
    assert_eq!(app.original_dialogs.len(), 1);
    app.answer_message_box(1, &ctx);
    app.answer_dialog(DialogResult::Rename(None), &ctx);
    wait_listing(&mut app, &ctx);
    assert!(
        left.join("omega.md").exists() && left.join("beta.txt").exists(),
        "Cancel stops the loop"
    );
    assert_eq!(
        cursor_name(&app, 0),
        "omega.md",
        "the focus follows the renamed item"
    );
    let comments = compat::read_descriptions(&left, true).unwrap();
    assert_eq!(
        comments.get("omega.md").map(String::as_str),
        Some("comment A"),
        "the comment follows the item"
    );
    assert!(!comments.contains_key("alpha.txt"));

    // A name collision retries the same item without a message box, even
    // with multiple items. The original stem and extension are restored.
    app.panes[0].selected = [row(&app, 0, "Alphabet.doc"), row(&app, 0, "gamma.log")]
        .into_iter()
        .collect();
    app.dispatch("rename", &ctx);
    app.set_dialog_text("beta", "txt");
    app.submit_rename(&ctx);
    assert!(app.msgboxes.is_empty());
    assert!(
        matches!(&app.original_dialogs[0].kind, DialogKind::Rename { name, extension, .. } if name == "Alphabet" && extension == "doc")
    );
    assert_eq!(
        app.completion_toasts.entries.last().unwrap().kind,
        super::completion_toast::NoticeKind::Error
    );
    app.answer_dialog(DialogResult::Rename(None), &ctx);
    assert!(app.original_dialogs.is_empty(), "Cancel stops the loop");
    wait_listing(&mut app, &ctx);
    app.panes[0].selected = [row(&app, 0, "Alphabet.doc"), row(&app, 0, "gamma.log")]
        .into_iter()
        .collect();
    app.dispatch("rename", &ctx);
    app.set_dialog_text("beta", "txt");
    app.submit_rename(&ctx);
    assert!(app.msgboxes.is_empty());
    app.set_dialog_text("alphabet-renamed", "doc");
    app.submit_rename(&ctx);
    app.set_dialog_text("beta", "txt");
    app.submit_rename(&ctx);
    assert!(app.msgboxes.is_empty());
    assert!(
        matches!(&app.original_dialogs[0].kind, DialogKind::Rename { name, extension, .. } if name == "gamma" && extension == "log")
    );
    app.answer_dialog(DialogResult::Rename(None), &ctx);
    wait_listing(&mut app, &ctx);
    assert_eq!(
        fs::read(left.join("alphabet-renamed.doc")).unwrap(),
        b"Alphabet.doc"
    );
    assert_eq!(fs::read(left.join("gamma.log")).unwrap(), b"gamma.log");
    assert_eq!(fs::read(left.join("beta.txt")).unwrap(), b"beta.txt");

    // Folders keep the whole name; the extension box starts empty. Case-only renames are allowed.
    app.panes[0].selected.clear();
    app.panes[0].cursor = row(&app, 0, "folder1");
    app.dispatch("rename", &ctx);
    assert!(
        matches!(&app.original_dialogs[0].kind, DialogKind::Rename { name, extension, .. } if name == "folder1" && extension.is_empty())
    );
    app.set_dialog_text("Folder1", "");
    app.submit_rename(&ctx);
    wait_listing(&mut app, &ctx);
    assert!(app.panes[0].entries.iter().any(|e| e.name == "Folder1"));
    assert_eq!(cursor_name(&app, 0), "Folder1");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn rename_collision_layer_restores_selected_name_and_accepts_immediate_retry() {
    for (label, size, language) in [
        ("wide", egui::vec2(1400.0, 850.0), "en"),
        ("compact", egui::vec2(320.0, 250.0), "ko"),
    ] {
        let (root, ctx, mut app) = fixture(label, language);
        let left = root.join("left");
        app.settings.set_flag("ShowCompletionToast", false);
        app.panes[0].cursor = row(&app, 0, "alpha.txt");
        app.dispatch("rename", &ctx);
        let mut time = 0.0;
        let mut run = |app: &mut App, events| {
            time += 0.08;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    app.original_dialog_ui(ctx);
                    app.msgbox_ui(ctx);
                    app.completion_toasts_ui(ctx);
                },
            );
        };
        for _ in 0..3 {
            run(&mut app, vec![]);
        }
        run(&mut app, vec![egui::Event::Text("beta".into())]);
        run(&mut app, vec![key(egui::Key::Enter)]);
        assert!(app.msgboxes.is_empty());
        assert_eq!(app.original_dialogs.len(), 1);
        assert!(
            matches!(&app.original_dialogs[0].kind, DialogKind::Rename { name, extension, .. } if name == "alpha" && extension == "txt")
        );
        assert_eq!(
            app.completion_toasts.entries.last().unwrap().kind,
            super::completion_toast::NoticeKind::Error
        );
        assert!(
            app.completion_toasts
                .entries
                .last()
                .unwrap()
                .detail
                .contains("beta.txt")
        );
        // Render the retried dialog with the error layer active, then type
        // without any click, dismiss, Tab, or additional focus command.
        run(&mut app, vec![]);
        assert!(ctx.memory(|m| m.focused()).is_some());
        assert_eq!(app.completion_toasts.entries.len(), 1);
        run(&mut app, vec![egui::Event::Text("retry".into())]);
        assert!(
            matches!(&app.original_dialogs[0].kind, DialogKind::Rename { name, extension, .. } if name == "retry" && extension == "txt")
        );
        run(&mut app, vec![key(egui::Key::Enter)]);
        assert!(app.msgboxes.is_empty() && app.original_dialogs.is_empty());
        wait_listing(&mut app, &ctx);
        assert_eq!(fs::read(left.join("retry.txt")).unwrap(), b"alpha.txt");
        assert_eq!(fs::read(left.join("beta.txt")).unwrap(), b"beta.txt");
        assert!(!left.join("alpha.txt").exists());
        assert_eq!(cursor_name(&app, 0), "retry.txt");
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn copying_marked_items_moves_the_marks_to_restore_selection() {
    // Original FUN_0042bdc4: ClearSelection after CopySelection (+0xd08). Restore Selection brings back the copied marks.
    let (root, ctx, mut app) = fixture("take-marks", "ko");
    assert!(app.current_skin().is_some());
    let (left, right) = (root.join("left"), root.join("right"));
    let marked = [row(&app, 0, "alpha.txt"), row(&app, 0, "beta.txt")];
    app.active = 0;
    app.panes[0].selected = marked.into_iter().collect();
    let sources = app.panes[0].targets();
    app.local_transfer(
        sources,
        right.clone(),
        false,
        super::file_operation::TransferKind::Folder,
    );
    assert!(
        app.panes[0].selected.is_empty(),
        "the source marks are cleared"
    );
    assert_eq!(
        app.last_selection[0],
        vec![left.join("alpha.txt"), left.join("beta.txt")]
    );
    wait_job(&mut app, &ctx);
    assert!(right.join("alpha.txt").exists() && right.join("beta.txt").exists());
    assert!(
        app.panes[0].selected.is_empty(),
        "the refresh does not bring them back"
    );
    app.dispatch("restoreSelection", &ctx);
    let names: Vec<_> = app.panes[0]
        .selected
        .iter()
        .map(|&r| app.panes[0].entries[r].name.clone())
        .collect();
    assert_eq!(names, vec!["alpha.txt", "beta.txt"]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn description_prompt_per_item_and_empty_clears() {
    let (root, ctx, mut app) = fixture("description", "ko");
    let left = root.join("left");
    compat::set_description(&left, "alpha.txt", "기존 설명", true).unwrap();
    app.panes[0].selected = [row(&app, 0, "alpha.txt"), row(&app, 0, "beta.txt")]
        .into_iter()
        .collect();
    app.dispatch("description", &ctx);
    let (title, message, value) = prompt_of(&app);
    assert_eq!(title, root_text(&app, "TITLE_DESCRIPT"));
    assert_eq!(
        message,
        root_text(&app, "MSG_DESCRIPT").replace("%s", "alpha.txt")
    );
    assert_eq!(value, "기존 설명", "the current comment is the default");
    answer_text(&mut app, &ctx, Some("새 설명"));
    let (_, message, value) = prompt_of(&app);
    assert_eq!(
        (message, value),
        (
            root_text(&app, "MSG_DESCRIPT").replace("%s", "beta.txt"),
            String::new()
        )
    );
    assert!(
        !app.panes[0].selected.contains(&row(&app, 0, "alpha.txt")),
        "OK unmarks the item"
    );
    assert!(app.panes[0].selected.contains(&row(&app, 0, "beta.txt")));
    answer_text(&mut app, &ctx, None);
    wait_listing(&mut app, &ctx);
    let comments = compat::read_descriptions(&left, true).unwrap();
    assert_eq!(
        comments.get("alpha.txt").map(String::as_str),
        Some("새 설명")
    );
    assert!(
        !comments.contains_key("beta.txt"),
        "Cancel stops before the second item"
    );
    // Original (skin theme): refreshing restores marks by name, so items after a cancel stay marked.
    assert!(app.panes[0].selected.contains(&row(&app, 0, "beta.txt")));
    app.panes[0].selected.clear();
    app.panes[0].cursor = row(&app, 0, "alpha.txt");
    app.dispatch("description", &ctx);
    answer_text(&mut app, &ctx, Some(""));
    wait_listing(&mut app, &ctx);
    assert!(
        !compat::read_descriptions(&left, true)
            .unwrap()
            .contains_key("alpha.txt"),
        "empty input clears the comment"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recursive_search_commands_use_exact_physical_paths_for_duplicate_basenames() {
    use super::search_dialog::{SearchOrigin, SearchResults};
    let (root, ctx, mut app) = fixture("search-command-paths", "en");
    let left = root.join("left");
    let nested_dir = left.join("folder1");
    let nested = nested_dir.join("alpha.txt");
    let top = left.join("alpha.txt");
    fs::write(&nested, b"nested").unwrap();
    compat::set_description(&left, "alpha.txt", "root comment", true).unwrap();
    compat::set_description(&nested_dir, "alpha.txt", "nested comment", true).unwrap();
    let origin = SearchOrigin::capture(&app, 0).unwrap();
    let entries = ndr::tools::search_advanced(
        &ndr::tools::SearchCriteria {
            roots: vec![left.clone()],
            name_patterns: "alpha.txt".into(),
            recursive: true,
            include_files: true,
            include_folders: false,
            ..Default::default()
        },
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(entries.len(), 2);
    app.search_done(
        origin,
        left.clone(),
        Ok(SearchResults {
            entries,
            prepared: None,
        }),
        false,
        true,
    );
    let nested_row = app.panes[0]
        .entries
        .iter()
        .position(|e| e.path == nested)
        .unwrap();
    let top_row = app.panes[0]
        .entries
        .iter()
        .position(|e| e.path == top)
        .unwrap();
    app.panes[0].cursor = nested_row;
    app.panes[0].selected = [nested_row, top_row].into_iter().collect();
    let panes = app.macro_panes();
    let selected = compat::expand_command("$(SELECTED)", &panes[0], &panes[0], &panes[1]);
    assert!(selected.contains(&format!("\"{}\"", nested.display())));
    assert!(selected.contains(&format!("\"{}\"", top.display())));
    assert_eq!(panes[0].path, nested_dir);
    LAUNCHED.with(|l| l.borrow_mut().clear());
    app.dispatch("openWithParameters", &ctx);
    answer_text(&mut app, &ctx, Some("test"));
    LAUNCHED.with(|l| {
        assert_eq!(
            l.borrow().as_slice(),
            &[(nested.clone(), "test".to_owned(), nested_dir.clone())]
        )
    });
    app.panes[0].selected = [nested_row].into_iter().collect();
    app.dispatch("description", &ctx);
    assert_eq!(prompt_of(&app).2, "nested comment");
    answer_text(&mut app, &ctx, Some("changed nested"));
    wait_listing(&mut app, &ctx);
    assert_eq!(
        compat::read_descriptions(&left, true)
            .unwrap()
            .get("alpha.txt")
            .map(String::as_str),
        Some("root comment")
    );
    assert_eq!(
        compat::read_descriptions(&nested_dir, true)
            .unwrap()
            .get("alpha.txt")
            .map(String::as_str),
        Some("changed nested")
    );
    assert_eq!(fs::read(&nested).unwrap(), b"nested");
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn open_with_parameters_uses_the_focused_item() {
    let (root, ctx, mut app) = fixture("openparams", "en");
    let left = root.join("left");
    app.panes[0].cursor = row(&app, 0, "alpha.txt");
    app.panes[0].selected = [row(&app, 0, "beta.txt")].into_iter().collect();
    app.dispatch("openWithParameters", &ctx);
    let (title, message, value) = prompt_of(&app);
    assert_eq!(title, root_text(&app, "OPEN_WITH_PARAM"));
    assert_eq!(
        message,
        root_text(&app, "MSG_OPEN_WITH_PARAM").replace("%s", "alpha.txt"),
        "focused item, not the marked one"
    );
    assert!(value.is_empty());
    answer_text(&mut app, &ctx, None);
    assert!(
        LAUNCHED.with(|l| l.borrow().is_empty()),
        "Cancel launches nothing"
    );
    app.dispatch("openWithParameters", &ctx);
    let panes = app.macro_panes();
    let expected =
        compat::expand_command("/x $(SELECTED) $(PATH2)", &panes[0], &panes[0], &panes[1]);
    assert!(
        expected.contains("beta.txt") && expected.contains("right"),
        "macros expand: {expected}"
    );
    answer_text(&mut app, &ctx, Some("/x $(SELECTED) $(PATH2)"));
    let launched = LAUNCHED.with(|l| l.borrow().clone());
    assert_eq!(
        launched,
        vec![(left.join("alpha.txt"), expected, left.clone())],
        "file, expanded parameters, listed folder"
    );

    // A folder is entered, and the same-named folder of the other pane too (case-insensitive).
    app.panes[0].selected.clear();
    app.panes[0].cursor = row(&app, 0, "folder1");
    app.dispatch("openWithParameters", &ctx);
    assert!(app.original_dialogs.is_empty(), "no prompt for a folder");
    wait_listing(&mut app, &ctx);
    assert_eq!(app.panes[0].path, left.join("folder1"));
    assert_eq!(app.panes[1].path, root.join("right").join("FOLDER1"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn korean_delete_warning_arrow_keys_keep_dialog_open_and_d_activates_delete() {
    let (root, ctx, mut app) = fixture("delete-arrow-keys", "ko");
    let left = root.join("left");
    app.panes[0].cursor = row(&app, 0, "alpha.txt");
    app.dispatch("deleteRecycle", &ctx);
    assert!(matches!(
        app.original_dialogs.last().map(|d| &d.kind),
        Some(DialogKind::DeleteWarning {
            show_delete: true,
            ..
        })
    ));
    frame(&mut app, &ctx, vec![]);
    let initial_focus = ctx
        .memory(|m| m.focused())
        .expect("default button must take keyboard focus");
    let mut focused_after_left = None;
    let mut delete_focus = None;
    for (index, direction) in [
        egui::Key::ArrowLeft,
        egui::Key::ArrowLeft,
        egui::Key::ArrowRight,
        egui::Key::ArrowRight,
    ]
    .into_iter()
    .enumerate()
    {
        frame(&mut app, &ctx, vec![key(direction)]);
        assert!(
            matches!(
                app.original_dialogs.last().map(|d| &d.kind),
                Some(DialogKind::DeleteWarning { .. })
            ),
            "arrow key {direction:?} must not close the delete confirmation"
        );
        let focused = ctx
            .memory(|m| m.focused())
            .expect("focused button after navigation");
        if index == 0 {
            assert_ne!(
                focused, initial_focus,
                "Left immediately moves focus from No to Yes"
            );
            focused_after_left = Some(focused);
        } else if index == 1 {
            assert_ne!(
                Some(focused),
                focused_after_left,
                "second Left reaches Delete button"
            );
            delete_focus = Some(focused);
        } else if index == 3 {
            assert_eq!(
                focused, initial_focus,
                "two Right presses return focus to No"
            );
        }
        assert!(
            left.join("alpha.txt").exists(),
            "arrows must not delete the file"
        );
    }
    frame(&mut app, &ctx, vec![key(egui::Key::ArrowLeft)]);
    frame(&mut app, &ctx, vec![key(egui::Key::ArrowLeft)]);
    assert_eq!(
        ctx.memory(|m| m.focused()),
        delete_focus,
        "two left presses return focus to the actual Delete widget"
    );
    frame(&mut app, &ctx, vec![key(egui::Key::ArrowLeft)]);
    assert_eq!(
        ctx.memory(|m| m.focused()),
        delete_focus,
        "Left at Delete must preserve button focus, not lose it"
    );
    frame(&mut app, &ctx, vec![key(egui::Key::D)]);
    assert!(
        app.delete_preparation.is_some() && app.original_dialogs.is_empty(),
        "bare D starts visible deletion preparation"
    );
    wait_dialog_or_job(&mut app, &ctx);
    wait_job(&mut app, &ctx);
    assert!(!left.join("alpha.txt").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn delete_warning_enter_activates_currently_focused_button_not_a_different_action() {
    let (root, ctx, mut app) = fixture("delete-keyboard-enter", "ko");
    let left = root.join("left");
    app.panes[0].cursor = row(&app, 0, "alpha.txt");
    app.dispatch("deleteRecycle", &ctx);
    frame(&mut app, &ctx, vec![]);
    // Default is No: Enter must not delete anything.
    frame(&mut app, &ctx, vec![key(egui::Key::Enter)]);
    assert!(app.original_dialogs.is_empty());
    assert!(left.join("alpha.txt").exists());

    // Left -> Yes -> Delete, then Enter should execute the focused button.
    app.dispatch("deleteRecycle", &ctx);
    frame(&mut app, &ctx, vec![]);
    frame(&mut app, &ctx, vec![key(egui::Key::ArrowLeft)]);
    let yes_focus = ctx.memory(|m| m.focused());
    frame(&mut app, &ctx, vec![key(egui::Key::ArrowLeft)]);
    assert_ne!(ctx.memory(|m| m.focused()), yes_focus);
    frame(&mut app, &ctx, vec![key(egui::Key::Enter)]);
    assert!(
        app.delete_preparation.is_some() && app.original_dialogs.is_empty(),
        "Enter activates the selected Delete button and shows preparation"
    );
    wait_dialog_or_job(&mut app, &ctx);
    wait_job(&mut app, &ctx);
    assert!(!left.join("alpha.txt").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn delete_flow_blocks_duplicates_and_discards_cancelled_scan_results() {
    let (root, ctx, mut app) = fixture("delete-single-flight", "en");
    let left = root.join("left");
    let target = left.join("owned");
    let hidden = target.join("hidden.txt");
    let other = left.join("beta.txt");
    fs::create_dir(&target).unwrap();
    fs::write(&hidden, b"hidden").unwrap();
    fs::write(target.join("plain.txt"), b"plain").unwrap();
    native::set_attributes(&hidden, false, true).unwrap();

    app.request_delete_paths(vec![target.clone()], false, None);
    let warning_serial = app.original_dialogs.last().unwrap().serial;
    for _ in 0..20 {
        app.request_delete_paths(vec![target.clone()], false, None);
        app.request_delete_paths(vec![other.clone()], false, None);
    }
    assert_eq!(app.original_dialogs.len(), 1);
    assert_eq!(app.original_dialogs.last().unwrap().serial, warning_serial);
    answer_warning(&mut app, &ctx, DeleteWarningChoice::Yes);
    let (preparing_serial, cancelled) = {
        let prep = app
            .delete_preparation
            .as_ref()
            .expect("preparation must be visible before worker result");
        (prep.serial, prep.cancel.clone())
    };
    assert!(
        !app.modal_keyboard_blocked(),
        "preparation must not block browsing"
    );
    assert!(!app.mutation_paths_available(&[hidden.clone()]));
    assert!(app.mutation_paths_available(&[other.clone()]));
    for _ in 0..20 {
        app.request_delete_paths(vec![other.clone()], false, None);
    }
    assert!(app.original_dialogs.is_empty());
    assert_eq!(
        app.delete_preparation.as_ref().unwrap().serial,
        preparing_serial
    );
    assert!(app.job.is_none() && hidden.exists());
    app.cancel_delete_preparation();
    assert!(cancelled.load(Ordering::Relaxed));
    assert!(app.original_dialogs.is_empty() && hidden.exists());

    app.request_delete_paths(vec![target.clone()], false, None);
    answer_warning(&mut app, &ctx, DeleteWarningChoice::Yes);
    let newer_serial = app.delete_preparation.as_ref().unwrap().serial;
    // Deliver an obsolete completion even if the real cancelled worker
    // already completed; it must neither remove nor replace the new modal.
    app.protected_step(super::file_commands::DeleteRun {
        scan: Some(cancelled),
        tree_target: None,
        paths: vec![target.clone()],
        items: vec![(hidden.clone(), 2)],
        total_items: Some(3),
        index: 0,
        approve_all: false,
        skipped: vec![],
    });
    assert!(app.original_dialogs.is_empty());
    assert_eq!(
        app.delete_preparation.as_ref().unwrap().serial,
        newer_serial
    );
    wait_dialog_or_job(&mut app, &ctx);
    let confirmation = app.original_dialogs.last().unwrap();
    assert!(matches!(
        &confirmation.kind,
        DialogKind::DeleteConfirm { .. }
    ));
    let confirm_serial = confirmation.serial;
    for _ in 0..20 {
        app.request_delete_paths(vec![other.clone()], false, None);
    }
    assert_eq!(app.original_dialogs.len(), 1);
    assert_eq!(app.original_dialogs.last().unwrap().serial, confirm_serial);
    assert!(hidden.exists(), "no deletion before approval");

    app.answer_dialog(DialogResult::DeleteConfirm(DeleteConfirmChoice::Yes), &ctx);
    assert!(app.original_dialogs.is_empty());
    let job_serial = app.job.as_ref().unwrap().serial;
    assert_eq!(
        app.job
            .as_ref()
            .unwrap()
            .progress
            .as_ref()
            .unwrap()
            .total_files,
        Some(3)
    );
    assert!(
        !app.modal_keyboard_blocked(),
        "actual deletion is non-modal"
    );
    for _ in 0..20 {
        app.request_delete_paths(vec![target.clone()], false, None);
    }
    assert!(app.original_dialogs.is_empty());
    assert_eq!(app.job.as_ref().unwrap().serial, job_serial);
    app.local_transfer(
        vec![other.clone()],
        root.join("right"),
        false,
        super::file_operation::TransferKind::Paste,
    );
    assert_eq!(
        app.background_jobs.len(),
        1,
        "unrelated copy is admitted during delete"
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while app.native_jobs_busy() {
        assert!(Instant::now() < deadline, "parallel delete/copy timeout");
        app.poll(&ctx);
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        fs::read(root.join("right/beta.txt")).unwrap(),
        fs::read(&other).unwrap()
    );
    wait_job(&mut app, &ctx);
    assert!(!target.exists() && other.exists());
    assert_eq!(app.job.as_ref().unwrap().files, 3);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn delete_preflight_counts_distinct_siblings_without_counting_overlapping_roots() {
    let (root, _ctx, app) = fixture("delete-sibling-count", "en");
    let left = root.join("left");
    let folder = left.join("folder1");
    let child = folder.join("owned.txt");
    fs::write(&child, b"owned").unwrap();
    let alpha = left.join("alpha.txt");
    let cancel = AtomicBool::new(false);
    let (_, total) =
        fsops::inspect_protected_delete_items(&[folder.clone(), alpha], &cancel).unwrap();
    assert_eq!(total, Some(3));
    let (_, total) = fsops::inspect_protected_delete_items(&[folder, child], &cancel).unwrap();
    assert_eq!(total, None);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn literal_ntfs_delete_ui_requires_permanent_confirmation_and_deletes_exact_file() {
    let (root, ctx, mut app) = fixture("literal-nul-delete-ui", "en");
    let path = root.join("left").join("nul");
    let mut exact = std::ffi::OsString::from(r"\\?\");
    exact.push(path.as_os_str());
    let exact = PathBuf::from(exact);
    fs::write(&exact, [7u8; 54]).unwrap();
    app.refresh(0);
    wait_listing(&mut app, &ctx);
    app.panes[0].cursor = row(&app, 0, "nul");
    app.dispatch("deleteRecycle", &ctx);
    match &app.original_dialogs[0].kind {
        DialogKind::DeleteWarning { message, .. } => assert_eq!(
            message,
            &app.delete_warning_message(DeleteWarningMode::Delete, 1, "nul"),
        ),
        _ => panic!("explicit permanent-delete confirmation expected"),
    }
    answer_warning(&mut app, &ctx, DeleteWarningChoice::No);
    assert_eq!(fs::metadata(&exact).unwrap().len(), 54);
    app.dispatch("deleteRecycle", &ctx);
    answer_warning(&mut app, &ctx, DeleteWarningChoice::Yes);
    wait_dialog_or_job(&mut app, &ctx);
    wait_job(&mut app, &ctx);
    assert!(!exact.exists());
    assert!(root.join("left").join("alpha.txt").exists());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn delete_warning_and_protected_item_confirmation() {
    let (root, ctx, mut app) = fixture("delete", "en");
    let left = root.join("left");
    // Recycle mode: only No and the Delete button are answered so nothing reaches the real Recycle Bin.
    app.panes[0].cursor = row(&app, 0, "alpha.txt");
    app.dispatch("deleteRecycle", &ctx);
    match &app.original_dialogs[0].kind {
        DialogKind::DeleteWarning {
            message,
            show_delete,
            default_button,
        } => {
            assert_eq!(
                message,
                &app.delete_warning_message(DeleteWarningMode::Recycle, 1, "alpha.txt")
            );
            assert!(
                *show_delete && *default_button == 2,
                "ShowDeleteButton / DefaultDeleteButton defaults"
            );
        }
        _ => panic!("TfDelWarning expected"),
    }
    assert_eq!(
        app.original_dialogs[0].title,
        app.language_pack.text("formDelWarning.Form.Caption", "?")
    );
    answer_warning(&mut app, &ctx, DeleteWarningChoice::No);
    assert!(
        app.job.is_none() && left.join("alpha.txt").exists(),
        "No stops"
    );
    app.dispatch("deleteRecycle", &ctx);
    // Initial focus is No (DefaultDeleteButton 2). Even with focus on a button, the letter D alone presses Delete (&D) (VCL CM_DIALOGCHAR).
    frame(&mut app, &ctx, vec![]);
    frame(&mut app, &ctx, vec![key(egui::Key::D)]);
    assert!(
        app.delete_preparation.is_some() && app.original_dialogs.is_empty(),
        "plain D starts preparation while a button has focus"
    );
    wait_dialog_or_job(&mut app, &ctx);
    wait_job(&mut app, &ctx);
    assert!(
        !left.join("alpha.txt").exists(),
        "the Delete button deletes permanently"
    );
    fs::write(left.join("alpha.txt"), "alpha.txt").unwrap();
    app.refresh(0);
    wait_listing(&mut app, &ctx);
    app.panes[0].cursor = row(&app, 0, "alpha.txt");
    app.dispatch("deleteRecycle", &ctx);
    answer_warning(&mut app, &ctx, DeleteWarningChoice::Delete);
    wait_dialog_or_job(&mut app, &ctx);
    wait_job(&mut app, &ctx);
    assert!(
        !left.join("alpha.txt").exists(),
        "the Delete button deletes permanently"
    );
    app.settings.set_flag("ShowDeleteButton", false);
    // The new list starts at the top (".."), so pick the file (".." is not a target).
    app.panes[0].cursor = row(&app, 0, "beta.txt");
    app.dispatch("deleteRecycle", &ctx);
    assert!(matches!(
        &app.original_dialogs[0].kind,
        DialogKind::DeleteWarning {
            show_delete: false,
            ..
        }
    ));
    answer_warning(&mut app, &ctx, DeleteWarningChoice::No);
    // Original miDeleteClick (0x431c04): Shift held while choosing the menu deletes permanently (always warns, even with ConfirmDelete off).
    app.settings.set_flag("ConfirmDelete", false);
    let _ = ctx.run(
        egui::RawInput {
            modifiers: egui::Modifiers::SHIFT,
            ..Default::default()
        },
        |_| {},
    );
    app.dispatch("deleteRecycle", &ctx);
    match app.original_dialogs.first().map(|d| &d.kind) {
        Some(DialogKind::DeleteWarning {
            message,
            show_delete: false,
            ..
        }) => assert_eq!(
            message,
            &app.delete_warning_message(DeleteWarningMode::Delete, 1, "beta.txt")
        ),
        other => panic!(
            "permanent delete warning expected, got {:?}",
            other.is_some()
        ),
    }
    answer_warning(&mut app, &ctx, DeleteWarningChoice::No);
    let _ = ctx.run(egui::RawInput::default(), |_| {});
    app.settings.set_flag("ConfirmDelete", true);

    // Permanent delete: always warns (even with delconfirm off), no Delete button, then one TfDelConfirm per protected item.
    app.settings.set_flag("ConfirmDelete", false);
    let tree = left.join("tree");
    fs::create_dir_all(tree.join("keep")).unwrap();
    fs::write(tree.join("keep/hidden.txt"), b"h").unwrap();
    fs::write(tree.join("ro.txt"), b"r").unwrap();
    fs::write(tree.join("plain.txt"), b"p").unwrap();
    native::set_attributes(&tree.join("keep/hidden.txt"), false, true).unwrap();
    native::set_attributes(&tree.join("ro.txt"), true, false).unwrap();
    native::set_attributes(&left.join("gamma.log"), true, false).unwrap();
    app.refresh(0);
    wait_listing(&mut app, &ctx);
    app.panes[0].selected = [row(&app, 0, "tree"), row(&app, 0, "gamma.log")]
        .into_iter()
        .collect();
    app.dispatch("deletePermanent", &ctx);
    match &app.original_dialogs[0].kind {
        DialogKind::DeleteWarning {
            message,
            show_delete,
            ..
        } => {
            assert_eq!(
                message,
                &app.delete_warning_message(DeleteWarningMode::Delete, 2, "tree")
            );
            assert!(!show_delete);
        }
        _ => panic!("TfDelWarning expected"),
    }
    answer_warning(&mut app, &ctx, DeleteWarningChoice::Yes);
    let mut asked = Vec::new();
    loop {
        wait_dialog_or_job(&mut app, &ctx);
        let Some(dialog) = app.original_dialogs.first() else {
            break;
        };
        let DialogKind::DeleteConfirm {
            message,
            attributes,
        } = &dialog.kind
        else {
            panic!("TfDelConfirm expected")
        };
        assert_eq!(
            dialog.title,
            app.language_pack.text("formDelConfirm.Form.Caption", "?")
        );
        let (message, attributes) = (message.clone(), attributes.clone());
        let choice = if message.contains("hidden.txt") {
            assert_eq!(
                attributes,
                root_text(&app, "HAS_ATTRIBUTES").replace("%s", &root_text(&app, "HIDDEN"))
            );
            DeleteConfirmChoice::No
        } else if message.contains("ro.txt") {
            assert_eq!(
                attributes,
                root_text(&app, "HAS_ATTRIBUTES").replace("%s", &root_text(&app, "READONLY"))
            );
            DeleteConfirmChoice::Yes
        } else {
            DeleteConfirmChoice::Yes
        };
        let path = message.lines().next().unwrap().to_owned();
        assert_eq!(
            message,
            root_text(&app, "QUE_DELCONFIRM").replace("%s", &path),
            "QUE_DELCONFIRM with the full path"
        );
        asked.push(path);
        app.answer_dialog(DialogResult::DeleteConfirm(choice), &ctx);
    }
    assert_eq!(asked.len(), 3, "{asked:?}");
    wait_job(&mut app, &ctx);
    assert!(
        tree.join("keep/hidden.txt").exists() && tree.join("keep").is_dir() && tree.is_dir(),
        "No keeps the item and its parents"
    );
    assert!(
        !tree.join("ro.txt").exists()
            && !tree.join("plain.txt").exists()
            && !left.join("gamma.log").exists()
    );

    // Yes to All approves the rest without asking again.
    for name in ["a.txt", "b.txt"] {
        fs::write(left.join(name), b"x").unwrap();
        native::set_attributes(&left.join(name), true, false).unwrap();
    }
    app.refresh(0);
    wait_listing(&mut app, &ctx);
    app.panes[0].selected = [row(&app, 0, "a.txt"), row(&app, 0, "b.txt")]
        .into_iter()
        .collect();
    app.dispatch("deletePermanent", &ctx);
    answer_warning(&mut app, &ctx, DeleteWarningChoice::Yes);
    wait_dialog_or_job(&mut app, &ctx);
    // Original TfDelConfirm: btnAll with tab order 0 has the initial focus, so Enter = yes to all.
    assert!(matches!(
        app.original_dialogs.first().map(|d| &d.kind),
        Some(DialogKind::DeleteConfirm { .. })
    ));
    frame(&mut app, &ctx, vec![]);
    frame(&mut app, &ctx, vec![key(egui::Key::Enter)]);
    frame(&mut app, &ctx, vec![]);
    assert!(
        app.original_dialogs.is_empty(),
        "no second question after Yes to All"
    );
    wait_job(&mut app, &ctx);
    assert!(!left.join("a.txt").exists() && !left.join("b.txt").exists());
    // Original TfDelConfirm: Esc does nothing (no Cancel button); closing it (0x10) stops the whole delete.
    for name in ["c.txt", "d.txt"] {
        fs::write(left.join(name), b"x").unwrap();
        native::set_attributes(&left.join(name), true, false).unwrap();
    }
    app.refresh(0);
    wait_listing(&mut app, &ctx);
    app.panes[0].selected = [row(&app, 0, "c.txt"), row(&app, 0, "d.txt")]
        .into_iter()
        .collect();
    app.dispatch("deletePermanent", &ctx);
    answer_warning(&mut app, &ctx, DeleteWarningChoice::Yes);
    wait_dialog_or_job(&mut app, &ctx);
    frame(&mut app, &ctx, vec![]);
    frame(&mut app, &ctx, vec![key(egui::Key::Escape)]);
    frame(&mut app, &ctx, vec![]);
    assert!(
        matches!(
            app.original_dialogs.first().map(|d| &d.kind),
            Some(DialogKind::DeleteConfirm { .. })
        ),
        "Esc keeps TfDelConfirm open"
    );
    app.answer_dialog(
        DialogResult::DeleteConfirm(DeleteConfirmChoice::Cancel),
        &ctx,
    );
    frame(&mut app, &ctx, vec![]);
    assert!(
        app.original_dialogs.is_empty() && app.job.as_ref().is_none_or(|job| job.finished),
        "closing the window starts no delete"
    );
    wait_job(&mut app, &ctx);
    assert!(left.join("c.txt").exists() && left.join("d.txt").exists());
    for name in ["c.txt", "d.txt"] {
        let _ = native::set_attributes(&left.join(name), false, false);
    }
    let _ = native::set_attributes(&tree.join("keep/hidden.txt"), false, false);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shred_always_warns_without_the_delete_button() {
    let (root, ctx, mut app) = fixture("shred", "ko");
    let left = root.join("left");
    app.settings.set_flag("ConfirmDelete", false);
    app.panes[0].cursor = row(&app, 0, "beta.txt");
    app.dispatch("shred", &ctx);
    match &app.original_dialogs[0].kind {
        DialogKind::DeleteWarning {
            message,
            show_delete,
            ..
        } => {
            assert_eq!(
                message,
                &app.delete_warning_message(DeleteWarningMode::Shred, 1, "beta.txt")
            );
            assert!(!show_delete);
        }
        _ => panic!("TfDelWarning expected"),
    }
    answer_warning(&mut app, &ctx, DeleteWarningChoice::No);
    assert!(left.join("beta.txt").exists());
    app.dispatch("shred", &ctx);
    answer_warning(&mut app, &ctx, DeleteWarningChoice::Yes);
    wait_job(&mut app, &ctx);
    assert!(!left.join("beta.txt").exists());
    assert!(
        fs::read_dir(&left)
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().starts_with(".ndr-shred-")),
        "no leftover temporary name"
    );
    // The empty right pane has nothing to shred.
    fs::remove_dir(root.join("right/FOLDER1")).unwrap();
    app.refresh(1);
    wait_listing(&mut app, &ctx);
    app.active = 1;
    app.dispatch("shred", &ctx);
    assert_eq!(app.msgboxes[0].text, "완전 삭제할 항목을 선택하세요.");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn original_dialogs_draw_and_answer_from_the_keyboard() {
    let (root, ctx, mut app) = fixture("keyboard", "ko");
    let got = std::rc::Rc::new(RefCell::new(None::<Option<String>>));
    let sink = got.clone();
    app.prompt(
        "제목",
        "<b>굵게</b> 안내",
        "기본값",
        None,
        false,
        move |_, value, _| *sink.borrow_mut() = Some(value),
    );
    frame(&mut app, &ctx, vec![]);
    frame(&mut app, &ctx, vec![]);
    frame(&mut app, &ctx, vec![key(egui::Key::Enter)]);
    assert_eq!(
        *got.borrow(),
        Some(Some("기본값".to_string())),
        "Enter is OK"
    );
    let sink = got.clone();
    app.prompt("제목", "안내", "", None, false, move |_, value, _| {
        *sink.borrow_mut() = Some(value)
    });
    frame(&mut app, &ctx, vec![]);
    frame(&mut app, &ctx, vec![key(egui::Key::Escape)]);
    assert_eq!(*got.borrow(), Some(None), "Esc is Cancel");

    // TfRename drops typed forbidden characters.
    app.panes[0].selected.clear();
    app.panes[0].cursor = row(&app, 0, "gamma.log");
    app.dispatch("rename", &ctx);
    frame(&mut app, &ctx, vec![]);
    frame(&mut app, &ctx, vec![egui::Event::Text("x:y*z".into())]);
    assert!(
        matches!(&app.original_dialogs[0].kind, DialogKind::Rename { name, .. } if name == "xyz"),
        "typed text replaces the selection without \\/:*?\"<>|"
    );
    app.answer_dialog(DialogResult::Rename(None), &ctx);
    wait_listing(&mut app, &ctx);

    // The delete warning and the protected-item confirmation draw with the warning icon.
    app.delete_warning(DeleteWarningMode::Recycle, 3, "x", |_, _, _| {});
    frame(&mut app, &ctx, vec![]);
    frame(&mut app, &ctx, vec![key(egui::Key::Escape)]);
    assert!(app.original_dialogs.is_empty(), "Esc answers No");
    app.delete_confirm("C:\\x\n...", "attributes", |_, _, _| {});
    frame(&mut app, &ctx, vec![]);
    app.answer_dialog(DialogResult::DeleteConfirm(DeleteConfirmChoice::No), &ctx);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn attribute_form_reads_literal_names_and_stale_confirmation_is_inert() {
    use super::original_dialogs::{AttributeAction, AttributeForm};
    let (root, ctx, mut app) = fixture("attribute-literal-and-stale", "en");
    let left = root.join("left");
    let normal = left.join("tail");
    let literal = left.join("tail.");
    let mut exact = std::ffi::OsString::from(r"\\?\");
    exact.push(literal.as_os_str());
    let exact = PathBuf::from(exact);
    fs::write(&normal, b"ordinary").unwrap();
    fs::write(&exact, b"exact").unwrap();
    ndr::tools::set_attributes(&literal, 3).unwrap();
    let form = AttributeForm::new(&literal);
    assert_eq!((form.read_only, form.hidden), (Some(true), Some(true)));
    let ordinary = AttributeForm::new(&normal);
    assert_eq!(
        (ordinary.read_only, ordinary.hidden),
        (Some(false), Some(false))
    );
    assert_eq!(AttributeForm::new(&left.join("missing")).read_only, None);
    app.refresh(0);
    wait_listing(&mut app, &ctx);
    app.panes[0].cursor = row(&app, 0, "alpha.txt");
    app.panes[0].selected.clear();
    app.dispatch("attributes", &ctx);
    app.edit_attribute_form(|form| form.hidden = Some(true));
    app.navigate(0, root.join("right"), false);
    wait_listing(&mut app, &ctx);
    app.submit_attributes(AttributeAction::Apply, &ctx);
    app.poll(&ctx);
    assert_eq!(
        ndr::tools::attributes(&left.join("alpha.txt")).unwrap() & 2,
        0
    );
    assert!(app.original_dialogs.is_empty());
    assert_eq!(fs::read(&normal).unwrap(), b"ordinary");
    assert_eq!(fs::read(&exact).unwrap(), b"exact");
    ndr::tools::set_readonly(&literal, false).unwrap();
    fs::remove_file(&exact).unwrap();
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recursive_attribute_skip_unmarks_only_the_exact_search_hit() {
    use super::original_dialogs::AttributeAction;
    use super::search_dialog::{SearchOrigin, SearchResults};
    let (root, ctx, mut app) = fixture("attribute-search-marks", "en");
    let left = root.join("left");
    let nested = left.join("folder1/alpha.txt");
    fs::write(&nested, b"nested").unwrap();
    let origin = SearchOrigin::capture(&app, 0).unwrap();
    let entries = ndr::tools::search_advanced(
        &ndr::tools::SearchCriteria {
            roots: vec![left.clone()],
            name_patterns: "alpha.txt".into(),
            recursive: true,
            include_files: true,
            include_folders: false,
            ..Default::default()
        },
        &AtomicBool::new(false),
    )
    .unwrap();
    app.search_done(
        origin,
        left,
        Ok(SearchResults {
            entries,
            prepared: None,
        }),
        false,
        true,
    );
    assert_eq!(app.panes[0].entries.len(), 2);
    app.panes[0].selected = [0, 1].into_iter().collect();
    app.dispatch("attributes", &ctx);
    app.submit_attributes(AttributeAction::Skip, &ctx);
    assert!(matches!(
        app.original_dialogs.last().map(|d| &d.kind),
        Some(DialogKind::Attributes(_))
    ));
    app.submit_attributes(AttributeAction::Cancel, &ctx);
    assert_eq!(
        app.panes[0].selected.iter().copied().collect::<Vec<_>>(),
        vec![1]
    );
    wait_listing(&mut app, &ctx);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn attribute_window_asks_per_item_like_changeattributesasync() {
    use std::os::windows::fs::MetadataExt;
    let (root, ctx, mut app) = fixture("attributes", "ko");
    let left = root.join("left");
    let attributes = |name: &str| fs::metadata(left.join(name)).unwrap().file_attributes();
    let wait_dialog = |app: &mut App, ctx: &egui::Context| {
        let end = Instant::now() + Duration::from_secs(10);
        let generations: Vec<u64> = app.panes.iter().map(|p| p.generation).collect();
        while app.original_dialogs.is_empty()
            && app.panes.iter().all(|p| !p.loading)
            && app
                .panes
                .iter()
                .map(|p| p.generation)
                .eq(generations.iter().copied())
        {
            assert!(Instant::now() < end, "attribute apply timeout");
            app.poll(ctx);
            thread::sleep(Duration::from_millis(5));
        }
    };
    native::set_attributes(&left.join("beta.txt"), true, false).unwrap();
    app.panes[0].selected = [
        row(&app, 0, "alpha.txt"),
        row(&app, 0, "beta.txt"),
        row(&app, 0, "gamma.log"),
    ]
    .into_iter()
    .collect();
    app.dispatch("attributes", &ctx);
    let dialog = &app.original_dialogs[0];
    assert_eq!(
        dialog.title,
        app.language_pack.text("formChangeAttr.Form.Caption", "?")
    );
    // Original FUN_0041a0e8: checkboxes = that item's attributes (two states), date and time = that item's modification time.
    let alpha_time = chrono::DateTime::<chrono::Local>::from(
        fs::metadata(left.join("alpha.txt"))
            .unwrap()
            .modified()
            .unwrap(),
    );
    let archive = attributes("alpha.txt") & 0x20 != 0;
    assert!(
        matches!(&dialog.kind, DialogKind::Attributes(form) if form.path.ends_with("alpha.txt") && form.read_only == Some(false) && form.archive == Some(archive) && form.hidden == Some(false) && form.apply_to_folders && form.date == alpha_time.date_naive())
    );
    frame(&mut app, &ctx, vec![]);
    // OK on the first item: read-only on, time 2020-01-02 03:04:05.
    app.edit_attribute_form(|form| {
        form.change_time = true;
        form.read_only = Some(true);
        form.date = chrono::NaiveDate::from_ymd_opt(2020, 1, 2).unwrap();
        form.time = chrono::NaiveTime::from_hms_opt(3, 4, 5).unwrap();
    });
    app.submit_attributes(super::original_dialogs::AttributeAction::Apply, &ctx);
    wait_dialog(&mut app, &ctx);
    assert!(
        matches!(&app.original_dialogs[0].kind, DialogKind::Attributes(form) if form.path.ends_with("beta.txt") && form.read_only == Some(true)),
        "next item shows its own attributes"
    );
    assert_eq!(attributes("alpha.txt") & 1, 1);
    let expected = chrono::NaiveDate::from_ymd_opt(2020, 1, 2)
        .unwrap()
        .and_hms_opt(3, 4, 5)
        .unwrap()
        .and_local_timezone(chrono::Local)
        .earliest()
        .unwrap();
    assert_eq!(
        fs::metadata(left.join("alpha.txt"))
            .unwrap()
            .modified()
            .unwrap(),
        std::time::SystemTime::from(expected)
    );
    // Esc skips the second item; All applies to the rest.
    frame(&mut app, &ctx, vec![]);
    frame(&mut app, &ctx, vec![key(egui::Key::Escape)]);
    assert!(
        matches!(&app.original_dialogs[0].kind, DialogKind::Attributes(form) if form.path.ends_with("gamma.log"))
    );
    app.edit_attribute_form(|form| form.hidden = Some(true));
    // Original TntFormKeyDown (0x41a2f4): End = btnAll.Click (all remaining items).
    frame(&mut app, &ctx, vec![key(egui::Key::End)]);
    wait_dialog(&mut app, &ctx);
    wait_listing(&mut app, &ctx);
    assert!(app.original_dialogs.is_empty());
    assert!(
        app.panes[0].selected.is_empty(),
        "applied and skipped items are unmarked (Select(i, false))"
    );
    assert_eq!(attributes("beta.txt") & 3, 1, "skipped: still read-only");
    let _ = native::set_attributes(&left.join("beta.txt"), false, false);
    assert_eq!(attributes("gamma.log") & 2, 2);
    assert_eq!(
        app.status,
        "2개 항목의 속성을 변경하고 1개 항목을 건너뛰었습니다."
    );
    let _ = native::set_attributes(&left.join("alpha.txt"), false, false);
    let _ = native::set_attributes(&left.join("gamma.log"), false, false);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn split_and_join_windows_follow_the_csharp_flows() {
    let (root, ctx, mut app) = fixture("splitjoin", "ko");
    let left = root.join("left");
    let payload: Vec<u8> = (0..3000u32).map(|i| (i % 7) as u8).collect();
    fs::write(left.join("big.bin"), &payload).unwrap();
    app.refresh(0);
    wait_listing(&mut app, &ctx);
    // Original miSplitFileClick: does nothing when the cursor item is not a file (no notice).
    app.panes[0].cursor = row(&app, 0, "folder1");
    app.dispatch("split", &ctx);
    assert!(app.msgboxes.is_empty() && app.original_dialogs.is_empty());
    app.panes[0].cursor = row(&app, 0, "big.bin");
    app.dispatch("split", &ctx);
    assert_eq!(
        app.original_dialogs[0].title,
        app.language_pack.text("formFileSplit.Form.Caption", "?")
    );
    assert!(
        matches!(&app.original_dialogs[0].kind, DialogKind::Split(form) if form.size == "720 KB" && Path::new(&form.path) == left)
    );
    frame(&mut app, &ctx, vec![]);
    app.edit_dialog_kind(|kind| {
        if let DialogKind::Split(form) = kind {
            form.size = "0".into()
        }
    });
    app.submit_split_or_join(&ctx);
    assert_eq!(
        app.msgboxes[0].text,
        "분할 크기를 입력하세요. 예: 1440 KB 또는 100 MB."
    );
    app.answer_message_box(1, &ctx);
    app.edit_dialog_kind(|kind| {
        if let DialogKind::Split(form) = kind {
            form.size = "1 KB".into()
        }
    });
    app.submit_split_or_join(&ctx);
    wait_job(&mut app, &ctx);
    for part in ["big.001", "big.002", "big.003", "big.crc"] {
        assert!(left.join(part).is_file(), "{part}");
    }
    assert_eq!(app.status, "3개 조각 파일을 만들었습니다.");
    // Original miJoinFileClick: marked items (otherwise the cursor item) fill lbFiles. The name is the original name from the .crc file.
    let mark_parts = |app: &mut App| {
        app.panes[0].selected = ["big.001", "big.002", "big.003"]
            .iter()
            .map(|n| row(app, 0, n))
            .collect()
    };
    mark_parts(&mut app);
    app.dispatch("join", &ctx);
    match &app.original_dialogs[0].kind {
        DialogKind::Join(form) => {
            assert_eq!(
                form.files
                    .iter()
                    .map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
                ["big.001", "big.002", "big.003"]
            );
            assert_eq!(form.name, "big.bin");
        }
        _ => panic!("join window expected"),
    }
    frame(&mut app, &ctx, vec![]);
    app.submit_split_or_join(&ctx);
    assert!(
        app.msgboxes[0]
            .text
            .starts_with("같은 이름의 파일이 이미 있어 합치지 않았습니다."),
        "an existing result is never replaced"
    );
    app.answer_message_box(1, &ctx);
    mark_parts(&mut app);
    app.dispatch("join", &ctx);
    app.edit_dialog_kind(|kind| {
        if let DialogKind::Join(form) = kind {
            form.name = "joined.bin".into()
        }
    });
    app.submit_split_or_join(&ctx);
    assert!(
        app.panes[0].selected.is_empty(),
        "OK takes the marks (CopySelection + ClearSelection)"
    );
    wait_job(&mut app, &ctx);
    assert_eq!(fs::read(left.join("joined.bin")).unwrap(), payload);
    assert_eq!(app.status, "3개 파일을 합쳤습니다.");
    // With no marks and no cursor item (a folder), nothing happens.
    app.panes[0].selected.clear();
    app.panes[0].cursor = row(&app, 0, "folder1");
    app.dispatch("join", &ctx);
    assert!(app.original_dialogs.is_empty() && app.msgboxes.is_empty());
    fs::remove_dir_all(root).unwrap();
}

thread_local! {
    static SAVE_TARGET: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}
fn pick_save_target(
    _: &str,
    _: Option<&Path>,
    _: &str,
    _: &[(&str, &str)],
    _: &str,
    _: bool,
) -> Option<PathBuf> {
    SAVE_TARGET.with(|t| t.borrow().clone())
}

fn wait_export(app: &mut App, ctx: &egui::Context) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while app
        .original_dialogs
        .last()
        .is_some_and(|d| matches!(&d.kind, DialogKind::ListExport(form) if form.saving.is_some()))
    {
        assert!(Instant::now() < deadline, "export timeout");
        app.poll_list_export(ctx);
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn localized_file_list_exports_unicode_csv_and_selected_columns() {
    use ndr::list_export::{Columns, Field, Format};
    let (root, ctx, mut app) = fixture("localized-listexport", "ja");
    let filename = "\u{76ee}\u{9332}.txt";
    fs::write(root.join("left").join(filename), b"payload").unwrap();
    app.refresh(0);
    wait_listing(&mut app, &ctx);
    app.panes[0].selected = [row(&app, 0, filename)].into_iter().collect();
    app.save_dialog = pick_save_target;
    SAVE_TARGET.with(|t| *t.borrow_mut() = Some(root.join("localized")));
    app.dispatch("saveList", &ctx);
    assert_eq!(
        app.original_dialogs[0].title,
        app.language_pack
            .primary_raw("formSaveList.Form.Caption")
            .unwrap()
    );
    frame(&mut app, &ctx, vec![]);
    app.edit_dialog_kind(|kind| {
        if let DialogKind::ListExport(form) = kind {
            form.columns = Columns {
                size: true,
                date: false,
                time: false,
                ..Default::default()
            };
            form.format = Format::Csv;
            form.columns_changed();
            assert_eq!(form.columns.fields(), [Field::Name, Field::Size]);
            assert_eq!(form.cell(0, Field::Name), filename);
        }
    });
    app.submit_list_export(&ctx);
    wait_export(&mut app, &ctx);
    let exported = fs::read_to_string(root.join("localized.csv")).unwrap();
    assert!(exported.starts_with('\u{feff}'));
    assert!(
        exported.contains(&format!("{filename},7\r\n")),
        "{exported}"
    );
    assert!(app.original_dialogs.is_empty() && app.panes[0].selected.is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn list_export_table_formats_sort_edits_and_preserves_source_files() {
    use ndr::list_export::{Columns, Field, Format};
    let (root, ctx, mut app) = fixture("listexport", "en");
    let left = root.join("left");
    compat::set_description(&left, "beta.txt", "comma, \"quoted\"", true).unwrap();
    app.refresh(0);
    wait_listing(&mut app, &ctx);
    app.save_dialog = pick_save_target;
    let count = app.panes[0]
        .entries
        .iter()
        .filter(|e| !e.drive && !e.is_parent())
        .count();
    let mut expected = Vec::new();
    // Export all rows with one identical ordering and column model in all
    // formats, including a sparse edit that must not rename a real file.
    for format in Format::ALL {
        app.dispatch("saveList", &ctx);
        assert_eq!(
            app.original_dialogs[0].title,
            app.language_pack.text("formSaveList.Form.Caption", "?")
        );
        frame(&mut app, &ctx, vec![]);
        app.edit_dialog_kind(|kind| {
            if let DialogKind::ListExport(form) = kind {
                assert_eq!(form.rows.len(), count);
                form.columns = Columns {
                    size: false,
                    date: false,
                    time: false,
                    description: true,
                    ..Default::default()
                };
                form.columns_changed();
                form.format = format;
                let beta = form
                    .rows
                    .iter()
                    .position(|r| r.file_name() == "beta.txt")
                    .unwrap();
                form.edits
                    .insert((beta, Field::Name), "renamed, \u{97d3}\u{ae00}.txt".into());
                form.edits.insert(
                    (beta, Field::Description),
                    "<script> & \"quoted\"\nsecond line".into(),
                );
                form.sort_preview(0);
                form.sort_preview(0);
                assert_eq!(form.grid.sort, Some((0, true)));
                let rows = form
                    .grid
                    .order
                    .iter()
                    .map(|&r| form.cell(r, Field::Name))
                    .collect::<Vec<_>>();
                assert!(
                    rows.windows(2)
                        .all(|p| p[0].to_lowercase() >= p[1].to_lowercase())
                );
                if expected.is_empty() {
                    expected = rows;
                } else {
                    assert_eq!(expected, rows);
                }
            }
        });
        let target = root.join(format!("report-{}", format.extension()));
        SAVE_TARGET.with(|t| *t.borrow_mut() = Some(target.clone()));
        app.submit_list_export(&ctx);
        wait_export(&mut app, &ctx);
        assert!(app.original_dialogs.is_empty() && app.msgboxes.is_empty());
        let saved = fs::read_to_string(target.with_extension(format.extension())).unwrap();
        assert!(saved.contains("renamed, \u{97d3}\u{ae00}.txt"));
        assert!(!saved.contains("beta.txt"));
        let first = match format {
            Format::Csv => saved.find(&expected[0]).unwrap(),
            Format::Xml => saved
                .find(&format!("<name>{}</name>", expected[0]))
                .unwrap(),
            Format::Html => saved
                .find(&format!("<td class=\"name\">{}</td>", expected[0]))
                .unwrap(),
        };
        assert!(first < saved.rfind(expected.last().unwrap()).unwrap());
        if format == Format::Csv {
            assert!(saved.starts_with('\u{feff}'));
            assert!(saved.contains(
                "\"renamed, \u{97d3}\u{ae00}.txt\",\"<script> & \"\"quoted\"\"\nsecond line\"\r\n"
            ));
        } else {
            assert!(!saved.contains("<script>"));
            assert!(saved.contains("&lt;script&gt; &amp; &quot;quoted&quot;"));
        }
        assert_eq!(fs::read(left.join("beta.txt")).unwrap(), b"beta.txt");
        assert_eq!(
            app.settings.text_ref("ListExportFormat", ""),
            format.extension()
        );
    }
    // Native save cancellation retains the historical confirmation
    // semantics, but creates no output. Empty selections stay protected.
    app.panes[0].selected = [row(&app, 0, "beta.txt")].into_iter().collect();
    app.dispatch("saveList", &ctx);
    app.edit_dialog_kind(|kind| {
        if let DialogKind::ListExport(form) = kind {
            assert_eq!(form.rows.len(), 1);
            assert_eq!(form.format, Format::Html);
        }
    });
    SAVE_TARGET.with(|t| *t.borrow_mut() = None);
    app.submit_list_export(&ctx);
    assert!(app.original_dialogs.is_empty() && app.panes[0].selected.is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn list_export_save_error_keeps_preview_and_existing_data() {
    let (root, ctx, mut app) = fixture("listexport-failure", "ko");
    app.save_dialog = pick_save_target;
    app.dispatch("saveList", &ctx);
    let occupied = root.join("occupied.csv");
    fs::create_dir(&occupied).unwrap();
    fs::write(occupied.join("sentinel"), b"keep").unwrap();
    SAVE_TARGET.with(|t| *t.borrow_mut() = Some(occupied.clone()));
    app.submit_list_export(&ctx);
    wait_export(&mut app, &ctx);
    assert_eq!(fs::read(occupied.join("sentinel")).unwrap(), b"keep");
    assert_eq!(app.original_dialogs.len(), 1);
    assert_eq!(app.msgboxes.len(), 1);
    assert!(!fs::read_dir(&root).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".ndr-save-")
    }));
    app.msgboxes.clear();
    SAVE_TARGET.with(|t| *t.borrow_mut() = Some(root.join("retry")));
    app.submit_list_export(&ctx);
    wait_export(&mut app, &ctx);
    assert!(app.original_dialogs.is_empty() && root.join("retry.csv").is_file());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn list_export_new_captions_exist_in_all_primary_catalogs() {
    let directory = resource_dir().join("Languages");
    let codes = compat::available_codes(&directory);
    assert_eq!(codes.len(), 40);
    for code in codes {
        let lang = compat::Language::load(&directory, &code);
        for key in [
            "RadioGroup.rgFormat",
            "GroupBox.gbPreview",
            "Caption.btnEdit",
            "Caption.lSaving",
        ] {
            let value = lang
                .primary_raw(&format!("formSaveList.{key}"))
                .unwrap_or_else(|| panic!("{code}/{key}"));
            assert!(!value.trim().is_empty() && !value.contains('\u{fffd}'));
        }
    }
}

#[test]
fn f12_shortcut_window_closes_on_escape_without_search_focus() {
    // Original TntFormShortCut (0x455a54): while the form is active, Esc (0x1b) closes it regardless of focus.
    let (root, ctx, mut app) = fixture("shortcuts-esc", "en");
    app.dispatch("shortcuts", &ctx);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1400.0, 850.0));
    let run = |app: &mut App, events: Vec<egui::Event>| {
        let _ = ctx.run(
            egui::RawInput {
                events,
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| app.shortcut_window_ui(ctx),
        );
    };
    run(&mut app, vec![]);
    run(&mut app, vec![]);
    let area = ctx
        .memory(|m| m.area_rect(egui::Id::new("ndr-shortcut-window")))
        .expect("window area");
    // Click the lower part of the list, not the search field, to remove the search field focus.
    let point = egui::pos2(area.center().x, area.bottom() - 30.0);
    let click = |pressed| egui::Event::PointerButton {
        pos: point,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    run(
        &mut app,
        vec![egui::Event::PointerMoved(point), click(true)],
    );
    run(&mut app, vec![click(false)]);
    assert!(app.shortcut_window.is_some());
    assert!(
        ctx.memory(|m| m.focused()).is_none(),
        "the search box lost focus"
    );
    run(&mut app, vec![key(egui::Key::Escape)]);
    assert!(
        app.shortcut_window.is_none(),
        "Esc closes the active F12 window"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f12_shortcut_window_edits_the_double_clicked_line() {
    let (root, ctx, mut app) = fixture("shortcuts", "en");
    app.dispatch("shortcuts", &ctx);
    app.dispatch("shortcuts", &ctx);
    assert!(app.shortcut_window.is_some(), "one window");
    let rows = app.shortcut_rows("");
    assert_eq!(
        rows.len(),
        app.shortcut_lines().len(),
        "every shortcut.ini line"
    );
    let row = app
        .shortcut_rows("findnext")
        .into_iter()
        .next()
        .expect("FindNext line");
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 850.0),
        )),
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| app.shortcut_window_ui(ctx));
    app.edit_shortcut(row.clone());
    assert_eq!(
        app.original_dialogs[0].title,
        app.language_pack.text("formEditShortCut.Form.Caption", "?")
    );
    frame(&mut app, &ctx, vec![]);
    let ctrl_shift = egui::Modifiers {
        ctrl: true,
        shift: true,
        ..egui::Modifiers::NONE
    };
    let press = egui::Event::Key {
        key: egui::Key::K,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: ctrl_shift,
    };
    frame(&mut app, &ctx, vec![press]);
    assert!(
        matches!(&app.original_dialogs[0].kind, DialogKind::EditShortcut(form) if form.text == "Ctrl+Shift+K"),
        "the pressed key becomes the text"
    );
    frame(&mut app, &ctx, vec![key(egui::Key::Escape)]);
    assert!(
        matches!(&app.original_dialogs[0].kind, DialogKind::EditShortcut(form) if form.text == "Escape"),
        "Esc is captured, it does not close"
    );
    app.edit_dialog_kind(|kind| {
        if let DialogKind::EditShortcut(form) = kind {
            form.text = "Ctrl+Shift+K".into()
        }
    });
    app.answer_dialog(
        DialogResult::EditShortcut(Some("Ctrl+Shift+K".into())),
        &ctx,
    );
    let stored = app.settings.text("OriginalShortcutMapText", "");
    assert!(
        stored.starts_with("NEXUSFILESHORTCUT1.0\r\n"),
        "saved with the header"
    );
    let lines = app.shortcut_lines();
    assert_eq!(lines[row.index], format!("{}=Ctrl+Shift+K", row.name));
    assert_eq!(app.shortcut_rows("").len(), rows.len());
    assert!(
        root.join("profile").join("settings.json").is_file(),
        "saved to the isolated profile"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn narrow_shortcut_window_remains_scrollable_after_resize() {
    let (root, ctx, mut app) = fixture("shortcuts-resize-scroll", "en");
    let captions: Vec<_> = app
        .shortcut_rows("")
        .into_iter()
        .map(|r| r.caption)
        .collect();
    assert!(captions.len() >= 100);
    let first = &captions[0];
    app.show_shortcut_window();
    let mut time = 0.0;
    let mut run = |app: &mut App, width, height, events| {
        time += 0.1;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, height),
                )),
                time: Some(time),
                predicted_dt: 0.1,
                events,
                ..Default::default()
            },
            |ctx| app.shortcut_window_ui(ctx),
        );
        fn collect(shape: &egui::epaint::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Vec(shapes) => {
                    for s in shapes {
                        collect(s, texts);
                    }
                }
                egui::epaint::Shape::Text(text) => texts.push(text.galley.job.text.clone()),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for item in &out.shapes {
            collect(&item.shape, &mut texts);
        }
        texts
    };
    for _ in 0..4 {
        run(&mut app, 1400.0, 850.0, vec![]);
    }
    let mut initial = Vec::new();
    for _ in 0..4 {
        initial = run(&mut app, 320.0, 250.0, vec![]);
    }
    assert!(initial.iter().any(|s| s == first));
    let area = ctx
        .memory(|m| m.area_rect(egui::Id::new("ndr-shortcut-window")))
        .unwrap();
    assert!(
        area.left() >= -1.0
            && area.right() <= 321.0
            && area.top() >= -1.0
            && area.bottom() <= 251.0,
        "{area:?}"
    );
    let pointer = egui::pos2(area.center().x, area.bottom() - 20.0);
    run(
        &mut app,
        320.0,
        250.0,
        vec![
            egui::Event::PointerMoved(pointer),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -600.0),
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    let mut scrolled = Vec::new();
    for _ in 0..8 {
        scrolled = run(&mut app, 320.0, 250.0, vec![]);
    }
    assert!(
        !scrolled.iter().any(|s| s == first),
        "scroll must advance the virtualized list"
    );
    assert!(
        scrolled.iter().any(|s| captions.contains(s)),
        "the list still renders after scrolling"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch7562_live_shortcut_map_is_shared_by_editor_menus_and_dispatch() {
    let (root, ctx, mut app) = fixture("live-shortcut-map", "en");
    let before = app.shortcut_map();
    assert!(Arc::ptr_eq(&before, &app.shortcut_map()));
    let mut custom = (*before).clone();
    custom.set_binding("miRename", "Ctrl+Shift+K").unwrap();
    custom
        .set_binding("miNDRCreateVault", "Ctrl+Alt+K")
        .unwrap();
    app.settings
        .set_text("OriginalShortcutMapText", custom.to_text());
    let live = app.shortcut_map();
    assert!(!Arc::ptr_eq(&before, &live));
    assert!(Arc::ptr_eq(&live, &app.shortcut_map()));
    assert_eq!(App::menu_shortcut_text("rename", &live), "Ctrl+Shift+K");
    assert_eq!(
        App::list_menu_shortcut("rename", false, &live),
        "Ctrl+Shift+K"
    );
    assert_eq!(
        App::list_menu_shortcut("rename", true, &live),
        "Ctrl+Shift+K"
    );
    assert_eq!(
        App::list_menu_shortcut("deletePermanent", true, &live),
        live.effective_menu_text("miDelete")
    );
    assert!(App::list_menu_shortcut("deletePermanent", false, &live).is_empty());
    assert_eq!(App::menu_shortcut_text("newVault", &live), "Ctrl+Alt+K");
    let vault = app
        .shortcut_rows("")
        .into_iter()
        .find(|r| r.name == "miNDRCreateVault")
        .unwrap();
    assert_eq!(vault.key_text, "Ctrl+Alt+K");
    assert_ne!(vault.caption, vault.name);
    app.edit_shortcut(vault);
    app.answer_dialog(DialogResult::EditShortcut(Some(String::new())), &ctx);
    assert!(App::menu_shortcut_text("newVault", &app.shortcut_map()).is_empty());
    assert_ne!(
        app.shortcut_map()
            .resolve(compat::text_to_shortcut("Ctrl+Alt+K"))
            .as_deref(),
        Some("miNDRCreateVault")
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shortcut_table_selects_the_entire_row_and_keeps_geometry_when_filtered() {
    let (root, ctx, mut app) = fixture("shortcut-table", "en");
    app.settings.set_text(
        "OriginalShortcutMapText",
        "NEXUSFILESHORTCUT1.0\r\nmiOpen=Enter\r\nmiEditCopy=F5\r\n",
    );
    app.show_shortcut_window();
    let total = app.shortcut_rows("").len();
    let row = app
        .shortcut_rows("")
        .into_iter()
        .find(|r| r.name == "miOpen")
        .unwrap();
    let mut time = 0.0;
    let mut run = |app: &mut App, events| {
        time += 0.05;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(944.0, 681.0),
                )),
                time: Some(time),
                predicted_dt: 0.05,
                events,
                ..Default::default()
            },
            |ctx| {
                super::panes::windows_double_press(ctx);
                app.shortcut_window_ui(ctx);
            },
        );
        fn collect(
            shape: &egui::epaint::Shape,
            clip: egui::Rect,
            texts: &mut Vec<(String, egui::Rect)>,
        ) {
            match shape {
                egui::epaint::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect(shape, clip, texts);
                    }
                }
                egui::epaint::Shape::Text(text) => {
                    let rect = text.visual_bounding_rect();
                    if rect.is_positive() && clip.contains_rect(rect) {
                        texts.push((text.galley.job.text.clone(), rect));
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for item in &out.shapes {
            collect(&item.shape, item.clip_rect, &mut texts);
        }
        texts
    };
    let mut painted = Vec::new();
    for _ in 0..4 {
        painted = run(&mut app, vec![]);
    }
    let before = ctx
        .memory(|m| m.area_rect(egui::Id::new("ndr-shortcut-window")))
        .unwrap();
    assert!(
        painted
            .iter()
            .any(|(t, _)| t == &format!("{total}/{total}"))
    );
    let key_rect = painted
        .iter()
        .find(|(t, _)| t == "Enter")
        .expect("key column is visible")
        .1;
    let point = key_rect.center();
    let pointer = |pressed| egui::Event::PointerButton {
        pos: point,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    for _ in 0..2 {
        run(
            &mut app,
            vec![egui::Event::PointerMoved(point), pointer(true)],
        );
        run(&mut app, vec![pointer(false)]);
    }
    assert_eq!(
        app.shortcut_window.as_ref().unwrap().selected,
        Some(row.index)
    );
    assert!(
        matches!(&app.original_dialogs.last().unwrap().kind,DialogKind::EditShortcut(form) if form.caption==row.caption)
    );
    app.answer_dialog(
        DialogResult::EditShortcut(Some("Ctrl+Shift+K".into())),
        &ctx,
    );
    let map = ndr::compat::ShortcutMap::parse(
        app.settings
            .values
            .get("OriginalShortcutMapText")
            .and_then(|v| v.as_str()),
    );
    assert_eq!(
        map.resolve(ndr::compat::text_to_shortcut("Ctrl+Shift+K"))
            .as_deref(),
        Some("miOpen")
    );
    assert_eq!(App::menu_shortcut_text("open", &map), "Ctrl+Shift+K");
    app.shortcut_window.as_mut().unwrap().filter = "__no_matching_shortcut__".into();
    for _ in 0..4 {
        painted = run(&mut app, vec![egui::Event::PointerMoved(egui::Pos2::ZERO)]);
    }
    let after = ctx
        .memory(|m| m.area_rect(egui::Id::new("ndr-shortcut-window")))
        .unwrap();
    assert!(painted.iter().any(|(t, _)| t == &format!("0/{total}")));
    assert!(
        (before.width() - after.width()).abs() <= 2.0
            && (before.height() - after.height()).abs() <= 2.0,
        "{before:?} -> {after:?}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn narrow_shortcut_editor_accepts_escape_and_button_clicks_without_closing_list() {
    let (root, ctx, mut app) = fixture("compact-shortcut-editor", "de");
    app.settings.set_text(
        "OriginalShortcutMapText",
        "NEXUSFILESHORTCUT1.0\r\nmiOpen=Enter\r\nmiEditCopy=F5\r\n",
    );
    app.show_shortcut_window();
    let row = app.shortcut_rows("").into_iter().next().unwrap();
    let mut time = 0.0;
    let mut run = |app: &mut App, events| {
        time += 0.05;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(320.0, 250.0),
                )),
                time: Some(time),
                predicted_dt: 0.05,
                events,
                ..Default::default()
            },
            |ctx| {
                super::panes::windows_double_press(ctx);
                app.shortcut_window_ui(ctx);
                app.original_dialog_ui(ctx);
            },
        );
        fn collect(
            s: &egui::epaint::Shape,
            clip: egui::Rect,
            rows: &mut Vec<(String, egui::Rect)>,
        ) {
            match s {
                egui::epaint::Shape::Vec(shapes) => {
                    for s in shapes {
                        collect(s, clip, rows);
                    }
                }
                egui::epaint::Shape::Text(text) => {
                    let r = text.visual_bounding_rect();
                    if r.is_positive() && clip.contains_rect(r) {
                        rows.push((text.galley.job.text.clone(), r));
                    }
                }
                _ => {}
            }
        }
        let mut rows = Vec::new();
        for item in &out.shapes {
            collect(&item.shape, item.clip_rect, &mut rows);
        }
        rows
    };
    let pointer = |p, pressed| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    let mut painted = Vec::new();
    for _ in 0..4 {
        painted = run(&mut app, vec![]);
    }
    let point = painted
        .iter()
        .find(|(t, _)| *t == row.caption)
        .expect("first shortcut is visible")
        .1
        .center();
    for _ in 0..2 {
        run(
            &mut app,
            vec![egui::Event::PointerMoved(point), pointer(point, true)],
        );
        run(&mut app, vec![pointer(point, false)]);
    }
    assert!(
        matches!(&app.original_dialogs.last().unwrap().kind, DialogKind::EditShortcut(form) if form.caption == row.caption),
        "actual double click opens editor"
    );
    for _ in 0..3 {
        run(&mut app, vec![]);
    }
    run(&mut app, vec![key(egui::Key::Escape)]);
    assert!(
        app.shortcut_window.is_some(),
        "Esc is captured by the modal, not the list"
    );
    assert!(
        matches!(&app.original_dialogs.last().unwrap().kind, DialogKind::EditShortcut(form) if form.text == "Escape")
    );
    let modifiers = egui::Modifiers {
        ctrl: true,
        shift: true,
        ..egui::Modifiers::NONE
    };
    run(
        &mut app,
        vec![egui::Event::Key {
            key: egui::Key::K,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }],
    );
    assert!(
        matches!(&app.original_dialogs.last().unwrap().kind, DialogKind::EditShortcut(form) if form.text == "Ctrl+Shift+K")
    );
    let label = app
        .language_pack
        .text("formEditShortCut.Caption.btnOk", "OK");
    for _ in 0..3 {
        painted = run(&mut app, vec![]);
    }
    let point = painted
        .iter()
        .rev()
        .find(|(t, _)| *t == label)
        .expect("OK is inside the viewport")
        .1
        .center();
    run(
        &mut app,
        vec![egui::Event::PointerMoved(point), pointer(point, true)],
    );
    run(&mut app, vec![pointer(point, false)]);
    assert!(
        app.original_dialogs.is_empty(),
        "mouse click accepts the compact editor"
    );
    assert!(app.shortcut_window.is_some());
    assert_eq!(
        app.shortcut_lines()[row.index],
        format!("{}=Ctrl+Shift+K", row.name)
    );
    let remove_label = app
        .language_pack
        .text("formEditShortCut.Caption.btnRemove", "Remove");
    let cancel_label = app
        .language_pack
        .text("formEditShortCut.Caption.btnCancel", "Cancel");
    for save_removal in [false, true] {
        let current = app
            .shortcut_rows("")
            .into_iter()
            .find(|r| r.index == row.index)
            .unwrap();
        app.edit_shortcut(current);
        for _ in 0..4 {
            painted = run(&mut app, vec![]);
        }
        let point = painted
            .iter()
            .rev()
            .find(|(t, _)| *t == remove_label)
            .expect("Remove is visible")
            .1
            .center();
        run(
            &mut app,
            vec![egui::Event::PointerMoved(point), pointer(point, true)],
        );
        run(&mut app, vec![pointer(point, false)]);
        assert!(
            matches!(&app.original_dialogs.last().unwrap().kind, DialogKind::EditShortcut(form) if form.text.is_empty())
        );
        for _ in 0..3 {
            painted = run(&mut app, vec![]);
        }
        let finish = if save_removal { &label } else { &cancel_label };
        let point = painted
            .iter()
            .rev()
            .find(|(t, _)| t == finish)
            .expect("Finish is visible")
            .1
            .center();
        run(
            &mut app,
            vec![egui::Event::PointerMoved(point), pointer(point, true)],
        );
        run(&mut app, vec![pointer(point, false)]);
        assert!(app.original_dialogs.is_empty());
        assert!(app.shortcut_window.is_some());
        let expected = if save_removal { "" } else { "Ctrl+Shift+K" };
        assert_eq!(
            app.shortcut_lines()[row.index],
            format!("{}={expected}", row.name)
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn compact_input_and_rename_preserve_edit_focus_and_confirm_cancel() {
    let (root, ctx, mut app) = fixture("compact-input-rename", "de");
    let mut time = 0.0;
    let mut run = |app: &mut App, events| {
        time += 0.08;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(320.0, 250.0),
                )),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ctx| {
                app.original_dialog_ui(ctx);
                app.msgbox_ui(ctx);
            },
        );
        fn collect(
            s: &egui::epaint::Shape,
            clip: egui::Rect,
            rows: &mut Vec<(String, egui::Rect)>,
        ) {
            match s {
                egui::epaint::Shape::Vec(shapes) => {
                    for s in shapes {
                        collect(s, clip, rows);
                    }
                }
                egui::epaint::Shape::Text(t) => {
                    let r = t.visual_bounding_rect();
                    if r.is_positive() && clip.contains_rect(r) {
                        rows.push((t.galley.job.text.clone(), r));
                    }
                }
                _ => {}
            }
        }
        let mut rows = Vec::new();
        for item in &out.shapes {
            collect(&item.shape, item.clip_rect, &mut rows);
        }
        rows
    };
    let button = |p, pressed| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    let mut painted = Vec::new();
    let long_message = (0..30)
        .map(|i| format!("Line {i} {}", "long-path-".repeat(35)))
        .collect::<Vec<_>>()
        .join("\n");
    app.prompt(
        "Input",
        &long_message,
        "initial",
        Some(vec!["history item".into()]),
        false,
        |app, value, _| {
            app.settings
                .set_text("QACompactInput", value.unwrap_or_default());
        },
    );
    for _ in 0..4 {
        painted = run(&mut app, vec![]);
    }
    run(&mut app, vec![egui::Event::Text("replacement".into())]);
    assert!(
        matches!(&app.original_dialogs.last().unwrap().kind, DialogKind::Prompt { value, .. } if value == "replacement")
    );
    for _ in 0..3 {
        painted = run(&mut app, vec![]);
    }
    let label = app.language_pack.text("formGetText.Caption.btnOk", "OK");
    let point = painted
        .iter()
        .rev()
        .find(|(t, _)| t == &label)
        .expect("prompt OK visible")
        .1
        .center();
    run(
        &mut app,
        vec![egui::Event::PointerMoved(point), button(point, true)],
    );
    run(&mut app, vec![button(point, false)]);
    assert!(app.original_dialogs.is_empty());
    assert_eq!(app.settings.text("QACompactInput", ""), "replacement");
    app.panes[0].cursor = row(&app, 0, "alpha.txt");
    app.dispatch("rename", &ctx);
    for _ in 0..4 {
        run(&mut app, vec![]);
    }
    run(&mut app, vec![egui::Event::Text("compact".into())]);
    assert!(
        matches!(&app.original_dialogs.last().unwrap().kind, DialogKind::Rename { name, extension, .. } if name == "compact" && extension == "txt")
    );
    run(&mut app, vec![key(egui::Key::Tab)]);
    for _ in 0..4 {
        run(&mut app, vec![]);
    }
    run(&mut app, vec![egui::Event::Text("md".into())]);
    assert!(
        matches!(&app.original_dialogs.last().unwrap().kind, DialogKind::Rename { name, extension, .. } if name == "compact" && extension == "md")
    );
    for _ in 0..3 {
        painted = run(&mut app, vec![]);
    }
    let label = app.language_pack.text("formRename.Caption.btnOK", "OK");
    let point = painted
        .iter()
        .rev()
        .find(|(t, _)| t == &label)
        .expect("rename OK visible")
        .1
        .center();
    run(
        &mut app,
        vec![egui::Event::PointerMoved(point), button(point, true)],
    );
    run(&mut app, vec![button(point, false)]);
    assert!(app.original_dialogs.is_empty());
    assert!(root.join("left/compact.md").is_file());
    assert!(!root.join("left/alpha.txt").exists());
    wait_listing(&mut app, &ctx);
    app.panes[0].cursor = row(&app, 0, "compact.md");
    app.dispatch("rename", &ctx);
    for _ in 0..4 {
        run(&mut app, vec![]);
    }
    run(&mut app, vec![egui::Event::Text("not-saved".into())]);
    for _ in 0..3 {
        painted = run(&mut app, vec![]);
    }
    let label = app
        .language_pack
        .text("formRename.Caption.btnCancel", "Cancel");
    let point = painted
        .iter()
        .rev()
        .find(|(t, _)| t == &label)
        .expect("rename Cancel visible")
        .1
        .center();
    run(
        &mut app,
        vec![egui::Event::PointerMoved(point), button(point, true)],
    );
    run(&mut app, vec![button(point, false)]);
    assert!(app.original_dialogs.is_empty());
    assert!(root.join("left/compact.md").is_file() && !root.join("left/not-saved.md").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn compact_confirmation_actions_preserve_files_and_conflict_direction() {
    let (root, ctx, mut app) = fixture("compact-confirmations", "ko");
    let mut time = 0.0;
    let mut run = |app: &mut App, events| {
        time += 0.08;
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(320.0, 250.0),
                )),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ctx| {
                app.original_dialog_ui(ctx);
                app.msgbox_ui(ctx);
            },
        );
        fn collect(
            s: &egui::epaint::Shape,
            clip: egui::Rect,
            rows: &mut Vec<(String, egui::Rect)>,
        ) {
            match s {
                egui::epaint::Shape::Vec(shapes) => {
                    for s in shapes {
                        collect(s, clip, rows);
                    }
                }
                egui::epaint::Shape::Text(t) => {
                    let r = t.visual_bounding_rect();
                    if r.is_positive() && clip.contains_rect(r) {
                        rows.push((t.galley.job.text.clone(), r));
                    }
                }
                _ => {}
            }
        }
        let mut rows = Vec::new();
        for item in &output.shapes {
            collect(&item.shape, item.clip_rect, &mut rows);
        }
        rows
    };
    let mouse = |p, pressed| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    let label =
        |app: &App, key: &str| ndr::msgbox::display_caption(&app.language_pack.raw(key).unwrap()).0;
    let message = (0..30)
        .map(|i| format!("{}-{i}.txt", "long-file-name-".repeat(18)))
        .collect::<Vec<_>>()
        .join("\n");
    app.push_original_dialog(
        "Delete?".into(),
        DialogKind::DeleteWarning {
            message: message.clone(),
            show_delete: true,
            default_button: 2,
        },
        |app, result, _| {
            assert!(matches!(
                result,
                DialogResult::DeleteWarning(DeleteWarningChoice::No)
            ));
            app.settings.set_flag("QACompactDeleteNo", true);
        },
    );
    let mut painted = Vec::new();
    for _ in 0..4 {
        painted = run(&mut app, vec![]);
    }
    let no = label(&app, "formDelWarning.Caption.btnNo");
    let point = painted
        .iter()
        .rev()
        .find(|(t, _)| t == &no)
        .expect("No visible with long message")
        .1
        .center();
    run(
        &mut app,
        vec![egui::Event::PointerMoved(point), mouse(point, true)],
    );
    run(&mut app, vec![mouse(point, false)]);
    assert!(app.original_dialogs.is_empty() && app.settings.flag("QACompactDeleteNo", false));
    app.delete_confirm(&message, "R H A", |app, result, _| {
        assert_eq!(result, DeleteConfirmChoice::No);
        app.settings.set_flag("QACompactProtectedNo", true);
    });
    for _ in 0..4 {
        painted = run(&mut app, vec![]);
    }
    run(&mut app, vec![key(egui::Key::Escape)]);
    assert!(
        !app.original_dialogs.is_empty(),
        "protected item confirmation preserves original Esc behavior"
    );
    let no = label(&app, "formDelConfirm.Caption.btnNo");
    for _ in 0..3 {
        painted = run(&mut app, vec![]);
    }
    let point = painted
        .iter()
        .rev()
        .find(|(t, _)| t == &no)
        .expect("protected No visible")
        .1
        .center();
    run(
        &mut app,
        vec![egui::Event::PointerMoved(point), mouse(point, true)],
    );
    run(&mut app, vec![mouse(point, false)]);
    assert!(app.original_dialogs.is_empty() && app.settings.flag("QACompactProtectedNo", false));
    let source = root.join("left/alpha.txt");
    let destination = root.join("right/alpha.txt");
    fs::write(&destination, b"existing").unwrap();
    let original = fs::read(&source).unwrap();
    let form = super::file_operation::ConflictForm::read(&source, &destination, true);
    // The legacy keys map to destination/existing first, source/new second.
    assert_eq!(
        app.language_pack
            .text("formFileExists.Caption.lOrgLabel", ""),
        "기존 항목"
    );
    assert_eq!(
        app.language_pack
            .text("formFileExists.Caption.lNewLabel", ""),
        "원본 항목"
    );
    let english = compat::Language::load(&app.resources.join("Languages"), "en");
    assert_eq!(
        english.text("formFileExists.Caption.lOrgLabel", ""),
        "Existing item"
    );
    assert_eq!(
        english.text("formFileExists.Caption.lNewLabel", ""),
        "Source item"
    );
    app.push_original_dialog(
        "Conflict".into(),
        DialogKind::FileConflict(Box::new(form)),
        |app, result, _| {
            assert!(matches!(
                result,
                DialogResult::FileConflict(Some((ndr::fsops::ConflictChoice::Skip, true)))
            ));
            app.settings.set_flag("QACompactConflictSkip", true);
        },
    );
    for _ in 0..4 {
        painted = run(&mut app, vec![]);
    }
    let existing_label = app
        .language_pack
        .text("formFileExists.Caption.lOrgLabel", "");
    let source_label = app
        .language_pack
        .text("formFileExists.Caption.lNewLabel", "");
    let mut seen_existing = painted.iter().any(|(t, _)| t == &existing_label);
    let mut seen_source = painted.iter().any(|(t, _)| t == &source_label);
    for _ in 0..18 {
        run(
            &mut app,
            vec![
                egui::Event::PointerMoved(egui::pos2(140.0, 75.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -24.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        for _ in 0..3 {
            painted = run(&mut app, vec![]);
            seen_existing |= painted.iter().any(|(t, _)| t == &existing_label);
            seen_source |= painted.iter().any(|(t, _)| t == &source_label);
        }
        if seen_existing && seen_source {
            break;
        }
    }
    assert!(
        seen_existing && seen_source,
        "both conflict rows are reachable by scrolling: existing={seen_existing}, source={seen_source}"
    );
    let apply = label(&app, "formFileExists.Caption.chkApplyAll");
    let point = painted
        .iter()
        .rev()
        .find(|(t, _)| t == &apply)
        .expect("apply all visible")
        .1
        .center();
    run(
        &mut app,
        vec![egui::Event::PointerMoved(point), mouse(point, true)],
    );
    run(&mut app, vec![mouse(point, false)]);
    assert!(
        matches!(&app.original_dialogs.last().unwrap().kind, DialogKind::FileConflict(f) if f.apply_all)
    );
    for _ in 0..3 {
        painted = run(&mut app, vec![]);
    }
    let skip = label(&app, "formFileExists.Caption.btnSkip");
    let point = painted
        .iter()
        .rev()
        .find(|(t, _)| t == &skip)
        .expect("Skip visible")
        .1
        .center();
    run(
        &mut app,
        vec![egui::Event::PointerMoved(point), mouse(point, true)],
    );
    run(&mut app, vec![mouse(point, false)]);
    assert!(app.original_dialogs.is_empty() && app.settings.flag("QACompactConflictSkip", false));
    assert_eq!(fs::read(source).unwrap(), original);
    assert_eq!(fs::read(destination).unwrap(), b"existing");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn compact_split_join_confirm_buttons_roundtrip_bytes() {
    let (root, ctx, mut app) = fixture("compact-split-join", "ko");
    let left = root.join("left");
    let payload = (0..3000u32).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    fs::write(left.join("compact.bin"), &payload).unwrap();
    app.refresh(0);
    wait_listing(&mut app, &ctx);
    let mut time = 0.0;
    let mut run = |app: &mut App, events| {
        time += 0.08;
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(320.0, 250.0),
                )),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ctx| {
                app.original_dialog_ui(ctx);
                app.msgbox_ui(ctx);
            },
        );
        fn collect(
            s: &egui::epaint::Shape,
            clip: egui::Rect,
            rows: &mut Vec<(String, egui::Rect)>,
        ) {
            match s {
                egui::epaint::Shape::Vec(shapes) => {
                    for s in shapes {
                        collect(s, clip, rows);
                    }
                }
                egui::epaint::Shape::Text(t) => {
                    let r = t.visual_bounding_rect();
                    if r.is_positive() && clip.contains_rect(r) {
                        rows.push((t.galley.job.text.clone(), r));
                    }
                }
                _ => {}
            }
        }
        let mut rows = Vec::new();
        for item in &output.shapes {
            collect(&item.shape, item.clip_rect, &mut rows);
        }
        rows
    };
    let mouse = |p, pressed| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    let mut painted = Vec::new();
    app.panes[0].cursor = row(&app, 0, "compact.bin");
    app.dispatch("split", &ctx);
    for _ in 0..4 {
        painted = run(&mut app, vec![]);
    }
    let point = painted
        .iter()
        .find(|(t, _)| t == "720 KB")
        .expect("split size visible")
        .1
        .center();
    run(
        &mut app,
        vec![egui::Event::PointerMoved(point), mouse(point, true)],
    );
    run(&mut app, vec![mouse(point, false)]);
    let ctrl = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    run(
        &mut app,
        vec![
            egui::Event::Key {
                key: egui::Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: ctrl,
            },
            egui::Event::Text("1 KB".into()),
        ],
    );
    assert!(
        matches!(&app.original_dialogs.last().unwrap().kind, DialogKind::Split(f) if f.size == "1 KB")
    );
    for _ in 0..4 {
        painted = run(&mut app, vec![]);
    }
    let ok = app.language_pack.text("formFileSplit.Caption.btnOk", "OK");
    let point = painted
        .iter()
        .rev()
        .find(|(t, _)| t == &ok)
        .expect("split OK visible")
        .1
        .center();
    run(
        &mut app,
        vec![egui::Event::PointerMoved(point), mouse(point, true)],
    );
    run(&mut app, vec![mouse(point, false)]);
    assert!(app.original_dialogs.is_empty());
    wait_job(&mut app, &ctx);
    for (name, size) in [
        ("compact.001", 1024),
        ("compact.002", 1024),
        ("compact.003", 952),
    ] {
        assert_eq!(fs::metadata(left.join(name)).unwrap().len(), size);
    }
    app.panes[0].selected = ["compact.001", "compact.002", "compact.003"]
        .iter()
        .map(|n| row(&app, 0, n))
        .collect();
    app.dispatch("join", &ctx);
    for _ in 0..4 {
        run(&mut app, vec![]);
    }
    run(&mut app, vec![egui::Event::Text("roundtrip.bin".into())]);
    assert!(
        matches!(&app.original_dialogs.last().unwrap().kind, DialogKind::Join(f) if f.name == "roundtrip.bin")
    );
    for _ in 0..4 {
        painted = run(&mut app, vec![]);
    }
    let first = painted
        .iter()
        .find(|(t, _)| t.ends_with("compact.001"))
        .expect("first join part visible")
        .1
        .center();
    run(
        &mut app,
        vec![
            egui::Event::PointerMoved(first),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -800.0),
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    for _ in 0..10 {
        painted = run(&mut app, vec![]);
    }
    let last = painted
        .iter()
        .find(|(t, _)| t.ends_with("compact.003"))
        .expect("last join part reachable")
        .1
        .center();
    run(
        &mut app,
        vec![egui::Event::PointerMoved(last), mouse(last, true)],
    );
    run(&mut app, vec![mouse(last, false)]);
    assert!(
        matches!(&app.original_dialogs.last().unwrap().kind, DialogKind::Join(f) if f.selected == Some(2))
    );
    for _ in 0..4 {
        painted = run(&mut app, vec![]);
    }
    for (caption, index) in [
        ("formFileJoin.Caption.btnUp", 1usize),
        ("formFileJoin.Caption.btnDown", 2usize),
    ] {
        let label = ndr::msgbox::display_caption(&app.language_pack.raw(caption).unwrap()).0;
        let point = painted
            .iter()
            .find(|(t, _)| t == &label)
            .expect("join reorder button visible")
            .1
            .center();
        run(
            &mut app,
            vec![egui::Event::PointerMoved(point), mouse(point, true)],
        );
        run(&mut app, vec![mouse(point, false)]);
        assert!(
            matches!(&app.original_dialogs.last().unwrap().kind, DialogKind::Join(f) if f.selected == Some(index) && f.files[index].0.ends_with("compact.003"))
        );
        for _ in 0..4 {
            painted = run(&mut app, vec![]);
        }
    }
    for _ in 0..4 {
        painted = run(&mut app, vec![]);
    }
    let ok = app.language_pack.text("formFileJoin.Caption.btnOk", "OK");
    let point = painted
        .iter()
        .rev()
        .find(|(t, _)| t == &ok)
        .expect("join OK visible")
        .1
        .center();
    run(
        &mut app,
        vec![egui::Event::PointerMoved(point), mouse(point, true)],
    );
    run(&mut app, vec![mouse(point, false)]);
    assert!(app.original_dialogs.is_empty());
    wait_job(&mut app, &ctx);
    assert_eq!(fs::read(left.join("roundtrip.bin")).unwrap(), payload);
    assert_eq!(fs::read(left.join("compact.bin")).unwrap(), payload);
    fs::remove_dir_all(root).unwrap();
}

/// Original FUN_00438034: TfGetText(TITLE_ADVSELECT / TITLE_ADVDESELECT, MSG_ADVSELECT, empty text). PathMatchSpecW per ';'-separated filter,
/// selects or deselects files only (not folders even if the name matches). The previous selection stays; cancel or empty text does nothing.
#[test]
fn advanced_select_follows_advancedselectasync() {
    let (root, ctx, mut app) = fixture("advselect", "ko");
    let left = root.join("left");
    fs::write(left.join("big.txt"), vec![0u8; 16]).unwrap();
    fs::write(left.join("note.log"), b"x").unwrap();
    fs::create_dir_all(left.join("dir.txt")).unwrap();
    app.refresh(0);
    wait_listing(&mut app, &ctx);
    let marked = |app: &App| {
        let mut v: Vec<String> = app.panes[0]
            .selected
            .iter()
            .map(|i| app.panes[0].entries[*i].name.clone())
            .collect();
        v.sort();
        v
    };
    app.dispatch("advancedSelect", &ctx);
    assert_eq!(
        prompt_of(&app),
        (
            "고급 선택".to_owned(),
            app.language_pack.text("RES.MSG_ADVSELECT", "?"),
            String::new()
        ),
        "original TITLE_ADVSELECT / MSG_ADVSELECT, empty value"
    );
    answer_text(&mut app, &ctx, Some("*.TXT;note.*"));
    assert_eq!(
        marked(&app),
        ["alpha.txt", "beta.txt", "big.txt", "note.log"],
        "PathMatchSpecW per filter, files only (dir.txt is a folder)"
    );
    // Advanced deselect: only files matching the filter are unmarked.
    app.dispatch("advancedDeselect", &ctx);
    assert_eq!(prompt_of(&app).0, "고급 선택 해제", "NDR TITLE_ADVDESELECT");
    answer_text(&mut app, &ctx, Some("b*"));
    assert_eq!(marked(&app), ["alpha.txt", "note.log"]);
    app.dispatch("restoreSelection", &ctx);
    assert_eq!(
        marked(&app),
        ["alpha.txt", "beta.txt", "big.txt", "note.log"],
        "the previous selection was kept"
    );
    // Cancel and empty text leave everything as is.
    app.dispatch("advancedDeselect", &ctx);
    answer_text(&mut app, &ctx, Some(""));
    app.dispatch("advancedDeselect", &ctx);
    answer_text(&mut app, &ctx, None);
    assert_eq!(marked(&app).len(), 4);
    fs::remove_dir_all(root).unwrap();
}

/// Original TfAdvRename: TntFormKeyDown (0x418bd0) Alt+1-6 = pcAction pages, lvPreviewKeyDown (0x419a4c) Ctrl+C = copy the selected row's original name.
#[test]
fn advanced_rename_keys_follow_the_original() {
    let (root, ctx, mut app) = fixture("advrename-keys", "en");
    app.panes[0].selected = [row(&app, 0, "alpha.txt"), row(&app, 0, "beta.txt")]
        .into_iter()
        .collect();
    app.dispatch("advancedRename", &ctx);
    let mut form = match &app.original_dialogs[0].kind {
        DialogKind::AdvancedRename(form) => (**form).clone(),
        _ => panic!("rename window"),
    };
    let language = app.language_pack.clone();
    let run = |form: &mut super::rename_dialog::RenameForm,
               events: Vec<egui::Event>,
               modifiers: egui::Modifiers| {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 700.0),
            )),
            events,
            modifiers,
            ..Default::default()
        };
        ctx.run(raw, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    let _ = super::rename_dialog::rename_ui(ui, form, &language, false);
                });
        })
    };
    run(&mut form, vec![], egui::Modifiers::NONE);
    let alt = egui::Modifiers::ALT;
    run(
        &mut form,
        vec![egui::Event::Key {
            key: egui::Key::Num3,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: alt,
        }],
        alt,
    );
    assert_eq!(
        form.editor.action, "Delete",
        "Alt+3 = the third page (tsDelete)"
    );
    // Locate the actual preview row from the new measured layout, not
    // the retired desktop fixed Y coordinate. Choose the original-name
    // cell (first of the two matching before/after text shapes).
    let first = form.paths[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let output = run(&mut form, vec![], egui::Modifiers::NONE);
    fn locate(shape: &egui::epaint::Shape, name: &str) -> Option<egui::Rect> {
        match shape {
            egui::epaint::Shape::Text(t) if t.galley.job.text == name => {
                Some(t.visual_bounding_rect())
            }
            egui::epaint::Shape::Vec(items) => items.iter().find_map(|s| locate(s, name)),
            _ => None,
        }
    }
    let at = output
        .shapes
        .iter()
        .find_map(|s| locate(&s.shape, &first).filter(|r| s.clip_rect.contains_rect(*r)))
        .expect("visible original name in preview")
        .center();
    let button = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    run(
        &mut form,
        vec![egui::Event::PointerMoved(at)],
        egui::Modifiers::NONE,
    );
    run(&mut form, vec![button(true)], egui::Modifiers::NONE);
    run(&mut form, vec![button(false)], egui::Modifiers::NONE);
    assert_eq!(form.preview_selected, Some(0));
    let output = run(&mut form, vec![egui::Event::Copy], egui::Modifiers::COMMAND);
    let copied: Vec<String> = output
        .platform_output
        .commands
        .iter()
        .filter_map(|c| {
            if let egui::OutputCommand::CopyText(t) = c {
                Some(t.clone())
            } else {
                None
            }
        })
        .collect();
    let first = form.paths[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(copied, [first]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn advanced_rename_window_builds_rules_macros_and_renames() {
    let (root, ctx, mut app) = fixture("advrename", "ko");
    let left = root.join("left");
    app.panes[0].selected = [row(&app, 0, "alpha.txt"), row(&app, 0, "beta.txt")]
        .into_iter()
        .collect();
    app.dispatch("advancedRename", &ctx);
    assert_eq!(
        app.original_dialogs[0].title,
        app.language_pack.text("formAdvRename.Form.Caption", "?")
    );
    frame(&mut app, &ctx, vec![]);
    app.commit_advanced_rename();
    assert_eq!(app.msgboxes[0].text, "적용할 이름 변경 작업을 추가하세요.");
    app.answer_message_box(1, &ctx);
    let edit = |app: &mut App, change: &dyn Fn(&mut super::rename_dialog::RenameForm)| {
        app.edit_dialog_kind(|kind| {
            if let DialogKind::AdvancedRename(form) = kind {
                change(form)
            }
        })
    };
    edit(&mut app, &|form| {
        form.editor.action = "Insert".into();
        form.editor.position = "Prefix".into();
        form.editor.text = "new_".into();
    });
    app.add_rename_rule();
    edit(&mut app, &|form| {
        form.editor.action = "Number".into();
        form.editor.position = "Suffix".into();
        form.numbers = ["1".into(), "0".into(), "1".into(), "1".into(), "x".into()];
    });
    app.add_rename_rule();
    assert_eq!(app.msgboxes[0].text, "위치와 번호 값은 정수로 입력하세요.");
    app.answer_message_box(1, &ctx);
    edit(&mut app, &|form| form.numbers[4] = "2".into());
    app.add_rename_rule();
    let preview = |app: &App| match &app.original_dialogs[0].kind {
        DialogKind::AdvancedRename(form) => (0..form.paths.len())
            .map(|i| super::rename_dialog::preview_name(form, i))
            .collect::<Vec<_>>(),
        _ => panic!("rename window"),
    };
    assert_eq!(preview(&app), ["new_alpha01.txt", "new_beta02.txt"]);
    // Original FUN_00418b04 + FUN_00469b64: a new name with forbidden characters is red in the preview (invalid name).
    let valid = |app: &App| match &app.original_dialogs[0].kind {
        DialogKind::AdvancedRename(form) => (0..form.paths.len())
            .map(|i| super::rename_dialog::valid_new_name(form, i))
            .collect::<Vec<_>>(),
        _ => panic!("rename window"),
    };
    assert_eq!(valid(&app), [true, true]);
    edit(&mut app, &|form| form.rules[0].text = "a:".into());
    assert_eq!(valid(&app), [false, false], "':' is one of \\/:*?\"<>|");
    edit(&mut app, &|form| form.rules[0].text = "x".repeat(255));
    assert_eq!(valid(&app), [false, false], "0x105 characters or more");
    edit(&mut app, &|form| form.rules[0].text = "new_".into());
    // Original FUN_0041830c list row: ADVRENAME_ACTIONS name (English description) - name/extension.
    let actions = app.language_pack.text("RES.ADVRENAME_ACTIONS", "?");
    let actions: Vec<&str> = actions.split(';').collect();
    let lines = match &app.original_dialogs[0].kind {
        DialogKind::AdvancedRename(form) => form
            .rules
            .iter()
            .map(|r| super::rename_dialog::rule_display(r, &app.language_pack))
            .collect::<Vec<_>>(),
        _ => panic!("rename window"),
    };
    assert_eq!(
        lines,
        [
            format!("{} (new_, 맨 앞에 붙이기) - 파일 이름", actions[0]),
            format!(
                "{} (시작 번호: 1, 증가 폭: 1, 최소 자릿수: 2, 끝에 붙이기) - 파일 이름",
                actions[4]
            )
        ]
    );
    let mut rule = ndr::compat::RenameRule {
        action: "Delete".into(),
        delete_from_mode: "Delimiter".into(),
        find: "-".into(),
        count: 3,
        delete_direction: "RightToLeft".into(),
        target: "Extension".into(),
        ..Default::default()
    };
    assert_eq!(
        super::rename_dialog::rule_display(&rule, &app.language_pack),
        format!(
            "{} (지우기 시작 위치: \"-\", 지정한 개수: 3, 오른쪽에서 왼쪽) - 확장자",
            actions[2]
        )
    );
    rule = ndr::compat::RenameRule {
        action: "Replace".into(),
        find: "a".repeat(101),
        replace: "b".into(),
        position: "Last".into(),
        ..Default::default()
    };
    assert_eq!(
        super::rename_dialog::rule_display(&rule, &app.language_pack),
        format!(
            "{} ({}... -> b, 마지막 항목) - 파일 이름",
            actions[1],
            "a".repeat(95)
        )
    );
    frame(&mut app, &ctx, vec![]);
    // Save the rules as a macro, then refuse to replace it.
    app.save_rename_macro();
    // Original sbtnSaveClick: TfGetText(window title, RES NAME, empty text).
    let window_title = app.original_dialogs[0].title.clone();
    match (
        &app.original_dialogs.last().unwrap().title,
        &app.original_dialogs.last().unwrap().kind,
    ) {
        (title, DialogKind::Prompt { message, value, .. }) => assert_eq!(
            (title, message.as_str(), value.as_str()),
            (
                &window_title,
                app.language_pack.text("RES.NAME", "?").as_str(),
                ""
            )
        ),
        _ => panic!("the name prompt"),
    }
    app.answer_dialog(DialogResult::Text(Some("사진 정리".into())), &ctx);
    let saved = fs::read(root.join("profile").join(ndr::rename_macros::FILE_NAME)).unwrap();
    assert_eq!(
        ndr::rename_macros::read(&root.join("profile").join(ndr::rename_macros::FILE_NAME))
            .unwrap()[0]
            .rules
            .len(),
        2,
        "{saved:?}"
    );
    app.save_rename_macro();
    app.answer_dialog(DialogResult::Text(Some("사진 정리".into())), &ctx);
    assert_eq!(
        app.msgboxes[0].text,
        app.language_pack.text("RES.MSG_SAMENAME", "?"),
        "same name: the original TfMsgBox"
    );
    assert_eq!(
        app.msgboxes[0].flags,
        MB_YESNO | ndr::msgbox::MB_ICONQUESTION
    );
    app.answer_message_box(7, &ctx);
    // C# SaveSelectedMacro: a value the original format cannot store (';') warns with macroFormatUnsupported(value) and the file stays.
    edit(&mut app, &|form| {
        let mut semicolon = form.rules[0].clone();
        semicolon.text = "a;b".into();
        form.rules.push(semicolon);
    });
    app.save_rename_macro();
    app.answer_dialog(DialogResult::Text(Some("세미콜론".into())), &ctx);
    let expected = app
        .language_pack
        .text("formAdvRename.Caption.macroFormatUnsupported", "?")
        .replace("{0}", "a;b");
    assert_eq!(
        (app.msgboxes[0].title.clone(), app.msgboxes[0].text.clone()),
        (
            app.language_pack
                .text("formAdvRename.Caption.macroSaveTitle", "?"),
            expected
        )
    );
    assert_eq!(
        fs::read(root.join("profile").join(ndr::rename_macros::FILE_NAME)).unwrap(),
        saved,
        "advrename.save unchanged"
    );
    app.answer_message_box(1, &ctx);
    edit(&mut app, &|form| {
        form.rules.pop();
    });
    // Original FUN_0046d000: with an unusable new name, only REN_INVALIDNAMES (REN_TITLE, information icon) shows and nothing is renamed.
    edit(&mut app, &|form| {
        let mut bad = form.rules[0].clone();
        bad.text = "x?".into();
        form.rules.push(bad);
    });
    app.commit_advanced_rename();
    assert_eq!(
        (
            app.msgboxes[0].title.clone(),
            app.msgboxes[0].text.clone(),
            app.msgboxes[0].flags
        ),
        (
            app.language_pack.text("RES.REN_TITLE", "?"),
            app.language_pack.text("RES.REN_INVALIDNAMES", "?"),
            MB_OK | ndr::msgbox::MB_ICONASTERISK
        )
    );
    app.answer_message_box(1, &ctx);
    assert!(left.join("alpha.txt").exists());
    edit(&mut app, &|form| {
        form.rules.pop();
    });
    // Rename: the confirmation lists the plan.
    app.commit_advanced_rename();
    assert!(
        app.msgboxes[0]
            .text
            .contains("alpha.txt  →  new_alpha01.txt")
    );
    app.answer_message_box(6, &ctx);
    assert!(app.original_dialogs.is_empty(), "closed after renaming");
    wait_listing(&mut app, &ctx);
    assert!(left.join("new_alpha01.txt").is_file() && left.join("new_beta02.txt").is_file());
    assert!(!left.join("alpha.txt").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn search_window_puts_results_in_the_pane() {
    let (root, ctx, mut app) = fixture("search", "ko");
    let left = root.join("left");
    fs::write(left.join("folder1").join("inner-alpha.txt"), b"x").unwrap();
    app.dispatch("search", &ctx);
    assert_eq!(app.original_dialogs[0].title, "파일 및 폴더 검색");
    let search = |app: &mut App, ctx: &egui::Context, action| app.search_action(action, ctx);
    frame(&mut app, &ctx, vec![]);
    app.edit_dialog_kind(|kind| {
        if let DialogKind::Search(form) = kind {
            assert_eq!(
                form.locations,
                [left.to_string_lossy().into_owned()],
                "the current folder is the first location"
            );
            form.files = false;
        }
    });
    search(&mut app, &ctx, super::search_dialog::SearchAction::Search);
    assert_eq!(
        app.msgboxes[0].text,
        "파일 또는 폴더를 하나 이상 선택하세요."
    );
    app.answer_message_box(1, &ctx);
    app.edit_dialog_kind(|kind| {
        if let DialogKind::Search(form) = kind {
            form.files = true;
            form.date_from = "2020-13-40".into();
        }
    });
    search(&mut app, &ctx, super::search_dialog::SearchAction::Search);
    assert!(app.msgboxes[0].text.starts_with("날짜를 선택하고"));
    app.answer_message_box(1, &ctx);
    app.edit_dialog_kind(|kind| {
        if let DialogKind::Search(form) = kind {
            form.date_from.clear();
            form.root = root.join("missing").to_string_lossy().into_owned();
        }
    });
    search(&mut app, &ctx, super::search_dialog::SearchAction::Add);
    assert_eq!(app.msgboxes[0].text, "추가할 폴더가 존재하지 않습니다.");
    app.answer_message_box(1, &ctx);
    app.edit_dialog_kind(|kind| {
        if let DialogKind::Search(form) = kind {
            form.patterns = "*alpha*".into();
        }
    });
    search(&mut app, &ctx, super::search_dialog::SearchAction::Search);
    wait_job(&mut app, &ctx);
    let mut names: Vec<String> = app.panes[0]
        .entries
        .iter()
        .map(|e| e.name.clone())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["Alphabet.doc", "alpha.txt", "inner-alpha.txt"],
        "recursive name search, results become the list"
    );
    assert!(app.status.contains('3'), "{}", app.status);
    assert_eq!(
        app.settings.strings("SavedSearchPatterns")[0],
        "*alpha*",
        "the pattern history"
    );
    app.dispatch("refresh", &ctx);
    wait_listing(&mut app, &ctx);
    assert!(
        app.panes[0].entries.iter().any(|e| e.name == "beta.txt"),
        "F5 brings back the folder"
    );
    fs::remove_dir_all(root).unwrap();
}

thread_local! {
    static CLIPBOARD: RefCell<Option<String>> = const { RefCell::new(None) };
}
fn capture_clipboard(text: &str) -> Result<(), String> {
    CLIPBOARD.with(|c| *c.borrow_mut() = Some(text.to_owned()));
    Ok(())
}
/// One frame that also draws the modal progress window.
fn frame_with_progress(app: &mut App, ctx: &egui::Context) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 850.0),
        )),
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| {
        app.original_dialog_ui(ctx);
        app.modal_progress_ui(ctx);
        app.msgbox_ui(ctx);
    });
}
fn comparison(app: &App) -> &super::compare_dialog::ComparisonForm {
    match &app.original_dialogs.last().expect("a dialog is open").kind {
        DialogKind::Comparison(form) => form,
        _ => panic!("the comparison window is not on top"),
    }
}
fn choice(app: &App) -> (String, String, Vec<String>, usize) {
    let dialog = app.original_dialogs.last().expect("a dialog is open");
    match &dialog.kind {
        DialogKind::Choice(form) => (
            dialog.title.clone(),
            form.message.clone(),
            form.options.clone(),
            form.selected,
        ),
        _ => panic!("no choice dialog"),
    }
}
/// Left: folder1, alpha.txt, Alphabet.doc, beta.txt, gamma.log. Right: FOLDER1, beta.txt (same size, different content), omega.txt.
fn compare_fixture(label: &str, language: &str) -> (PathBuf, egui::Context, App) {
    let (root, ctx, mut app) = fixture(label, language);
    fs::write(root.join("right").join("beta.txt"), b"BETA.TXT").unwrap();
    fs::write(root.join("right").join("omega.txt"), b"omega").unwrap();
    app.refresh(1);
    wait_listing(&mut app, &ctx);
    (root, ctx, app)
}

#[test]
fn removed_folder_comparison_is_not_exposed_and_sync_still_validates_roots() {
    let (root, ctx, mut app) = compare_fixture("removed-compare", "ko");
    assert!(App::original_menu_name("compare").is_none());
    assert!(
        !super::menu_data::MENUS
            .iter()
            .any(|(_, _, _, items)| items.iter().any(|(id, _, _)| *id == "compare"))
    );
    app.dispatch("compare", &ctx);
    assert!(app.original_dialogs.is_empty() && app.job.is_none());
    app.navigate(1, root.join("left").join("folder1"), true);
    wait_listing(&mut app, &ctx);
    app.dispatch("synchronize", &ctx);
    assert!(app.original_dialogs.is_empty());
    assert_eq!(
        app.msgboxes[0].text,
        "비교하거나 동기화할 두 폴더는 서로 같거나 포함 관계일 수 없습니다."
    );
    app.answer_message_box(1, &ctx);
    app.navigate(1, root.join("right"), true);
    wait_listing(&mut app, &ctx);
    app.dispatch("synchronize", &ctx);
    let (title, message, options, selected) = choice(&app);
    assert_eq!(
        (title.as_str(), options, selected),
        (
            "폴더 동기화 방향",
            vec!["왼쪽 → 오른쪽".to_owned(), "오른쪽 → 왼쪽".to_owned()],
            0
        )
    );
    assert_eq!(
        message,
        "어느 쪽 파일로 다른 폴더를 갱신할까요? 동기화는 파일을 복사하고 대상에서 추가 파일을 삭제하지 않습니다."
    );
    frame(&mut app, &ctx, vec![key(egui::Key::Escape)]);
    assert!(app.original_dialogs.is_empty() && app.job.is_none());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn folder_sync_follows_synchronizefoldersasync() {
    let (root, ctx, mut app) = compare_fixture("sync", "en");
    let (left, right) = (root.join("left"), root.join("right"));
    app.dispatch("synchronize", &ctx);
    let (title, _, options, selected) = choice(&app);
    assert_eq!(
        (title.as_str(), options, selected),
        (
            "Synchronization direction",
            vec!["Left → Right".to_owned(), "Right → Left".to_owned()],
            0
        )
    );
    frame(&mut app, &ctx, vec![]);
    app.answer_dialog(DialogResult::Choice(Some(0)), &ctx);
    let (title, _, options, selected) = choice(&app);
    assert_eq!(
        (title.as_str(), options[selected].as_str()),
        ("Compare file contents", "Include file contents"),
        "UseContentComparison"
    );
    frame(&mut app, &ctx, vec![key(egui::Key::Enter)]);
    assert!(
        app.job
            .as_ref()
            .is_some_and(|j| j.title == "Synchronization compare"),
        "Enter accepts the choice"
    );
    wait_job(&mut app, &ctx);
    assert_eq!(
        app.original_dialogs.last().unwrap().title,
        "Synchronization preview"
    );
    let form = comparison(&app);
    let plan: Vec<&str> = form
        .rows
        .iter()
        .map(|r| r.difference.relative.as_str())
        .collect();
    assert_eq!(
        plan,
        ["alpha.txt", "Alphabet.doc", "beta.txt", "gamma.log"],
        "differences and left-only items; the right-only file stays out"
    );
    assert_eq!(
        form.status(false),
        "4 different · 4 / 4 selected · 0 unreadable"
    );
    frame(&mut app, &ctx, vec![]);
    app.comparison_action(super::compare_dialog::ComparisonAction::SelectNone, &ctx);
    app.comparison_action(super::compare_dialog::ComparisonAction::Commit, &ctx);
    assert_eq!(
        (
            app.msgboxes[0].title.as_str(),
            app.msgboxes[0].text.as_str()
        ),
        (
            "Synchronization preview",
            "Select at least one file to synchronize."
        )
    );
    app.answer_message_box(1, &ctx);
    app.comparison_action(super::compare_dialog::ComparisonAction::SelectAll, &ctx);
    app.edit_dialog_kind(|kind| {
        if let DialogKind::Comparison(form) = kind {
            form.rows[3].include = false;
        }
    });
    assert_eq!(
        comparison(&app).status(false),
        "4 different · 3 / 4 selected · 0 unreadable"
    );
    app.comparison_action(super::compare_dialog::ComparisonAction::Commit, &ctx);
    let (title, _, options, selected) = choice(&app);
    assert_eq!(
        (title.as_str(), options.len(), selected),
        ("Existing items", 4, 0)
    );
    app.answer_dialog(DialogResult::Choice(Some(1)), &ctx);
    assert_eq!(app.msgboxes[0].title, "Run synchronization");
    assert_eq!(
        app.msgboxes[0].text,
        format!(
            "Synchronize the 3 selected files from\n{}\nto\n{}\n? Extra files in the destination are not deleted.",
            left.display(),
            right.display()
        )
    );
    assert_eq!(
        app.msgboxes[0].flags,
        MB_YESNO | ndr::msgbox::MB_ICONQUESTION
    );
    app.answer_message_box(6, &ctx);
    assert!(
        app.job
            .as_ref()
            .is_some_and(|j| j.title == "Synchronize folders"
                && j.modal.is_none()
                && j.progress
                    .as_ref()
                    .is_some_and(|p| p.total_files == Some(3))),
        "progress window"
    );
    frame_with_progress(&mut app, &ctx);
    wait_job(&mut app, &ctx);
    assert_eq!(
        app.status,
        "Synchronization complete · 3 files copied · 0 folders created · 0 skipped · 0 errors"
    );
    assert_eq!(
        fs::read(right.join("beta.txt")).unwrap(),
        b"beta.txt",
        "Overwrite replaced the different file"
    );
    assert!(
        right.join("alpha.txt").is_file() && !right.join("gamma.log").exists(),
        "only the checked items"
    );
    assert!(
        right.join("omega.txt").is_file(),
        "extra destination files are kept"
    );
    assert!(
        app.panes[1].entries.iter().any(|e| e.name == "alpha.txt"),
        "both panes are refreshed"
    );
    // Right -> left, size and modification date: copied files kept their times, so only omega.txt, present only on the right, remains.
    app.dispatch("synchronize", &ctx);
    app.answer_dialog(DialogResult::Choice(Some(1)), &ctx);
    app.answer_dialog(DialogResult::Choice(Some(0)), &ctx);
    wait_job(&mut app, &ctx);
    let plan: Vec<String> = comparison(&app)
        .rows
        .iter()
        .map(|r| r.difference.relative.clone())
        .collect();
    assert_eq!(plan, ["omega.txt"]);
    app.comparison_action(super::compare_dialog::ComparisonAction::Commit, &ctx);
    app.answer_dialog(DialogResult::Choice(Some(0)), &ctx);
    assert!(app.msgboxes[0].text.starts_with(&format!(
        "Synchronize the 1 selected files from\n{}\nto\n{}\n",
        right.display(),
        left.display()
    )));
    app.answer_message_box(7, &ctx);
    assert!(
        app.job.is_none() && !left.join("omega.txt").exists(),
        "No does nothing"
    );
    // The same flow answered with yes.
    app.dispatch("synchronize", &ctx);
    app.answer_dialog(DialogResult::Choice(Some(1)), &ctx);
    app.answer_dialog(DialogResult::Choice(Some(0)), &ctx);
    wait_job(&mut app, &ctx);
    app.comparison_action(super::compare_dialog::ComparisonAction::Commit, &ctx);
    app.answer_dialog(DialogResult::Choice(Some(0)), &ctx);
    app.answer_message_box(6, &ctx);
    wait_job(&mut app, &ctx);
    assert_eq!(fs::read(left.join("omega.txt")).unwrap(), b"omega");
    // With no differences it only notifies.
    app.dispatch("synchronize", &ctx);
    app.answer_dialog(DialogResult::Choice(Some(1)), &ctx);
    app.answer_dialog(DialogResult::Choice(Some(0)), &ctx);
    wait_job(&mut app, &ctx);
    assert!(app.original_dialogs.is_empty());
    assert_eq!(app.status, "There are no differences to synchronize.");
    // Stops when some items could not be read; errors of the copy result go to a text window.
    let run = super::compare_dialog::CompareRun {
        left: left.clone(),
        right: right.clone(),
        source_is_left: true,
    };
    app.compare_done(run, Ok((vec![], vec!["X: denied".into()])), false);
    assert_eq!(
        app.text.as_ref().map(|t| t.title.as_str()),
        Some("Folder synchronization stopped")
    );
    assert!(app.text.as_ref().unwrap().text.ends_with("\n\nX: denied"));
    assert_eq!(app.status, "Synchronization stopped · 1 unreadable items");
    app.text = None;
    let failed = ndr::folder_compare::SyncResult {
        copied: 1,
        created_directories: 0,
        skipped_existing: 2,
        errors: vec!["a: denied".into()],
    };
    app.sync_done(Ok(failed), false);
    assert_eq!(
        app.status,
        "Synchronization complete · 1 files copied · 0 folders created · 2 skipped · 1 errors"
    );
    assert_eq!(
        app.text
            .as_ref()
            .map(|t| (t.title.as_str(), t.text.as_str())),
        Some(("Synchronization errors", "a: denied"))
    );
    app.sync_done(Err("disk gone".into()), false);
    assert_eq!(
        (
            app.msgboxes[0].title.as_str(),
            app.msgboxes[0].text.as_str()
        ),
        ("Synchronization error", "disk gone")
    );
    assert_eq!(app.status, "The synchronization could not be completed.");
    app.answer_message_box(1, &ctx);
    app.sync_done(Ok(ndr::folder_compare::SyncResult::default()), true);
    assert_eq!(
        app.status,
        "Synchronization canceled. Items already completed are kept."
    );
    wait_listing(&mut app, &ctx);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn modal_progress_cancels_and_closes_itself() {
    let (root, ctx, mut app) = fixture("modal", "ko");
    let modal = ModalProgress {
        stop: "중단".into(),
        stopping: Some("중단 중…".into()),
        stopping_text: "현재 작업을 안전하게 멈추는 중…".into(),
        kind: ModalKind::Message,
    };
    let (release_tx, release_rx) = mpsc::channel::<()>();
    assert!(
        app.start_modal_task("폴더 비교".into(), modal, move |_, cancel| {
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
            let _ = cancel;
            Ok(())
        })
    );
    assert!(
        !app.start_task("other".into(), |_, _| Ok(())),
        "one operation at a time"
    );
    frame_with_progress(&mut app, &ctx);
    frame_with_progress_events(&mut app, &ctx, vec![key(egui::Key::Escape)]);
    assert!(
        app.job.as_ref().unwrap().cancel.load(Ordering::Relaxed),
        "Esc asks the task to stop"
    );
    let status = app.status.clone();
    release_tx.send(()).unwrap();
    wait_job(&mut app, &ctx);
    assert!(app.job.is_none(), "closed without a Close button");
    assert_eq!(
        app.status, status,
        "the status line is left to the result handler"
    );
    fs::remove_dir_all(root).unwrap();
}
fn frame_with_progress_events(app: &mut App, ctx: &egui::Context, events: Vec<egui::Event>) {
    let raw = egui::RawInput {
        events,
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 850.0),
        )),
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| app.modal_progress_ui(ctx));
}

fn top_prompt(app: &App) -> (String, String, String) {
    let dialog = app.original_dialogs.last().expect("a dialog is open");
    match &dialog.kind {
        DialogKind::Prompt { message, value, .. } => {
            (dialog.title.clone(), message.clone(), value.clone())
        }
        _ => panic!("not a TfGetText dialog"),
    }
}
fn favorites(app: &App) -> &super::favorites_dialog::FavoritesForm {
    match &app.original_dialogs.last().expect("a dialog is open").kind {
        DialogKind::Favorites(form) => form,
        _ => panic!("the favorites window is not on top"),
    }
}

#[test]
fn favorites_window_follows_the_original_orgfavorites() {
    let (root, ctx, mut app) = fixture("favorites", "ko");
    let (left, right) = (root.join("left"), root.join("right"));
    let gone = root.join("gone").to_string_lossy().into_owned();
    app.settings.set_strings(
        "Favorites",
        vec![
            right.to_string_lossy().into_owned(),
            gone.clone(),
            gone.clone(),
        ],
    );
    app.settings.set_strings(
        "FavoriteNames",
        vec!["오른쪽".into(), String::new(), "없음".into()],
    );
    app.dispatch("favorites", &ctx);
    assert_eq!(
        app.original_dialogs[0].title, "즐겨찾기 편집",
        "[formOrgFavorites] Form.Caption"
    );
    let form = favorites(&app);
    assert_eq!(form.rows.len(), 20, "FUN_0044bed8 makes 20 rows");
    assert_eq!(
        form.rows[0],
        ["오른쪽".to_owned(), right.to_string_lossy().into_owned()]
    );
    assert!(
        form.rows[1].is_empty(),
        "a slot without a name has no SubItems"
    );
    assert_eq!(form.rows[2], ["없음".to_owned(), gone.clone()]);
    frame(&mut app, &ctx, vec![]);
    let act = |app: &mut App, action, ctx: &egui::Context| app.favorites_action(action, ctx);
    use super::favorites_dialog::FavoritesAction as A;
    // With no selected row, rename and change path do nothing.
    act(&mut app, A::Rename, &ctx);
    act(&mut app, A::ModifyPath, &ctx);
    assert_eq!(app.original_dialogs.len(), 1);
    // Change path on an empty row: name (PathFindFileNameW) + path.
    app.edit_dialog_kind(|kind| {
        if let DialogKind::Favorites(form) = kind {
            form.selected = Some(1)
        }
    });
    let folder = left.join("folder1");
    act(&mut app, A::ModifyPath, &ctx);
    assert!(
        matches!(
            app.original_dialogs.last().map(|d| &d.kind),
            Some(DialogKind::FolderTree(_))
        ),
        "FUN_0040ca90 folder tree"
    );
    app.answer_dialog(DialogResult::FolderTree(Some(folder.clone())), &ctx);
    assert_eq!(
        favorites(&app).rows[1],
        ["folder1".to_owned(), folder.to_string_lossy().into_owned()]
    );
    // Rename: TfGetText(title RES.RENAME, initial value = name).
    act(&mut app, A::Rename, &ctx);
    assert_eq!(
        top_prompt(&app),
        (
            "이름 바꾸기".to_owned(),
            String::new(),
            "folder1".to_owned()
        )
    );
    app.answer_dialog(DialogResult::Text(Some("작업".into())), &ctx);
    assert_eq!(favorites(&app).rows[1][0], "작업");
    // Change path keeps the name.
    act(&mut app, A::ModifyPath, &ctx);
    app.answer_dialog(DialogResult::FolderTree(Some(right.clone())), &ctx);
    assert_eq!(
        favorites(&app).rows[1],
        ["작업".to_owned(), right.to_string_lossy().into_owned()]
    );
    // Up/Down swap SubItems and move the selection too. Nothing changes at the top or bottom.
    act(&mut app, A::Up, &ctx);
    assert_eq!(
        (
            favorites(&app).rows[0][0].as_str(),
            favorites(&app).rows[1][0].as_str(),
            favorites(&app).selected
        ),
        ("작업", "오른쪽", Some(0))
    );
    act(&mut app, A::Up, &ctx);
    assert_eq!(favorites(&app).selected, Some(0));
    app.edit_dialog_kind(|kind| {
        if let DialogKind::Favorites(form) = kind {
            form.selected = Some(19)
        }
    });
    act(&mut app, A::Down, &ctx);
    assert_eq!(favorites(&app).selected, Some(19));
    // A row with only a name is not saved (it needs two SubItems).
    app.edit_dialog_kind(|kind| {
        if let DialogKind::Favorites(form) = kind {
            form.selected = Some(5)
        }
    });
    act(&mut app, A::Rename, &ctx);
    app.answer_dialog(DialogResult::Text(Some("이름만".into())), &ctx);
    assert_eq!(favorites(&app).rows[5], ["이름만".to_owned()]);
    // Delete only clears SubItems (the row stays).
    app.edit_dialog_kind(|kind| {
        if let DialogKind::Favorites(form) = kind {
            form.selected = Some(2)
        }
    });
    act(&mut app, A::Delete, &ctx);
    assert!(favorites(&app).rows[2].is_empty() && favorites(&app).rows.len() == 20);
    // Enter does not save (no Default button).
    frame(&mut app, &ctx, vec![key(egui::Key::Enter)]);
    assert_eq!(app.original_dialogs.len(), 1);
    act(&mut app, A::Save, &ctx);
    assert!(app.original_dialogs.is_empty());
    let saved = app.settings.strings("Favorites");
    assert_eq!(
        &saved[..3],
        [
            right.to_string_lossy().into_owned(),
            right.to_string_lossy().into_owned(),
            String::new()
        ]
    );
    assert_eq!(
        &app.settings.strings("FavoriteNames")[..6],
        [
            "작업".to_owned(),
            "오른쪽".to_owned(),
            String::new(),
            String::new(),
            String::new(),
            String::new()
        ]
    );
    // Cancel (Esc, btnCancel Cancel) changes nothing.
    app.dispatch("favorites", &ctx);
    app.edit_dialog_kind(|kind| {
        if let DialogKind::Favorites(form) = kind {
            form.selected = Some(0)
        }
    });
    // Access keys: Down (&W) is pressed by typing W alone (VCL CM_DIALOGCHAR).
    frame(&mut app, &ctx, vec![]);
    frame(&mut app, &ctx, vec![key(egui::Key::W)]);
    assert_eq!(favorites(&app).selected, Some(1), "W = Down");
    act(&mut app, A::Delete, &ctx);
    frame(&mut app, &ctx, vec![key(egui::Key::Escape)]);
    assert!(app.original_dialogs.is_empty());
    assert_eq!(app.settings.strings("FavoriteNames")[0], "작업");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn favorites_menu_and_path_history_follow_the_context_menus() {
    let (root, ctx, mut app) = fixture("favmenu", "en");
    let (left, right) = (root.join("left"), root.join("right"));
    app.settings.set_strings(
        "Favorites",
        vec![
            right.to_string_lossy().into_owned(),
            String::new(),
            left.join("folder1").to_string_lossy().into_owned(),
        ],
    );
    app.settings.set_strings(
        "FavoriteNames",
        vec!["R&ight".into(), String::new(), "&Sub".into()],
    );
    // F11 = favorites drop-down (not the organize window).
    frame_keys(&mut app, &ctx, vec![key(egui::Key::F11)]);
    let popup = app.popup.as_ref().expect("F11 opens the favorites menu");
    let labels: Vec<(String, Option<char>, String)> = popup
        .items
        .iter()
        .filter_map(|item| match item {
            super::favorites_dialog::PopupItem::Entry {
                label,
                access,
                gesture,
                ..
            } => Some((label.clone(), *access, gesture.clone())),
            _ => None,
        })
        .collect();
    // Original pmFavorites: favorite rows, separator, miAddToFavorites, miOrgFavorites.
    let add = app.language_pack.text("Menu.miAddToFavorites", "?");
    let organize = app.language_pack.text("Menu.miOrgFavorites", "?");
    assert_eq!(
        labels,
        [
            ("Right".to_owned(), Some('i'), "Shift+F1".to_owned()),
            ("Sub".to_owned(), Some('S'), "Shift+F3".to_owned()),
            (add, None, String::new()),
            (organize, None, String::new())
        ],
        "FUN_0042eedc: Caption = the name as stored"
    );
    // Original miAddToFavoritesClick: TfGetText(TITLE_ADDFAV, MSG_ADDFAV (%s = folder), initial value = folder name) -> on OK adds at the end (first empty slot).
    let saved_popup = app.popup.take();
    app.dispatch("addToFavorites", &ctx);
    let (title, message, value) = prompt_of(&app);
    assert_eq!(title, root_text(&app, "TITLE_ADDFAV"));
    assert!(
        message.contains(&left.to_string_lossy().into_owned()),
        "{message}"
    );
    assert_eq!(value, left.file_name().unwrap().to_string_lossy());
    app.answer_dialog(DialogResult::Text(Some("Mine".into())), &ctx);
    assert_eq!(
        app.settings.strings("Favorites")[1],
        left.to_string_lossy(),
        "the first empty slot"
    );
    assert_eq!(app.settings.strings("FavoriteNames")[1], "Mine");
    app.popup = saved_popup;
    // Access key s -> that slot's folder (FUN_0048d4b4).
    popup_frame(&mut app, &ctx, vec![egui::Event::Text("s".into())]);
    assert!(app.popup.is_none());
    wait_listing(&mut app, &ctx);
    assert_eq!(app.panes[0].path, left.join("folder1"));
    // History: go back.
    app.dispatch("favoritesMenu", &ctx);
    popup_frame(&mut app, &ctx, vec![egui::Event::Text("i".into())]);
    wait_listing(&mut app, &ctx);
    assert_eq!(app.panes[0].path, right);
    assert_eq!(app.panes[0].back, [left.clone(), left.join("folder1")]);
    app.show_history_menu(0, None);
    // Original FUN_0048ced4: the whole history list (oldest first), "&N. path", the current position checked.
    let entries: Vec<(String, Option<char>, bool)> = app
        .popup
        .as_ref()
        .unwrap()
        .items
        .iter()
        .filter_map(|item| match item {
            super::favorites_dialog::PopupItem::Entry {
                label,
                access,
                checked,
                ..
            } => Some((label.clone(), *access, *checked)),
            _ => None,
        })
        .collect();
    let line = |n: char, path: &std::path::Path, checked: bool| {
        (format!("{n}. {}", path.to_string_lossy()), Some(n), checked)
    };
    assert_eq!(
        entries,
        [
            line('0', &left, false),
            line('1', &left.join("folder1"), false),
            line('2', &right, true)
        ],
        "oldest first, the current one checked"
    );
    for _ in 0..2 {
        popup_frame(&mut app, &ctx, vec![key(egui::Key::ArrowDown)]);
    }
    popup_frame(&mut app, &ctx, vec![key(egui::Key::Enter)]);
    wait_listing(&mut app, &ctx);
    assert_eq!(app.panes[0].path, left.join("folder1"), "the second entry");
    // Original FUN_0048d05c -> FUN_00458348: added as a new visit, not a history move (appended after the current position).
    assert_eq!(
        app.panes[0].back,
        [left.clone(), left.join("folder1"), right.clone()]
    );
    assert!(app.panes[0].forward.is_empty());
    // With no favorites (original) only the separator and the two fixed items, without a hint row. Esc closes it.
    app.settings.set_strings("FavoriteNames", vec![]);
    app.dispatch("favoritesMenu", &ctx);
    let items = &app.popup.as_ref().unwrap().items;
    assert!(matches!(
        items[0],
        super::favorites_dialog::PopupItem::Separator
    ));
    assert_eq!(items.len(), 3);
    popup_frame(&mut app, &ctx, vec![key(egui::Key::Escape)]);
    assert!(app.popup.is_none());
    app.dispatch("favoritesMenu", &ctx);
    app.run_popup_action(super::favorites_dialog::PopupAction::ManageFavorites);
    assert_eq!(app.original_dialogs[0].title, "Edit favorites");
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn address_bar_menu_follows_the_original_pm_address_bar() {
    let (root, ctx, mut app) = fixture("addrmenu", "en");
    let (left, right) = (root.join("left"), root.join("right"));
    app.clipboard_writer = capture_clipboard;
    app.settings.set_strings(
        "Favorites",
        vec![
            right.to_string_lossy().into_owned(),
            String::new(),
            left.to_string_lossy().into_owned(),
        ],
    );
    app.settings.set_strings(
        "FavoriteNames",
        vec!["R&ight".into(), "Empty".into(), String::new()],
    );
    // Original FUN_0048d10c: copy address, edit address, "-", favorites with name and path (no numbers), "-", add and organize favorites. Opens at the mouse position.
    app.show_address_bar_menu(1, egui::pos2(30.0, 40.0));
    let popup = app.popup.as_ref().expect("the address bar menu");
    assert_eq!(popup.position, Some(egui::pos2(30.0, 40.0)));
    let rows: Vec<String> = popup
        .items
        .iter()
        .map(|item| match item {
            super::favorites_dialog::PopupItem::Entry { label, .. } => label.clone(),
            super::favorites_dialog::PopupItem::Separator => "-".into(),
        })
        .collect();
    let text = |key: &str| app.language_pack.text(key, "?");
    assert_eq!(
        rows,
        [
            text("Menu.mipAddressCopy"),
            text("Menu.mipAddressEdit"),
            "-".into(),
            "Right".into(),
            "-".into(),
            text("Menu.miAddToFavorites"),
            text("Menu.miOrgFavorites")
        ]
    );
    assert_eq!(app.active, 1);
    // Copy address = that pane's path.
    app.run_popup_action(super::favorites_dialog::PopupAction::CopyAddress(1));
    assert_eq!(
        CLIPBOARD.with(|c| c.borrow().clone()),
        Some(app.panes[1].path.to_string_lossy().into_owned())
    );
    // Edit address = Down twice (once per frame) + Enter.
    popup_frame(&mut app, &ctx, vec![key(egui::Key::ArrowDown)]);
    popup_frame(&mut app, &ctx, vec![key(egui::Key::ArrowDown)]);
    popup_frame(&mut app, &ctx, vec![key(egui::Key::Enter)]);
    assert!(app.popup.is_none());
    assert!(
        app.panes[1].address_editing,
        "Edit Address starts editing that pane's address"
    );
    assert_eq!(app.panes[1].address, app.panes[1].path.to_string_lossy());
    fs::remove_dir_all(root).unwrap();
}
/// One frame that goes through pane key handling (App::keyboard).
fn frame_keys(app: &mut App, ctx: &egui::Context, events: Vec<egui::Event>) {
    let raw = egui::RawInput {
        events,
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 850.0),
        )),
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| app.keyboard(ctx));
}
fn popup_frame(app: &mut App, ctx: &egui::Context, events: Vec<egui::Event>) {
    let raw = egui::RawInput {
        events,
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 850.0),
        )),
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| app.popup_menu_ui(ctx));
}

/// Original Recycle Bin button FUN_0042f13c: no key = Recycle Bin (regardless of settings), Shift = delete, Shift+Ctrl = shred, Ctrl+Alt = open the Recycle Bin, other combinations = nothing.
#[test]
fn recycle_button_follows_the_original_keys() {
    use egui::Modifiers as M;
    let target = super::commands::recycle_button_target;
    assert_eq!(target(M::NONE), Some("deleteRecycle"));
    assert_eq!(target(M::SHIFT), Some("deletePermanent"));
    assert_eq!(target(M::SHIFT | M::CTRL), Some("shred"));
    assert_eq!(target(M::CTRL | M::ALT), Some("openRecycle"));
    assert_eq!(target(M::CTRL), None);
    assert_eq!(target(M::ALT), None);
    assert_eq!(target(M::SHIFT | M::ALT), None);
    assert_eq!(target(M::SHIFT | M::CTRL | M::ALT), None);
}

thread_local! {
    static TREE_ROOT: RefCell<PathBuf> = const { RefCell::new(PathBuf::new()) };
}
/// Test tree root: only paths under the fake drive (test folder) use that root.
fn fake_tree_root(path: &str) -> String {
    let root = TREE_ROOT.with(|r| r.borrow().clone());
    let text = root.to_string_lossy().into_owned();
    if path.to_lowercase().starts_with(&text.to_lowercase()) {
        format!("{text}\\")
    } else {
        String::new()
    }
}

/// Inspect real widget paint positions and send pointer input on a compact
/// viewport. The fixture profile and files are isolated from the user.
struct CompactFlow<'a> {
    ctx: &'a egui::Context,
    size: egui::Vec2,
    time: f64,
}
impl<'a> CompactFlow<'a> {
    fn new(ctx: &'a egui::Context, width: f32, height: f32) -> Self {
        Self {
            ctx,
            size: egui::vec2(width, height),
            time: 0.0,
        }
    }
    fn frame(
        &mut self,
        app: &mut App,
        events: Vec<egui::Event>,
        modifiers: egui::Modifiers,
    ) -> Vec<(String, egui::Rect)> {
        self.time += 0.08;
        let output = self.ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
                time: Some(self.time),
                events,
                modifiers,
                ..Default::default()
            },
            |ctx| {
                app.original_dialog_ui(ctx);
                app.msgbox_ui(ctx);
            },
        );
        fn collect(
            s: &egui::epaint::Shape,
            clip: egui::Rect,
            rows: &mut Vec<(String, egui::Rect)>,
        ) {
            match s {
                egui::epaint::Shape::Vec(shapes) => {
                    for s in shapes {
                        collect(s, clip, rows);
                    }
                }
                egui::epaint::Shape::Text(t) => {
                    let r = t.visual_bounding_rect();
                    if r.is_positive() && clip.contains_rect(r) {
                        rows.push((t.galley.job.text.clone(), r));
                    }
                }
                _ => {}
            }
        }
        let mut rows = Vec::new();
        for item in &output.shapes {
            collect(&item.shape, item.clip_rect, &mut rows);
        }
        rows
    }
    fn settled(&mut self, app: &mut App) -> Vec<(String, egui::Rect)> {
        let mut rows = Vec::new();
        for _ in 0..4 {
            rows = self.frame(app, vec![], egui::Modifiers::NONE);
        }
        rows
    }
    fn click(&mut self, app: &mut App, caption: &str) {
        let rows = self.settled(app);
        let point = rows
            .iter()
            .rev()
            .find(|(t, _)| t == caption)
            .unwrap_or_else(|| {
                panic!(
                    "missing visible label {caption:?}: {:?}",
                    rows.iter().map(|(t, _)| t).collect::<Vec<_>>()
                )
            })
            .1
            .center();
        self.click_at(app, point);
    }
    fn click_at(&mut self, app: &mut App, point: egui::Pos2) {
        let button = |pressed| egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        self.frame(
            app,
            vec![egui::Event::PointerMoved(point), button(true)],
            egui::Modifiers::NONE,
        );
        self.frame(app, vec![button(false)], egui::Modifiers::NONE);
    }
    fn wheel_at(&mut self, app: &mut App, point: egui::Pos2, delta: egui::Vec2) {
        self.frame(
            app,
            vec![
                egui::Event::PointerMoved(point),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            egui::Modifiers::NONE,
        );
    }
    fn press(&mut self, app: &mut App, key: egui::Key, modifiers: egui::Modifiers) {
        self.frame(
            app,
            vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            modifiers,
        );
    }
}
fn compact_caption(app: &App, key: &str) -> String {
    ndr::msgbox::display_caption(&app.language_pack.raw(key).unwrap()).0
}

#[test]
fn f10_close_and_reopen_keeps_running_index_and_user_expansion() {
    let (root, ctx, mut app) = fixture("f10-session-reopen", "ko");
    let drive = root.join("drive");
    let selected = drive.join("active");
    let other = drive.join("other");
    let needle = other.join("child/needle");
    fs::create_dir_all(&selected).unwrap();
    fs::create_dir_all(&needle).unwrap();
    TREE_ROOT.with(|r| *r.borrow_mut() = drive.clone());
    app.system.tree_root = fake_tree_root;
    app.settings.set_flag("SaveFolderTreeState", false);
    app.navigate(0, selected.clone(), false);
    wait_listing(&mut app, &ctx);
    app.active = 0;
    app.dispatch("folderTree", &ctx);
    let (flag, ptr) = {
        let DialogKind::FolderTree(form) = &mut app.original_dialogs.last_mut().unwrap().kind
        else {
            panic!("F10")
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        while !form.poll_scan() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(Path::new(&form.address), selected);
        let item = form.tree.find_path(&other.to_string_lossy()).unwrap();
        assert!(
            form.tree.items[item].expanded,
            "verified first preview is already expanded"
        );
        form.expand(item, false, false);
        (
            Arc::clone(&form.scan.as_ref().unwrap().cancel),
            form.tree.items.storage_id(),
        )
    };
    app.answer_dialog(DialogResult::FolderTree(None), &ctx);
    assert!(app.parked_f10.is_some() && !flag.load(Ordering::Relaxed));
    app.dispatch("folderTree", &ctx);
    {
        let DialogKind::FolderTree(form) = &app.original_dialogs.last().unwrap().kind else {
            panic!("F10")
        };
        assert!(Arc::ptr_eq(&flag, &form.scan.as_ref().unwrap().cancel));
        assert_eq!(form.tree.items.storage_id(), ptr);
        assert_eq!(Path::new(&form.address), selected);
        let item = form.tree.find_path(&other.to_string_lossy()).unwrap();
        assert!(!form.tree.items[item].expanded);
    }
    app.answer_dialog(DialogResult::FolderTree(None), &ctx);
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.parked_f10.is_some() {
        assert!(Instant::now() < deadline);
        app.poll(&ctx);
        thread::sleep(Duration::from_millis(2));
    }
    // TreeScan's Drop sets the cancel flag even on successful completion.
    // The full, searchable result below proves the parked scan completed.
    app.dispatch("folderTree", &ctx);
    {
        let DialogKind::FolderTree(form) = &mut app.original_dialogs.last_mut().unwrap().kind
        else {
            panic!("F10")
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        while !form.poll_scan() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            form.scan.is_none(),
            "completed parked index must reopen without a new scan"
        );
        assert_eq!(Path::new(&form.address), selected);
        let item = form.tree.find_path(&other.to_string_lossy()).unwrap();
        assert!(!form.tree.items[item].expanded);
        assert!(
            form.tree.find_path(&needle.to_string_lossy()).is_some(),
            "index completed while closed"
        );
    }
    app.answer_dialog(DialogResult::FolderTree(None), &ctx);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f10_main_dialog_fills_client_even_with_legacy_fixed_size_setting() {
    let (root, ctx, mut app) = fixture("f10-main-client", "ko");
    let drive = root.join("drive");
    let target = drive.join("parent").join("child").join("needle");
    fs::create_dir_all(&target).unwrap();
    TREE_ROOT.with(|r| *r.borrow_mut() = drive.clone());
    app.system.tree_root = fake_tree_root;
    app.settings.set_flag("TreeWindowMatchesMainSize", false);
    app.settings.set_flag("TreeWindowMaximized", false);
    app.settings.set_flag("SaveFolderTreeState", false);
    app.navigate(0, drive.clone(), false);
    wait_listing(&mut app, &ctx);
    app.active = 0;
    app.dispatch("folderTree", &ctx);
    let mut flow = CompactFlow::new(&ctx, 960.0, 720.0);
    flow.settled(&mut app);
    let deadline = Instant::now() + Duration::from_secs(15);
    while matches!(app.original_dialogs.last().map(|d|&d.kind),Some(DialogKind::FolderTree(f)) if f.scan.is_some())
    {
        assert!(Instant::now() < deadline);
        flow.frame(&mut app, vec![], egui::Modifiers::NONE);
        thread::sleep(Duration::from_millis(5));
    }
    flow.settled(&mut app);
    let dialog = app.original_dialogs.last().unwrap();
    let area = ctx
        .memory(|m| m.area_rect(egui::Id::new(("ndr-original-dialog", dialog.serial))))
        .unwrap();
    assert!(
        area.width() >= 950.0
            && area.width() <= 961.0
            && area.height() >= 704.0
            && area.height() <= 721.0,
        "{area:?}"
    );
    assert!(
        matches!(&dialog.kind,DialogKind::FolderTree(form) if form.main_window&&form.tree.find_path(&target.to_string_lossy()).is_some_and(|i|form.tree.is_visible(i)))
    );
    assert_eq!(
        compact_caption(&app, "formFolderTree.ToolButton.tbSearch"),
        "\u{d3f4}\u{b354} \u{cc3e}\u{ae30}"
    );
    flow.click(&mut app, "\u{d3f4}\u{b354} \u{cc3e}\u{ae30}");
    assert!(
        matches!(app.original_dialogs.last().map(|d|&d.kind),Some(DialogKind::FolderTree(form)) if form.search.is_some())
    );
    flow.settled(&mut app);
    flow.frame(
        &mut app,
        vec![egui::Event::Text("needle".into())],
        egui::Modifiers::NONE,
    );
    flow.press(&mut app, egui::Key::Enter, egui::Modifiers::NONE);
    assert!(
        matches!(app.original_dialogs.last().map(|d|&d.kind),Some(DialogKind::FolderTree(form)) if form.search.as_ref().is_some_and(|s|s.results==[target.to_string_lossy().into_owned()]))
    );
    flow.press(&mut app, egui::Key::Enter, egui::Modifiers::NONE);
    assert!(
        matches!(app.original_dialogs.last().map(|d|&d.kind),Some(DialogKind::FolderTree(form)) if form.search.is_none()&&Path::new(&form.address)==target)
    );
    flow.press(&mut app, egui::Key::Enter, egui::Modifiers::NONE);
    wait_listing(&mut app, &ctx);
    assert_eq!(app.panes[0].path, target);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn compact_folder_tree_search_selects_and_accepts_real_folder() {
    let (root, ctx, mut app) = fixture("compact-tree", "ko");
    let drive = root.join("drive");
    let wanted = drive.join("x").join("needle");
    fs::create_dir_all(&wanted).unwrap();
    fs::create_dir_all(drive.join("y")).unwrap();
    TREE_ROOT.with(|r| *r.borrow_mut() = drive.clone());
    app.system.tree_root = fake_tree_root;
    app.navigate(0, drive.clone(), false);
    wait_listing(&mut app, &ctx);
    app.active = 0;
    app.dispatch("folderTree", &ctx);
    let mut flow = CompactFlow::new(&ctx, 320.0, 250.0);
    let until = Instant::now() + Duration::from_secs(15);
    while matches!(app.original_dialogs.last().map(|d| &d.kind), Some(DialogKind::FolderTree(form)) if form.scan.is_some())
    {
        assert!(Instant::now() < until, "isolated tree scan timeout");
        flow.frame(&mut app, vec![], egui::Modifiers::NONE);
        thread::sleep(Duration::from_millis(5));
    }
    let search = app
        .language_pack
        .text("formFolderTree.ToolButton.tbSearch", "Search");
    flow.click(&mut app, &search);
    assert!(
        matches!(app.original_dialogs.last().map(|d|&d.kind),Some(DialogKind::FolderTree(f)) if f.search.is_some()&&f.scan.is_none())
    );
    // Opening the search never launches a separate coverage scan.
    assert!(
        matches!(app.original_dialogs.last().map(|d| &d.kind), Some(DialogKind::FolderTree(form)) if form.search.is_some())
    );
    flow.settled(&mut app);
    flow.frame(
        &mut app,
        vec![egui::Event::Text("needle".into())],
        egui::Modifiers::NONE,
    );
    let button = compact_caption(&app, "formSearchFolder.Caption.btnSearch");
    flow.click(&mut app, &button);
    assert!(
        matches!(app.original_dialogs.last().map(|d| &d.kind), Some(DialogKind::FolderTree(form)) if form.search.as_ref().is_some_and(|s| s.results == [wanted.to_string_lossy().into_owned()] && s.selected == Some(0)))
    );
    flow.press(&mut app, egui::Key::Enter, egui::Modifiers::NONE);
    assert!(
        matches!(app.original_dialogs.last().map(|d| &d.kind), Some(DialogKind::FolderTree(form)) if form.search.is_none() && Path::new(&form.address)==wanted)
    );
    let ok = compact_caption(&app, "formFolderTree.Caption.btnOk");
    flow.click(&mut app, &ok);
    assert!(app.original_dialogs.is_empty());
    wait_listing(&mut app, &ctx);
    assert_eq!(app.panes[0].path, wanted);
    assert!(drive.join("y").is_dir());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn compact_advanced_rename_pages_preserve_rules_preview_and_commit() {
    let (root, ctx, mut app) = fixture("compact-advrename", "ko");
    let left = root.join("left");
    app.panes[0].selected = [row(&app, 0, "alpha.txt"), row(&app, 0, "beta.txt")]
        .into_iter()
        .collect();
    app.dispatch("advancedRename", &ctx);
    let mut flow = CompactFlow::new(&ctx, 480.0, 360.0);
    flow.settled(&mut app);
    for (key, expected) in [
        (egui::Key::Num2, "Replace"),
        (egui::Key::Num3, "Delete"),
        (egui::Key::Num4, "Case"),
        (egui::Key::Num5, "Number"),
        (egui::Key::Num6, "Extension"),
        (egui::Key::Num1, "Insert"),
    ] {
        flow.press(&mut app, key, egui::Modifiers::ALT);
        assert!(
            matches!(app.original_dialogs.last().map(|d| &d.kind), Some(DialogKind::AdvancedRename(f)) if f.editor.action==expected && f.compact_page==0)
        );
    }
    app.edit_dialog_kind(|k| {
        if let DialogKind::AdvancedRename(f) = k {
            f.editor.text = "new_".into();
            f.editor.position = "Prefix".into();
        }
    });
    let add = compact_caption(&app, "formAdvRename.Caption.btnAddAction");
    flow.click(&mut app, &add);
    assert!(
        matches!(app.original_dialogs.last().map(|d| &d.kind), Some(DialogKind::AdvancedRename(f)) if f.rules.len()==1 && f.compact_page==1)
    );
    let preview = app
        .language_pack
        .text("formAdvRename.Caption.lPreview", "?")
        .replace('&', "");
    flow.size = egui::vec2(320.0, 250.0);
    flow.click(&mut app, &preview);
    let labels = flow.settled(&mut app);
    assert!(
        matches!(app.original_dialogs.last().map(|d| &d.kind), Some(DialogKind::AdvancedRename(f)) if f.compact_page==2 && f.rules.len()==1)
    );
    assert!(
        labels.iter().any(|(t, _)| t.contains("new_alpha.txt")),
        "preview shows the real resulting filename"
    );
    let run = compact_caption(&app, "formAdvRename.Caption.btnRun");
    flow.click(&mut app, &run);
    assert!(!app.msgboxes.is_empty(), "rename retains confirmation");
    assert!(left.join("alpha.txt").is_file() && !left.join("new_alpha.txt").exists());
    app.answer_message_box(ndr::msgbox::IDYES, &ctx);
    wait_job(&mut app, &ctx);
    assert_eq!(fs::read(left.join("new_alpha.txt")).unwrap(), b"alpha.txt");
    assert_eq!(fs::read(left.join("new_beta.txt")).unwrap(), b"beta.txt");
    assert!(!left.join("alpha.txt").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn responsive_wide_rename_clicks_and_resize_preserve_rules() {
    let (root, ctx, mut app) = fixture("responsive-wide-rename", "de");
    app.panes[0].selected = [row(&app, 0, "alpha.txt"), row(&app, 0, "beta.txt")]
        .into_iter()
        .collect();
    app.dispatch("advancedRename", &ctx);
    let mut flow = CompactFlow::new(&ctx, 960.0, 720.0);
    flow.settled(&mut app);
    let replace = app
        .language_pack
        .text("formAdvRename.TabSheet.tsReplace", "Find/Replace")
        .replace('&', "");
    flow.click(&mut app, &replace);
    assert!(
        matches!(app.original_dialogs.last().map(|d|&d.kind),Some(DialogKind::AdvancedRename(f)) if f.editor.action=="Replace")
    );
    app.edit_dialog_kind(|k| {
        if let DialogKind::AdvancedRename(f) = k {
            f.editor.find = "alpha".into();
            f.editor.replace = "new".into();
            f.editor.position = "All".into();
        }
    });
    let add = compact_caption(&app, "formAdvRename.Caption.btnAddAction");
    flow.click(&mut app, &add);
    let labels = flow.settled(&mut app);
    assert!(labels.iter().any(|(s, _)| s == "new.txt"));
    flow.size = egui::vec2(480.0, 360.0);
    let preview = app
        .language_pack
        .text("formAdvRename.Caption.lPreview", "Preview")
        .replace('&', "");
    flow.click(&mut app, &preview);
    assert!(
        flow.settled(&mut app)
            .iter()
            .any(|(s, _)| s.contains("new.txt"))
    );
    flow.size = egui::vec2(960.0, 720.0);
    assert!(flow.settled(&mut app).iter().any(|(s, _)| s == "new.txt"));
    assert!(
        matches!(app.original_dialogs.last().map(|d|&d.kind),Some(DialogKind::AdvancedRename(f)) if f.rules.len()==1)
    );
    let run = compact_caption(&app, "formAdvRename.Caption.btnRun");
    flow.click(&mut app, &run);
    assert!(!app.msgboxes.is_empty());
    app.answer_message_box(ndr::msgbox::IDNO, &ctx);
    assert!(root.join("left/alpha.txt").is_file());
    assert!(!root.join("left/new.txt").exists());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn compact_rename_macro_buttons_save_reload_cancel_and_delete() {
    let (root, ctx, mut app) = fixture("compact-macro-buttons", "ko");
    let profile = root.join("profile");
    let macro_file = profile.join(ndr::rename_macros::FILE_NAME);
    app.panes[0].selected = [row(&app, 0, "alpha.txt"), row(&app, 0, "beta.txt")]
        .into_iter()
        .collect();
    app.dispatch("advancedRename", &ctx);
    let rule = compat::RenameRule {
        action: "Insert".into(),
        position: "Prefix".into(),
        text: "QA_".into(),
        ..Default::default()
    };
    app.edit_dialog_kind(|kind| {
        if let DialogKind::AdvancedRename(form) = kind {
            form.rules = vec![rule.clone()];
            form.compact_page = 1;
        }
    });
    let mut flow = CompactFlow::new(&ctx, 480.0, 360.0);
    let save = compact_caption(&app, "formAdvRename.Button.btnSaveMacro");
    let delete = compact_caption(&app, "formAdvRename.Button.btnDeleteMacro");
    flow.click(&mut app, &save);
    assert!(matches!(
        app.original_dialogs.last().map(|d| &d.kind),
        Some(DialogKind::Prompt { .. })
    ));
    answer_text(&mut app, &ctx, Some("QA first"));
    assert_eq!(
        ndr::rename_macros::read(&macro_file).unwrap()[0].rules,
        vec![rule.clone()]
    );
    let first_bytes = fs::read(&macro_file).unwrap();
    flow.click(&mut app, &save);
    answer_text(&mut app, &ctx, Some("QA first"));
    assert!(!app.msgboxes.is_empty());
    app.answer_message_box(ndr::msgbox::IDNO, &ctx);
    assert_eq!(fs::read(&macro_file).unwrap(), first_bytes);
    flow.click(&mut app, &save);
    answer_text(&mut app, &ctx, Some("QA second"));
    assert_eq!(ndr::rename_macros::read(&macro_file).unwrap().len(), 2);
    let both_bytes = fs::read(&macro_file).unwrap();
    flow.size = egui::vec2(320.0, 250.0);
    flow.click(&mut app, &delete);
    assert!(!app.msgboxes.is_empty());
    app.answer_message_box(ndr::msgbox::IDNO, &ctx);
    assert_eq!(fs::read(&macro_file).unwrap(), both_bytes);
    flow.click(&mut app, &delete);
    assert!(!app.msgboxes.is_empty());
    app.answer_message_box(ndr::msgbox::IDYES, &ctx);
    let remaining = ndr::rename_macros::read(&macro_file).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].name, "QA first");
    assert_eq!(
        app.settings.values["AdvancedRenameMacros"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let cancel = compact_caption(&app, "formAdvRename.Caption.btnCancel");
    flow.click(&mut app, &cancel);
    assert!(app.original_dialogs.is_empty());
    app.dispatch("advancedRename", &ctx);
    let applied = compact_caption(&app, "formAdvRename.Caption.lApplyDest");
    flow.click(&mut app, &applied);
    let custom = app
        .language_pack
        .text("formAdvRename.ComboBox.cbMacroList", "Custom");
    flow.click(&mut app, &custom);
    flow.click(&mut app, "QA first");
    assert!(
        matches!(app.original_dialogs.last().map(|d| &d.kind), Some(DialogKind::AdvancedRename(f)) if f.macro_name.as_deref()==Some("QA first") && f.rules==[rule.clone()])
    );
    flow.click(&mut app, &delete);
    app.answer_message_box(ndr::msgbox::IDYES, &ctx);
    assert!(ndr::rename_macros::read(&macro_file).unwrap().is_empty());
    assert!(
        app.settings.values["AdvancedRenameMacros"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    flow.click(&mut app, &cancel);
    assert_eq!(fs::read(root.join("left/alpha.txt")).unwrap(), b"alpha.txt");
    assert_eq!(fs::read(root.join("left/beta.txt")).unwrap(), b"beta.txt");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn compact_macro_controls_reachable_in_every_locale() {
    for &(locale, _) in ndr::compat::BUILTIN_LANGUAGES {
        let (root, ctx, mut app) = fixture("compact-macro-reach", locale);
        set_app_fonts(&ctx, None, false, 1.0, locale);
        app.panes[0].selected = [row(&app, 0, "alpha.txt")].into_iter().collect();
        app.dispatch("advancedRename", &ctx);
        app.edit_dialog_kind(|kind| {
            if let DialogKind::AdvancedRename(f) = kind {
                f.rules = vec![compat::RenameRule {
                    action: "Insert".into(),
                    text: "QA_".into(),
                    position: "Prefix".into(),
                    ..Default::default()
                }];
                f.compact_page = 1;
                f.macro_name = Some("QA existing".into());
            }
        });
        let mut flow = CompactFlow::new(&ctx, 320.0, 250.0);
        let save = compact_caption(&app, "formAdvRename.Button.btnSaveMacro");
        let delete = compact_caption(&app, "formAdvRename.Button.btnDeleteMacro");
        let cancel = compact_caption(&app, "formAdvRename.Caption.btnCancel");
        let remove = compact_caption(&app, "formAdvRename.Caption.btnDeleteAction");
        let mut labels = flow.settled(&mut app);
        let point = labels
            .iter()
            .find(|(t, _)| *t == remove)
            .unwrap_or_else(|| panic!("{locale}: rule editor not visible"))
            .1
            .center();
        for _ in 0..8 {
            if labels.iter().any(|(t, _)| *t == save) && labels.iter().any(|(t, _)| *t == delete) {
                break;
            }
            flow.wheel_at(&mut app, point, egui::vec2(0.0, -48.0));
            labels = flow.settled(&mut app);
        }
        assert!(
            labels.iter().any(|(t, _)| *t == save) && labels.iter().any(|(t, _)| *t == delete),
            "{locale}: macro controls not reachable: {:?}",
            labels.iter().map(|x| &x.0).collect::<Vec<_>>()
        );
        assert!(
            labels.iter().any(|(t, _)| *t == cancel),
            "{locale}: cancel not fixed"
        );
        flow.click(&mut app, &save);
        assert!(
            matches!(
                app.original_dialogs.last().map(|d| &d.kind),
                Some(DialogKind::Prompt { .. })
            ),
            "{locale}: save button not actionable"
        );
        answer_text(&mut app, &ctx, None);
        flow.click(&mut app, &delete);
        assert!(
            !app.msgboxes.is_empty(),
            "{locale}: delete button not actionable"
        );
        app.answer_message_box(ndr::msgbox::IDNO, &ctx);
        assert!(
            !root
                .join("profile")
                .join(ndr::rename_macros::FILE_NAME)
                .exists()
        );
        flow.click(&mut app, &cancel);
        assert!(app.original_dialogs.is_empty());
        fs::remove_dir_all(root).unwrap();
        println!("macro controls {locale} PASS");
    }
}

#[test]
fn compact_tree_search_scroll_does_not_select_or_accept_stale_results() {
    let (root, ctx, mut app) = fixture("compact-tree-scroll", "en");
    let drive = root.join("drive");
    for n in 0..24 {
        fs::create_dir_all(drive.join(format!("needle_{n:02}"))).unwrap();
    }
    TREE_ROOT.with(|r| *r.borrow_mut() = drive.clone());
    app.system.tree_root = fake_tree_root;
    app.navigate(0, drive.clone(), false);
    wait_listing(&mut app, &ctx);
    app.active = 0;
    app.dispatch("folderTree", &ctx);
    let mut flow = CompactFlow::new(&ctx, 320.0, 250.0);
    let until = Instant::now() + Duration::from_secs(15);
    while matches!(app.original_dialogs.last().map(|d| &d.kind), Some(DialogKind::FolderTree(f)) if f.scan.is_some())
    {
        assert!(Instant::now() < until);
        flow.frame(&mut app, vec![], egui::Modifiers::NONE);
        thread::sleep(Duration::from_millis(5));
    }
    let search = compact_caption(&app, "formFolderTree.ToolButton.tbSearch");
    flow.click(&mut app, &search);
    assert!(
        matches!(app.original_dialogs.last().map(|d|&d.kind),Some(DialogKind::FolderTree(f)) if f.search.is_some()&&f.scan.is_none())
    );
    // Opening the search never launches a separate coverage scan.
    assert!(
        matches!(app.original_dialogs.last().map(|d|&d.kind),Some(DialogKind::FolderTree(f)) if f.search.is_some())
    );
    flow.settled(&mut app);
    flow.frame(
        &mut app,
        vec![egui::Event::Text("needle".into())],
        egui::Modifiers::NONE,
    );
    let button = compact_caption(&app, "formSearchFolder.Caption.btnSearch");
    flow.click(&mut app, &button);
    let state = |app: &App| match app.original_dialogs.last().map(|d| &d.kind) {
        Some(DialogKind::FolderTree(f)) => f
            .search
            .as_ref()
            .map(|s| (s.results.len(), s.selected, s.top_result)),
        _ => None,
    };
    assert_eq!(state(&app), Some((24, Some(0), 0)));
    let labels = flow.settled(&mut app);
    let point = labels
        .iter()
        .rev()
        .find(|(s, _)| s == "needle_00")
        .unwrap()
        .1
        .center();
    for _ in 0..6 {
        flow.wheel_at(&mut app, point, egui::vec2(0.0, -75.0));
    }
    assert!(matches!(state(&app),Some((24,Some(0),top)) if top>0));
    flow.press(&mut app, egui::Key::End, egui::Modifiers::NONE);
    let labels = flow.settled(&mut app);
    assert!(matches!(state(&app),Some((24,Some(23),top)) if top>0));
    assert!(labels.iter().any(|(s, _)| s == "needle_23"));
    flow.press(&mut app, egui::Key::Home, egui::Modifiers::NONE);
    assert_eq!(state(&app), Some((24, Some(0), 0)));
    // New search with no matches clears both the previous selection and offset.
    app.edit_dialog_kind(|kind| {
        if let DialogKind::FolderTree(f) = kind {
            f.search.as_mut().unwrap().query = "no-such-folder".into();
        }
    });
    flow.click(&mut app, &button);
    assert_eq!(state(&app), Some((0, None, 0)));
    flow.press(&mut app, egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(state(&app), Some((0, None, 0)));
    app.edit_dialog_kind(|kind| {
        if let DialogKind::FolderTree(f) = kind {
            f.search.as_mut().unwrap().query = "needle".into();
        }
    });
    flow.click(&mut app, &button);
    assert_eq!(state(&app), Some((24, Some(0), 0)));
    app.edit_dialog_kind(|kind| {
        if let DialogKind::FolderTree(f) = kind {
            f.search.as_mut().unwrap().query.clear();
        }
    });
    flow.click(&mut app, &button);
    assert_eq!(state(&app), Some((0, None, 0)));
    flow.press(&mut app, egui::Key::Escape, egui::Modifiers::NONE);
    assert_eq!(state(&app), None);
    let cancel = compact_caption(&app, "formFolderTree.Caption.btnCancel");
    flow.click(&mut app, &cancel);
    assert!(app.original_dialogs.is_empty());
    assert_eq!(app.panes[0].path, drive);
    fs::remove_dir_all(root).unwrap();
}

fn fake_multi_tree_root(path: &str) -> String {
    TREE_ROOT.with(|r| {
        let base = r.borrow();
        Path::new(path)
            .strip_prefix(&*base)
            .ok()
            .and_then(|p| p.components().next())
            .map(|c| format!("{}\\", base.join(c.as_os_str()).display()))
            .unwrap_or_default()
    })
}
fn fake_multi_tree_drives() -> Vec<PathBuf> {
    TREE_ROOT.with(|r| {
        (0..12)
            .map(|n| r.borrow().join(format!("drive_{n:02}")))
            .collect()
    })
}

#[test]
fn compact_tree_multiple_drives_and_favorite_selection_are_bounded() {
    let (root, ctx, mut app) = fixture("compact-tree-drives", "en");
    let base = root.join("drives");
    TREE_ROOT.with(|r| *r.borrow_mut() = base.clone());
    let drives = fake_multi_tree_drives();
    for p in &drives {
        fs::create_dir_all(p.join("target")).unwrap();
    }
    app.system.tree_root = fake_multi_tree_root;
    app.system.ready_drives = fake_multi_tree_drives;
    app.settings
        .values
        .insert("SaveFolderTreeState".into(), true.into());
    app.settings.set_strings(
        "Favorites",
        (0..20)
            .map(|n| drives[n % 12].join("target").to_string_lossy().into_owned())
            .collect(),
    );
    app.settings.set_strings(
        "FavoriteNames",
        (0..20).map(|n| format!("QA favorite {n:02}")).collect(),
    );
    app.navigate(0, drives[0].clone(), false);
    wait_listing(&mut app, &ctx);
    app.active = 0;
    app.dispatch("folderTree", &ctx);
    let mut flow = CompactFlow::new(&ctx, 320.0, 250.0);
    fn wait_tree(flow: &mut CompactFlow, app: &mut App) {
        let until = Instant::now() + Duration::from_secs(15);
        while matches!(app.original_dialogs.last().map(|d|&d.kind),Some(DialogKind::FolderTree(f)) if f.scan.is_some())
        {
            assert!(Instant::now() < until);
            flow.frame(app, vec![], egui::Modifiers::NONE);
            thread::sleep(Duration::from_millis(5));
        }
    }
    wait_tree(&mut flow, &mut app);
    let state = |app: &App| match app.original_dialogs.last().map(|d| &d.kind) {
        Some(DialogKind::FolderTree(f)) => (
            f.drive.clone(),
            f.top_drive,
            f.address.clone(),
            f.favorites_open,
        ),
        _ => panic!("tree"),
    };
    let initial = state(&app);
    let addr = compact_caption(&app, "formFolderTree.Caption.lAddress");
    let labels = flow.settled(&mut app);
    let p = labels
        .iter()
        .find(|(t, _)| *t == addr)
        .unwrap()
        .1
        .left_top()
        + egui::vec2(15.0, 34.0);
    for _ in 0..16 {
        flow.wheel_at(&mut app, p, egui::vec2(0.0, -75.0));
    }
    let after = state(&app);
    assert_eq!(after.0, initial.0);
    assert!(after.1 >= 8 && after.1 < 12, "drive scroll: {after:?}");
    flow.click_at(&mut app, p);
    wait_tree(&mut flow, &mut app);
    assert_ne!(state(&app).0, initial.0, "select a previously hidden drive");
    let favorite = compact_caption(&app, "formFolderTree.ToolButton.tbFavorites") + " ▼";
    flow.click(&mut app, &favorite);
    assert!(state(&app).3);
    let labels = flow.settled(&mut app);
    let first = labels
        .iter()
        .find(|(s, _)| s == "QA favorite 00")
        .unwrap()
        .1
        .center();
    for _ in 0..12 {
        flow.wheel_at(&mut app, first, egui::vec2(0.0, -130.0));
    }
    let labels = flow.settled(&mut app);
    assert!(
        labels.iter().any(|(s, _)| s == "QA favorite 19"),
        "last favorite is reachable: {:?}",
        labels.iter().map(|x| &x.0).collect::<Vec<_>>()
    );
    flow.click(&mut app, "QA favorite 19");
    wait_tree(&mut flow, &mut app);
    assert!(!state(&app).3);
    let wanted = drives[7].join("target");
    assert_eq!(Path::new(&state(&app).2), wanted);
    let ok = compact_caption(&app, "formFolderTree.Caption.btnOk");
    flow.click(&mut app, &ok);
    wait_listing(&mut app, &ctx);
    assert_eq!(app.panes[0].path, wanted);
    assert!(drives.iter().all(|p| p.join("target").is_dir()));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn compact_sync_preview_selects_saves_and_copies_only_checked_items() {
    let (root, ctx, mut app) = compare_fixture("compact-sync-preview", "en");
    app.dispatch("synchronize", &ctx);
    app.answer_dialog(DialogResult::Choice(Some(0)), &ctx);
    app.answer_dialog(DialogResult::Choice(Some(1)), &ctx);
    wait_job(&mut app, &ctx);
    assert_eq!(comparison(&app).rows.len(), 4);
    let mut flow = CompactFlow::new(&ctx, 320.0, 250.0);
    let clear = app
        .language_pack
        .text("NDR.UI_COMPARE_CLEAR_ALL", "Clear all");
    let all = app
        .language_pack
        .text("NDR.UI_COMPARE_SELECT_ALL", "Select all");
    let commit = app
        .language_pack
        .text("NDR.UI_COMPARE_SYNC_SELECTED", "Synchronize selected");
    flow.click(&mut app, &clear);
    assert!(comparison(&app).included().is_empty());
    flow.click(&mut app, &commit);
    assert!(!app.msgboxes.is_empty());
    assert!(!root.join("right/alpha.txt").exists());
    app.answer_message_box(1, &ctx);
    flow.click(&mut app, &all);
    assert_eq!(comparison(&app).included().len(), 4);
    flow.size = egui::vec2(480.0, 360.0);
    let labels = flow.settled(&mut app);
    let point = labels
        .iter()
        .find(|(s, _)| s == "alpha.txt")
        .unwrap()
        .1
        .center();
    let left_label = format!(
        "{}: {}",
        app.language_pack.text("NDR.UI_COMPARE_LEFT", "Left"),
        root.join("left").display()
    );
    let left_x = labels
        .iter()
        .find(|(s, _)| *s == left_label)
        .unwrap()
        .1
        .left();
    // The first visible column is the 36pt checkbox; clicking its center
    // must toggle only that one included row.
    flow.click_at(&mut app, egui::pos2(left_x + 18.0, point.y));
    assert_eq!(comparison(&app).included().len(), 3);
    assert!(
        !comparison(&app)
            .rows
            .iter()
            .find(|r| r.difference.relative == "alpha.txt")
            .unwrap()
            .include
    );
    flow.wheel_at(&mut app, point, egui::vec2(-1200.0, 0.0));
    let labels = flow.settled(&mut app);
    let right_modified = app
        .language_pack
        .text("NDR.UI_COMPARE_COLUMN_RIGHT_MODIFIED", "Right modified");
    assert!(
        labels.iter().any(|(s, _)| *s == right_modified),
        "horizontal metadata column: {:?}",
        labels.iter().map(|x| &x.0).collect::<Vec<_>>()
    );
    assert_eq!(comparison(&app).included().len(), 3);
    app.save_dialog = pick_save_target;
    SAVE_TARGET.with(|t| *t.borrow_mut() = Some(root.join("sync.tsv")));
    let save = compact_caption(&app, "formSyncPreview.Caption.btnSave");
    flow.click(&mut app, &save);
    let report = fs::read(root.join("sync.tsv")).unwrap();
    assert!(report.starts_with(&[0xef, 0xbb, 0xbf]));
    assert!(String::from_utf8_lossy(&report).contains("alpha.txt"));
    flow.click(&mut app, &commit);
    app.answer_dialog(DialogResult::Choice(Some(1)), &ctx);
    assert!(!app.msgboxes.is_empty());
    assert_eq!(fs::read(root.join("right/beta.txt")).unwrap(), b"BETA.TXT");
    app.answer_message_box(ndr::msgbox::IDYES, &ctx);
    wait_job(&mut app, &ctx);
    assert_eq!(fs::read(root.join("right/beta.txt")).unwrap(), b"beta.txt");
    assert!(root.join("right/gamma.log").exists() && root.join("right/Alphabet.doc").exists());
    assert!(!root.join("right/alpha.txt").exists());
    assert_eq!(fs::read(root.join("right/omega.txt")).unwrap(), b"omega");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn compact_search_scroll_reaches_options_and_runs_real_search() {
    let (root, ctx, mut app) = fixture("compact-search", "ko");
    fs::write(root.join("left/folder1/inner-alpha.txt"), b"inner").unwrap();
    app.dispatch("search", &ctx);
    let mut flow = CompactFlow::new(&ctx, 480.0, 360.0);
    let search = app.language_pack.text("RES.SEARCH", "Search");
    let cancel = app.language_pack.text("RES.CANCEL", "Cancel");
    let labels = flow.settled(&mut app);
    assert!(labels.iter().any(|(t, _)| *t == search) && labels.iter().any(|(t, _)| *t == cancel));
    // Scroll the body until the filename and bottom options can be edited.
    let root_label = app
        .language_pack
        .text("formNDRSearch.Caption.lRoot", "Search in");
    let p = labels
        .iter()
        .find(|(t, _)| *t == root_label)
        .unwrap()
        .1
        .center();
    for _ in 0..2 {
        flow.wheel_at(&mut app, p, egui::vec2(0.0, -115.0));
    }
    flow.settled(&mut app);
    app.edit_dialog_kind(|kind| {
        if let DialogKind::Search(f) = kind {
            f.patterns = "*alpha*".into();
            f.recursive = true;
            f.folders = false;
        }
    });
    for _ in 0..12 {
        flow.wheel_at(&mut app, p, egui::vec2(0.0, -180.0));
    }
    let labels = flow.settled(&mut app);
    let opt = app
        .language_pack
        .text("formNDRSearch.Caption.chkMatchCase", "Match case");
    assert!(
        labels.iter().any(|(t, _)| *t == opt),
        "bottom search options are reachable: {:?}",
        labels.iter().map(|x| &x.0).collect::<Vec<_>>()
    );
    flow.click(&mut app, &opt);
    assert!(
        matches!(app.original_dialogs.last().map(|d|&d.kind),Some(DialogKind::Search(f)) if f.match_case)
    );
    flow.size = egui::vec2(320.0, 250.0);
    flow.click(&mut app, &search);
    wait_job(&mut app, &ctx);
    assert!(app.original_dialogs.is_empty());
    let names: Vec<_> = app.panes[0]
        .entries
        .iter()
        .filter(|e| !e.is_parent())
        .map(|e| e.name.clone())
        .collect();
    assert!(
        names.contains(&"alpha.txt".into()) && names.contains(&"inner-alpha.txt".into()),
        "{names:?}"
    );
    assert!(!names.contains(&"Alphabet.doc".into()) && !names.contains(&"beta.txt".into()));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn compact_archive_formats_and_scroll_preserve_real_zip_bytes() {
    let (root, ctx, mut app) = fixture("compact-archive", "ko");
    app.panes[0].selected = [row(&app, 0, "alpha.txt"), row(&app, 0, "beta.txt")]
        .into_iter()
        .collect();
    app.dispatch("createArchive", &ctx);
    let mut flow = CompactFlow::new(&ctx, 480.0, 360.0);
    flow.click(&mut app, "7z");
    assert!(
        matches!(app.original_dialogs.last().map(|d|&d.kind),Some(DialogKind::ArchiveCreate(f)) if f.file_name.ends_with(".7z"))
    );
    flow.click(&mut app, "zip");
    assert!(
        matches!(app.original_dialogs.last().map(|d|&d.kind),Some(DialogKind::ArchiveCreate(f)) if f.file_name.ends_with(".zip"))
    );
    app.edit_dialog_kind(|kind| {
        if let DialogKind::ArchiveCreate(f) = kind {
            f.file_name = "compact.zip".into();
            f.volume.clear();
            f.password.clear();
        }
    });
    flow.size = egui::vec2(320.0, 250.0);
    let labels = flow.settled(&mut app);
    let first = compact_caption(&app, "formAddToArchive.Caption.lSecName");
    let p = labels.iter().find(|(t, _)| *t == first).unwrap().1.center();
    for _ in 0..8 {
        flow.wheel_at(&mut app, p, egui::vec2(0.0, -130.0));
    }
    let labels = flow.settled(&mut app);
    let password = compact_caption(&app, "formAddToArchive.Caption.lPassword");
    assert!(
        labels.iter().any(|(t, _)| *t == password),
        "archive password field is reachable: {:?}",
        labels.iter().map(|x| &x.0).collect::<Vec<_>>()
    );
    let create = compact_caption(&app, "formAddToArchive.Caption.btnOk");
    flow.click(&mut app, &create);
    wait_job(&mut app, &ctx);
    let archive = root.join("left/compact.zip");
    assert!(archive.is_file(), "{:?}", app.status);
    let rows = ndr::archive::list(&archive, None).unwrap();
    assert_eq!(rows.len(), 2);
    let cancel = std::sync::atomic::AtomicBool::new(false);
    for (name, bytes) in [
        ("alpha.txt", b"alpha.txt".as_slice()),
        ("beta.txt", b"beta.txt".as_slice()),
    ] {
        let path = ndr::archive::extract_entry_to_temp(&archive, None, name, &cancel).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let _ = fs::remove_file(path);
        assert_eq!(fs::read(root.join("left").join(name)).unwrap(), bytes);
    }
    fs::remove_dir_all(root).unwrap();
}

/// Original miFolderTreeClick 0x43c81a -> FUN_0040ca90 -> TfFolderTree: selects the initial path (scans drives when there is no tree file),
/// moves with the arrows (ArrowKey 0x7e7c3c: Down = next item on the same level), Enter (btnOk Default) = move the current pane to that path. Saves the tree file on close.
#[test]
fn batch1010_f10_drive_and_search_backgrounds_follow_tree_theme() {
    let (root, ctx, mut app) = fixture("foldertree-theme", "en");
    for theme in ndr::styles::THEMES {
        app.settings.set_text("Theme", theme);
        app.apply_preferences(&ctx);
        app.open_shot_sample("foldertree-search-many");
        let colors = super::folder_tree_dialog::TreeColors::read(&app.settings);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200., 720.),
            )),
            ..Default::default()
        };
        let DialogKind::FolderTree(form) = &mut app.original_dialogs.last_mut().unwrap().kind
        else {
            panic!("folder tree")
        };
        let language = &app.language_pack;
        let mut draw = |ctx: &egui::Context| {
            egui::CentralPanel::default().show(ctx, |ui| {
                super::folder_tree_dialog::folder_tree_ui(
                    ui,
                    form,
                    language,
                    &colors,
                    egui::vec2(800., 600.),
                    true,
                    &[],
                );
            });
        };
        let _ = ctx.run(raw.clone(), &mut draw);
        let output = ctx.run(raw, &mut draw);
        let drive_back = colors
            .back
            .lerp_to_gamma(super::views::tree_glyph_color(colors.back, false), 0.06);
        let mut drive = 0;
        let mut search = 0;
        fn visit(
            s: &egui::Shape,
            drive_back: Color32,
            back: Color32,
            drive: &mut usize,
            search: &mut usize,
        ) {
            match s {
                egui::Shape::Vec(v) => {
                    for s in v {
                        visit(s, drive_back, back, drive, search);
                    }
                }
                egui::Shape::Rect(r) => {
                    if r.fill == drive_back
                        && (r.rect.width() - 43.).abs() < 1.
                        && r.rect.height() > 40.
                    {
                        *drive += 1;
                    }
                    if r.fill == back && (r.rect.width() - 533.).abs() < 2. && r.rect.height() > 40.
                    {
                        *search += 1;
                    }
                }
                _ => {}
            }
        }
        for shape in &output.shapes {
            visit(
                &shape.shape,
                drive_back,
                colors.back,
                &mut drive,
                &mut search,
            );
        }
        assert!(
            drive > 0 && search > 0,
            "{theme} drive={drive} search={search}"
        );
        app.answer_dialog(DialogResult::FolderTree(None), &ctx);
    }
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch1628_wsl_tree_delete_uses_permanent_confirmation_and_verified_removal() {
    let (root, ctx, mut app) = fixture("wsl-tree-delete", "en");
    app.system.shell_delete = |_, _| panic!("WSL must not use synchronous shell delete");
    let base = r"\\wsl.localhost\Ubuntu\tmp";
    let mut form =
        super::folder_tree_dialog::FolderTreeForm::new(&app.settings, &app.profile, vec![], vec![]);
    form.drive = base.into();
    form.tree = ndr::folder_tree::Tree::with_root(base);
    let item = form
        .tree
        .add_child(form.tree.root.unwrap(), "test-only")
        .unwrap();
    form.tree.assign_rows();
    form.focused = Some(item);
    let path = PathBuf::from(form.tree.full_path(item));
    app.push_original_dialog(
        "Tree".into(),
        DialogKind::FolderTree(Box::new(form)),
        |_, _, _| {},
    );
    app.finish_delete_route(vec![path.clone()], Some(path.clone()), true, false, true);
    assert!(matches!(
        &app.original_dialogs.last().unwrap().kind,
        DialogKind::DeleteWarning {
            show_delete: true,
            ..
        }
    ));
    app.answer_dialog(DialogResult::DeleteWarning(DeleteWarningChoice::No), &ctx);
    assert!(app.job.is_none());
    let DialogKind::FolderTree(form) = &app.original_dialogs.last().unwrap().kind else {
        panic!("tree must remain open")
    };
    assert_eq!(form.tree.count(), 2);
    // This callback is purely a tree update: it must not perform file I/O.
    app.folder_tree_delete_checked(&path, true);
    let DialogKind::FolderTree(form) = &app.original_dialogs.last().unwrap().kind else {
        panic!("tree must remain open")
    };
    assert_eq!(form.tree.count(), 1);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn folder_tree_window_follows_the_original_tffoldertree() {
    let (root, ctx, mut app) = fixture("foldertree", "ko");
    // This test exercises grandchildren regardless of the absolute depth
    // of the isolated TEMP root. Depth limiting has its own scan tests.
    app.settings
        .values
        .insert("FolderTreeDepth".into(), serde_json::json!(0));
    let drive = root.join("drive");
    for dir in ["x/a/a1", "x/a/a2", "x/b", "x/c", "y"] {
        fs::create_dir_all(drive.join(dir)).unwrap();
    }
    TREE_ROOT.with(|r| *r.borrow_mut() = drive.clone());
    app.system.tree_root = fake_tree_root;
    let start = drive.join("x").join("a");
    app.settings.set_strings(
        "Favorites",
        vec![drive.join("y").to_string_lossy().into_owned()],
    );
    app.settings.set_strings("FavoriteNames", vec!["Y".into()]);
    app.navigate(0, start.clone(), false);
    wait_listing(&mut app, &ctx);
    app.active = 0;
    app.dispatch("folderTree", &ctx);
    assert!(matches!(
        app.original_dialogs.last().map(|d| &d.kind),
        Some(DialogKind::FolderTree(_))
    ));
    assert_eq!(
        app.original_dialogs.last().unwrap().title,
        app.language_pack.text("formFolderTree.Form.Caption", "?")
    );
    let end = Instant::now() + Duration::from_secs(20);
    while matches!(app.original_dialogs.last().map(|d| &d.kind), Some(DialogKind::FolderTree(form)) if form.scan.is_some())
    {
        assert!(Instant::now() < end, "scan timeout");
        frame(&mut app, &ctx, vec![]);
        thread::sleep(Duration::from_millis(10));
    }
    let form = |app: &App| match app.original_dialogs.last().map(|d| &d.kind) {
        Some(DialogKind::FolderTree(form)) => (
            form.address.clone(),
            form.focused.map(|i| form.tree.items[i].name.to_string()),
        ),
        _ => panic!("no folder tree"),
    };
    assert_eq!(
        form(&app),
        (start.to_string_lossy().into_owned(), Some("a".to_owned())),
        "SetPath(처음 경로)"
    );
    frame(&mut app, &ctx, vec![key(egui::Key::ArrowDown)]);
    assert_eq!(
        form(&app).1.as_deref(),
        Some("b"),
        "↓ = next item on the same level"
    );
    frame(&mut app, &ctx, vec![key(egui::Key::ArrowLeft)]);
    assert_eq!(form(&app).1.as_deref(), Some("x"), "← = parent");
    frame(&mut app, &ctx, vec![key(egui::Key::ArrowRight)]);
    assert_eq!(
        form(&app).1.as_deref(),
        Some("a"),
        "→ = next visible (first child, same row)"
    );
    // miCreateNewFolderClick 0x425b68 (F7): TfGetText(TITLE_NEWFOLDER, MSG_NEWFOLDER, today's date) -> creates it, adds it to the tree and selects it.
    frame(&mut app, &ctx, vec![key(egui::Key::F7)]);
    let (title, message, value) = top_prompt(&app);
    assert_eq!(
        (title, message, value),
        (
            root_text(&app, "TITLE_NEWFOLDER"),
            root_text(&app, "MSG_NEWFOLDER"),
            ndr::names::new_folder_default_name()
        )
    );
    answer_text(&mut app, &ctx, Some("new"));
    assert!(start.join("new").is_dir());
    assert_eq!(
        form(&app),
        (
            start.join("new").to_string_lossy().into_owned(),
            Some("new".to_owned())
        )
    );
    // miRenameClick 0x425e6c (F2): TfGetText(RENAME, MSG_RENAME(name, 1, 1), name) -> MoveFileW.
    frame(&mut app, &ctx, vec![key(egui::Key::F2)]);
    let (title, message, value) = top_prompt(&app);
    assert_eq!(
        (title, value),
        (root_text(&app, "RENAME"), "new".to_owned())
    );
    assert_eq!(
        message,
        root_text(&app, "MSG_RENAME")
            .replacen("%s", "new", 1)
            .replacen("%d", "1", 2)
    );
    answer_text(&mut app, &ctx, Some("renamed"));
    assert!(start.join("renamed").is_dir() && !start.join("new").exists());
    assert_eq!(
        form(&app),
        (
            start.join("renamed").to_string_lossy().into_owned(),
            Some("renamed".to_owned())
        )
    );
    // FUN_004266ac (Del): deletes, removes it from the tree and selects the parent.
    frame(&mut app, &ctx, vec![key(egui::Key::Delete)]);
    assert!(!start.join("renamed").exists());
    assert_eq!(form(&app).1.as_deref(), Some("a"));
    frame(
        &mut app,
        &ctx,
        vec![key(egui::Key::ArrowRight), key(egui::Key::ArrowLeft)],
    );
    assert_eq!(form(&app).1.as_deref(), Some("a"));
    let with = |key: egui::Key, modifiers: egui::Modifiers| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    };
    // pmFavorites (FUN_004259e0): Shift+F1 = SetPath to favorite 0.
    frame(
        &mut app,
        &ctx,
        vec![with(egui::Key::F1, egui::Modifiers::SHIFT)],
    );
    assert_eq!(form(&app).1.as_deref(), Some("y"), "Shift+F1 = favorite 0");
    // tbSearchClick (Ctrl+F) -> TfSearchFolder: Enter = StrStrIW search (all items), Enter in the list = SetPath to that path.
    frame(
        &mut app,
        &ctx,
        vec![with(egui::Key::F, egui::Modifiers::CTRL)],
    );
    let until = Instant::now() + Duration::from_secs(20);
    while matches!(app.original_dialogs.last().map(|d|&d.kind),Some(DialogKind::FolderTree(f)) if f.scan.is_some())
    {
        assert!(Instant::now() < until, "explicit search index timeout");
        frame(&mut app, &ctx, vec![]);
        thread::sleep(Duration::from_millis(5));
    }
    frame(&mut app, &ctx, vec![]);
    app.edit_dialog_kind(|kind| {
        if let DialogKind::FolderTree(form) = kind {
            form.search.as_mut().unwrap().query = "A2".into()
        }
    });
    frame(&mut app, &ctx, vec![key(egui::Key::Enter)]);
    let results = match app.original_dialogs.last().map(|d| &d.kind) {
        Some(DialogKind::FolderTree(form)) => form
            .search
            .as_ref()
            .map(|s| (s.results.clone(), s.selected)),
        _ => None,
    };
    assert_eq!(
        results,
        Some((
            vec![start.join("a2").to_string_lossy().into_owned()],
            Some(0)
        ))
    );
    frame(&mut app, &ctx, vec![key(egui::Key::Enter)]);
    assert_eq!(
        form(&app).1.as_deref(),
        Some("a2"),
        "lbResult Enter = SetPath"
    );
    frame(&mut app, &ctx, vec![key(egui::Key::ArrowLeft)]);
    assert_eq!(form(&app).1.as_deref(), Some("a"));
    let DialogKind::FolderTree(live) = &app.original_dialogs.last().unwrap().kind else {
        panic!("tree must remain open")
    };
    let saved_options = live.options.clone();
    frame(
        &mut app,
        &ctx,
        vec![key(egui::Key::ArrowDown), key(egui::Key::Enter)],
    );
    assert!(app.original_dialogs.is_empty(), "Enter = btnOk(Default)");
    wait_listing(&mut app, &ctx);
    assert_eq!(app.panes[0].path, drive.join("x").join("b"));
    let saved: Vec<_> = fs::read_dir(root.join("profile").join("cache").join("folder_tree"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(
        saved.len(),
        2,
        "complete tree and verified coverage are saved on close"
    );
    let legacy = saved
        .iter()
        .find(|e| e.path().extension().is_some_and(|ext| ext == "xcd"))
        .unwrap()
        .path();
    let coverage = ndr::folder_snapshot::file(&legacy);
    let tree =
        ndr::folder_tree::load_file(&legacy).expect("complete legacy snapshot remains readable");
    assert!(fs::read(coverage).unwrap().starts_with(b"NDRFTV4\0"));
    let restored = ndr::folder_snapshot::load(
        &legacy,
        &drive,
        &saved_options,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .expect("verified binary coverage is readable");
    assert!(restored.partial.is_none());
    assert_eq!(restored.tree.count(), tree.count());
    fs::remove_dir_all(root).unwrap();
}

/// User request: inside an archive new folder, empty file, rename and delete; copy and move into the archive; move out of the archive; copy from a subfolder.
#[test]
fn batch45085_archive_delete_uses_three_button_fallback_and_preserves_cancel() {
    let (root, ctx, mut app) = fixture("archive-delete-fallback", "ko");
    let source = root.join("source");
    fs::create_dir_all(source.join("nested")).unwrap();
    for name in ["yes.txt", "delete.txt", "keep.txt"] {
        fs::write(source.join("nested").join(name), name).unwrap();
    }
    let zip = root.join("left/owned.zip");
    let cancel = std::sync::atomic::AtomicBool::new(false);
    ndr::archive::create(&[source.join("nested")], &zip, None, &cancel).unwrap();
    app.refresh(0);
    wait_listing(&mut app, &ctx);
    app.active = 0;
    app.panes[0].cursor = row(&app, 0, "owned.zip");
    app.open_current();
    wait_listing(&mut app, &ctx);
    app.panes[0].cursor = row(&app, 0, "nested");
    app.open_current();
    wait_listing(&mut app, &ctx);
    let original = fs::read(&zip).unwrap();
    app.settings.set_flag("ShowDeleteButton", false);
    app.settings.set_flag("ConfirmDelete", false);
    let confirm = |app: &App, name: &str| {
        assert!(
            matches!(&app.original_dialogs.last().unwrap().kind,DialogKind::DeleteWarning{message,show_delete:true,default_button:2} if *message==app.delete_warning_message(DeleteWarningMode::NetworkDelete,1,name))
        );
    };
    app.panes[0].cursor = row(&app, 0, "keep.txt");
    app.delete_items(true);
    confirm(&app, "keep.txt");
    answer_warning(&mut app, &ctx, DeleteWarningChoice::No);
    assert_eq!(fs::read(&zip).unwrap(), original);
    app.delete_items(false);
    confirm(&app, "keep.txt");
    frame(&mut app, &ctx, vec![]);
    frame(&mut app, &ctx, vec![key(egui::Key::Escape)]);
    assert!(app.original_dialogs.is_empty());
    assert_eq!(fs::read(&zip).unwrap(), original);
    app.panes[0].cursor = row(&app, 0, "yes.txt");
    app.delete_items(true);
    confirm(&app, "yes.txt");
    answer_warning(&mut app, &ctx, DeleteWarningChoice::Yes);
    wait_job(&mut app, &ctx);
    assert!(app.panes[0].entries.iter().all(|e| e.name != "yes.txt"));
    app.panes[0].cursor = row(&app, 0, "delete.txt");
    app.delete_items(true);
    confirm(&app, "delete.txt");
    frame(&mut app, &ctx, vec![]);
    frame(&mut app, &ctx, vec![key(egui::Key::D)]);
    wait_job(&mut app, &ctx);
    let keys: Vec<_> = ndr::archive::list(&zip, None)
        .unwrap()
        .into_iter()
        .map(|e| e.key.replace('\\', "/"))
        .collect();
    assert!(keys.iter().any(|k| k == "nested/keep.txt"));
    assert!(
        !keys
            .iter()
            .any(|k| k.ends_with("yes.txt") || k.ends_with("delete.txt"))
    );
    for name in ["yes.txt", "delete.txt", "keep.txt"] {
        assert_eq!(
            fs::read(source.join("nested").join(name)).unwrap(),
            name.as_bytes()
        );
    }
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_items_can_be_created_renamed_deleted_added_and_moved() {
    let (root, ctx, mut app) = fixture("archive-edit", "ko");
    let (left, right) = (root.join("left"), root.join("right"));
    let source = root.join("src");
    fs::create_dir_all(source.join("dir/sub")).unwrap();
    fs::write(source.join("a.txt"), b"a").unwrap();
    fs::write(source.join("dir/sub/c.txt"), b"c").unwrap();
    let zip = left.join("pack.zip");
    ndr::archive::create(
        &[source.join("a.txt"), source.join("dir")],
        &zip,
        None,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .unwrap();
    app.refresh(0);
    wait_listing(&mut app, &ctx);
    app.active = 0;
    app.panes[0].cursor = row(&app, 0, "pack.zip");
    app.open_current();
    wait_listing(&mut app, &ctx);
    assert!(app.panes[0].archive.is_some());
    let names = |app: &App| {
        app.panes[0]
            .entries
            .iter()
            .map(|e| e.name.clone())
            .collect::<Vec<_>>()
    };
    // New folder.
    app.new_folder();
    answer_text(&mut app, &ctx, Some("made"));
    wait_job(&mut app, &ctx);
    assert!(
        names(&app).contains(&"made".to_owned()),
        "{:?} / {}",
        names(&app),
        app.status
    );
    // Empty file.
    app.create_empty_file();
    answer_text(&mut app, &ctx, Some("empty.txt"));
    wait_job(&mut app, &ctx);
    assert!(
        app.panes[0]
            .entries
            .iter()
            .any(|e| e.name == "empty.txt" && e.size == 0),
        "{:?}",
        names(&app)
    );
    // Rename.
    app.panes[0].selected.clear();
    app.panes[0].cursor = row(&app, 0, "a.txt");
    app.rename_items();
    app.answer_dialog(DialogResult::Rename(Some(("b".into(), "txt".into()))), &ctx);
    wait_job(&mut app, &ctx);
    assert!(
        names(&app).contains(&"b.txt".to_owned()) && !names(&app).contains(&"a.txt".to_owned()),
        "{:?}",
        names(&app)
    );
    // Delete (yes to the delete warning).
    app.panes[0].cursor = row(&app, 0, "made");
    app.delete_items(true);
    answer_warning(&mut app, &ctx, DeleteWarningChoice::Yes);
    wait_job(&mut app, &ctx);
    assert!(
        !names(&app).contains(&"made".to_owned()),
        "{:?}",
        names(&app)
    );
    // Local -> archive copy (source stays) and move (source removed).
    fs::write(right.join("new.txt"), b"new").unwrap();
    fs::write(right.join("moved.txt"), b"moved").unwrap();
    app.refresh(1);
    wait_listing(&mut app, &ctx);
    app.active = 1;
    app.panes[1].cursor = row(&app, 1, "new.txt");
    app.copy_to_other(1, false, &ctx);
    wait_job(&mut app, &ctx);
    app.panes[1].cursor = row(&app, 1, "moved.txt");
    app.copy_to_other(1, true, &ctx);
    wait_job(&mut app, &ctx);
    assert!(
        names(&app).contains(&"new.txt".to_owned())
            && names(&app).contains(&"moved.txt".to_owned()),
        "{:?}",
        names(&app)
    );
    assert!(right.join("new.txt").is_file() && !right.join("moved.txt").exists());
    // Archive -> local move: extract and delete from the archive.
    app.active = 0;
    app.panes[0].cursor = row(&app, 0, "b.txt");
    app.copy_to_other(0, true, &ctx);
    wait_job(&mut app, &ctx);
    assert_eq!(fs::read(right.join("b.txt")).unwrap(), b"a");
    assert!(
        !names(&app).contains(&"b.txt".to_owned()),
        "{:?}",
        names(&app)
    );
    // Copying from a subfolder places items without that sub path.
    app.panes[0].cursor = row(&app, 0, "dir");
    app.open_current();
    wait_listing(&mut app, &ctx);
    assert!(
        app.panes[0].entries.iter().any(|e| e.name == "sub"),
        "{:?} {:?} {:?}",
        names(&app),
        app.panes[0].archive.as_ref().map(|a| a.prefix.clone()),
        ndr::archive::list(&zip, None)
            .unwrap()
            .into_iter()
            .map(|e| (e.key, e.is_dir))
            .collect::<Vec<_>>()
    );
    app.panes[0].cursor = row(&app, 0, "sub");
    app.copy_to_other(0, false, &ctx);
    wait_job(&mut app, &ctx);
    assert_eq!(fs::read(right.join("sub").join("c.txt")).unwrap(), b"c");
    assert!(
        !right.join("dir").exists(),
        "the archive folder path is not recreated"
    );
    // Files added into the archive go under the current archive folder.
    app.active = 1;
    app.refresh(1);
    wait_listing(&mut app, &ctx);
    app.panes[1].cursor = row(&app, 1, "new.txt");
    app.copy_to_other(1, false, &ctx);
    wait_job(&mut app, &ctx);
    let keys: Vec<String> = ndr::archive::list(&zip, None)
        .unwrap()
        .into_iter()
        .map(|e| e.key.replace('\\', "/"))
        .collect();
    assert!(
        keys.iter().any(|k| k == "dir/new.txt") && keys.iter().any(|k| k == "dir/sub/c.txt"),
        "{keys:?}"
    );
    let _ = fs::remove_dir_all(root);
}

/// Adding into an archive asks with the original TfFileExists on a name conflict (destination = the archive item's size), and skipped items keep their source even on a move.
/// The right-drag menu of an archive pane enables only copy and move, and dropping on a folder row goes into that archive folder.
#[test]
fn archive_conflicts_ask_and_drops_into_archive_folders() {
    let (root, ctx, mut app) = fixture("archive-conflict", "ko");
    let (left, right) = (root.join("left"), root.join("right"));
    let source = root.join("src");
    fs::create_dir_all(source.join("dir")).unwrap();
    fs::write(source.join("a.txt"), b"a").unwrap();
    fs::write(source.join("keep.txt"), b"inside").unwrap();
    fs::write(source.join("dir/x.txt"), b"x").unwrap();
    let zip = left.join("pack.zip");
    ndr::archive::create(
        &[
            source.join("a.txt"),
            source.join("keep.txt"),
            source.join("dir"),
        ],
        &zip,
        None,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .unwrap();
    for (name, body) in [
        ("a.txt", "newer"),
        ("b.txt", "b"),
        ("c.txt", "c"),
        ("keep.txt", "outside"),
    ] {
        fs::write(right.join(name), body).unwrap();
    }
    app.refresh(0);
    app.refresh(1);
    wait_listing(&mut app, &ctx);
    app.active = 0;
    app.panes[0].cursor = row(&app, 0, "pack.zip");
    app.open_current();
    wait_listing(&mut app, &ctx);
    let read = |key: &str| {
        let out = root.join(format!(
            "read-{}-{}",
            key.replace('/', "-"),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        ndr::archive::extract_entries(
            &zip,
            &out,
            &[key.into()],
            None,
            &std::sync::atomic::AtomicBool::new(false),
            &mut |_, _| ndr::fsops::ConflictChoice::Overwrite,
            &mut |_, _| None,
            &mut |_, _, _| {},
        )
        .unwrap();
        fs::read_to_string(out.join(key.rsplit('/').next().unwrap())).unwrap()
    };
    let wait_conflict = |app: &mut App| -> (PathBuf, bool, Option<u64>, bool) {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(
                Instant::now() < end,
                "no conflict dialog (status: {})",
                app.status
            );
            app.poll(&ctx);
            if let Some(DialogKind::FileConflict(form)) =
                app.original_dialogs.first().map(|d| &d.kind)
            {
                return (
                    form.destination.clone(),
                    form.destination_dir,
                    form.destination_size,
                    form.destination_modified.is_some(),
                );
            }
            thread::sleep(Duration::from_millis(5));
        }
    };
    let answer = |app: &mut App, choice: ndr::fsops::ConflictChoice| {
        app.answer_dialog(DialogResult::FileConflict(Some((choice, false))), &ctx)
    };
    // Copy: a name conflict asks. The destination side is the archive item (1 byte).
    app.active = 1;
    app.panes[1].cursor = row(&app, 1, "a.txt");
    app.copy_to_other(1, false, &ctx);
    let (destination, destination_dir, destination_size, has_time) = wait_conflict(&mut app);
    assert_eq!(destination, zip.join("a.txt"));
    assert_eq!((destination_dir, destination_size), (false, Some(1)));
    assert!(has_time, "the archive entry time is shown");
    answer(&mut app, ndr::fsops::ConflictChoice::Skip);
    wait_job(&mut app, &ctx);
    assert_eq!(read("a.txt"), "a", "skipped");
    // Move + skip: the source stays.
    app.panes[1].cursor = row(&app, 1, "a.txt");
    app.copy_to_other(1, true, &ctx);
    wait_conflict(&mut app);
    answer(&mut app, ndr::fsops::ConflictChoice::Skip);
    wait_job(&mut app, &ctx);
    assert!(
        right.join("a.txt").is_file(),
        "a skipped move keeps the source"
    );
    // Overwrite.
    app.panes[1].cursor = row(&app, 1, "a.txt");
    app.copy_to_other(1, false, &ctx);
    wait_conflict(&mut app);
    answer(&mut app, ndr::fsops::ConflictChoice::Overwrite);
    wait_job(&mut app, &ctx);
    assert_eq!(read("a.txt"), "newer");
    // A second occupied explicit name returns to the original prompt,
    // not to the overwrite/merge chooser. Test the actual ZIP contents.
    app.panes[1].cursor = row(&app, 1, "a.txt");
    app.copy_to_other(1, false, &ctx);
    wait_conflict(&mut app);
    answer(&mut app, ndr::fsops::ConflictChoice::Rename);
    let wait_prompt = |app: &mut App| {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            app.poll(&ctx);
            if matches!(
                app.original_dialogs.last().map(|d| &d.kind),
                Some(DialogKind::Prompt { .. })
            ) {
                break;
            }
            assert!(
                Instant::now() < end && app.msgboxes.is_empty(),
                "missing retry prompt"
            );
            thread::sleep(Duration::from_millis(5));
        }
    };
    wait_prompt(&mut app);
    app.settings.set_flag("ShowCompletionToast", false);
    app.answer_dialog(DialogResult::Text(Some("keep.txt".into())), &ctx);
    wait_prompt(&mut app);
    assert!(app.msgboxes.is_empty());
    assert!(matches!(&app.original_dialogs.last().unwrap().kind,
        DialogKind::Prompt { value, .. } if value == "a.txt"));
    assert!(
        app.completion_toasts
            .entries
            .last()
            .unwrap()
            .detail
            .contains("keep.txt")
    );
    app.answer_dialog(DialogResult::Text(Some("a-copy.txt".into())), &ctx);
    wait_job(&mut app, &ctx);
    assert_eq!(read("a-copy.txt"), "newer");
    assert_eq!(read("keep.txt"), "inside");
    assert_eq!(fs::read(right.join("a.txt")).unwrap(), b"newer");
    // Archive -> local move + skip: the archive item stays.
    app.active = 0;
    app.panes[0].cursor = row(&app, 0, "keep.txt");
    app.copy_to_other(0, true, &ctx);
    wait_conflict(&mut app);
    answer(&mut app, ndr::fsops::ConflictChoice::Skip);
    wait_job(&mut app, &ctx);
    assert_eq!(
        fs::read_to_string(right.join("keep.txt")).unwrap(),
        "outside"
    );
    assert_eq!(
        read("keep.txt"),
        "inside",
        "a skipped move out keeps the archive entry"
    );
    // Right-drag menu: copy and move enabled, shortcut gray.
    let zip_folder = app.panes[0].path.clone();
    app.show_drop_menu(
        0,
        vec![right.join("b.txt")],
        zip_folder.clone(),
        egui::pos2(10.0, 10.0),
    );
    let states: Vec<bool> = app
        .popup
        .as_ref()
        .expect("drop menu")
        .items
        .iter()
        .filter_map(|item| match item {
            super::favorites_dialog::PopupItem::Entry { enabled, .. } => Some(*enabled),
            _ => None,
        })
        .collect();
    assert_eq!(states, vec![true, true, false, true]);
    app.popup = None;
    app.drop_from_menu(
        0,
        super::drag_drop::DropEffect::Move,
        vec![right.join("b.txt")],
        zip_folder,
    );
    wait_job(&mut app, &ctx);
    assert_eq!(read("b.txt"), "b");
    assert!(!right.join("b.txt").exists(), "moved into the archive");
    // Dropping on an archive folder row = into that folder (yes to the drag-and-drop confirmation).
    app.handle_drop(
        0,
        vec![right.join("c.txt")],
        PathBuf::from("dir"),
        egui::Modifiers::NONE,
    );
    assert!(!app.msgboxes.is_empty(), "drag and drop confirmation");
    app.answer_message_box(6, &ctx);
    wait_job(&mut app, &ctx);
    assert_eq!(read("dir/c.txt"), "c");
    assert!(right.join("c.txt").is_file(), "a plain drop copies");
    let _ = fs::remove_dir_all(root);
}

/// FUN_00405e60: an archive without folder entries still lists the implied folder, dated by the entry that made it.
#[test]
fn implied_archive_folders_take_the_date_of_their_first_entry() {
    let (root, ctx, mut app) = fixture("archive-implied-folder", "en");
    let left = root.join("left");
    let source = root.join("src");
    fs::create_dir_all(source.join("dir/sub")).unwrap();
    fs::write(source.join("dir/sub/c.txt"), b"c").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(5 * 86_400);
    fs::File::options()
        .write(true)
        .open(source.join("dir/sub/c.txt"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    let zip = left.join("pack.zip");
    // Relative file path only: 7-Zip stores "dir\sub\c.txt" with no folder entries.
    let status = std::process::Command::new(ndr::archive::seven_zip_path().unwrap())
        .current_dir(&source)
        .args(["a", "-tzip", "-bso0", "-bsp0"])
        .arg(&zip)
        .arg("dir\\sub\\c.txt")
        .status()
        .unwrap();
    assert!(status.success());
    let listed = ndr::archive::list(&zip, None).unwrap();
    assert!(
        listed.iter().all(|e| !e.is_dir),
        "no folder entries: {:?}",
        listed.iter().map(|e| e.key.clone()).collect::<Vec<_>>()
    );
    app.refresh(0);
    wait_listing(&mut app, &ctx);
    app.active = 0;
    app.panes[0].cursor = row(&app, 0, "pack.zip");
    app.open_current();
    wait_listing(&mut app, &ctx);
    let dir = app.panes[0]
        .entries
        .iter()
        .find(|e| e.name == "dir")
        .cloned()
        .expect("implied folder");
    assert!(
        dir.is_dir && dir.modified.is_some() && dir.modified == listed[0].modified,
        "{:?} vs {:?}",
        dir.modified,
        listed[0].modified
    );
    // Inside "dir" the original ".." shows that folder's own time (the same time as its row above), not the archive file's time.
    let zip_time = fs::metadata(&zip).unwrap().modified().ok();
    assert_ne!(
        zip_time.map(|t| t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() / 60),
        dir.modified
            .map(|t| t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() / 60),
        "the dates must differ for this check"
    );
    app.panes[0].cursor = row(&app, 0, "dir");
    app.open_current();
    wait_listing(&mut app, &ctx);
    let parent = &app.panes[0].entries[0];
    assert!(
        parent.is_parent() && parent.modified == dir.modified,
        "{:?} vs {:?}",
        parent.modified,
        dir.modified
    );
    let _ = fs::remove_dir_all(root);
}
#[test]
fn batch5582_network_fallback_has_both_buttons_and_never_recycles() {
    let (root, ctx, mut app) = fixture("network-fallback", "en");
    app.settings.set_flag("ConfirmDelete", false);
    app.settings.set_flag("ShowDeleteButton", false);
    let left = root.join("left");
    for (name, choice) in [
        ("alpha.txt", DeleteWarningChoice::Yes),
        ("beta.txt", DeleteWarningChoice::Delete),
    ] {
        let path = left.join(name);
        app.finish_delete_route(vec![path.clone()], None, true, false, true);
        assert!(
            matches!(&app.original_dialogs.last().unwrap().kind,DialogKind::DeleteWarning{message,show_delete:true,..} if *message==app.delete_warning_message(DeleteWarningMode::Delete,1,name))
        );
        answer_warning(&mut app, &ctx, choice);
        wait_dialog_or_job(&mut app, &ctx);
        wait_job(&mut app, &ctx);
        assert!(!path.exists());
    }
    let path = left.join("gamma.log");
    app.finish_delete_route(vec![path.clone()], None, true, false, true);
    answer_warning(&mut app, &ctx, DeleteWarningChoice::No);
    assert!(path.exists());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch6211_late_delete_route_cannot_delete_old_selection_or_override_new_request() {
    let (root, _ctx, mut app) = fixture("stale-delete-route", "en");
    app.settings.set_flag("ConfirmDelete", false);
    app.active = 0;
    app.panes[0].cursor = row(&app, 0, "alpha.txt");
    let path = root.join("left/alpha.txt");
    let req = app.begin_delete_route(vec![path.clone()], None).unwrap();
    app.panes[0].cursor = row(&app, 0, "beta.txt");
    app.apply_delete_route(req, true);
    assert!(path.exists() && app.job.is_none() && app.original_dialogs.is_empty());
    app.panes[0].cursor = row(&app, 0, "alpha.txt");
    let req = app.begin_delete_route(vec![path.clone()], None).unwrap();
    assert!(app.cancel_pending_delete_route());
    let newer = app.begin_delete_route(vec![path.clone()], None).unwrap();
    app.apply_delete_route(req, false);
    assert!(app.delete_route_pending.is_some() && app.original_dialogs.is_empty());
    app.apply_delete_route(newer, false);
    assert!(app.delete_route_pending.is_none());
    assert!(matches!(
        &app.original_dialogs.last().unwrap().kind,
        DialogKind::DeleteWarning {
            show_delete: true,
            ..
        }
    ));
    assert!(path.exists());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}
