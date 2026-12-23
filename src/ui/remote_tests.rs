//! Checks C# RemoteWindow, RemoteSitesWindow, RemoteSiteEditorWindow, RemotePermissionsWindow and RunRemoteCommandAsync in the Rust UI.
//! Korean and English only. Server connections use a fake function (records the settings and returns failure); real transfers run only in the ignored test at the bottom,
//! against a 127.0.0.1-only pyftpdlib server (isolated folder) started by that test.
use super::original_dialogs::{DeleteWarningChoice, DeleteWarningMode, DialogKind, DialogResult};
use super::remote_sites::SitesAction;
use super::remote_window::{self as rw, RemoteAction};
use super::*;
use ndr::remote::{Client, Config, RemoteEntry};
use std::fs;

static REMOTE_LOCK: Mutex<()> = Mutex::new(());
static CONNECTS: Mutex<Vec<Config>> = Mutex::new(Vec::new());

fn connects() -> Vec<Config> {
    std::mem::take(&mut *CONNECTS.lock().unwrap_or_else(|e| e.into_inner()))
}
/// Fake connect: records the settings and, depending on the host, returns a server key confirmation or a failure.
fn fake_connect(config: &Config) -> Result<Client, String> {
    CONNECTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(config.clone());
    if config.host == "key.invalid" && config.fingerprint.is_empty() {
        return Err(serde_json::json!({"kind": "unknown_host_key", "host": config.host, "port": config.port, "candidate": "SHA256:abc", "message": "verify"}).to_string());
    }
    Err(if config.host == "key.invalid" {
        "auth failed after key".into()
    } else {
        "530 Login incorrect.".into()
    })
}
fn no_files(_: &str, _: Option<&Path>) -> Vec<PathBuf> {
    vec![]
}

/// Original TfFTPAttributes FormKeyDown (0x427334): End (when the number field eAttr has no focus) = mrAll (all).
#[test]
fn ftp_attributes_end_key_applies_to_all() {
    let (root, ctx, app) = fixture("ftp-attr-end", "ko");
    let mut form = rw::PermissionForm::new(0o644, "a.txt (1 / 2)", "/a.txt");
    let mut result = None;
    let input = egui::RawInput {
        events: vec![egui::Event::Key {
            key: egui::Key::End,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        }],
        ..Default::default()
    };
    let _ = ctx.run(input, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            result = rw::permission_ui(ui, &mut form, &app.language_pack, false, false, false)
        });
    });
    assert!(matches!(
        result,
        Some(Some(rw::PermissionAction::ApplyAllRemaining))
    ));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn batch7501_ftp_results_retains_visible_snapshot_during_worker_contention() {
    use super::ftp_pane::{FtpResultRow, RowState};
    let (root, ctx, mut app) = fixture("queue-snapshot", "en");
    let owner = app.ftp_results.clone();
    owner.lock().unwrap().push(FtpResultRow {
        upload: true,
        local: "visible-local.txt".into(),
        remote: "/visible-remote.txt".into(),
        size: Some(10),
        done: 0,
        state: RowState::Waiting,
        started: None,
    });
    let paint = |app: &mut App| {
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(944.0, 681.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.ftp_results_ui(ui));
            },
        );
        fn contains(s: &egui::epaint::Shape) -> bool {
            match s {
                egui::epaint::Shape::Text(t) => t.galley.job.text == "visible-local.txt",
                egui::epaint::Shape::Vec(shapes) => shapes.iter().any(contains),
                _ => false,
            }
        }
        out.shapes.iter().any(|s| contains(&s.shape))
    };
    assert!(paint(&mut app));
    assert!(app.ftp_result_snapshot.is_some());
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let guard = owner.lock().unwrap();
        held_tx.send(()).unwrap();
        let released = release_rx.recv_timeout(Duration::from_secs(3)).is_ok();
        drop(guard);
        released
    });
    held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let visible = paint(&mut app);
    let released = release_tx.send(()).is_ok();
    assert!(
        worker.join().unwrap() && released,
        "UI waited for the protocol worker's mutex"
    );
    assert!(visible, "last coherent visible rows must remain while busy");
    app.ftp_results.lock().unwrap().clear();
    app.ftp_queue_done();
    assert!(!paint(&mut app), "finished rows cannot remain visible");
    fs::remove_dir_all(root).unwrap();
}
fn fixture(label: &str, language: &str) -> (PathBuf, egui::Context, App) {
    let root = super::test_support::owned_root("remote", label);
    let (left, right) = (root.join("left"), root.join("right"));
    fs::create_dir_all(left.join("folder1")).unwrap();
    fs::create_dir_all(&right).unwrap();
    fs::write(left.join("alpha.txt"), b"alpha").unwrap();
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
    app.save_dialog = |_, _, _, _, _, _| None;
    app.open_dialog = |_, _, _, _| None;
    app.folder_picker = |_, _| None;
    app.remote_hooks = rw::RemoteHooks {
        connect: fake_connect,
        open_files: no_files,
        pane_connect: |_| Err("no network in tests".into()),
    };
    wait_until(&mut app, &ctx, |app| app.panes.iter().all(|p| !p.loading));
    connects();
    (root, ctx, app)
}
fn wait_until(app: &mut App, ctx: &egui::Context, done: impl Fn(&mut App) -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !done(app) {
        assert!(Instant::now() < end, "timeout");
        app.poll(ctx);
        thread::sleep(Duration::from_millis(5));
    }
}
fn frame(app: &mut App, ctx: &egui::Context) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 900.0),
        )),
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| {
        app.original_dialog_ui(ctx);
        app.msgbox_ui(ctx);
    });
}
fn boxed(app: &App) -> (String, String) {
    let first = app.msgboxes.first().expect("a message box");
    (first.title.clone(), first.text.clone())
}
fn form(app: &mut App) -> &mut rw::RemoteForm {
    app.remote_form().expect("remote window")
}
fn wait_local(app: &mut App, ctx: &egui::Context) {
    wait_until(app, ctx, |app| {
        app.remote_form().is_some_and(|f| !f.local_loading)
    });
}
fn select_local(app: &mut App, name: &str) {
    let f = form(app);
    let index = f
        .local_items
        .iter()
        .position(|r| r.name == name)
        .unwrap_or_else(|| panic!("{name} not listed"));
    f.local_grid.selected = [index].into_iter().collect();
    f.local_grid.cursor = Some(index);
}

