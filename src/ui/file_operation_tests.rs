//! Checks C# FileConflictWindow, FileOperationProgressWindow, FileOperationErrorDialog, ReportFileOperationResult, delete results
//! and TryExternalCopyAsync in the Rust UI. Korean only (English text takes the same path). Only isolated temp folders; external programs are
//! replaced by a fake runner (program_runner). The Recycle Bin is not used.
use super::original_dialogs::{DeleteWarningChoice, DialogKind, DialogResult};
use super::*;
use ndr::msgbox::IDYES;
use std::fs;
use std::sync::Mutex;

static EXTERNAL: Mutex<Vec<(String, Vec<String>, String)>> = Mutex::new(Vec::new());

#[test]
fn disconnected_worker_releases_primary_and_background_jobs_without_success() {
    let (root, _ctx, mut app) = fixture("worker-disconnect");
    app.settings.set_flag("PlayCompletionSound", false);
    let (tx, rx) = mpsc::channel();
    let mut job = Job::new(rx, Arc::new(AtomicBool::new(false)), "archive".into());
    job.modeless_progress = true;
    tx.send(Event::Progress {
        path: root.join("left/a.txt"),
        files: 1,
        bytes: 8,
    })
    .unwrap();
    app.job = Some(job);
    let (peer_tx, peer_rx) = mpsc::channel();
    let mut peer = Job::new(peer_rx, Arc::new(AtomicBool::new(false)), "peer".into());
    peer.report = file_operation::JobReport::Transfer {
        verb: ("copy", "copy"),
        requested: 1,
        clipboard_sequence: None,
    };
    peer.reservation = Some(file_operation::TransferReservation::deleting(&[
        root.join("right/b.txt")
    ]));
    app.background_jobs.push(peer);
    app.poll_active_job_events();
    assert!(
        !app.job.as_ref().unwrap().finished,
        "an empty live channel is not a failed worker"
    );
    drop(peer_tx);
    app.poll_background_jobs();
    assert!(app.background_jobs.is_empty());
    assert!(!app.job.as_ref().unwrap().finished);
    assert!(!app.msgboxes.is_empty());
    app.msgboxes.clear();
    drop(tx);
    app.poll_active_job_events();
    let job = app.job.as_ref().unwrap();
    assert!(job.finished && job.fatal.is_some());
    assert_eq!((job.files, job.bytes), (1, 8));
    assert!(!app.native_jobs_busy());
    let reports = app.msgboxes.len();
    assert!(reports > 0);
    app.poll_active_job_events();
    assert_eq!(
        app.msgboxes.len(),
        reports,
        "failure must be reported only once"
    );

    app.msgboxes.clear();
    let (tx, rx) = mpsc::channel();
    app.job = Some(Job::new(
        rx,
        Arc::new(AtomicBool::new(false)),
        "normal".into(),
    ));
    tx.send(Event::Finished {
        cancelled: false,
        files: 1,
        bytes: 8,
    })
    .unwrap();
    drop(tx);
    app.poll_active_job_events();
    assert!(app.job.as_ref().unwrap().finished);
    assert!(app.job.as_ref().unwrap().fatal.is_none());
    assert!(app.msgboxes.is_empty());
    let (tx, rx) = mpsc::channel::<Event>();
    let mut modal = Job::new(rx, Arc::new(AtomicBool::new(false)), "search".into());
    modal.modal = Some(ModalProgress {
        stop: "Stop".into(),
        stopping: None,
        stopping_text: "Stopping".into(),
        kind: ModalKind::Search,
    });
    modal.progress = None;
    app.job = Some(modal);
    drop(tx);
    app.poll_active_job_events();
    assert!(
        app.job.is_none(),
        "failed modal worker must close the progress window"
    );
    assert!(!app.native_jobs_busy());
    assert_eq!(
        app.status,
        app.language_pack
            .text("NDR.OP_TRANSFER_OPERATION_FAILED", "Operation failed")
    );
    assert_eq!(app.msgboxes.len(), 1);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn progress_event_flood_is_processed_in_bounded_ui_frames_without_losing_control_events() {
    let (root, _ctx, mut app) = fixture("bounded-progress-ui");
    let (sender, receiver) = mpsc::channel();
    let job = Job::new(receiver, Arc::new(AtomicBool::new(false)), "copy".into());
    for i in 0..4096u64 {
        sender
            .send(Event::Progress {
                path: PathBuf::from(format!("file-{i}.bin")),
                bytes: i,
                files: i,
            })
            .unwrap();
        if i == 128 {
            sender
                .send(Event::Totals {
                    files: Some(4096),
                    bytes: Some(4096),
                })
                .unwrap();
        }
    }
    sender
        .send(Event::Fatal("ordered-control-marker".into()))
        .unwrap();
    app.job = Some(job);
    app.poll_active_job_events();
    assert_eq!(
        app.job.as_ref().unwrap().bytes,
        95,
        "one frame must not drain a flood of progress notifications"
    );
    assert!(app.job.as_ref().unwrap().fatal.is_none());
    for _ in 0..50 {
        app.poll_active_job_events();
    }
    let job = app.job.as_ref().unwrap();
    assert_eq!(job.bytes, 4095);
    assert_eq!(job.progress.as_ref().unwrap().total_files, Some(4096));
    assert_eq!(job.fatal.as_deref(), Some("ordered-control-marker"));
    drop(app);
    drop(sender);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn background_copy_polling_preserves_capacity_order_and_primary_job() {
    let (root, _ctx, mut app) = fixture("background-capacity");
    let (primary_sender, primary_rx) = mpsc::channel();
    app.job = Some(Job::new(
        primary_rx,
        Arc::new(AtomicBool::new(false)),
        "primary".into(),
    ));
    let mut senders = Vec::new();
    for index in 0..3u64 {
        let (sender, receiver) = mpsc::channel();
        let mut job = Job::new(
            receiver,
            Arc::new(AtomicBool::new(false)),
            format!("copy-{index}"),
        );
        job.serial = index + 1;
        app.background_jobs.push(job);
        senders.push(sender);
    }
    let capacity = app.background_jobs.capacity();
    let storage = app.background_jobs.as_ptr();
    for cycle in 0..100u64 {
        for (index, sender) in senders.iter().enumerate() {
            sender
                .send(Event::Progress {
                    path: PathBuf::from(format!("copy-{index}")),
                    bytes: cycle,
                    files: 0,
                })
                .unwrap();
        }
        app.poll_background_jobs();
        assert_eq!(app.background_jobs.capacity(), capacity);
        assert_eq!(
            app.background_jobs.as_ptr(),
            storage,
            "poll must reuse background-job storage rather than reallocating every frame"
        );
        assert_eq!(
            app.background_jobs
                .iter()
                .map(|job| job.serial)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(app.background_jobs.iter().all(|job| job.bytes == cycle));
        assert_eq!(app.job.as_ref().unwrap().title, "primary");
    }
    senders[1]
        .send(Event::Finished {
            cancelled: false,
            files: 0,
            bytes: 0,
        })
        .unwrap();
    app.poll_background_jobs();
    assert_eq!(
        app.background_jobs
            .iter()
            .map(|job| job.serial)
            .collect::<Vec<_>>(),
        vec![1, 3]
    );
    assert_eq!(app.job.as_ref().unwrap().title, "primary");
    drop(primary_sender);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn independent_copy_jobs_run_together_without_blocking_file_panes() {
    let (root, ctx, mut app) = fixture("parallel-copy");
    let src = root.join("left");
    let dst = root.join("right");
    fs::remove_file(dst.join("a.txt")).unwrap();
    app.local_transfer(
        vec![src.join("a.txt")],
        dst.clone(),
        false,
        super::file_operation::TransferKind::Paste,
    );
    app.local_transfer(
        vec![src.join("b.txt")],
        dst.clone(),
        false,
        super::file_operation::TransferKind::Paste,
    );
    assert_eq!(
        app.background_jobs.len(),
        1,
        "second copy must have an independent worker"
    );
    assert!(app.job.as_ref().is_some_and(|j| j.reservation.is_some()));
    assert!(
        !app.keyboard_blocked(&ctx),
        "transfer progress must not block other operations"
    );
    wait(&mut app, &ctx, |app| {
        app.job.as_ref().is_none_or(|job| job.finished)
            && app.background_jobs.is_empty()
            && app.panes.iter().all(|pane| !pane.loading)
    });
    assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"resumable payload");
    assert_eq!(fs::read(dst.join("b.txt")).unwrap(), b"bee");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn concurrent_transfer_refuses_overlapping_destination_but_accepts_distinct_files() {
    use super::file_operation::TransferReservation;
    let make = |sources: &[&str], destination: &str, move_files| {
        TransferReservation::from_operation(&Operation::Copy {
            sources: sources.iter().map(PathBuf::from).collect(),
            destination: PathBuf::from(destination),
            move_files,
        })
        .unwrap()
    };
    let a = make(&[r"C:\source\a.txt"], r"D:\target", false);
    let different = make(&[r"C:\source\b.txt"], r"D:\target", false);
    let same = make(&[r"E:\elsewhere\a.txt"], r"D:\target", false);
    let moving = make(&[r"C:\source\a.txt"], r"E:\dest", true);
    assert!(!a.overlaps(&different));
    assert!(a.overlaps(&same));
    assert!(a.overlaps(&moving));
    let reads_target = make(&[r"D:\target\a.txt"], r"E:\dest", false);
    let reads_same = make(&[r"C:\source\a.txt"], r"E:\other", false);
    assert!(a.overlaps(&reads_target) && reads_target.overlaps(&a));
    assert!(!a.overlaps(&reads_same), "two readers can share a source");

    let folder = make(&[r"C:\source\folder"], r"D:\target", false);
    let inside = make(&[r"E:\elsewhere\item.txt"], r"d:/TARGET/FOLDER/sub", false);
    let adjacent = make(
        &[r"E:\elsewhere\item.txt"],
        r"D:\target\folder-other",
        false,
    );
    assert!(folder.overlaps(&inside) && inside.overlaps(&folder));
    assert!(!folder.overlaps(&adjacent));
    let alias_a = TransferReservation::from_operation(&Operation::Copy {
        sources: vec![PathBuf::from(r"C:\a\file.txt")],
        destination: PathBuf::from(r"\\wsl$\Ubuntu\tmp"),
        move_files: false,
    })
    .unwrap();
    let alias_b = TransferReservation::from_operation(&Operation::Copy {
        sources: vec![PathBuf::from(r"D:\b\file.txt")],
        destination: PathBuf::from(r"\\wsl.localhost\ubuntu\tmp"),
        move_files: false,
    })
    .unwrap();
    assert!(alias_a.overlaps(&alias_b));
}

#[test]
fn apply_to_all_skip_reports_every_conflict_to_the_ui() {
    let (root, ctx, mut app) = fixture("skip-batch");
    let src = root.join("left");
    let dst = root.join("right");
    fs::write(dst.join("b.txt"), b"keep").unwrap();
    app.local_transfer(
        vec![src.join("a.txt"), src.join("b.txt")],
        dst.clone(),
        false,
        super::file_operation::TransferKind::Paste,
    );
    wait(&mut app, &ctx, |app| conflict(app).is_some());
    app.answer_dialog(
        DialogResult::FileConflict(Some((ConflictChoice::Skip, true))),
        &ctx,
    );
    wait(&mut app, &ctx, finished);
    assert_eq!(app.job.as_ref().unwrap().skipped, 2);
    assert_eq!(fs::read(dst.join("b.txt")).unwrap(), b"keep");
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch7681_conflict_snapshot_remains_private_and_does_not_reopen_paths() {
    let (root, _ctx, _app) = fixture("conflict-snapshot");
    let local = root.join("left/a.txt");
    fs::write(&local, b"abc").unwrap();
    let a = fsops::ConflictSnapshot {
        source: fsops::ConflictSide::virtual_item(false, Some(100), None),
        destination: fsops::ConflictSide::read(&local),
        remote: true,
    };
    let b = fsops::ConflictSnapshot {
        source: fsops::ConflictSide::virtual_item(true, None, None),
        destination: fsops::ConflictSide::read(&local),
        remote: false,
    };
    fs::remove_file(&local).unwrap();
    let shown = Path::new("/same/name");
    let first = super::file_operation::ConflictForm::from_snapshot(shown, &local, true, a);
    let second = super::file_operation::ConflictForm::from_snapshot(shown, &local, true, b);
    assert_eq!(
        (
            first.source_size,
            first.destination_size,
            first.can_resume(),
            first.remote
        ),
        (Some(100), Some(3), true, true)
    );
    assert!(second.source_dir && !second.can_resume() && !second.remote);
    drop(_app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn apply_to_all_choice_is_private_to_each_concurrent_copy() {
    let (root, _ctx, mut app) = fixture("isolated-conflicts");
    let (_sender_one, receiver_one) = mpsc::channel();
    let (_sender_two, receiver_two) = mpsc::channel();
    let mut first = Job::new(
        receiver_one,
        Arc::new(AtomicBool::new(false)),
        "first".into(),
    );
    first.serial = 100;
    first.conflict_policy = Some(ConflictChoice::Overwrite);
    let mut second = Job::new(
        receiver_two,
        Arc::new(AtomicBool::new(false)),
        "second".into(),
    );
    second.serial = 101;
    app.background_jobs.push(first);
    app.job = Some(second);
    let (reply, response) = mpsc::channel();
    app.ask_file_conflict(
        root.join("left/a.txt"),
        root.join("right/a.txt"),
        false,
        reply,
    );
    assert_eq!(
        app.original_dialogs.len(),
        1,
        "first job's overwrite-all must not automatically decide another job's conflict"
    );
    assert!(response.try_recv().is_err());
    assert!(app.job.as_ref().unwrap().conflict_policy.is_none());
    drop(app);
    std::fs::remove_dir_all(root).unwrap();
}

/// Fake external copy program: records (program, arguments, list file content) and exits with 0.
fn fake_runner(program: &Path, args: &[String], _: &Path) -> Result<i32, String> {
    let list = args
        .iter()
        .find_map(|a| {
            let path = a.strip_prefix('*').unwrap_or(a);
            (path.ends_with(".txt") || path.ends_with(".lst"))
                .then(|| fs::read(path).ok())
                .flatten()
        })
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    EXTERNAL
        .lock()
        .unwrap()
        .push((program.to_string_lossy().into_owned(), args.to_vec(), list));
    Ok(0)
}

fn fixture(label: &str) -> (PathBuf, egui::Context, App) {
    let root = super::test_support::owned_root("fileop", label);
    let (left, right) = (root.join("left"), root.join("right"));
    fs::create_dir_all(left.join("folder")).unwrap();
    fs::create_dir_all(right.join("folder")).unwrap();
    fs::write(left.join("folder").join("x.txt"), b"x").unwrap();
    fs::write(left.join("a.txt"), b"resumable payload").unwrap();
    fs::write(right.join("a.txt"), b"resumable").unwrap();
    fs::write(left.join("b.txt"), b"bee").unwrap();
    fs::write(left.join("locked.txt"), b"locked").unwrap();
    let ctx = egui::Context::default();
    let options = Options {
        profile: Some(root.join("profile")),
        left: Some(left),
        right: Some(right),
        language: Some("ko".into()),
        ..Default::default()
    };
    let mut app = App::from_context(&ctx, options);
    app.clipboard_writer = |_| Ok(());
    app.shell_runner = |_, _, _| Ok(());
    app.program_runner = fake_runner;
    wait(&mut app, &ctx, |app| app.panes.iter().all(|p| !p.loading));
    (root, ctx, app)
}
fn wait(app: &mut App, ctx: &egui::Context, done: impl Fn(&App) -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done(app) {
        assert!(
            Instant::now() < end,
            "timeout: status={:?} job={:?} dialogs={} boxes={:?}",
            app.status,
            app.job
                .as_ref()
                .map(|j| (&j.title, j.finished, &j.errors, &j.fatal)),
            app.original_dialogs.len(),
            app.msgboxes
                .iter()
                .map(|m| m.text.clone())
                .collect::<Vec<_>>()
        );
        app.poll(ctx);
        thread::sleep(Duration::from_millis(5));
    }
}
fn finished(app: &App) -> bool {
    app.job.as_ref().is_none_or(|j| j.finished) && app.panes.iter().all(|p| !p.loading)
}

#[test]
fn operation_completion_keeps_an_inflight_navigation_and_refreshes_idle_panes() {
    let (root, ctx, mut app) = fixture("operation-refresh-navigation");
    app.settings.set_flag("ShowCompletionToast", false);
    app.active = 0;
    app.shortcut_routing = true;
    app.defer_test_new_tab(0, root.join("left/folder"));

    let (_tx, rx) = mpsc::channel();
    let mut job = Job::new(rx, Arc::new(AtomicBool::new(false)), "copy".into());
    job.finished = true;
    job.custom_status = true;
    app.job = Some(job);

    app.defer_test_new_tab(1, root.join("right/folder"));
    let generations = app.panes.each_ref().map(|pane| pane.generation);
    assert!(
        app.panes
            .iter()
            .all(|pane| pane.loading && pane.pending_local_navigation.is_some())
    );
    app.report_job(false);
    assert!(
        app.panes
            .iter()
            .all(|pane| pane.pending_local_navigation.is_some()),
        "report_job must preserve both pending navigations"
    );
    assert_eq!(
        app.panes.each_ref().map(|pane| pane.generation),
        generations
    );
    wait(&mut app, &ctx, |app| {
        app.panes.iter().all(|pane| !pane.loading)
    });
    assert_eq!(app.panes[0].path, root.join("left/folder"));
    assert_eq!(app.panes[1].path, root.join("right/folder"));

    let right_generation = app.panes[1].generation;
    app.report_job(false);
    assert_ne!(
        app.panes[1].generation, right_generation,
        "an idle pane still refreshes"
    );

    app.defer_test_new_tab(0, root.join("left"));
    app.defer_test_new_tab(1, root.join("right"));
    let generations = app.panes.each_ref().map(|pane| pane.generation);
    app.external_copy_done(Ok(()), None, None);
    assert!(
        app.panes
            .iter()
            .all(|pane| pane.pending_local_navigation.is_some()),
        "external completion must preserve both pending navigations"
    );
    assert_eq!(
        app.panes.each_ref().map(|pane| pane.generation),
        generations
    );
    wait(&mut app, &ctx, |app| {
        app.panes.iter().all(|pane| !pane.loading)
    });
    assert_eq!(app.panes[0].path, root.join("left"));
    assert_eq!(app.panes[1].path, root.join("right"));

    let right_generation = app.panes[1].generation;
    app.external_copy_done(Ok(()), None, None);
    assert_ne!(
        app.panes[1].generation, right_generation,
        "external completion refreshes an idle pane"
    );

    app.defer_test_new_tab(0, root.join("left"));
    let request = app.panes[0].pending_local_navigation.take().unwrap();
    app.panes[0].generation = app.panes[0].generation.wrapping_add(1);
    let auth_generation = app.panes[0].generation;
    app.panes[0].loading = false;
    app.navigation_auth_pending
        .push((0, auth_generation, request));
    app.report_job(false);
    assert!(
        app.navigation_auth_pending
            .iter()
            .any(|(pane, generation, _)| *pane == 0 && *generation == auth_generation),
        "an auth-pending navigation is not refreshed away"
    );
    assert_eq!(app.panes[0].generation, auth_generation);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn same_folder_transfer_clears_marks_in_the_explicit_source_pane() {
    let (root, ctx, mut app) = fixture("same-folder-source-marks");
    let shared = root.join("left");
    app.navigate(1, shared.clone(), true);
    wait(&mut app, &ctx, |app| {
        app.panes.iter().all(|pane| !pane.loading)
    });
    assert_eq!(app.panes[0].path, shared);
    assert_eq!(app.panes[1].path, shared);

    let row = |pane: &Pane, name: &str| {
        pane.entries
            .iter()
            .position(|entry| entry.name == name)
            .unwrap()
    };
    let source_a = row(&app.panes[0], "a.txt");
    let source_b = row(&app.panes[0], "b.txt");
    let target_folder = row(&app.panes[1], "folder");
    app.panes[0].selected = [source_a, source_b].into_iter().collect();
    app.panes[1].selected = [target_folder].into_iter().collect();
    let destination = root.join("target");
    fs::create_dir_all(&destination).unwrap();
    app.active = 1;
    let sources = app.panes[0].targets();
    app.transfer_from(
        0,
        sources,
        destination,
        false,
        super::file_operation::TransferKind::OtherPane,
    );
    assert!(
        app.panes[0].selected.is_empty(),
        "the explicit non-active source pane loses its marks"
    );
    assert_eq!(
        app.panes[1].selected.len(),
        1,
        "the active destination pane keeps its marks"
    );
    wait(&mut app, &ctx, finished);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

fn select(app: &mut App, names: &[&str]) {
    assert!(
        app.panes.iter().all(|p| !p.loading),
        "select after the listing"
    );
    let pane = &mut app.panes[0];
    pane.selected = names
        .iter()
        .map(|n| pane.entries.iter().position(|e| e.name == *n).unwrap())
        .collect();
}
fn conflict(app: &App) -> Option<&super::file_operation::ConflictForm> {
    app.original_dialogs.last().and_then(|d| match &d.kind {
        DialogKind::FileConflict(form) => Some(form.as_ref()),
        _ => None,
    })
}
fn copy_to_other(app: &mut App, ctx: &egui::Context, names: &[&str]) {
    select(app, names);
    let active = app.active;
    app.copy_to_other(active, false, ctx);
    app.answer_message_box(IDYES, ctx);
}
fn draw(app: &mut App, ctx: &egui::Context) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 850.0),
        )),
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| {
        app.file_progress_ui(ctx);
        app.original_dialog_ui(ctx);
        app.msgbox_ui(ctx);
    });
}
fn draw_with(app: &mut App, ctx: &egui::Context, events: Vec<egui::Event>) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 850.0),
        )),
        events,
        ..Default::default()
    };
    let _ = ctx.run(raw, |ctx| {
        app.file_progress_ui(ctx);
        app.original_dialog_ui(ctx);
        app.msgbox_ui(ctx);
    });
}
fn press(key: egui::Key, modifiers: egui::Modifiers) -> Vec<egui::Event> {
    vec![
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        },
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers,
        },
    ]
}

