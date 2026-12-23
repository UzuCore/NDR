use super::*;

// Real NTFS names created through the verbatim filesystem namespace.
// Never use the user's folder to reproduce a destructive operation.
#[cfg(windows)]
struct LiteralDeleteFixture {
    root: PathBuf,
    exact: PathBuf,
}
#[cfg(windows)]
impl LiteralDeleteFixture {
    fn new() -> Self {
        let root = super::tests::fixture();
        let mut name = std::ffi::OsString::from(r"\\?\");
        name.push(root.as_os_str());
        let exact = PathBuf::from(name);
        Self { root, exact }
    }
    fn run(&self, operation: Operation) -> Vec<Event> {
        let (tx, rx) = std::sync::mpsc::channel();
        run_with_options(
            operation,
            tx,
            Arc::new(AtomicBool::new(false)),
            OperationOptions {
                use_descriptions: false,
                ..Default::default()
            },
        );
        rx.into_iter().collect()
    }
}
#[cfg(windows)]
impl Drop for LiteralDeleteFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.exact);
    }
}

#[cfg(windows)]
#[test]
fn literal_ntfs_tools_use_exact_checksum_and_attribute_targets() {
    use crate::tools::{self, AttributeChanges};
    let fixture = LiteralDeleteFixture::new();
    let normal = fixture.root.join("tail");
    let special = fixture.root.join("tail.");
    let reserved = fixture.root.join("nul");
    fs::write(&normal, b"ordinary").unwrap();
    fs::write(fixture.exact.join("tail."), b"special").unwrap();
    fs::write(fixture.exact.join("nul"), [7; 54]).unwrap();
    let cancel = AtomicBool::new(false);
    let expected = tools::checksums(&fixture.exact.join("tail."), &cancel).unwrap();
    assert_eq!(tools::checksums(&special, &cancel).unwrap(), expected);
    assert_eq!(
        tools::checksum(&special, "sha256").unwrap(),
        expected.sha256
    );
    assert_ne!(tools::checksum(&normal, "sha256").unwrap(), expected.sha256);
    assert_eq!(
        tools::checksum(&reserved, "sha256").unwrap(),
        tools::checksum(&fixture.exact.join("nul"), "sha256").unwrap()
    );
    let before = fs::metadata(&normal).unwrap().modified().unwrap();
    let when = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    let errors = tools::change_attributes_and_time(
        &[special.clone(), reserved.clone()],
        &AttributeChanges {
            hidden: Some(true),
            read_only: Some(true),
            modified: Some(when),
            ..Default::default()
        },
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(tools::attributes(&special).unwrap() & 3, 3);
    assert_eq!(tools::attributes(&reserved).unwrap() & 3, 3);
    assert_eq!(tools::attributes(&normal).unwrap() & 3, 0);
    assert_eq!(
        fs::metadata(fixture.exact.join("tail."))
            .unwrap()
            .modified()
            .unwrap(),
        when
    );
    assert_eq!(fs::metadata(&normal).unwrap().modified().unwrap(), before);
    tools::set_readonly(&special, false).unwrap();
    tools::set_attributes(&reserved, 0).unwrap();
    assert_eq!(tools::attributes(&special).unwrap() & 1, 0);
    assert_eq!(tools::attributes(&reserved).unwrap() & 3, 0);
    assert_eq!(fs::read(&normal).unwrap(), b"ordinary");
}

#[cfg(windows)]
#[test]
fn shred_refuses_shared_hardlinks_without_changing_data_or_flags() {
    let fixture = LiteralDeleteFixture::new();
    let selected = fixture.root.join("selected.bin");
    let alias = fixture.root.join("other.bin");
    fs::write(&selected, b"shared original data").unwrap();
    fs::hard_link(&selected, &alias).unwrap();
    crate::tools::set_readonly(&selected, true).unwrap();
    let events = fixture.run(Operation::Shred {
        sources: vec![selected.clone()],
    });
    assert!(
        events.iter().any(|e| matches!(e, Event::Error { .. })),
        "{events:?}"
    );
    assert_eq!(fs::read(&selected).unwrap(), b"shared original data");
    assert_eq!(fs::read(&alias).unwrap(), b"shared original data");
    assert!(fs::metadata(&alias).unwrap().permissions().readonly());
    crate::tools::set_readonly(&selected, false).unwrap();
    fs::remove_file(&alias).unwrap();
    crate::tools::set_readonly(&selected, true).unwrap();
    let events = fixture.run(Operation::Shred {
        sources: vec![selected.clone()],
    });
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::Error { .. } | Event::Fatal(_))),
        "{events:?}"
    );
    assert!(!selected.exists());
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 0);
}

#[cfg(windows)]
#[test]
fn literal_ntfs_creation_never_uses_ordinary_parent_alias() {
    let fixture = LiteralDeleteFixture::new();
    let ordinary = fixture.root.join("folder");
    let special = fixture.root.join("folder.");
    let exact = fixture.exact.join("folder.");
    fs::create_dir(&ordinary).unwrap();
    fs::create_dir(&exact).unwrap();
    fs::write(ordinary.join("sentinel"), b"ordinary").unwrap();
    let child = crate::names::combine_typed_name(&special.to_string_lossy(), "child");
    assert_eq!(crate::names::create_directory(&child), 0);
    let empty = crate::names::combine_typed_name(&special.to_string_lossy(), "empty.txt");
    assert_eq!(crate::names::create_empty_file(&empty), 0);
    assert!(exact.join("child").is_dir());
    assert_eq!(fs::metadata(exact.join("empty.txt")).unwrap().len(), 0);
    assert!(!ordinary.join("child").exists());
    assert!(!ordinary.join("empty.txt").exists());
    let reserved = crate::names::combine_typed_name(&special.to_string_lossy(), "nul");
    assert_ne!(crate::names::create_empty_file(&reserved), 0);
    assert!(!exact.join("nul").exists());
    assert_eq!(fs::read(ordinary.join("sentinel")).unwrap(), b"ordinary");
    assert!(crate::native::open_default_file(&special.join("empty.txt")).is_err());
    assert!(crate::native::shell_open(&special.join("empty.txt"), None, "open").is_err());
}