#[test]
fn remote_window_follows_the_csharp_connection_and_local_flows() {
    let _serial = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = fixture("ko", "ko");
    let left = root.join("left");
    // Keep the legacy form's isolated coverage separate from the new
    // user-facing command, which now opens the panel connection prompt.
    app.open_remote_window(None, None);
    assert_eq!(app.original_dialogs.last().unwrap().title, "NDR 원격 연결");
    wait_local(&mut app, &ctx);
    {
        let f = form(&mut app);
        assert_eq!(
            (
                f.protocol,
                f.port.as_str(),
                f.status.as_str(),
                f.remote_path.as_str()
            ),
            (1, "21", "호스트에 연결하세요.", "/"),
            "FTPS is the first protocol"
        );
        assert_eq!(f.local_path, left.to_string_lossy());
        let names: Vec<&str> = f.local_items.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            ["..", "folder1", "alpha.txt"],
            "parent, folders, files"
        );
        assert_eq!(f.local_items[0].kind, "상위 폴더");
        assert!(
            f.quick_options_visible(),
            "quick-connect options for FTP/FTPS without a site"
        );
    }
    frame(&mut app, &ctx);
    // Local: open folder, back/forward, up, "Computer" = drive list.
    select_local(&mut app, "folder1");
    app.remote_action(RemoteAction::LocalOpen, &ctx);
    wait_local(&mut app, &ctx);
    assert_eq!(
        form(&mut app).local_path,
        left.join("folder1").to_string_lossy()
    );
    app.remote_action(RemoteAction::LocalBack, &ctx);
    wait_local(&mut app, &ctx);
    assert_eq!(form(&mut app).local_path, left.to_string_lossy());
    app.remote_action(RemoteAction::LocalForward, &ctx);
    wait_local(&mut app, &ctx);
    assert_eq!(
        form(&mut app).local_path,
        left.join("folder1").to_string_lossy()
    );
    app.remote_action(RemoteAction::LocalUp, &ctx);
    wait_local(&mut app, &ctx);
    assert_eq!(form(&mut app).local_path, left.to_string_lossy());
    let drives_label = app.language_pack.text("NDR.NET_LOCAL_DRIVES", "Computer");
    form(&mut app).local_path_box = "computer".into();
    app.remote_action(RemoteAction::LocalGo, &ctx);
    wait_local(&mut app, &ctx);
    {
        let f = form(&mut app);
        assert_eq!(
            (f.local_path.as_str(), f.local_path_box.as_str()),
            (rw::DRIVES, drives_label.as_str())
        );
        assert!(!f.local_items.is_empty() && f.local_items.iter().all(|r| r.is_drive));
    }
    form(&mut app).local_path_box = root.join("missing").to_string_lossy().into_owned();
    app.remote_action(RemoteAction::LocalGo, &ctx);
    assert_eq!(boxed(&app).0, "로컬 폴더");
    app.answer_message_box(1, &ctx);
    assert_eq!(
        form(&mut app).local_path_box,
        drives_label,
        "a missing folder keeps the current path"
    );
    app.remote_action(RemoteAction::LocalBack, &ctx);
    wait_local(&mut app, &ctx);
    // Download and upload before connecting.
    app.remote_action(RemoteAction::Download, &ctx);
    assert_eq!(
        boxed(&app),
        (String::new(), "먼저 원격 서버에 연결하세요.".to_owned())
    );
    app.answer_message_box(1, &ctx);
    app.remote_action(RemoteAction::UploadSelected, &ctx);
    assert_eq!(boxed(&app).1, "먼저 원격 서버에 연결하세요.");
    app.answer_message_box(1, &ctx);
    // SFTP checks host, user and port.
    app.remote_action(RemoteAction::Protocol(2), &ctx);
    assert_eq!(form(&mut app).port, "22");
    form(&mut app).host = "sftp.invalid".into();
    app.remote_action(RemoteAction::Connect, &ctx);
    assert_eq!(
        boxed(&app),
        (
            "원격 연결".to_owned(),
            "호스트, 사용자 이름, 올바른 포트를 입력하세요.".to_owned()
        )
    );
    app.answer_message_box(1, &ctx);
    assert!(connects().is_empty());
    // Quick FTP connect + add to the site list: the input is saved as a site before connecting.
    app.remote_action(RemoteAction::Protocol(0), &ctx);
    {
        let f = form(&mut app);
        (
            f.host,
            f.port,
            f.user,
            f.password,
            f.add_to_sites,
            f.passive,
        ) = (
            "ftp://deny.invalid".into(),
            "2121".into(),
            "me".into(),
            "pw".into(),
            true,
            false,
        );
    }
    app.remote_action(RemoteAction::Connect, &ctx);
    assert_eq!(app.status, "FTP 사이트를 저장했습니다: ftp://deny.invalid");
    let sites = rw::load_sites(&app.settings);
    assert_eq!(sites.len(), 1);
    assert_eq!(
        (
            sites[0].name.as_str(),
            sites[0].host.as_str(),
            sites[0].port,
            sites[0].remote_directory.as_str(),
            sites[0].passive,
            sites[0].encoding_name.as_str()
        ),
        (
            "ftp://deny.invalid",
            "ftp://deny.invalid",
            2121,
            "",
            false,
            "UTF-8"
        )
    );
    assert_eq!(
        native::unprotect_secret(&sites[0].encrypted_password).unwrap(),
        "pw"
    );
    wait_until(&mut app, &ctx, |app| !app.msgboxes.is_empty());
    assert_eq!(
        boxed(&app),
        (
            "원격 연결 실패".to_owned(),
            "530 Login incorrect.".to_owned()
        )
    );
    app.answer_message_box(1, &ctx);
    assert_eq!(form(&mut app).status, "연결하지 못했습니다.");
    let config = connects().pop().unwrap();
    assert_eq!(
        (
            config.protocol.as_str(),
            config.host.as_str(),
            config.port,
            config.user.as_str(),
            config.passive
        ),
        ("FTP", "deny.invalid", 2121, "me", false),
        "PrepareHost strips ftp://"
    );
    // Even with FTP chosen, port 22 quick-connects as SFTP; port 0 does not connect.
    form(&mut app).add_to_sites = false;
    form(&mut app).port = "22".into();
    app.remote_action(RemoteAction::Connect, &ctx);
    wait_until(&mut app, &ctx, |app| !app.msgboxes.is_empty());
    app.answer_message_box(1, &ctx);
    assert_eq!(connects().pop().unwrap().protocol, "SFTP");
    form(&mut app).port = "0".into();
    app.remote_action(RemoteAction::Connect, &ctx);
    wait_until(&mut app, &ctx, |app| !app.msgboxes.is_empty());
    assert_eq!(
        boxed(&app),
        (
            "원격 연결 실패".to_owned(),
            "포트 0에는 연결할 수 없습니다.".to_owned()
        )
    );
    app.answer_message_box(1, &ctx);
    assert!(connects().is_empty());
    // Out-of-range ports are not truncated to 16 bits and do not connect.
    form(&mut app).port = "99999".into();
    app.remote_action(RemoteAction::Connect, &ctx);
    assert!(
        !app.msgboxes.is_empty(),
        "an out-of-range FTP port is refused at once"
    );
    app.answer_message_box(1, &ctx);
    assert!(connects().is_empty());
    // SFTP server key: an unknown key asks, and yes reconnects with that key.
    app.remote_action(RemoteAction::Protocol(2), &ctx);
    {
        let f = form(&mut app);
        (f.host, f.user) = ("key.invalid".into(), "u".into());
    }
    app.remote_action(RemoteAction::Connect, &ctx);
    wait_until(&mut app, &ctx, |app| !app.msgboxes.is_empty());
    assert_eq!(
        boxed(&app),
        (
            "SFTP 서버 확인".to_owned(),
            "호스트: key.invalid:22\r\nSHA-256: SHA256:abc\r\n\r\n이 키를 신뢰하고 연결할까요?"
                .to_owned()
        )
    );
    app.answer_message_box(6, &ctx);
    wait_until(&mut app, &ctx, |app| !app.msgboxes.is_empty());
    assert_eq!(boxed(&app).1, "auth failed after key");
    app.answer_message_box(1, &ctx);
    let tries = connects();
    assert_eq!(
        tries
            .iter()
            .map(|c| c.fingerprint.as_str())
            .collect::<Vec<_>>(),
        ["", "SHA256:abc"]
    );
    app.remote_action(RemoteAction::Close, &ctx);
    assert!(app.original_dialogs.is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn remote_helpers_follow_nexusfile_rules() {
    assert_eq!(rw::prepare_host("ftp://host/x"), "host/x");
    assert_eq!(
        rw::prepare_host("xftp://host"),
        "/host",
        "the native copies from position 7 wherever ftp:// appears"
    );
    assert_eq!(rw::prepare_host("host"), "host");
    assert_eq!(
        (
            rw::parse_port(" 2121"),
            rw::parse_port("abc"),
            rw::parse_port("-5")
        ),
        (2121, 21, -5)
    );
    assert_eq!(
        (
            rw::parent_path("/a/b/"),
            rw::parent_path("/a"),
            rw::parent_path("/")
        ),
        ("/a".to_owned(), "/".to_owned(), "/".to_owned())
    );
    let entries = [
        RemoteEntry {
            name: "b.txt".into(),
            size: 2048,
            modified: Some(0),
            mode: Some(0o644),
            ..Default::default()
        },
        RemoteEntry {
            name: "A".into(),
            is_dir: true,
            ..Default::default()
        },
    ];
    let rows = rw::remote_rows("/srv", &entries, true);
    assert_eq!(
        rows.iter()
            .map(|r| (r.name.as_str(), r.kind.as_str(), r.remote_path.as_str()))
            .collect::<Vec<_>>(),
        [
            ("..", "상위 폴더", ""),
            ("A", "폴더", "/srv/A"),
            ("b.txt", "파일", "/srv/b.txt")
        ]
    );
    assert_eq!(
        (rows[2].size_text.as_str(), rows[2].mode),
        ("2.0 KB", Some(0o644))
    );
    assert!(
        rw::remote_rows("/", &entries, false)
            .iter()
            .all(|r| !r.is_parent),
        "no parent row at /"
    );
    // RemotePermissionsWindow: bits <-> number; checkboxes follow only for three digits below 778.
    let mut permissions = rw::PermissionForm::new(0o4754, "a", "/a");
    assert_eq!(
        (permissions.mode_text.as_str(), permissions.mode()),
        ("754", 0o754)
    );
    permissions.mode_text = "640".into();
    permissions.text_changed();
    assert_eq!(permissions.mode(), 0o640);
    permissions.mode_text = "799".into();
    permissions.text_changed();
    assert_eq!(permissions.mode(), 0o640, "778 and above are ignored");
    permissions.mode_text = "689".into();
    permissions.text_changed();
    assert_eq!(
        permissions.mode(),
        0o640,
        "digits 8 and 9 are not octal and are ignored"
    );
    permissions.mode_text = "6x".into();
    permissions.text_changed();
    assert_eq!(permissions.mode_text, "6");
    assert_eq!(rw::numeric_value(0o755), 755);
}

#[test]
fn remote_sites_editor_and_command_follow_the_csharp_flows() {
    let _serial = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = fixture("sites", "en");
    // Remote command: without sites, the RunSafely warning.
    app.dispatch("remoteCommand", &ctx);
    assert_eq!(
        boxed(&app),
        (
            "NDR".to_owned(),
            "Save a remote site from the Network menu first.".to_owned()
        )
    );
    app.answer_message_box(1, &ctx);
    app.dispatch("sites", &ctx);
    assert_eq!(
        app.original_dialogs.last().unwrap().title,
        "Manage FTP sites"
    );
    // Add: TfGetText(FTPSITE_ADD) -> a new row (FTP, 21, passive mode).
    app.sites_action(SitesAction::Add, &ctx);
    let dialog = app.original_dialogs.last().unwrap();
    assert!(
        matches!(&dialog.kind, DialogKind::Prompt { message, .. } if message == "Name this FTP site.")
    );
    app.answer_dialog(DialogResult::Text(Some("alpha".into())), &ctx);
    {
        let f = app.sites_form().unwrap();
        assert_eq!(
            (
                f.sites.len(),
                f.selected,
                f.protocol.as_str(),
                f.port.as_str(),
                f.passive
            ),
            (1, Some(0), "FTP", "21", true)
        );
    }
    // An empty name or address gives FTPSITE_INVALIDINFO (TfMsgBox, asterisk icon).
    app.sites_action(SitesAction::Save, &ctx);
    assert_eq!(
        boxed(&app),
        (
            "Manage FTP sites".to_owned(),
            "Both a site name and an address are required.".to_owned()
        )
    );
    assert_eq!(
        app.msgboxes[0].flags,
        ndr::msgbox::MB_OK | ndr::msgbox::MB_ICONASTERISK
    );
    app.answer_message_box(1, &ctx);
    {
        let f = app.sites_form().unwrap();
        (f.host, f.user, f.password, f.port) = (
            "ftp.example.invalid".into(),
            "me".into(),
            "secret".into(),
            "2121".into(),
        );
    }
    app.sites_action(SitesAction::Add, &ctx);
    app.answer_dialog(DialogResult::Text(Some("ALPHA".into())), &ctx);
    assert_eq!(boxed(&app).1, "That site name is already in use.");
    app.answer_message_box(1, &ctx);
    // Advanced settings (editor window): switching to SFTP sets port 22; the saved key stays only for the same SFTP host and port.
    app.sites_action(SitesAction::Advanced, &ctx);
    assert_eq!(app.original_dialogs.last().unwrap().title, "Remote site");
    if let Some(DialogKind::SiteEditor(editor)) =
        app.original_dialogs.last_mut().map(|d| &mut d.kind)
    {
        assert_eq!(
            (
                editor.host.as_str(),
                editor.port.as_str(),
                editor.password.as_str()
            ),
            ("ftp.example.invalid", "2121", "secret")
        );
        editor.protocol = "SFTP".into();
        editor.port = "22".into();
        editor.fingerprint = "SHA256:old".into();
        editor.encoding = " ".into();
        editor.key_path = root.join("missing.key").to_string_lossy().into_owned();
    }
    app.site_editor_action(super::remote_sites::EditorAction::Save, &ctx);
    assert_eq!(
        boxed(&app),
        (
            String::new(),
            "The private key file was not found.".to_owned()
        )
    );
    app.answer_message_box(1, &ctx);
    if let Some(DialogKind::SiteEditor(editor)) =
        app.original_dialogs.last_mut().map(|d| &mut d.kind)
    {
        editor.key_path.clear();
    }
    app.site_editor_action(super::remote_sites::EditorAction::Save, &ctx);
    {
        let f = app.sites_form().unwrap();
        let site = &f.sites[0];
        assert_eq!(
            (
                site.protocol.as_str(),
                site.port,
                site.encoding_name.as_str(),
                site.known_host_fingerprint.as_str()
            ),
            ("SFTP", 22, "UTF-8", ""),
            "a changed protocol forgets the host key"
        );
        assert_eq!((f.protocol.as_str(), f.port.as_str()), ("SFTP", "22"));
    }
    app.sites_action(SitesAction::Save, &ctx);
    assert!(app.original_dialogs.is_empty());
    let sites = rw::load_sites(&app.settings);
    assert_eq!(
        (sites.len(), sites[0].name.as_str(), sites[0].user.as_str()),
        (1, "alpha", "me")
    );
    // Connect: saves and connects the active panel using the same profile.
    app.remote_hooks.pane_connect = fake_pane_connect;
    FAKE_FTP_CONFIGS.lock().unwrap().clear();
    let pane = app.active;
    app.dispatch("sites", &ctx);
    app.sites_action(SitesAction::Connect, &ctx);
    assert!(app.original_dialogs.is_empty());
    wait_until(&mut app, &ctx, |app| {
        app.panes[pane].remote.is_some() && !app.panes[pane].loading
    });
    let config = FAKE_FTP_CONFIGS.lock().unwrap().pop().unwrap();
    assert_eq!(
        (config.protocol.as_str(), config.port, config.name.as_str()),
        ("SFTP", 22, "alpha")
    );
    assert_eq!(
        (
            config.host.as_str(),
            config.user.as_str(),
            config.password.as_str()
        ),
        ("ftp.example.invalid", "me", "secret")
    );
    app.ftp_disconnect();
    // Delete: FTPSITE_DELCONFIRM yes/no.
    app.dispatch("sites", &ctx);
    app.sites_action(SitesAction::Delete, &ctx);
    assert_eq!(boxed(&app).1, "Remove the selected FTP site?");
    app.answer_message_box(7, &ctx);
    assert_eq!(app.sites_form().unwrap().sites.len(), 1);
    app.sites_action(SitesAction::Cancel, &ctx);
    // Remote command: choose a site -> command (initially pwd) -> a connection failure shows a warning box.
    app.dispatch("remoteCommand", &ctx);
    let dialog = app.original_dialogs.last().unwrap();
    assert!(
        matches!(&dialog.kind, DialogKind::Choice(c) if c.options == ["alpha — SFTP ftp.example.invalid:22"])
    );
    app.answer_dialog(DialogResult::Choice(Some(0)), &ctx);
    let dialog = app.original_dialogs.last().unwrap();
    assert_eq!(dialog.title, "Remote command");
    assert!(
        matches!(&dialog.kind, DialogKind::Prompt { message, value, .. } if message == "Command to run on alpha (SFTP)" && value == "pwd")
    );
    app.answer_dialog(DialogResult::Text(Some("ls -l".into())), &ctx);
    wait_until(&mut app, &ctx, |app| !app.msgboxes.is_empty());
    assert_eq!(
        boxed(&app),
        ("NDR".to_owned(), "530 Login incorrect.".to_owned())
    );
    fs::remove_dir_all(root).unwrap();
}

/// Test-only FTP server (127.0.0.1, isolated folder, user user/pass).
const FTP_SERVER: &str = r#"
import sys
from pyftpdlib.authorizers import DummyAuthorizer
from pyftpdlib.handlers import FTPHandler
from pyftpdlib.servers import FTPServer
authorizer = DummyAuthorizer()
authorizer.add_user("user", "pass", sys.argv[1], perm="elradfmwMT")
FTPHandler.authorizer = authorizer
server = FTPServer(("127.0.0.1", 0), FTPHandler)
print(server.address[1], flush=True)
server.serve_forever()
"#;

#[test]
#[ignore = "owned 127.0.0.1 FTP server; requires Python and pyftpdlib"]
fn remote_window_transfers_against_an_owned_ftp_server() {
    use std::io::BufRead;
    let _serial = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = fixture("live", "ko");
    app.remote_hooks.connect = Client::connect;
    let served = root.join("served");
    fs::create_dir_all(served.join("docs")).unwrap();
    fs::write(served.join("docs").join("readme.txt"), b"hello").unwrap();
    let mut child = std::process::Command::new("python")
        .args(["-u", "-c", FTP_SERVER])
        .arg(&served)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let port = line.trim().to_owned();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        app.open_remote_window(None, None);
        wait_local(&mut app, &ctx);
        app.remote_action(RemoteAction::Protocol(0), &ctx);
        {
            let f = form(&mut app);
            (f.host, f.port, f.user, f.password) = (
                "127.0.0.1".into(),
                port.clone(),
                "user".into(),
                "pass".into(),
            );
        }
        app.remote_action(RemoteAction::Connect, &ctx);
        wait_until(&mut app, &ctx, |app| {
            app.remote_form().is_some_and(|f| f.listing_valid) || !app.msgboxes.is_empty()
        });
        assert!(
            app.msgboxes.is_empty(),
            "{:?}",
            app.msgboxes.first().map(|m| m.text.clone())
        );
        assert_eq!(app.settings.strings("RecentRemoteHosts"), ["127.0.0.1"]);
        {
            let f = form(&mut app);
            assert_eq!(f.remote_path, "/");
            assert_eq!(f.status, "/ · 1개 항목");
            assert_eq!(
                f.items.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
                ["docs"]
            );
            f.remote_grid.selected = [0].into_iter().collect();
            f.remote_grid.cursor = Some(0);
            f.focus_remote = true;
        }
        // Open folder -> back.
        app.remote_action(RemoteAction::RemoteOpen, &ctx);
        wait_until(&mut app, &ctx, |app| {
            app.remote_form()
                .is_some_and(|f| f.busy.is_none() && f.remote_path == "/docs" && f.listing_valid)
        });
        assert_eq!(
            form(&mut app)
                .items
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            ["..", "readme.txt"]
        );
        // Download: with no existing name it downloads without asking.
        {
            let f = form(&mut app);
            f.remote_grid.selected = [1].into_iter().collect();
        }
        app.remote_action(RemoteAction::Download, &ctx);
        assert!(matches!(
            app.original_dialogs.last().map(|d| &d.kind),
            Some(DialogKind::RemoteTransfer(_))
        ));
        frame(&mut app, &ctx);
        wait_until(&mut app, &ctx, |app| {
            app.remote_form().is_some_and(|f| f.busy.is_none())
                && !app
                    .original_dialogs
                    .iter()
                    .any(|d| matches!(d.kind, DialogKind::RemoteTransfer(_)))
        });
        let left = root.join("left");
        assert_eq!(fs::read(left.join("readme.txt")).unwrap(), b"hello");
        assert_eq!(form(&mut app).status, "1개 항목을 다운로드했습니다.");
        // Downloading again is a name conflict (yes/no/cancel); no skips.
        app.remote_action(RemoteAction::Download, &ctx);
        assert_eq!(
            boxed(&app),
            (
                "이름 충돌".to_owned(),
                "로컬 폴더에 이름이 같은 항목이 1개 있습니다. 덮어쓸까요?".to_owned()
            )
        );
        fs::write(served.join("docs/readme.txt"), b"changed on server").unwrap();
        app.answer_message_box(7, &ctx);
        wait_until(&mut app, &ctx, |app| {
            app.remote_form().is_some_and(|f| f.busy.is_none())
                && !app
                    .original_dialogs
                    .iter()
                    .any(|d| matches!(d.kind, DialogKind::RemoteTransfer(_)))
        });
        assert_eq!(
            form(&mut app).status,
            "0개 항목을 다운로드했습니다.",
            "skipped items are not downloaded"
        );
        assert_eq!(
            fs::read(left.join("readme.txt")).unwrap(),
            b"hello",
            "skip preserves local bytes"
        );
        // Upload (▲): local alpha.txt.
        wait_local(&mut app, &ctx);
        select_local(&mut app, "alpha.txt");
        app.remote_action(RemoteAction::UploadSelected, &ctx);
        wait_until(&mut app, &ctx, |app| {
            app.remote_form()
                .is_some_and(|f| f.busy.is_none() && f.listing_valid)
                && !app
                    .original_dialogs
                    .iter()
                    .any(|d| matches!(d.kind, DialogKind::RemoteTransfer(_)))
        });
        assert_eq!(
            fs::read(served.join("docs").join("alpha.txt")).unwrap(),
            b"alpha"
        );
        assert_eq!(form(&mut app).status, "1개 파일을 업로드했습니다.");
        // New remote folder, rename, delete.
        app.remote_action(RemoteAction::NewFolder, &ctx);
        app.answer_dialog(DialogResult::Text(Some("made".into())), &ctx);
        wait_until(&mut app, &ctx, |app| {
            app.remote_form()
                .is_some_and(|f| f.busy.is_none() && f.items.iter().any(|r| r.name == "made"))
        });
        assert!(served.join("docs").join("made").is_dir());
        let index = form(&mut app)
            .items
            .iter()
            .position(|r| r.name == "made")
            .unwrap();
        {
            let f = form(&mut app);
            f.remote_grid.selected = [index].into_iter().collect();
            f.remote_grid.cursor = Some(index);
        }
        app.remote_action(RemoteAction::Rename, &ctx);
        app.answer_dialog(DialogResult::Text(Some("renamed".into())), &ctx);
        wait_until(&mut app, &ctx, |app| {
            app.remote_form()
                .is_some_and(|f| f.busy.is_none() && f.items.iter().any(|r| r.name == "renamed"))
        });
        let index = form(&mut app)
            .items
            .iter()
            .position(|r| r.name == "renamed")
            .unwrap();
        form(&mut app).remote_grid.selected = [index].into_iter().collect();
        app.remote_action(RemoteAction::Delete, &ctx);
        assert!(
            matches!(&app.original_dialogs.last().unwrap().kind,DialogKind::DeleteWarning{message,show_delete:true,..} if *message==app.delete_warning_message(DeleteWarningMode::NetworkDelete,1,"renamed"))
        );
        app.answer_dialog(DialogResult::DeleteWarning(DeleteWarningChoice::Yes), &ctx);
        wait_until(&mut app, &ctx, |app| {
            app.remote_form().is_some_and(|f| {
                f.busy.is_none() && f.listing_valid && !f.items.iter().any(|r| r.name == "renamed")
            })
        });
        assert!(!served.join("docs").join("renamed").exists());
        // Permissions: permission window (OK) -> "changed permissions of 1/1 items, skipped 0".
        let index = form(&mut app)
            .items
            .iter()
            .position(|r| r.name == "alpha.txt")
            .unwrap();
        form(&mut app).remote_grid.selected = [index].into_iter().collect();
        app.remote_action(RemoteAction::Permissions, &ctx);
        if !app.msgboxes.is_empty() {
            assert_eq!(
                boxed(&app).1,
                "서버가 이 항목의 기존 권한을 알려주지 않습니다. 기본값 644로 편집할까요?"
            );
            app.answer_message_box(6, &ctx);
        }
        assert!(matches!(
            app.original_dialogs.last().map(|d| &d.kind),
            Some(DialogKind::RemotePermissions(_))
        ));
        frame(&mut app, &ctx);
        app.answer_dialog(
            DialogResult::RemotePermissions(Some((rw::PermissionAction::ApplyCurrent, 0o644))),
            &ctx,
        );
        wait_until(&mut app, &ctx, |app| {
            app.remote_form()
                .is_some_and(|f| f.busy.is_none() && f.listing_valid)
                && app.msgboxes.is_empty()
        });
        assert_eq!(form(&mut app).status, "1/1개 항목 권한 변경, 건너뜀 0개");
        // Close: something was downloaded, so the opening pane goes to that local folder.
        app.remote_action(RemoteAction::Close, &ctx);
        assert!(app.original_dialogs.is_empty());
    }));
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&root);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// In-memory FTP for tests (path -> (is folder, content)). Used only by the pane FTP mode tests.
static FAKE_FTP: Mutex<std::collections::BTreeMap<String, (bool, Vec<u8>)>> =
    Mutex::new(std::collections::BTreeMap::new());