#[test]
fn copy_name_collision_layer_resets_input_and_preserves_existing_items() {
    for (label, same_folder, directory, screen) in [
        ("copy-retry-other", false, false, egui::vec2(1400.0, 850.0)),
        ("copy-retry-same", true, false, egui::vec2(320.0, 250.0)),
        (
            "copy-retry-other-dir",
            false,
            true,
            egui::vec2(320.0, 250.0),
        ),
        ("copy-retry-same-dir", true, true, egui::vec2(1400.0, 850.0)),
    ] {
        let (root, ctx, mut app) = fixture(label);
        let left = root.join("left");
        let destination = if same_folder {
            left.clone()
        } else {
            root.join("right")
        };
        let (original, occupied, available) = if directory {
            ("folder", "occupied-dir", "retry-dir")
        } else {
            ("a.txt", "occupied.txt", "retry.txt")
        };
        if directory {
            fs::create_dir(destination.join(occupied)).unwrap();
            fs::write(destination.join(occupied).join("keep.txt"), b"keep").unwrap();
        } else {
            fs::write(destination.join(occupied), b"keep").unwrap();
        }
        let initial_names = fs::read_dir(&destination)
            .unwrap()
            .map(|item| item.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        app.settings.set_flag("ShowCompletionToast", false);
        app.local_transfer_native(
            vec![left.join(original)],
            destination.clone(),
            false,
            super::file_operation::TransferKind::Folder,
            None,
        );
        wait(&mut app, &ctx, |app| conflict(app).is_some());
        app.answer_dialog(
            DialogResult::FileConflict(Some((ConflictChoice::Rename, false))),
            &ctx,
        );
        let renaming = |app: &App| {
            app.original_dialogs
                .last()
                .is_some_and(|dialog| matches!(dialog.kind, DialogKind::Prompt { .. }))
        };
        wait(&mut app, &ctx, renaming);
        let mut time = 0.0;
        let mut frame = |app: &mut App, events| {
            time += 0.08;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    app.file_progress_ui(ctx);
                    app.original_dialog_ui(ctx);
                    app.msgbox_ui(ctx);
                    app.completion_toasts_ui(ctx);
                },
            );
        };
        for _ in 0..3 {
            frame(&mut app, vec![]);
        }
        // Reusing the original name is also a collision, even for an
        // ordinary same-directory copy of the source itself.
        frame(&mut app, press(egui::Key::Enter, egui::Modifiers::NONE));
        wait(&mut app, &ctx, renaming);
        assert!(app.msgboxes.is_empty());
        assert!(matches!(&app.original_dialogs.last().unwrap().kind,
            DialogKind::Prompt { value, .. } if value == original));
        assert_eq!(
            app.completion_toasts.entries.last().unwrap().kind,
            super::completion_toast::NoticeKind::Error
        );
        frame(&mut app, vec![]);
        assert!(ctx.memory(|m| m.focused()).is_some());
        // No click or focus command is needed to replace the selected name.
        frame(&mut app, vec![egui::Event::Text(occupied.into())]);
        assert!(matches!(&app.original_dialogs.last().unwrap().kind,
            DialogKind::Prompt { value, .. } if value == occupied));
        frame(&mut app, press(egui::Key::Enter, egui::Modifiers::NONE));
        wait(&mut app, &ctx, renaming);
        assert!(app.msgboxes.is_empty());
        assert!(matches!(&app.original_dialogs.last().unwrap().kind,
            DialogKind::Prompt { value, .. } if value == original));
        assert!(
            app.completion_toasts
                .entries
                .last()
                .unwrap()
                .detail
                .contains(occupied)
        );
        assert_eq!(
            fs::read_dir(&destination)
                .unwrap()
                .map(|item| item.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>(),
            initial_names
        );
        frame(&mut app, vec![]);
        assert!(
            !app.completion_toasts.entries.is_empty(),
            "required layer remains visible"
        );
        frame(&mut app, vec![egui::Event::Text(available.into())]);
        assert!(matches!(&app.original_dialogs.last().unwrap().kind,
            DialogKind::Prompt { value, .. } if value == available));
        frame(&mut app, press(egui::Key::Enter, egui::Modifiers::NONE));
        wait(&mut app, &ctx, finished);
        assert!(app.original_dialogs.is_empty() && app.msgboxes.is_empty());
        if directory {
            assert_eq!(
                fs::read(destination.join(available).join("x.txt")).unwrap(),
                b"x"
            );
            assert_eq!(
                fs::read(destination.join(occupied).join("keep.txt")).unwrap(),
                b"keep"
            );
            assert_eq!(fs::read(left.join(original).join("x.txt")).unwrap(), b"x");
        } else {
            assert_eq!(
                fs::read(destination.join(available)).unwrap(),
                b"resumable payload"
            );
            assert_eq!(fs::read(destination.join(occupied)).unwrap(), b"keep");
            assert_eq!(fs::read(left.join(original)).unwrap(), b"resumable payload");
            if !same_folder {
                assert_eq!(fs::read(destination.join(original)).unwrap(), b"resumable");
            }
        }
        let mut expected = initial_names;
        expected.insert(available.into());
        assert_eq!(
            fs::read_dir(&destination)
                .unwrap()
                .map(|item| item.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>(),
            expected
        );
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn copy_name_collision_cancel_skips_only_the_conflicted_item() {
    let (root, ctx, mut app) = fixture("copy-retry-cancel");
    let left = root.join("left");
    let right = root.join("right");
    copy_to_other(&mut app, &ctx, &["a.txt", "b.txt"]);
    wait(&mut app, &ctx, |app| conflict(app).is_some());
    app.answer_dialog(
        DialogResult::FileConflict(Some((ConflictChoice::Rename, false))),
        &ctx,
    );
    let renaming = |app: &App| {
        app.original_dialogs
            .last()
            .is_some_and(|dialog| matches!(dialog.kind, DialogKind::Prompt { .. }))
    };
    wait(&mut app, &ctx, renaming);
    app.answer_dialog(DialogResult::Text(Some("a.txt".into())), &ctx);
    wait(&mut app, &ctx, renaming);
    assert!(app.msgboxes.is_empty());
    app.answer_dialog(DialogResult::Text(None), &ctx);
    wait(&mut app, &ctx, finished);
    assert!(app.original_dialogs.is_empty() && app.msgboxes.is_empty());
    assert_eq!(fs::read(left.join("a.txt")).unwrap(), b"resumable payload");
    assert_eq!(fs::read(right.join("a.txt")).unwrap(), b"resumable");
    assert_eq!(fs::read(right.join("b.txt")).unwrap(), b"bee");
    assert_eq!(fs::read_dir(&right).unwrap().count(), 3);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

/// VCL CM_DIALOGCHAR: TfFileExists "덮어쓰기(&W)" is pressed by W alone and "건너뛰기(&S)" also by Alt+S.
#[test]
fn file_exists_buttons_answer_their_access_keys() {
    let (root, ctx, mut app) = fixture("accesskeys");
    let right = root.join("right");
    fs::write(right.join("b.txt"), b"old").unwrap();
    copy_to_other(&mut app, &ctx, &["b.txt"]);
    wait(&mut app, &ctx, |app| conflict(app).is_some());
    draw(&mut app, &ctx);
    draw_with(&mut app, &ctx, press(egui::Key::W, egui::Modifiers::NONE));
    wait(&mut app, &ctx, finished);
    assert_eq!(
        fs::read(right.join("b.txt")).unwrap(),
        b"bee",
        "W = Overwrite"
    );
    fs::write(right.join("b.txt"), b"old").unwrap();
    copy_to_other(&mut app, &ctx, &["b.txt"]);
    wait(&mut app, &ctx, |app| conflict(app).is_some());
    draw(&mut app, &ctx);
    draw_with(&mut app, &ctx, press(egui::Key::S, egui::Modifiers::ALT));
    wait(&mut app, &ctx, finished);
    assert_eq!(
        fs::read(right.join("b.txt")).unwrap(),
        b"old",
        "Alt+S = Skip"
    );
    fs::remove_dir_all(root).unwrap();
}

/// Original windows move by dragging the title bar: in-window dialogs and message boxes also move by the dragged amount.
#[test]
fn in_app_windows_move_by_their_title_bar() {
    let (root, ctx, mut app) = fixture("dragtitle");
    app.system_box("Title", "Text", ndr::msgbox::MB_OK, |_, _, _| {});
    // Egui centers a new modal using its measured size on the next frame.
    // Measure the actual settled origin, not its provisional first-frame origin.
    for _ in 0..4 {
        draw(&mut app, &ctx);
    }
    draw(&mut app, &ctx);
    let before = app.msgboxes[0].layout.as_ref().unwrap().origin;
    // The title bar is right above the body (origin).
    let grab = before + egui::vec2(40.0, -12.0);
    let moved = grab + egui::vec2(-150.0, 90.0);
    let pointer = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    draw_with(
        &mut app,
        &ctx,
        vec![egui::Event::PointerMoved(grab), pointer(grab, true)],
    );
    draw_with(
        &mut app,
        &ctx,
        vec![egui::Event::PointerMoved(grab + egui::vec2(-50.0, 30.0))],
    );
    draw_with(&mut app, &ctx, vec![egui::Event::PointerMoved(moved)]);
    draw_with(&mut app, &ctx, vec![pointer(moved, false)]);
    draw(&mut app, &ctx);
    let after = app.msgboxes[0].layout.as_ref().unwrap().origin;
    assert!(
        (after - before - egui::vec2(-150.0, 90.0)).length() < 2.0,
        "moved by the drag: {before:?} -> {after:?}"
    );
    assert_eq!(app.msgboxes.len(), 1, "dragging does not close the box");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn parallel_progress_keeps_original_center_and_drags_independently() {
    let (root, ctx, mut app) = fixture("parallel-progress-drag");
    let (sender, receiver) = mpsc::channel();
    let mut job = Job::new(receiver, Arc::new(AtomicBool::new(false)), "copy".into());
    job.serial = 773;
    job.reservation =
        super::file_operation::TransferReservation::from_operation(&Operation::Copy {
            sources: vec![root.join("left/a.txt")],
            destination: root.join("right"),
            move_files: false,
        });
    job.progress = Some(super::file_operation::ProgressInfo {
        from: Some(root.join("left").to_string_lossy().into_owned()),
        to: Some(root.join("right").to_string_lossy().into_owned()),
        total_files: Some(1),
        total_bytes: Some(17),
        prefer_bytes: true,
        caption: None,
    });
    app.job = Some(job);
    let id = egui::Id::new(("ndr-transfer-progress", 773u64));
    let run = |app: &mut App, events| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 850.0),
            )),
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| app.concurrent_transfers_ui(ctx));
    };
    run(&mut app, vec![]);
    run(&mut app, vec![]);
    let before = ctx
        .memory(|memory| memory.area_rect(id))
        .expect("progress popup area");
    assert!(
        (before.center() - egui::pos2(700.0, 425.0)).length() < 4.0,
        "same initial centered location as the legacy progress dialog: {before:?}"
    );
    let grab = before.min + egui::vec2(48.0, 18.0);
    let drag = egui::vec2(-90.0, 65.0);
    let pointer = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    run(
        &mut app,
        vec![egui::Event::PointerMoved(grab), pointer(grab, true)],
    );
    run(&mut app, vec![egui::Event::PointerMoved(grab + drag * 0.5)]);
    run(&mut app, vec![egui::Event::PointerMoved(grab + drag)]);
    run(&mut app, vec![pointer(grab + drag, false)]);
    run(&mut app, vec![]);
    let after = ctx.memory(|memory| memory.area_rect(id)).unwrap();
    assert!(
        (after.min - before.min - drag).length() < 5.0,
        "progress title drag should move its own window: {before:?} -> {after:?}"
    );
    assert!(!app.job.as_ref().unwrap().cancel.load(Ordering::Relaxed));
    drop(sender);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_progress_leaves_main_window_interactive_and_cancels_explicitly() {
    let (root, ctx, mut app) = fixture("modeless-archive-progress");
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut job = Job::new(rx, cancel.clone(), "Compress".into());
    job.serial = 912;
    job.modeless_progress = true;
    app.job = Some(job);
    let id = egui::Id::new(("ndr-archive-progress", 912u64));
    let button = egui::Id::new("owned-main-input");
    let label = super::favorites_dialog::access_key(
        &app.language_pack
            .text("formProgress.Caption.btnCancel", "&Cancel"),
    )
    .0;
    fn text_center(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            egui::Shape::Text(t) if t.galley.text() == label => {
                Some(t.visual_bounding_rect().center())
            }
            egui::Shape::Vec(shapes) => shapes.iter().find_map(|s| text_center(s, label)),
            _ => None,
        }
    }
    let mut clicks = 0;
    let mut rect = egui::Rect::NOTHING;
    let mut run = |app: &mut App, events: Vec<egui::Event>| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 850.0),
            )),
            events,
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let response = ui.interact(
                    egui::Rect::from_min_size(egui::pos2(30.0, 80.0), egui::vec2(120.0, 35.0)),
                    button,
                    egui::Sense::click(),
                );
                rect = response.rect;
                clicks += usize::from(response.clicked());
            });
            app.file_progress_ui(ctx);
            app.original_dialog_ui(ctx);
            app.msgbox_ui(ctx);
        });
        output
            .shapes
            .iter()
            .find_map(|s| text_center(&s.shape, &label))
    };
    run(&mut app, vec![]);
    run(&mut app, vec![]);
    assert!(!app.modal_keyboard_blocked());
    assert!(app.native_jobs_busy());
    assert!(!app.mutation_paths_available(&[root.join("left/a.txt")]));
    assert!(!app.start_task("blocked".into(), |_, _| panic!("must not start")));
    let click = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    let main = egui::pos2(70.0, 95.0);
    run(
        &mut app,
        vec![egui::Event::PointerMoved(main), click(main, true)],
    );
    run(&mut app, vec![click(main, false)]);
    run(&mut app, press(egui::Key::Escape, egui::Modifiers::NONE));
    assert!(
        !cancel.load(Ordering::Relaxed),
        "Escape in main window must not cancel archive"
    );
    // A real modal prompt retains focus and must not cancel the worker.
    app.system_box(
        "Conflict",
        "Choose an answer",
        ndr::msgbox::MB_OK,
        |_, _, _| {},
    );
    assert!(app.modal_keyboard_blocked());
    run(&mut app, vec![]);
    assert!(!cancel.load(Ordering::Relaxed));
    app.answer_message_box(ndr::msgbox::IDOK, &ctx);
    run(&mut app, vec![]);
    let cancel_pos = run(&mut app, vec![]).expect("visible Cancel label");
    assert!(!app.modal_keyboard_blocked());
    let progress = ctx.memory(|m| m.area_rect(id)).unwrap();
    assert!(progress.contains(cancel_pos), "{progress:?} {cancel_pos:?}");
    run(
        &mut app,
        vec![
            egui::Event::PointerMoved(cancel_pos),
            click(cancel_pos, true),
        ],
    );
    run(&mut app, vec![click(cancel_pos, false)]);
    assert!(
        cancel.load(Ordering::Relaxed),
        "the visible Cancel button must stop the worker"
    );
    drop(run);
    assert_eq!(
        clicks, 1,
        "main window receives clicks outside archive progress"
    );
    assert!(rect.contains(main));
    tx.send(Event::Finished {
        cancelled: true,
        files: 0,
        bytes: 0,
    })
    .unwrap();
    app.poll_active_job_events();
    assert!(app.job.as_ref().unwrap().finished);
    assert!(!app.modal_keyboard_blocked());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