#[cfg(windows)]
#[test]
fn literal_ntfs_transfer_and_rename_preserve_exact_names_and_comments() {
    let fixture = LiteralDeleteFixture::new();
    let source = fixture.root.join("tree.");
    let exact_source = fixture.exact.join("tree.");
    let ordinary = fixture.root.join("tree");
    let target = fixture.root.join("target");
    let exact_target = fixture.exact.join("target");
    for directory in [&exact_source, &ordinary, &target] {
        fs::create_dir(directory).unwrap();
    }
    fs::write(ordinary.join("sentinel"), b"ordinary").unwrap();
    fs::write(exact_source.join("nul"), [7; 54]).unwrap();
    fs::write(exact_source.join("tail"), b"ordinary tail").unwrap();
    fs::write(exact_source.join("tail."), b"exact dot").unwrap();
    fs::write(exact_source.join("tail "), b"exact space").unwrap();
    fs::create_dir(exact_source.join("CON")).unwrap();
    fs::write(exact_source.join("CON").join("COM1.txt"), b"nested").unwrap();
    compat::set_description(&source, "nul", "NUL comment", true).unwrap();
    compat::set_description(&source, "tail.", "dot comment", true).unwrap();
    compat::set_description(&ordinary, "sentinel", "ordinary comment", true).unwrap();
    let run = |op| {
        let (tx, rx) = mpsc::channel();
        run_with_options(
            op,
            tx,
            Arc::new(AtomicBool::new(false)),
            OperationOptions {
                use_descriptions: true,
                ..Default::default()
            },
        );
        rx.into_iter().collect::<Vec<_>>()
    };
    let assert_success = |events: &[Event]| {
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::Error { .. } | Event::Fatal(_))),
            "{events:?}"
        );
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Finished {
                cancelled: false,
                ..
            }
        )));
    };
    let forbidden = source.join("new").join("nested");
    let denied = run(Operation::Copy {
        sources: vec![source.clone()],
        destination: forbidden.clone(),
        move_files: false,
    });
    assert!(
        denied.iter().any(|e| matches!(e, Event::Fatal(_))),
        "{denied:?}"
    );
    assert!(!exact_source.join("new").exists());
    assert_success(&run(Operation::Copy {
        sources: vec![source.clone()],
        destination: target.clone(),
        move_files: false,
    }));
    let copied = exact_target.join("tree.");
    assert_eq!(fs::read(copied.join("nul")).unwrap(), [7; 54]);
    assert_eq!(fs::read(copied.join("tail")).unwrap(), b"ordinary tail");
    assert_eq!(fs::read(copied.join("tail.")).unwrap(), b"exact dot");
    assert_eq!(fs::read(copied.join("tail ")).unwrap(), b"exact space");
    assert_eq!(
        fs::read(copied.join("CON").join("COM1.txt")).unwrap(),
        b"nested"
    );
    let comments = compat::read_descriptions(&target.join("tree."), true).unwrap();
    assert_eq!(comments.get("nul").map(String::as_str), Some("NUL comment"));
    assert_eq!(
        comments.get("tail.").map(String::as_str),
        Some("dot comment")
    );
    // Same-volume move of a reserved-name file into an ordinary parent.
    assert_success(&run(Operation::Copy {
        sources: vec![source.join("nul")],
        destination: target.clone(),
        move_files: true,
    }));
    assert!(!exact_source.join("nul").exists());
    assert_eq!(fs::read(exact_target.join("nul")).unwrap(), [7; 54]);
    assert!(
        !compat::read_descriptions(&source, true)
            .unwrap()
            .contains_key("nul")
    );
    assert_eq!(
        compat::read_descriptions(&target, true)
            .unwrap()
            .get("nul")
            .map(String::as_str),
        Some("NUL comment")
    );
    // Rename away from the reserved name and retain its description.
    assert_success(&run(Operation::Rename {
        source: target.join("nul"),
        destination: target.join("restored.bin"),
    }));
    assert_eq!(fs::read(target.join("restored.bin")).unwrap(), [7; 54]);
    assert!(!exact_target.join("nul").exists());
    let comments = compat::read_descriptions(&target, true).unwrap();
    assert_eq!(
        comments.get("restored.bin").map(String::as_str),
        Some("NUL comment")
    );
    assert!(!comments.contains_key("nul"));
    assert_eq!(fs::read(ordinary.join("sentinel")).unwrap(), b"ordinary");
    assert_eq!(
        compat::read_descriptions(&ordinary, true)
            .unwrap()
            .get("sentinel")
            .map(String::as_str),
        Some("ordinary comment")
    );
    // Batch rename canonicalizes the exact special parent, not the alias.
    compat::apply_renames(&[source.join("tail.")], &["dot-renamed".into()]).unwrap();
    assert_eq!(
        fs::read(exact_source.join("dot-renamed")).unwrap(),
        b"exact dot"
    );
    assert_eq!(
        fs::read(exact_source.join("tail")).unwrap(),
        b"ordinary tail"
    );
    assert_eq!(
        compat::read_descriptions(&source, true)
            .unwrap()
            .get("dot-renamed")
            .map(String::as_str),
        Some("dot comment")
    );
    // The synchronous UI path also retains the exact source.
    assert_eq!(
        crate::names::move_file_path(&source.join("tail "), &source.join("space-renamed")),
        0
    );
    assert_eq!(
        fs::read(exact_source.join("space-renamed")).unwrap(),
        b"exact space"
    );
    assert_ne!(
        crate::names::move_file_path(&source.join("tail"), &source.join("nul")),
        0
    );
    assert_eq!(
        fs::read(exact_source.join("tail")).unwrap(),
        b"ordinary tail"
    );
    assert!(!exact_source.join("nul").exists());
}

#[cfg(windows)]
#[test]
fn literal_ntfs_conflicts_keep_distinct_nul_files_and_exact_snapshot() {
    let fixture = LiteralDeleteFixture::new();
    let source = fixture.root.join("source");
    let target = fixture.root.join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    let exact_source = fixture.exact.join("source").join("nul");
    let exact_target = fixture.exact.join("target").join("nul");
    fs::write(&exact_source, [7; 54]).unwrap();
    fs::write(&exact_target, [8; 19]).unwrap();
    fs::write(target.join("ordinary"), b"keep").unwrap();
    let copy = |destination: PathBuf, choice, moving, expected| {
        let (tx, rx) = mpsc::channel();
        let source = source.join("nul");
        let worker = std::thread::spawn(move || {
            run(
                Operation::Copy {
                    sources: vec![source],
                    destination,
                    move_files: moving,
                },
                tx,
                Arc::new(AtomicBool::new(false)),
            );
        });
        let mut conflicts = 0;
        while let Ok(event) = rx.recv_timeout(Duration::from_secs(10)) {
            match event {
                Event::Conflict {
                    snapshot, reply, ..
                } => {
                    conflicts += 1;
                    assert_eq!(snapshot.source.size, Some(54));
                    assert_eq!(snapshot.destination.size, Some(expected));
                    reply.send(choice).unwrap();
                }
                Event::Failure { reply, message, .. } => {
                    let _ = reply.send(false);
                    panic!("unexpected copy failure: {message}");
                }
                Event::Error { message, .. } | Event::Fatal(message) => panic!("{message}"),
                Event::Finished { cancelled, .. } => {
                    assert!(!cancelled);
                    break;
                }
                _ => {}
            }
        }
        worker.join().unwrap();
        assert_eq!(conflicts, 1);
    };
    // Two NUL files in different parents are a real conflict, not
    // a same-device/same-path no-op. Preserve the original source.
    copy(target.clone(), ConflictChoice::Overwrite, false, 19);
    assert_eq!(fs::read(&exact_source).unwrap(), [7; 54]);
    assert_eq!(fs::read(&exact_target).unwrap(), [7; 54]);
    // The same-folder branch must show the exact original size and
    // generate a safe new name rather than overwrite the source.
    copy(source.clone(), ConflictChoice::Rename, false, 54);
    assert_eq!(fs::read(source.join("nul (2)")).unwrap(), [7; 54]);
    assert_eq!(fs::read(&exact_source).unwrap(), [7; 54]);
    assert_eq!(fs::read(target.join("ordinary")).unwrap(), b"keep");
}

#[cfg(windows)]
#[test]
fn literal_ntfs_shred_overwrites_exact_objects_and_preserves_normal_alias() {
    let fixture = LiteralDeleteFixture::new();
    fs::write(fixture.exact.join("nul"), [7; 54]).unwrap();
    fs::write(fixture.root.join("tail"), b"ordinary").unwrap();
    fs::write(fixture.exact.join("tail."), b"special").unwrap();
    let events = fixture.run(Operation::Shred {
        sources: vec![fixture.root.join("nul"), fixture.root.join("tail.")],
    });
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::Error { .. } | Event::Fatal(_))),
        "{events:?}"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        Event::Finished {
            files: 2,
            bytes: 61,
            cancelled: false
        }
    )));
    assert!(!fixture.exact.join("nul").exists());
    assert!(!fixture.exact.join("tail.").exists());
    assert_eq!(fs::read(fixture.root.join("tail")).unwrap(), b"ordinary");
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);
}