static FAKE_FTP_CONFIGS: Mutex<Vec<Config>> = Mutex::new(Vec::new());
static FAKE_CHMODS: Mutex<Vec<(String, u32)>> = Mutex::new(Vec::new());

struct FakeFtp;
impl super::ftp_pane::PaneFs for FakeFtp {
    fn pwd(&mut self) -> Result<String, String> {
        log::trace!(target: "suppaftp::sync_ftp", "CC OUT: PWD");
        Ok("/".into())
    }
    fn change_directory(
        &mut self,
        _current: &str,
        path: &str,
    ) -> Result<(String, Option<String>), String> {
        Ok((path.to_owned(), None))
    }
    fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        log::trace!(target: "suppaftp::sync_ftp", "CC OUT: LIST");
        let store = FAKE_FTP.lock().unwrap();
        let prefix = if path.ends_with('/') {
            path.to_owned()
        } else {
            format!("{path}/")
        };
        Ok(store
            .iter()
            .filter_map(|(key, (dir, data))| {
                let rest = key.strip_prefix(&prefix)?;
                (!rest.is_empty() && !rest.contains('/')).then(|| RemoteEntry {
                    name: rest.to_owned(),
                    is_dir: *dir,
                    size: data.len() as u64,
                    mode: Some(if *dir { 0o755 } else { 0o644 }),
                    ..Default::default()
                })
            })
            .collect())
    }
    fn download(
        &mut self,
        remote: &str,
        local: &Path,
        _cancel: &AtomicBool,
        _resolve: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        progress: &mut dyn FnMut(ndr::remote::TransferProgress),
    ) -> Result<(), String> {
        let (dir, data) = FAKE_FTP
            .lock()
            .unwrap()
            .get(remote)
            .cloned()
            .ok_or("no such remote file")?;
        if dir {
            return Err("folders are not used in this test".into());
        }
        fs::write(local, &data).map_err(|e| e.to_string())?;
        progress(ndr::remote::TransferProgress {
            path: remote.to_owned(),
            bytes: data.len() as u64,
            files: 1,
        });
        Ok(())
    }
    fn upload(
        &mut self,
        local: &Path,
        remote: &str,
        _cancel: &AtomicBool,
        _resolve: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        _progress: &mut dyn FnMut(ndr::remote::TransferProgress),
    ) -> Result<(), String> {
        if remote.ends_with("/reject-cut.txt") {
            return Err("Fixture intentionally rejected FTP clipboard upload".into());
        }
        let data = fs::read(local).map_err(|e| e.to_string())?;
        FAKE_FTP
            .lock()
            .unwrap()
            .insert(remote.to_owned(), (false, data));
        Ok(())
    }
    fn upload_for_move(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        _resolve: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        progress: &mut dyn FnMut(ndr::remote::TransferProgress),
        proofs: &mut ndr::remote::UploadedSources,
    ) -> Result<(), String> {
        use std::io::Read;
        if cancel.load(Ordering::Relaxed) || remote.ends_with("/reject-cut.txt") {
            return Err("Fixture intentionally rejected FTP clipboard upload".into());
        }
        let mut input = ndr::remote::MoveUploadReader::open(local)?;
        let mut data = Vec::new();
        input.read_to_end(&mut data).map_err(|e| e.to_string())?;
        let count = data.len() as u64;
        FAKE_FTP
            .lock()
            .unwrap()
            .insert(remote.to_owned(), (false, data));
        input.committed(proofs)?;
        if remote.ends_with("/changed-after-upload.txt") {
            let time =
                filetime::FileTime::from_last_modification_time(&fs::metadata(local).unwrap());
            fs::write(local, b"edited").unwrap();
            filetime::set_file_mtime(local, time).unwrap();
        }
        progress(ndr::remote::TransferProgress {
            path: remote.to_owned(),
            bytes: count,
            files: 1,
        });
        Ok(())
    }
    fn mkdir(&mut self, path: &str) -> Result<(), String> {
        let mut store = FAKE_FTP.lock().unwrap();
        if store.contains_key(path) {
            return Err("550 already exists".into());
        }
        store.insert(path.to_owned(), (true, Vec::new()));
        Ok(())
    }
    fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        let mut store = FAKE_FTP.lock().unwrap();
        let moved: Vec<(String, (bool, Vec<u8>))> = store
            .iter()
            .filter(|(k, _)| *k == from || k.starts_with(&format!("{from}/")))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if moved.is_empty() {
            return Err("550 not found".into());
        }
        for (key, value) in moved {
            store.remove(&key);
            store.insert(format!("{to}{}", &key[from.len()..]), value);
        }
        Ok(())
    }
    fn delete(&mut self, path: &str, _is_dir: bool, _cancel: &AtomicBool) -> Result<(), String> {
        FAKE_FTP
            .lock()
            .unwrap()
            .retain(|k, _| k != path && !k.starts_with(&format!("{path}/")));
        Ok(())
    }
    fn chmod(&mut self, path: &str, mode: u32) -> Result<(), String> {
        FAKE_CHMODS.lock().unwrap().push((path.to_owned(), mode));
        Ok(())
    }
    fn command(&mut self, command: &str) -> Result<String, String> {
        Ok(format!("200 {command} ok\r\n"))
    }
    fn close(&mut self) {}
}
fn fake_pane_connect(config: &Config) -> Result<Box<dyn super::ftp_pane::PaneFs>, String> {
    FAKE_FTP_CONFIGS.lock().unwrap().push(config.clone());
    Ok(Box::new(FakeFtp))
}

#[test]
fn batch451_remote_browse_cache_is_session_scoped_and_invalidates_on_mutation() {
    use super::ftp_pane::{CachedPaneFs, PaneFs};
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    {
        let mut store = FAKE_FTP.lock().unwrap();
        store.clear();
        store.insert("/pub/a.txt".into(), (false, b"a".to_vec()));
        store.insert("/PUB/upper.txt".into(), (false, b"b".to_vec()));
    }
    let mut first = CachedPaneFs::new(Box::new(FakeFtp));
    let mut second = CachedPaneFs::new(Box::new(FakeFtp));
    let old = first.list_browse("/pub", false).unwrap();
    assert_eq!(old.len(), 1);
    assert!(Arc::ptr_eq(&old, &first.list_browse("/pub", true).unwrap()));
    let upper = first.list_browse("/PUB", true).unwrap();
    assert_eq!(upper[0].name, "upper.txt");
    FAKE_FTP
        .lock()
        .unwrap()
        .insert("/pub/new.txt".into(), (false, b"new".to_vec()));
    let menu = first
        .list_menu_cancel("/pub", &AtomicBool::new(false))
        .unwrap();
    assert_eq!(menu.len(), 2, "cold menu reads fresh data");
    assert!(!Arc::ptr_eq(&menu, &old));
    assert!(
        Arc::ptr_eq(&upper, &first.list_browse("/PUB", true).unwrap()),
        "menu read must not purge unrelated fresh paths"
    );
    let nav = first.list_browse("/pub", true).unwrap();
    assert!(
        !Arc::ptr_eq(&menu, &nav),
        "menu rows must not seed navigation"
    );
    assert!(
        first
            .list_menu_cancel("/pub", &AtomicBool::new(true))
            .is_err()
    );
    assert!(
        Arc::ptr_eq(&nav, &first.list_browse("/pub", true).unwrap()),
        "pre-cancelled menu preserves snapshot"
    );
    assert_eq!(second.list_browse("/pub", true).unwrap().len(), 2);
    assert_eq!(first.list("/pub").unwrap().len(), 2); // fresh operation query
    let fresh = first.list_browse("/pub", false).unwrap();
    assert_eq!(fresh.len(), 2);
    assert!(!Arc::ptr_eq(&old, &fresh));
    first.mkdir("/pub/folder").unwrap();
    assert_eq!(first.list_browse("/pub", true).unwrap().len(), 3);
    let before = first.list_browse("/pub", true).unwrap();
    assert!(first.rename("/pub/nonexistent", "/pub/x").is_err());
    assert!(!Arc::ptr_eq(
        &before,
        &first.list_browse("/pub", true).unwrap()
    ));
    let before = first.list_browse("/pub", true).unwrap();
    first.command("NOOP").unwrap();
    assert!(!Arc::ptr_eq(
        &before,
        &first.list_browse("/pub", true).unwrap()
    ));
    first.close();
}

fn ftp_clipboard_fixture(label: &str) -> (PathBuf, egui::Context, App) {
    let (root, ctx, mut app) = fixture(label, "ko");
    {
        let mut store = FAKE_FTP.lock().unwrap();
        store.clear();
        store.insert("/pub".into(), (true, Vec::new()));
    }
    app.panes[1].remote = Some(super::ftp_pane::PaneRemote {
        fs: Arc::new(Mutex::new(Box::new(FakeFtp))),
        host: "ftp.example.invalid".into(),
        protocol: "SFTP".into(),
        port: 22,
        path: "/pub".into(),
        tree: Default::default(),
        busy: Default::default(),
        modes: Default::default(),
        permissions: Default::default(),
        log: None,
    });
    (root, ctx, app)
}

