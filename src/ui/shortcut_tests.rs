//! Checks in the Rust UI the C# HandleKeyboardAsync order (original shortcut table -> NDR shortcuts -> action definitions), user shortcuts first, CycleFileSelection, work folders,
//! favorites keys, the Esc action, column count and the last drive folder. Korean and English only, isolated folders only.
use super::*;
use std::fs;

fn fixture(label: &str, language: &str) -> (PathBuf, egui::Context, App) {
    let root = std::env::temp_dir().join(format!(
        "ndr-keys-{}-{}-{label}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let (left, right) = (root.join("left"), root.join("right"));
    fs::create_dir_all(left.join("folder1")).unwrap();
    fs::create_dir_all(&right).unwrap();
    fs::write(left.join("a.txt"), b"a").unwrap();
    fs::write(left.join("b.txt"), b"b").unwrap();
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
    app.shell_runner = |_, _, _| Ok(());
    wait(&mut app, &ctx);
    (root, ctx, app)
}
fn wait(app: &mut App, ctx: &egui::Context) {
    let end = Instant::now() + Duration::from_secs(20);
    while app.panes.iter().any(|p| p.loading) {
        assert!(Instant::now() < end, "timeout");
        app.poll(ctx);
        thread::sleep(Duration::from_millis(5));
    }
}
/// Runs only the list key handling on a frame where one key is pressed.
fn press(app: &mut App, ctx: &egui::Context, key: egui::Key, modifiers: egui::Modifiers) {
    // Release in the same frame so the next press is not seen as a repeat.
    let down = egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    };
    let up = egui::Event::Key {
        key,
        physical_key: None,
        pressed: false,
        repeat: false,
        modifiers,
    };
    let raw = egui::RawInput {
        events: vec![down, up],
        modifiers,
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| app.keyboard(ctx));
    wait(app, ctx);
}
const NONE: egui::Modifiers = egui::Modifiers::NONE;

/// Use a real ZIP so this covers both keyboard routing and extraction.
fn alt_q_fixture(label: &str) -> (PathBuf, egui::Context, App, PathBuf) {
    let (root, ctx, mut app) = fixture(label, "ko");
    let zip = root.join("left/auto-test.zip");
    ndr::archive::create(
        &[root.join("left/a.txt")],
        &zip,
        None,
        &AtomicBool::new(false),
    )
    .unwrap();
    app.refresh(0);
    wait(&mut app, &ctx);
    app.active = 0;
    app.panes[0].selected.clear();
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.path == zip)
        .unwrap();
    (root, ctx, app, zip)
}

fn alt_q_frame(app: &mut App, ctx: &egui::Context, ime: bool, frame_modifiers: egui::Modifiers) {
    let mut events = Vec::new();
    if ime {
        events.push(egui::Event::Ime(egui::ImeEvent::Commit("b".into())));
    }
    events.push(egui::Event::Key {
        key: egui::Key::Q,
        physical_key: Some(egui::Key::Q),
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::ALT,
    });
    events.push(egui::Event::Key {
        key: egui::Key::Q,
        physical_key: Some(egui::Key::Q),
        pressed: false,
        repeat: false,
        modifiers: frame_modifiers,
    });
    let raw = egui::RawInput {
        events,
        modifiers: frame_modifiers,
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| app.keyboard(ctx));
}

#[test]
fn alt_q_extract_survives_ime_commit_and_alt_release_in_same_frame() {
    let (root, ctx, mut app, zip) = alt_q_fixture("alt-q-ime");
    alt_q_frame(&mut app, &ctx, true, egui::Modifiers::NONE);
    assert!(app.job.is_some(), "Alt+Q must win over IME commit");
    assert!(app.msgboxes.is_empty());
    finish_archive_clipboard_job(&mut app, &ctx);
    assert_eq!(fs::read(root.join("left/auto-test/a.txt")).unwrap(), b"a");
    assert!(zip.is_file());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn alt_q_extract_during_same_folder_refresh_uses_visible_archive() {
    let (root, ctx, mut app, zip) = alt_q_fixture("alt-q-relist");
    // Deterministic simulation of an in-flight watcher relist: displayed
    // rows still belong to the same location, not another directory.
    assert_eq!(
        app.panes[0].listed.as_deref(),
        Some(location_key(&app.panes[0]).as_str())
    );
    app.panes[0].loading = true;
    alt_q_frame(&mut app, &ctx, false, egui::Modifiers::ALT);
    assert!(
        app.job.is_some(),
        "same-location relist must not swallow extraction"
    );
    assert!(app.msgboxes.is_empty());
    app.panes[0].loading = false;
    finish_archive_clipboard_job(&mut app, &ctx);
    assert_eq!(fs::read(root.join("left/auto-test/a.txt")).unwrap(), b"a");
    assert!(zip.is_file());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn alt_q_never_extracts_previous_folder_rows_during_navigation() {
    let (root, ctx, mut app, _zip) = alt_q_fixture("alt-q-navigation");
    app.panes[0].path = root.join("right");
    app.panes[0].loading = true;
    alt_q_frame(&mut app, &ctx, false, egui::Modifiers::ALT);
    assert!(app.job.is_none());
    assert!(!root.join("left/auto-test").exists());
    assert!(!root.join("right/auto-test").exists());
    assert!(!app.msgboxes.is_empty());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn alt_q_respects_custom_shortcut_assignment() {
    let (root, ctx, mut app, _zip) = alt_q_fixture("alt-q-custom");
    let mut map = compat::ShortcutMap::parse(None);
    map.set_binding("miArcExtractAuto", "Alt+Shift+Q").unwrap();
    map.set_binding("miSelectAll", "Alt+Q").unwrap();
    app.settings
        .set_text("OriginalShortcutMapText", map.to_text());
    alt_q_frame(&mut app, &ctx, true, egui::Modifiers::NONE);
    assert!(app.job.is_none());
    assert!(
        !app.panes[0].selected.is_empty(),
        "custom Alt+Q must win over the default"
    );
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn native_alt_recovery_corrects_missing_and_mistranslated_events_without_duplicates() {
    use ndr::shell_menu::NativeAltKey as P;
    let q = P {
        vk: b'Q' as u16,
        shift: false,
    };
    let mut raw = egui::RawInput {
        events: vec![egui::Event::Ime(egui::ImeEvent::Commit("b".into()))],
        ..Default::default()
    };
    assert_eq!(
        keyboard::restore_native_alt_shortcuts(&mut raw, &[q], None),
        1
    );
    let count = |raw: &egui::RawInput| {
        raw.events.iter().filter(|e|matches!(e,egui::Event::Key{key:egui::Key::Q,pressed:true,modifiers:m,..} if m.alt&&!m.ctrl)).count()
    };
    assert_eq!(count(&raw), 1);
    assert_eq!(
        keyboard::restore_native_alt_shortcuts(&mut raw, &[q], None),
        0
    );
    assert_eq!(count(&raw), 1);
    let mut raw = egui::RawInput {
        events: vec![egui::Event::Key {
            key: egui::Key::Q,
            physical_key: Some(egui::Key::Q),
            pressed: true,
            repeat: false,
            modifiers: NONE,
        }],
        ..Default::default()
    };
    assert_eq!(
        keyboard::restore_native_alt_shortcuts(&mut raw, &[q], None),
        1
    );
    assert_eq!(raw.events.len(), 1);
    assert_eq!(count(&raw), 1);
    let mut map = compat::ShortcutMap::parse(None);
    map.set_binding("miArcExtractAuto", "Alt+Shift+Q").unwrap();
    let mut raw = egui::RawInput::default();
    assert_eq!(
        keyboard::restore_native_alt_shortcuts(&mut raw, &[q], Some(&map.to_text())),
        0
    );
    assert!(raw.events.is_empty());
}

#[test]
fn native_alt_q_win32_message_extracts_real_zip_without_egui_key_event() {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardState, SetKeyboardState};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, HWND_MESSAGE, SendMessageW, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };
    let (root, ctx, mut app, zip) = alt_q_fixture("native-alt-q-win32");
    let class: Vec<u16> = "STATIC".encode_utf16().chain(Some(0)).collect();
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            null(),
            0,
            0,
            0,
            1,
            1,
            HWND_MESSAGE,
            null_mut(),
            null_mut(),
            null(),
        )
    };
    assert!(!hwnd.is_null(), "owned message-only test HWND");
    struct OwnedWindow(windows_sys::Win32::Foundation::HWND);
    impl Drop for OwnedWindow {
        fn drop(&mut self) {
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }
    let window = OwnedWindow(hwnd);
    ndr::shell_menu::install_paste_key_hook(hwnd as isize).unwrap();
    ndr::shell_menu::take_native_alt_keys();
    // GetKeyState belongs to this test thread; no SendInput, no user
    // window activation, and no change to another thread's key state.
    let mut saved = [0u8; 256];
    assert_ne!(unsafe { GetKeyboardState(saved.as_mut_ptr()) }, 0);
    let mut clear = saved;
    for k in [0x10, 0x11, 0x12, 0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5] {
        clear[k] = 0;
    }
    assert_ne!(unsafe { SetKeyboardState(clear.as_ptr()) }, 0);
    let lparam = (1isize << 29) | (0x10 << 16) | 1;
    unsafe {
        SendMessageW(hwnd, WM_SYSKEYDOWN, b'Q' as usize, lparam);
        SendMessageW(
            hwnd,
            WM_SYSKEYUP,
            b'Q' as usize,
            lparam | (1isize << 30) | (1isize << 31),
        );
        SetKeyboardState(saved.as_ptr());
    }
    // Deliberately supply no egui Key(Q): only the Windows message
    // received by the actual main-window subclass can recover the chord.
    let mut raw = egui::RawInput {
        events: vec![egui::Event::Ime(egui::ImeEvent::Commit("b".into()))],
        focused: true,
        ..Default::default()
    };
    eframe::App::raw_input_hook(&mut app, &ctx, &mut raw);
    assert!(raw.events.iter().any(
        |e| matches!(e,egui::Event::Key{key:egui::Key::Q,pressed:true,modifiers:m,..} if m.alt)
    ));
    let _ = ctx.run(raw, |ctx| app.keyboard(ctx));
    assert!(
        app.job.is_some(),
        "actual Win32 chord must start extraction"
    );
    finish_archive_clipboard_job(&mut app, &ctx);
    assert_eq!(fs::read(root.join("left/auto-test/a.txt")).unwrap(), b"a");
    assert!(zip.is_file());
    let trace = fs::read_to_string(root.join("profile/cache/shortcut-diagnostics.log")).unwrap();
    assert!(trace.contains("native=1 recovered=1"));
    assert!(trace.contains("stage=start started=true"));
    assert!(!trace.contains(&root.to_string_lossy().to_string()));
    drop(window);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn alt_q_inside_open_archive_extracts_whole_container() {
    let (root, ctx, mut app, zip) = alt_q_fixture("alt-q-open-archive");
    app.open_current();
    wait(&mut app, &ctx);
    assert!(app.panes[0].archive.is_some());
    app.panes[0].selected.clear();
    app.panes[0].cursor = 0;
    alt_q_frame(&mut app, &ctx, false, NONE);
    assert!(
        app.job.is_some(),
        "open archive must not silently ignore Auto Extract"
    );
    finish_archive_clipboard_job(&mut app, &ctx);
    assert_eq!(fs::read(root.join("left/auto-test/a.txt")).unwrap(), b"a");
    assert!(zip.is_file());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn alt_q_same_frame_list_press_extracts_new_selection() {
    let (root, ctx, mut app, _) = alt_q_fixture("alt-q-fast-click");
    let right = root.join("right");
    let zip = right.join("new.zip");
    ndr::archive::create(
        &[root.join("left/b.txt")],
        &zip,
        None,
        &AtomicBool::new(false),
    )
    .unwrap();
    app.settings.set_text("LeftViewStyle", "Details");
    app.settings.set_text("RightViewStyle", "Details");
    app.refresh(1);
    wait(&mut app, &ctx);
    draw_panes(&mut app, &ctx);
    app.active = 0;
    // In this fixture the right pane has a parent row and a ZIP.
    let pane = &app.panes[1];
    let row = pane.entries.iter().position(|e| e.path == zip).unwrap();
    let rect = pane.list_rect.unwrap();
    let height = (app.list_text_height().unwrap_or(14.0) + 2.0).max(16.0) + app.list_line_space();
    let pos = egui::pos2(rect.left() + 20.0, rect.top() + (row as f32 + 0.5) * height);
    let events = vec![
        egui::Event::PointerMoved(pos),
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: NONE,
        },
        egui::Event::Key {
            key: egui::Key::Q,
            physical_key: Some(egui::Key::Q),
            pressed: true,
            repeat: false,
            modifiers: ALT,
        },
        egui::Event::Key {
            key: egui::Key::Q,
            physical_key: Some(egui::Key::Q),
            pressed: false,
            repeat: false,
            modifiers: NONE,
        },
    ];
    let raw = egui::RawInput {
        events,
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 850.0),
        )),
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| {
        assert!(app.keyboard_after_list_press(ctx));
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.columns(2, |columns| {
                app.pane_ui(&mut columns[0], 0, ctx);
                app.pane_ui(&mut columns[1], 1, ctx);
            })
        });
        assert_eq!(app.active, 1);
        assert_eq!(app.panes[1].entries[app.panes[1].cursor].path, zip);
        app.keyboard(ctx);
    });
    assert!(app.job.is_some());
    finish_archive_clipboard_job(&mut app, &ctx);
    assert_eq!(fs::read(right.join("new/b.txt")).unwrap(), b"b");
    assert!(!root.join("left/auto-test").exists());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

fn shortcut_batch(
    app: &mut App,
    ctx: &egui::Context,
    key: egui::Key,
    modifiers: egui::Modifiers,
    ime: bool,
) {
    let mut events = vec![egui::Event::Key {
        key: egui::Key::A,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: NONE,
    }];
    if ime {
        events.push(egui::Event::Ime(egui::ImeEvent::Commit("b".into())));
    }
    events.push(egui::Event::Key {
        key,
        physical_key: Some(key),
        pressed: true,
        repeat: false,
        modifiers,
    });
    events.push(egui::Event::Key {
        key,
        physical_key: Some(key),
        pressed: false,
        repeat: false,
        modifiers: NONE,
    });
    let _ = ctx.run(
        egui::RawInput {
            events,
            modifiers: NONE,
            ..Default::default()
        },
        |ctx| app.keyboard(ctx),
    );
}