/// Original 0x412308 lTo = folder of the current destination file: the real destination reported by the file job (name changed by a conflict) first, otherwise computed from the relative path.
#[test]
fn progress_target_line_uses_the_reported_destination_like_the_original() {
    use super::file_operation::progress_target_line;
    let target = (
        PathBuf::from("C:\\src\\sub\\a.txt"),
        PathBuf::from("D:\\dst\\renamed\\a (2).txt"),
    );
    assert_eq!(
        progress_target_line(
            Some("C:\\src"),
            Some("D:\\dst"),
            "C:\\src\\sub\\a.txt",
            Some(&target)
        )
        .as_deref(),
        Some("D:\\dst\\renamed")
    );
    assert_eq!(
        progress_target_line(
            Some("C:\\src"),
            Some("D:\\dst"),
            "C:\\src\\sub\\b.txt",
            Some(&target)
        )
        .as_deref(),
        Some("D:\\dst\\sub"),
        "another file: relative rule"
    );
    assert_eq!(
        progress_target_line(Some("C:\\src"), Some("D:\\dst"), "C:\\src\\b.txt", None).as_deref(),
        Some("D:\\dst")
    );
    assert_eq!(
        progress_target_line(None, Some("D:\\dst"), "x", None).as_deref(),
        Some("D:\\dst")
    );
    // fsops: when the destination has the same name and it becomes "name (2)", it reports that destination.
    let root = std::env::temp_dir().join(format!("ndr-progress-target-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("dst")).unwrap();
    fs::write(root.join("src").join("a.txt"), b"new").unwrap();
    fs::write(root.join("dst").join("a.txt"), b"old").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let operation = ndr::fsops::Operation::Copy {
        sources: vec![root.join("src").join("a.txt")],
        destination: root.join("dst"),
        move_files: false,
    };
    let worker = std::thread::spawn(move || ndr::fsops::run(operation, tx, cancel));
    let mut reported = None;
    for event in rx {
        match event {
            ndr::fsops::Event::Conflict { reply, .. } => {
                reply.send(ndr::fsops::ConflictChoice::Rename).unwrap()
            }
            ndr::fsops::Event::Target {
                source,
                destination,
            } => reported = Some((source, destination)),
            _ => {}
        }
    }
    worker.join().unwrap();
    let (source, destination) = reported.expect("a Target event");
    assert_eq!(source, root.join("src").join("a.txt"));
    assert!(
        destination.parent() == Some(&root.join("dst"))
            && destination != root.join("dst").join("a.txt")
            && destination.is_file(),
        "{destination:?}"
    );
    fs::remove_dir_all(root).unwrap();
}

/// Original epPathEllipsis (TfProgress lFrom/lTo, TfFileExists lOrgDir/lNewDir): on overflow keep the last "\name" and shorten the front to "...".
#[test]
fn path_ellipsis_keeps_the_last_name_like_the_original() {
    let ctx = egui::Context::default();
    let mut shown = Vec::new();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let font = egui::FontId::proportional(13.0);
            shown.push(super::original_dialogs::path_ellipsis(ui, "C:\\short", 353.0, &font));
            shown.push(super::original_dialogs::path_ellipsis(ui, "C:\\a very long folder name\\another long folder name\\yet another folder\\document.txt", 160.0, &font));
        });
    });
    assert_eq!(shown[0], "C:\\short");
    assert!(
        shown[1].starts_with("C:") && shown[1].ends_with("...\\document.txt"),
        "{}",
        shown[1]
    );
}