#[test]
fn open_with_parameters_enters_the_remote_twin_without_disconnecting() {
    let _lock = REMOTE_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let (root, ctx, mut app) = ftp_clipboard_fixture("open-parameters-remote-twin");
    FAKE_FTP
        .lock()
        .unwrap()
        .insert("/pub/folder1".into(), (true, Vec::new()));
    app.refresh(1);
    wait_until(&mut app, &ctx, |app| !app.panes[1].loading);
    app.active = 0;
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|entry| entry.name == "folder1")
        .unwrap();
    app.dispatch("openWithParameters", &ctx);
    wait_until(&mut app, &ctx, |app| {
        !app.panes[0].loading
            && !app.panes[1].loading
            && app.panes[1]
                .remote
                .as_ref()
                .is_some_and(|remote| remote.path == "/pub/folder1")
    });
    assert_eq!(app.panes[0].path, root.join("left/folder1"));
    assert_eq!(
        app.panes[1]
            .remote
            .as_ref()
            .map(|remote| remote.path.as_str()),
        Some("/pub/folder1"),
        "the remote pane enters its own folder instead of being disconnected"
    );
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn remote_permissions_apply_all_is_flat_and_stale_confirmation_does_not_edit() {
    let _lock = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = ftp_clipboard_fixture("permission-plan");
    const COUNT: usize = 20_000;
    {
        let mut store = FAKE_FTP.lock().unwrap();
        for n in 0..COUNT {
            store.insert(format!("/pub/file-{n:05}"), (false, vec![]));
        }
    }
    FAKE_CHMODS.lock().unwrap().clear();
    app.refresh(1);
    wait_until(&mut app, &ctx, |app| !app.panes[1].loading);
    app.active = 1;
    app.panes[1].selected = app.panes[1]
        .entries
        .iter()
        .enumerate()
        .filter_map(|(row, entry)| (!entry.is_parent()).then_some(row))
        .collect();
    assert_eq!(app.panes[1].selected.len(), COUNT);
    app.ftp_change_attributes(1);
    app.panes[1].remote.as_mut().unwrap().path = "/different-folder".into();
    app.answer_dialog(
        DialogResult::RemotePermissions(Some((rw::PermissionAction::ApplyAllRemaining, 0o600))),
        &ctx,
    );
    assert!(FAKE_CHMODS.lock().unwrap().is_empty());
    assert!(
        !app.panes[1]
            .remote
            .as_ref()
            .unwrap()
            .busy
            .load(Ordering::Relaxed)
    );
    app.panes[1].remote.as_mut().unwrap().path = "/pub".into();
    app.ftp_change_attributes(1);
    app.answer_dialog(
        DialogResult::RemotePermissions(Some((rw::PermissionAction::ApplyAllRemaining, 0o600))),
        &ctx,
    );
    wait_until(&mut app, &ctx, |app| {
        FAKE_CHMODS.lock().unwrap().len() == COUNT
            && !app.panes[1]
                .remote
                .as_ref()
                .unwrap()
                .busy
                .load(Ordering::Relaxed)
            && !app.panes[1].loading
    });
    let changed = FAKE_CHMODS.lock().unwrap();
    assert!(
        changed
            .iter()
            .all(|(p, m)| p.starts_with("/pub/file-") && *m == 0o600)
    );
    assert_eq!(
        changed.iter().map(|(p, _)| p).collect::<HashSet<_>>().len(),
        COUNT
    );
    drop(changed);
    app.poll(&ctx);
    wait_until(&mut app, &ctx, |app| !app.panes[1].loading);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

fn wait_ftp_clipboard(app: &mut App, ctx: &egui::Context) {
    wait_until(app, ctx, |app| {
        app.job.as_ref().is_some_and(|j| j.finished)
            && !app.panes[1]
                .remote
                .as_ref()
                .unwrap()
                .busy
                .load(Ordering::Relaxed)
            && app.panes.iter().all(|pane| !pane.loading)
    });
    for _ in 0..4 {
        app.poll(ctx);
    }
}

#[test]
fn remote_recursive_name_search_selects_parent_without_replacing_local_rows() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = ftp_clipboard_fixture("remote-name-search");
    {
        let mut store = FAKE_FTP.lock().unwrap();
        for path in ["/pub/a", "/pub/b", "/outside"] {
            store.insert(path.into(), (true, Vec::new()));
        }
        for path in ["/pub/a/hit.txt", "/pub/b/hit.txt", "/outside/hit.txt"] {
            store.insert(path.into(), (false, b"owned".to_vec()));
        }
    }
    app.refresh(1);
    wait_until(&mut app, &ctx, |app| !app.panes[1].loading);
    app.active = 1;
    let local = app.panes[0].path.clone();
    app.dispatch("search", &ctx);
    assert!(matches!(
        app.original_dialogs.last().map(|d| &d.kind),
        Some(DialogKind::Prompt { .. })
    ));
    app.answer_dialog(DialogResult::Text(Some("hit.txt".into())), &ctx);
    wait_until(&mut app, &ctx, |app| {
        app.job.is_none()
            && matches!(
                app.original_dialogs.last().map(|d| &d.kind),
                Some(DialogKind::Choice(_))
            )
    });
    let Some(DialogKind::Choice(choice)) = app.original_dialogs.last().map(|d| &d.kind) else {
        panic!("missing search results")
    };
    assert_eq!(choice.options.len(), 2);
    let selected = choice
        .options
        .iter()
        .position(|s| s == "/pub/b/hit.txt")
        .unwrap();
    app.answer_dialog(DialogResult::Choice(Some(selected)), &ctx);
    wait_until(&mut app, &ctx, |app| !app.panes[1].loading);
    assert_eq!(app.panes[1].remote.as_ref().unwrap().path, "/pub/b");
    assert_eq!(app.panes[1].entries[app.panes[1].cursor].name, "hit.txt");
    assert_eq!(app.panes[0].path, local);
    app.panes[1].remote.as_mut().unwrap().path = "/pub".into();
    app.refresh(1);
    wait_until(&mut app, &ctx, |app| !app.panes[1].loading);
    app.dispatch("search", &ctx);
    app.answer_dialog(DialogResult::Text(Some("hit.txt".into())), &ctx);
    wait_until(&mut app, &ctx, |app| {
        app.job.is_none()
            && matches!(
                app.original_dialogs.last().map(|d| &d.kind),
                Some(DialogKind::Choice(_))
            )
    });
    app.panes[1].generation += 1;
    app.answer_dialog(DialogResult::Choice(Some(0)), &ctx);
    assert_eq!(app.panes[1].remote.as_ref().unwrap().path, "/pub");
    FAKE_FTP.lock().unwrap().clear();
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch46584_remote_hidden_heavy_projection_releases_unused_capacity() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, _ctx, app) = ftp_clipboard_fixture("remote-hidden-heavy");
    {
        let mut store = FAKE_FTP.lock().unwrap();
        for i in 0..12_000 {
            store.insert(format!("/pub/.hidden-{i:05}"), (false, Vec::new()));
        }
        store.insert("/pub/visible.txt".into(), (false, b"owned".to_vec()));
        store.insert("/pub/.hidden-folder".into(), (true, Vec::new()));
    }
    let remote = app.panes[1].remote.as_ref().unwrap();
    let cancel = AtomicBool::new(false);
    let visible = super::ftp_pane::list_remote(remote, false, false, &cancel).unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].name, "visible.txt");
    assert!(visible.capacity() < 4096);
    let all = super::ftp_pane::list_remote(remote, true, false, &cancel).unwrap();
    assert_eq!(all.len(), 12_002);
    assert!(all.iter().any(|e| e.name == ".hidden-folder" && e.is_dir));
    assert!(
        remote
            .modes
            .lock()
            .unwrap()
            .for_directory("/pub")
            .unwrap()
            .contains_key(".hidden-folder")
    );
    FAKE_FTP.lock().unwrap().clear();
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn ftp_copy_waits_for_committed_local_destination() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = ftp_clipboard_fixture("pending-download-destination");
    FAKE_FTP.lock().unwrap().insert(
        "/pub/remote-proof.txt".into(),
        (false, b"committed destination only".to_vec()),
    );
    app.refresh(1);
    wait_until(&mut app, &ctx, |app| !app.panes[1].loading);
    app.panes[1].cursor = app.panes[1]
        .entries
        .iter()
        .position(|entry| entry.name == "remote-proof.txt")
        .unwrap();
    let previous = app.panes[0].path.clone();
    let output = root.join("pending-output");
    fs::create_dir(&output).unwrap();
    app.defer_test_new_tab(0, output.clone());
    assert!(app.panes[0].loading && app.panes[0].pending_local_navigation.is_some());
    assert_eq!(app.panes[0].path, previous);
    app.active = 1;
    for command in ["copyToOther", "moveToOther"] {
        app.dispatch(command, &ctx);
        assert!(
            app.job.is_none(),
            "uncommitted destination cannot start a download"
        );
        assert!(!previous.join("remote-proof.txt").exists());
        assert!(!output.join("remote-proof.txt").exists());
        assert!(
            !app.panes[1]
                .remote
                .as_ref()
                .unwrap()
                .busy
                .load(Ordering::Relaxed)
        );
    }
    let request = app.panes[0].pending_local_navigation.take().unwrap();
    let generation = app.panes[0].generation;
    app.panes[0].loading = false;
    app.navigation_auth_pending.push((0, generation, request));
    assert!(app.ftp_route_copy(1));
    assert!(
        app.job.is_none(),
        "credential-pending destination is not committed"
    );
    let (_, _, request) = app.navigation_auth_pending.pop().unwrap();
    app.panes[0].pending_local_navigation = Some(request);
    app.panes[0].loading = true;
    wait_until(&mut app, &ctx, |app| {
        !app.panes[0].loading && app.panes[0].path == output
    });

    app.refresh_after_startup(0);
    assert!(app.panes[0].loading && app.panes[0].pending_local_navigation.is_none());
    assert!(app.ftp_route_copy(1));
    assert!(
        app.job.is_some(),
        "same-folder refresh keeps its committed destination"
    );
    wait_ftp_clipboard(&mut app, &ctx);
    assert_eq!(
        fs::read(output.join("remote-proof.txt")).unwrap(),
        b"committed destination only"
    );
    assert!(!previous.join("remote-proof.txt").exists());
    assert!(
        FAKE_FTP
            .lock()
            .unwrap()
            .contains_key("/pub/remote-proof.txt")
    );
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn responsive_menu_remote_targets_and_busy_state() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = ftp_clipboard_fixture("responsive-remote");
    {
        let mut store = FAKE_FTP.lock().unwrap();
        store.insert("/pub/a.txt".into(), (false, b"a".to_vec()));
        store.insert("/pub/folder".into(), (true, Vec::new()));
    }
    app.refresh(1);
    wait_until(&mut app, &ctx, |app| !app.panes[1].loading);
    app.dual = true;
    app.active = 1;
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "alpha.txt")
        .unwrap();
    let file = app.panes[1]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    let folder = app.panes[1]
        .entries
        .iter()
        .position(|e| e.name == "folder")
        .unwrap();
    let enabled = |app: &App, id: &str| app.menu_state_for(1).item(id).1;
    app.panes[1].cursor = file;
    for id in [
        "open",
        "textView",
        "textEdit",
        "split",
        "join",
        "@checksum",
        "archiveAdd",
        "copy",
        "cut",
        "newVault",
        "calculateFolderSize",
    ] {
        assert!(!enabled(&app, id), "remote file cannot run {id}");
    }
    for id in [
        "ftpDownload",
        "ftpUpload",
        "ftpDisconnect",
        "rename",
        "deletePermanent",
        "attributes",
        "copyName",
        "newFolder",
        "update",
    ] {
        assert!(enabled(&app, id), "remote file supports {id}");
    }
    app.panes[1].cursor = folder;
    assert!(enabled(&app, "open") && enabled(&app, "ftpDownload"));
    app.panes[1]
        .remote
        .as_ref()
        .unwrap()
        .busy
        .store(true, Ordering::Relaxed);
    for id in [
        "open",
        "ftpDownload",
        "ftpUpload",
        "ftpDisconnect",
        "newFolder",
        "rename",
        "deletePermanent",
        "attributes",
        "refresh",
    ] {
        assert!(!enabled(&app, id), "busy remote must disable {id}");
    }
    assert!(
        enabled(&app, "copyName"),
        "metadata-only action remains available"
    );
    for (_, id, flag) in app.list_menu_items(1).into_iter().flatten() {
        assert_eq!(flag, enabled(&app, id), "remote context parity: {id}");
    }
    app.panes[1]
        .remote
        .as_ref()
        .unwrap()
        .busy
        .store(false, Ordering::Relaxed);
    assert!(enabled(&app, "open") && enabled(&app, "ftpDownload"));
    app.active = 0;
    assert!(
        app.archive_menu_state().item("textView").1,
        "local pane remains independent"
    );
    assert!(app.archive_menu_state().item("ftpUpload").1);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn ctrl_v_to_ftp_uploads_clipboard_file_and_moves_only_after_success() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = ftp_clipboard_fixture("ftp-clipboard-local");
    let source = root.join("left/alpha.txt");
    app.active = 0;
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "alpha.txt")
        .unwrap();
    app.dispatch("copy", &ctx);
    app.active = 1;
    app.dispatch("paste", &ctx);
    wait_ftp_clipboard(&mut app, &ctx);
    assert_eq!(FAKE_FTP.lock().unwrap()["/pub/alpha.txt"].1, b"alpha");
    assert_eq!(
        fs::read(&source).unwrap(),
        b"alpha",
        "Ctrl+C must keep the source"
    );

    let cut = root.join("left/cut.txt");
    fs::write(&cut, b"cut-data").unwrap();
    app.active = 0;
    app.refresh(0);
    wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "cut.txt")
        .unwrap();
    app.dispatch("cut", &ctx);
    assert!(cut.exists(), "cut without paste must preserve the source");
    app.active = 1;
    app.dispatch("paste", &ctx);
    wait_ftp_clipboard(&mut app, &ctx);
    assert_eq!(FAKE_FTP.lock().unwrap()["/pub/cut.txt"].1, b"cut-data");
    assert!(
        !cut.exists(),
        "successful FTP cut paste removes only the uploaded source"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn ftp_cut_preserves_same_length_edit_after_upload() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = ftp_clipboard_fixture("ftp-cut-late-edit");
    let source = root.join("left/changed-after-upload.txt");
    fs::write(&source, b"before").unwrap();
    app.active = 0;
    app.refresh(0);
    wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "changed-after-upload.txt")
        .unwrap();
    app.dispatch("cut", &ctx);
    app.active = 1;
    app.dispatch("paste", &ctx);
    wait_ftp_clipboard(&mut app, &ctx);
    assert_eq!(
        FAKE_FTP.lock().unwrap()["/pub/changed-after-upload.txt"].1,
        b"before"
    );
    assert_eq!(fs::read(&source).unwrap(), b"edited");
    assert!(app.clipboard.as_ref().is_some_and(|(_, moving)| *moving));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_ctrl_c_and_ctrl_x_paste_into_ftp_preserve_then_move_archive_entries() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = ftp_clipboard_fixture("ftp-clipboard-archive");
    let zip = root.join("left/source.zip");
    ndr::archive::create(
        &[root.join("left/alpha.txt")],
        &zip,
        None,
        &AtomicBool::new(false),
    )
    .unwrap();
    app.refresh(0);
    wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
    app.active = 0;
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "source.zip")
        .unwrap();
    app.open_current();
    wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "alpha.txt")
        .unwrap();
    app.dispatch("copy", &ctx);
    // Archive preparation emits its clipboard result before the job finishes.
    wait_until(&mut app, &ctx, |app| {
        app.archive_clipboard.is_some()
            && app.job.as_ref().is_some_and(|j| j.finished)
            && app.panes.iter().all(|pane| !pane.loading)
    });
    app.active = 1;
    app.dispatch("paste", &ctx);
    wait_ftp_clipboard(&mut app, &ctx);
    assert_eq!(FAKE_FTP.lock().unwrap()["/pub/alpha.txt"].1, b"alpha");
    assert!(
        ndr::archive::list(&zip, None)
            .unwrap()
            .iter()
            .any(|e| e.key == "alpha.txt")
    );

    // FTP completion refreshes both panes, including the source archive.
    app.active = 0;
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "alpha.txt")
        .unwrap();
    app.dispatch("cut", &ctx);
    wait_until(&mut app, &ctx, |app| {
        app.archive_clipboard.as_ref().is_some_and(|c| c.moving)
            && app.job.as_ref().is_some_and(|j| j.finished)
            && app.panes.iter().all(|pane| !pane.loading)
    });
    // Remove the remote copy so the cut is an unambiguous successful upload.
    FAKE_FTP.lock().unwrap().remove("/pub/alpha.txt");
    // An external program can edit the CF_HDROP stage. A destructive
    // archive paste must upload the verified original instead.
    fs::write(
        app.archive_clipboard
            .as_ref()
            .unwrap()
            .stage
            .join("alpha.txt"),
        b"edited external stage",
    )
    .unwrap();
    app.active = 1;
    app.dispatch("paste", &ctx);
    wait_ftp_clipboard(&mut app, &ctx);
    assert_eq!(FAKE_FTP.lock().unwrap()["/pub/alpha.txt"].1, b"alpha");
    assert!(
        !ndr::archive::list(&zip, None)
            .unwrap()
            .iter()
            .any(|e| e.key == "alpha.txt")
    );
    assert!(app.archive_clipboard.is_none());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_cut_to_ftp_rejects_changed_archive_before_upload() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = ftp_clipboard_fixture("ftp-clipboard-stale-archive");
    let zip = root.join("left/source.zip");
    ndr::archive::create(
        &[root.join("left/alpha.txt")],
        &zip,
        None,
        &AtomicBool::new(false),
    )
    .unwrap();
    app.refresh(0);
    wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
    app.active = 0;
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "source.zip")
        .unwrap();
    app.open_current();
    wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "alpha.txt")
        .unwrap();
    app.dispatch("cut", &ctx);
    wait_until(&mut app, &ctx, |app| {
        app.archive_clipboard.as_ref().is_some_and(|c| c.moving)
            && app.job.as_ref().is_some_and(|j| j.finished)
            && app.panes.iter().all(|pane| !pane.loading)
    });
    let replacement = root.join("alpha.txt");
    fs::write(&replacement, b"changed source").unwrap();
    ndr::archive::add_entries(&zip, "", &[replacement], None, &AtomicBool::new(false)).unwrap();
    let changed = fs::read(&zip).unwrap();
    FAKE_FTP.lock().unwrap().remove("/pub/alpha.txt");
    app.active = 1;
    app.dispatch("paste", &ctx);
    wait_ftp_clipboard(&mut app, &ctx);
    assert!(!FAKE_FTP.lock().unwrap().contains_key("/pub/alpha.txt"));
    assert_eq!(fs::read(&zip).unwrap(), changed);
    assert!(
        app.archive_clipboard
            .as_ref()
            .is_some_and(|clip| clip.moving)
    );
    fs::remove_dir_all(app.archive_clipboard.take().unwrap().stage).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn rejected_ftp_cut_paste_keeps_local_file() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = ftp_clipboard_fixture("ftp-clipboard-rejected");
    let source = root.join("left/reject-cut.txt");
    fs::write(&source, b"keep-me").unwrap();
    app.active = 0;
    app.refresh(0);
    wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "reject-cut.txt")
        .unwrap();
    app.dispatch("cut", &ctx);
    app.active = 1;
    app.dispatch("paste", &ctx);
    wait_ftp_clipboard(&mut app, &ctx);
    assert_eq!(fs::read(&source).unwrap(), b"keep-me");
    assert!(!FAKE_FTP.lock().unwrap().contains_key("/pub/reject-cut.txt"));
    fs::remove_dir_all(root).unwrap();
}

