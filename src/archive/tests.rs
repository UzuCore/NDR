use super::*;
use std::{fs, time::SystemTime};
pub(super) fn fixture() -> PathBuf {
    // Add a sequence number so parallel tests that get the same time value do not share a folder.
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let p = std::env::temp_dir().join(format!(
        "ndr-archive-{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::create_dir_all(&p).unwrap();
    p
}
fn batch_process_count() -> usize {
    ARCHIVE_PROCESS_COUNT.with(|n| n.get())
}

#[test]
fn first_volume_preserves_unicode_and_native_spelling() {
    let root = fixture();
    for stem in [
        "\u{d55c}\u{212a}",
        "\u{0130}\u{2699}",
        "\u{1f600}\u{212a}",
        "MiXeD",
    ] {
        for (first, second) in [
            (format!("{stem}.part1.rar"), format!("{stem}.PART2.RAR")),
            (format!("{stem}.zip"), format!("{stem}.Z02")),
            (format!("{stem}.7z.001"), format!("{stem}.7z.002")),
        ] {
            let first = root.join(first);
            let second = root.join(second);
            fs::write(&first, b"first").unwrap();
            fs::write(&second, b"second").unwrap();
            assert_eq!(first_volume_path(&second), first);
            assert_eq!(fs::read(&first).unwrap(), b"first");
            fs::remove_file(&first).unwrap();
            assert_eq!(first_volume_path(&second), second);
        }
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_move_rejects_changed_destination_during_conflict_prompt() {
    let root = fixture();
    let cancel = AtomicBool::new(false);
    let source = root.join("file.bin");
    fs::write(&source, b"original").unwrap();
    let archive = root.join("target.zip");
    create(std::slice::from_ref(&source), &archive, None, &cancel).unwrap();
    fs::write(&source, b"move source").unwrap();
    let external = root.join("external");
    fs::create_dir(&external).unwrap();
    fs::write(external.join("file.bin"), b"external edit").unwrap();
    fs::write(external.join("new.bin"), b"external new file").unwrap();
    let replacement = root.join("replacement.zip");
    create(
        &[external.join("file.bin"), external.join("new.bin")],
        &replacement,
        None,
        &cancel,
    )
    .unwrap();
    let expected = fs::read(&replacement).unwrap();
    let mut called = false;
    let error = move_entries_with(
        &archive,
        "",
        std::slice::from_ref(&source),
        None,
        &cancel,
        &mut |_, _, _| {
            fs::copy(&replacement, &archive).unwrap();
            called = true;
            AddConflict::Merge
        },
    )
    .unwrap_err();
    assert!(called);
    assert!(
        error.contains("Archive source changed during staged edit"),
        "{error}"
    );
    assert_eq!(fs::read(&archive).unwrap(), expected);
    assert_eq!(fs::read(&source).unwrap(), b"move source");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_revision_detects_same_length_and_restored_write_time() {
    let root = fixture();
    let path = root.join("revision.zip");
    fs::write(&path, b"original").unwrap();
    let revision = archive_edit_revision(&path).unwrap();
    assert!(
        revision.change_time.is_some(),
        "fixture volume must report change time"
    );
    let time = filetime::FileTime::from_last_modification_time(&fs::metadata(&path).unwrap());
    std::thread::sleep(Duration::from_millis(25));
    fs::write(&path, b"modified").unwrap();
    filetime::set_file_mtime(&path, time).unwrap();
    let after = archive_edit_revision(&path).unwrap();
    assert_eq!(after.len, revision.len);
    assert_eq!(after.modified, revision.modified);
    assert_eq!(after.identity, revision.identity);
    assert_ne!(after.change_time, revision.change_time);
    assert!(verify_archive_edit_revision(&path, &revision).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"modified");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn same_archive_transfer_rejects_renamed_ancestor_and_retries_partial_move() {
    for extension in ["zip", "7z", "tar"] {
        let root = fixture();
        let cancel = AtomicBool::new(false);
        let source = root.join("source");
        let receive = root.join("receive");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(receive.join("b")).unwrap();
        fs::write(source.join("a.txt"), b"source A").unwrap();
        fs::write(receive.join("a.txt"), b"destination A").unwrap();
        fs::write(receive.join("b/sub.txt"), b"source B").unwrap();
        let archive = root.join(format!("transfer.{extension}"));
        create(&[source, receive], &archive, None, &cancel).unwrap();
        let keys = vec!["source/a.txt".into(), "receive/b/sub.txt".into()];
        let revision = archive_edit_revision(&archive).unwrap();
        let stage = root.join("stage");
        extract_entries(
            &archive,
            &stage,
            &keys,
            None,
            &cancel,
            &mut |_, _| ConflictChoice::Cancel,
            &mut |_, _| None,
            &mut |_, _, _| {},
        )
        .unwrap();
        let paths = [stage.join("a.txt"), stage.join("sub.txt")];
        let before = fs::read(&archive).unwrap();
        // Original destinations are disjoint, but renaming a conflict
        // to "b" would replace an ancestor of another selected source.
        let error = transfer_entries_within_archive(
            &archive,
            "receive/",
            &paths,
            &keys,
            &revision,
            None,
            &cancel,
            &mut |_, _, _| AddConflict::Rename("b".into()),
            true,
        )
        .unwrap_err();
        assert!(
            error.contains("overlaps its source"),
            "{extension}: {error}"
        );
        assert_eq!(fs::read(&archive).unwrap(), before);
        let (skipped, updated) = transfer_entries_within_archive(
            &archive,
            "receive/",
            &paths,
            &keys,
            &revision,
            None,
            &cancel,
            &mut |_, _, _| AddConflict::Skip,
            true,
        )
        .unwrap();
        assert_eq!(skipped, [paths[0].clone()]);
        let updated = updated.expect("published revision for partial move");
        verify_archive_edit_revision(&archive, &updated).unwrap();
        let entries = list_cancel(&archive, None, &cancel).unwrap();
        let index = ExistingArchiveIndex::new(&entries);
        assert!(index.find(&keys[0]).is_some());
        assert!(index.find(&keys[1]).is_none());
        assert!(index.find("receive/sub.txt").is_some());
        let (skipped, _) = transfer_entries_within_archive(
            &archive,
            "receive/",
            &paths[..1],
            &keys[..1],
            &updated,
            None,
            &cancel,
            &mut |_, _, _| AddConflict::Rename("new-a.txt".into()),
            true,
        )
        .unwrap();
        assert!(skipped.is_empty());
        let out = root.join("out");
        let entries = list_cancel(&archive, None, &cancel).unwrap();
        assert!(ExistingArchiveIndex::new(&entries).find(&keys[0]).is_none());
        extract_entries(
            &archive,
            &out,
            &["receive".into()],
            None,
            &cancel,
            &mut |_, _| ConflictChoice::Cancel,
            &mut |_, _| None,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!(
            fs::read(out.join("receive/a.txt")).unwrap(),
            b"destination A"
        );
        assert_eq!(
            fs::read(out.join("receive/new-a.txt")).unwrap(),
            b"source A"
        );
        assert_eq!(fs::read(out.join("receive/sub.txt")).unwrap(), b"source B");
        println!("SAME_ARCHIVE_ATOMIC_MOVE {extension} partial_retry=verified");
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn archive_move_preserves_late_edits_and_new_children() {
    for edit in [false, true] {
        let root = fixture();
        let cancel = AtomicBool::new(false);
        let folder = root.join("folder");
        fs::create_dir(&folder).unwrap();
        let original = folder.join("original.bin");
        fs::write(&original, b"before").unwrap();
        let original_time =
            filetime::FileTime::from_last_modification_time(&fs::metadata(&original).unwrap());
        let trigger = root.join("trigger.bin");
        fs::write(&trigger, b"trigger").unwrap();
        let zip = root.join("target.zip");
        create(std::slice::from_ref(&trigger), &zip, None, &cancel).unwrap();
        let mut called = false;
        let result = move_entries_with(
            &zip,
            "",
            &[folder.clone(), trigger.clone()],
            None,
            &cancel,
            &mut |source, _, _| {
                assert_eq!(source, &trigger);
                called = true;
                // The first source has already been copied into the
                // archive snapshot, but has not yet been published.
                fs::write(folder.join("new.bin"), b"not archived").unwrap();
                if edit {
                    fs::write(&original, b"edited").unwrap();
                    filetime::set_file_mtime(&original, original_time).unwrap();
                }
                AddConflict::Skip
            },
        );
        assert!(called);
        let error = result.unwrap_err();
        assert!(
            error.contains("Archive committed; source removal incomplete"),
            "{error}"
        );
        assert_eq!(fs::read(folder.join("new.bin")).unwrap(), b"not archived");
        assert_eq!(fs::read(&trigger).unwrap(), b"trigger");
        if edit {
            assert_eq!(fs::read(&original).unwrap(), b"edited");
        } else {
            assert!(!original.exists());
        }
        let out = root.join("out");
        extract_entries(
            &zip,
            &out,
            &["folder".into()],
            None,
            &cancel,
            &mut |_, _| ConflictChoice::Overwrite,
            &mut |_, _| None,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!(
            fs::read(out.join("folder/original.bin")).unwrap(),
            b"before"
        );
        assert!(!out.join("folder/new.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn archive_move_verified_tree_and_skipped_merge() {
    let root = fixture();
    let cancel = AtomicBool::new(false);
    let seed = root.join("seed");
    fs::create_dir_all(seed.join("folder")).unwrap();
    fs::write(seed.join("folder/conflict.txt"), b"archive old").unwrap();
    let zip = root.join("target.zip");
    create(&[seed.join("folder")], &zip, None, &cancel).unwrap();
    let source = root.join("folder");
    fs::create_dir_all(source.join("nested")).unwrap();
    fs::write(source.join("conflict.txt"), b"source").unwrap();
    fs::write(source.join("nested/new.txt"), b"new").unwrap();
    let skipped = move_entries_with(
        &zip,
        "",
        std::slice::from_ref(&source),
        None,
        &cancel,
        &mut |_, entry, _| {
            if entry.is_dir {
                AddConflict::Merge
            } else {
                AddConflict::Skip
            }
        },
    )
    .unwrap();
    assert_eq!(skipped, [source.join("conflict.txt")]);
    assert_eq!(fs::read(source.join("conflict.txt")).unwrap(), b"source");
    assert_eq!(fs::read(source.join("nested/new.txt")).unwrap(), b"new");
    // Rename the entire source root at the next conflict, verifying
    // that its unchanged nested objects and empty parents are removed.
    move_entries_with(
        &zip,
        "",
        std::slice::from_ref(&source),
        None,
        &cancel,
        &mut |_, _, _| AddConflict::Rename("moved".into()),
    )
    .unwrap();
    assert!(!source.exists());
    let out = root.join("out");
    extract_entries(
        &zip,
        &out,
        &["moved".into()],
        None,
        &cancel,
        &mut |_, _| ConflictChoice::Overwrite,
        &mut |_, _| None,
        &mut |_, _, _| {},
    )
    .unwrap();
    assert_eq!(fs::read(out.join("moved/conflict.txt")).unwrap(), b"source");
    assert_eq!(fs::read(out.join("moved/nested/new.txt")).unwrap(), b"new");
    assert_eq!(
        fs::read(seed.join("folder/conflict.txt")).unwrap(),
        b"archive old"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch393_solid_and_zip_decode_once_with_exact_data() {
    let root = fixture();
    let src = root.join("inputs");
    fs::create_dir_all(src.join("left/nested")).unwrap();
    fs::create_dir_all(src.join("right/empty")).unwrap();
    for i in 0..32 {
        fs::write(
            src.join(format!("left/nested/file-{i:03}.bin")),
            vec![i as u8; 4096],
        )
        .unwrap();
    }
    fs::write(src.join("right/ leading.txt"), b"leading").unwrap();
    fs::write(src.join("right/@literal.txt"), b"literal").unwrap();
    let cancel = AtomicBool::new(false);
    for ext in ["7z", "zip"] {
        let archive = root.join(format!("solid.{ext}"));
        create(
            &[src.join("left"), src.join("right")],
            &archive,
            None,
            &cancel,
        )
        .unwrap();
        let original = fs::read(&archive).unwrap();
        let out = root.join(format!("all-{ext}"));
        let before = batch_process_count();
        let mut steps = Vec::new();
        extract_entries(
            &archive,
            &out,
            &[],
            None,
            &cancel,
            &mut |_, _| ConflictChoice::Cancel,
            &mut |_, _| panic!("unexpected password"),
            &mut |done, total, _| steps.push((done, total)),
        )
        .unwrap();
        assert_eq!(
            batch_process_count() - before,
            2,
            "one listing and one decoder: {ext}"
        );
        assert!(steps.windows(2).all(|w| w[0].0 <= w[1].0));
        assert_eq!(steps.last().unwrap().0, steps.last().unwrap().1);
        assert!(out.join("right/empty").is_dir());
        for i in 0..32 {
            assert_eq!(
                fs::read(out.join(format!("left/nested/file-{i:03}.bin"))).unwrap(),
                vec![i as u8; 4096]
            );
        }
        assert_eq!(
            fs::read(out.join("right/ leading.txt")).unwrap(),
            b"leading"
        );
        assert_eq!(
            fs::read(out.join("right/@literal.txt")).unwrap(),
            b"literal"
        );
        let picked = root.join(format!("picked-{ext}"));
        let before = batch_process_count();
        extract_entries(
            &archive,
            &picked,
            &[
                "LEFT/NESTED".into(),
                "right/ leading.txt".into(),
                "right/@literal.txt".into(),
            ],
            None,
            &cancel,
            &mut |_, _| ConflictChoice::Cancel,
            &mut |_, _| None,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!(batch_process_count() - before, 2, "one selected-set decode");
        assert!(!picked.join("left").exists() && !picked.join("right").exists());
        assert_eq!(
            fs::read(picked.join("nested/file-031.bin")).unwrap(),
            vec![31u8; 4096]
        );
        assert_eq!(fs::read(picked.join(" leading.txt")).unwrap(), b"leading");
        assert_eq!(fs::read(picked.join("@literal.txt")).unwrap(), b"literal");
        assert_eq!(fs::read(&archive).unwrap(), original);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch397_prepared_listing_reuse_and_cancel_preserve_existing_data() {
    let root = fixture();
    let src = root.join("payload");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("one"), b"one").unwrap();
    fs::write(src.join("two"), b"two").unwrap();
    let archive = root.join("a.7z");
    let cancel = AtomicBool::new(false);
    create(&[src], &archive, None, &cancel).unwrap();
    let before = batch_process_count();
    let plan = prepare_extraction(&archive, None, &cancel, &mut |_, _| None, None).unwrap();
    assert!(plan.single_root_folder());
    #[cfg(windows)]
    assert!(fs::OpenOptions::new().write(true).open(&archive).is_err());
    let dest = root.join("out");
    fs::create_dir_all(dest.join("payload")).unwrap();
    fs::write(dest.join("payload/one"), b"old").unwrap();
    let result = extract_prepared_with_locale(
        plan,
        &dest,
        &[],
        &cancel,
        &mut |_, _| ConflictChoice::Overwrite,
        &mut |_, _| None,
        &mut |_, _, _| {},
        &mut |percent, _, _| {
            if percent == 0 {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        },
        false,
        None,
    );
    assert!(result.is_err());
    assert_eq!(
        batch_process_count() - before,
        1,
        "cancel before decode; no second listing"
    );
    assert_eq!(fs::read(dest.join("payload/one")).unwrap(), b"old");
    assert!(!dest.join("payload/two").exists());
    cancel.store(false, std::sync::atomic::Ordering::Relaxed);
    let before = batch_process_count();
    let plan = prepare_extraction(&archive, None, &cancel, &mut |_, _| None, None).unwrap();
    let mut counts = Vec::new();
    let mut percentages = Vec::new();
    extract_prepared_with_locale(
        plan,
        &dest,
        &[],
        &cancel,
        &mut |_, _| ConflictChoice::Overwrite,
        &mut |_, _| None,
        &mut |n, t, _| counts.push((n, t)),
        &mut |p, _, _| percentages.push(p),
        false,
        None,
    )
    .unwrap();
    assert_eq!(batch_process_count() - before, 2);
    assert_eq!(counts.first().unwrap().0, 0);
    assert_eq!(counts.last(), Some(&(3, 3)));
    assert_eq!(percentages.last(), Some(&100));
    assert_eq!(fs::read(dest.join("payload/one")).unwrap(), b"one");
    fs::remove_dir_all(root).unwrap();
}

/// Controlled A/B runs in the GitHub Windows runner (not in parallel
/// with the test suite). Assertions concern correctness/launch count,
/// never timing thresholds on a potentially noisy hosted machine.
#[test]
#[ignore = "Opt-in archive performance comparison on an idle machine or CI"]
fn batch398_archive_decoder_benchmark() {
    use std::time::Instant;
    let root = fixture();
    let input = root.join("payload");
    fs::create_dir(&input).unwrap();
    let files = 96usize;
    for i in 0..files {
        let data: Vec<u8> = (0..16384)
            .map(|n| ((n * 31 + i * 17) % 251) as u8)
            .collect();
        fs::write(input.join(format!("f{i:03}.bin")), data).unwrap();
    }
    let cancel = AtomicBool::new(false);
    for ext in ["7z", "zip"] {
        let archive = root.join(format!("sample.{ext}"));
        let mut cmd = command().unwrap();
        cmd.current_dir(&root)
            .args(["a", "-y", "-sccUTF-8", "-mx=3"])
            .arg(format!("-t{ext}"));
        if ext == "7z" {
            cmd.arg("-ms=on");
        }
        cmd.arg("--").arg(&archive).arg("payload");
        execute(cmd, &cancel).unwrap();
        let original = fs::read(&archive).unwrap();
        for round in 0..3 {
            let order = if round % 2 == 0 {
                ["legacy", "bulk", "direct"]
            } else {
                ["direct", "bulk", "legacy"]
            };
            for mode in order {
                let out = root.join(format!("bench-{ext}-{round}-{mode}"));
                let before = batch_process_count();
                let start = Instant::now();
                if mode == "direct" {
                    fs::create_dir(&out).unwrap();
                    let mut cmd = command().unwrap();
                    cmd.args(["x", "-y", "-sccUTF-8", "-snl-", "-spd", "-bso0"])
                        .arg(format!("-o{}", out.display()))
                        .arg("--")
                        .arg(&archive);
                    execute(cmd, &cancel).unwrap();
                } else {
                    ARCHIVE_TEST_FORCE_INDIVIDUAL.with(|flag| flag.set(mode == "legacy"));
                    extract_entries(
                        &archive,
                        &out,
                        &[],
                        None,
                        &cancel,
                        &mut |_, _| ConflictChoice::Cancel,
                        &mut |_, _| None,
                        &mut |_, _, _| {},
                    )
                    .unwrap();
                    ARCHIVE_TEST_FORCE_INDIVIDUAL.with(|flag| flag.set(false));
                }
                let ms = start.elapsed().as_secs_f64() * 1000.;
                let launches = batch_process_count() - before;
                assert_eq!(
                    launches,
                    match mode {
                        "legacy" => files + 1,
                        "bulk" => 2,
                        _ => 1,
                    }
                );
                for i in 0..files {
                    let name = format!("f{i:03}.bin");
                    assert_eq!(
                        fs::read(out.join("payload").join(&name)).unwrap(),
                        fs::read(input.join(name)).unwrap()
                    );
                }
                assert_eq!(fs::read(&archive).unwrap(), original);
                println!(
                    "NDR_ARCHIVE_BENCH format={ext} round={round} mode={mode} files={files} launches={launches} ms={ms:.3}"
                );
                fs::remove_dir_all(out).unwrap();
            }
        }
    }
    // Creation: compare the previous snapshot path with guarded direct
    // inputs, retaining listing and full archive CRC tests in both.
    let single = root.join("single.bin");
    let mut x = 0x12345678u32;
    let data: Vec<u8> = (0..16 * 1024 * 1024)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect();
    fs::write(&single, &data).unwrap();
    let options = crate::commands::ArchiveOptions {
        extension: "7z".into(),
        level: 1,
        password: String::new(),
        volume_bytes: None,
        recursive: true,
        append: false,
    };
    for round in 0..3 {
        let order = if round % 2 == 0 {
            ["snapshot", "direct"]
        } else {
            ["direct", "snapshot"]
        };
        for mode in order {
            ARCHIVE_TEST_FORCE_SNAPSHOT.with(|flag| flag.set(mode == "snapshot"));
            let out = root.join(format!("create-{round}-{mode}.7z"));
            let before = batch_process_count();
            let start = Instant::now();
            create_configured(std::slice::from_ref(&single), &out, &options, &cancel).unwrap();
            let ms = start.elapsed().as_secs_f64() * 1000.;
            let launches = batch_process_count() - before;
            ARCHIVE_TEST_FORCE_SNAPSHOT.with(|flag| flag.set(false));
            let unpack = root.join(format!("verify-{round}-{mode}"));
            extract(&out, &unpack, None, &cancel).unwrap();
            assert_eq!(fs::read(unpack.join("single.bin")).unwrap(), data);
            assert_eq!(fs::read(&single).unwrap(), data);
            assert_eq!(launches, 3, "creation, listing, CRC test");
            println!(
                "NDR_ARCHIVE_CREATE_BENCH round={round} mode={mode} bytes={} launches={launches} ms={ms:.3}",
                data.len()
            );
            fs::remove_dir_all(unpack).unwrap();
            fs::remove_file(out).unwrap();
        }
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch399_new_folder_publish_never_merges_into_a_racing_target() {
    let root = fixture();
    fs::write(root.join("data"), b"data").unwrap();
    fs::write(root.join("second"), b"two").unwrap();
    let archive = root.join("a.zip");
    let cancel = AtomicBool::new(false);
    create(
        &[root.join("data"), root.join("second")],
        &archive,
        None,
        &cancel,
    )
    .unwrap();
    let dest = available_extract_folder(&root, "out").unwrap();
    assert!(!dest.exists());
    let plan = prepare_extraction(&archive, None, &cancel, &mut |_, _| None, None).unwrap();
    let result = extract_prepared_with_locale(
        plan,
        &dest,
        &[],
        &cancel,
        &mut |_, _| panic!("must not merge"),
        &mut |_, _| None,
        &mut |_, _, _| {},
        &mut |percent, _, _| {
            if percent == 0 && !dest.exists() {
                fs::create_dir(&dest).unwrap();
                fs::write(dest.join("foreign"), b"foreign").unwrap();
            }
        },
        true,
        None,
    );
    assert!(result.is_err());
    assert_eq!(fs::read(dest.join("foreign")).unwrap(), b"foreign");
    assert!(!dest.join("data").exists());
    let next = available_extract_folder(&root, "out").unwrap();
    assert_eq!(next, root.join("out(2)"));
    let plan = prepare_extraction(&archive, None, &cancel, &mut |_, _| None, None).unwrap();
    extract_prepared_with_locale(
        plan,
        &next,
        &[],
        &cancel,
        &mut |_, _| panic!("no collision"),
        &mut |_, _| None,
        &mut |_, _, _| {},
        &mut |_, _, _| {},
        true,
        None,
    )
    .unwrap();
    assert_eq!(fs::read(next.join("data")).unwrap(), b"data");
    assert_eq!(fs::read(next.join("second")).unwrap(), b"two");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch399_uniform_password_zip_uses_one_decoder_after_prompt() {
    let root = fixture();
    let source = root.join("encrypted");
    fs::create_dir(&source).unwrap();
    for i in 0..8 {
        fs::write(source.join(format!("f{i}")), vec![i as u8; 32]).unwrap();
    }
    let archive = root.join("encrypted.zip");
    let cancel = AtomicBool::new(false);
    create(&[source], &archive, Some("secret123"), &cancel).unwrap();
    let mut asked = 0;
    let before = batch_process_count();
    let dest = root.join("out");
    extract_entries(
        &archive,
        &dest,
        &[],
        None,
        &cancel,
        &mut |_, _| ConflictChoice::Cancel,
        &mut |_, key| {
            assert!(key.is_some());
            asked += 1;
            Some("secret123".into())
        },
        &mut |_, _, _| {},
    )
    .unwrap();
    assert_eq!(asked, 1);
    assert_eq!(batch_process_count() - before, 2);
    for i in 0..8 {
        assert_eq!(
            fs::read(dest.join(format!("encrypted/f{i}"))).unwrap(),
            vec![i as u8; 32]
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch394_selection_owner_preserves_distinct_parent_projection() {
    let entries = vec![
        ArchiveEntry {
            key: "A/first.txt".into(),
            is_dir: false,
            size: 1,
            size_known: true,
            modified: None,
        },
        ArchiveEntry {
            key: "A/B/second.txt".into(),
            is_dir: false,
            size: 2,
            size_known: true,
            modified: None,
        },
    ];
    let (entries, wanted, placed) = select_extraction_entries(
        entries,
        &["a/first.txt".into(), "a/b/second.txt".into()],
        &AtomicBool::new(false),
        None,
    )
    .unwrap();
    assert_eq!(placed, ["first.txt", "second.txt"]);
    assert_eq!(
        selected_root_moves(&entries, &wanted, &AtomicBool::new(false)).unwrap(),
        [
            ("A/B/second.txt".into(), "second.txt".into()),
            ("A/first.txt".into(), "first.txt".into())
        ]
    );
}

#[test]
fn batch7801_archive_projection_matches_reference_unicode_components_and_cancellation() {
    let entries = vec![
        ArchiveEntry {
            key: "\u{0130}/\u{039f}\u{03a3}/One.txt".into(),
            is_dir: false,
            size: 1,
            size_known: true,
            modified: None,
        },
        ArchiveEntry {
            key: "\u{0130}\\\u{039f}\u{03a3}\\Sub/Two.txt".into(),
            is_dir: false,
            size: 2,
            size_known: true,
            modified: None,
        },
    ];
    let cancel = AtomicBool::new(false);
    let (entries, wanted, placed) = select_extraction_entries(
        entries,
        &["\u{0130}/\u{039f}\u{03a3}".into()],
        &cancel,
        None,
    )
    .unwrap();
    let expected: Vec<_> = entries
        .iter()
        .map(|e| {
            e.key
                .replace('\\', "/")
                .split('/')
                .skip(1)
                .collect::<Vec<_>>()
                .join("/")
        })
        .collect();
    assert_eq!(placed, expected);
    assert_eq!(
        selected_root_moves(&entries, &wanted, &cancel).unwrap()[0].0,
        "\u{0130}/\u{039f}\u{03a3}"
    );
    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(extraction_manifest(&entries, &cancel).is_err());
    assert!(selected_root_moves(&entries, &wanted, &cancel).is_err());
}
#[test]
#[ignore = "explicit selection projection benchmark"]
fn batch7801_archive_projection_benchmark() {
    let names: Vec<_> = (0..100_000)
        .map(|i| format!("root/subfolder/selected/nested/\u{0130}/File-{i:07}.TXT"))
        .collect();
    for trial in 0..4 {
        let reference = || {
            names
                .iter()
                .map(|p| p.split('/').skip(2).collect::<Vec<_>>().join("/"))
                .collect::<Vec<_>>()
        };
        let candidate = || {
            names
                .iter()
                .map(|p| member_suffix(p, 2).to_owned())
                .collect::<Vec<_>>()
        };
        let (old, new, before, after) = if trial % 2 == 0 {
            let t = std::time::Instant::now();
            let old = reference();
            let before = t.elapsed();
            let t = std::time::Instant::now();
            let new = candidate();
            let after = t.elapsed();
            (old, new, before, after)
        } else {
            let t = std::time::Instant::now();
            let new = candidate();
            let after = t.elapsed();
            let t = std::time::Instant::now();
            let old = reference();
            let before = t.elapsed();
            (old, new, before, after)
        };
        assert_eq!(old, new);
        println!(
            "B7801 trial={} names={} old_us={} new_us={}",
            trial,
            names.len(),
            before.as_micros(),
            after.as_micros()
        );
    }
}

#[test]
fn batch395_subtree_rollback_does_not_remove_unrelated_additions() {
    let root = fixture();
    let stage = root.join("stage");
    let dest = root.join("dest");
    fs::create_dir_all(stage.join("sub")).unwrap();
    fs::write(stage.join("sub/ours"), b"ours").unwrap();
    let cancel = AtomicBool::new(false);
    let mut commit = Commit {
        installed: Vec::new(),
        backups: Vec::new(),
        dirs: Vec::new(),
    };
    commit.install_tree(&stage, &dest, &cancel).unwrap();
    fs::write(dest.join("sub/foreign"), b"foreign").unwrap();
    assert!(
        commit.rollback().is_err(),
        "directory not empty is retained"
    );
    assert_eq!(fs::read(dest.join("sub/foreign")).unwrap(), b"foreign");
    assert!(!dest.join("sub/ours").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn decoded_manifest_prefix_validation_and_folding_match_full_reference() {
    fn prior(key: &str) -> Result<(), String> {
        if key.split(['/', '\\']).count() > 256
            || key.is_empty()
            || key.starts_with(['/', '\\'])
            || key.contains([':', '\0', '\r', '\n'])
        {
            return Err(format!("Unsafe archive entry: {key:?}"));
        }
        let mut reserved = false;
        for c in key.split(['/', '\\']) {
            if c.is_empty()
                || c == "."
                || c == ".."
                || c.ends_with(['.', ' '])
                || c.chars().any(|c| c < ' ' || "<>\"|?*".contains(c))
            {
                return Err(format!("Unsafe archive entry: {key:?}"));
            }
            reserved |= crate::names::is_reserved_device_name(c);
        }
        if reserved {
            return Err(format!("Reserved device entry: {key}"));
        }
        Ok(())
    }
    let mut scratch = String::new();
    for a in [
        "",
        "ok",
        "A",
        "CON",
        "sub.",
        "a ",
        "..",
        ".",
        "a:b",
        "a\0b",
        "\u{d55c}\u{ae00}",
        "\u{039f}\u{03a3}",
        "\u{0130}",
        "COM\u{00b9}",
        "a\tb",
        "?",
    ] {
        for b in [
            "", "ok", "A.TXT", "..", "NUL.txt", "\u{212a}", "\u{0130}", "bad:", "a<b",
        ] {
            for separator in ["/", "\\"] {
                let path = format!("{a}{separator}{b}");
                assert_eq!(validate_key(&path), prior(&path), "{path:?}");
                assert_eq!(
                    folded_manifest_key(&path, &mut scratch),
                    path.to_lowercase()
                );
                if separator == "/" && prior(a).is_ok() {
                    assert_eq!(validate_decoded_child(&path, b, 2), prior(&path));
                }
            }
        }
    }
    let prefix = vec!["dir"; 255].join("/");
    let allowed = format!("{prefix}/file");
    let too_deep = format!("{allowed}/leaf");
    assert_eq!(validate_key(&allowed), Ok(()));
    assert_eq!(validate_decoded_child(&allowed, "file", 256), Ok(()));
    assert_eq!(validate_key(&too_deep), prior(&too_deep));
    assert!(validate_decoded_child(&too_deep, "leaf", 257).is_err());
    assert!(validate_decoded_child("a/b\\c", "b\\c", 2).is_err());
}

#[test]
#[ignore = "owned 128 MiB actual ZIP/7z create and extract integrity"]
fn large_archive_nested_roundtrip_contract() {
    use std::io::Write;
    use std::time::Instant;
    let root = fixture();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let source = root.join("payload");
    let branch = source
        .join("MixedCase")
        .join("\u{039f}\u{03a3}")
        .join("Nested");
    fs::create_dir_all(&branch).unwrap();
    fs::write(branch.join("Empty.bin"), []).unwrap();
    fs::write(branch.join("a.txt"), b"a").unwrap();
    let payload = branch.join("Payload.bin");
    let mut file = fs::File::create(&payload).unwrap();
    let mut bytes: Vec<u8> = (0..1024 * 1024u32)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 11)) % 251) as u8)
        .collect();
    for i in 0..128u32 {
        bytes[..4].copy_from_slice(&i.to_le_bytes());
        file.write_all(&bytes).unwrap();
    }
    drop(file);
    fn digest(path: &Path) -> Vec<u8> {
        let mut f = fs::File::open(path).unwrap();
        let mut hash = openssl::hash::Hasher::new(openssl::hash::MessageDigest::sha256()).unwrap();
        let mut bytes = vec![0; 1024 * 1024];
        loop {
            let n = f.read(&mut bytes).unwrap();
            if n == 0 {
                break;
            }
            hash.update(&bytes[..n]).unwrap();
        }
        hash.finish().unwrap().to_vec()
    }
    let expected = digest(&payload);
    let cancel = AtomicBool::new(false);
    for format in ["zip", "7z"] {
        let archive = root.join(format!("large.{format}"));
        let out = root.join(format!("out-{format}"));
        let start = Instant::now();
        create(std::slice::from_ref(&source), &archive, None, &cancel).unwrap();
        let create_ms = start.elapsed().as_secs_f64() * 1000.;
        let archive_digest = digest(&archive);
        let start = Instant::now();
        extract(&archive, &out, None, &cancel).unwrap();
        let extract_ms = start.elapsed().as_secs_f64() * 1000.;
        let restored = out
            .join("payload")
            .join("MixedCase")
            .join("\u{039f}\u{03a3}")
            .join("Nested");
        assert_eq!(digest(&restored.join("Payload.bin")), expected);
        assert_eq!(fs::read(restored.join("a.txt")).unwrap(), b"a");
        assert_eq!(fs::metadata(restored.join("Empty.bin")).unwrap().len(), 0);
        assert_eq!(digest(&archive), archive_digest);
        assert_eq!(digest(&payload), expected);
        println!(
            "ARCHIVE_LARGE format={format} source_bytes=134217728 archive_bytes={} create_ms={create_ms:.3} extract_ms={extract_ms:.3} sha256=match",
            fs::metadata(&archive).unwrap().len()
        );
        fs::remove_dir_all(out).unwrap();
    }
}

#[test]
#[ignore = "explicit 100k deep-member manifest admission and normalization A/B"]
fn decoded_manifest_member_validation_ab_benchmark() {
    use std::time::Instant;
    let prefix = "archive/folder/path/very-long-parent/another-level/level-six/level-seven";
    let names: Vec<_> = (0..100_000)
        .map(|i| {
            if i % 3 == 0 {
                format!("FILE-{i:07}.TXT")
            } else if i % 17 == 0 {
                format!("\u{039f}\u{03a3}-\u{0130}-{i:07}.bin")
            } else {
                format!("file-{i:07}.bin")
            }
        })
        .collect();
    let mut relative = prefix.to_owned();
    let mut scratch = String::new();
    let mut times = [Vec::new(), Vec::new()];
    for round in 0..5 {
        for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            let start = Instant::now();
            let mut checksum = 0usize;
            for name in &names {
                if mode == 0 {
                    let path = format!("{prefix}/{name}");
                    validate_key(&path).unwrap();
                    let key = path.to_lowercase();
                    checksum = checksum.wrapping_add(std::hint::black_box(key.as_str()).len());
                } else {
                    relative.truncate(prefix.len());
                    relative.push('/');
                    relative.push_str(name);
                    validate_decoded_child(&relative, name, 8).unwrap();
                    let key = folded_manifest_key(&relative, &mut scratch);
                    checksum = checksum.wrapping_add(std::hint::black_box(key).len());
                }
            }
            let ms = start.elapsed().as_secs_f64() * 1000.;
            times[mode].push(ms);
            println!(
                "ARCHIVE_ADMISSION_AB round={round} mode={mode} entries={} checksum={checksum} ms={ms:.3}",
                names.len()
            );
        }
    }
    for group in &mut times {
        group.sort_by(f64::total_cmp);
    }
    println!(
        "ARCHIVE_ADMISSION_MEDIAN old_ms={:.3} new_ms={:.3}",
        times[0][2], times[1][2]
    );
}

#[test]
fn batch395_manifest_rejects_extra_missing_and_wrong_size() {
    let root = fixture();
    let entry = ArchiveEntry {
        key: "sub/file".into(),
        is_dir: false,
        size: 3,
        size_known: true,
        modified: None,
    };
    let cancel = AtomicBool::new(false);
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("sub/file"), b"abc").unwrap();
    verify_extracted_manifest(
        &root,
        extraction_manifest(std::slice::from_ref(&entry), &cancel).unwrap(),
        &cancel,
    )
    .unwrap();
    fs::write(root.join("extra"), b"unexpected").unwrap();
    assert!(
        verify_extracted_manifest(
            &root,
            extraction_manifest(std::slice::from_ref(&entry), &cancel).unwrap(),
            &cancel
        )
        .is_err()
    );
    fs::remove_file(root.join("extra")).unwrap();
    fs::write(root.join("sub/file"), b"short!").unwrap();
    assert!(
        verify_extracted_manifest(
            &root,
            extraction_manifest(std::slice::from_ref(&entry), &cancel).unwrap(),
            &cancel
        )
        .is_err()
    );
    fs::remove_file(root.join("sub/file")).unwrap();
    assert!(
        verify_extracted_manifest(
            &root,
            extraction_manifest(std::slice::from_ref(&entry), &cancel).unwrap(),
            &cancel
        )
        .is_err()
    );
    let mut collision = entry.clone();
    collision.key = "sub".into();
    assert!(extraction_manifest(&[entry, collision], &cancel).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_each_zip_names_and_collisions_preserve_every_source() {
    let root = fixture();
    let cancel = AtomicBool::new(false);
    let dir = root.join("folder.with.dot");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("nested.txt"), b"nested").unwrap();
    let a = root.join("same.txt");
    let b = root.join("same.bin");
    fs::write(&a, b"first").unwrap();
    fs::write(&b, b"second").unwrap();
    let original = root.join("same.zip");
    fs::write(&original, b"existing archive sentinel").unwrap();
    let split = root.join("same (2).zip.001");
    fs::write(&split, b"existing volume sentinel").unwrap();
    fs::create_dir(root.join("same (3).zip")).unwrap();
    let created =
        create_each_zip(&[a.clone(), b.clone(), dir.clone()], &root, &cancel, None).unwrap();
    assert_eq!(
        created,
        vec![
            root.join("same (4).zip"),
            root.join("same (5).zip"),
            root.join("folder.with.dot.zip")
        ]
    );
    let keys = |p: &Path| {
        list(p, None)
            .unwrap()
            .into_iter()
            .filter(|e| !e.is_dir)
            .map(|e| e.key.replace('\\', "/"))
            .collect::<Vec<_>>()
    };
    assert_eq!(keys(&created[0]), vec!["same.txt".to_owned()]);
    assert_eq!(keys(&created[1]), vec!["same.bin".to_owned()]);
    assert_eq!(
        keys(&created[2]),
        vec!["folder.with.dot/nested.txt".to_owned()]
    );
    assert_eq!(fs::read(a).unwrap(), b"first");
    assert_eq!(fs::read(b).unwrap(), b"second");
    assert_eq!(fs::read(dir.join("nested.txt")).unwrap(), b"nested");
    assert_eq!(fs::read(original).unwrap(), b"existing archive sentinel");
    assert_eq!(fs::read(split).unwrap(), b"existing volume sentinel");
    assert!(root.join("same (3).zip").is_dir());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_each_zip_atomic_publication_refuses_existing_output() {
    let root = fixture();
    let source = root.join("source.txt");
    let dest = root.join("destination.zip");
    fs::write(&source, b"source").unwrap();
    fs::write(&dest, b"do not overwrite").unwrap();
    let options = crate::commands::ArchiveOptions {
        extension: "zip".into(),
        level: 5,
        password: String::new(),
        volume_bytes: None,
        recursive: true,
        append: false,
    };
    assert!(
        create_with_progress_policy(
            std::slice::from_ref(&source),
            &dest,
            &options,
            &AtomicBool::new(false),
            None,
            true,
            false
        )
        .is_err()
    );
    assert_eq!(fs::read(&dest).unwrap(), b"do not overwrite");
    assert_eq!(fs::read(&source).unwrap(), b"source");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    assert!(create_each_zip(&[source], &root, &AtomicBool::new(true), None).is_err());
    assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    // The individual writer must also reject a folder that contains
    // its destination (including the destination folder itself).
    assert!(
        create_each_zip(
            std::slice::from_ref(&root),
            &root,
            &AtomicBool::new(false),
            None
        )
        .is_err()
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn batch396_direct_file_locks_preserve_inputs_and_exact_selection() {
    let root = fixture();
    let src = root.join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    for name in ["a.bin", " leading.txt", "@literal.txt", "-switch.txt"] {
        fs::write(src.join(name), name.as_bytes()).unwrap();
    }
    fs::write(src.join("sub/a.bin"), b"must not include nested file").unwrap();
    let cancel = AtomicBool::new(false);
    let sources: Vec<_> = ["a.bin", " leading.txt", "@literal.txt", "-switch.txt"]
        .iter()
        .map(|name| src.join(name))
        .collect();
    let archive = root.join("new.7z");
    let guards = direct_archive_inputs(&sources, &archive, &cancel)
        .unwrap()
        .expect("same-directory ordinary inputs");
    assert!(
        fs::OpenOptions::new()
            .write(true)
            .open(&sources[0])
            .is_err()
    );
    assert!(fs::rename(&sources[0], src.join("renamed")).is_err());
    drop(guards);
    assert!(
        direct_archive_inputs(std::slice::from_ref(&src), &archive, &cancel)
            .unwrap()
            .is_none()
    );
    create(&sources, &archive, None, &cancel).unwrap();
    let entries = list(&archive, None).unwrap();
    assert_eq!(entries.len(), 4);
    let out = root.join("out");
    extract_entries(
        &archive,
        &out,
        &[],
        None,
        &cancel,
        &mut |_, _| ConflictChoice::Cancel,
        &mut |_, _| None,
        &mut |_, _, _| {},
    )
    .unwrap();
    for path in &sources {
        assert_eq!(
            fs::read(out.join(path.file_name().unwrap())).unwrap(),
            fs::read(path).unwrap()
        );
    }
    assert!(!out.join("sub").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn snapshot_reuses_growing_buffer_without_changing_data_or_times() {
    use std::sync::atomic::Ordering;
    let root = fixture();
    let cancel = AtomicBool::new(false);
    let mut buffer = Vec::new();
    let empty = root.join("empty-first");
    fs::write(&empty, []).unwrap();
    copy_tree(&empty, &root.join("empty-copy"), &cancel, &mut buffer).unwrap();
    assert!(buffer.is_empty());
    for (index, data) in [
        vec![0x1f; 19],
        (0..2 * 1024 * 1024 + 17).map(|i| (i % 251) as u8).collect(),
        Vec::new(),
        vec![0xb2; 2048],
    ]
    .into_iter()
    .enumerate()
    {
        let source = root.join(format!("source{index}"));
        let target = root.join(format!("target{index}"));
        fs::write(&source, &data).unwrap();
        copy_tree(&source, &target, &cancel, &mut buffer).unwrap();
        assert_eq!(fs::read(&target).unwrap(), data);
        assert_eq!(
            fs::metadata(&source).unwrap().modified().unwrap(),
            fs::metadata(&target).unwrap().modified().unwrap()
        );
        if index == 0 {
            assert_eq!(
                buffer.len(),
                data.len(),
                "tiny files only allocate their actual length"
            );
        } else {
            assert_eq!(buffer.len(), 1024 * 1024, "reuse after large files");
        }
    }
    cancel.store(true, Ordering::Relaxed);
    let cancelled_target = root.join("cancelled");
    assert!(
        copy_tree(
            &root.join("source0"),
            &cancelled_target,
            &cancel,
            &mut buffer
        )
        .is_err()
    );
    assert!(!cancelled_target.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn batch434_direct_alz_egg_keep_literal_names_and_contents() {
    let root = fixture();
    let src = root.join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    let names = ["plain.txt", " leading.txt", "@literal.txt", "-switch.txt"];
    for name in names {
        fs::write(src.join(name), name.as_bytes()).unwrap();
    }
    fs::write(src.join("sub/plain.txt"), b"unselected").unwrap();
    let sources: Vec<_> = names.iter().map(|name| src.join(name)).collect();
    let cancel = AtomicBool::new(false);
    for extension in ["alz", "egg"] {
        let archive = root.join(format!("direct.{extension}"));
        let options = crate::commands::ArchiveOptions {
            extension: extension.into(),
            level: 5,
            password: String::new(),
            volume_bytes: None,
            recursive: true,
            append: false,
        };
        create_configured(&sources, &archive, &options, &cancel).unwrap();
        let entries = list(&archive, None).unwrap();
        assert_eq!(entries.len(), names.len(), "{extension}");
        let destination = root.join(format!("out-{extension}"));
        extract(&archive, &destination, None, &cancel).unwrap();
        for name in names {
            assert_eq!(
                fs::read(destination.join(name)).unwrap(),
                name.as_bytes(),
                "{extension}"
            );
        }
        assert!(!destination.join("sub").exists());
    }
    fs::remove_dir_all(root).unwrap();
}

/// 7-Zip -bsp1 progress text: percentage and file name. Bundled 7-Zip archiving reports progress before it finishes.
#[test]
fn seven_zip_progress_is_parsed_and_reported() {
    assert_eq!(
        parse_seven_zip_progress("  23% 4 + folder\\a.bin"),
        Some((23, "folder\\a.bin".to_owned()))
    );
    assert_eq!(
        parse_seven_zip_progress(" 18% + noise.bin"),
        Some((18, "noise.bin".to_owned())),
        "bundled 7-Zip -bsp1 line"
    );
    assert_eq!(parse_seven_zip_progress("100%"), Some((100, String::new())));
    assert_eq!(parse_seven_zip_progress("Scanning"), None);
    let p = fixture();
    let mut state = 0x9e37_79b9u32;
    let noise: Vec<u8> = (0..3 * 1024 * 1024)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 24) as u8
        })
        .collect();
    fs::write(p.join("noise.bin"), &noise).unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(u8, String)>::new()));
    let record = seen.clone();
    let sink: ProgressSink = std::sync::Arc::new(move |percent, name| {
        record.lock().unwrap().push((percent, name.to_owned()))
    });
    let options = crate::commands::ArchiveOptions {
        extension: "7z".into(),
        level: 5,
        password: String::new(),
        volume_bytes: None,
        recursive: true,
        append: false,
    };
    create_with_progress(
        &[p.join("noise.bin")],
        &p.join("out.7z"),
        &options,
        &AtomicBool::new(false),
        Some(sink),
    )
    .unwrap();
    let seen = seen.lock().unwrap();
    assert!(!seen.is_empty(), "progress was reported");
    assert!(seen.iter().all(|(percent, _)| *percent <= 100), "{seen:?}");
    assert!(p.join("out.7z").is_file());
    fs::remove_dir_all(p).unwrap();
}

#[test]
fn rejects_windows_escape_keys() {
    for key in [
        "../escape",
        "a/../../escape",
        "C:\\escape",
        "/absolute",
        "\\\\server\\share",
        "ok:stream",
        "a/../b",
        "CON.txt",
        "a./b",
        "a /b",
        "a\\..\\b",
    ] {
        assert!(validate_key(key).is_err(), "accepted {key}");
    }
    assert!(validate_key("nested/한국어.txt").is_ok());
}
#[test]
fn real_archive_roundtrip_and_auth_failure_preserves_destination() {
    let p = fixture();
    fs::write(p.join("한글.txt"), b"original data").unwrap();
    let cancel = AtomicBool::new(false);
    create(
        &[p.join("한글.txt")],
        &p.join("test.7z"),
        Some("correct"),
        &cancel,
    )
    .unwrap();
    let entries = list(&p.join("test.7z"), Some("correct")).unwrap();
    assert!(entries.iter().any(|e| e.key == "한글.txt" && e.size == 13));
    fs::create_dir(p.join("out")).unwrap();
    fs::write(p.join("out/한글.txt"), b"old data").unwrap();
    assert!(extract(&p.join("test.7z"), &p.join("out"), Some("wrong"), &cancel).is_err());
    assert_eq!(fs::read(p.join("out/한글.txt")).unwrap(), b"old data");
    assert!(extract(&p.join("test.7z"), &p.join("out"), Some("correct"), &cancel).is_err());
    assert_eq!(fs::read(p.join("out/한글.txt")).unwrap(), b"old data");
    extract_with_conflicts(
        &p.join("test.7z"),
        &p.join("out"),
        Some("correct"),
        &cancel,
        &mut |_, _| ConflictChoice::Overwrite,
    )
    .unwrap();
    assert_eq!(fs::read(p.join("out/한글.txt")).unwrap(), b"original data");
    assert!(
        create(
            &[p.join("한글.txt")],
            &p.join("test.7z"),
            None,
            &AtomicBool::new(true)
        )
        .is_err()
    );
    fs::remove_dir_all(p).unwrap();
}
