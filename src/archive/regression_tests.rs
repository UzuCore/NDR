use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

fn fixture() -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "ndr-archive-regression-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

fn options(extension: &str, append: bool) -> crate::commands::ArchiveOptions {
    crate::commands::ArchiveOptions {
        extension: extension.into(),
        level: 1,
        password: String::new(),
        volume_bytes: None,
        recursive: true,
        append,
    }
}

#[test]
fn archive_family_cleanup_matches_confirmation_ui() {
    let root = fixture();
    let stage = root.join("stage");
    fs::create_dir(&stage).unwrap();
    fs::write(stage.join("report.zip"), b"new archive").unwrap();
    fs::write(root.join("report.zip.1"), b"not a volume").unwrap();
    fs::write(root.join("report.part1.zip"), b"not a volume").unwrap();
    fs::write(root.join("report.zip.001"), b"old volume").unwrap();
    let cancel = AtomicBool::new(false);

    commit_artifacts(&stage, &root, "report.zip", &cancel).unwrap();

    assert_eq!(fs::read(root.join("report.zip")).unwrap(), b"new archive");
    assert_eq!(
        fs::read(root.join("report.zip.1")).unwrap(),
        b"not a volume"
    );
    assert_eq!(
        fs::read(root.join("report.part1.zip")).unwrap(),
        b"not a volume"
    );
    assert!(
        !root.join("report.zip.001").exists(),
        "the confirmed split-volume family is still replaced"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn move_snapshot_refuses_to_remove_a_changed_source() {
    let root = fixture();
    let source = root.join("source.txt");
    fs::write(&source, b"before").unwrap();
    let snapshot_dir = root.join("snapshot");
    let cancel = AtomicBool::new(false);
    let snapshot =
        snapshot_sources_for_move(std::slice::from_ref(&source), &snapshot_dir, &cancel).unwrap();
    fs::write(&source, b"changed after snapshot").unwrap();

    let error = snapshot.remove(&cancel).unwrap_err();

    assert!(error.contains("changed"), "{error}");
    assert_eq!(fs::read(&source).unwrap(), b"changed after snapshot");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn create_for_move_keeps_a_source_changed_during_compression() {
    let root = fixture();
    let source = root.join("large.bin");
    let mut noise = vec![0u8; 512 * 1024];
    let mut state = 0x9e37_79b9_u32;
    for byte in &mut noise {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        *byte = (state >> 24) as u8;
    }
    fs::write(&source, &noise).unwrap();
    let archive = root.join("out.7z");
    let changed = Arc::new(AtomicBool::new(false));
    let changed_in_sink = changed.clone();
    let source_in_sink = source.clone();
    let sink: ProgressSink = Arc::new(move |_, _| {
        if !changed_in_sink.swap(true, Ordering::Relaxed) {
            fs::write(&source_in_sink, b"changed while archiving").unwrap();
        }
    });

    let error = create_with_progress_for_move(
        std::slice::from_ref(&source),
        &archive,
        &options("7z", true),
        &AtomicBool::new(false),
        Some(sink),
    )
    .unwrap_err();

    assert!(
        changed.load(Ordering::Relaxed),
        "progress callback did not run"
    );
    assert!(error.contains("source removal incomplete"), "{error}");
    assert!(archive.is_file());
    assert_eq!(fs::read(&source).unwrap(), b"changed while archiving");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn rollback_removes_readonly_installed_file_and_restores_backup() {
    let root = fixture();
    let stage = root.join("stage");
    let dest = root.join("dest");
    let backup = root.join("backup");
    fs::create_dir(&stage).unwrap();
    fs::create_dir(&dest).unwrap();
    fs::create_dir(&backup).unwrap();
    fs::write(stage.join("a"), b"new").unwrap();
    fs::write(dest.join("a"), b"old").unwrap();
    let mut permissions = fs::metadata(stage.join("a")).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(stage.join("a"), permissions).unwrap();
    let cancel = AtomicBool::new(false);
    let mut commit = Commit {
        installed: Vec::new(),
        backups: Vec::new(),
        dirs: Vec::new(),
    };
    commit
        .merge(&stage.join("a"), &dest.join("a"), &backup, &cancel)
        .unwrap();
    assert!(
        fs::metadata(dest.join("a"))
            .unwrap()
            .permissions()
            .readonly()
    );

    commit.rollback().unwrap();

    assert_eq!(fs::read(dest.join("a")).unwrap(), b"old");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn passwords_are_sent_on_stdin_never_in_process_arguments() {
    let mut read_command = Command::new("7z");
    let read_input = password_stdin(&mut read_command, Some("secret-password"), false).unwrap();
    assert_eq!(read_input.unwrap(), b"secret-password\n");
    assert_eq!(read_command.get_args().count(), 0);

    let mut create_command = Command::new("7z");
    let create_input = password_stdin(&mut create_command, Some("secret-password"), true).unwrap();
    assert_eq!(create_input.unwrap(), b"secret-password\nsecret-password\n");
    let arguments: Vec<_> = create_command
        .get_args()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    assert_eq!(arguments, ["-p"]);
}

#[test]
fn cancelling_individual_extraction_does_not_publish_completed_entries() {
    let root = fixture();
    let source_a = root.join("a.txt");
    let source_b = root.join("b.txt");
    fs::write(&source_a, b"first").unwrap();
    fs::write(&source_b, b"second").unwrap();
    let archive = root.join("two.7z");
    let cancel = AtomicBool::new(false);
    create_configured(
        &[source_a, source_b],
        &archive,
        &options("7z", false),
        &cancel,
    )
    .unwrap();
    let destination = root.join("out");
    let extract_cancel = AtomicBool::new(false);
    let cancel_in_progress = &extract_cancel;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ARCHIVE_TEST_FORCE_INDIVIDUAL.with(|flag| flag.set(true));
        extract_entries(
            &archive,
            &destination,
            &[],
            None,
            &extract_cancel,
            &mut |_, _| ConflictChoice::Overwrite,
            &mut |_, _| Some("unused".into()),
            &mut |done, _, _| {
                if done == 1 {
                    cancel_in_progress.store(true, Ordering::Relaxed);
                }
            },
        )
    }));
    ARCHIVE_TEST_FORCE_INDIVIDUAL.with(|flag| flag.set(false));
    let result = result.unwrap();

    assert!(result.is_err(), "{result:?}");
    assert!(
        !destination.exists(),
        "cancelled individual extraction published a partial tree"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn move_snapshot_removes_an_unchanged_source() {
    let root = fixture();
    let source = root.join("source.txt");
    fs::write(&source, b"unchanged").unwrap();
    let snapshot_dir = root.join("snapshot");
    let cancel = AtomicBool::new(false);
    let snapshot =
        snapshot_sources_for_move(std::slice::from_ref(&source), &snapshot_dir, &cancel).unwrap();

    snapshot.remove(&cancel).unwrap();

    assert!(!source.exists());
    fs::remove_dir_all(root).unwrap();
}