/// Original pane FTP mode: the site menu (FUN_00440734 "&1. name") turns the current pane into FTP, open folder, copy to the other pane = download/upload
/// (FUN_0042d518), local commands blocked on the FTP pane, disconnect (FUN_0043e8d4) returns to a local folder, and with both panes local, upload shows FTP_PUTCRITERIA.
#[test]
fn ftp_pane_mode_connects_lists_transfers_and_disconnects_like_the_original() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = fixture("ftp-pane", "ko");
    app.remote_hooks.pane_connect = fake_pane_connect;
    {
        let mut store = FAKE_FTP.lock().unwrap();
        store.clear();
        store.insert("/pub".into(), (true, Vec::new()));
        store.insert("/pub/a.txt".into(), (false, b"hello".to_vec()));
        store.insert("/readme.txt".into(), (false, b"r".to_vec()));
        store.insert("/.profile".into(), (false, b"p".to_vec()));
    }
    let site = rw::SiteProfile {
        name: "home".into(),
        host: "ftp.example".into(),
        user: "u".into(),
        encrypted_password: native::protect_secret("pw").unwrap_or_default(),
        remote_directory: String::new(),
        ..Default::default()
    };
    rw::store_sites(&mut app.settings, &[site]);
    assert_eq!(app.ftp_site_items(), vec![(0, "&1. home".to_owned())]);
    assert_eq!(super::ftp_pane::site_menu_caption(10, "k"), "&A. k");
    assert_eq!(super::ftp_pane::site_menu_caption(35, "z"), "36. z");
    let left = app.panes[0].path.clone();
    app.active = 0;
    app.dispatch("ftpConnect:0", &ctx);
    wait_until(&mut app, &ctx, |app| {
        app.panes[0].remote.is_some() && !app.panes[0].loading
    });
    let config = FAKE_FTP_CONFIGS.lock().unwrap().pop().expect("connected");
    assert_eq!(
        (
            config.host.as_str(),
            config.user.as_str(),
            config.password.as_str()
        ),
        ("ftp.example", "u", "pw")
    );
    let names = |app: &App, i: usize| {
        app.panes[i]
            .entries
            .iter()
            .map(|e| e.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&app, 0), ["pub", "readme.txt"]);
    // Original FUN_0045bb0c: without the hidden view, remote names starting with '.' are left out; with it, they get the hidden attribute.
    app.panes[0].show_hidden = true;
    app.refresh(0);
    wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
    assert_eq!(names(&app, 0), ["pub", ".profile", "readme.txt"]);
    let profile = app.panes[0]
        .entries
        .iter()
        .find(|e| e.name == ".profile")
        .unwrap();
    assert!(profile.hidden && profile.attributes & 0x2 != 0);
    app.panes[0].show_hidden = false;
    app.refresh(0);
    wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
    assert_eq!(names(&app, 0), ["pub", "readme.txt"]);
    assert_eq!(app.address_text(0), "ftp://ftp.example/");
    assert!(
        app.panes[0].disk.is_none(),
        "the original hides the disk info in FTP mode"
    );
    // Original FUN_0048c548 (FTP mode): ">" after the host segment lists the remote subfolders (enumerator FUN_0045c948, sorted);
    // the leading ▼ adds nothing, so no drive list appears on an FTP pane. Choosing an item opens that remote folder.
    {
        FAKE_FTP
            .lock()
            .unwrap()
            .insert("/Docs".into(), (true, Vec::new()));
        let segments = app.crumb_segments(0);
        assert_eq!(segments[0].folder.as_deref(), Some(Path::new("/")));
        let children = wait_remote_crumb(&mut app, 0, Path::new("/"), false);
        assert_eq!(
            children
                .iter()
                .map(|(p, n)| (p.to_string_lossy().into_owned(), n.as_str()))
                .collect::<Vec<_>>(),
            [("/Docs".to_owned(), "Docs"), ("/pub".to_owned(), "pub")]
        );
        assert!(
            wait_remote_crumb(&mut app, 0, Path::new(""), true).is_empty(),
            "no drive list on an FTP pane"
        );
        FAKE_FTP.lock().unwrap().remove("/Docs");
        app.go_crumb(0, super::pane_chrome::CrumbTarget::Remote("/pub".into()));
        wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
        assert_eq!(names(&app, 0), ["..", "a.txt"]);
        app.go_crumb(0, super::pane_chrome::CrumbTarget::Remote("/".into()));
        wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
        assert_eq!(names(&app, 0), ["pub", "readme.txt"]);
    }
    // Original FUN_004408f8: for non-SFTP connections, an FTP log box below the pane (FUN_0048d7ac, height 60) records control lines.
    let log_lines = |app: &App| {
        app.panes[0]
            .remote
            .as_ref()
            .and_then(|r| r.log.as_ref())
            .map(|l| l.lock().unwrap().lines.clone())
            .unwrap_or_default()
    };
    assert_eq!(app.panes[0].ftp_log_height, 60.0);
    assert!(app.ftp_log_reserve(0, 0.0) > 60.0);
    assert_eq!(log_lines(&app).first().map(String::as_str), Some(" > PWD"));
    assert_eq!(log_lines(&app).last().map(String::as_str), Some("/ > LIST"));
    // Open folder. A warm browsing cache does not send LIST again;
    // the log must reflect actual protocol traffic, not synthetic commands.
    let previous_log = log_lines(&app);
    app.panes[0].cursor = 0;
    app.open_current();
    wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
    assert_eq!(
        names(&app, 0),
        ["..", "a.txt"],
        "a remote subfolder starts with \"..\""
    );
    assert_eq!(app.address_text(0), "ftp://ftp.example/pub");
    let after = log_lines(&app);
    assert!(after == previous_log || after.last().map(String::as_str) == Some("/pub > LIST"));
    let log = app.panes[0].remote.as_ref().unwrap().log.as_ref().unwrap();
    assert_eq!(
        log.lock().unwrap().prefix,
        "/pub",
        "cache hits update log context"
    );
    app.refresh(0);
    wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
    assert_eq!(
        log_lines(&app).last().map(String::as_str),
        Some("/pub > LIST"),
        "explicit refresh sends a real LIST with the current path"
    );
    // Original miShredClick (0x431c60) -> FUN_0042c734: the FTP mode branch shows the FTP delete confirmation (no Recycle Bin button) regardless of the mode.
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    app.dispatch("shred", &ctx);
    assert!(
        matches!(
            app.original_dialogs.last().map(|d| &d.kind),
            Some(DialogKind::DeleteWarning {
                show_delete: true,
                ..
            })
        ),
        "shred goes to the FTP delete"
    );
    app.answer_dialog(
        DialogResult::DeleteWarning(super::original_dialogs::DeleteWarningChoice::No),
        &ctx,
    );
    assert!(app.job.is_none() && app.original_dialogs.is_empty() && app.msgboxes.is_empty());
    // Commands that only work on local files are still blocked.
    app.dispatch("synchronize", &ctx);
    assert!(app.job.is_none() && app.original_dialogs.is_empty() && app.msgboxes.is_empty());
    // FTP branch of original miNewFolderClick: TfGetText(TITLE_NEWFOLDER) -> FTP new folder -> reread with the cursor on that name.
    app.dispatch("newFolder", &ctx);
    assert!(matches!(
        app.original_dialogs.last().map(|d| &d.kind),
        Some(DialogKind::Prompt { .. })
    ));
    assert_eq!(
        app.original_dialogs.last().unwrap().title,
        app.language_pack.text("RES.TITLE_NEWFOLDER", "?")
    );
    app.answer_dialog(DialogResult::Text(Some("made".into())), &ctx);
    wait_until(&mut app, &ctx, |app| {
        !app.panes[0].loading && app.panes[0].entries.iter().any(|e| e.name == "made")
    });
    assert!(
        FAKE_FTP
            .lock()
            .unwrap()
            .get("/pub/made")
            .is_some_and(|(dir, _)| *dir)
    );
    assert_eq!(
        app.panes[0].entries[app.panes[0].cursor].name, "made",
        "the cursor goes to the new folder"
    );
    // FTP branch of original miRenameClick: TfRename (name and extension fields) -> FTP rename.
    app.panes[0].selected.clear();
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    app.dispatch("rename", &ctx);
    assert!(
        matches!(app.original_dialogs.last().map(|d| &d.kind), Some(DialogKind::Rename { name, extension, .. }) if name == "a" && extension == "txt")
    );
    app.answer_dialog(DialogResult::Rename(Some(("b".into(), "txt".into()))), &ctx);
    wait_until(&mut app, &ctx, |app| {
        !app.panes[0].loading && app.panes[0].entries.iter().any(|e| e.name == "b.txt")
    });
    assert!(
        FAKE_FTP.lock().unwrap().contains_key("/pub/b.txt")
            && !FAKE_FTP.lock().unwrap().contains_key("/pub/a.txt")
    );
    assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, "b.txt");
    // Original FUN_00436b98: TfFTPAttributes ("name (1 / 1)", listed permissions 644) -> change FTP permissions -> reread.
    FAKE_CHMODS.lock().unwrap().clear();
    app.dispatch("attributes", &ctx);
    match app.original_dialogs.last().map(|d| (&d.title, &d.kind)) {
        Some((title, DialogKind::RemotePermissions(form))) => {
            assert_eq!(
                *title,
                app.language_pack
                    .text("formFTPAttributes.Form.Caption", "?")
            );
            assert_eq!(
                (form.name.as_str(), form.path.as_str(), form.bits),
                (
                    "b.txt (1 / 1)",
                    "/pub/b.txt",
                    [
                        [true, true, false],
                        [true, false, false],
                        [true, false, false]
                    ]
                )
            );
        }
        _ => panic!("expected the FTP attributes window"),
    }
    app.answer_dialog(
        DialogResult::RemotePermissions(Some((rw::PermissionAction::ApplyCurrent, 0o600))),
        &ctx,
    );
    wait_until(&mut app, &ctx, |app| {
        !app.panes[0].loading
            && !FAKE_CHMODS.lock().unwrap().is_empty()
            && app.panes[0]
                .remote
                .as_ref()
                .is_some_and(|r| !r.busy.load(std::sync::atomic::Ordering::Relaxed))
    });
    assert_eq!(
        FAKE_CHMODS.lock().unwrap().clone(),
        vec![("/pub/b.txt".to_owned(), 0o600)]
    );
    // FTP branch of original FUN_0042c734: delete confirmation without the Recycle Bin -> FTP delete.
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "made")
        .unwrap();
    app.dispatch("deleteRecycle", &ctx);
    assert!(
        matches!(
            app.original_dialogs.last().map(|d| &d.kind),
            Some(DialogKind::DeleteWarning {
                show_delete: true,
                ..
            })
        ),
        "FTP has both permanent-delete choices"
    );
    app.answer_dialog(
        DialogResult::DeleteWarning(super::original_dialogs::DeleteWarningChoice::Yes),
        &ctx,
    );
    wait_until(&mut app, &ctx, |app| {
        app.job.as_ref().is_none_or(|j| j.finished)
            && !app.panes[0].loading
            && !app.panes[0].entries.iter().any(|e| e.name == "made")
    });
    assert!(!FAKE_FTP.lock().unwrap().contains_key("/pub/made"));
    // Rename back so the step below (download a.txt) works unchanged.
    FAKE_FTP.lock().unwrap().remove("/pub/b.txt");
    FAKE_FTP
        .lock()
        .unwrap()
        .insert("/pub/a.txt".into(), (false, b"hello".to_vec()));
    app.refresh(0);
    wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
    app.job = None;
    // Copy to the other pane = download (to the right local folder, no destination prompt).
    let right = app.panes[1].path.clone();
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|e| e.name == "a.txt")
        .unwrap();
    app.dispatch("copyToOther", &ctx);
    // Original FTP engine: no progress window, progress shows only in the result area below and the main window stays usable.
    assert!(
        app.job.as_ref().is_some_and(|j| j.progress.is_none()),
        "no NDR progress window for panel FTP transfers"
    );
    wait_until(&mut app, &ctx, |app| {
        app.job.as_ref().is_none_or(|j| j.finished) && app.panes.iter().all(|p| !p.loading)
    });
    assert_eq!(fs::read(right.join("a.txt")).unwrap(), b"hello");
    // Original FUN_0043f800 shows the result area (pBottom), removes rows as items finish (FUN_0043f04c event 2),
    // and FUN_0044033c hides the result area when the queue is empty.
    assert!(!app.show_results);
    assert_eq!(app.menu_checked("toggleResults"), Some(false));
    assert!(app.ftp_results.lock().unwrap().is_empty());
    // Failed rows stay and the result area stays too.
    app.show_results = true;
    app.ftp_results.lock().unwrap().extend([
        super::ftp_pane::FtpResultRow {
            upload: false,
            local: "x".into(),
            remote: "/pub/x".into(),
            size: Some(5),
            done: 5,
            state: super::ftp_pane::RowState::Done,
            started: None,
        },
        super::ftp_pane::FtpResultRow {
            upload: false,
            local: "y".into(),
            remote: "/pub/y".into(),
            size: Some(5),
            done: 0,
            state: super::ftp_pane::RowState::Failed("550".into()),
            started: None,
        },
    ]);
    app.ftp_queue_done();
    assert!(app.show_results);
    let rows = app.ftp_results.lock().unwrap().clone();
    assert_eq!(
        (
            rows.len(),
            rows[0].remote.as_str(),
            rows[0].progress_text(true)
        ),
        (1, "/pub/y", "550".to_owned())
    );
    assert_eq!(
        super::ftp_pane::FtpResultRow {
            state: super::ftp_pane::RowState::Done,
            ..rows[0].clone()
        }
        .progress_text(true),
        "100%"
    );
    // Without a transfer, pause and cancel do nothing.
    app.ftp_pause_toggle();
    assert!(!app.ftp_pause.load(std::sync::atomic::Ordering::Relaxed));
    // Local -> FTP copy = upload (to the FTP pane's current folder).
    fs::write(right.join("up.txt"), b"up").unwrap();
    app.refresh(1);
    wait_until(&mut app, &ctx, |app| !app.panes[1].loading);
    app.active = 1;
    app.panes[1].cursor = app.panes[1]
        .entries
        .iter()
        .position(|e| e.name == "up.txt")
        .unwrap();
    app.panes[1].selected.clear();
    app.dispatch("copyToOther", &ctx);
    wait_until(&mut app, &ctx, |app| {
        app.job.as_ref().is_none_or(|j| j.finished) && app.panes.iter().all(|p| !p.loading)
    });
    assert_eq!(
        FAKE_FTP
            .lock()
            .unwrap()
            .get("/pub/up.txt")
            .map(|(_, d)| d.clone()),
        Some(b"up".to_vec())
    );
    assert!(
        names(&app, 0).contains(&"up.txt".to_owned()),
        "the FTP pane is listed again"
    );
    // When the upload ends, finished rows are removed (the new transfer cleared the failed row) and the result area hides.
    assert!(app.ftp_results.lock().unwrap().is_empty());
    assert!(!app.show_results);
    app.dispatch("toggleResults", &ctx);
    assert!(app.show_results);
    app.dispatch("toggleResults", &ctx);
    assert!(!app.show_results);
    // Parent folder, disconnect.
    app.active = 0;
    app.dispatch("goParent", &ctx);
    wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
    assert_eq!(app.address_text(0), "ftp://ftp.example/");
    assert_eq!(
        app.panes[0].entries[app.panes[0].cursor].name, "pub",
        "the cursor is on the folder we came from"
    );
    // Original bSyncAddressClick: does nothing when sent from the FTP side.
    let right_before = app.panes[1].path.clone();
    app.vertical_bar_click("bSyncPathToRight", &ctx);
    assert_eq!(app.panes[1].path, right_before);
    assert!(app.panes[0].remote.is_some());
    // Original miNewTabClick/pmiNewTabClick: a new tab in FTP mode is "c:\".
    assert_eq!(
        app.new_tab_location(0, app.panes[0].tab),
        std::path::PathBuf::from("c:\\")
    );
    // FTP branch of original miCommandLineClick: the input goes out as an FTP control command.
    app.run_command("NOOP".into());
    wait_until(&mut app, &ctx, |app| app.status == "200 NOOP ok");
    assert!(app.panes[0].remote.is_some());
    // Synchronization must not start while a pane is remote. The prior
    // NOOP may have reported its response before its worker retires.
    app.active = 1;
    let before = app.original_dialogs.len();
    let before_job = app
        .job
        .as_ref()
        .map(|job| std::sync::Arc::as_ptr(&job.cancel));
    app.dispatch("synchronize", &ctx);
    assert_eq!(app.original_dialogs.len(), before);
    assert_eq!(
        app.job
            .as_ref()
            .map(|job| std::sync::Arc::as_ptr(&job.cancel)),
        before_job
    );
    app.msgboxes.clear();
    app.active = 0;
    // Original FUN_0043d5ec (swap paths): only when both panes are local.
    let right_path = app.panes[1].path.clone();
    assert!(app.original_internal("EXCHANGEPATH", &ctx));
    assert_eq!(app.panes[1].path, right_path);
    assert!(app.panes[0].remote.is_some());
    // Original miUnmapNetworkDriveClick: opens in FTP mode too (the fake system has no mapped drives, so a notice box).
    let (boxes, dialogs) = (app.msgboxes.len(), app.original_dialogs.len());
    app.system.network_drives = Vec::new;
    app.dispatch("unmapDrive", &ctx);
    assert!(app.msgboxes.len() + app.original_dialogs.len() > boxes + dialogs);
    app.msgboxes.clear();
    app.original_dialogs.truncate(dialogs);
    app.dispatch("ftpDisconnect", &ctx);
    wait_until(&mut app, &ctx, |app| !app.panes[0].loading);
    assert!(app.panes[0].remote.is_none());
    assert_eq!(app.panes[0].path, left);
    assert!(
        names(&app, 0).contains(&"alpha.txt".to_owned()),
        "back to the local folder"
    );
    // With both panes local, upload shows the original FTP_PUTCRITERIA.
    app.dispatch("ftpUpload", &ctx);
    assert_eq!(
        app.msgboxes.first().map(|m| m.text.clone()),
        Some(app.language_pack.text("RES.FTP_PUTCRITERIA", "?"))
    );
    let _ = fs::remove_dir_all(&root);
}