#[test]
fn batch3441_path_ellipsis_unicode_unc_and_remote_widths() {
    let ctx = egui::Context::default();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let font = egui::FontId::proportional(13.0);
            let long = format!(r"\\server\share\{}\document.txt", "日本語한글".repeat(600));
            let remote = format!("/home/user/{}/document.txt", "long".repeat(1000));
            for path in [long.as_str(), remote.as_str(), "single-long-filename.txt"] {
                for width in [0.0, 2.0, 8.0, 30.0, 160.0, 300.0] {
                    let shown = super::original_dialogs::path_ellipsis(ui, path, width, &font);
                    let measured = ui.fonts_mut(|f| {
                        f.layout_no_wrap(shown.clone(), font.clone(), egui::Color32::WHITE)
                            .size()
                            .x
                    });
                    assert!(measured <= width + 0.01, "{shown:?} {measured}>{width}");
                    if width >= 160.0 && path.ends_with("/document.txt") {
                        assert!(shown.ends_with("/document.txt"));
                    }
                    if width >= 160.0 && path.ends_with(r"\document.txt") {
                        assert!(shown.ends_with(r"\document.txt"));
                    }
                }
            }
        });
    });
}

/// Original FUN_00422068/FUN_00422314: "<b>1,234,567</b> bytes ( long date, time )", the newer side in <c0000FF> (red).
#[test]
fn conflict_file_info_follows_the_original_tffileexists() {
    use super::file_operation::conflict_file_info;
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let (date, clock) = ndr::listing::long_date_and_time(time);
    assert!(!date.is_empty() && !clock.is_empty());
    assert_eq!(
        conflict_file_info(
            Some(1_234_567),
            Some(time),
            false,
            &compat::Language::default()
        ),
        format!("<b>1,234,567</b> bytes ( {date}, {clock} )")
    );
    assert_eq!(
        conflict_file_info(Some(5), Some(time), true, &compat::Language::default()),
        format!("<c0000FF><b>5</b> bytes ( {date}, {clock} )</c>")
    );
    assert_eq!(
        conflict_file_info(Some(5), None, false, &compat::Language::default()),
        "<b>5</b> bytes"
    );
    assert_eq!(
        ndr::markup::plain_text(&conflict_file_info(
            Some(5),
            None,
            true,
            &compat::Language::default()
        )),
        "5 bytes"
    );
}