#[test]
fn shortcut_batch_ctrl_extract_wins_over_unrelated_key_and_ime() {
    let (root, ctx, mut app, _) = alt_q_fixture("ctrl-extract-batch");
    shortcut_batch(&mut app, &ctx, egui::Key::E, CTRL, true);
    assert!(
        !app.original_dialogs.is_empty() || app.job.is_some() || app.popup.is_some(),
        "Ctrl+E must open the extraction command"
    );
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shortcut_batch_f2_rename_and_relist_deferral() {
    let (root, ctx, mut app) = fixture("rename-relist", "ko");
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    app.panes[0].loading = true;
    shortcut_batch(&mut app, &ctx, egui::Key::F2, NONE, true);
    assert!(
        app.pending_list_command.is_some(),
        "F2 waits for same-folder relist"
    );
    assert!(app.original_dialogs.is_empty());
    app.panes[0].loading = false;
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.keyboard(ctx));
    assert!(app.pending_list_command.is_none());
    assert!(
        !app.original_dialogs.is_empty(),
        "F2 opens rename after unchanged relist"
    );
    assert!(root.join("left/a.txt").exists());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shortcut_batch_relist_changed_target_is_not_replayed() {
    let (root, ctx, mut app) = fixture("rename-relist-changed", "ko");
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    app.panes[0].loading = true;
    shortcut_batch(&mut app, &ctx, egui::Key::R, ALT, true);
    assert!(app.pending_list_command.is_some());
    app.panes[0].loading = false;
    let row = app.panes[0].cursor;
    app.panes[0].entries[row].size += 1;
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.keyboard(ctx));
    assert!(app.pending_list_command.is_none());
    assert!(app.original_dialogs.is_empty());
    assert!(app.job.is_none());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shortcut_batch_relist_new_input_cancels_pending_command() {
    let (root, ctx, mut app) = fixture("rename-relist-cancel", "ko");
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    app.panes[0].loading = true;
    shortcut_batch(&mut app, &ctx, egui::Key::R, ALT, false);
    assert!(app.pending_list_command.is_some());
    app.panes[0].loading = false;
    let _ = ctx.run(
        egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: NONE,
            }],
            ..Default::default()
        },
        |ctx| app.keyboard(ctx),
    );
    assert!(app.pending_list_command.is_none());
    assert!(app.original_dialogs.is_empty());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shortcut_batch_navigation_uses_press_modifiers() {
    let (root, ctx, mut app) = fixture("nav-modifiers", "ko");
    let first = app.panes[0].entries.iter().position(|e| !e.is_dir).unwrap();
    app.panes[0].cursor = 0;
    shortcut_batch(&mut app, &ctx, egui::Key::Home, CTRL, true);
    assert_eq!(app.panes[0].cursor, first);
    app.panes[0].cursor = first;
    shortcut_batch(&mut app, &ctx, egui::Key::ArrowDown, SHIFT, false);
    assert!(app.panes[0].selected.contains(&first));
    assert!(app.panes[0].selected.contains(&(first + 1)));
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shortcut_batch_native_clipboard_retains_press_modifiers() {
    use ndr::shell_menu::{ClipboardKeyKind as K, ClipboardKeyPress as P};
    let mut raw = egui::RawInput {
        events: vec![
            egui::Event::Copy,
            egui::Event::Cut,
            egui::Event::Paste("x".into()),
        ],
        modifiers: NONE,
        ..Default::default()
    };
    restore_captured_clipboard_keys(
        &mut raw,
        vec![
            P {
                kind: K::Copy,
                vk: 0x2d,
                ctrl: true,
                shift: false,
                alt: false,
            },
            P {
                kind: K::Cut,
                vk: 0x2e,
                ctrl: false,
                shift: true,
                alt: false,
            },
            P {
                kind: K::Paste,
                vk: 0x56,
                ctrl: true,
                shift: true,
                alt: false,
            },
            P {
                kind: K::Paste,
                vk: 0x2d,
                ctrl: false,
                shift: true,
                alt: false,
            },
        ],
    );
    let keys = raw
        .events
        .iter()
        .filter_map(|event| match event {
            egui::Event::Key {
                key,
                modifiers,
                pressed: true,
                ..
            } => Some((*key, modifiers.ctrl, modifiers.shift, modifiers.alt)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        keys,
        vec![
            (egui::Key::Insert, true, false, false),
            (egui::Key::Delete, false, true, false),
            (egui::Key::V, true, true, false),
            (egui::Key::Insert, false, true, false)
        ]
    );
}

#[test]
fn shortcut_batch_native_clipboard_never_invents_delete_or_alt_paste() {
    use ndr::shell_menu::{ClipboardKeyKind as K, ClipboardKeyPress as P};
    let mut raw = egui::RawInput::default();
    restore_captured_clipboard_keys(
        &mut raw,
        vec![
            P {
                kind: K::Cut,
                vk: 0x2e,
                ctrl: true,
                shift: true,
                alt: false,
            },
            P {
                kind: K::Paste,
                vk: 0x56,
                ctrl: true,
                shift: false,
                alt: true,
            },
        ],
    );
    assert!(raw.events.is_empty());
}

#[test]
fn removed_compare_shortcut_does_not_shadow_existing_bindings() {
    let keys = compat::ShortcutMap::parse(Some(
        "NEXUSFILESHORTCUT1.0\r\nmiCompareFolder=Ctrl+K\r\nMICOMPAREFOLDER=Ctrl+Shift+Q\r\n",
    ));
    assert!(
        !keys
            .to_text()
            .to_ascii_lowercase()
            .contains("micomparefolder")
    );
    assert_eq!(
        keys.resolve(compat::text_to_shortcut("Ctrl+K")).as_deref(),
        Some("miNDRCreateVault")
    );
    assert!(
        keys.resolve(compat::text_to_shortcut("Ctrl+Shift+Q"))
            .is_none()
    );
    assert!(keys.effective_menu_text("miCompareFolder").is_empty());
    assert!(
        compat::default_shortcut_bindings()
            .iter()
            .all(|(name, _)| *name != "miCompareFolder")
    );
}

#[test]
fn removed_paste_shortcut_is_not_exported_or_resolved() {
    let mut keys = compat::ShortcutMap::parse(Some(
        "NEXUSFILESHORTCUT1.0\r\nmiPasteAsShortcut=Ctrl+V\r\nMIPASTEASSHORTCUT=Ctrl+Shift+V\r\nlegacyPasteShortcut=Ctrl+K\r\nmiEditPaste=Ctrl+V\r\n",
    ));
    let text = keys.to_text().to_ascii_lowercase();
    assert!(!text.contains("mipasteasshortcut"));
    assert!(!text.contains("legacypasteshortcut"));
    assert_eq!(
        keys.resolve(compat::text_to_shortcut("Ctrl+V")).as_deref(),
        Some("miEditPaste")
    );
    assert!(
        keys.resolve(compat::text_to_shortcut("Ctrl+Shift+V"))
            .is_none()
    );
    assert!(
        keys.set_binding("miPasteAsShortcut", "Ctrl+Shift+V")
            .is_err()
    );
    assert!(
        compat::ShortcutMap::parse(None)
            .effective_menu_text("miPasteAsShortcut")
            .is_empty()
    );
    assert!(
        ndr::shortcut_bindings::definitions()
            .iter()
            .all(|d| d.action != "pasteShortcut")
    );
}

#[test]
fn current_f12_catalog_preserves_valid_keys_and_excludes_obsolete_commands() {
    let (root, _ctx, mut app) = fixture("current-shortcut-catalog", "en");
    app.settings.set_text("OriginalShortcutMapText",
        "NEXUSFILESHORTCUT1.0\r\nmiCleanupDisk=Ctrl+Shift+Y\r\nmiEmail=Alt+F11\r\nmiPasteAsShortcut=Ctrl+V\r\nmiEditPaste=Ctrl+V\r\nmiOpen=F3\r\nMIOPEN=Ctrl+Shift+Y\r\nmiCRC=Ctrl+Shift+G\r\nDelete=Shift+Delete\r\nDelete=Shift+Alt+D\r\nQA_UNKNOWN=Ctrl+K\r\n");
    let map = app.shortcut_map();
    let rows = app.shortcut_rows("");
    for name in [
        "miCleanupDisk",
        "miEmail",
        "miPasteAsShortcut",
        "QA_UNKNOWN",
        "miMD5",
        "miSHA1",
    ] {
        assert!(
            rows.iter().all(|row| !row.name.eq_ignore_ascii_case(name)),
            "{name}"
        );
    }
    for name in [
        "miChecksum",
        "miShortcut",
        "miHelp",
        "miNDRCreateVault",
        "miNDRVaultCompact",
        "mipCompressEach",
        "mipExtractEach",
        "miSearchFile",
        "miArcProperties",
    ] {
        assert!(
            rows.iter()
                .any(|row| row.name == name && row.caption != name),
            "{name}"
        );
    }
    assert_eq!(rows.iter().filter(|row| row.name == "miOpen").count(), 1);
    assert_eq!(map.effective_menu_text("miOpen"), "Ctrl+Shift+Y");
    assert_eq!(
        map.resolve(compat::text_to_shortcut("Ctrl+V")).as_deref(),
        Some("miEditPaste")
    );
    assert_eq!(
        map.resolve(compat::text_to_shortcut("Ctrl+Shift+Y"))
            .as_deref(),
        Some("miOpen")
    );
    assert_eq!(
        map.resolve(compat::text_to_shortcut("Shift+Alt+D"))
            .as_deref(),
        Some("Delete")
    );
    assert_eq!(
        rows.iter().find(|row| row.name == "miCRC").unwrap().caption,
        rows.iter()
            .find(|row| row.name == "miChecksum")
            .unwrap()
            .caption
    );
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shortcut_creation_keys_and_menu_accelerators_are_updated() {
    let keys = compat::ShortcutMap::parse(None);
    let resolved = |gesture: &str| keys.resolve(compat::text_to_shortcut(gesture));
    assert_eq!(
        resolved("Ctrl+Shift+I").as_deref(),
        Some("miShortcutOnDesktop")
    );
    assert_eq!(
        resolved("Ctrl+Shift+Q"),
        None,
        "removed Quick Launch shortcut must be unbound"
    );
    assert_ne!(resolved("Ctrl+K").as_deref(), Some("miShortcutOnDesktop"));
    assert_ne!(resolved("Shift+Enter").as_deref(), Some("miFileInfo"));
    let (root, _, app) = fixture("shortcut-create-accelerators", "ko");
    assert_eq!(app.menu_access_letter("shortcut"), Some('i'));
    assert!(
        menu_data::MENUS
            .iter()
            .all(|(_, _, _, items)| items.iter().all(|(id, _, _)| *id != "quickLaunchShortcut"))
    );
    assert!(ndr::shortcut_bindings::gesture(&app.settings, "legacyQuickLaunchShortcut").is_none());
    assert!(
        menu_data::MENUS
            .iter()
            .all(|(_, _, _, items)| items.iter().all(|(id, _, _)| *id != "fileInfo"))
    );
    assert_eq!(
        ndr::shortcut_bindings::gesture(&app.settings, "legacyDesktopShortcut").as_deref(),
        Some("Ctrl+Shift+I")
    );
    fs::remove_dir_all(root).unwrap();
}

fn archive_clipboard_fixture(label: &str) -> (PathBuf, egui::Context, App, PathBuf) {
    let (root, ctx, mut app) = fixture(label, "ko");
    let left = root.join("left");
    fs::write(left.join("folder1/nested.txt"), b"nested").unwrap();
    let zip = left.join("source.zip");
    ndr::archive::create(
        &[left.join("a.txt"), left.join("folder1")],
        &zip,
        None,
        &AtomicBool::new(false),
    )
    .unwrap();
    app.refresh(0);
    wait(&mut app, &ctx);
    app.active = 0;
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "source.zip")
        .unwrap();
    app.open_current();
    wait(&mut app, &ctx);
    assert!(app.panes[0].archive.is_some());
    (root, ctx, app, zip)
}

/// Both panes point at different inner folders of the *same* ZIP.
fn same_archive_panes_fixture(label: &str) -> (PathBuf, egui::Context, App, PathBuf) {
    let (root, ctx, mut app, zip) = archive_clipboard_fixture(label);
    let receive = root.join("left/receive");
    fs::create_dir_all(&receive).unwrap();
    fs::write(receive.join("existing.txt"), b"existing").unwrap();
    ndr::archive::add_entries(&zip, "", &[receive], None, &AtomicBool::new(false)).unwrap();
    app.refresh(0);
    wait(&mut app, &ctx);
    app.navigate(1, root.join("left"), false);
    wait(&mut app, &ctx);
    app.active = 1;
    app.panes[1].cursor = app.panes[1]
        .entries
        .iter()
        .position(|e| e.name == "source.zip")
        .unwrap();
    app.open_current();
    wait(&mut app, &ctx);
    app.panes[1].cursor = app.panes[1]
        .entries
        .iter()
        .position(|e| e.name == "receive")
        .unwrap();
    app.open_current();
    wait(&mut app, &ctx);
    assert_eq!(
        app.panes[1]
            .archive
            .as_ref()
            .unwrap()
            .prefix
            .replace('\\', "/"),
        "receive/"
    );
    assert_eq!(
        ndr::archive::first_volume_path(&app.panes[1].archive.as_ref().unwrap().file),
        zip
    );
    (root, ctx, app, zip)
}

fn finish_archive_clipboard_job(app: &mut App, ctx: &egui::Context) {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        app.poll(ctx);
        if app.job.as_ref().is_none_or(|j| j.finished) && app.panes.iter().all(|p| !p.loading) {
            return;
        }
        assert!(
            Instant::now() < until,
            "archive clipboard operation timed out: {}",
            app.status
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn archive_each_context_menu_uses_actual_selection_and_supported_formats() {
    let (root, ctx, mut app) = fixture("archive-each-menu", "ko");
    let left = root.join("left");
    let cancel = AtomicBool::new(false);
    ndr::archive::create(&[left.join("a.txt")], &left.join("one.ZIP"), None, &cancel).unwrap();
    ndr::archive::create(&[left.join("b.txt")], &left.join("two.7z"), None, &cancel).unwrap();
    fs::write(left.join("unsupported.ace"), b"unsupported").unwrap();
    fs::create_dir(left.join("folder.zip")).unwrap();
    app.refresh(0);
    wait(&mut app, &ctx);
    app.active = 0;
    let row = |app: &App, name: &str| {
        app.panes[0]
            .entries
            .iter()
            .position(|e| e.name == name)
            .unwrap()
    };
    let flags = |app: &App| {
        let items = app.list_menu_items(0);
        let enabled = |id: &str| items.iter().flatten().find(|(_, c, _)| *c == id).unwrap().2;
        (
            enabled("archiveAdd"),
            enabled("compressEach"),
            enabled("extractAuto"),
            enabled("extractEach"),
        )
    };
    for name in ["a.txt", "folder1", "folder.zip", "unsupported.ace"] {
        app.panes[0].cursor = row(&app, name);
        assert_eq!(flags(&app), (true, false, false, false), "{name}");
        assert_eq!(app.archive_menu_state().item("extractAuto"), (true, false));
    }
    for name in ["one.ZIP", "two.7z"] {
        app.panes[0].cursor = row(&app, name);
        assert_eq!(flags(&app), (true, false, true, true), "{name}");
        assert_eq!(app.archive_menu_state().item("extractAuto"), (true, true));
    }
    let (txt, one, two, dir) = (
        row(&app, "a.txt"),
        row(&app, "one.ZIP"),
        row(&app, "two.7z"),
        row(&app, "folder1"),
    );
    app.panes[0].selected = [txt, one].into_iter().collect();
    assert_eq!(flags(&app), (true, true, false, false));
    app.dispatch("extractEach", &ctx);
    assert!(app.job.is_none());
    app.panes[0].selected = [txt, dir].into_iter().collect();
    assert_eq!(flags(&app), (true, true, false, false));
    app.panes[0].selected = [one, two].into_iter().collect();
    assert_eq!(flags(&app), (true, true, true, true));
    app.panes[0].loading = true;
    assert_eq!(flags(&app), (false, false, false, false));
    app.panes[0].loading = false;
    app.panes[0].selected.clear();
    app.panes[0].cursor = one;
    app.open_current();
    wait(&mut app, &ctx);
    assert!(app.panes[0].archive.is_some());
    assert_eq!(flags(&app), (false, false, true, false));
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn responsive_menu_inside_writable_and_readonly_archives() {
    let (root, ctx, mut app, zip) = archive_clipboard_fixture("responsive-archive");
    app.active = 0;
    app.panes[0].selected.clear();
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    let enabled = |app: &App, id: &str| app.archive_menu_state().item(id).1;
    for id in [
        "textView",
        "textEdit",
        "@checksum",
        "copy",
        "copyName",
        "copyFullPath",
        "cut",
        "rename",
        "deleteRecycle",
        "newFolder",
        "newEmpty",
        "extractAuto",
    ] {
        assert!(enabled(&app, id), "writable ZIP: {id}");
    }
    for id in [
        "split",
        "join",
        "attributes",
        "properties",
        "advancedRename",
        "archiveAdd",
        "calculateFolderSize",
        "newVault",
    ] {
        assert!(!enabled(&app, id), "ZIP cannot run {id}");
    }
    for explorer in [false, true] {
        app.settings.set_flag("UseExplorerMenu", explorer);
        assert!(matches!(
            app.list_menu_kind(0),
            super::panes::ListMenu::Main
        ));
        assert!(matches!(
            app.rocker_menu_kind(0),
            super::panes::ListMenu::Main
        ));
        let commands = app.list_menu_items(0);
        for id in [
            "open",
            "copy",
            "rename",
            "newFolder",
            "newEmpty",
            "deleteRecycle",
            "archiveProperties",
        ] {
            assert!(
                commands
                    .iter()
                    .flatten()
                    .any(|(_, cmd, on)| *cmd == id && *on),
                "archive context {id}"
            );
        }
        assert!(
            !commands
                .iter()
                .flatten()
                .any(|(_, cmd, _)| *cmd == "explorerMenu")
        );
    }
    draw_panes(&mut app, &ctx);
    let at = app.panes[0].list_rect.unwrap().center();
    let frame = |app: &mut App, events: Vec<egui::Event>| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400., 850.),
            )),
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.columns(2, |columns| {
                    app.pane_ui(&mut columns[0], 0, ctx);
                    app.pane_ui(&mut columns[1], 1, ctx);
                })
            });
        });
    };
    let click = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Secondary,
        pressed,
        modifiers: Default::default(),
    };
    app.active = 1;
    frame(&mut app, vec![egui::Event::PointerMoved(at), click(true)]);
    frame(&mut app, vec![click(false)]);
    assert_eq!(app.active, 0);
    assert!(egui::Popup::is_id_open(
        &ctx,
        egui::Id::new(("ndr-list-menu", 0usize))
    ));
    egui::Popup::close_all(&ctx);
    // A known non-writable archive suffix must never offer mutations,
    // while the currently displayed rows remain readable. The original
    // real ZIP and all its bytes are untouched.
    let readonly = root.join("left/readonly.rar");
    fs::copy(&zip, &readonly).unwrap();
    app.panes[0].archive.as_mut().unwrap().file = readonly;
    for id in [
        "cut",
        "rename",
        "deleteRecycle",
        "newFolder",
        "newEmpty",
        "moveToFolder",
        "paste",
    ] {
        assert!(!enabled(&app, id), "read-only archive: {id}");
    }
    assert!(enabled(&app, "copy") && enabled(&app, "textView"));
    for (_, id, flag) in app.list_menu_items(0).into_iter().flatten() {
        assert_eq!(flag, enabled(&app, id), "archive context parity: {id}");
    }
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_each_compress_menu_dispatch_creates_separate_zip_archives() {
    let (root, ctx, mut app) = fixture("archive-each-compress", "ko");
    let left = root.join("left");
    fs::write(left.join("folder1/nested.txt"), b"folder payload").unwrap();
    let a = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    let b = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "b.txt")
        .unwrap();
    let dir = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "folder1")
        .unwrap();
    app.active = 0;
    app.panes[0].selected = [a, b, dir].into_iter().collect();
    app.dispatch("compressEach", &ctx);
    assert!(app.job.as_ref().is_some_and(|j| j.modeless_progress));
    assert!(!app.modal_keyboard_blocked());
    finish_archive_clipboard_job(&mut app, &ctx);
    for (name, key) in [
        ("a.zip", "a.txt"),
        ("b.zip", "b.txt"),
        ("folder1.zip", "folder1/nested.txt"),
    ] {
        let entries = ndr::archive::list(&left.join(name), None).unwrap();
        assert_eq!(
            entries
                .iter()
                .filter(|e| !e.is_dir)
                .map(|e| e.key.replace('\\', "/"))
                .collect::<Vec<_>>(),
            vec![key.to_owned()],
            "{name}"
        );
    }
    assert_eq!(fs::read(left.join("a.txt")).unwrap(), b"a");
    assert_eq!(fs::read(left.join("b.txt")).unwrap(), b"b");
    assert_eq!(
        fs::read(left.join("folder1/nested.txt")).unwrap(),
        b"folder payload"
    );
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_each_extract_uses_unique_named_folders_even_for_single_root() {
    let (root, ctx, mut app) = fixture("archive-each-extract", "ko");
    let left = root.join("left");
    let cancel = AtomicBool::new(false);
    fs::write(left.join("folder1/nested.txt"), b"inside root").unwrap();
    ndr::archive::create(
        &[left.join("folder1")],
        &left.join("same.zip"),
        None,
        &cancel,
    )
    .unwrap();
    ndr::archive::create(&[left.join("a.txt")], &left.join("same.7z"), None, &cancel).unwrap();
    fs::create_dir(left.join("same")).unwrap();
    fs::write(left.join("same/keep.txt"), b"preserve").unwrap();
    app.refresh(0);
    wait(&mut app, &ctx);
    app.active = 0;
    app.panes[0].selected = app.panes[0]
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e.name.as_str(), "same.zip" | "same.7z"))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(app.panes[0].selected.len(), 2);
    app.dispatch("extractEach", &ctx);
    assert!(app.job.as_ref().is_some_and(|j| j.modeless_progress));
    assert!(!app.modal_keyboard_blocked());
    finish_archive_clipboard_job(&mut app, &ctx);
    let folders = [left.join("same(2)"), left.join("same(3)")];
    assert_eq!(
        folders
            .iter()
            .filter(|p| p.join("folder1/nested.txt").is_file())
            .count(),
        1
    );
    assert_eq!(
        folders.iter().filter(|p| p.join("a.txt").is_file()).count(),
        1
    );
    assert_eq!(fs::read(left.join("same/keep.txt")).unwrap(), b"preserve");
    assert!(left.join("same.zip").is_file() && left.join("same.7z").is_file());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_each_extract_deduplicates_multipart_set_and_removes_composite_suffix() {
    let (root, ctx, mut app) = fixture("archive-each-split", "en");
    let left = root.join("left");
    let cancel = AtomicBool::new(false);
    let payload: Vec<u8> = (0..8192).map(|i| (i % 251) as u8).collect();
    fs::write(left.join("payload.bin"), &payload).unwrap();
    let options = ndr::commands::ArchiveOptions {
        extension: "7z".into(),
        level: 0,
        password: String::new(),
        volume_bytes: Some(1024),
        recursive: true,
        append: false,
    };
    ndr::archive::create_configured(
        &[left.join("payload.bin")],
        &left.join("split.7z"),
        &options,
        &cancel,
    )
    .unwrap();
    let options = ndr::commands::ArchiveOptions {
        extension: "tar.gz".into(),
        level: 5,
        password: String::new(),
        volume_bytes: None,
        recursive: true,
        append: false,
    };
    ndr::archive::create_configured(
        &[left.join("b.txt")],
        &left.join("bundle.tar.gz"),
        &options,
        &cancel,
    )
    .unwrap();
    app.refresh(0);
    wait(&mut app, &ctx);
    app.active = 0;
    app.panes[0].selected = app.panes[0]
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.name.starts_with("split.7z.") || e.name == "bundle.tar.gz")
        .map(|(i, _)| i)
        .collect();
    assert!(app.panes[0].selected.len() > 3);
    assert!(app.archive_selection_state(0).1);
    app.dispatch("extractEach", &ctx);
    assert!(app.job.is_some());
    finish_archive_clipboard_job(&mut app, &ctx);
    assert_eq!(fs::read(left.join("split/payload.bin")).unwrap(), payload);
    // Like the existing bundled 7-Zip extraction, tar.gz unwraps one
    // compression layer. Check the named directory and validate the
    // actual TAR member, rather than assuming recursive decompression.
    let outer = ndr::archive::list(&left.join("bundle.tar.gz"), None).unwrap();
    let member = outer.iter().find(|e| !e.is_dir).unwrap();
    let inner = left.join("bundle").join(&member.key);
    assert!(
        inner.is_file(),
        "the GZip member must be extracted into bundle"
    );
    let tar = ndr::archive::list(&inner, None).unwrap();
    assert_eq!(
        tar.iter()
            .filter(|e| !e.is_dir)
            .map(|e| e.key.as_str())
            .collect::<Vec<_>>(),
        vec!["b.txt"]
    );
    assert!(!left.join("split(2)").exists() && !left.join("bundle.tar").exists());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_each_all_40_languages_have_primary_menu_labels() {
    let directory = resource_dir().join("Languages");
    let codes = compat::available_codes(&directory);
    assert_eq!(codes.len(), 40);
    let keys = [
        "formMain.Menu.miArcExtractAuto",
        "formMain.Menu.mipArcExtractAuto",
        "formMain.Menu.mipCompressEach",
        "formMain.Menu.mipExtractEach",
        "NDR.OP_ARCHIVE_INDIVIDUAL_ZIP_DONE",
    ];
    for code in codes {
        let language = compat::Language::load(&directory, &code);
        for key in keys {
            let text = language
                .primary_raw(key)
                .unwrap_or_else(|| panic!("{code}: {key} missing"));
            assert!(
                !text.is_empty() && !text.contains('�'),
                "{code}: {key}: {text}"
            );
        }
        if code == "ko" {
            assert_eq!(language.primary_raw(keys[1]), Some("&Q. 알아서 압축 풀기"));
            assert_eq!(
                language.primary_raw(keys[2]),
                Some("각 파일/폴더명으로 압축하기")
            );
            assert_eq!(
                language.primary_raw(keys[3]),
                Some("각 파일명으로 압축 풀기")
            );
        }
    }
}