/// Original FUN_0043e9f8 (TfFTPQuickConnect): port 22 means SFTP, "add to site list" saves the site, recent addresses are recorded.
#[test]
fn ftp_quick_connect_follows_the_original_tfftpquickconnect() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = fixture("ftp-quick", "ko");
    app.remote_hooks.pane_connect = fake_pane_connect;
    FAKE_FTP.lock().unwrap().clear();
    FAKE_FTP_CONFIGS.lock().unwrap().clear();
    app.active = 1;
    app.dispatch("ftpQuickConnect", &ctx);
    let mut form = match app.original_dialogs.last().map(|d| &d.kind) {
        Some(DialogKind::FtpQuickConnect(form)) => (**form).clone(),
        _ => panic!("expected the quick connect dialog"),
    };
    assert_eq!(
        (form.port.as_str(), form.passive, form.pane),
        ("21", true, 1)
    );
    frame(&mut app, &ctx);
    form.host = "sftp.example".into();
    form.port = "22".into();
    form.user = "me".into();
    form.password = "secret".into();
    form.add_to_sites = true;
    app.answer_dialog(DialogResult::FtpQuickConnect(Some(form)), &ctx);
    wait_until(&mut app, &ctx, |app| {
        app.panes[1].remote.is_some() && !app.panes[1].loading
    });
    let config = FAKE_FTP_CONFIGS.lock().unwrap().pop().expect("connected");
    assert_eq!(
        (
            config.protocol.as_str(),
            config.host.as_str(),
            config.port,
            config.user.as_str(),
            config.password.as_str()
        ),
        ("SFTP", "sftp.example", 22, "me", "secret")
    );
    assert_eq!(
        app.ftp_site_items(),
        vec![(0, "&1. sftp.example".to_owned())]
    );
    assert_eq!(app.settings.strings("RecentRemoteHosts"), ["sftp.example"]);
    assert_eq!(app.address_text(1), "sftp://sftp.example/");
    // Cancel does nothing.
    app.active = 0;
    app.dispatch("ftpQuickConnect", &ctx);
    app.answer_dialog(DialogResult::FtpQuickConnect(None), &ctx);
    assert!(app.panes[0].remote.is_none() && app.original_dialogs.is_empty());
    let _ = fs::remove_dir_all(&root);
}
#[test]
fn quick_connect_site_save_failure_shows_the_csharp_warning() {
    let (root, _ctx, mut app) = fixture("site-save-failure", "en");
    // A profile whose settings could not be read is not overwritten, so saving fails (the disk is not touched).
    app.profile_load_error = true;
    app.status.clear();
    app.save_quick_connect_site(rw::SiteProfile {
        name: "Example".into(),
        host: "ftp.example.invalid".into(),
        ..Default::default()
    });
    // C# SaveQuickConnectSite catch: MessageBox(error, SaveFailedTitle, warning). The success status text ("Saved FTP site") is not written.
    let title = app
        .language_pack
        .text("NDRRemoteSites.SaveFailedTitle", "FTP site save failed");
    let warning = app.msgboxes.last().expect("save failure warning");
    assert_eq!(warning.title, title);
    assert!(!app.status.contains("Example"), "status: {}", app.status);
    let _ = fs::remove_dir_all(&root);
}

/// FUN_00467f0c: folders merge without a prompt; a file conflict shows the remote size and time and offers resume.
#[test]
fn remote_conflicts_merge_folders_and_describe_the_remote_file() {
    let (events, received) = mpsc::channel();
    let cancel = AtomicBool::new(false);
    let folder = RemoteEntry {
        name: "dir".into(),
        is_dir: true,
        ..Default::default()
    };
    let info = ndr::remote::ConflictInfo {
        remote: &folder,
        local_dir: true,
        remote_is_source: true,
        can_resume: true,
        rename_origin: None,
        new_name: Default::default(),
    };
    assert_eq!(
        super::ftp_pane::ask_remote_conflict(&events, &cancel, "/dir", "C:\\local\\dir", &info),
        ConflictChoice::Overwrite
    );
    assert!(received.try_recv().is_err(), "no dialog for two folders");
    let root = std::env::temp_dir().join(format!("ndr-remote-conflict-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let local = root.join("big.bin");
    fs::write(&local, vec![0u8; 10]).unwrap();
    let file = RemoteEntry {
        name: "big.bin".into(),
        size: 1000,
        modified: Some(1_700_000_000),
        ..Default::default()
    };
    let local_text = local.to_string_lossy().into_owned();
    let worker = std::thread::spawn(move || {
        let cancel = AtomicBool::new(false);
        let info = ndr::remote::ConflictInfo {
            remote: &file,
            local_dir: false,
            remote_is_source: true,
            can_resume: true,
            rename_origin: None,
            new_name: Default::default(),
        };
        super::ftp_pane::ask_remote_conflict(&events, &cancel, "/pub/big.bin", &local_text, &info)
    });
    let Ok(Event::Conflict {
        source,
        destination,
        allow_resume,
        snapshot,
        reply,
    }) = received.recv_timeout(Duration::from_secs(5))
    else {
        panic!("conflict dialog expected")
    };
    let form = super::file_operation::ConflictForm::from_snapshot(
        &source,
        &destination,
        allow_resume,
        snapshot,
    );
    assert_eq!(
        (form.source_size, form.destination_size),
        (Some(1000), Some(10))
    );
    assert_eq!(
        form.source_modified,
        Some(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
    );
    assert!(form.can_resume(), "a smaller local file can be resumed");
    assert!(
        form.remote,
        "the remote side marks the window as an FTP conflict"
    );
    assert!(
        super::file_operation::conflict_buttons(&form)
            .iter()
            .all(|(b, _)| *b != super::file_operation::ConflictButton::ReplaceFolder)
    );
    reply.send(ConflictChoice::Resume).unwrap();
    assert_eq!(worker.join().unwrap(), ConflictChoice::Resume);
    let _ = fs::remove_dir_all(root);
}
/// FUN_00467658: Rename asks for the name; a cancelled name prompt asks the conflict again; the typed name is handed back.
#[test]
fn remote_conflict_rename_asks_for_the_new_name() {
    let (events, received) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let cancel = AtomicBool::new(false);
        let file = RemoteEntry {
            name: "a.txt".into(),
            size: 5,
            ..Default::default()
        };
        let info = ndr::remote::ConflictInfo {
            remote: &file,
            local_dir: false,
            remote_is_source: false,
            can_resume: false,
            rename_origin: None,
            new_name: Default::default(),
        };
        let choice = super::ftp_pane::ask_remote_conflict(
            &events,
            &cancel,
            "C:\\local\\a.txt",
            "/pub/a.txt",
            &info,
        );
        (choice, info.new_name.take())
    });
    let next = || {
        received
            .recv_timeout(Duration::from_secs(5))
            .expect("event")
    };
    let Event::Conflict { reply, .. } = next() else {
        panic!("conflict expected")
    };
    reply.send(ConflictChoice::Rename).unwrap();
    let Event::RenameTarget { name, reply } = next() else {
        panic!("name prompt expected")
    };
    assert_eq!(name, "a.txt");
    reply.send(None).unwrap();
    let Event::Conflict { reply, .. } = next() else {
        panic!("a cancelled name prompt asks again")
    };
    reply.send(ConflictChoice::Rename).unwrap();
    let Event::RenameTarget { reply, .. } = next() else {
        panic!("name prompt expected")
    };
    reply.send(Some("b.txt".into())).unwrap();
    assert_eq!(
        worker.join().unwrap(),
        (ConflictChoice::Rename, Some("b.txt".into()))
    );
}

#[test]
fn remote_explicit_name_retry_never_merges_into_an_occupied_folder() {
    for cancel_retry in [false, true] {
        let (events, received) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let cancel = AtomicBool::new(false);
            let folder = RemoteEntry {
                name: "occupied".into(),
                is_dir: true,
                ..Default::default()
            };
            let info = ndr::remote::ConflictInfo {
                remote: &folder,
                local_dir: true,
                remote_is_source: false,
                can_resume: false,
                rename_origin: Some("original"),
                new_name: Default::default(),
            };
            let choice = super::ftp_pane::ask_remote_conflict(
                &events,
                &cancel,
                "C:\\local\\original",
                "/pub/occupied",
                &info,
            );
            (choice, info.new_name.take())
        });
        let Event::RenameTargetRetry {
            name,
            occupied,
            reply,
        } = received.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected nonmodal rename retry, not merge or conflict chooser");
        };
        assert_eq!(name, "original");
        assert_eq!(occupied, "occupied");
        let answer = (!cancel_retry).then(|| "unused".to_owned());
        reply.send(answer.clone()).unwrap();
        let expected = if cancel_retry {
            ConflictChoice::Skip
        } else {
            ConflictChoice::Rename
        };
        assert_eq!(worker.join().unwrap(), (expected, answer));
    }
}

// Deliberately independent session identities: same host and directory
// can expose entirely different contents for different authenticated users.
static TAB_EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static TAB_RELEASE_SLOW: AtomicBool = AtomicBool::new(false);
static CRUMB_RELEASE_SLOW: AtomicBool = AtomicBool::new(false);