/// TfFileExists button rules of original FUN_004116dc and FUN_00422870, and the DFM positions.
#[test]
fn conflict_buttons_follow_the_original_tffileexists() {
    use super::file_operation::{
        ConflictButton as B, ConflictForm, conflict_buttons, is_sub_folder,
    };
    let form =
        |source: &str, destination: &str, source_dir: bool, destination_dir: bool| ConflictForm {
            source: source.into(),
            destination: destination.into(),
            source_dir,
            destination_dir,
            source_size: (!source_dir).then_some(10),
            destination_size: (!destination_dir).then_some(20),
            source_modified: None,
            destination_modified: None,
            allow_resume: false,
            remote: false,
            apply_all: false,
            icons: [None, None],
            textures: [None, None],
        };
    // Original FTP queue (FUN_00467764): btnOverNewer shown and btnReplace hidden even when the source is a folder (remote file vs local folder).
    let mut remote = form("/srv/d", "c:\\b\\d", true, false);
    remote.remote = true;
    assert_eq!(
        conflict_buttons(&remote),
        [
            (B::Overwrite, true),
            (B::Skip, true),
            (B::OverwriteNewer, true),
            (B::Rename, true),
            (B::Cancel, true)
        ]
    );
    // File: overwrite, skip, overwrite newer, rename, cancel (no replace folder), all enabled.
    assert_eq!(
        conflict_buttons(&form("c:\\a\\x.txt", "c:\\b\\x.txt", false, false)),
        [
            (B::Overwrite, true),
            (B::Skip, true),
            (B::OverwriteNewer, true),
            (B::Rename, true),
            (B::Cancel, true)
        ]
    );
    // New item is a folder: replace folder instead of overwrite newer at the same position (118).
    assert_eq!(
        conflict_buttons(&form("c:\\a\\d", "c:\\b\\d", true, true)),
        [
            (B::Overwrite, true),
            (B::Skip, true),
            (B::ReplaceFolder, true),
            (B::Rename, true),
            (B::Cancel, true)
        ]
    );
    assert_eq!(B::ReplaceFolder.top(), B::OverwriteNewer.top());
    // Same path: overwrite, overwrite newer and replace folder are disabled (not hidden).
    assert_eq!(
        conflict_buttons(&form("C:\\a\\x.txt", "c:\\A\\X.TXT", false, false)),
        [
            (B::Overwrite, false),
            (B::Skip, true),
            (B::OverwriteNewer, false),
            (B::Rename, true),
            (B::Cancel, true)
        ]
    );
    // Enter presses the focused (first enabled) button: overwrite for a plain file, skip when overwriting the same path is impossible.
    let ctx = egui::Context::default();
    super::set_app_fonts(&ctx, None, false, 1.0, "en");
    let _ = ctx.run(egui::RawInput::default(), |_| {});
    let language = ndr::compat::Language::default();
    for (mut conflict, expected) in [
        (
            form("c:\\a\\x.txt", "c:\\b\\x.txt", false, false),
            ndr::fsops::ConflictChoice::Overwrite,
        ),
        (
            form("C:\\a\\x.txt", "c:\\A\\X.TXT", false, false),
            ndr::fsops::ConflictChoice::Skip,
        ),
    ] {
        let mut chosen = None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                chosen =
                    super::file_operation::conflict_ui(ui, &mut conflict, &language, true, true)
            });
        });
        assert_eq!(chosen, Some(expected));
    }
    // New item inside the existing folder disables only replace folder; the existing inside the new folder disables replace folder and overwrite.
    assert_eq!(
        conflict_buttons(&form("c:\\d\\d", "c:\\d", true, true)),
        [
            (B::Overwrite, true),
            (B::Skip, true),
            (B::ReplaceFolder, false),
            (B::Rename, true),
            (B::Cancel, true)
        ]
    );
    assert_eq!(
        conflict_buttons(&form("c:\\d", "c:\\d\\d", true, true)),
        [
            (B::Overwrite, false),
            (B::Skip, true),
            (B::ReplaceFolder, false),
            (B::Rename, true),
            (B::Cancel, true)
        ]
    );
    assert!(is_sub_folder(
        std::path::Path::new("C:\\Data\\"),
        std::path::Path::new("c:\\data\\x")
    ));
    assert!(!is_sub_folder(
        std::path::Path::new("c:\\data"),
        std::path::Path::new("c:\\data2\\x")
    ));
    assert!(!is_sub_folder(
        std::path::Path::new("c:\\data"),
        std::path::Path::new("c:\\data")
    ));
    // Resume: visible for resumable jobs (top, 25), enabled only when the existing file is smaller than the new one (original FUN_00422870).
    let mut resumable = form("c:\\a\\x.bin", "c:\\b\\x.bin", false, false);
    (
        resumable.source_size,
        resumable.destination_size,
        resumable.allow_resume,
    ) = (Some(20), Some(10), true);
    assert_eq!(conflict_buttons(&resumable)[0], (B::Resume, true));
    resumable.destination_size = Some(30);
    assert_eq!(
        conflict_buttons(&resumable)[0],
        (B::Resume, false),
        "a larger existing file cannot be resumed"
    );
    assert_eq!(
        (
            B::Resume.top(),
            B::Overwrite.top(),
            B::Skip.top(),
            B::Rename.top(),
            B::Cancel.top()
        ),
        (25.0, 56.0, 87.0, 149.0, 220.0)
    );
}