#[cfg(windows)]
#[test]
fn literal_ntfs_replace_folder_verifies_both_exact_inventories() {
    for moving in [false, true] {
        let fixture = LiteralDeleteFixture::new();
        let source = fixture.root.join("tree");
        let destination = fixture.root.join("out");
        let target = destination.join("tree");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();
        let exact_source = fixture.exact.join("tree");
        let exact_target = fixture.exact.join("out").join("tree");
        fs::write(exact_source.join("nul"), [7; 54]).unwrap();
        fs::write(source.join("tail"), b"ordinary").unwrap();
        fs::write(exact_source.join("tail."), b"special").unwrap();
        fs::create_dir(exact_source.join("CON")).unwrap();
        fs::write(exact_source.join("CON").join("COM1.txt"), b"nested").unwrap();
        fs::write(exact_target.join("nul"), [3; 19]).unwrap();
        fs::write(exact_target.join("tail "), b"old").unwrap();
        fs::write(target.join("old"), b"old").unwrap();
        compat::set_description(&source, "nul", "exact comment", true).unwrap();
        compat::set_description(&source, "tail.", "dot comment", true).unwrap();
        let original_description = fs::read(source.join("descript.dat")).unwrap();
        let (tx, rx) = mpsc::channel();
        let s = source.clone();
        let d = destination.clone();
        let worker = std::thread::spawn(move || {
            run(
                Operation::Copy {
                    sources: vec![s],
                    destination: d,
                    move_files: moving,
                },
                tx,
                Arc::new(AtomicBool::new(false)),
            )
        });
        let mut errors = Vec::new();
        let mut conflicts = 0;
        for event in rx {
            match event {
                Event::Conflict { reply, .. } => {
                    conflicts += 1;
                    reply.send(ConflictChoice::ReplaceFolder).unwrap();
                }
                Event::Error { message, .. } | Event::Fatal(message) => errors.push(message),
                Event::Failure { message, reply, .. } => {
                    errors.push(message);
                    let _ = reply.send(false);
                }
                _ => {}
            }
        }
        worker.join().unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(conflicts, 1);
        assert_eq!(fs::read(exact_target.join("nul")).unwrap(), [7; 54]);
        assert_eq!(fs::read(exact_target.join("tail.")).unwrap(), b"special");
        assert_eq!(fs::read(target.join("tail")).unwrap(), b"ordinary");
        assert_eq!(
            fs::read(exact_target.join("CON").join("COM1.txt")).unwrap(),
            b"nested"
        );
        assert!(!exact_target.join("tail ").exists());
        assert!(!target.join("old").exists());
        assert_eq!(source.exists(), !moving);
        assert_eq!(
            compat::read_descriptions(&target, true)
                .unwrap()
                .get("nul")
                .map(String::as_str),
            Some("exact comment")
        );
        if moving {
            assert_eq!(
                fs::read(target.join("descript.dat")).unwrap(),
                original_description
            );
        }
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);
    }
}

#[cfg(windows)]
#[test]
fn literal_ntfs_nul_54_byte_file_and_parent_are_deleted() {
    let fixture = LiteralDeleteFixture::new();
    fs::create_dir(fixture.root.join("tree")).unwrap();
    let plain = fixture.root.join("tree/nul");
    let exact = fixture.exact.join("tree").join("nul");
    fs::write(&exact, [7; 54]).unwrap();
    assert_eq!(fs::metadata(&exact).unwrap().len(), 54);
    println!(
        "LEGACY_NUL_METADATA {:?}",
        fs::symlink_metadata(&plain).map(|m| m.len())
    );
    assert_eq!(literal_io_path(&plain).unwrap().as_ref(), exact);
    assert_eq!(delete_absolute(&plain).unwrap(), exact);
    let (protected, count) =
        inspect_protected_delete_items(&[fixture.root.join("tree")], &AtomicBool::new(false))
            .unwrap();
    assert!(protected.is_empty());
    assert_eq!(count, Some(2));
    let events = fixture.run(Operation::Delete {
        sources: vec![fixture.root.join("tree")],
        recycle: false,
    });
    assert!(
        !events.iter().any(|e| matches!(e, Event::Error { .. })),
        "{events:?}"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        Event::Finished {
            cancelled: false,
            files: 2,
            bytes: 54
        }
    )));
    assert!(!fixture.root.join("tree").exists());
}

#[cfg(windows)]
#[test]
fn literal_ntfs_delete_keeps_normal_alias_and_protected_other_nul() {
    let fixture = LiteralDeleteFixture::new();
    for name in ["a", "b", "CON"] {
        fs::create_dir(fixture.exact.join(name)).unwrap();
    }
    for name in ["a/nul", "b/nul", "tail", "tail.", "tail ", "CON/COM1.txt"] {
        let p = name
            .split('/')
            .fold(fixture.exact.clone(), |p, part| p.join(part));
        fs::write(p, name.as_bytes()).unwrap();
    }
    let keep = fixture.root.join("a/nul");
    let keep_exact = fixture.exact.join("a").join("nul");
    let mut permissions = fs::metadata(&keep_exact).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&keep_exact, permissions).unwrap();
    let (protected, count) = inspect_protected_delete_items(
        &[fixture.root.join("a"), fixture.root.join("b")],
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(count, Some(4));
    assert_eq!(protected.len(), 1);
    assert!(protected[0].1 & 1 != 0);
    assert!(delete_path_contains(&protected[0].0, &keep));
    assert!(!delete_path_contains(&fixture.root.join("b/nul"), &keep));
    let events = fixture.run(Operation::DeleteSkipping {
        sources: vec![fixture.root.join("a"), fixture.root.join("b")],
        skipped: vec![protected[0].0.clone()],
    });
    assert!(
        !events.iter().any(|e| matches!(e, Event::Error { .. })),
        "{events:?}"
    );
    assert_eq!(fs::read(&keep_exact).unwrap(), b"a/nul");
    assert!(!fixture.root.join("b").exists());
    assert!(!recycle_available(std::slice::from_ref(&keep)));
    assert!(recycle(&keep, &mut RecycleSession::default()).is_err());
    assert!(literal_io_path(Path::new(r"\\.\nul")).is_err());
    assert!(literal_io_path(Path::new("nul")).is_err());
    assert!(literal_io_path(Path::new(r"C:\folder\..\nul")).is_err());
    let events = fixture.run(Operation::Delete {
        sources: vec![
            fixture.root.join("tail."),
            fixture.root.join("tail "),
            fixture.root.join("CON"),
            keep,
        ],
        recycle: false,
    });
    assert!(
        !events.iter().any(|e| matches!(e, Event::Error { .. })),
        "{events:?}"
    );
    assert_eq!(fs::read(fixture.root.join("tail")).unwrap(), b"tail");
    assert!(!fixture.exact.join("tail.").exists());
    assert!(!fixture.exact.join("tail ").exists());
    assert!(!fixture.exact.join("CON").exists());
    assert!(!keep_exact.exists());
}

#[cfg(windows)]
#[test]
fn literal_ntfs_delete_description_cleanup_uses_exact_parent() {
    let fixture = LiteralDeleteFixture::new();
    let ordinary = fixture.root.join("folder");
    let special = fixture.exact.join("folder.");
    for directory in [&ordinary, &special] {
        fs::create_dir(directory).unwrap();
        fs::write(directory.join("leaf.txt"), b"leaf").unwrap();
        compat::set_description(directory, "leaf.txt", "comment", true).unwrap();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    run_with_options(
        Operation::Delete {
            sources: vec![fixture.root.join("folder.").join("leaf.txt")],
            recycle: false,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
        OperationOptions::default(),
    );
    let events: Vec<_> = rx.into_iter().collect();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::Error { .. } | Event::DeleteCommentWarning { .. })),
        "{events:?}"
    );
    assert!(!special.join("leaf.txt").exists());
    assert!(
        !compat::read_descriptions(&special, true)
            .unwrap()
            .contains_key("leaf.txt")
    );
    assert_eq!(fs::read(ordinary.join("leaf.txt")).unwrap(), b"leaf");
    assert_eq!(
        compat::read_descriptions(&ordinary, true)
            .unwrap()
            .get("leaf.txt")
            .map(String::as_str),
        Some("comment")
    );
}
#[test]
fn batch5581_network_recycle_never_reaches_windows_shell() {
    for p in [
        r"\\example.invalid\share\file",
        r"\\?\UNC\example.invalid\share\folder",
    ] {
        let path = Path::new(p);
        assert!(is_network_delete_path(path));
        assert!(!recycle_available(&[path.to_owned()]));
        assert!(
            recycle(path, &mut RecycleSession::default())
                .unwrap_err()
                .contains("confirmation")
        );
    }
}