struct TabTestFs {
    name: String,
}
impl super::ftp_pane::PaneFs for TabTestFs {
    fn pwd(&mut self) -> Result<String, String> {
        Ok("/".into())
    }
    fn change_directory(
        &mut self,
        _: &str,
        path: &str,
    ) -> Result<(String, Option<String>), String> {
        Ok((path.into(), None))
    }
    fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        TAB_EVENTS
            .lock()
            .unwrap()
            .push(format!("list:{}:{path}", self.name));
        if path == "/slow-crumb" {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !CRUMB_RELEASE_SLOW.load(Ordering::Acquire) {
                if Instant::now() >= deadline {
                    return Err("slow crumb fixture timeout".into());
                }
                thread::sleep(Duration::from_millis(2));
            }
            return Ok(vec![RemoteEntry {
                name: "obsolete".into(),
                is_dir: true,
                ..Default::default()
            }]);
        }
        if self.name.starts_with("tree-") {
            let mut dirs = match (self.name.as_str(), path) {
                ("tree-one", "/") => vec!["Docs", "docs", ".hidden"],
                ("tree-one", "/Docs") => vec!["a\\b", "leaf"],
                ("tree-one", "/Docs/a\\b") => vec!["literal"],
                ("tree-one", "/Docs/a/b") => vec!["nested"],
                ("tree-two", "/") => vec!["other"],
                _ => vec![],
            }
            .into_iter()
            .map(|name| RemoteEntry {
                name: name.into(),
                is_dir: true,
                ..Default::default()
            })
            .collect::<Vec<_>>();
            dirs.push(RemoteEntry {
                name: format!("{}.txt", self.name),
                size: 7,
                ..Default::default()
            });
            return Ok(dirs);
        }
        Ok(vec![
            RemoteEntry {
                name: "next".into(),
                is_dir: true,
                ..Default::default()
            },
            RemoteEntry {
                name: format!("{}.txt", self.name),
                size: 7,
                ..Default::default()
            },
        ])
    }
    fn download(
        &mut self,
        _: &str,
        _: &Path,
        _: &AtomicBool,
        _: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        _: &mut dyn FnMut(ndr::remote::TransferProgress),
    ) -> Result<(), String> {
        Err("not used".into())
    }
    fn upload(
        &mut self,
        _: &Path,
        _: &str,
        _: &AtomicBool,
        _: &mut dyn FnMut(&str, &str, &ndr::remote::ConflictInfo) -> ConflictChoice,
        _: &mut dyn FnMut(ndr::remote::TransferProgress),
    ) -> Result<(), String> {
        Err("not used".into())
    }
    fn mkdir(&mut self, _: &str) -> Result<(), String> {
        Err("not used".into())
    }
    fn rename(&mut self, _: &str, _: &str) -> Result<(), String> {
        Err("not used".into())
    }
    fn delete(&mut self, _: &str, _: bool, _: &AtomicBool) -> Result<(), String> {
        Err("not used".into())
    }
    fn chmod(&mut self, _: &str, _: u32) -> Result<(), String> {
        Err("not used".into())
    }
    fn command(&mut self, _: &str) -> Result<String, String> {
        Ok(self.name.clone())
    }
    fn close(&mut self) {
        TAB_EVENTS
            .lock()
            .unwrap()
            .push(format!("close:{}", self.name));
    }
}
fn tab_test_connect(config: &Config) -> Result<Box<dyn super::ftp_pane::PaneFs>, String> {
    TAB_EVENTS
        .lock()
        .unwrap()
        .push(format!("connect:{}", config.name));
    if config.name == "slow" {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !TAB_RELEASE_SLOW.load(Ordering::Acquire) {
            if Instant::now() >= deadline {
                return Err("slow test timed out".into());
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
    if config.name == "failed" {
        return Err("fixture rejected login".into());
    }
    if config.name == "verify" && config.fingerprint.is_empty() {
        return Err(
            serde_json::json!({"kind":"unknown_host_key","candidate":"SHA256:tab-fixture"})
                .to_string(),
        );
    }
    Ok(Box::new(TabTestFs {
        name: config.name.clone(),
    }))
}
fn tab_site(name: &str, protocol: &str) -> rw::SiteProfile {
    rw::SiteProfile {
        name: name.into(),
        protocol: protocol.into(),
        host: "same.example".into(),
        port: if protocol == "SFTP" { 22 } else { 21 },
        user: name.into(),
        ..Default::default()
    }
}
fn tab_event(event: &str) -> bool {
    TAB_EVENTS.lock().unwrap().iter().any(|s| s == event)
}
fn network_tab_fixture(name: &str) -> (PathBuf, egui::Context, App) {
    let (root, ctx, mut app) = fixture(name, "en");
    app.remote_hooks.pane_connect = tab_test_connect;
    app.active = 0;
    TAB_EVENTS.lock().unwrap().clear();
    TAB_RELEASE_SLOW.store(false, Ordering::Release);
    (root, ctx, app)
}
fn wait_tab_active(app: &mut App, ctx: &egui::Context, index: usize, name: &str) {
    wait_until(app, ctx, |a| {
        !a.panes[index].loading
            && a.panes[index].remote.is_some()
            && a.panes[index]
                .entries
                .iter()
                .any(|e| e.name == format!("{name}.txt"))
    });
}
fn network_tab_index(app: &App, index: usize, name: &str) -> usize {
    let p = &app.panes[index];
    p.tabs
        .iter()
        .position(|key| {
            p.remote_tabs
                .get(key)
                .is_some_and(|slot| slot.caption.ends_with(&format!(" {name}")))
        })
        .unwrap()
}

#[test]
fn large_remote_find_rejects_changed_session_and_directory() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = network_tab_fixture("remote-large-find");
    app.ftp_connect(0, tab_site("first", "FTP"), "first-secret".into());
    wait_tab_active(&mut app, &ctx, 0, "first");
    app.panes[0].entries = (0..20_000usize)
        .map(|i| {
            let name = format!("item-{i:05}.txt");
            Entry {
                path: (PathBuf::from(&name)).into(),
                name,
                is_dir: false,
                size: 0,
                modified: None,
                hidden: false,
                attributes: 32,
                drive: false,
            }
        })
        .collect::<Vec<_>>()
        .into();
    app.panes[0].cursor = 0;
    let finish = |app: &mut App| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.pending_list_find.is_some() {
            assert!(Instant::now() < deadline);
            app.poll_list_find(&ctx);
            thread::sleep(Duration::from_millis(1));
        }
    };
    app.original_find("item-19999");
    assert!(app.pending_list_find.is_some());
    finish(&mut app);
    assert_eq!(app.panes[0].cursor, 19999);
    app.original_find("item-00001");
    app.panes[0].remote.as_mut().unwrap().path = "/changed".into();
    finish(&mut app);
    assert_eq!(app.panes[0].cursor, 19999);
    app.original_find("item-00001");
    app.panes[0].remote.as_mut().unwrap().fs = Arc::new(Mutex::new(Box::new(TabTestFs {
        name: "replacement".into(),
    })));
    finish(&mut app);
    assert_eq!(app.panes[0].cursor, 19999);
    app.original_find("item-00001");
    finish(&mut app);
    assert_eq!(app.panes[0].cursor, 1);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn network_tabs_preserve_independent_sessions_local_tabs_and_history() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = network_tab_fixture("network-tab-sessions");
    let left = root.join("left");
    let local = left.join("folder1");
    app.navigate(0, local.clone(), true);
    wait_until(&mut app, &ctx, |a| !a.panes[0].loading);
    let history = app.panes[0].back.clone();
    app.ftp_connect(0, tab_site("first", "FTP"), "first-secret".into());
    assert_eq!(
        app.panes[0].tabs.len(),
        2,
        "login gets its own tab immediately"
    );
    assert_eq!(app.panes[0].tabs[0], local);
    assert!(app.panes[0].pending_network_tab(1));
    assert!(
        app.panes[0].remote.is_none(),
        "the previous pane remains usable during login"
    );
    wait_tab_active(&mut app, &ctx, 0, "first");
    let first = app.panes[0].remote.as_ref().unwrap().fs.clone();
    app.ftp_open_dir(0, "next");
    wait_tab_active(&mut app, &ctx, 0, "first");
    app.panes[0].ftp_log_height = 93.0;
    app.ftp_connect(0, tab_site("second", "SFTP"), "second-secret".into());
    wait_tab_active(&mut app, &ctx, 0, "second");
    let second = app.panes[0].remote.as_ref().unwrap().fs.clone();
    assert_eq!(app.panes[0].tabs.len(), 3);
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(app.panes[0].remote.as_ref().unwrap().path, "/");
    assert_eq!(app.panes[0].remote.as_ref().unwrap().protocol, "SFTP");
    let second_index = app.panes[0].tab;
    let first_index = network_tab_index(&app, 0, "first");
    let first_generation = app.panes[0].generation;
    app.ftp_edited(
        0,
        first.clone(),
        "/".into(),
        Some("stale".into()),
        Some("stale error".into()),
    );
    assert_eq!(
        app.panes[0].generation, first_generation,
        "late edit cannot refresh another account's tab"
    );
    let shown = app.status.clone();
    app.ftp_reply(0, first.clone(), Ok("stale reply".into()));
    assert_eq!(app.status, shown);
    app.select_tab(0, first_index);
    wait_tab_active(&mut app, &ctx, 0, "first");
    assert!(Arc::ptr_eq(
        &first,
        &app.panes[0].remote.as_ref().unwrap().fs
    ));
    assert_eq!(app.panes[0].remote.as_ref().unwrap().path, "/next");
    assert_eq!(app.panes[0].ftp_log_height, 93.0);
    assert!(
        app.panes[0]
            .network_tab_tooltip(first_index)
            .ends_with("/next")
    );
    app.select_tab(0, 0);
    wait_until(&mut app, &ctx, |a| !a.panes[0].loading);
    assert_eq!(app.panes[0].path, local);
    assert_eq!(app.panes[0].back, history);
    assert!(app.panes[0].remote.is_none());
    app.select_tab(0, second_index);
    wait_tab_active(&mut app, &ctx, 0, "second");
    assert!(Arc::ptr_eq(
        &second,
        &app.panes[0].remote.as_ref().unwrap().fs
    ));
    assert!(!tab_event("close:first") && !tab_event("close:second"));
    app.save();
    let saved = fs::read_to_string(app.profile.join("settings.json")).unwrap();
    assert!(
        !saved.contains("::ndr-remote-tab")
            && !saved.contains("first-secret")
            && !saved.contains("second-secret")
    );
    assert_eq!(
        app.settings.strings("LeftTabs"),
        [local.to_string_lossy().into_owned()]
    );
    assert_eq!(
        app.settings.text_ref("LeftPath", ""),
        local.to_string_lossy()
    );
    app.tab_command(0, &format!("closeTab:{first_index}"), &ctx);
    wait_until(&mut app, &ctx, |_| tab_event("close:first"));
    assert!(Arc::ptr_eq(
        &second,
        &app.panes[0].remote.as_ref().unwrap().fs
    ));
    assert!(!tab_event("close:second"));
    app.ftp_disconnect();
    wait_until(&mut app, &ctx, |a| {
        !a.panes[0].loading && tab_event("close:second")
    });
    assert_eq!(app.panes[0].tabs, [local]);
    assert!(app.panes[0].remote_tabs.is_empty() && app.panes[0].remote.is_none());
    assert_eq!(
        TAB_EVENTS
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.starts_with("connect:"))
            .count(),
        2,
        "tab switches must not log in again"
    );
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

fn wait_remote_crumb(
    app: &mut App,
    index: usize,
    path: &Path,
    drives: bool,
) -> Arc<super::pane_chrome::CrumbListing> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(rows) = app.poll_crumb_children(index, path, drives) {
            return rows;
        }
        assert!(Instant::now() < deadline, "breadcrumb worker stalled");
        thread::sleep(Duration::from_millis(2));
    }
}
#[test]
fn crumb_menu_cache_cannot_leak_between_remote_session_owners() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = network_tab_fixture("crumb-session-owner");
    app.ftp_connect(0, tab_site("tree-one", "FTP"), "owned".into());
    wait_tab_active(&mut app, &ctx, 0, "tree-one");
    let old = wait_remote_crumb(&mut app, 0, Path::new("/"), false);
    assert!(old.iter().any(|(_, name)| name == "Docs"));
    assert!(Arc::ptr_eq(
        &old,
        &wait_remote_crumb(&mut app, 0, Path::new("/"), false)
    ));
    // Emulate the new connection before its first full listing event.
    app.panes[0].remote.as_mut().unwrap().fs = Arc::new(Mutex::new(Box::new(TabTestFs {
        name: "tree-two".into(),
    })));
    let new = wait_remote_crumb(&mut app, 0, Path::new("/"), false);
    assert_eq!(new.len(), 1);
    assert_eq!(new[0].1, "other");
    assert!(!Arc::ptr_eq(&old, &new));
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn remote_crumb_pending_read_never_blocks_ui_or_leaks_stale_session() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = network_tab_fixture("async-crumb");
    app.ftp_connect(0, tab_site("tree-one", "FTP"), "owned".into());
    wait_tab_active(&mut app, &ctx, 0, "tree-one");
    CRUMB_RELEASE_SLOW.store(false, Ordering::Release);
    // A cold menu returns immediately even though LIST cannot finish.
    let started = Instant::now();
    assert!(
        app.poll_crumb_children(0, Path::new("/slow-crumb"), false)
            .is_none()
    );
    assert!(started.elapsed() < Duration::from_millis(250));
    wait_until(&mut app, &ctx, |_| tab_event("list:tree-one:/slow-crumb"));
    for _ in 0..100 {
        assert!(
            app.poll_crumb_children(0, Path::new("/slow-crumb"), false)
                .is_none()
        );
    }
    assert_eq!(
        TAB_EVENTS
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.as_str() == "list:tree-one:/slow-crumb")
            .count(),
        1
    );
    // ESC cancels publication even on a provider that cannot interrupt
    // the active LIST. The obsolete read retains the sole lane until exit.
    app.skin_crumb_menu = Some((
        0,
        PathBuf::from("/slow-crumb"),
        false,
        egui::pos2(10.0, 10.0),
    ));
    app.close_crumb_menu(0);
    app.panes[0].remote.as_mut().unwrap().fs = Arc::new(Mutex::new(Box::new(TabTestFs {
        name: "tree-two".into(),
    })));
    for _ in 0..100 {
        assert!(app.poll_crumb_children(0, Path::new("/"), false).is_none());
    }
    CRUMB_RELEASE_SLOW.store(true, Ordering::Release);
    let next = wait_remote_crumb(&mut app, 0, Path::new("/"), false);
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].1, "other");
    assert_eq!(
        TAB_EVENTS
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.as_str() == "list:tree-two:/")
            .count(),
        1
    );
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn remote_crumb_paths_preserve_literal_backslashes_and_separate_slash_paths() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = network_tab_fixture("literal-crumb-path");
    app.ftp_connect(0, tab_site("tree-one", "FTP"), "owned".into());
    wait_tab_active(&mut app, &ctx, 0, "tree-one");
    let parent = wait_remote_crumb(&mut app, 0, Path::new("/Docs"), false);
    let literal = parent.iter().find(|(_, name)| name == r"a\b").unwrap();
    assert_eq!(literal.0.to_string_lossy(), r"/Docs/a\b");
    let a = wait_remote_crumb(&mut app, 0, &literal.0, false);
    let b = wait_remote_crumb(&mut app, 0, Path::new("/Docs/a/b"), false);
    assert_eq!(a[0].1, "literal");
    assert_eq!(b[0].1, "nested");
    assert!(!Arc::ptr_eq(&a, &b));
    assert!(Arc::ptr_eq(
        &a,
        &wait_remote_crumb(&mut app, 0, &literal.0, false)
    ));
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn parked_network_tabs_release_expired_browse_snapshots_without_waiting() {
    use super::ftp_pane::{CachedPaneFs, PaneFs};
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = network_tab_fixture("network-tab-expiry");
    // Build two independent parked sessions with known LRU ownership.
    for name in ["first", "second"] {
        app.ftp_connect(0, tab_site(name, "FTP"), "owned".into());
        wait_tab_active(&mut app, &ctx, 0, name);
    }
    app.select_tab(0, 0);
    wait_until(&mut app, &ctx, |a| !a.panes[0].loading);
    let mut caches = Vec::new();
    for tab in app.panes[0].remote_tabs.values_mut() {
        if let super::ftp_pane::RemoteTabState::Parked { remote, .. } = &mut tab.state {
            let mut cache = CachedPaneFs::new(Box::new(TabTestFs {
                name: "expiry".into(),
            }));
            let rows = cache.list_browse("/", true).unwrap();
            let weak = Arc::downgrade(&rows);
            drop(rows);
            remote.fs = Arc::new(Mutex::new(Box::new(cache)));
            caches.push((remote.fs.clone(), weak));
        }
    }
    assert_eq!(caches.len(), 2);
    assert!(caches.iter().all(|(_, rows)| rows.upgrade().is_some()));
    let busy = caches[0].0.lock().unwrap();
    let future = Instant::now() + Duration::from_secs(60);
    app.prune_remote_browse_caches(future);
    assert!(
        caches[0].1.upgrade().is_some(),
        "busy session must not block UI"
    );
    assert!(
        caches[1].1.upgrade().is_none(),
        "idle parked snapshot expires"
    );
    drop(busy);
    app.prune_remote_browse_caches(future);
    assert!(caches[0].1.upgrade().is_none());
    assert_eq!(app.panes[0].remote_tabs.len(), 2, "prune never disconnects");
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn network_tabs_pending_close_and_host_key_retry_are_session_scoped() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = network_tab_fixture("network-tab-pending");
    app.ftp_connect(0, tab_site("slow", "FTP"), "pw".into());
    app.ftp_connect(0, tab_site("fast", "FTPS"), "pw".into());
    wait_tab_active(&mut app, &ctx, 0, "fast");
    let fast = app.panes[0].remote.as_ref().unwrap().fs.clone();
    let slow_index = network_tab_index(&app, 0, "slow");
    assert!(app.panes[0].pending_network_tab(slow_index));
    app.tab_command(0, &format!("closeTab:{slow_index}"), &ctx);
    TAB_RELEASE_SLOW.store(true, Ordering::Release);
    wait_until(&mut app, &ctx, |_| tab_event("close:slow"));
    assert_eq!(app.panes[0].tabs.len(), 2);
    assert!(Arc::ptr_eq(
        &fast,
        &app.panes[0].remote.as_ref().unwrap().fs
    ));
    app.ftp_connect(0, tab_site("failed", "FTP"), "pw".into());
    wait_until(&mut app, &ctx, |a| !a.msgboxes.is_empty());
    assert_eq!(app.panes[0].tabs.len(), 2);
    assert!(Arc::ptr_eq(
        &fast,
        &app.panes[0].remote.as_ref().unwrap().fs
    ));
    app.answer_message_box(ndr::msgbox::IDOK, &ctx);
    let site = tab_site("verify", "SFTP");
    rw::store_sites(&mut app.settings, std::slice::from_ref(&site));
    app.ftp_connect(0, site, "pw".into());
    wait_until(&mut app, &ctx, |a| !a.msgboxes.is_empty());
    let key = app.panes[0].tabs[network_tab_index(&app, 0, "verify")].clone();
    assert!(app.panes[0].remote_tabs[&key].connecting());
    assert!(
        rw::load_sites(&app.settings)[0]
            .known_host_fingerprint
            .is_empty()
    );
    app.answer_message_box(ndr::msgbox::IDYES, &ctx);
    wait_tab_active(&mut app, &ctx, 0, "verify");
    assert_eq!(
        app.panes[0].tabs[app.panes[0].tab], key,
        "trust retry must reuse the same tab"
    );
    assert_eq!(app.panes[0].tabs.len(), 3);
    assert_eq!(
        rw::load_sites(&app.settings)[0].known_host_fingerprint,
        "SHA256:tab-fixture"
    );
    assert!(!tab_event("close:fast"));
    app.tab_command(0, &format!("closeOthers:{}", app.panes[0].tab), &ctx);
    wait_until(&mut app, &ctx, |_| tab_event("close:fast"));
    assert_eq!(app.panes[0].tabs.len(), 1);
    assert!(app.panes[0].active_network_tab());
    app.ftp_disconnect();
    wait_until(&mut app, &ctx, |a| {
        !a.panes[0].loading && tab_event("close:verify")
    });
    assert_eq!(app.panes[0].path, root.join("left"));
    assert_eq!(app.panes[0].tabs.len(), 1);
    assert!(app.panes[0].remote_tabs.is_empty());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn network_tabs_busy_guard_and_new_local_tab_keep_connection_alive() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = network_tab_fixture("network-tab-busy");
    app.settings.set_flag("UseTabs", false);
    app.ftp_connect(0, tab_site("first", "FTP"), "pw".into());
    wait_tab_active(&mut app, &ctx, 0, "first");
    let first = app.panes[0].remote.as_ref().unwrap().clone();
    let active = app.panes[0].tab;
    first.busy.store(true, Ordering::Release);
    app.select_tab(0, 0);
    app.tab_command(0, &format!("closeTab:{active}"), &ctx);
    assert_eq!(app.panes[0].tab, active);
    assert_eq!(app.panes[0].tabs.len(), 2);
    app.ftp_connect(0, tab_site("second", "SFTP"), "pw".into());
    wait_until(&mut app, &ctx, |a| {
        a.panes[0].remote_tabs.len() == 2
            && !a.panes[0]
                .remote_tabs
                .values()
                .any(super::ftp_pane::RemoteTab::connecting)
    });
    assert!(
        Arc::ptr_eq(&first.fs, &app.panes[0].remote.as_ref().unwrap().fs),
        "new login cannot replace a busy transfer"
    );
    let second = network_tab_index(&app, 0, "second");
    app.tab_command(0, &format!("closeTab:{second}"), &ctx);
    wait_until(&mut app, &ctx, |_| tab_event("close:second"));
    assert!(!tab_event("close:first"));
    first.busy.store(false, Ordering::Release);
    let local = root.join("right");
    app.navigate(0, local.clone(), true);
    wait_until(&mut app, &ctx, |a| !a.panes[0].loading);
    assert_eq!(app.panes[0].path, local);
    assert!(app.panes[0].remote.is_none());
    assert_eq!(
        app.panes[0].tabs.len(),
        3,
        "local navigation gets a new local tab without destroying the session"
    );
    app.select_tab(0, active);
    wait_tab_active(&mut app, &ctx, 0, "first");
    assert!(Arc::ptr_eq(
        &first.fs,
        &app.panes[0].remote.as_ref().unwrap().fs
    ));
    app.tab_command(0, "closeTab:1", &ctx);
    wait_until(&mut app, &ctx, |a| {
        !a.panes[0].loading && tab_event("close:first")
    });
    assert!(app.panes[0].remote_tabs.is_empty());
    assert!(
        !app.settings.flag("UseTabs", true),
        "do not rewrite the user's tab preference"
    );
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "owned localhost FTP multi-session integration; Python and pyftpdlib"]
fn network_tabs_real_ftp_same_server_two_accounts_close_independently() {
    use std::io::BufRead;
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = fixture("network-tab-real-ftp", "en");
    let alpha = root.join("alpha-server");
    let beta = root.join("beta-server");
    fs::create_dir_all(alpha.join("docs")).unwrap();
    fs::create_dir_all(&beta).unwrap();
    fs::write(alpha.join("first.txt"), b"first").unwrap();
    fs::write(alpha.join("docs/nested.txt"), b"nested").unwrap();
    fs::write(beta.join("second.txt"), b"second").unwrap();
    let event_file = root.join("server-events.txt");
    let server = r#"
import sys
from pyftpdlib.authorizers import DummyAuthorizer
from pyftpdlib.handlers import FTPHandler
from pyftpdlib.servers import FTPServer
def record(event, name):
    with open(sys.argv[3], 'a', encoding='utf-8') as f:
        f.write(event+':'+name+'\n')
class Handler(FTPHandler):
    def on_login(self, username):
        self.owned_user=username
        record('login', username)
    def on_disconnect(self):
        if hasattr(self,'owned_user'):
            record('close',self.owned_user)
a=DummyAuthorizer()
a.add_user('alpha','owned-alpha',sys.argv[1],perm='elr')
a.add_user('beta','owned-beta',sys.argv[2],perm='elr')
Handler.authorizer=a
s=FTPServer(('127.0.0.1',0),Handler)
print(s.address[1],flush=True)
s.serve_forever()
"#;
    let mut child = std::process::Command::new("python")
        .args(["-u", "-c", server])
        .arg(&alpha)
        .arg(&beta)
        .arg(&event_file)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let port = line.trim().parse::<i64>().unwrap();
        app.remote_hooks.pane_connect = super::ftp_pane::connect_client;
        let site = |name: &str| rw::SiteProfile {
            name: name.into(),
            host: "127.0.0.1".into(),
            port,
            user: name.into(),
            ..Default::default()
        };
        app.active = 0;
        app.ftp_connect(0, site("alpha"), "owned-alpha".into());
        wait_until(&mut app, &ctx, |a| {
            !a.panes[0].loading && a.panes[0].remote.is_some()
        });
        assert!(app.panes[0].entries.iter().any(|e| e.name == "first.txt"));
        app.ftp_open_dir(0, "docs");
        wait_until(&mut app, &ctx, |a| !a.panes[0].loading);
        assert!(app.panes[0].entries.iter().any(|e| e.name == "nested.txt"));
        app.ftp_connect(0, site("beta"), "owned-beta".into());
        wait_until(&mut app, &ctx, |a| {
            !a.panes[0].loading && a.panes[0].entries.iter().any(|e| e.name == "second.txt")
        });
        assert_eq!(app.panes[0].tabs.len(), 3);
        app.select_tab(0, 1);
        wait_until(&mut app, &ctx, |a| !a.panes[0].loading);
        assert_eq!(app.panes[0].remote.as_ref().unwrap().path, "/docs");
        assert!(app.panes[0].entries.iter().any(|e| e.name == "nested.txt"));
        app.select_tab(0, 2);
        wait_until(&mut app, &ctx, |a| !a.panes[0].loading);
        assert!(app.panes[0].entries.iter().any(|e| e.name == "second.txt"));
        app.select_tab(0, 0);
        wait_until(&mut app, &ctx, |a| !a.panes[0].loading);
        assert!(
            app.panes[0].remote.is_none()
                && app.panes[0].entries.iter().any(|e| e.name == "alpha.txt")
        );
        let events = || fs::read_to_string(&event_file).unwrap_or_default();
        assert!(!events().contains("close:"));
        app.tab_command(0, "closeTab:1", &ctx);
        wait_until(&mut app, &ctx, |_| events().contains("close:alpha"));
        assert!(!events().contains("close:beta"));
        app.select_tab(0, 1);
        wait_until(&mut app, &ctx, |a| !a.panes[0].loading);
        app.refresh(0);
        wait_until(&mut app, &ctx, |a| !a.panes[0].loading);
        assert!(app.panes[0].entries.iter().any(|e| e.name == "second.txt"));
        app.ftp_disconnect();
        wait_until(&mut app, &ctx, |a| {
            !a.panes[0].loading && events().contains("close:beta")
        });
        let result = events();
        assert_eq!(
            result.lines().filter(|s| s.starts_with("login:")).count(),
            2,
            "{result}"
        );
        assert_eq!(
            result.lines().filter(|s| s.starts_with("close:")).count(),
            2,
            "{result}"
        );
        println!("Independent real FTP logins and disconnects: {result:?}");
    }));
    let _ = child.kill();
    let _ = child.wait();
    drop(app);
    fs::remove_dir_all(root).unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