/// Ctrl+C must stage real files for CF_HDROP, then Ctrl+V must extract from the
/// original ZIP even when its pane has navigated away in the meantime.
#[test]
fn ctrl_c_in_archive_copies_file_to_the_other_pane_after_leaving_the_archive() {
    let (root, ctx, mut app, zip) = archive_clipboard_fixture("archive-copy");
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    let menu = app.list_menu_items(0);
    assert!(
        menu.iter()
            .flatten()
            .any(|(_, command, enabled)| *command == "copy" && *enabled)
    );
    assert!(
        menu.iter()
            .flatten()
            .any(|(_, command, enabled)| *command == "cut" && *enabled)
    );
    press(&mut app, &ctx, egui::Key::C, egui::Modifiers::CTRL);
    finish_archive_clipboard_job(&mut app, &ctx);
    let clipboard = app
        .archive_clipboard
        .as_ref()
        .expect("Ctrl+C should prepare an archive clipboard");
    let job = app
        .job
        .as_ref()
        .expect("clipboard extraction should have a completed progress job");
    assert!(job.archive_clipboard_started.is_some() && job.files > 0);
    assert_eq!(
        job.progress.as_ref().and_then(|p| p.total_files),
        Some(job.files),
        "clipboard progress should receive real extracted entry counts"
    );
    assert!(
        app.archive_clipboard_notice.is_some(),
        "completed clipboard preparation shows a brief completion cue"
    );
    assert!(!clipboard.moving);
    assert_eq!(
        fs::read(clipboard.stage.join("a.txt")).unwrap(),
        b"a",
        "Windows must receive a real file, not a virtual archive key"
    );
    app.navigate(0, root.join("left"), false);
    wait(&mut app, &ctx);
    app.active = 1;
    press(&mut app, &ctx, egui::Key::V, egui::Modifiers::CTRL);
    finish_archive_clipboard_job(&mut app, &ctx);
    assert_eq!(fs::read(root.join("right/a.txt")).unwrap(), b"a");
    assert!(
        ndr::archive::list(&zip, None)
            .unwrap()
            .iter()
            .any(|e| e.key == "a.txt"),
        "copy must preserve source"
    );
    let stage = app.archive_clipboard.take().unwrap().stage;
    fs::remove_dir_all(stage).unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// The clipboard UI has an animated progress indicator only after its delay;
/// it uses a real per-entry total and dismisses its completion cue by itself.
#[test]
fn archive_clipboard_progress_and_completion_notice_have_bounded_lifetimes() {
    let (root, ctx, mut app) = fixture("clipboard-dialog-timing", "ko");
    let (_tx, rx) = std::sync::mpsc::channel();
    let mut job = Job::new(
        rx,
        Arc::new(AtomicBool::new(false)),
        "압축에서 복사".to_owned(),
    );
    job.archive_clipboard_started = Some(Instant::now());
    job.files = 1;
    job.path = "folder/one.txt".into();
    job.progress.as_mut().unwrap().total_files = Some(3);
    app.job = Some(job);
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.file_progress_ui(ctx));
    app.job.as_mut().unwrap().archive_clipboard_started =
        Some(Instant::now() - Duration::from_millis(400));
    let output = ctx.run(egui::RawInput::default(), |ctx| app.file_progress_ui(ctx));
    assert!(
        !output.shapes.is_empty(),
        "visible clipboard progress shows a real UI rather than only a status line"
    );
    app.job = None;
    app.archive_clipboard_notice = Some((Instant::now(), false));
    let output = ctx.run(egui::RawInput::default(), |ctx| {
        app.archive_clipboard_notice_ui(ctx)
    });
    assert!(
        !output.shapes.is_empty(),
        "success cue is visible immediately after completion"
    );
    app.archive_clipboard_notice = Some((Instant::now() - Duration::from_millis(1200), false));
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        app.archive_clipboard_notice_ui(ctx)
    });
    assert!(
        app.archive_clipboard_notice.is_none(),
        "completion cue closes without a user click"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn unsupported_archive_formats_do_not_enter_panes_or_open_extract_dialogs() {
    let (root, ctx, mut app) = fixture("unsupported-formats", "ko");
    for extension in ["ace", "tar.lz", "tlz", "uefi"] {
        let file = root.join(format!("left/unsupported.{extension}"));
        fs::write(&file, b"unsupported format marker").unwrap();
    }
    app.refresh(0);
    wait(&mut app, &ctx);
    for extension in ["ace", "tar.lz", "tlz", "uefi"] {
        let name = format!("unsupported.{extension}");
        app.panes[0].cursor = app.panes[0]
            .entries
            .iter()
            .position(|e| e.name == name)
            .unwrap();
        app.open_current();
        assert!(
            app.panes[0].archive.is_none(),
            "{extension}: should remain in local folder"
        );
        assert!(
            !app.msgboxes.is_empty(),
            "{extension}: unsupported action should explain why"
        );
        app.msgboxes.clear();
        app.dispatch("extractAuto", &ctx);
        assert!(
            app.job.is_none() && app.original_dialogs.is_empty(),
            "{extension}: extraction must not start"
        );
        assert!(
            !app.msgboxes.is_empty(),
            "{extension}: extraction refusal should be visible"
        );
        app.msgboxes.clear();
    }
    fs::remove_dir_all(root).unwrap();
}

/// A failed archive open must not strand a pane with a red error and no
/// reliable way to navigate back to the containing folder.
#[test]
fn broken_archive_open_returns_to_local_folder_instead_of_trapping_pane() {
    let (root, ctx, mut app) = fixture("archive-open-recovery", "ko");
    let broken = root.join("left/broken.7z");
    fs::write(&broken, b"not a 7zip file").unwrap();
    app.refresh(0);
    wait(&mut app, &ctx);
    app.active = 0;
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "broken.7z")
        .unwrap();
    app.open_current();
    wait(&mut app, &ctx);
    assert!(
        app.panes[0].archive.is_none(),
        "failed archive open must exit archive mode"
    );
    assert_eq!(app.panes[0].path, root.join("left"));
    assert!(
        app.panes[0].error.is_none(),
        "stale red archive error must be cleared"
    );
    assert_eq!(
        app.panes[0].entries[app.panes[0].cursor].name, "broken.7z",
        "failed source stays focused"
    );
    assert!(
        app.status.contains("압축파일을 열지 못해"),
        "status must explain why the archive was not opened: {}",
        app.status
    );
    fs::remove_dir_all(root).unwrap();
}