#[cfg(windows)]
#[test]
fn normalized_containment_matches_legacy_for_copy_and_move_paths() {
    let paths = [
        r"C:\data",
        r"C:\data\x",
        r"C:\data2",
        r"c:\DATA\x",
        r"C:\data\..\other",
        r"C:\",
        r".\a",
        r".\a\..\b",
        "C:\\\u{00c9}",
        "C:\\\u{00e9}",
        r"\\server\share\folder",
        r"\\server\share\folder\item",
    ];
    for source in paths {
        for target in paths {
            let s = absolute(Path::new(source)).unwrap();
            let t = absolute(Path::new(target)).unwrap();
            let old_s = s.to_string_lossy().to_lowercase();
            let old_t = t.to_string_lossy().to_lowercase();
            let old = old_t.starts_with(&(old_s.trim_end_matches('\\').to_owned() + "\\"))
                || old_s.trim_end_matches('\\') == old_t.trim_end_matches('\\');
            assert_eq!(inside_absolute(&s, &t), old, "{source} -> {target}");
            assert_eq!(inside(Path::new(source), Path::new(target)).unwrap(), old);
        }
    }
}
#[cfg(windows)]
#[test]
fn path_guard_handles_verbatim_and_mapped_unc_aliases() {
    for (plain, extended, child) in [
        (r"C:\data", r"\\?\C:\data", r"\\?\C:\data\child"),
        (
            r"\\server\share\folder",
            r"\\?\UNC\server\share\folder",
            r"\\?\UNC\server\share\folder\child",
        ),
        (
            r"\\wsl.localhost\Ubuntu\tmp",
            r"\\?\UNC\wsl.localhost\Ubuntu\tmp",
            r"\\?\UNC\wsl.localhost\Ubuntu\tmp\child",
        ),
    ] {
        let (plain, extended, child) = (Path::new(plain), Path::new(extended), Path::new(child));
        assert!(same_transfer_path(plain, extended));
        assert!(inside_absolute(plain, child));
        assert!(inside_absolute(extended, child));
        assert!(same_or_inside(child, plain));
        assert!(delete_path_contains(child, extended));
        assert_eq!(operation_path_key(plain), operation_path_key(extended));
        for root in [plain, extended] {
            let roots = [root.to_owned()];
            assert!(DeleteSkipRoots::new(&roots).contains(child, true));
            assert!(DeleteSkipRoots::new(&roots).contains(child, false));
            assert!(ProgressSkipRoots::new(&roots).contains(child));
        }
    }
    assert_eq!(
        mapped_unc_guard_key(
            Path::new(r"X:\Folder\child"),
            Path::new(r"\\Server\Share\Root")
        )
        .as_deref(),
        Some(r"\\server\share\root\folder\child")
    );
    assert_eq!(
        mapped_unc_guard_key(
            Path::new(r"\\?\X:\Folder\child"),
            Path::new(r"\\?\UNC\Server\Share\Root")
        )
        .as_deref(),
        Some(r"\\server\share\root\folder\child")
    );
    assert!(mapped_unc_guard_key(Path::new(r"X:relative"), Path::new(r"\\server\share")).is_none());
    assert!(mapped_unc_guard_key(Path::new(r"X:\folder"), Path::new(r"C:\data")).is_none());
    assert!(!inside_absolute(
        Path::new(r"\\server\share\folder"),
        Path::new(r"\\?\UNC\server\share\folder2")
    ));
    assert!(inside_absolute(
        Path::new(r"C:\"),
        Path::new(r"\\?\C:\child")
    ));
}

#[cfg(windows)]
#[test]
fn verbatim_alias_recursive_copy_and_protected_delete_keep_original() {
    let root = tests::fixture();
    let source = root.join("source");
    fs::create_dir_all(source.join("keep")).unwrap();
    fs::write(source.join("keep/data.bin"), b"untouched").unwrap();
    fs::write(source.join("remove.bin"), b"remove").unwrap();
    let extended = fs::canonicalize(&source).unwrap();
    assert!(
        recursive_transfer(
            &source,
            &extended.join("new-dest"),
            Some(&extended.join("new-dest"))
        )
        .unwrap()
    );
    let (tx, rx) = mpsc::channel();
    run(
        Operation::Copy {
            sources: vec![source.clone()],
            destination: extended.join("new-dest"),
            move_files: false,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
    );
    assert!(rx.try_iter().any(|e| matches!(e, Event::Fatal(_))));
    assert!(!source.join("new-dest").exists());
    // Compare equivalent long-name spellings for lexical exclusions.
    // The preceding admission test also handles short-name aliases.
    let plain = PathBuf::from(extended.to_string_lossy().trim_start_matches(r"\\?\"));
    let (tx, rx) = mpsc::channel();
    run(
        Operation::DeleteSkipping {
            sources: vec![plain],
            skipped: vec![extended.join("keep")],
        },
        tx,
        Arc::new(AtomicBool::new(false)),
    );
    let events = rx.try_iter().collect::<Vec<_>>();
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
        )),
        "{events:?}"
    );
    assert_eq!(
        fs::read(source.join("keep/data.bin")).unwrap(),
        b"untouched"
    );
    assert!(!source.join("remove.bin").exists());
    fs::remove_dir_all(root).unwrap();
}
#[cfg(windows)]
#[test]
fn move_directory_handle_preserves_late_children_and_prevents_replacement() {
    let root = tests::fixture();
    let source = root.join("source");
    let replacement = root.join("renamed");
    fs::create_dir(&source).unwrap();
    let (directory, right) = open_move_directory(&source).unwrap();
    assert!(right.is_ok());
    let identity = file_object_identity(&directory).unwrap();
    assert_eq!(crate::native::folder_size_identity(&source), Some(identity));
    assert!(rename_new(&source, &replacement).is_err());
    assert!(!replacement.exists());
    fs::write(source.join("late.bin"), b"new child").unwrap();
    assert!(finish_transfer_source(directory, &source, right).is_err());
    assert_eq!(fs::read(source.join("late.bin")).unwrap(), b"new child");
    fs::remove_file(source.join("late.bin")).unwrap();
    let (directory, right) = open_move_directory(&source).unwrap();
    assert_eq!(file_object_identity(&directory), Some(identity));
    finish_transfer_source(directory, &source, right).unwrap();
    assert!(!source.exists());
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn same_volume_move_preserves_readonly_files_without_copy_delete_failure() {
    let p = tests::fixture();
    fs::create_dir(p.join("source")).unwrap();
    fs::write(p.join("source/a"), b"payload").unwrap();
    let mut permissions = fs::metadata(p.join("source/a")).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(p.join("source/a"), permissions).unwrap();
    let (tx, rx) = mpsc::channel();
    run(
        Operation::Copy {
            sources: vec![p.join("source")],
            destination: p.join("out"),
            move_files: true,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
    );
    let events: Vec<_> = rx.into_iter().collect();
    assert!(
        !events.iter().any(|e| matches!(e, Event::Error { .. })),
        "{events:?}"
    );
    assert!(!p.join("source").exists());
    assert_eq!(fs::read(p.join("out/source/a")).unwrap(), b"payload");
    assert!(
        fs::metadata(p.join("out/source/a"))
            .unwrap()
            .permissions()
            .readonly()
    );
    let mut permissions = fs::metadata(p.join("out/source/a")).unwrap().permissions();
    permissions.set_readonly(false);
    fs::set_permissions(p.join("out/source/a"), permissions).unwrap();
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn configured_copy_can_replace_readonly_target() {
    // Original FUN_004134e0: overwrite clears the destination attributes (0x20) and replaces it regardless of the setting (remreadonly).
    let p = tests::prepared();
    let mut permissions = fs::metadata(p.join("out/a")).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(p.join("out/a"), permissions).unwrap();
    let (tx, rx) = mpsc::channel();
    let source = p.join("in/a");
    let destination = p.join("out");
    let worker = std::thread::spawn(move || {
        run_with_options(
            Operation::Copy {
                sources: vec![source],
                destination,
                move_files: false,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
            OperationOptions {
                remove_read_only: false,
                use_descriptions: true,
                ..Default::default()
            },
        )
    });
    let mut errors = Vec::new();
    for event in rx {
        match event {
            Event::Conflict { reply, .. } => reply.send(ConflictChoice::Overwrite).unwrap(),
            Event::Error { message, .. } => errors.push(message),
            _ => {}
        }
    }
    worker.join().unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(fs::read(p.join("out/a")).unwrap(), b"new");
    assert!(
        !fs::metadata(p.join("out/a"))
            .unwrap()
            .permissions()
            .readonly()
    );
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn operation_options_clear_copied_readonly_and_disable_comment_writes() {
    let p = tests::prepared();
    fs::remove_file(p.join("out/a")).unwrap();
    compat::set_description(&p.join("in"), "a", "source note", true).unwrap();
    let mut permissions = fs::metadata(p.join("in/a")).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(p.join("in/a"), permissions).unwrap();
    let (tx, rx) = mpsc::channel();
    run_with_options(
        Operation::Copy {
            sources: vec![p.join("in/a")],
            destination: p.join("out"),
            move_files: false,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
        OperationOptions {
            remove_read_only: true,
            use_descriptions: false,
            ..Default::default()
        },
    );
    let events: Vec<_> = rx.into_iter().collect();
    assert!(
        !events.iter().any(|e| matches!(e, Event::Error { .. })),
        "{events:?}"
    );
    // Original FUN_00412b00: read-only clearing applies only when the source is a CD/DVD (GetDriveTypeW 5), so copying from a fixed disk keeps it.
    assert!(!on_optical_drive(&p.join("in/a")));
    assert!(
        fs::metadata(p.join("out/a"))
            .unwrap()
            .permissions()
            .readonly(),
        "a copy from a fixed disk keeps the read-only attribute"
    );
    let mut out_permissions = fs::metadata(p.join("out/a")).unwrap().permissions();
    out_permissions.set_readonly(false);
    fs::set_permissions(p.join("out/a"), out_permissions).unwrap();
    assert!(!p.join("out/descript.dat").exists());
    let mut permissions = fs::metadata(p.join("in/a")).unwrap().permissions();
    permissions.set_readonly(false);
    fs::set_permissions(p.join("in/a"), permissions).unwrap();
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn copy_move_delete_transfer_real_description_metadata() {
    let p = tests::prepared();
    compat::set_description(&p.join("in"), "a", "source note", true).unwrap();
    compat::set_description(&p.join("out"), "a", "old note", true).unwrap();
    tests::copy(&p, false, false, ConflictChoice::Overwrite);
    assert_eq!(
        compat::read_descriptions(&p.join("out"), true)
            .unwrap()
            .get("a")
            .unwrap(),
        "source note"
    );
    assert_eq!(
        compat::read_descriptions(&p.join("in"), true)
            .unwrap()
            .get("a")
            .unwrap(),
        "source note"
    );
    tests::copy(&p, true, false, ConflictChoice::Overwrite);
    assert!(
        !compat::read_descriptions(&p.join("in"), true)
            .unwrap()
            .contains_key("a")
    );
    let (tx, rx) = mpsc::channel();
    run(
        Operation::Delete {
            sources: vec![p.join("out/a")],
            recycle: false,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
    );
    let events: Vec<_> = rx.into_iter().collect();
    assert!(
        !events.iter().any(|e| matches!(e, Event::Error { .. })),
        "{events:?}"
    );
    assert!(
        !compat::read_descriptions(&p.join("out"), true)
            .unwrap()
            .contains_key("a")
    );
    fs::remove_dir_all(p).unwrap();
}
#[cfg(windows)]
#[test]
fn failed_replacement_with_junction_retains_original_tree_and_source() {
    let p = tests::fixture();
    fs::create_dir_all(p.join("source")).unwrap();
    fs::create_dir_all(p.join("outside")).unwrap();
    fs::create_dir_all(p.join("out/source")).unwrap();
    fs::write(p.join("outside/secret"), b"safe").unwrap();
    fs::write(p.join("out/source/old"), b"old").unwrap();
    let result = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(p.join("source").join("link"))
        .arg(p.join("outside"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let (tx, rx) = mpsc::channel();
    let source = p.join("source");
    let destination = p.join("out");
    let worker = std::thread::spawn(move || {
        run(
            Operation::Copy {
                sources: vec![source],
                destination,
                move_files: true,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        )
    });
    let mut error = false;
    for event in rx {
        match event {
            Event::Conflict { reply, .. } => reply.send(ConflictChoice::ReplaceFolder).unwrap(),
            Event::Error { .. } => error = true,
            _ => {}
        }
    }
    worker.join().unwrap();
    assert!(error);
    assert_eq!(fs::read(p.join("out/source/old")).unwrap(), b"old");
    assert_eq!(fs::read(p.join("outside/secret")).unwrap(), b"safe");
    assert!(p.join("source").exists());
    fs::remove_dir(p.join("source/link")).unwrap();
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn replace_folder_stages_all_content_before_swapping_old_tree() {
    let p = tests::fixture();
    fs::create_dir_all(p.join("source/nested")).unwrap();
    fs::create_dir_all(p.join("out/source")).unwrap();
    fs::write(p.join("source/nested/new"), b"new").unwrap();
    fs::write(p.join("out/source/old"), b"old").unwrap();
    let (tx, rx) = mpsc::channel();
    let source = p.join("source");
    let destination = p.join("out");
    let worker = std::thread::spawn(move || {
        run(
            Operation::Copy {
                sources: vec![source],
                destination,
                move_files: true,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        )
    });
    let mut errors = Vec::new();
    for event in rx {
        match event {
            Event::Conflict { reply, .. } => reply.send(ConflictChoice::ReplaceFolder).unwrap(),
            Event::Error { message, .. } => errors.push(message),
            _ => {}
        }
    }
    worker.join().unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert!(!p.join("source").exists());
    assert!(!p.join("out/source/old").exists());
    assert_eq!(fs::read(p.join("out/source/nested/new")).unwrap(), b"new");
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn replacement_link_groups_match_full_index_and_cancel() {
    let receipts: Vec<_> = (0..4097usize)
        .map(|i| ReplaceReceipt {
            relative: PathBuf::from(format!("entry-{i}")),
            identity: (1 + (i % 3) as u32, (i % 47) as u64, (i % 5) as u64),
            file: (i % 17 != 0).then_some((i as u64, None, None)),
        })
        .collect();
    let mut expected = ReplacementLinkGroups::new();
    for (index, receipt) in receipts.iter().enumerate() {
        if receipt.file.is_some() {
            expected.entry(receipt.identity).or_default().push(index);
        }
    }
    expected.retain(|_, group| group.len() > 1);
    let cancel = AtomicBool::new(false);
    assert_eq!(
        replacement_link_groups(&receipts, &cancel).unwrap(),
        expected
    );
    assert!(replacement_link_groups(&[], &cancel).unwrap().is_empty());
    cancel.store(true, Ordering::Relaxed);
    assert!(replacement_link_groups(&receipts, &cancel).is_err());
    assert!(replacement_link_groups(&[], &cancel).is_err());
}

#[test]
#[ignore = "isolated replacement-link index allocation A/B benchmark"]
fn replacement_link_index_allocation_ab() {
    use windows_sys::Win32::System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        Threading::GetCurrentProcess,
    };
    let memory = || {
        let mut m = PROCESS_MEMORY_COUNTERS_EX::default();
        m.cb = std::mem::size_of_val(&m) as u32;
        assert_ne!(
            unsafe {
                K32GetProcessMemoryInfo(
                    GetCurrentProcess(),
                    (&mut m as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
                    m.cb,
                )
            },
            0
        );
        (m.PrivateUsage, m.PeakPagefileUsage)
    };
    let count = 500_000usize;
    let receipts: Vec<_> = (0..count)
        .map(|i| ReplaceReceipt {
            relative: PathBuf::new(),
            identity: (1, (if i % 100 == 99 { i - 1 } else { i }) as u64 + 1, 1),
            file: Some((4096, None, None)),
        })
        .collect();
    let mode = std::env::var("NDR_REPLACE_LINK_INDEX_AB").unwrap();
    let before = memory();
    let started = Instant::now();
    let groups = match mode.as_str() {
        "full" => {
            let mut all = ReplacementLinkGroups::new();
            for (index, receipt) in receipts.iter().enumerate() {
                all.entry(receipt.identity).or_default().push(index);
            }
            all
        }
        "aliases" => replacement_link_groups(&receipts, &AtomicBool::new(false)).unwrap(),
        _ => panic!("unknown mode"),
    };
    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
    let after = memory();
    assert_eq!(groups.len(), if mode == "full" { 495_000 } else { 5_000 });
    assert_eq!(
        groups.values().filter(|group| group.len() == 2).count(),
        5_000
    );
    eprintln!(
        "REPLACE_LINK_INDEX mode={mode} entries={count} groups={} private_delta={} peak_commit_delta={} elapsed_ms={elapsed:.3}",
        groups.len(),
        after.0 as i64 - before.0 as i64,
        after.1 as i64 - before.1 as i64
    );
    std::hint::black_box(groups);
}

#[test]
#[ignore = "owned local large replacement tree, mixed hardlinks and exact byte verification"]
fn replacement_move_large_tree_contract() {
    let p = tests::fixture();
    struct Owned(PathBuf);
    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _owned = Owned(p.clone());
    let source = p.join("source");
    let destination = p.join("out");
    let target = destination.join("source");
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(&source).unwrap();
    fs::write(target.join("obsolete"), b"old target").unwrap();
    fs::hard_link(target.join("obsolete"), p.join("external-old")).unwrap();
    for dir in 0..32 {
        let folder = source.join(format!("dir-{dir:02}"));
        fs::create_dir(&folder).unwrap();
        for i in 0..256u32 {
            fs::write(
                folder.join(format!("file-{i:04}")),
                [dir as u8, (i % 251) as u8, (i >> 8) as u8],
            )
            .unwrap();
        }
        fs::hard_link(folder.join("file-0000"), folder.join("z-alias")).unwrap();
        fs::hard_link(
            folder.join("file-0000"),
            p.join(format!("external-{dir:02}")),
        )
        .unwrap();
    }
    let (tx, rx) = mpsc::channel();
    let s = source.clone();
    let started = Instant::now();
    let worker = std::thread::spawn(move || {
        run(
            Operation::Copy {
                sources: vec![s],
                destination,
                move_files: true,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        )
    });
    let mut errors = Vec::new();
    let mut finished = false;
    for event in rx {
        match event {
            Event::Conflict { reply, .. } => reply.send(ConflictChoice::ReplaceFolder).unwrap(),
            Event::Error { message, .. } | Event::Fatal(message) => errors.push(message),
            Event::Failure { .. } => errors.push("transfer failure".into()),
            Event::Finished { cancelled, .. } => {
                assert!(!cancelled);
                finished = true;
            }
            _ => {}
        }
    }
    worker.join().unwrap();
    let elapsed = started.elapsed();
    assert!(errors.is_empty(), "{errors:?}");
    assert!(finished && !source.exists());
    assert!(!target.join("obsolete").exists());
    assert_eq!(fs::read(p.join("external-old")).unwrap(), b"old target");
    assert_eq!(fs::read_dir(&target).unwrap().count(), 32);
    for dir in 0..32 {
        let folder = target.join(format!("dir-{dir:02}"));
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 257);
        for i in 0..256u32 {
            assert_eq!(
                fs::read(folder.join(format!("file-{i:04}"))).unwrap(),
                [dir as u8, (i % 251) as u8, (i >> 8) as u8]
            );
        }
        assert_eq!(fs::read(folder.join("z-alias")).unwrap(), [dir as u8, 0, 0]);
        assert_eq!(
            fs::read(p.join(format!("external-{dir:02}"))).unwrap(),
            [dir as u8, 0, 0]
        );
    }
    println!(
        "REPLACE_LARGE_TREE files=8224 dirs=32 external_aliases=33 elapsed_ms={:.3}",
        elapsed.as_secs_f64() * 1000.0
    );
}

#[test]
fn replacement_move_hardlinks_preserve_external_aliases() {
    replacement_move_hardlinks_case(false);
    replacement_move_hardlinks_case(true);
}
fn replacement_move_hardlinks_case(readonly: bool) {
    let p = tests::fixture();
    struct Owned(PathBuf);
    impl Drop for Owned {
        fn drop(&mut self) {
            for path in [
                "external-new",
                "external-old",
                "out/source/a",
                "out/source/b",
            ] {
                let path = self.0.join(path);
                if let Ok(meta) = fs::metadata(&path) {
                    let mut permissions = meta.permissions();
                    permissions.set_readonly(false);
                    let _ = fs::set_permissions(path, permissions);
                }
            }
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _owned = Owned(p.clone());
    let source = p.join("source");
    let destination = p.join("out");
    let target = destination.join("source");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&target).unwrap();
    fs::write(source.join("a"), b"new data").unwrap();
    fs::hard_link(source.join("a"), source.join("b")).unwrap();
    fs::hard_link(source.join("a"), p.join("external-new")).unwrap();
    fs::write(target.join("a"), b"old data").unwrap();
    fs::hard_link(target.join("a"), target.join("b")).unwrap();
    fs::hard_link(target.join("a"), p.join("external-old")).unwrap();
    if readonly {
        for path in [source.join("a"), target.join("a")] {
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_readonly(true);
            fs::set_permissions(path, permissions).unwrap();
        }
    }
    let (tx, rx) = mpsc::channel();
    let s = source.clone();
    let worker = std::thread::spawn(move || {
        run(
            Operation::Copy {
                sources: vec![s],
                destination,
                move_files: true,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
    });
    let mut errors = Vec::new();
    for event in rx {
        match event {
            Event::Conflict { reply, .. } => reply.send(ConflictChoice::ReplaceFolder).unwrap(),
            Event::Error { message, .. } => errors.push(message),
            Event::Fatal(message) => errors.push(message),
            _ => {}
        }
    }
    worker.join().unwrap();
    assert_eq!(fs::read(p.join("external-old")).unwrap(), b"old data");
    assert_eq!(fs::read(p.join("external-new")).unwrap(), b"new data");
    assert_eq!(fs::read(target.join("a")).unwrap(), b"new data");
    assert_eq!(fs::read(target.join("b")).unwrap(), b"new data");
    for path in [
        p.join("external-old"),
        p.join("external-new"),
        target.join("a"),
        target.join("b"),
    ] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().readonly(),
            readonly
        );
    }
    assert!(errors.is_empty(), "{errors:?}");
    assert!(!source.exists());
}
#[test]
fn replacement_move_checks_original_objects_and_both_published_trees() {
    struct Owned(PathBuf);
    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    for scenario in 0..8 {
        let owned = Owned(tests::fixture());
        let root = &owned.0;
        let source = root.join("source");
        let output = root.join("out");
        let target = output.join("source");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::create_dir(source.join("empty")).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(source.join("nested/data"), b"same data").unwrap();
        fs::write(source.join("zero"), b"").unwrap();
        fs::write(source.join("descript.dat"), b"orphan original comment\r\n").unwrap();
        fs::write(
            source.join("nested/descript.ion"),
            b"data nested description\r\n",
        )
        .unwrap();
        fs::write(target.join("old"), b"old target").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let outside = root.join("original-object");
        let s = source.clone();
        let o = output.clone();
        let worker = std::thread::spawn(move || {
            let mutation_cancel = worker_cancel.clone();
            let mutate = Box::new(
                move |source: &Path, target: &Path, third: &Path| match scenario {
                    1 => {
                        let file = source.join("nested/data");
                        let time = fs::metadata(&file).unwrap().modified().unwrap();
                        fs::rename(&file, &outside).unwrap();
                        fs::write(&file, b"same data").unwrap();
                        File::options()
                            .write(true)
                            .open(&file)
                            .unwrap()
                            .set_times(fs::FileTimes::new().set_modified(time))
                            .unwrap();
                    }
                    2 => fs::write(target.join("old"), b"new target").unwrap(),
                    3 => fs::write(source.join("late"), b"late child").unwrap(),
                    4 => {
                        let file = source.join("nested/data");
                        let time = fs::metadata(&file).unwrap().modified().unwrap();
                        fs::write(&file, b"new bytes").unwrap();
                        File::options()
                            .write(true)
                            .open(&file)
                            .unwrap()
                            .set_times(fs::FileTimes::new().set_modified(time))
                            .unwrap();
                    }
                    5 => {
                        let file = target.join("nested/data");
                        fs::rename(&file, &outside).unwrap();
                        fs::write(&file, b"same data").unwrap();
                    }
                    6 => fs::write(third.join("late"), b"late backup child").unwrap(),
                    7 => mutation_cancel.store(true, Ordering::Relaxed),
                    _ => {}
                },
            );
            if scenario <= 2 {
                REPLACE_BEFORE_PUBLISH.with(|hook| *hook.borrow_mut() = Some(mutate));
            } else {
                REPLACE_AFTER_PUBLISH.with(|hook| *hook.borrow_mut() = Some(mutate));
            }
            run(
                Operation::Copy {
                    sources: vec![s],
                    destination: o,
                    move_files: true,
                },
                tx,
                worker_cancel,
            );
        });
        let mut failed = false;
        for event in rx {
            match event {
                Event::Conflict { reply, .. } => reply.send(ConflictChoice::ReplaceFolder).unwrap(),
                Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_) => failed = true,
                _ => {}
            }
        }
        worker.join().unwrap();
        if scenario == 0 {
            assert!(!failed && !source.exists(), "normal replacement move");
        } else {
            assert!(
                failed || cancel.load(Ordering::Relaxed),
                "scenario {scenario}: change was not reported"
            );
            assert_eq!(
                fs::read(source.join("nested/data")).unwrap(),
                if scenario == 4 {
                    b"new bytes"
                } else {
                    b"same data"
                }
            );
            assert_eq!(
                fs::read(source.join("descript.dat")).unwrap(),
                b"orphan original comment\r\n"
            );
            assert_eq!(fs::metadata(source.join("zero")).unwrap().len(), 0);
        }
        if scenario == 1 {
            assert_eq!(
                fs::read(root.join("original-object")).unwrap(),
                b"same data"
            );
        }
        if (1..=2).contains(&scenario) {
            assert_eq!(
                fs::read(target.join("old")).unwrap(),
                if scenario == 2 {
                    b"new target"
                } else {
                    b"old target"
                }
            );
            assert!(!target.join("nested").exists());
        } else {
            assert_eq!(fs::read(target.join("nested/data")).unwrap(), b"same data");
            assert_eq!(
                fs::read(target.join("descript.dat")).unwrap(),
                b"orphan original comment\r\n"
            );
            assert_eq!(
                fs::read(target.join("nested/descript.ion")).unwrap(),
                b"data nested description\r\n"
            );
            assert!(target.join("empty").is_dir());
            assert!(!target.join("old").exists());
        }
        if scenario == 3 {
            assert_eq!(fs::read(source.join("late")).unwrap(), b"late child");
        }
        let backups: Vec<_> = fs::read_dir(&output)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir() && path != &target)
            .collect();
        if scenario >= 5 {
            assert_eq!(
                backups.len(),
                1,
                "scenario {scenario}: original destination backup"
            );
            assert_eq!(fs::read(backups[0].join("old")).unwrap(), b"old target");
            if scenario == 6 {
                assert_eq!(
                    fs::read(backups[0].join("late")).unwrap(),
                    b"late backup child"
                );
            }
        } else {
            assert!(
                backups.is_empty(),
                "scenario {scenario}: unexpected stage/backup"
            );
        }
        println!("REPLACEMENT_RACE_CASE {scenario} PASS");
    }
}

#[cfg(windows)]
#[test]
fn native_copy_preserves_all_three_raw_filetimes_and_bytes() {
    use std::os::windows::fs::MetadataExt;
    let root = tests::fixture();
    let src = root.join("source.bin");
    fs::write(&src, b"copy payload").unwrap();
    let file = fs::OpenOptions::new().write(true).open(&src).unwrap();
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    file.set_times(
        fs::FileTimes::new()
            .set_modified(time)
            .set_accessed(time + Duration::from_secs(42)),
    )
    .unwrap();
    drop(file);
    let expected = fs::metadata(&src).unwrap();
    let destination = root.join("dest");
    let (tx, rx) = mpsc::channel();
    run(
        Operation::Copy {
            sources: vec![src.clone()],
            destination: destination.clone(),
            move_files: false,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
    );
    let events = rx.into_iter().collect::<Vec<_>>();
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_)
        )),
        "{events:?}"
    );
    let target = destination.join("source.bin");
    let actual = fs::metadata(&target).unwrap();
    assert_eq!(actual.creation_time(), expected.creation_time());
    assert_eq!(actual.last_access_time(), expected.last_access_time());
    assert_eq!(actual.last_write_time(), expected.last_write_time());
    assert_eq!(fs::read(&src).unwrap(), fs::read(&target).unwrap());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn directory_copy_preserves_timestamps_and_children() {
    let p = tests::fixture();
    fs::create_dir_all(p.join("source/nested")).unwrap();
    fs::write(p.join("source/nested/data"), b"payload").unwrap();
    let before = fs::metadata(p.join("source")).unwrap();
    let (tx, rx) = mpsc::channel();
    run(
        Operation::Copy {
            sources: vec![p.join("source")],
            destination: p.join("out"),
            move_files: false,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
    );
    let events: Vec<_> = rx.into_iter().collect();
    assert!(
        !events.iter().any(|e| matches!(e, Event::Error { .. })),
        "{events:?}"
    );
    let after = fs::metadata(p.join("out/source")).unwrap();
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
    assert_eq!(before.created().unwrap(), after.created().unwrap());
    assert_eq!(
        fs::read(p.join("out/source/nested/data")).unwrap(),
        b"payload"
    );
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn cancellation_during_conflict_wait_preserves_both_files() {
    let p = tests::fixture();
    fs::create_dir(p.join("in")).unwrap();
    fs::create_dir(p.join("out")).unwrap();
    fs::write(p.join("in/a"), b"new").unwrap();
    fs::write(p.join("out/a"), b"old").unwrap();
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let source = p.join("in/a");
    let destination = p.join("out");
    let worker = std::thread::spawn(move || {
        run(
            Operation::Copy {
                sources: vec![source],
                destination,
                move_files: true,
            },
            tx,
            worker_cancel,
        )
    });
    // The totals (GetFileListToWork) come before the conflict question.
    let first = std::iter::from_fn(|| rx.recv_timeout(Duration::from_secs(2)).ok())
        .find(|e| !matches!(e, Event::Totals { .. }))
        .unwrap();
    assert!(matches!(first, Event::Conflict { .. }));
    cancel.store(true, Ordering::Relaxed);
    let mut finished = false;
    while let Ok(event) = rx.recv_timeout(Duration::from_secs(2)) {
        if matches!(
            event,
            Event::Finished {
                cancelled: true,
                ..
            }
        ) {
            finished = true;
            break;
        }
    }
    worker.join().unwrap();
    assert!(finished);
    assert_eq!(fs::read(p.join("out/a")).unwrap(), b"old");
    assert_eq!(fs::read(p.join("in/a")).unwrap(), b"new");
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn copy_preserves_hidden_and_modified_metadata() {
    let p = tests::fixture();
    fs::create_dir(p.join("in")).unwrap();
    fs::create_dir(p.join("out")).unwrap();
    let source = p.join("in/a");
    fs::write(&source, b"new").unwrap();
    let file = File::options().write(true).open(&source).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000))
        .unwrap();
    drop(file);
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetFileAttributesW(p: *const u16, attr: u32) -> i32;
        }
        let wide: Vec<_> = source.as_os_str().encode_wide().chain(Some(0)).collect();
        assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), 2 | 32) }, 0);
    }
    tests::copy(&p, false, false, ConflictChoice::Overwrite);
    let a = fs::metadata(source).unwrap();
    let b = fs::metadata(p.join("out/a")).unwrap();
    assert_eq!(a.modified().unwrap(), b.modified().unwrap());
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        assert_eq!(a.file_attributes() & 2, b.file_attributes() & 2);
    }
    fs::remove_dir_all(p).unwrap();
}

#[cfg(windows)]
#[test]
fn overwrite_revalidates_replaced_destination_and_cleans_stage() {
    let p = tests::fixture();
    fs::create_dir(p.join("in")).unwrap();
    fs::create_dir(p.join("out")).unwrap();
    let source = p.join("in/a");
    let target = p.join("out/a");
    fs::write(&source, b"source payload").unwrap();
    fs::write(&target, b"old target").unwrap();
    let (tx, rx) = mpsc::channel();
    let worker_source = source.clone();
    let worker_destination = p.join("out");
    let worker = std::thread::spawn(move || {
        BEFORE_OVERWRITE_REVALIDATION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|target: &Path| {
                let old = target.with_file_name("old-target");
                fs::rename(target, &old).unwrap();
                fs::write(target, b"replacement").unwrap();
            }));
        });
        run(
            Operation::Copy {
                sources: vec![worker_source],
                destination: worker_destination,
                move_files: true,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
    });
    let mut conflict = false;
    let mut error = false;
    for event in rx {
        match event {
            Event::Conflict { reply, .. } => {
                conflict = true;
                reply.send(ConflictChoice::Overwrite).unwrap();
            }
            Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. } => error = true,
            _ => {}
        }
    }
    worker.join().unwrap();
    assert!(conflict);
    assert!(
        error,
        "changed destination must fail instead of being overwritten"
    );
    assert_eq!(fs::read(&source).unwrap(), b"source payload");
    assert_eq!(fs::read(&target).unwrap(), b"replacement");
    assert_eq!(fs::read(p.join("out/old-target")).unwrap(), b"old target");
    assert!(
        fs::read_dir(p.join("out")).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".ndr-copy-")
        }),
        "failed validation must clean its stage"
    );
    fs::remove_dir_all(p).unwrap();
}