fn paint_network_tree(
    app: &mut App,
    ctx: &egui::Context,
    events: Vec<egui::Event>,
) -> egui::FullOutput {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(600.0, 400.0),
        )),
        events,
        ..Default::default()
    };
    let output = ctx.run(raw, |ctx| {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| {
                let rect = egui::Rect::from_min_size(ui.min_rect().min, egui::vec2(360.0, 320.0));
                app.pane_tree_ui(ui, 0, rect);
            });
    });
    app.poll(ctx);
    output
}
fn click_network_tree(app: &mut App, ctx: &egui::Context, at: egui::Pos2) {
    let event = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    paint_network_tree(app, ctx, vec![egui::Event::PointerMoved(at)]);
    paint_network_tree(app, ctx, vec![event(true)]);
    paint_network_tree(app, ctx, vec![event(false)]);
}
fn tree_paths(app: &App) -> Vec<String> {
    let remote = app.panes[0].remote.as_ref().unwrap();
    let mut tree = remote.tree.lock().unwrap();
    tree.sync(
        &remote.path,
        app.panes[0].show_hidden,
        &format!("{}:/", remote.host),
    );
    tree.rows().iter().map(|r| r.path.to_string()).collect()
}
fn tree_label_at(output: &egui::FullOutput, label: &str) -> egui::Pos2 {
    output
        .shapes
        .iter()
        .find_map(|c| match &c.shape {
            egui::Shape::Text(t) if t.galley.text() == label => {
                Some(t.pos + egui::vec2(2.0, t.galley.size().y / 2.0))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing tree label {label}"))
}

#[test]
fn remote_tree_mouse_navigation_keeps_case_and_session_isolation() {
    let _guard = REMOTE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, ctx, mut app) = network_tab_fixture("network-tree-mouse");
    app.settings.set_flag("ShowLeftFolderTree", false);
    app.panes[0].show_hidden = false;
    let local_open = app.panes[0].tree_open.clone();
    app.ftp_connect(0, tab_site("tree-one", "FTP"), "pw".into());
    wait_tab_active(&mut app, &ctx, 0, "tree-one");
    assert!(app.pane_tree_shown(0));
    assert_eq!(tree_paths(&app), ["/", "/Docs", "/docs"]);
    let first = app.panes[0].remote.as_ref().unwrap().tree.clone();
    let output = paint_network_tree(&mut app, &ctx, vec![]);
    assert_eq!(
        TAB_EVENTS
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.as_str() == "list:tree-one:/")
            .count(),
        1
    );
    assert!(
        app.tree_drop_rows.is_empty(),
        "remote paths must not become shell drop targets"
    );
    let docs = tree_label_at(&output, "Docs");
    click_network_tree(&mut app, &ctx, docs - egui::vec2(33.0, 0.0));
    wait_until(&mut app, &ctx, |a| {
        tree_paths(a).iter().any(|p| p == "/Docs/a\\b")
    });
    assert_eq!(
        app.panes[0].remote.as_ref().unwrap().path,
        "/",
        "expand is not navigation"
    );
    assert!(!tab_event("list:tree-one:/docs"));
    let output = paint_network_tree(&mut app, &ctx, vec![]);
    click_network_tree(&mut app, &ctx, tree_label_at(&output, "a\\b"));
    wait_until(&mut app, &ctx, |a| {
        !a.panes[0].loading && a.panes[0].remote.as_ref().unwrap().path == "/Docs/a\\b"
    });
    assert!(tab_event("list:tree-one:/Docs/a\\b"));
    assert_eq!(app.panes[0].tree_open, local_open);
    app.ftp_connect(0, tab_site("tree-two", "SFTP"), "pw".into());
    wait_tab_active(&mut app, &ctx, 0, "tree-two");
    assert_eq!(tree_paths(&app), ["/", "/other"]);
    assert!(!Arc::ptr_eq(
        &first,
        &app.panes[0].remote.as_ref().unwrap().tree
    ));
    app.toggle_pane_tree(0);
    assert!(!app.pane_tree_shown(0));
    app.select_tab(0, network_tab_index(&app, 0, "tree-one"));
    wait_tab_active(&mut app, &ctx, 0, "tree-one");
    assert!(app.pane_tree_shown(0));
    assert!(Arc::ptr_eq(
        &first,
        &app.panes[0].remote.as_ref().unwrap().tree
    ));
    assert_eq!(app.panes[0].remote.as_ref().unwrap().path, "/Docs/a\\b");
    assert!(tree_paths(&app).iter().any(|p| p == "/Docs/leaf"));
    app.select_tab(0, 0);
    wait_until(&mut app, &ctx, |a| !a.panes[0].loading);
    assert!(!app.pane_tree_shown(0));
    assert!(!app.settings.flag("ShowLeftFolderTree", true));
    assert_eq!(app.panes[0].tree_open, local_open);
    app.tab_command(0, "closeTab:2", &ctx);
    app.tab_command(0, "closeTab:1", &ctx);
    wait_until(&mut app, &ctx, |_| {
        tab_event("close:tree-one") && tab_event("close:tree-two")
    });
    assert_eq!(app.panes[0].tabs.len(), 1);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}
