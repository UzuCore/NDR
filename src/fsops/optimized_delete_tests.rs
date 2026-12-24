use super::*;

#[cfg(windows)]
struct ProtectedScanFixture {
    root: PathBuf,
    attrs: Vec<PathBuf>,
    link: Option<PathBuf>,
    paths: Vec<PathBuf>,
    expected_count: u64,
}
#[cfg(windows)]
impl Drop for ProtectedScanFixture {
    fn drop(&mut self) {
        if let Some(link) = self.link.take() {
            let _ = fs::remove_dir(link);
        }
        for p in &self.attrs {
            let _ = crate::native::set_attributes(p, false, false);
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}
#[cfg(windows)]
fn protected_scan_fixture(leaves: usize, with_link: bool) -> ProtectedScanFixture {
    let root = super::tests::fixture();
    let mut fixture = ProtectedScanFixture {
        root: root.clone(),
        attrs: Vec::new(),
        link: None,
        paths: Vec::new(),
        expected_count: 0,
    };
    let selected = root.join("selection");
    fs::create_dir(&selected).unwrap();
    for i in 0..leaves {
        let p = selected.join(format!("file-{i:05}.bin"));
        fs::write(&p, (i as u64).to_le_bytes()).unwrap();
        if i % 7 == 0 || i % 13 == 0 {
            fixture.attrs.push(p.clone());
            crate::native::set_attributes(&p, i % 7 == 0, i % 13 == 0).unwrap();
        }
        fixture.paths.push(p);
        fixture.expected_count += 1;
        if i % 128 == 0 {
            let dir = selected.join(format!("folder-{i:05}"));
            fs::create_dir_all(dir.join("nested")).unwrap();
            fixture.attrs.push(dir.clone());
            crate::native::set_attributes(&dir, false, true).unwrap();
            let child = dir.join("nested/protected.bin");
            fs::write(&child, b"keep child").unwrap();
            fixture.attrs.push(child.clone());
            crate::native::set_attributes(&child, true, true).unwrap();
            fixture.paths.push(dir);
            fixture.expected_count += 3;
        }
    }
    if with_link {
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        let protected = outside.join("not-selected.txt");
        fs::write(&protected, b"outside").unwrap();
        fixture.attrs.push(protected.clone());
        crate::native::set_attributes(&protected, true, true).unwrap();
        let link = selected.join("junction");
        let output = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .output()
            .unwrap();
        assert!(output.status.success(), "junction fixture failed");
        fixture.link = Some(link.clone());
        fixture.paths.push(link);
        fixture.expected_count += 1;
    }
    fixture.paths.reverse();
    fixture
}

#[cfg(windows)]
#[test]
fn protected_parallel_scan_preserves_order_counts_aliases_and_links() {
    let fixture = protected_scan_fixture(160, true);
    let cancel = AtomicBool::new(false);
    let serial = inspect_protected_delete_items_using(&fixture.paths, &cancel, false).unwrap();
    let parallel = inspect_protected_delete_items(&fixture.paths, &cancel).unwrap();
    assert_eq!(parallel, serial);
    assert_eq!(parallel.1, Some(fixture.expected_count));
    assert!(
        !parallel
            .0
            .iter()
            .any(|(p, _)| p.file_name().is_some_and(|n| n == "not-selected.txt"))
    );
    assert!(
        parallel
            .0
            .iter()
            .any(|(p, _)| p.file_name().is_some_and(|n| n == "protected.bin"))
    );
    let shards = PROTECTED_SCAN_SHARDS.with(|n| n.get());
    println!(
        "PROTECTED_SCAN_CONTRACT shards={shards} roots={} count={}",
        fixture.paths.len(),
        fixture.expected_count
    );
    let mut paths = fixture.paths.clone();
    paths.push(fixture.paths.last().unwrap().clone());
    assert_eq!(
        inspect_protected_delete_items(&paths, &cancel),
        inspect_protected_delete_items_using(&paths, &cancel, false)
    );
    assert_eq!(
        inspect_protected_delete_items(&paths, &cancel).unwrap().1,
        None
    );
    let mut overlapping = fixture.paths.clone();
    overlapping.push(
        fixture
            .root
            .join("selection/folder-00000/nested/protected.bin"),
    );
    assert_eq!(
        inspect_protected_delete_items(&overlapping, &cancel),
        inspect_protected_delete_items_using(&overlapping, &cancel, false)
    );
    assert_eq!(
        inspect_protected_delete_items(&overlapping, &cancel)
            .unwrap()
            .1,
        None
    );
    let mut missing = fixture.paths.clone();
    missing.push(fixture.root.join("selection/missing.txt"));
    assert_eq!(
        inspect_protected_delete_items(&missing, &cancel),
        inspect_protected_delete_items_using(&missing, &cancel, false)
    );
    assert_eq!(
        inspect_protected_delete_items(&missing, &cancel).unwrap().1,
        None
    );
    cancel.store(true, Ordering::Relaxed);
    assert!(inspect_protected_delete_items(&fixture.paths, &cancel).is_none());
    assert_eq!(
        fs::read(fixture.root.join("outside/not-selected.txt")).unwrap(),
        b"outside"
    );
    for i in 0..160 {
        assert_eq!(
            fs::read(
                fixture
                    .root
                    .join("selection")
                    .join(format!("file-{i:05}.bin"))
            )
            .unwrap(),
            (i as u64).to_le_bytes()
        );
    }
    for p in &fixture.attrs {
        assert_ne!(crate::native::attributes(p).unwrap() & 7, 0);
    }
}

#[cfg(windows)]
#[test]
fn protected_scan_reports_completeness_separately_from_total() {
    let fixture = protected_scan_fixture(40, false);
    let cancel = AtomicBool::new(false);
    let scan = inspect_protected_delete_scan(&fixture.paths, &cancel).unwrap();
    assert!(scan.complete);
    assert_eq!(scan.total_items, Some(fixture.expected_count));
    assert_eq!(
        scan.items,
        inspect_protected_delete_items(&fixture.paths, &cancel)
            .unwrap()
            .0
    );

    let mut duplicate = fixture.paths.clone();
    duplicate.push(fixture.paths.last().unwrap().clone());
    let collision = inspect_protected_delete_scan(&duplicate, &cancel).unwrap();
    assert!(
        !collision.complete,
        "a visited-key collision is not a complete scan"
    );
    assert_eq!(collision.total_items, None);

    let mut missing = fixture.paths.clone();
    missing.push(fixture.root.join("selection/missing.txt"));
    let failed = inspect_protected_delete_scan(&missing, &cancel).unwrap();
    assert!(
        !failed.complete,
        "an unreadable or missing path is not a complete scan"
    );
    assert_eq!(failed.total_items, None);

    // Different parents make the total intentionally unavailable, but the
    // complete traversal must still be reported as complete.
    let left = fixture.root.join("left");
    let right = fixture.root.join("right");
    fs::create_dir(&left).unwrap();
    fs::create_dir(&right).unwrap();
    let a = left.join("a.txt");
    let b = right.join("b.txt");
    fs::write(&a, b"a").unwrap();
    fs::write(&b, b"b").unwrap();
    crate::native::set_attributes(&a, false, true).unwrap();
    crate::native::set_attributes(&b, false, true).unwrap();
    let overlapping = inspect_protected_delete_scan(&[a, b], &cancel).unwrap();
    assert!(overlapping.complete);
    assert_eq!(overlapping.total_items, None);
    assert_eq!(overlapping.items.len(), 2);
}

#[cfg(windows)]
#[test]
fn protected_scan_keeps_case_distinct_children_complete() {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    let root = super::tests::fixture();
    let enabled = fs::OpenOptions::new()
        .access_mode(
            windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES
                | windows_sys::Win32::Storage::FileSystem::FILE_WRITE_ATTRIBUTES,
        )
        .share_mode(
            windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ
                | windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE
                | windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE,
        )
        .custom_flags(
            windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS
                | windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
        )
        .open(&root)
        .is_ok_and(|handle| {
            let info: u32 = 1;
            unsafe {
                windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle(
                    handle.as_raw_handle(),
                    23, // FileCaseSensitiveInfo
                    (&info as *const u32).cast(),
                    std::mem::size_of::<u32>() as u32,
                ) != 0
            }
        });
    if !enabled
        || fs::create_dir(root.join("Foo")).is_err()
        || fs::create_dir(root.join("foo")).is_err()
    {
        eprintln!("case-sensitive fixture unavailable; helper assertions still ran");
        let _ = fs::remove_dir_all(&root);
        return;
    }
    fs::write(root.join("Foo/a.txt"), b"a").unwrap();
    fs::write(root.join("foo/b.txt"), b"b").unwrap();
    let cancel = AtomicBool::new(false);
    let scan = inspect_protected_delete_scan(std::slice::from_ref(&root), &cancel).unwrap();
    assert!(
        scan.complete,
        "case-distinct NTFS siblings must not be treated as a visited-key collision"
    );
    let _ = fs::remove_dir_all(&root);
}

#[cfg(windows)]
#[test]
#[ignore = "owned real protected-selection preflight A/B on confirmed fast storage"]
fn protected_parallel_scan_actual_ab_benchmark() {
    for size in [800, 3200] {
        let fixture = protected_scan_fixture(size, false);
        let cancel = AtomicBool::new(false);
        let parent = fixture.paths[0].parent().unwrap();
        assert!(crate::native::direct_disk_hint(parent));
        assert_eq!(
            crate::native::folder_size_media(parent),
            crate::native::FolderSizeMedia::Fast
        );
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..7 {
            let mut outputs = [None, None];
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = Instant::now();
                outputs[mode] =
                    inspect_protected_delete_items_using(&fixture.paths, &cancel, mode == 1);
                let ms = start.elapsed().as_secs_f64() * 1000.;
                let shards = PROTECTED_SCAN_SHARDS.with(|n| n.get());
                if mode == 1 {
                    assert!(shards >= 2)
                } else {
                    assert_eq!(shards, 0)
                };
                println!(
                    "PROTECTED_SCAN_AB roots={} round={round} mode={mode} shards={shards} ms={ms:.3}",
                    fixture.paths.len()
                );
                times[mode].push(ms);
            }
            assert_eq!(outputs[0], outputs[1]);
            assert_eq!(outputs[1].as_ref().unwrap().1, Some(fixture.expected_count));
        }
        for group in &mut times {
            group.sort_by(f64::total_cmp);
        }
        println!(
            "PROTECTED_SCAN_MEDIAN roots={} files={} old_ms={:.3} new_ms={:.3}",
            fixture.paths.len(),
            fixture.expected_count,
            times[0][3],
            times[1][3]
        );
    }
}

#[cfg(windows)]
#[test]
fn batch1620_wsl_unc_classification_and_cancel() {
    for p in [
        r"\\wsl$\Ubuntu\tmp\file",
        r"\\WSL.LOCALHOST\Ubuntu\tmp",
        r"\\?\UNC\wsl.localhost\Ubuntu\tmp",
    ] {
        assert!(is_wsl_unc(Path::new(p)), "{p}");
    }
    for p in [
        r"C:\wsl.localhost\tmp",
        r"\\wsl.localhost.other\Ubuntu\tmp",
        r"\\server\wsl$\tmp",
    ] {
        assert!(!is_wsl_unc(Path::new(p)), "{p}");
    }
    assert!(
        find_protected_delete_items_cancellable(
            &[PathBuf::from(r"\\wsl.localhost\Ubuntu\tmp")],
            &AtomicBool::new(true)
        )
        .is_none()
    );
}
#[cfg(windows)]
#[test]
#[ignore = "requires explicitly prepared, NDR-owned Ubuntu WSL fixture"]
fn batch1621_real_wsl_delete_fixture() {
    use std::os::windows::fs::MetadataExt;
    let root =
        PathBuf::from(std::env::var_os("NDR_WSL_DELETE_FIXTURE").expect("test fixture path"));
    assert!(is_wsl_unc(&root));
    assert_eq!(
        root.parent(),
        Some(Path::new(r"\\wsl.localhost\Ubuntu\tmp"))
    );
    assert!(
        root.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("ndr-delete-qa-")
    );
    assert_eq!(
        fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
        "ndr-owned-qa"
    );
    fn legacy_scan(p: &Path, out: &mut Vec<(PathBuf, u32)>) {
        let m = fs::symlink_metadata(p).unwrap();
        let flags = m.file_attributes() & 7;
        if flags != 0 {
            out.push((p.to_path_buf(), flags));
        }
        if m.is_dir() && !is_reparse(&m) {
            for e in fs::read_dir(p).unwrap() {
                legacy_scan(&e.unwrap().path(), out);
            }
        }
    }
    for name in ["a", "c"] {
        let path = root.join(name);
        let start = Instant::now();
        let mut old = vec![];
        legacy_scan(&path, &mut old);
        let old_ms = start.elapsed().as_secs_f64() * 1000.0;
        let start = Instant::now();
        let mut new = find_protected_delete_items(&[path]);
        let new_ms = start.elapsed().as_secs_f64() * 1000.0;
        old.sort();
        new.sort();
        assert_eq!(old, new);
        println!(
            "PROTECTION {name} old_ms={old_ms:.3} new_ms={new_ms:.3} items={}",
            new.len()
        );
    }
    for (name, wsl) in [("a", false), ("b", true)] {
        let path = root.join(name);
        let mut expected = vec![];
        legacy_scan(&path, &mut expected);
        assert_eq!(fs::read_dir(path.join("nested")).unwrap().count(), 12);
        for i in 0..12 {
            let children = path.join("nested").join(i.to_string());
            assert_eq!(fs::read_dir(&children).unwrap().count(), 40);
            for j in 0..40 {
                let p = children.join(format!("file-{j:03}.txt"));
                let m = fs::symlink_metadata(&p).unwrap();
                assert!(m.is_file() && !is_reparse(&m));
                assert_eq!(fs::read(&p).unwrap(), b"qa");
            }
        }
        let (events, _rx) = mpsc::channel();
        let mut j = Job {
            events,
            cancel: Arc::new(AtomicBool::new(false)),
            files: 0,
            bytes: 0,
            descriptions: Default::default(),
            transfers: vec![],
            deleted_descriptions: None,
            options: OperationOptions::default(),
            language: None,
            last_copy_progress: None,
            last_progress: None,
            copy_buffer: vec![],
            verify_buffer: vec![],
            skipped_count: 0,
            wsl_single_root_totals: false,
            inventory: None,
            published_inventory: None,
        };
        let start = Instant::now();
        let result = j.delete_filtered_listed(
            &path,
            &DeleteSkipRoots::new(&[]),
            0,
            false,
            None,
            wsl,
            InventoryEntry::Unknown,
        );
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        println!(
            "DELETE {name} optimized={wsl} ms={ms:.3} files={} bytes={} result={result:?}",
            j.files, j.bytes
        );
        assert_eq!(result.unwrap(), Disposition::Deleted);
        assert_eq!((j.files, j.bytes), (494, 960));
        assert!(!path.exists());
    }
    let d = root.join("d");
    assert_eq!(fs::read_dir(d.join("nested")).unwrap().count(), 12);
    for i in 0..12 {
        let children = d.join("nested").join(i.to_string());
        assert_eq!(fs::read_dir(&children).unwrap().count(), 40);
        for j in 0..40 {
            let p = children.join(format!("file-{j:03}.txt"));
            let m = fs::symlink_metadata(&p).unwrap();
            assert!(m.is_file() && !is_reparse(&m));
            assert_eq!(fs::read(&p).unwrap(), b"qa");
        }
    }
    let (tx, rx) = mpsc::channel();
    let started = Instant::now();
    run(
        Operation::Delete {
            sources: vec![d.clone()],
            recycle: false,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
    );
    let events: Vec<_> = rx.try_iter().collect();
    println!(
        "NATIVE_DELETE ms={:.3} events={events:?}",
        started.elapsed().as_secs_f64() * 1000.0
    );
    assert!(matches!(
        events.last(),
        Some(Event::Finished {
            cancelled: false,
            files: 494,
            bytes: 960
        })
    ));
    assert!(!d.exists());
    assert!(!events.iter().any(|e| matches!(
        e,
        Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
    )));
    let c = root.join("c");
    let keep = c.join("keep.txt");
    let (tx, rx) = mpsc::channel();
    run(
        Operation::DeleteSkipping {
            sources: vec![c.clone()],
            skipped: vec![keep.clone()],
        },
        tx,
        Arc::new(AtomicBool::new(false)),
    );
    let events: Vec<_> = rx.try_iter().collect();
    println!("SKIP_EVENTS {events:?}");
    assert_eq!(fs::read_to_string(&keep).unwrap(), "keep");
    assert_eq!(
        fs::read_to_string(root.join("protected-target/sentinel.txt")).unwrap(),
        "keep"
    );
    assert!(!c.join("ordinary.txt").exists());
    assert!(!c.join("link").exists());
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
        )),
        "{events:?}"
    );
    assert!(
        fs::read_dir(&c)
            .unwrap()
            .all(|e| e.unwrap().file_name() == "keep.txt")
    );
    let cancelled = root.join("cancelled");
    let (tx, rx) = mpsc::channel();
    run(
        Operation::Delete {
            sources: vec![cancelled.clone()],
            recycle: false,
        },
        tx,
        Arc::new(AtomicBool::new(true)),
    );
    assert!(matches!(
        rx.try_iter().last(),
        Some(Event::Finished {
            cancelled: true,
            files: 0,
            ..
        })
    ));
    assert_eq!(
        fs::read_to_string(cancelled.join("keep.txt")).unwrap(),
        "keep"
    );
}
#[cfg(windows)]
#[test]
fn batch1625_wsl_operation_keys_and_case_distinct_delete_skips() {
    let a = Path::new(r"\\wsl$\Ubuntu\tmp\Case");
    let b = Path::new(r"\\wsl.localhost\ubuntu\tmp\Case\file");
    assert!(same_or_inside(b, a));
    assert!(delete_path_contains(b, a));
    assert!(!delete_path_contains(
        Path::new(r"\\wsl.localhost\Ubuntu\tmp\case\file"),
        a
    ));
    assert!(inside_absolute(a, b));
    assert!(same_transfer_path(
        a,
        Path::new(r"\\?\UNC\wsl.localhost\Ubuntu\tmp\Case")
    ));
    assert!(!inside_absolute(
        a,
        Path::new(r"\\wsl.localhost\Ubuntu\tmp\Case2")
    ));
    let share = Path::new(r"\\wsl.localhost\Ubuntu\");
    assert!(inside_absolute(
        share,
        Path::new(r"\\wsl.localhost\Ubuntu\tmp")
    ));
    assert!(inside_absolute(share, Path::new(r"\\wsl$\Ubuntu\tmp")));
    assert!(!inside_absolute(
        share,
        Path::new(r"\\wsl.localhost\Other\tmp")
    ));
    assert!(crate::native::folder_paths_related(a, b));
    assert!(!crate::native::folder_paths_related(
        a,
        Path::new(r"\\wsl.localhost\Ubuntu\tmp\Case2")
    ));
}
#[cfg(windows)]
#[test]
#[ignore = "requires explicitly prepared NDR-owned Ubuntu WSL I/O fixture"]
fn batch1626_real_wsl_file_processing() {
    let root = PathBuf::from(std::env::var_os("NDR_WSL_IO_FIXTURE").expect("test fixture path"));
    assert_eq!(
        root.parent(),
        Some(Path::new(r"\\wsl.localhost\Ubuntu\tmp"))
    );
    assert!(
        root.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("ndr-wsl-io-qa-")
    );
    assert_eq!(
        fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
        "ndr-wsl-io-owned-qa"
    );
    fn sample_tree(root: &Path) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for i in 0..20 {
            let d = root.join("nested").join(i.to_string());
            assert_eq!(fs::read_dir(&d).unwrap().count(), 12);
            for j in 0..12 {
                let p = d.join(format!("file-{j:03}.txt"));
                let m = fs::symlink_metadata(&p).unwrap();
                assert!(m.is_file() && !is_reparse(&m));
                let bytes = fs::read(&p).unwrap();
                assert_eq!(bytes, format!("{i}:{j}:").repeat(20).as_bytes());
                out.push(bytes);
            }
        }
        out
    }
    let source = root.join("legacy");
    let expected = sample_tree(&source);
    let total = expected.iter().map(|v| v.len() as u64).sum::<u64>();
    let old = root.join("dest-old/legacy");
    let new = root.join("dest-new/native");
    assert!(!old.exists() && !new.exists());
    let (events, _rx) = mpsc::channel();
    let mut j = Job {
        events,
        cancel: Arc::new(AtomicBool::new(false)),
        files: 0,
        bytes: 0,
        descriptions: Default::default(),
        transfers: vec![],
        deleted_descriptions: None,
        options: OperationOptions::default(),
        language: None,
        last_copy_progress: None,
        last_progress: None,
        copy_buffer: vec![],
        verify_buffer: vec![],
        skipped_count: 0,
        wsl_single_root_totals: false,
        inventory: None,
        published_inventory: None,
    };
    let start = Instant::now();
    assert!(
        j.copy_depth_impl(&source, &old, false, 0, false, false, &mut None)
            .unwrap()
    );
    let old_ms = start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!((j.files, j.bytes), (240, total));
    let (tx, rx) = mpsc::channel();
    let start = Instant::now();
    run(
        Operation::Copy {
            sources: vec![root.join("native")],
            destination: root.join("dest-new"),
            move_files: false,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
    );
    let new_ms = start.elapsed().as_secs_f64() * 1000.0;
    let events = rx.try_iter().collect::<Vec<_>>();
    assert!(
        matches!(events.last(),Some(Event::Finished{cancelled:false,files:240,bytes}) if *bytes==total),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
        )),
        "{events:?}"
    );
    assert_eq!(sample_tree(&old), expected);
    assert_eq!(sample_tree(&new), expected);
    assert_eq!(sample_tree(&root.join("native")), expected);
    assert_eq!(sample_tree(&source), expected);
    println!("WSL_COPY old_ms={old_ms:.3} new_ms={new_ms:.3} files=240 bytes={total}");
    let cancel = AtomicBool::new(false);
    let path = root.join("size-tree");
    let start = Instant::now();
    let old = crate::tools::folder_size_summary_known_directory(&path, &cancel, false).unwrap();
    let old_ms = start.elapsed().as_secs_f64() * 1000.0;
    let start = Instant::now();
    let n = crate::wsl_delete::try_size(&path, &cancel)
        .expect("native size supported")
        .unwrap();
    let new_ms = start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(
        (n.files, n.bytes, n.folders),
        (old.files, old.total_bytes, old.folders)
    );
    assert_eq!((n.files, n.bytes, n.folders), (240, total, 22));
    println!(
        "WSL_SIZE old_ms={old_ms:.3} new_ms={new_ms:.3} files={} folders={}",
        n.files, n.folders
    );
    let summary = crate::tools::folder_size_summary(&[path], &cancel).unwrap();
    assert_eq!(
        (summary.files, summary.total_bytes, summary.folders),
        (240, total, 22)
    );
    let source = root.join("move-me");
    let target = root.join("moved");
    assert!(!target.exists());
    let alias = PathBuf::from(source.to_string_lossy().replacen(
        r"\\wsl.localhost\",
        r"\\wsl$\",
        1,
    ));
    let start = Instant::now();
    let outcome = crate::wsl_delete::try_transfer(&alias, &target, true, true, &cancel, |_| Ok(()))
        .expect("native move supported")
        .unwrap();
    assert_eq!(outcome.state, "moved");
    assert!(!source.exists());
    assert_eq!(
        fs::read_to_string(target.join("Keep Case.txt")).unwrap(),
        "move sentinel"
    );
    println!("WSL_MOVE ms={:.3}", start.elapsed().as_secs_f64() * 1000.0);
    let source = root.join("native");
    let target = root.join("dest-other");
    assert!(matches!(
        crate::wsl_delete::try_transfer(&source, &target, false, true, &cancel, |_| Ok(())),
        Some(Err(_))
    ));
    assert_eq!(
        fs::read_to_string(target.join("collision")).unwrap(),
        "unchanged"
    );
    assert!(
        crate::wsl_delete::try_transfer(
            &root.join("description-source"),
            &root.join("desc-copy"),
            false,
            true,
            &cancel,
            |_| Ok(())
        )
        .is_none()
    );
    assert!(!root.join("desc-copy").exists());
    assert!(matches!(
        crate::wsl_delete::try_transfer(
            &root.join("link-source"),
            &root.join("link-copy"),
            false,
            true,
            &cancel,
            |_| Ok(())
        ),
        Some(Err(_))
    ));
    assert!(!root.join("link-copy").exists());
    let source = root.join("cancel-source");
    let target = root.join("cancel-copy");
    let stop = AtomicBool::new(false);
    let mut saw_progress = false;
    let result = crate::wsl_delete::try_transfer(&source, &target, false, true, &stop, |notice| {
        if let crate::wsl_delete::Notice::Progress { .. } = notice {
            saw_progress = true;
            stop.store(true, Ordering::Relaxed);
        }
        Ok(())
    });
    assert!(saw_progress);
    assert!(stop.load(Ordering::Relaxed));
    assert_eq!(fs::read_dir(&source).unwrap().count(), 1800);
    match result {
        Some(Err(_)) => assert!(!target.exists()),
        Some(Ok(out)) => {
            assert_eq!(out.files, 1800);
            assert_eq!(fs::read_dir(&target).unwrap().count(), 1800);
        }
        None => panic!("native cancellation path unsupported"),
    }
    assert!(!fs::read_dir(&root).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".ndr-wsl-copy-")
    }));
    println!(
        "WSL_CANCEL committed={} source_intact=true stage_clean=true",
        target.exists()
    );
}
#[cfg(windows)]
#[test]
#[ignore = "requires explicitly prepared NDR-owned WSL fixture"]
fn batch5881_wsl_delete_completion_matches_actual_result() {
    let root = PathBuf::from(std::env::var_os("NDR_WSL_IO_FIXTURE").unwrap());
    assert_eq!(
        root.parent(),
        Some(Path::new(r"\\wsl.localhost\Ubuntu\tmp"))
    );
    assert!(
        root.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("ndr-wsl-io-qa-")
    );
    assert_eq!(
        fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
        "ndr-wsl-io-owned-qa"
    );
    for with_desc in [false, true] {
        let dir = root.join(format!("delete-popup-{with_desc}"));
        fs::create_dir(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        let keep = dir.join("keep.txt");
        fs::write(&a, b"a").unwrap();
        fs::write(&b, b"bb").unwrap();
        fs::write(&keep, b"keep").unwrap();
        if with_desc {
            for (name, note) in [
                ("a.txt", "first"),
                ("b.txt", "second"),
                ("keep.txt", "preserve"),
            ] {
                compat::set_description(&dir, name, note, false).unwrap();
            }
        }
        let before = crate::native::folder_size_identity(&dir);
        let (tx, rx) = mpsc::channel();
        run(
            Operation::Delete {
                sources: vec![a.clone(), b.clone()],
                recycle: false,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        let events = rx.into_iter().collect::<Vec<_>>();
        let after = crate::native::folder_size_identity(&dir);
        println!(
            "DELETE_POPUP with_desc={with_desc} before={before:?} after={after:?} events={events:?}"
        );
        assert!(!a.exists() && !b.exists());
        assert_eq!(fs::read(&keep).unwrap(), b"keep");
        let errors = events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_)
                )
            })
            .count();
        let desc_ok = !with_desc
            || compat::read_descriptions(&dir, false)
                .is_ok_and(|m| m.len() == 1 && m.get("keep.txt").is_some_and(|s| s == "preserve"));
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(errors, 0, "unexpected deletion popup: {events:?}");
        assert!(
            desc_ok,
            "description cleanup did not preserve remaining metadata"
        );
        assert!(matches!(
            events.last(),
            Some(Event::Finished {
                cancelled: false,
                files: 2,
                bytes: 3
            })
        ));
    }
    // An invalid comment-file path must not be classified as a
    // deletion failure once the selected object has been removed.
    let dir = root.join("delete-popup-invalid-comment");
    fs::create_dir(&dir).unwrap();
    let metadata = dir.join("descript.dat");
    fs::create_dir(&metadata).unwrap();
    fs::write(metadata.join("keep"), b"metadata object preserved").unwrap();
    let path = dir.join("owned.txt");
    fs::write(&path, b"owned").unwrap();
    let (tx, rx) = mpsc::channel();
    run(
        Operation::Delete {
            sources: vec![path.clone()],
            recycle: false,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
    );
    let events = rx.into_iter().collect::<Vec<_>>();
    println!(
        "DELETE_POPUP invalid_comment source_exists={} events={events:?}",
        path.exists()
    );
    assert!(!path.exists());
    assert_eq!(
        fs::read(metadata.join("keep")).unwrap(),
        b"metadata object preserved"
    );
    fs::remove_dir_all(dir).unwrap();
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_)
        )),
        "{events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::DeleteCommentWarning { .. }))
            .count(),
        1
    );
    assert!(matches!(
        events.last(),
        Some(Event::Finished {
            cancelled: false,
            files: 1,
            bytes: 5
        })
    ));
}
#[cfg(windows)]
#[test]
#[ignore = "requires explicitly prepared WSL size fixture"]
fn batch1627_adaptive_wsl_folder_sizes() {
    let root = PathBuf::from(std::env::var_os("NDR_WSL_IO_FIXTURE").unwrap());
    assert_eq!(
        root.parent(),
        Some(Path::new(r"\\wsl.localhost\Ubuntu\tmp"))
    );
    assert_eq!(
        fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
        "ndr-wsl-io-owned-qa"
    );
    let stop = AtomicBool::new(false);
    for (name, files, folders, bytes) in [
        ("size-tree", 240, 22, 22400),
        ("size-large", 1200, 601, 9600),
    ] {
        let path = root.join(name);
        let t = Instant::now();
        let old = crate::tools::folder_size_summary_known_directory(&path, &stop, false).unwrap();
        let old_ms = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        let new = crate::tools::folder_size_summary(&[path], &stop).unwrap();
        let new_ms = t.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(
            (old.files, old.folders, old.total_bytes),
            (files, folders, bytes)
        );
        assert_eq!(
            (new.files, new.folders, new.total_bytes),
            (files, folders, bytes)
        );
        assert!(new.errors.is_empty());
        println!(
            "WSL_ADAPTIVE {name} old_ms={old_ms:.3} new_ms={new_ms:.3} native={}",
            new.link_overflow
        );
        if name == "size-large" {
            assert!(new.link_overflow, "large scan must choose native path");
        }
    }
}
#[test]
fn permanent_delete_coalesces_progress_and_preserves_final_counts() {
    let root = std::env::temp_dir().join(format!(
        "ndr-delete-budget-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("files")).unwrap();
    for i in 0..320 {
        fs::write(root.join("files").join(format!("{i:04}.txt")), b"data").unwrap();
    }
    let (tx, rx) = mpsc::channel();
    let start = Instant::now();
    run(
        Operation::Delete {
            sources: vec![root.join("files")],
            recycle: false,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
    );
    let events: Vec<_> = rx.try_iter().collect();
    let count = events
        .iter()
        .filter(|e| matches!(e, Event::Progress { .. }))
        .count();
    assert!(
        count > 0 && count as u128 <= start.elapsed().as_millis() / 40 + 1,
        "{count}"
    );
    assert!(matches!(
        events.last(),
        Some(Event::Finished {
            cancelled: false,
            files: 321,
            bytes: 1280
        })
    ));
    assert!(!root.join("files").exists());
    fs::remove_dir_all(root).unwrap();
}