#[cfg(windows)]
#[test]
fn overwrite_revalidates_changed_metadata_of_observed_destination() {
    let p = tests::fixture();
    fs::create_dir(p.join("in")).unwrap();
    fs::create_dir(p.join("out")).unwrap();
    let source = p.join("in/a");
    let target = p.join("out/a");
    fs::write(&source, b"source payload").unwrap();
    fs::write(&target, b"old").unwrap();
    let (tx, rx) = mpsc::channel();
    let worker_source = source.clone();
    let worker_destination = p.join("out");
    let worker = std::thread::spawn(move || {
        BEFORE_OVERWRITE_REVALIDATION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|target: &Path| {
                fs::write(target, b"same file, changed metadata and length").unwrap();
            }));
        });
        run(
            Operation::Copy {
                sources: vec![worker_source],
                destination: worker_destination,
                move_files: true,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
    });
    let mut conflict = false;
    let mut error = false;
    for event in rx {
        match event {
            Event::Conflict { reply, .. } => {
                conflict = true;
                reply.send(ConflictChoice::Overwrite).unwrap();
            }
            Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. } => error = true,
            _ => {}
        }
    }
    worker.join().unwrap();
    assert!(conflict);
    assert!(
        error,
        "metadata changes after conflict must fail revalidation"
    );
    assert_eq!(fs::read(&source).unwrap(), b"source payload");
    assert_eq!(
        fs::read(&target).unwrap(),
        b"same file, changed metadata and length"
    );
    fs::remove_dir_all(p).unwrap();
}