/// Optional UI test: the user's real 7z with Unix-created Windows-reserved
/// `nul` filename. Only a test copy is opened; the original is untouched.
#[test]
fn actual_bk3_archive_opens_and_navigates_without_top_panel_error() {
    let Ok(source) = std::env::var("NDR_LOCAL_BK3") else {
        return;
    };
    let (root, ctx, mut app) = fixture("archive-bk3-real-gui", "ko");
    // Use the real Windows shell icon API rather than the usual test stub:
    // r195 displayed blank folder icons in this exact archive pane.
    app.system.file_icon = ndr::native::shell_small_icon;
    let name = "bk3.7z";
    let archive = root.join("left").join(name);
    fs::copy(&source, &archive).unwrap();
    app.refresh(0);
    wait(&mut app, &ctx);
    app.active = 0;
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == name)
        .unwrap();
    app.open_current();
    wait(&mut app, &ctx);
    assert!(
        app.panes[0].archive.is_some(),
        "real archive must remain open with safe members visible"
    );
    assert!(
        app.panes[0].error.is_none(),
        "no red panel error while browsing"
    );
    assert!(
        app.panes[0]
            .entries
            .iter()
            .any(|e| e.name == "assets" && e.is_dir)
    );
    let assets_icon_row = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "assets")
        .unwrap();
    assert_eq!(
        app.file_icon(&ctx, 0, assets_icon_row)
            .expect("real 7z folder must show a shell icon")
            .size(),
        [16, 16]
    );
    assert!(
        app.file_icon_failed_at.is_empty(),
        "the generic folder icon must be available"
    );
    assert!(
        !app.panes[0]
            .entries
            .iter()
            .any(|e| e.name.eq_ignore_ascii_case("nul")),
        "reserved device name must not become a virtual file"
    );
    assert!(
        app.status.contains("예약 장치명"),
        "skipped reserved entries must be disclosed"
    );
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "assets")
        .unwrap();
    app.open_current();
    wait(&mut app, &ctx);
    assert!(
        app.panes[0]
            .archive
            .as_ref()
            .unwrap()
            .prefix
            .ends_with("assets/")
    );
    assert!(app.panes[0].error.is_none());
    app.parent();
    wait(&mut app, &ctx);
    assert!(
        app.panes[0].archive.is_some() && app.panes[0].archive.as_ref().unwrap().prefix.is_empty()
    );
    app.parent();
    wait(&mut app, &ctx);
    assert!(
        app.panes[0].archive.is_none(),
        "back from archive root must return to regular folder"
    );
    assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, name);
    fs::remove_dir_all(root).unwrap();
}

/// Ctrl+X must keep the original until a successful Ctrl+V, then remove that
/// entry from its ZIP and consume the internal clipboard.
#[test]
fn ctrl_x_in_archive_moves_file_to_the_other_pane_only_on_paste() {
    let (root, ctx, mut app, zip) = archive_clipboard_fixture("archive-cut");
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    press(&mut app, &ctx, egui::Key::X, egui::Modifiers::CTRL);
    finish_archive_clipboard_job(&mut app, &ctx);
    assert!(app.archive_clipboard.as_ref().unwrap().moving);
    assert!(
        ndr::archive::list(&zip, None)
            .unwrap()
            .iter()
            .any(|e| e.key == "a.txt"),
        "Ctrl+X alone must never delete the archive source"
    );
    let stage = app.archive_clipboard.as_ref().unwrap().stage.clone();
    app.active = 1;
    press(&mut app, &ctx, egui::Key::V, egui::Modifiers::CTRL);
    finish_archive_clipboard_job(&mut app, &ctx);
    assert_eq!(fs::read(root.join("right/a.txt")).unwrap(), b"a");
    assert!(
        !ndr::archive::list(&zip, None)
            .unwrap()
            .iter()
            .any(|e| e.key == "a.txt"),
        "successful move must delete only the transferred entry"
    );
    assert!(
        app.archive_clipboard.is_none(),
        "successful Ctrl+X/Ctrl+V should consume its clipboard"
    );
    assert!(
        !stage.exists(),
        "staged files must be cleaned up after a successful internal move"
    );
    fs::remove_dir_all(root).unwrap();
}

/// Clipboard-pasted folders must recursively copy their contents rather than
/// copying only the virtual directory entry.
#[test]
fn ctrl_c_in_archive_recursively_copies_a_folder() {
    let (root, ctx, mut app, zip) = archive_clipboard_fixture("archive-folder-copy");
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "folder1")
        .unwrap();
    press(&mut app, &ctx, egui::Key::C, egui::Modifiers::CTRL);
    finish_archive_clipboard_job(&mut app, &ctx);
    assert_eq!(
        fs::read(
            app.archive_clipboard
                .as_ref()
                .unwrap()
                .stage
                .join("folder1/nested.txt")
        )
        .unwrap(),
        b"nested"
    );
    app.active = 1;
    press(&mut app, &ctx, egui::Key::V, egui::Modifiers::CTRL);
    finish_archive_clipboard_job(&mut app, &ctx);
    assert_eq!(
        fs::read(root.join("right/folder1/nested.txt")).unwrap(),
        b"nested"
    );
    assert!(
        ndr::archive::list(&zip, None)
            .unwrap()
            .iter()
            .any(|e| e.key.replace('\\', "/") == "folder1/nested.txt")
    );
    fs::remove_dir_all(app.archive_clipboard.take().unwrap().stage).unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Ctrl+C -> Ctrl+V between separate archive panes must add the extracted