#[test]
fn conflict_window_progress_window_and_reports_follow_csharp() {
    let (root, ctx, mut app) = fixture("conflict");
    let (left, right) = (root.join("left"), root.join("right"));
    // Local copy (original FUN_004116dc): btnResume stays hidden; overwrite replaces the file. The progress window knows source, destination and total file count.
    copy_to_other(&mut app, &ctx, &["a.txt"]);
    let job = app.job.as_ref().expect("a job");
    let info = job.progress.clone().expect("FileOperationProgressWindow");
    assert_eq!(
        (
            job.title.as_str(),
            info.from.as_deref(),
            info.to.as_deref(),
            info.total_files
        ),
        (
            "항목 복사",
            Some(&*left.to_string_lossy()),
            Some(&*right.to_string_lossy()),
            Some(1)
        )
    );
    wait(&mut app, &ctx, |app| conflict(app).is_some());
    {
        let form = conflict(&app).unwrap();
        assert!(!form.allow_resume && !form.source_dir);
        assert!(
            !super::file_operation::conflict_buttons(form)
                .iter()
                .any(|(b, _)| *b == super::file_operation::ConflictButton::Resume),
            "no resume button for a local copy"
        );
        // Original imgOrg / imgNew: 32x32 shell icons of both items (fake 4x4 in tests).
        assert!(
            form.icons
                .iter()
                .all(|i| i.as_ref().is_some_and(|(w, h, _)| (*w, *h) == (4, 4)))
        );
    }
    assert_eq!(
        app.original_dialogs.last().unwrap().title,
        app.language_pack.text("formFileExists.Form.Caption", "?")
    );
    draw(&mut app, &ctx);
    assert!(
        conflict(&app)
            .unwrap()
            .textures
            .iter()
            .all(|t| t.as_ref().is_some_and(|t| t.size() == [4, 4])),
        "icons are drawn"
    );
    app.answer_dialog(
        DialogResult::FileConflict(Some((ConflictChoice::Overwrite, false))),
        &ctx,
    );
    wait(&mut app, &ctx, finished);
    assert_eq!(fs::read(right.join("a.txt")).unwrap(), b"resumable payload");
    assert_eq!(app.status, "요청한 1개 항목을 복사했습니다.");
    // Folder conflict: there is a replace folder button and no resume. An apply-to-all skip is used only for matching conflicts.
    copy_to_other(&mut app, &ctx, &["folder"]);
    wait(&mut app, &ctx, |app| conflict(app).is_some());
    {
        let form = conflict(&app).unwrap();
        assert!(
            form.source_dir
                && form.destination_dir
                && !form.can_resume()
                && !form.compatible(ConflictChoice::Resume)
        );
    }
    app.answer_dialog(
        DialogResult::FileConflict(Some((ConflictChoice::Skip, true))),
        &ctx,
    );
    wait(&mut app, &ctx, finished);
    assert_eq!(app.status, "복사 완료: 1개 항목을 건너뛰었습니다.");
    assert!(!right.join("folder").join("x.txt").exists());
    // Overwrite newer: skipped when the destination is newer.
    fs::write(right.join("b.txt"), b"newer").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(left.join("b.txt"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    copy_to_other(&mut app, &ctx, &["b.txt"]);
    wait(&mut app, &ctx, |app| conflict(app).is_some());
    app.answer_dialog(
        DialogResult::FileConflict(Some((ConflictChoice::OverwriteNewer, false))),
        &ctx,
    );
    wait(&mut app, &ctx, finished);
    assert_eq!(fs::read(right.join("b.txt")).unwrap(), b"newer");
    assert_eq!(app.status, "복사 완료: 1개 항목을 건너뛰었습니다.");
    // Rename = original FUN_00411bb4: TITLE_RENAME_AND_COPY input (%s of MSG_RENAME_AND_COPY and the initial value = original name), on OK copies under that name.
    copy_to_other(&mut app, &ctx, &["b.txt"]);
    wait(&mut app, &ctx, |app| conflict(app).is_some());
    app.answer_dialog(
        DialogResult::FileConflict(Some((ConflictChoice::Rename, false))),
        &ctx,
    );
    let renaming = |app: &App| {
        app.original_dialogs
            .last()
            .is_some_and(|d| matches!(d.kind, super::original_dialogs::DialogKind::Prompt { .. }))
    };
    wait(&mut app, &ctx, renaming);
    {
        let dialog = app.original_dialogs.last().unwrap();
        assert_eq!(
            dialog.title,
            app.language_pack.text("RES.TITLE_RENAME_AND_COPY", "?")
        );
        let super::original_dialogs::DialogKind::Prompt { message, value, .. } = &dialog.kind
        else {
            unreachable!()
        };
        assert_eq!(
            *message,
            app.language_pack
                .text("RES.MSG_RENAME_AND_COPY", "?")
                .replace("%s", "b.txt")
        );
        assert_eq!(value, "b.txt");
    }
    app.answer_dialog(DialogResult::Text(Some("b-copy.txt".into())), &ctx);
    wait(&mut app, &ctx, finished);
    assert_eq!(fs::read(right.join("b-copy.txt")).unwrap(), b"bee");
    // Cancelling the name input skips that item (difference: the original proceeds as is).
    copy_to_other(&mut app, &ctx, &["b.txt"]);
    wait(&mut app, &ctx, |app| conflict(app).is_some());
    app.answer_dialog(
        DialogResult::FileConflict(Some((ConflictChoice::Rename, false))),
        &ctx,
    );
    wait(&mut app, &ctx, renaming);
    app.answer_dialog(DialogResult::Text(None), &ctx);
    wait(&mut app, &ctx, finished);
    assert_eq!(app.status, "복사 완료: 1개 항목을 건너뛰었습니다.");
    assert_eq!(fs::read(right.join("b.txt")).unwrap(), b"newer");
    // Closing the window (cancel) stops the job.
    copy_to_other(&mut app, &ctx, &["b.txt"]);
    wait(&mut app, &ctx, |app| conflict(app).is_some());
    app.answer_dialog(DialogResult::FileConflict(None), &ctx);
    wait(&mut app, &ctx, finished);
    assert_eq!(
        app.status,
        "복사 작업을 취소했습니다. 완료된 항목은 유지됩니다."
    );
    // Asks on each error (TITLE_FILEOPERROR, then MSG_WANTTOCONTINUE yes/no). Yes continues with the rest.
    let locked = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::File::options()
            .read(true)
            .share_mode(0)
            .open(left.join("locked.txt"))
            .unwrap()
    };
    fs::remove_file(right.join("b.txt")).unwrap();
    fs::remove_file(right.join("b-copy.txt")).unwrap();
    copy_to_other(&mut app, &ctx, &["b.txt", "locked.txt"]);
    wait(&mut app, &ctx, |app| {
        !app.msgboxes.is_empty() || finished(app)
    });
    assert_eq!(
        app.msgboxes[0].title,
        app.language_pack.text("RES.TITLE_FILEOPERROR", "?")
    );
    // When locked.txt is last, nothing remains after it, so it does not ask whether to continue.
    app.answer_message_box(1, &ctx);
    assert!(
        app.msgboxes.is_empty(),
        "no continue prompt for the last item"
    );
    wait(&mut app, &ctx, finished);
    drop(locked);
    assert_eq!(fs::read(right.join("b.txt")).unwrap(), b"bee");
    assert_eq!(app.status, "복사 완료: 요청 2개, 실패 1건, 건너뜀 0개");
    assert!(app.msgboxes.is_empty(), "the error was already shown");
    // When work remains after the failed file, MSG_WANTTOCONTINUE follows with a NULL caption (original FUN_00414590) and yes continues.
    // The selection runs in list order, so the first file (a.txt) is the locked one here.
    let _ = fs::remove_file(right.join("a.txt"));
    let locked = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::File::options()
            .read(true)
            .share_mode(0)
            .open(left.join("a.txt"))
            .unwrap()
    };
    fs::remove_file(right.join("b.txt")).unwrap();
    app.job = None;
    copy_to_other(&mut app, &ctx, &["a.txt", "b.txt"]);
    wait(&mut app, &ctx, |app| {
        !app.msgboxes.is_empty() || finished(app)
    });
    assert_eq!(
        app.msgboxes.first().map(|m| m.title.clone()),
        Some(app.language_pack.text("RES.TITLE_FILEOPERROR", "?")),
        "status {}",
        app.status
    );
    app.answer_message_box(1, &ctx);
    assert_eq!(
        (
            app.msgboxes.len(),
            app.msgboxes.first().map(|m| (m.title.as_str(), m.flags))
        ),
        (
            1,
            Some(("", ndr::msgbox::MB_YESNO | ndr::msgbox::MB_ICONQUESTION))
        )
    );
    app.answer_message_box(6, &ctx);
    wait(&mut app, &ctx, finished);
    drop(locked);
    assert_eq!(
        fs::read(right.join("b.txt")).unwrap(),
        b"bee",
        "yes continues with the rest"
    );
    // Permanent delete: counts each deleted file and folder (C# deletedItems). The original (FUN_00411cbc) opens TfProgress for deletes too,
    // with the total known before the work (GetFileListToWork mode 2) and no destination row.
    app.active = 1;
    app.panes[1].selected.clear();
    let folder = app.panes[1]
        .entries
        .iter()
        .position(|e| e.name == "folder")
        .unwrap();
    app.panes[1].cursor = folder;
    fs::write(right.join("folder").join("y.txt"), b"y").unwrap();
    app.job = None;
    app.dispatch("deletePermanent", &ctx);
    app.answer_dialog(DialogResult::DeleteWarning(DeleteWarningChoice::Yes), &ctx);
    wait(&mut app, &ctx, |app| app.job.is_some());
    let info = app
        .job
        .as_ref()
        .unwrap()
        .progress
        .clone()
        .expect("TfProgress for delete");
    assert_eq!(
        (info.from.as_deref(), info.to.as_deref(), info.prefer_bytes),
        (Some(&*right.join("folder").to_string_lossy()), None, false)
    );
    wait(&mut app, &ctx, finished);
    assert_eq!(
        app.job
            .as_ref()
            .and_then(|j| j.progress.as_ref())
            .and_then(|p| p.total_files),
        Some(2),
        "the folder and its file"
    );
    assert!(!right.join("folder").exists());
    assert_eq!(app.status, "2개 항목을 삭제했습니다. 실패 0개");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch7742_missing_external_handler_falls_back_to_native_and_keeps_newer_history() {
    let (root, ctx, mut app) = fixture("external-fallback");
    app.settings.set_text(
        "CopyHandlerPath",
        root.join("missing.exe").to_string_lossy(),
    );
    app.settings
        .values
        .insert("UseCopyHandler".into(), serde_json::json!(true));
    let source = root.join("left/fallback-owned.txt");
    let destination = root.join("right");
    fs::write(&source, b"owned fallback content").unwrap();
    app.local_transfer(
        vec![source.clone()],
        destination.clone(),
        false,
        super::file_operation::TransferKind::Paste,
    );
    assert!(app.job.is_none(), "preflight is asynchronous");
    wait(&mut app, &ctx, |a| a.job.is_some() && finished(a));
    assert_eq!(
        fs::read(destination.join("fallback-owned.txt")).unwrap(),
        fs::read(source).unwrap()
    );
    let older = app.destination_history_serial + 1;
    let newer = older + 1;
    app.destination_history_serial = newer;
    app.apply_destination_history(newer, "newer".into(), "2026-11-30T20:00:01.0000000Z".into());
    app.apply_destination_history(older, "older".into(), "2026-11-30T20:00:00.0000000Z".into());
    assert_eq!(app.settings.text("LastDestination", ""), "newer");
    app.destination_history_floor = newer;
    app.settings
        .values
        .insert("MostUsedDestinations".into(), serde_json::json!([]));
    app.apply_destination_history(older, "older".into(), "2026-11-30T20:00:00.0000000Z".into());
    assert!(
        app.settings.values["MostUsedDestinations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // An earlier handler completion must not clear a later clipboard.
    let latest = root.join("left/b.txt");
    app.clipboard = Some((vec![latest.clone()], true));
    app.clipboard_sequence = Some(101);
    app.external_copy_done(Ok(()), None, Some(100));
    assert_eq!(app.clipboard, Some((vec![latest.clone()], true)));
    app.external_copy_done(Ok(()), None, Some(101));
    assert!(app.clipboard.is_none() && app.clipboard_sequence.is_none());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn external_copy_handler_follows_csharp() {
    let (root, ctx, mut app) = fixture("external");
    let (left, right) = (root.join("left"), root.join("right"));
    let tools = root.join("tools");
    fs::create_dir_all(&tools).unwrap();
    let handler = tools.join("handler.exe");
    fs::write(&handler, b"").unwrap();
    app.settings
        .values
        .insert("UseCopyHandler".into(), serde_json::json!(true));
    app.settings.values.insert(
        "CopyHandlerPath".into(),
        serde_json::json!(handler.to_string_lossy()),
    );
    let mine = |program: &Path| {
        EXTERNAL
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.0 == program.to_string_lossy())
            .cloned()
            .collect::<Vec<_>>()
    };
    // Multiple items: "Copy *list destination /Close", the list is UTF-8 BOM + CRLF per line.
    copy_to_other(&mut app, &ctx, &["a.txt", "b.txt"]);
    assert!(app.job.is_none(), "the handler replaces the internal copy");
    assert_eq!(
        app.status,
        "외부 복사 프로그램에서 2개 항목을 처리하고 있습니다."
    );
    wait(&mut app, &ctx, |app| {
        app.status == "2개 항목을 복사했습니다." && finished(app)
    });
    let runs = mine(&handler);
    assert_eq!(runs.len(), 1);
    let (_, args, list) = &runs[0];
    assert_eq!(
        (
            args[0].as_str(),
            args[1].starts_with('*'),
            args[2].as_str(),
            args[3].as_str()
        ),
        ("Copy", true, &*right.to_string_lossy(), "/Close")
    );
    assert_eq!(
        list,
        &format!(
            "\u{feff}{}\r\n{}\r\n",
            left.join("a.txt").display(),
            left.join("b.txt").display()
        )
    );
    assert!(
        !Path::new(args[1].trim_start_matches('*')).exists(),
        "the list file is deleted"
    );
    // kc (KillCopy console) move: ANSI list, destination, -m.
    let kc = tools.join("kc.exe");
    fs::write(&kc, b"").unwrap();
    app.settings.values.insert(
        "CopyHandlerPath".into(),
        serde_json::json!(kc.to_string_lossy()),
    );
    select(&mut app, &["b.txt"]);
    let active = app.active;
    app.copy_to_other(active, true, &ctx);
    app.answer_message_box(IDYES, &ctx);
    assert_eq!(
        app.status,
        "외부 복사 프로그램에서 1개 항목을 처리하고 있습니다."
    );
    wait(&mut app, &ctx, |app| {
        app.status == "1개 항목을 이동했습니다." && finished(app)
    });
    let runs = mine(&kc);
    let (_, args, list) = &runs[0];
    assert_eq!(
        (args.len(), args[1].as_str(), args[2].as_str()),
        (3, &*right.to_string_lossy(), "-m")
    );
    assert_eq!(list, &format!("{}\r\n", left.join("b.txt").display()));
    // When off, NDR copies by itself.
    app.settings
        .values
        .insert("UseCopyHandler".into(), serde_json::json!(false));
    copy_to_other(&mut app, &ctx, &["locked.txt"]);
    assert!(app.job.is_some());
    wait(&mut app, &ctx, finished);
    assert!(right.join("locked.txt").exists());
    fs::remove_dir_all(root).unwrap();
}

thread_local! {
    static SAVE_TO: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}
fn save_to(
    _: &str,
    _: Option<&Path>,
    _: &str,
    _: &[(&str, &str)],
    _: &str,
    _: bool,
) -> Option<PathBuf> {
    SAVE_TO.with(|s| s.borrow().clone())
}

#[test]
fn adding_to_a_multivolume_archive_rebuilds_it_like_csharp() {
    let (root, ctx, mut app) = fixture("multivolume");
    let left = root.join("left");
    // 1.5 MiB of poorly compressible data makes two 1 MiB volumes.
    let mut state = 0x1234_5678u32;
    let noise: Vec<u8> = (0..1_572_864)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 24) as u8
        })
        .collect();
    fs::write(left.join("noise.bin"), &noise).unwrap();
    let options = ndr::commands::ArchiveOptions {
        extension: "7z".into(),
        level: 1,
        password: String::new(),
        volume_bytes: Some(1024 * 1024),
        recursive: true,
        append: false,
    };
    ndr::archive::create_configured(
        &[left.join("noise.bin")],
        &left.join("set.7z"),
        &options,
        &AtomicBool::new(false),
    )
    .unwrap();
    let first = left.join("set.7z.001");
    assert!(first.exists() && left.join("set.7z.002").exists());
    // Add: choose 7z and target the first volume in the current folder (the archive always goes to the current pane folder).
    wait(&mut app, &ctx, |app| app.panes.iter().all(|p| !p.loading));
    app.save_dialog = save_to;
    SAVE_TO.with(|s| *s.borrow_mut() = Some(first.clone()));
    select(&mut app, &["b.txt"]);
    app.dispatch("archiveAdd", &ctx);
    let target = first.to_string_lossy().into_owned();
    app.edit_dialog_kind(move |kind| {
        if let DialogKind::ArchiveCreate(form) = kind {
            let index = form
                .formats
                .iter()
                .position(|f| f.extension == "7z")
                .unwrap();
            form.set_format(index);
            form.file_name = target.clone();
        }
    });
    app.submit_archive_create(0, &ctx);
    wait(&mut app, &ctx, finished);
    assert!(
        app.job
            .as_ref()
            .is_some_and(|j| j.errors.is_empty() && j.fatal.is_none()),
        "{:?}",
        app.job.as_ref().map(|j| (&j.errors, &j.fatal))
    );
    let names: Vec<String> = ndr::archive::list(&first, None)
        .unwrap()
        .into_iter()
        .map(|e| e.key)
        .collect();
    assert!(
        names.iter().any(|n| n == "noise.bin") && names.iter().any(|n| n == "b.txt"),
        "{names:?}"
    );
    assert!(
        left.join("set.7z.002").exists(),
        "still split at the inferred 1 MiB"
    );
    assert!(
        !fs::read_dir(left).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".ndr-multivolume-update-")),
        "the staging folder is removed"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn collision_window_renders_selected_labels_for_every_bundled_locale() {
    use super::file_operation::ConflictForm;
    fn collect(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, out)),
            _ => {}
        }
    }

    let resources = Path::new(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages");
    let english = compat::Language::load(&resources, "en");
    let ctx = egui::Context::default();
    super::set_app_fonts(&ctx, None, false, 1.0, "en");
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1050.0, 700.0));
    for &(code, _) in compat::BUILTIN_LANGUAGES {
        let language = compat::Language::load(&resources, code);
        let mut form =
            ConflictForm::read(Path::new("source.bin"), Path::new("destination.bin"), true);
        (form.source_size, form.destination_size) = (Some(23), Some(10));
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    assert!(
                        super::file_operation::conflict_ui(
                            ui,
                            &mut form,
                            &language,
                            code == "ko",
                            false
                        )
                        .is_none()
                    );
                });
            },
        );
        let mut painted = Vec::new();
        for item in &output.shapes {
            collect(&item.shape, &mut painted);
        }
        for key in [
            "Caption.btnOverwrite",
            "Caption.btnResume",
            "Caption.btnSkip",
            "Caption.btnOverNewer",
            "Caption.chkApplyAll",
        ] {
            let key = format!("formFileExists.{key}");
            let label = language
                .primary_raw(&key)
                .unwrap_or_else(|| panic!("{code}: {key} not present"));
            if code != "en" {
                assert_ne!(
                    Some(label),
                    english.primary_raw(&key),
                    "{code}: {key} is English"
                );
            }
            let caption = super::favorites_dialog::access_key(label).0;
            assert!(
                painted.iter().any(|g| g.contains(&caption)),
                "{code}: {caption:?} is not painted: {painted:?}"
            );
        }
    }
}