#[cfg(windows)]
#[test]
fn move_directory_aborts_when_source_delete_right_is_denied() {
    let p = tests::fixture();
    let source = p.join("source");
    let target = p.join("out/source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("child.txt"), b"kept").unwrap();
    fs::create_dir_all(&target).unwrap();
    let (tx, rx) = mpsc::channel();
    let worker_source = source.clone();
    let worker_destination = p.join("out");
    let worker = std::thread::spawn(move || {
        FORCE_MOVE_DIRECTORY_DELETE_DENIED.with(|flag| flag.set(true));
        run(
            Operation::Copy {
                sources: vec![worker_source],
                destination: worker_destination,
                move_files: true,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
    });
    let mut conflict = false;
    let mut error = false;
    for event in rx {
        match event {
            Event::Conflict { reply, .. } => {
                conflict = true;
                reply.send(ConflictChoice::Overwrite).unwrap();
            }
            Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. } => error = true,
            _ => {}
        }
    }
    worker.join().unwrap();
    assert!(conflict);
    assert!(error);
    assert_eq!(fs::read(source.join("child.txt")).unwrap(), b"kept");
    assert!(!target.join("child.txt").exists());
    fs::remove_dir_all(p).unwrap();
}

#[cfg(windows)]
#[test]
fn overwrite_move_removes_readonly_source_after_commit() {
    let p = tests::fixture();
    fs::create_dir(p.join("in")).unwrap();
    fs::create_dir(p.join("out")).unwrap();
    let source = p.join("in/a");
    let target = p.join("out/a");
    fs::write(&source, b"new source").unwrap();
    fs::write(&target, b"old target").unwrap();
    let mut permissions = fs::metadata(&source).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&source, permissions).unwrap();

    let events = tests::copy(&p, true, false, ConflictChoice::Overwrite);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
        )),
        "{events:?}"
    );
    assert!(!source.exists());
    assert_eq!(fs::read(&target).unwrap(), b"new source");
    assert!(fs::metadata(&target).unwrap().permissions().readonly());

    let mut permissions = fs::metadata(&target).unwrap().permissions();
    permissions.set_readonly(false);
    fs::set_permissions(&target, permissions).unwrap();
    fs::remove_dir_all(p).unwrap();
}