/// item to the destination ZIP instead of treating it as a local path.
#[test]
fn ctrl_c_from_archive_pastes_into_another_archive() {
    let (root, ctx, mut app, source) = archive_clipboard_fixture("archive-to-archive");
    let right = root.join("right");
    fs::write(right.join("old.txt"), b"old").unwrap();
    let target = right.join("target.zip");
    ndr::archive::create(
        &[right.join("old.txt")],
        &target,
        None,
        &AtomicBool::new(false),
    )
    .unwrap();
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    press(&mut app, &ctx, egui::Key::C, egui::Modifiers::CTRL);
    finish_archive_clipboard_job(&mut app, &ctx);
    app.refresh(1);
    wait(&mut app, &ctx);
    app.active = 1;
    app.panes[1].cursor = app.panes[1]
        .entries
        .iter()
        .position(|e| e.name == "target.zip")
        .unwrap();
    app.open_current();
    wait(&mut app, &ctx);
    press(&mut app, &ctx, egui::Key::V, egui::Modifiers::CTRL);
    finish_archive_clipboard_job(&mut app, &ctx);
    let entries = ndr::archive::list(&target, None).unwrap();
    assert!(entries.iter().any(|e| e.key == "a.txt") && entries.iter().any(|e| e.key == "old.txt"));
    assert!(
        ndr::archive::list(&source, None)
            .unwrap()
            .iter()
            .any(|e| e.key == "a.txt")
    );
    fs::remove_dir_all(app.archive_clipboard.take().unwrap().stage).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_cut_rejects_source_changed_after_snapshot() {
    let (root, ctx, mut app, archive) = archive_clipboard_fixture("archive-cut-revision");
    app.active = 0;
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    press(&mut app, &ctx, egui::Key::X, egui::Modifiers::CTRL);
    finish_archive_clipboard_job(&mut app, &ctx);
    let clip = app.archive_clipboard.as_ref().unwrap();
    assert!(clip.moving && clip.revision.is_some());
    let replacement = root.join("a.txt");
    fs::write(&replacement, b"new archive contents after cut").unwrap();
    ndr::archive::add_entries(&archive, "", &[replacement], None, &AtomicBool::new(false)).unwrap();
    let changed = fs::read(&archive).unwrap();
    app.active = 1;
    press(&mut app, &ctx, egui::Key::V, egui::Modifiers::CTRL);
    finish_archive_clipboard_job(&mut app, &ctx);
    assert!(!root.join("right/a.txt").exists());
    assert_eq!(fs::read(&archive).unwrap(), changed);
    assert!(app.archive_clipboard.is_some());
    fs::remove_dir_all(app.archive_clipboard.take().unwrap().stage).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_move_to_other_archive_preserves_source_changed_during_destination_conflict() {
    let (root, ctx, mut app, source) = archive_clipboard_fixture("archive-cross-move-revision");
    let cancel = AtomicBool::new(false);
    let old = root.join("a.txt");
    fs::write(&old, b"destination old").unwrap();
    let target = root.join("target.zip");
    ndr::archive::create(std::slice::from_ref(&old), &target, None, &cancel).unwrap();
    let destination = app.panes[1].path.clone();
    let original_out = root.join("original-out");
    ndr::archive::extract_entries(
        &source,
        &original_out,
        &["a.txt".into()],
        None,
        &cancel,
        &mut |_, _| ndr::fsops::ConflictChoice::Cancel,
        &mut |_, _| None,
        &mut |_, _, _| {},
    )
    .unwrap();
    let original = fs::read(original_out.join("a.txt")).unwrap();
    app.archive_transfer_out(
        0,
        vec!["a.txt".into()],
        destination,
        Some((target.clone(), "".into(), None)),
        true,
    );
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        app.poll(&ctx);
        if matches!(
            app.original_dialogs.last().map(|d| &d.kind),
            Some(super::original_dialogs::DialogKind::FileConflict(_))
        ) {
            break;
        }
        assert!(
            Instant::now() < until,
            "no archive destination conflict prompt: {}",
            app.status
        );
        thread::sleep(Duration::from_millis(5));
    }
    fs::write(&old, b"new source while prompt open").unwrap();
    ndr::archive::add_entries(&source, "", std::slice::from_ref(&old), None, &cancel).unwrap();
    let changed = fs::read(&source).unwrap();
    app.answer_dialog(
        super::original_dialogs::DialogResult::FileConflict(Some((
            ndr::fsops::ConflictChoice::Overwrite,
            false,
        ))),
        &ctx,
    );
    finish_archive_clipboard_job(&mut app, &ctx);
    assert_eq!(fs::read(&source).unwrap(), changed);
    let out = root.join("target-out");
    ndr::archive::extract_entries(
        &target,
        &out,
        &["a.txt".into()],
        None,
        &cancel,
        &mut |_, _| ndr::fsops::ConflictChoice::Cancel,
        &mut |_, _| None,
        &mut |_, _, _| {},
    )
    .unwrap();
    assert_eq!(fs::read(out.join("a.txt")).unwrap(), original);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn same_archive_two_panes_ctrl_c_copies_between_inner_folders_without_removing_source() {
    let (root, ctx, mut app, zip) = same_archive_panes_fixture("same-zip-copy");
    app.active = 0;
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    press(&mut app, &ctx, egui::Key::C, egui::Modifiers::CTRL);
    finish_archive_clipboard_job(&mut app, &ctx);
    app.active = 1;
    press(&mut app, &ctx, egui::Key::V, egui::Modifiers::CTRL);
    finish_archive_clipboard_job(&mut app, &ctx);
    let entries = ndr::archive::list(&zip, None).unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.key.replace('\\', "/") == "receive/a.txt")
    );
    assert!(
        entries.iter().any(|e| e.key == "a.txt"),
        "copy must retain the source"
    );
    assert!(
        entries
            .iter()
            .any(|e| e.key.replace('\\', "/") == "receive/existing.txt"),
        "unrelated destination content must remain"
    );
    fs::remove_dir_all(app.archive_clipboard.take().unwrap().stage).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn same_archive_two_panes_ctrl_x_moves_only_after_successful_paste() {
    let (root, ctx, mut app, zip) = same_archive_panes_fixture("same-zip-move");
    app.active = 0;
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    press(&mut app, &ctx, egui::Key::X, egui::Modifiers::CTRL);
    finish_archive_clipboard_job(&mut app, &ctx);
    assert!(
        ndr::archive::list(&zip, None)
            .unwrap()
            .iter()
            .any(|e| e.key == "a.txt"),
        "cut alone must not delete the source"
    );
    let staged = app.archive_clipboard.as_ref().unwrap().stage.clone();
    app.active = 1;
    press(&mut app, &ctx, egui::Key::V, egui::Modifiers::CTRL);
    finish_archive_clipboard_job(&mut app, &ctx);
    let entries = ndr::archive::list(&zip, None).unwrap();
    assert!(
        !entries.iter().any(|e| e.key == "a.txt"),
        "move deletes the source after the destination is committed"
    );
    assert!(
        entries
            .iter()
            .any(|e| e.key.replace('\\', "/") == "receive/a.txt")
    );
    assert!(
        entries
            .iter()
            .any(|e| e.key.replace('\\', "/") == "receive/existing.txt")
    );
    assert!(
        app.archive_clipboard.is_none(),
        "successful cut must be consumed"
    );
    assert!(!staged.exists(), "temporary clipboard files are cleaned");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn f4_move_between_folders_of_same_archive_is_no_longer_blocked() {
    let (root, ctx, mut app, zip) = same_archive_panes_fixture("same-zip-f4");
    app.active = 0;
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    assert!(app.archive_route_to_other(0, true));
    finish_archive_clipboard_job(&mut app, &ctx);
    let entries = ndr::archive::list(&zip, None).unwrap();
    assert!(!entries.iter().any(|e| e.key == "a.txt"));
    assert!(
        entries
            .iter()
            .any(|e| e.key.replace('\\', "/") == "receive/a.txt")
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn same_archive_self_folder_and_descendant_moves_are_refused_before_writing() {
    let (root, ctx, mut app, zip) = same_archive_panes_fixture("same-zip-reject");
    let bytes = fs::read(&zip).unwrap();
    // Moving a file to the folder it already occupies must not delete it.
    app.archive_transfer_out(
        0,
        vec!["a.txt".into()],
        app.panes[1].path.clone(),
        Some((zip.clone(), "".into(), None)),
        true,
    );
    assert!(
        !app.msgboxes.is_empty(),
        "same-path move must give an explicit explanation"
    );
    app.msgboxes.clear();
    assert!(app.job.as_ref().is_none_or(|job| job.finished));
    // Neither copying nor moving a folder into a descendant is safe.
    app.archive_transfer_out(
        0,
        vec!["folder1".into()],
        app.panes[1].path.clone(),
        Some((zip.clone(), "folder1/deeper/".into(), None)),
        false,
    );
    assert!(!app.msgboxes.is_empty(), "descendant copy must be rejected");
    assert_eq!(
        fs::read(&zip).unwrap(),
        bytes,
        "rejected transfers must not change archive bytes"
    );
    fs::remove_dir_all(root).unwrap();
    let _ = ctx;
}

/// A Ctrl+X paste skipped at a name conflict must retain the original entry.
#[test]
fn ctrl_x_archive_paste_skipped_conflict_keeps_source_and_destination() {
    let (root, ctx, mut app, source) = archive_clipboard_fixture("archive-cut-conflict");
    let right = root.join("right");
    fs::write(right.join("a.txt"), b"existing").unwrap();
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    press(&mut app, &ctx, egui::Key::X, egui::Modifiers::CTRL);
    finish_archive_clipboard_job(&mut app, &ctx);
    app.active = 1;
    press(&mut app, &ctx, egui::Key::V, egui::Modifiers::CTRL);
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        app.poll(&ctx);
        if matches!(
            app.original_dialogs.last().map(|d| &d.kind),
            Some(super::original_dialogs::DialogKind::FileConflict(_))
        ) {
            break;
        }
        assert!(
            Instant::now() < until,
            "no conflict prompt for Ctrl+X paste: {}",
            app.status
        );
        thread::sleep(Duration::from_millis(5));
    }
    app.answer_dialog(
        super::original_dialogs::DialogResult::FileConflict(Some((
            ndr::fsops::ConflictChoice::Skip,
            false,
        ))),
        &ctx,
    );
    finish_archive_clipboard_job(&mut app, &ctx);
    assert_eq!(fs::read(right.join("a.txt")).unwrap(), b"existing");
    assert!(
        ndr::archive::list(&source, None)
            .unwrap()
            .iter()
            .any(|e| e.key == "a.txt")
    );
    assert_eq!(app.archive_clipboard.as_ref().unwrap().keys, ["a.txt"]);
    fs::remove_dir_all(app.archive_clipboard.take().unwrap().stage).unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Original miSelect (Spacebar, miSelectClick 0x4311a4) = SelectCurrAndMove (0x7dca04): marks or unmarks the cursor item, folders and files alike, and
/// moves to the next item. ".." (Select 0x7dc834) is never marked. Ctrl+Shift+arrows, like the original ArrowKey, keep the selection and add from the position
/// before moving to the new one; Shift alone clears the selection and selects from where Shift was pressed.
#[test]
fn space_marks_and_moves_like_the_original() {
    let (root, ctx, mut app) = fixture("space", "ko");
    app.active = 0;
    draw_panes(&mut app, &ctx);
    app.active = 0;
    let names: Vec<String> = app.panes[0]
        .entries
        .iter()
        .map(|e| e.name.clone())
        .collect();
    assert_eq!(names, ["..", "folder1", "a.txt", "b.txt"]);
    let marks = |app: &App| app.panes[0].selected.iter().copied().collect::<Vec<_>>();
    app.panes[0].cursor = 0;
    press(&mut app, &ctx, egui::Key::Space, NONE);
    assert_eq!(
        (marks(&app), app.panes[0].cursor),
        (vec![], 1),
        "\"..\" is not marked, the cursor moves on"
    );
    press(&mut app, &ctx, egui::Key::Space, NONE);
    assert_eq!(
        (marks(&app), app.panes[0].cursor),
        (vec![1], 2),
        "a folder is marked"
    );
    press(&mut app, &ctx, egui::Key::Space, NONE);
    press(&mut app, &ctx, egui::Key::Space, NONE);
    assert_eq!(
        (marks(&app), app.panes[0].cursor),
        (vec![1, 2, 3], 3),
        "files are marked, the last item keeps the cursor"
    );
    press(&mut app, &ctx, egui::Key::Space, NONE);
    assert_eq!(
        (marks(&app), app.panes[0].cursor),
        (vec![1, 2], 3),
        "Space again unmarks"
    );
    // The menu item (Edit menu "select") does the same.
    app.panes[0].selected.clear();
    app.panes[0].cursor = 1;
    app.dispatch("select", &ctx);
    assert_eq!((marks(&app), app.panes[0].cursor), (vec![1], 2));
    // Ctrl+Shift adds without clearing. Then Shift alone: again from where Shift was pressed (2).
    let ctrl_shift = egui::Modifiers {
        ctrl: true,
        shift: true,
        ..Default::default()
    };
    app.panes[0].selected = [3].into_iter().collect();
    app.panes[0].cursor = 2;
    press(&mut app, &ctx, egui::Key::ArrowUp, ctrl_shift);
    assert_eq!(
        (marks(&app), app.panes[0].cursor),
        (vec![1, 2, 3], 1),
        "Ctrl+Shift adds the moved range"
    );
    press(&mut app, &ctx, egui::Key::ArrowUp, egui::Modifiers::SHIFT);
    assert_eq!(
        (marks(&app), app.panes[0].cursor),
        (vec![1, 2], 0),
        "Shift selects from where Shift went down"
    );
    fs::remove_dir_all(root).unwrap();
}

/// Draws both panes once (the drawn list leaves its page info).
fn draw_panes(app: &mut App, ctx: &egui::Context) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 850.0),
        )),
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.columns(2, |columns| {
                app.pane_ui(&mut columns[0], 0, ctx);
                app.pane_ui(&mut columns[1], 1, ctx);
            });
        });
    });
}