#[test]
fn batch7084_terminal_delete_zero_overrides_old_progress() {
    let (root, _ctx, mut app) = fixture("delete-terminal-zero");
    let (tx, rx) = mpsc::channel();
    let mut job = Job::new(rx, Arc::new(AtomicBool::new(false)), "Delete".into());
    job.report = file_operation::JobReport::Delete {
        recycle: false,
        skipped: 0,
    };
    app.job = Some(job);
    tx.send(Event::Progress {
        path: root.join("left/a.txt"),
        files: 3,
        bytes: 100,
    })
    .unwrap();
    tx.send(Event::Finished {
        cancelled: true,
        files: 0,
        bytes: 0,
    })
    .unwrap();
    app.poll_active_job_events();
    let job = app.job.as_ref().unwrap();
    assert!(job.finished);
    assert_eq!((job.files, job.bytes), (0, 0));
    drop(app);
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn batch5883_delete_result_does_not_turn_comment_warning_into_failure_popup() {
    let (root, _ctx, mut app) = fixture("delete-comment-warning");
    app.settings.set_flag("ShowCompletionToast", false);
    let (tx, rx) = mpsc::channel();
    let mut job = Job::new(rx, Arc::new(AtomicBool::new(false)), "Delete".into());
    job.report = file_operation::JobReport::Delete {
        recycle: false,
        skipped: 0,
    };
    app.job = Some(job);
    tx.send(Event::DeleteCommentWarning {
        path: root.join("descript.dat"),
        message: "comment access denied".into(),
    })
    .unwrap();
    tx.send(Event::Finished {
        cancelled: false,
        files: 1,
        bytes: 5,
    })
    .unwrap();
    app.poll_active_job_events();
    assert!(app.job.as_ref().unwrap().errors.is_empty());
    assert!(
        app.text.is_none(),
        "successful delete must not show the could-not-delete window"
    );
    assert!(app.status.contains("descript.dat") && app.status.contains("comment access denied"));
    assert!(app.original_dialogs.is_empty());
    // A true failure must still produce the original error window.
    let (tx, rx) = mpsc::channel();
    let mut job = Job::new(rx, Arc::new(AtomicBool::new(false)), "Delete".into());
    job.report = file_operation::JobReport::Delete {
        recycle: false,
        skipped: 0,
    };
    app.job = Some(job);
    tx.send(Event::Error {
        path: root.join("left/a.txt"),
        message: "real deletion failure".into(),
    })
    .unwrap();
    tx.send(Event::Finished {
        cancelled: false,
        files: 0,
        bytes: 0,
    })
    .unwrap();
    app.poll_active_job_events();
    assert!(
        app.text
            .as_ref()
            .is_some_and(|d| d.text.contains("real deletion failure"))
    );
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch7981_external_copy_serializes_scheduler_and_releases_scope() {
    use super::file_operation::TransferKind;
    let (root, ctx, mut app) = fixture("external-reservation");
    let handler = root.join("handler.exe");
    fs::write(&handler, b"").unwrap();
    let source = root.join("left/b.txt");
    let target = root.join("right");
    app.settings
        .values
        .insert("UseCopyHandler".into(), serde_json::json!(true));
    app.settings.values.insert(
        "CopyHandlerPath".into(),
        serde_json::json!(handler.to_string_lossy()),
    );
    app.local_transfer(
        vec![source.clone()],
        target.clone(),
        false,
        TransferKind::Paste,
    );
    assert!(app.external_copy_scope.is_some() && app.folder_auto_busy);
    // No polling yet, so even an immediate handler exit is not observed.
    app.local_transfer(
        vec![source.clone()],
        target.clone(),
        false,
        TransferKind::Paste,
    );
    app.local_transfer_native(
        vec![source.clone()],
        target.clone(),
        false,
        TransferKind::Paste,
        None,
    );
    assert!(
        !app.start_task("blocked archive operation".into(), |_, _| panic!(
            "blocked task ran"
        ))
    );
    assert!(app.job.is_none() && app.background_jobs.is_empty());
    wait(&mut app, &ctx, |a| {
        a.external_copy_scope.is_none() && finished(a)
    });
    assert_eq!(
        EXTERNAL
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.0 == handler.to_string_lossy())
            .count(),
        1
    );
    app.local_transfer_native(
        vec![source.clone()],
        target.clone(),
        false,
        TransferKind::Paste,
        None,
    );
    wait(&mut app, &ctx, finished);
    assert_eq!(fs::read(target.join("b.txt")).unwrap(), b"bee");
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch7981_partial_missing_external_selection_uses_native_error_flow() {
    use super::file_operation::TransferKind;
    let (root, ctx, mut app) = fixture("external-missing-source");
    let handler = root.join("handler.exe");
    fs::write(&handler, b"").unwrap();
    let source = root.join("left/b.txt");
    let missing = root.join("left/missing.txt");
    app.settings
        .values
        .insert("UseCopyHandler".into(), serde_json::json!(true));
    app.settings.values.insert(
        "CopyHandlerPath".into(),
        serde_json::json!(handler.to_string_lossy()),
    );
    app.local_transfer(
        vec![missing, source],
        root.join("right"),
        false,
        TransferKind::Paste,
    );
    wait(&mut app, &ctx, |a| {
        a.external_copy_scope.is_none() && a.job.is_some()
    });
    assert!(
        !EXTERNAL
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.0 == handler.to_string_lossy())
    );
    // Answer any interactive error without mutating the original source.
    if let Some(job) = &app.job {
        job.cancel.store(true, Ordering::Relaxed);
    }
    let end = Instant::now() + Duration::from_secs(20);
    while !finished(&app) {
        app.poll(&ctx);
        if !app.msgboxes.is_empty() {
            app.answer_message_box(ndr::msgbox::IDNO, &ctx);
        }
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(fs::read(root.join("left/b.txt")).unwrap(), b"bee");
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch8041_destination_probe_rejects_stale_dialog_and_edited_path() {
    use super::destination_dialog::{DestinationAction, DestinationCheckKind, DestinationPurpose};
    let (root, ctx, mut app) = fixture("destination-stale");
    let chosen = root.join("right");
    let accepted = std::rc::Rc::new(std::cell::RefCell::new(Vec::<PathBuf>::new()));
    let open = |app: &mut App| {
        let accepted = accepted.clone();
        app.select_destination(
            DestinationPurpose::Copy,
            chosen.clone(),
            None,
            move |_, p| accepted.borrow_mut().push(p),
        );
    };
    open(&mut app);
    let first = app.original_dialogs.last().unwrap().serial;
    let first_shown = chosen.to_string_lossy().into_owned();
    app.destination_checks.insert(first);
    app.destination_action(DestinationAction::Cancel, &ctx);
    open(&mut app);
    let second = app.original_dialogs.last().unwrap().serial;
    assert_ne!(first, second);
    app.destination_checked(
        first,
        first_shown.clone(),
        chosen.clone(),
        DestinationCheckKind::Accept,
        true,
        &ctx,
    );
    assert!(accepted.borrow().is_empty() && app.original_dialogs.last().unwrap().serial == second);
    app.destination_checks.insert(second);
    if let DialogKind::Destination(form) = &mut app.original_dialogs.last_mut().unwrap().kind {
        form.path = "edited".into();
    }
    app.destination_checked(
        second,
        first_shown.clone(),
        chosen.clone(),
        DestinationCheckKind::Accept,
        true,
        &ctx,
    );
    assert!(accepted.borrow().is_empty() && app.destination_checks.is_empty());
    if let DialogKind::Destination(form) = &mut app.original_dialogs.last_mut().unwrap().kind {
        form.path = first_shown.clone();
    }
    app.destination_checks.insert(second);
    app.destination_checked(
        second,
        first_shown,
        chosen.clone(),
        DestinationCheckKind::Accept,
        true,
        &ctx,
    );
    assert_eq!(&*accepted.borrow(), &[chosen]);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch8281_tree_destination_rejects_stale_result_and_preserves_unrelated_node() {
    use super::folder_tree_dialog::{DirectoryCheck, FolderTreeAction};
    let (root, ctx, mut app) = fixture("tree-destination-stale");
    let chosen = root.join("right");
    let accepted = std::rc::Rc::new(std::cell::RefCell::new(Vec::<PathBuf>::new()));
    let open = |app: &mut App| {
        let accepted = accepted.clone();
        app.folder_tree_dialog(&chosen, None, move |_, p, _| {
            if let Some(p) = p {
                accepted.borrow_mut().push(p);
            }
        });
    };
    open(&mut app);
    let first = app.original_dialogs.last().unwrap().serial;
    let shown = chosen.to_string_lossy().into_owned();
    app.destination_checks.insert(first);
    app.folder_tree_action(FolderTreeAction::Cancel, &ctx);
    open(&mut app);
    let second = app.original_dialogs.last().unwrap().serial;
    assert_ne!(first, second);
    app.tree_destination_checked(
        first,
        shown.clone(),
        shown.clone(),
        DirectoryCheck::Directory,
        &ctx,
    );
    assert!(accepted.borrow().is_empty());
    let missing = root.join("missing").to_string_lossy().into_owned();
    if let DialogKind::FolderTree(form) = &mut app.original_dialogs.last_mut().unwrap().kind {
        form.address = missing.clone();
    }
    let before = match &app.original_dialogs.last().unwrap().kind {
        DialogKind::FolderTree(form) => (form.focused, form.tree.items.len()),
        _ => panic!("tree expected"),
    };
    app.destination_checks.insert(second);
    app.tree_destination_checked(
        second,
        missing.clone(),
        missing.clone(),
        DirectoryCheck::Unavailable,
        &ctx,
    );
    let after = match &app.original_dialogs.last().unwrap().kind {
        DialogKind::FolderTree(form) => (form.focused, form.tree.items.len()),
        _ => panic!("tree expected"),
    };
    assert_eq!(before, after, "access failure is not deletion");
    app.msgboxes.clear();
    app.destination_checks.insert(second);
    app.tree_destination_checked(
        second,
        missing.clone(),
        missing,
        DirectoryCheck::Missing,
        &ctx,
    );
    let after = match &app.original_dialogs.last().unwrap().kind {
        DialogKind::FolderTree(form) => (form.focused, form.tree.items.len()),
        _ => panic!("tree expected"),
    };
    assert_eq!(
        before, after,
        "typed missing path must not prune another node"
    );
    app.msgboxes.clear();
    app.destination_checks.insert(second);
    app.tree_destination_checked(
        second,
        shown.clone(),
        shown.clone(),
        DirectoryCheck::Directory,
        &ctx,
    );
    assert!(
        accepted.borrow().is_empty(),
        "edited address must not be accepted"
    );
    if let DialogKind::FolderTree(form) = &mut app.original_dialogs.last_mut().unwrap().kind {
        form.address = shown.clone();
    }
    app.destination_checks.insert(second);
    app.tree_destination_checked(
        second,
        shown.clone(),
        shown,
        DirectoryCheck::Directory,
        &ctx,
    );
    assert_eq!(&*accepted.borrow(), &[chosen]);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch8341_optional_history_worker_limit_and_invalid_completion_release() {
    let (root, _ctx, mut app) = fixture("history-bound");
    let path = Path::new(r"\\wsl.localhost\ndr-unreachable-test-distro\missing");
    // Emulate four blocked providers without contacting unknown hosts.
    app.destination_history_pending = 4;
    app.remember_destination(path);
    assert_eq!(app.destination_history_pending, 4);
    let serial = app.destination_history_serial;
    let before = app.settings.text("LastDestination", "");
    app.destination_history_checked(
        serial,
        "missing".into(),
        "2026-12-01T00:00:00Z".into(),
        false,
    );
    assert_eq!(app.destination_history_pending, 3);
    assert_eq!(app.settings.text("LastDestination", ""), before);
    app.destination_history_floor = serial;
    app.destination_history_checked(
        serial,
        "obsolete".into(),
        "2026-12-01T00:00:00Z".into(),
        true,
    );
    assert_eq!(app.destination_history_pending, 2);
    assert_eq!(app.settings.text("LastDestination", ""), before);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch8401_exclusive_io_guard_includes_background_and_external_modes() {
    use super::vault_transfer_ui::VaultTransferKind;
    let (root, _ctx, mut app) = fixture("exclusive-io");
    let (_tx, rx) = mpsc::channel();
    app.background_jobs.push(Job::new(
        rx,
        Arc::new(AtomicBool::new(false)),
        "background".into(),
    ));
    assert!(app.native_jobs_busy());
    assert!(!app.exclusive_io_available());
    app.begin_vault_transfer(
        VaultTransferKind::Import,
        0,
        1,
        false,
        vec!["b.txt".into()],
        vec![root.join("left/b.txt")],
        None,
    );
    assert!(app.vault_transfer.is_none());
    app.background_jobs.clear();
    assert!(app.exclusive_io_available());
    app.external_copy_scope = Some(pane_chrome::FolderMutationScope::external_transfer(
        &[],
        &root.join("right"),
        false,
    ));
    assert!(app.exclusive_io_busy());
    assert!(!app.start_task("blocked".into(), |_, _| panic!("must not start")));
    app.begin_vault_transfer(
        VaultTransferKind::Import,
        0,
        1,
        false,
        vec!["b.txt".into()],
        vec![root.join("left/b.txt")],
        None,
    );
    assert!(app.vault_transfer.is_none());
    app.external_copy_scope = None;
    assert!(app.exclusive_io_available());
    drop(app);
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "requires NDR_WSL_IO_FIXTURE, an owned Ubuntu WSL fixture"]
fn batch8282_real_wsl_tree_destination_validation_is_async() {
    use super::folder_tree_dialog::FolderTreeAction;
    let owned = PathBuf::from(std::env::var_os("NDR_WSL_IO_FIXTURE").expect("owned fixture"));
    assert_eq!(
        fs::read_to_string(owned.join(".ndr-fixture-owner")).unwrap(),
        "ndr-wsl-io-owned-qa"
    );
    let (root, ctx, mut app) = fixture("real-wsl-tree-dest");
    let local = root.join("right");
    let accepted = std::rc::Rc::new(std::cell::RefCell::new(Vec::<PathBuf>::new()));
    let out = accepted.clone();
    app.folder_tree_dialog(&local, None, move |_, p, _| {
        if let Some(p) = p {
            out.borrow_mut().push(p);
        }
    });
    let path = owned.join("empty");
    let shown = path.to_string_lossy().into_owned();
    if let DialogKind::FolderTree(form) = &mut app.original_dialogs.last_mut().unwrap().kind {
        form.address = shown.clone();
    }
    app.folder_tree_action(FolderTreeAction::Accept(shown), &ctx);
    assert!(
        accepted.borrow().is_empty(),
        "the click does not wait for WSL"
    );
    assert_eq!(app.destination_checks.len(), 1);
    wait(&mut app, &ctx, |a| a.destination_checks.is_empty());
    assert_eq!(&*accepted.borrow(), &[path]);
    drop(app);
    fs::remove_dir_all(root).unwrap();
}