/// Original ArrowKey, UpdateDisplayNames and SetItemIndex: the Names view is a column-flowing list, so Right/Left move by one column (rows per column),
/// PageDown goes to the last item of the visible page. Moving with Shift selects again from where Shift was pressed (moving back shrinks it).
/// In Details, End scrolls so the last item is visible.
#[test]
fn list_keys_follow_the_original_arrowkey() {
    let (root, ctx, mut app) = fixture("arrowkeys", "ko");
    for i in 0..80 {
        fs::write(root.join("left").join(format!("file{i:02}.txt")), b"x").unwrap();
    }
    app.settings.set_text("LeftViewStyle", "Names");
    app.refresh(0);
    wait(&mut app, &ctx);
    app.active = 0;
    draw_panes(&mut app, &ctx);
    let count = app.panes[0].entries.len();
    let page = app.panes[0].page;
    assert_eq!(page.style, super::list_keys::ListStyle::Flow);
    assert!(
        page.rows > 1 && page.rows < count,
        "names flow into columns: {page:?}"
    );
    assert_eq!(app.panes[0].cursor, 0);
    press(&mut app, &ctx, egui::Key::ArrowRight, NONE);
    assert_eq!(app.panes[0].cursor, page.rows, "Right moves one column");
    press(&mut app, &ctx, egui::Key::ArrowLeft, NONE);
    assert_eq!(app.panes[0].cursor, 0, "Left moves one column back");
    press(&mut app, &ctx, egui::Key::PageDown, NONE);
    assert_eq!(
        app.panes[0].cursor,
        super::list_keys::arrow_target(&page, 0, count, super::list_keys::ListKey::PageDown)
    );
    // Shift: from where Shift was pressed (the current cursor) to the cursor.
    press(&mut app, &ctx, egui::Key::Home, NONE);
    let start = app.panes[0].cursor;
    press(&mut app, &ctx, egui::Key::ArrowDown, SHIFT);
    press(&mut app, &ctx, egui::Key::ArrowDown, SHIFT);
    press(&mut app, &ctx, egui::Key::ArrowUp, SHIFT);
    let expected: Vec<usize> = [start, start + 1]
        .into_iter()
        .filter(|&i| !app.panes[0].entries[i].is_parent())
        .collect();
    assert_eq!(
        app.panes[0].selected.iter().copied().collect::<Vec<_>>(),
        expected,
        "the range shrinks back (\"..\" is never marked)"
    );
    // Details: after End and drawing, the list shows down to the last item.
    app.settings.set_text("LeftViewStyle", "Details");
    draw_panes(&mut app, &ctx);
    press(&mut app, &ctx, egui::Key::End, NONE);
    assert_eq!(app.panes[0].cursor, count - 1);
    draw_panes(&mut app, &ctx);
    draw_panes(&mut app, &ctx);
    let page = app.panes[0].page;
    assert_eq!(
        (page.style, page.last),
        (super::list_keys::ListStyle::Details, count - 1),
        "End reveals the last item: {page:?}"
    );
    // Original SetItemIndex (style 2, by page = default): the top item is the first row of the page that holds the cursor.
    assert_eq!(
        page.top,
        ((count - 1) / page.rows) * page.rows,
        "page-unit reveal starts the page on a boundary: {page:?}"
    );
    fs::remove_dir_all(root).unwrap();
}
/// Original ArrowKey Ctrl keys: Ctrl+PageUp first item, Ctrl+PageDown last folder, Ctrl+Home first file, Ctrl+End last file.
#[test]
fn ctrl_list_keys_jump_between_folders_and_files() {
    let (root, ctx, mut app) = fixture("ctrljump", "ko");
    fs::create_dir_all(root.join("left").join("folder2")).unwrap();
    app.refresh(0);
    wait(&mut app, &ctx);
    app.active = 0;
    let entries = &app.panes[0].entries;
    let folders = entries.iter().filter(|e| e.is_dir).count();
    assert_eq!(
        (folders, entries.len()),
        (3, 5),
        "\"..\", two folders, two files"
    );
    assert!(
        entries[..folders].iter().all(|e| e.is_dir),
        "folders come first"
    );
    press(&mut app, &ctx, egui::Key::End, CTRL);
    assert_eq!(app.panes[0].cursor, 4, "Ctrl+End = last file");
    press(&mut app, &ctx, egui::Key::PageDown, CTRL);
    assert_eq!(app.panes[0].cursor, 2, "Ctrl+PageDown = last folder");
    press(&mut app, &ctx, egui::Key::Home, CTRL);
    assert_eq!(app.panes[0].cursor, 3, "Ctrl+Home = first file");
    press(&mut app, &ctx, egui::Key::PageUp, CTRL);
    assert_eq!(app.panes[0].cursor, 0, "Ctrl+PageUp = first item");
    assert!(app.panes[0].selected.is_empty(), "Ctrl jumps do not select");
    fs::remove_dir_all(root).unwrap();
}
/// Original UpdateDisplayAuto: even when only one column fits because it is narrow, a list that does not fit in one column scrolls horizontally by one column width.
#[test]
fn narrow_auto_view_flows_one_column_at_a_time() {
    let (root, ctx, mut app) = fixture("narrowauto", "ko");
    for i in 0..80 {
        fs::write(root.join("left").join(format!("file{i:02}.txt")), b"x").unwrap();
    }
    app.settings.set_text("LeftViewStyle", "Auto");
    app.refresh(0);
    wait(&mut app, &ctx);
    app.active = 0;
    let raw = || egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(360.0, 850.0),
        )),
        ..Default::default()
    };
    let draw = |app: &mut App| {
        let _ = ctx.run(raw(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.columns(2, |columns| {
                    app.pane_ui(&mut columns[0], 0, ctx);
                    app.pane_ui(&mut columns[1], 1, ctx);
                });
            });
        });
    };
    draw(&mut app);
    let count = app.panes[0].entries.len();
    let page = app.panes[0].page;
    assert_eq!(
        (page.style, page.columns),
        (super::list_keys::ListStyle::Flow, 1),
        "one-column flow: {page:?}"
    );
    assert!(
        page.rows > 1 && page.rows < count,
        "the column does not hold every item: {page:?}"
    );
    press(&mut app, &ctx, egui::Key::ArrowRight, NONE);
    assert_eq!(app.panes[0].cursor, page.rows, "Right moves one column");
    fs::remove_dir_all(root).unwrap();
}
/// Original list OnContextPopup (FUN_00484e8c): local items get pmMain; without marks and with the cursor on a drive item, that drive's Explorer menu;
/// with "right click: use the Explorer menu", the Explorer menu of the marked items (otherwise the cursor item). pmMain always has the Explorer menu item.
#[test]
fn list_right_click_menu_follows_the_original_context_popup() {
    use super::panes::ListMenu;
    let (root, ctx, mut app) = fixture("ctxmenu", "ko");
    for drive in fake_drive_roots() {
        fs::create_dir_all(&drive).unwrap();
    }
    app.system.ready_drives = fake_drive_roots;
    app.system.drive_item = fake_drive_info;
    app.refresh(0);
    wait(&mut app, &ctx);
    let entries = &app.panes[0].entries;
    let file = entries.iter().position(|e| e.name == "a.txt").unwrap();
    let drive = entries.iter().position(|e| e.drive).unwrap();
    let drive_path = entries[drive].path.clone();
    app.panes[0].cursor = file;
    assert!(
        matches!(app.list_menu_kind(0), ListMenu::Main),
        "a file: pmMain"
    );
    app.panes[0].cursor = drive;
    assert!(
        matches!(app.list_menu_kind(0), ListMenu::Shell(ref p) if *p == [drive_path.clone()]),
        "an unmarked drive item: its shell menu"
    );
    app.panes[0].selected.insert(file);
    assert!(
        matches!(app.list_menu_kind(0), ListMenu::Main),
        "with marks the drive cursor gets pmMain"
    );
    app.settings.set_flag("UseExplorerMenu", true);
    let a = app.panes[0].entries[file].path.clone();
    assert!(
        matches!(app.list_menu_kind(0), ListMenu::Shell(ref p) if *p == [a.clone()]),
        "explorer menu setting: the marked items"
    );
    // Original FUN_00485078 (left button while holding the right button): the opposite of the Explorer menu setting.
    assert!(
        matches!(app.rocker_menu_kind(0), ListMenu::Main),
        "explorer menu setting on: the rocker gesture gives pmMain"
    );
    app.settings.set_flag("UseExplorerMenu", false);
    assert!(
        matches!(app.rocker_menu_kind(0), ListMenu::Shell(ref p) if *p == [a.clone()]),
        "setting off: the shell menu of the marked items"
    );
    app.panes[0].selected.clear();
    assert!(
        matches!(app.rocker_menu_kind(0), ListMenu::Shell(ref p) if *p == [drive_path.clone()]),
        "an unmarked drive cursor: its shell menu"
    );
    app.panes[0].selected.insert(file);
    app.settings.set_flag("UseExplorerMenu", false);
    // pmMain: the Explorer menu is always at the top and items other than paste are enabled (clipboard files are not assumed absent here).
    app.panes[0].selected.clear();
    app.panes[0].cursor = file;
    let items = app.list_menu_items(0);
    let commands: Vec<(&str, bool)> = items
        .iter()
        .flatten()
        .map(|(_, command, enabled)| (*command, *enabled))
        .collect();
    assert_eq!(
        commands.first().map(|c| c.0),
        Some("explorerMenu"),
        "{commands:?}"
    );
    for (command, enabled) in &commands {
        if matches!(*command, "extractAuto" | "extractEach" | "compressEach") {
            assert!(!enabled, "{command} must be disabled for one ordinary file");
        } else if *command != "paste" {
            assert!(
                enabled,
                "{command} is enabled for the selected ordinary file"
            );
        }
    }
    assert!(
        commands.iter().any(|c| c.0 == "openWith"),
        "a focused file shows open with / view / edit"
    );
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "folder1")
        .unwrap();
    let commands: Vec<&str> = app
        .list_menu_items(0)
        .iter()
        .flatten()
        .map(|(_, c, _)| *c)
        .collect();
    assert!(
        !commands.contains(&"openWith") && commands.contains(&"openInNewTab"),
        "a folder: open in new tab, no open with: {commands:?}"
    );
    // My PC is a drive-only listing, not a set of ordinary folders.
    app.navigate(0, PathBuf::from(super::remote_window::DRIVES), false);
    wait(&mut app, &ctx);
    assert!(!app.panes[0].entries.is_empty());
    assert!(app.panes[0].entries.iter().all(|e| e.drive));
    assert_eq!(app.panes[0].drive_count(), app.panes[0].entries.len());
    app.panes[0].selected.clear();
    app.panes[0].cursor = 0;
    let path = app.panes[0].entries[0].path.clone();
    assert!(matches!(app.list_menu_kind(0), ListMenu::Shell(ref p) if *p == [path.clone()]));
    assert!(matches!(app.rocker_menu_kind(0), ListMenu::Shell(ref p) if *p == [path]));
    fs::remove_dir_all(root).unwrap();
    for drive in fake_drive_roots() {
        let _ = fs::remove_dir_all(drive);
    }
}

/// Original pane OnEnter (FUN_004849c8): when the current pane is a local folder, that folder is the process current directory (the test checks only the record).
#[test]
fn active_local_pane_becomes_the_current_directory() {
    let (root, _ctx, mut app) = fixture("cwd", "ko");
    app.active = 0;
    app.sync_current_directory();
    assert_eq!(app.current_directory.as_ref(), Some(&app.panes[0].path));
    app.active = 1;
    app.sync_current_directory();
    assert_eq!(app.current_directory.as_ref(), Some(&app.panes[1].path));
    fs::remove_dir_all(root).unwrap();
}

/// Fake drive roots (two isolated temp folders).
fn fake_drive_roots() -> Vec<PathBuf> {
    ["A", "B"]
        .iter()
        .map(|l| std::env::temp_dir().join(format!("ndr-keys-fake-drive-{l}")))
        .collect()
}
fn fake_drive_info(_: &std::path::Path) -> Option<(String, u32, Option<(u64, u64)>)> {
    Some(("Disk".into(), 3, Some((25, 100))))
}

/// Original FUN_00486474, ArrowKey, Select and SelectAll: with "show disk drives in the list" on, drive items follow the ordinary folder list.
/// They stay at the end regardless of sorting, are not counted as folders or files, and are never selected or job targets. Ctrl+End is the last file before the drives,
/// [ ] move between drives, and opening one goes to that drive. Turning the setting off does not append them.
#[test]
fn drive_items_follow_the_original_list_end() {
    let (root, ctx, mut app) = fixture("drives", "ko");
    for drive in fake_drive_roots() {
        fs::create_dir_all(&drive).unwrap();
    }
    app.system.ready_drives = fake_drive_roots;
    app.system.drive_item = fake_drive_info;
    app.refresh(0);
    wait(&mut app, &ctx);
    app.active = 0;
    let drives: Vec<bool> = app.panes[0].entries.iter().map(|e| e.drive).collect();
    assert_eq!(
        drives,
        [false, false, false, false, true, true],
        "\"..\", folder1, a.txt, b.txt, then two drives"
    );
    let summary = super::main_window::summarize(&app.panes[0].entries);
    assert_eq!(
        (summary.folders, summary.files),
        (1, 2),
        "drives and \"..\" are not counted"
    );
    assert_eq!(
        app.panes[0].view.cells.cell(4, 0).as_ref(),
        format!("{} Disk", app.panes[0].entries[4].name)
    );
    press(&mut app, &ctx, egui::Key::End, CTRL);
    assert_eq!(
        app.panes[0].cursor, 3,
        "Ctrl+End = last file before the drives"
    );
    press(&mut app, &ctx, egui::Key::OpenBracket, NONE);
    assert_eq!(app.panes[0].cursor, 4, "[ = first drive");
    press(&mut app, &ctx, egui::Key::OpenBracket, NONE);
    assert_eq!(app.panes[0].cursor, 5, "[ = next drive");
    press(&mut app, &ctx, egui::Key::OpenBracket, NONE);
    assert_eq!(app.panes[0].cursor, 4, "[ wraps to the first drive");
    press(&mut app, &ctx, egui::Key::CloseBracket, NONE);
    assert_eq!(
        app.panes[0].cursor, 5,
        "] on the first drive wraps to the last item"
    );
    assert!(
        app.panes[0].targets().is_empty(),
        "a drive item is never an operation target"
    );
    press(&mut app, &ctx, egui::Key::Space, NONE);
    press(&mut app, &ctx, egui::Key::ArrowUp, SHIFT);
    assert!(
        app.panes[0]
            .selected
            .iter()
            .all(|&i| !app.panes[0].entries[i].drive),
        "drive items are never marked"
    );
    app.panes[0].selected.clear();
    app.cycle_selection(true);
    assert_eq!(
        app.panes[0].selected.iter().copied().collect::<Vec<_>>(),
        [1, 2, 3],
        "select all skips the drives and \"..\""
    );
    app.settings.set_flag("LeftSortDescending", true);
    app.sort_pane(0);
    let drives: Vec<bool> = app.panes[0].entries.iter().map(|e| e.drive).collect();
    assert_eq!(
        drives,
        [false, false, false, false, true, true],
        "drives stay at the end after sorting"
    );
    app.panes[0].cursor = 4;
    let target = app.panes[0].entries[4].path.clone();
    app.open_current();
    wait(&mut app, &ctx);
    assert_eq!(
        app.panes[0].path, target,
        "opening a drive item goes to that drive"
    );
    app.settings.set_flag("ShowDriveList", false);
    app.navigate(0, root.join("left"), false);
    wait(&mut app, &ctx);
    assert!(
        app.panes[0].entries.iter().all(|e| !e.drive),
        "no drive items when the option is off"
    );
    fs::remove_dir_all(root).unwrap();
}
const ALT: egui::Modifiers = egui::Modifiers::ALT;
const CTRL: egui::Modifiers = egui::Modifiers::CTRL;
const SHIFT: egui::Modifiers = egui::Modifiers::SHIFT;
fn names(app: &App, pane: usize) -> Vec<String> {
    let mut v: Vec<String> = app.panes[pane]
        .selected
        .iter()
        .map(|&i| app.panes[pane].entries[i].name.clone())
        .collect();
    v.sort();
    v
}

// Exercise the same ordering as the live frame: main keyboard first,
// then internal popups and modal dialogs. Inspect the actual viewport
// commands, not just whether the popup disappeared.
fn escape_dialog_frame(app: &mut App, ctx: &egui::Context, escape: bool) -> egui::FullOutput {
    let events = if escape {
        vec![
            egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: NONE,
            },
            egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: NONE,
            },
        ]
    } else {
        vec![]
    };
    ctx.run(
        egui::RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400., 850.),
            )),
            ..Default::default()
        },
        |ctx| {
            app.keyboard(ctx);
            app.dialogs(ctx);
            app.popup_menu_ui(ctx);
            app.shortcut_window_ui(ctx);
            app.vault_window_ui(ctx);
            app.vault_transfer_progress_ui(ctx);
            app.original_dialog_ui(ctx);
            app.modal_progress_ui(ctx);
            app.update_progress_ui(ctx);
            app.msgbox_ui(ctx);
        },
    )
}

fn escape_main_command(output: &egui::FullOutput) -> bool {
    output
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .is_some_and(|v| {
            v.commands.iter().any(|c| {
                matches!(
                    c,
                    egui::ViewportCommand::Minimized(true) | egui::ViewportCommand::Close
                )
            })
        })
}

#[test]
fn batch2200_escape_only_cancels_vault_create_and_unlock() {
    for action in [0, 1, 3, 4] {
        let (root, ctx, mut app) = fixture("escape-vault", "en");
        app.settings
            .values
            .insert("EscapeKeyAction".into(), serde_json::json!(action));
        let original = app.panes[0].path.clone();
        let row = app.panes[0]
            .entries
            .iter()
            .position(|e| e.name == "a.txt")
            .unwrap();
        app.panes[0].selected.insert(row);
        let path = root.join("left/cancelled.ndr");
        for creating in [true, false] {
            app.open_vault(
                if creating {
                    root.join("left")
                } else {
                    path.clone()
                },
                creating,
            );
            assert!(app.vault_dialog.is_some());
            // Also cancel immediately before the first text edit has focus.
            let out = escape_dialog_frame(&mut app, &ctx, true);
            assert!(
                !escape_main_command(&out),
                "main window received Escape action {action}"
            );
            assert!(app.vault_dialog.is_none(), "vault dialog should close");
            assert_eq!(app.panes[0].path, original);
            assert!(app.panes[0].selected.contains(&row));
            assert!(!path.exists(), "cancel must not create encrypted data");
        }
        app.open_vault(root.join("left"), true);
        escape_dialog_frame(&mut app, &ctx, false);
        app.system_box("", "Above vault", ndr::msgbox::MB_OKCANCEL, |_, _, _| {});
        let out = escape_dialog_frame(&mut app, &ctx, true);
        assert!(!escape_main_command(&out));
        assert!(app.msgboxes.is_empty());
        assert!(
            app.vault_dialog.is_some(),
            "only topmost dialog should close"
        );
        let out = escape_dialog_frame(&mut app, &ctx, true);
        assert!(!escape_main_command(&out));
        assert!(app.vault_dialog.is_none());
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn batch2200_escape_preserves_main_action_and_cancels_internal_windows() {
    let (root, ctx, mut app) = fixture("escape-internal", "en");
    app.settings
        .values
        .insert("EscapeKeyAction".into(), serde_json::json!(0));
    app.open_settings_window();
    app.open_settings_window();
    assert_eq!(
        app.original_dialogs.len(),
        1,
        "settings must be a singleton"
    );
    // Exercise the same in-process preferences path used by the real application.
    let out = escape_dialog_frame(&mut app, &ctx, true);
    assert!(app.original_dialogs.is_empty());
    assert!(!escape_main_command(&out));
    app.show_shortcut_window();
    let out = escape_dialog_frame(&mut app, &ctx, true);
    assert!(app.shortcut_window.is_none());
    assert!(!escape_main_command(&out));
    app.text = Some(TextDocument {
        title: "Results".into(),
        text: "test".into(),
    });
    let out = escape_dialog_frame(&mut app, &ctx, true);
    assert!(app.text.is_none());
    assert!(!escape_main_command(&out));
    // Once the last popup is closed, the user's original main-window
    // Escape action still works on a separate key press.
    ctx.memory_mut(|m| {
        if let Some(id) = m.focused() {
            m.surrender_focus(id);
        }
    });
    let out = escape_dialog_frame(&mut app, &ctx, true);
    assert!(escape_main_command(&out));
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn keyboard_follows_the_csharp_shortcut_engine() {
    let (root, ctx, mut app) = fixture("ko", "ko");
    let left = root.join("left");
    // Alt+U (original miSelectAll = CycleFileSelection): with nothing, files only (SelectFolders off); with all files marked and no folder, folders too; then clear all.
    press(&mut app, &ctx, egui::Key::U, ALT);
    assert_eq!(names(&app, 0), ["a.txt", "b.txt"]);
    press(&mut app, &ctx, egui::Key::U, ALT);
    assert_eq!(names(&app, 0), ["a.txt", "b.txt", "folder1"]);
    press(&mut app, &ctx, egui::Key::U, ALT);
    assert!(app.panes[0].selected.is_empty());
    // Esc: nothing without EscapeKeyAction, clear all with 3.
    app.panes[0].selected.insert(0);
    press(&mut app, &ctx, egui::Key::Escape, NONE);
    assert_eq!(
        app.panes[0].selected.len(),
        1,
        "no EscapeKeyAction: Esc does nothing"
    );
    app.settings
        .values
        .insert("EscapeKeyAction".into(), serde_json::json!(3));
    press(&mut app, &ctx, egui::Key::Escape, NONE);
    assert!(app.panes[0].selected.is_empty());
    // Work folders: Ctrl+1 saves (original miWorkFolder1) without a notice, Alt+1 goes there, Alt+2 without a saved folder does nothing.
    press(&mut app, &ctx, egui::Key::Num1, CTRL);
    assert!(app.msgboxes.is_empty());
    assert_eq!(
        app.settings.strings("WorkingFolders")[0],
        left.to_string_lossy()
    );
    // Original FUN_0042fff58: an already set work folder asks MSG_UNSETWORKFOLDER (current value) yes/no. No keeps it, yes changes it.
    app.navigate(0, left.join("folder1"), true);
    wait(&mut app, &ctx);
    press(&mut app, &ctx, egui::Key::Num1, CTRL);
    let question = app
        .msgboxes
        .first()
        .map(|m| (m.title.clone(), m.text.clone()))
        .expect("the replace question");
    assert_eq!(question.0, app.language_pack.text("RES.WORKFOLDER", "?"));
    assert_eq!(
        question.1,
        app.language_pack
            .text("RES.MSG_UNSETWORKFOLDER", "?")
            .replace("%s", &left.to_string_lossy())
    );
    app.answer_message_box(ndr::msgbox::IDNO, &ctx);
    assert_eq!(
        app.settings.strings("WorkingFolders")[0],
        left.to_string_lossy()
    );
    press(&mut app, &ctx, egui::Key::Num1, CTRL);
    app.answer_message_box(ndr::msgbox::IDYES, &ctx);
    assert_eq!(
        app.settings.strings("WorkingFolders")[0],
        left.join("folder1").to_string_lossy()
    );
    let mut folders = app.settings.strings("WorkingFolders");
    folders[0] = left.to_string_lossy().into_owned();
    app.settings.set_strings("WorkingFolders", folders);
    app.navigate(0, left.join("folder1"), true);
    wait(&mut app, &ctx);
    press(&mut app, &ctx, egui::Key::Num1, ALT);
    assert_eq!(app.panes[0].path, left);
    press(&mut app, &ctx, egui::Key::Num2, ALT);
    // Original miGoToWorkFolder2 with WF2 empty: nothing happens (no box, pane and slot unchanged).
    assert!(app.msgboxes.is_empty());
    assert_eq!(app.panes[0].path, left);
    assert_eq!(app.settings.strings("WorkingFolders")[1], "");
    // Alt+Left = back (original miHistoryBack): the folder before moving to the work folder.
    press(&mut app, &ctx, egui::Key::ArrowLeft, ALT);
    assert_eq!(app.panes[0].path, left.join("folder1"));
    // Last drive folder (SaveDriveFolders): remembered on navigation, restored when going to the drive root.
    let drive_root = PathBuf::from(left.to_string_lossy()[..3].to_owned());
    assert_eq!(
        app.restore_drive_folder(drive_root.clone()),
        left.join("folder1")
    );
    app.settings.set_flag("SaveDriveFolders", false);
    assert_eq!(app.restore_drive_folder(drive_root.clone()), drive_root);
    // Column count: column:N (clamped to 0-19); the original name column3 works the same.
    app.dispatch("column:25", &ctx);
    assert_eq!(app.settings.values["LeftColumnCount"], 19);
    app.dispatch("column3", &ctx);
    assert_eq!(app.settings.values["LeftColumnCount"], 3);
    fs::remove_dir_all(root).unwrap();
}

/// Original favorites menu (FUN_0042eedc): items 0-9 Shift+F1-F10, items 10-19 Shift+Ctrl+F1-F10. Keys of empty slots do nothing.
#[test]
fn favorites_menu_shortcuts_follow_the_original() {
    let (root, ctx, mut app) = fixture("favkeys", "ko");
    let (left, right) = (root.join("left"), root.join("right"));
    let mut paths = vec![String::new(); 20];
    let mut names = vec![String::new(); 20];
    (paths[0], names[0]) = (right.to_string_lossy().into_owned(), "Right".into());
    (paths[10], names[10]) = (
        left.join("folder1").to_string_lossy().into_owned(),
        "Folder".into(),
    );
    app.settings.set_strings("Favorites", paths);
    app.settings.set_strings("FavoriteNames", names);
    let shift = egui::Modifiers::SHIFT;
    press(&mut app, &ctx, egui::Key::F1, shift);
    assert_eq!(app.panes[0].path, right);
    press(&mut app, &ctx, egui::Key::F1, shift | egui::Modifiers::CTRL);
    assert_eq!(app.panes[0].path, left.join("folder1"));
    press(&mut app, &ctx, egui::Key::F2, shift);
    assert_eq!(
        app.panes[0].path,
        left.join("folder1"),
        "an empty slot has no menu item"
    );
    assert_eq!(
        (
            super::favorites_dialog::favorite_gesture(&app.settings, 0),
            super::favorites_dialog::favorite_gesture(&app.settings, 10)
        ),
        ("Shift+F1".to_owned(), "Shift+Ctrl+F1".to_owned())
    );
    fs::remove_dir_all(root).unwrap();
}

/// Original [FuncKey] F3=#CopyTo, F4=#MoveTo -> TfSelectDest. Copy and move must finish with keys alone (F3, Enter).
#[test]
fn f3_and_f4_copy_and_move_with_keys_only() {
    let (root, ctx, mut app) = fixture("f3copy", "ko");
    let (left, right) = (root.join("left"), root.join("right"));
    let draw = |app: &mut App, ctx: &egui::Context, events: Vec<egui::Event>| {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 850.0),
            )),
            events,
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            app.keyboard(ctx);
            app.popup_menu_ui(ctx);
            app.original_dialog_ui(ctx);
            app.msgbox_ui(ctx);
        });
    };
    let cursor_on = |app: &mut App, name: &str| {
        app.panes[0].cursor = app.panes[0]
            .entries
            .iter()
            .position(|e| e.name == name)
            .unwrap()
    };
    let key = |key: egui::Key| {
        vec![
            egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: NONE,
            },
            egui::Event::Key {
                key,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: NONE,
            },
        ]
    };
    let settle = |app: &mut App, ctx: &egui::Context| {
        let end = Instant::now() + Duration::from_secs(20);
        while app.job.as_ref().is_some_and(|j| !j.finished) || app.panes.iter().any(|p| p.loading) {
            assert!(Instant::now() < end, "timeout");
            app.poll(ctx);
            thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..3 {
            draw(app, ctx, vec![]);
        }
    };
    draw(&mut app, &ctx, vec![]);
    cursor_on(&mut app, "a.txt");
    draw(&mut app, &ctx, key(egui::Key::F3));
    assert_eq!(
        app.original_dialogs.len(),
        1,
        "F3 opens the destination window"
    );
    draw(&mut app, &ctx, vec![]);
    draw(&mut app, &ctx, key(egui::Key::Enter));
    settle(&mut app, &ctx);
    assert!(
        app.original_dialogs.is_empty() && app.msgboxes.is_empty(),
        "no window left"
    );
    assert_eq!(
        fs::read(right.join("a.txt")).unwrap(),
        b"a",
        "F3 + Enter copies to the other pane"
    );
    cursor_on(&mut app, "b.txt");
    draw(&mut app, &ctx, key(egui::Key::F4));
    draw(&mut app, &ctx, vec![]);
    draw(&mut app, &ctx, key(egui::Key::Enter));
    settle(&mut app, &ctx);
    assert!(
        right.join("b.txt").is_file() && !left.join("b.txt").exists(),
        "F4 + Enter moves to the other pane"
    );
    // Current pane: "." in the path field -> the same folder.
    cursor_on(&mut app, "a.txt");
    draw(&mut app, &ctx, key(egui::Key::F3));
    app.edit_dialog_kind(|kind| {
        if let super::original_dialogs::DialogKind::Destination(form) = kind {
            form.path = ".".into()
        }
    });
    draw(&mut app, &ctx, vec![]);
    draw(&mut app, &ctx, key(egui::Key::Enter));
    use super::original_dialogs::{DialogKind, DialogResult};
    let wait_for = |app: &mut App, ctx: &egui::Context, what: &dyn Fn(&App) -> bool| {
        let end = Instant::now() + Duration::from_secs(20);
        while !what(app) {
            assert!(Instant::now() < end, "timeout");
            app.poll(ctx);
            thread::sleep(Duration::from_millis(5));
        }
    };
    // Original FUN_004134e0: the destination (itself) exists, so TfFileExists. Rename -> copy under the new name.
    wait_for(&mut app, &ctx, &|app| {
        app.original_dialogs
            .last()
            .is_some_and(|d| matches!(d.kind, DialogKind::FileConflict(_)))
    });
    app.answer_dialog(
        DialogResult::FileConflict(Some((ndr::fsops::ConflictChoice::Rename, false))),
        &ctx,
    );
    wait_for(&mut app, &ctx, &|app| {
        app.original_dialogs
            .last()
            .is_some_and(|d| matches!(d.kind, DialogKind::Prompt { .. }))
    });
    app.answer_dialog(DialogResult::Text(Some("a2.txt".into())), &ctx);
    settle(&mut app, &ctx);
    assert_eq!(
        fs::read(left.join("a2.txt")).unwrap(),
        b"a",
        "copied in the current pane under the new name"
    );
    // Overwrite skips without destroying the item itself (fixed).
    cursor_on(&mut app, "a.txt");
    draw(&mut app, &ctx, key(egui::Key::F3));
    app.edit_dialog_kind(|kind| {
        if let DialogKind::Destination(form) = kind {
            form.path = left.to_string_lossy().into_owned()
        }
    });
    draw(&mut app, &ctx, vec![]);
    draw(&mut app, &ctx, key(egui::Key::Enter));
    wait_for(&mut app, &ctx, &|app| {
        app.original_dialogs
            .last()
            .is_some_and(|d| matches!(d.kind, DialogKind::FileConflict(_)))
    });
    app.answer_dialog(
        DialogResult::FileConflict(Some((ndr::fsops::ConflictChoice::Overwrite, false))),
        &ctx,
    );
    settle(&mut app, &ctx);
    assert_eq!(fs::read(left.join("a.txt")).unwrap(), b"a");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn work_folder_messages_in_english() {
    let (root, ctx, mut app) = fixture("en", "en");
    // The original menu names saveWorkFolder2/openWorkFolder2 work like workSet/workOpen; saving shows no notice.
    app.dispatch("saveWorkFolder2", &ctx);
    assert_eq!(
        app.settings.strings("WorkingFolders")[1],
        root.join("left").to_string_lossy()
    );
    app.navigate(0, root.join("right"), true);
    wait(&mut app, &ctx);
    app.dispatch("openWorkFolder2", &ctx);
    wait(&mut app, &ctx);
    assert_eq!(app.panes[0].path, root.join("left"));
    // A saved folder that no longer exists is reported in English.
    let mut folders = app.settings.strings("WorkingFolders");
    folders[4] = root.join("missing").to_string_lossy().into_owned();
    app.settings.set_strings("WorkingFolders", folders);
    app.dispatch("workOpen:4", &ctx);
    let template = app
        .language_pack
        .text("formNDRDestination.Message.InvalidWorkFolder", "missing");
    let expected = template.replace("{0}", "5");
    assert!(expected.contains("5") && !expected.contains("{0}"));
    assert_eq!(
        app.msgboxes.first().map(|m| m.text.as_str()),
        Some(expected.as_str())
    );
    fs::remove_dir_all(root).unwrap();
}

/// C# HandleKeyboardAsync does not filter IsRepeat: repeat input of a held key reruns the command.
#[test]
fn held_keys_repeat_commands_like_csharp() {
    let (root, ctx, mut app) = fixture("repeat", "en");
    press(&mut app, &ctx, egui::Key::U, ALT);
    assert_eq!(names(&app, 0), ["a.txt", "b.txt"]);
    // the key is still down: a repeat event cycles the selection once more
    let repeat = egui::Event::Key {
        key: egui::Key::U,
        physical_key: None,
        pressed: true,
        repeat: true,
        modifiers: ALT,
    };
    let raw = egui::RawInput {
        events: vec![repeat],
        modifiers: ALT,
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| app.keyboard(ctx));
    assert_eq!(names(&app, 0), ["a.txt", "b.txt", "folder1"]);
    let _ = fs::remove_dir_all(&root);
}

/// Whether every target of the original shortcut table (the default 114 lines of shortcut.ini) leads to an NDR action: menu items via ORIGINAL_ACTIONS (or C# special items),
/// internal commands via the parity::internal_command table.
#[test]
fn every_original_shortcut_target_has_an_ndr_action() {
    let shortcuts = compat::ShortcutMap::parse(None);
    // Only genuinely special dispatch behavior belongs here. The hidden
    // Search / Move Archive / Install Archive commands now dispatch normally.
    let special = ["miSelectAll", "miFind", "miSelect"];
    let missing_menus: Vec<(&String, String)> = shortcuts
        .menu_shortcuts
        .iter()
        .filter(|(n, code)| {
            **code != 0
                && !special.contains(&n.as_str())
                && !menu_data::ORIGINAL_ACTIONS
                    .iter()
                    .any(|(name, _)| name == *n)
        })
        .map(|(n, code)| (n, compat::shortcut_to_text(*code)))
        .collect();
    assert!(
        missing_menus.is_empty(),
        "menu items without an action: {missing_menus:?}"
    );
    let missing_internal: Vec<String> = shortcuts
        .lines
        .iter()
        .filter_map(|l| l.split_once('=').map(|(n, _)| n.trim().to_owned()))
        .filter(|n| {
            !shortcuts
                .menu_shortcuts
                .keys()
                .any(|k| k.eq_ignore_ascii_case(n))
        })
        .filter(|n| {
            matches!(
                ndr::parity::internal_command(n),
                ndr::parity::InternalCommand::Unknown
            )
        })
        .collect();
    assert!(
        missing_internal.is_empty(),
        "internal commands without an action: {missing_internal:?}"
    );
}

/// Original miFind (Ctrl+F): with the original toolbar (no quick search field) the find box (TfGetText TITLE_FIND). miColAuto (Ctrl+Alt+0): automatic column count (0).
#[test]
fn ctrl_f_and_ctrl_alt_0_follow_the_original_menu() {
    let (root, ctx, mut app) = fixture("find-keys", "ko");
    assert!(
        !app.toolbar
            .items
            .iter()
            .any(|i| i.kind == ndr::commands::ToolbarKind::QuickSearch),
        "the original toolbar has no quick search box"
    );
    press(&mut app, &ctx, egui::Key::F, CTRL);
    assert_eq!(
        app.original_dialogs.last().map(|d| d.title.clone()),
        Some(app.language_pack.text("RES.TITLE_FIND", "?"))
    );
    app.answer_dialog(original_dialogs::DialogResult::Text(None), &ctx);
    app.settings
        .values
        .insert("LeftColumnCount".into(), serde_json::json!(3));
    app.active = 0;
    press(&mut app, &ctx, egui::Key::Num0, CTRL | ALT);
    assert_eq!(app.settings.values["LeftColumnCount"], 0);
    fs::remove_dir_all(root).unwrap();
}

/// A newer Windows clipboard (including text from another program) must not
/// fall back to paths that NDR copied earlier.
#[test]
fn paste_ignores_stale_local_clipboard_when_windows_sequence_has_changed() {
    let (root, ctx, mut app) = fixture("stale-file-clipboard", "ko");
    app.active = 0;
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    app.dispatch("copy", &ctx);
    assert!(app.clipboard.is_some());
    app.clipboard_sequence = Some(native::clipboard_sequence_number().wrapping_add(1));
    app.active = 1;
    app.dispatch("paste", &ctx);
    assert!(
        !root.join("right/a.txt").exists(),
        "stale local clipboard paths must not be pasted"
    );
    assert!(app.clipboard.is_none() && app.clipboard_sequence.is_none());
    fs::remove_dir_all(root).unwrap();
}

/// Hidden menu entries previously swallowed their shortcuts without reaching
/// their real handlers. Exercise their actual dialogs / OS verb routing.
#[test]
fn previously_swallowed_search_and_archive_move_shortcuts_open_their_dialogs() {
    let (root, ctx, mut app) = fixture("hidden-menu-shortcuts", "ko");
    app.active = 0;
    press(&mut app, &ctx, egui::Key::H, CTRL);
    assert!(
        matches!(
            app.original_dialogs.last().map(|d| &d.kind),
            Some(original_dialogs::DialogKind::Search(_))
        ),
        "Ctrl+H must open file search, not silently swallow the key"
    );
    app.answer_dialog(original_dialogs::DialogResult::Search(None), &ctx);
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    press(&mut app, &ctx, egui::Key::A, CTRL | egui::Modifiers::SHIFT);
    assert!(
        matches!(
            app.original_dialogs.last().map(|d| &d.kind),
            Some(original_dialogs::DialogKind::ArchiveCreate(_))
        ),
        "Ctrl+Shift+A must open Move to Archive settings"
    );
    app.answer_dialog(original_dialogs::DialogResult::ArchiveCreate(None), &ctx);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn custom_archive_install_shortcut_calls_install_shell_verb() {
    static CAPTURED: std::sync::Mutex<Vec<(PathBuf, String)>> = std::sync::Mutex::new(Vec::new());
    fn capture(path: &Path, verb: &str) -> Result<(), String> {
        CAPTURED
            .lock()
            .unwrap()
            .push((path.to_path_buf(), verb.to_owned()));
        Ok(())
    }
    let (root, ctx, mut app) = fixture("install-shortcut", "ko");
    let zip = root.join("left/selected.zip");
    ndr::archive::create(
        &[root.join("left/a.txt")],
        &zip,
        None,
        &AtomicBool::new(false),
    )
    .unwrap();
    app.refresh(0);
    wait(&mut app, &ctx);
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "selected.zip")
        .unwrap();
    app.system.run_verb = capture;
    CAPTURED.lock().unwrap().clear();
    let mut keys = compat::ShortcutMap::parse(None);
    keys.set_binding("miArcInstall", "Ctrl+Shift+J").unwrap();
    app.settings
        .set_text("OriginalShortcutMapText", keys.to_text());
    press(&mut app, &ctx, egui::Key::J, CTRL | egui::Modifiers::SHIFT);
    assert_eq!(
        CAPTURED.lock().unwrap().as_slice(),
        &[(zip.clone(), "install".to_owned())]
    );
    fs::remove_dir_all(root).unwrap();
}

/// Menus have original items only: commands without an original name (MENU_CAPTIONS, ORIGINAL_ACTIONS), which existed only in the C# version, are not in the menu table.
#[test]
fn menus_have_only_original_commands() {
    let foreign: Vec<&str> = menu_data::MENUS
        .iter()
        .flat_map(|(_, _, _, items)| items.iter().map(|(id, _, _)| *id))
        .filter(|id| *id != "-" && App::csharp_only_menu_item(id))
        .collect();
    assert!(foreign.is_empty(), "{foreign:?}");
    // Hidden actions remain callable, but do not appear in the standard menu.
    let mut hidden = menu_data::ORIGINAL_HIDDEN.to_vec();
    hidden.sort_unstable();
    assert_eq!(
        hidden,
        [
            "archiveInstall",
            "archiveMove",
            "archiveProperties",
            "diskCopy",
            "extractNewFolder",
            "search",
            "synchronize",
        ]
    );
    for action in hidden {
        assert!(
            App::original_menu_name(action).is_some(),
            "{action} must have a legacy binding ID"
        );
        assert!(
            menu_data::MENUS
                .iter()
                .any(|(_, _, _, items)| items.iter().any(|(id, _, _)| *id == action))
        );
    }
}

/// Original miSkin (FUN_0043e580: one item per skin\ folder) and miLanguage (FUN_00441830, miMoreLanguages at the end).
#[test]
fn original_skin_and_language_submenus() {
    let (root, ctx, mut app) = fixture("skin-language-menu", "ko");
    assert_eq!(app.skin_names(), ["GitHub", "Nexus", "Classic"]);
    app.apply_theme("Classic");
    assert_eq!(app.settings.text("Theme", "?"), "Classic");
    assert!(app.current_skin().is_some());
    app.apply_language("en");
    assert_eq!(
        (
            app.language.as_str(),
            app.settings.text("Language", "?").as_str()
        ),
        ("en", "en")
    );
    thread_local!(static OPENED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) });
    fn runner(path: &Path, _: &str, _: &Path) -> Result<(), String> {
        OPENED.with(|o| o.borrow_mut().push(path.to_string_lossy().into_owned()));
        Ok(())
    }
    app.shell_runner = runner;
    app.dispatch("moreLanguages", &ctx);
    assert!(
        OPENED.with(|o| o.borrow().is_empty()),
        "stock language guidance must not open an external URL"
    );
    assert_eq!(
        app.status,
        app.language_pack
            .text("NDR.UI_MORE_LANGUAGES_HELP", "missing")
    );
    assert!(app.status.contains("Tools") && app.status.contains("Language"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn language_switch_rebuilds_both_panes_without_navigation() {
    let (root, _ctx, mut app) = fixture("live-language-panes", "ko");
    let locate = |app: &App, pane: usize| {
        app.panes[pane]
            .entries
            .iter()
            .position(|e| e.is_dir && e.name != ".." && !e.drive)
            .expect("the pane has a folder")
    };
    if !app.panes[1]
        .entries
        .iter()
        .any(|e| e.is_dir && e.name != ".." && !e.drive)
    {
        app.panes[1].entries = app.panes[0].entries.clone();
    }
    let indices = [locate(&app, 0), locate(&app, 1)];
    app.panes[0].cursor = indices[0];
    let pane_paths = [app.panes[0].path.clone(), app.panes[1].path.clone()];
    app.compute_view(0);
    let before = app.panes[0].view.cells.cell(indices[0], 2).clone();
    app.apply_language("ja");
    let expected = app.language_pack.text("RES.FOLDER", "missing");
    assert_ne!(before.as_ref(), expected);
    for (index, row) in indices.into_iter().enumerate() {
        assert_eq!(app.panes[index].view.cells.cell(row, 2).as_ref(), expected);
        assert_eq!(app.panes[index].path, pane_paths[index]);
    }
    assert_eq!(app.panes[0].cursor, indices[0]);
    fs::remove_dir_all(root).unwrap();
}

/// Original ApplicationEvents1Message (0x442984): mouse XBUTTON1 (back) and XBUTTON2 (forward) = HistoryBack and HistoryForward.
#[test]
fn mouse_side_buttons_go_back_and_forward() {
    let (root, ctx, mut app) = fixture("xbuttons", "en");
    app.active = 0;
    let start = app.panes[0].path.clone();
    let folder = start.join("folder1");
    app.navigate(0, folder.clone(), true);
    wait(&mut app, &ctx);
    assert_eq!(app.panes[0].path, folder);
    let click = |app: &mut App, button: egui::PointerButton| {
        let pos = egui::pos2(5.0, 5.0);
        let events = vec![
            egui::Event::PointerButton {
                pos,
                button,
                pressed: true,
                modifiers: NONE,
            },
            egui::Event::PointerButton {
                pos,
                button,
                pressed: false,
                modifiers: NONE,
            },
        ];
        let _ = ctx.run(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ctx| app.keyboard(ctx),
        );
        wait(app, &ctx);
    };
    click(&mut app, egui::PointerButton::Extra1);
    assert_eq!(app.panes[0].path, start, "XBUTTON1 = back");
    click(&mut app, egui::PointerButton::Extra2);
    assert_eq!(app.panes[0].path, folder, "XBUTTON2 = forward");
    fs::remove_dir_all(root).unwrap();
}
