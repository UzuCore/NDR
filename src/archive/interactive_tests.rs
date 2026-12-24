use super::*;
#[test]
fn seven_zip_diagnostics_map_to_the_original_error_keys() {
    assert_eq!(
        original_error_key("7-Zip failed (exit code: 2): ERROR: Wrong password : a"),
        Some("INVALID_PASSWORD")
    );
    assert_eq!(
        original_error_key(
            "7-Zip failed (exit code: 2): ERROR: C:\\x.bin\nCan not open the file as archive"
        ),
        Some("UNSUPPORTED_ARCHIVE_FILE")
    );
    assert_eq!(
        original_error_key("ERROR: There is not enough space on the disk."),
        Some("DISKISFULL")
    );
    assert_eq!(
        original_error_key("ERROR: Missing volume : x.7z.002"),
        Some("CANNOT_FIND_NEXTVOLUME")
    );
    assert_eq!(
        original_error_key("ERROR: Data Error : a.txt"),
        Some("RAR_INVALIDFILE_OR_CORRUPTED")
    );
    assert_eq!(
        original_error_key("ERROR: Can not open output file : Access is denied. : C:\\o\\a.txt"),
        Some("CANNOT_CREATEFILE")
    );
    assert_eq!(
        original_error_key(
            "Bundled 7-Zip not found; set NDR_RESOURCE_DIR to the resource directory"
        ),
        Some("7ZDLL_LOAD_FAILED")
    );
    assert_eq!(original_error_key("Cancelled"), None);
    assert_eq!(
        missing_volume(
            "7-Zip failed (exit code: 2): Open ERROR\nERROR: Missing volume : C:\\a\\x.7z.002\n"
        ),
        Some("C:\\a\\x.7z.002".into())
    );
    assert_eq!(missing_volume("ERROR: Data Error : a.txt"), None);
}

#[test]
fn fork_banner_in_the_oem_code_page_is_tolerated_but_entries_stay_strict() {
    let banner = b"\r\n7zip+\xa5\xe1 26.05 (x64) : Copyright (c) 1999-2026 Igor Pavlov : 2026-10-21\r\n\r\nPath = \xed\x95\x9c.txt\r\n".to_vec();
    let text = decode_tool_output(banner).unwrap();
    assert!(text.ends_with("\r\nPath = 한.txt\r\n") && text.contains("Copyright (c)"));
    assert!(
        decode_tool_output(b"\r\n7zip+\xa5\xe1 : Copyright (c)\r\nPath = \xa5\xe1\r\n".to_vec())
            .is_err()
    );
    assert!(decode_tool_output(b"Path = \xa5\xe1\r\n".to_vec()).is_err());
    assert_eq!(
        decode_tool_output(b"\r\n7-Zip 26.04 : Copyright (c) Igor Pavlov\r\nok".to_vec()).unwrap(),
        "\r\n7-Zip 26.04 : Copyright (c) Igor Pavlov\r\nok"
    );
    let entries = parse_listing("Path = 폴더\\\nFolder = +\nAttributes = DN\n\nPath = 폴더\\한글.txt\nFolder = -\nSize = 3\n").unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|e| (e.key.as_str(), e.is_dir))
            .collect::<Vec<_>>(),
        [("폴더", true), ("폴더\\한글.txt", false)]
    );
    assert!(
        parse_listing("Path = a.txt\\\nFolder = -\n").is_err(),
        "a file key ending in a separator stays unsafe"
    );
}

#[test]
fn password_diagnostics_ignore_unrelated_path_words() {
    assert!(password_failure(
        "7-Zip failed (exit code: 2): ERROR: Wrong password : a"
    ));
    assert!(password_failure(
        "ERROR: C:\\archive.7z : Cannot open encrypted archive. Wrong password?"
    ));
    for message in [
        "Cannot open C:\\Wrong password\\data.zip",
        "ERROR: Cannot create output file : Wrong password.txt",
        "Unsafe archive entry: Wrong password?",
        "ERROR: Data Error : a",
    ] {
        assert!(!password_failure(message), "{message}");
    }
}
#[test]
fn encrypted_headers_retry_and_folder_replace_and_rename_are_aggregate() {
    let p = super::tests::fixture();
    fs::create_dir(p.join("folder")).unwrap();
    fs::write(p.join("folder/new"), b"new").unwrap();
    let cancel = AtomicBool::new(false);
    create(
        &[p.join("folder")],
        &p.join("header.7z"),
        Some("secret"),
        &cancel,
    )
    .unwrap();
    fs::create_dir_all(p.join("out/folder")).unwrap();
    fs::write(p.join("out/folder/old"), b"old").unwrap();
    let mut asked = 0;
    extract_interactive(
        &p.join("header.7z"),
        &p.join("out"),
        Some("wrong"),
        &cancel,
        &mut |_, _| ConflictChoice::Rename,
        &mut |_, entry| {
            assert!(entry.is_none());
            asked += 1;
            Some("secret".into())
        },
    )
    .unwrap();
    assert_eq!(asked, 1);
    assert_eq!(fs::read(p.join("out/folder/old")).unwrap(), b"old");
    assert_eq!(fs::read(p.join("out/folder (1)/new")).unwrap(), b"new");
    extract_interactive(
        &p.join("header.7z"),
        &p.join("out"),
        Some("secret"),
        &cancel,
        &mut |_, _| ConflictChoice::ReplaceFolder,
        &mut |_, _| panic!("known password prompted"),
    )
    .unwrap();
    assert!(!p.join("out/folder/old").exists());
    assert_eq!(fs::read(p.join("out/folder/new")).unwrap(), b"new");
    let cancelled = AtomicBool::new(false);
    assert!(
        extract_interactive(
            &p.join("header.7z"),
            &p.join("not-created"),
            None,
            &cancelled,
            &mut |_, _| ConflictChoice::Overwrite,
            &mut |_, _| None
        )
        .is_err()
    );
    assert!(!p.join("not-created").exists());
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn merging_an_archive_folder_honors_nested_skips_without_losing_existing_files() {
    let p = super::tests::fixture();
    fs::create_dir_all(p.join("old/dir/inner")).unwrap();
    fs::create_dir_all(p.join("incoming/dir/inner")).unwrap();
    fs::write(p.join("old/dir/inner/locked.txt"), b"original").unwrap();
    fs::write(p.join("old/dir/inner/untouched.txt"), b"untouched").unwrap();
    fs::write(p.join("incoming/dir/inner/locked.txt"), b"replacement").unwrap();
    fs::write(p.join("incoming/dir/inner/new.txt"), b"added").unwrap();
    let cancel = AtomicBool::new(false);
    for extension in ["zip", "7z"] {
        let archive = p.join(format!("nested.{extension}"));
        create(&[p.join("old/dir")], &archive, None, &cancel).unwrap();
        let mut asked = Vec::new();
        let skipped = add_entries_with(
            &archive,
            "",
            &[p.join("incoming/dir")],
            None,
            &cancel,
            &mut |source, entry, _| {
                asked.push((source.to_path_buf(), entry.key.replace('\\', "/")));
                if entry.key.ends_with("locked.txt") {
                    AddConflict::Skip
                } else {
                    AddConflict::Merge
                }
            },
        )
        .unwrap();
        assert_eq!(skipped, [p.join("incoming/dir/inner/locked.txt")]);
        assert!(
            asked.iter().any(|(_, key)| key == "dir/inner/locked.txt"),
            "nested collision was not offered: {asked:?}"
        );
        let out = p.join(format!("check-{extension}"));
        extract(&archive, &out, None, &cancel).unwrap();
        assert_eq!(
            fs::read(out.join("dir/inner/locked.txt")).unwrap(),
            b"original",
            "{extension}"
        );
        assert_eq!(
            fs::read(out.join("dir/inner/untouched.txt")).unwrap(),
            b"untouched",
            "{extension}"
        );
        assert_eq!(
            fs::read(out.join("dir/inner/new.txt")).unwrap(),
            b"added",
            "{extension}"
        );
        assert_eq!(
            fs::read(p.join("incoming/dir/inner/locked.txt")).unwrap(),
            b"replacement"
        );
    }
    fs::remove_dir_all(p).unwrap();
}

#[test]
fn archive_entries_can_be_added_renamed_and_deleted_in_place() {
    let p = super::tests::fixture();
    fs::create_dir_all(p.join("src/dir/sub")).unwrap();
    fs::write(p.join("src/a.txt"), b"a").unwrap();
    fs::write(p.join("src/dir/sub/c.txt"), b"c").unwrap();
    let cancel = AtomicBool::new(false);
    let zip = p.join("t.zip");
    create(
        &[p.join("src/a.txt"), p.join("src/dir")],
        &zip,
        None,
        &cancel,
    )
    .unwrap();
    assert!(can_modify(&zip) && !can_modify(&p.join("x.rar")));
    let keys = |zip: &Path| {
        let mut keys: Vec<String> = list(zip, None)
            .unwrap()
            .into_iter()
            .map(|e| e.key.replace('\\', "/"))
            .collect();
        keys.sort();
        keys
    };
    // Add: at the top and under an inner folder.
    fs::write(p.join("new.txt"), b"new").unwrap();
    add_entries(&zip, "", &[p.join("new.txt")], None, &cancel).unwrap();
    add_entries(&zip, "dir/sub/", &[p.join("new.txt")], None, &cancel).unwrap();
    add_folder(&zip, "dir/", "empty", None, &cancel).unwrap();
    let after_add = keys(&zip);
    for key in [
        "new.txt",
        "dir/sub/new.txt",
        "dir/empty",
        "a.txt",
        "dir/sub/c.txt",
    ] {
        assert!(after_add.iter().any(|k| k == key), "{key} in {after_add:?}");
    }
    assert!(p.join("new.txt").is_file(), "the source stays");
    // Same name: the item the callback receives, skip, new name, replace.
    fs::write(p.join("new.txt"), b"second").unwrap();
    let mut seen = Vec::new();
    add_entries_with(
        &zip,
        "",
        &[p.join("new.txt")],
        None,
        &cancel,
        &mut |source, entry, _| {
            seen.push((
                source.to_path_buf(),
                entry.key.replace('\\', "/"),
                entry.is_dir,
                entry.size,
                entry.modified.is_some(),
            ));
            AddConflict::Skip
        },
    )
    .unwrap();
    assert_eq!(
        seen,
        vec![(p.join("new.txt"), "new.txt".to_owned(), false, 3, true)]
    );
    let mut asked = 0;
    add_entries_with(
        &zip,
        "",
        &[p.join("new.txt")],
        None,
        &cancel,
        &mut |_, entry, retry| {
            asked += 1;
            // If the first new name exists too, it asks again.
            if asked == 1 {
                assert!(!retry);
                AddConflict::Rename("a.txt".into())
            } else {
                assert!(retry);
                assert_eq!(entry.key, "a.txt");
                AddConflict::Rename("new (2).txt".into())
            }
        },
    )
    .unwrap();
    assert_eq!(asked, 2);
    let read = |key: &str| {
        let out = p.join(format!("read-{}", key.replace('/', "-")));
        let _ = fs::remove_dir_all(&out);
        extract_entries(
            &zip,
            &out,
            &[key.into()],
            None,
            &cancel,
            &mut |_, _| ConflictChoice::Overwrite,
            &mut |_, _| None,
            &mut |_, _, _| {},
        )
        .unwrap();
        fs::read(out.join(key.rsplit('/').next().unwrap())).unwrap()
    };
    assert_eq!(read("new.txt"), b"new", "skipped");
    assert_eq!(read("new (2).txt"), b"second");
    // Replace folder: items inside the existing folder disappear, only the new folder's contents remain.
    fs::create_dir_all(p.join("other/dir")).unwrap();
    fs::write(p.join("other/dir/only.txt"), b"only").unwrap();
    add_entries_with(
        &zip,
        "",
        &[p.join("other/dir")],
        None,
        &cancel,
        &mut |_, entry, _| {
            assert!(entry.is_dir);
            AddConflict::Replace
        },
    )
    .unwrap();
    let replaced = keys(&zip);
    assert!(
        replaced.iter().any(|k| k == "dir/only.txt")
            && !replaced.iter().any(|k| k.starts_with("dir/sub")),
        "{replaced:?}"
    );
    assert!(
        add_entries_with(
            &zip,
            "",
            &[p.join("new.txt")],
            None,
            &cancel,
            &mut |_, _, _| AddConflict::Cancel
        )
        .is_err()
    );
    // Back to the earlier state (the tests below assume dir/sub exists).
    add_entries_with(
        &zip,
        "",
        &[p.join("src/dir")],
        None,
        &cancel,
        &mut |_, _, _| AddConflict::Replace,
    )
    .unwrap();
    add_entries(&zip, "dir/sub/", &[p.join("new.txt")], None, &cancel).unwrap();
    add_folder(&zip, "dir/", "empty", None, &cancel).unwrap();
    // Rename: for a folder, the items inside too.
    rename_entry(&zip, "dir/sub", "dir/moved", None, &cancel).unwrap();
    let after_rename = keys(&zip);
    assert!(
        after_rename.iter().any(|k| k == "dir/moved/c.txt")
            && !after_rename.iter().any(|k| k.starts_with("dir/sub")),
        "{after_rename:?}"
    );
    // Delete: a folder with its contents; other items with similar names stay.
    delete_entries(&zip, &["dir/moved".into(), "a.txt".into()], None, &cancel).unwrap();
    let after_delete = keys(&zip);
    assert!(
        !after_delete
            .iter()
            .any(|k| k.starts_with("dir/moved") || k == "a.txt"),
        "{after_delete:?}"
    );
    assert!(
        after_delete.iter().any(|k| k == "new.txt")
            && after_delete.iter().any(|k| k == "dir/empty"),
        "{after_delete:?}"
    );
    // Unmodifiable formats and bad names fail without touching the original.
    assert!(delete_entries(&zip, &["../x".into()], None, &cancel).is_err());
    assert_eq!(keys(&zip), after_delete);
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn renamed_extracted_files_keep_their_extension_last() {
    let p = super::tests::fixture();
    fs::write(p.join("report.txt"), b"new").unwrap();
    let cancel = AtomicBool::new(false);
    create(&[p.join("report.txt")], &p.join("r.7z"), None, &cancel).unwrap();
    fs::create_dir(p.join("out")).unwrap();
    fs::write(p.join("out/report.txt"), b"old").unwrap();
    extract_interactive(
        &p.join("r.7z"),
        &p.join("out"),
        None,
        &cancel,
        &mut |_, _| ConflictChoice::Rename,
        &mut |_, _| None,
    )
    .unwrap();
    assert_eq!(fs::read(p.join("out/report.txt")).unwrap(), b"old");
    assert_eq!(fs::read(p.join("out/report (1).txt")).unwrap(), b"new");
    assert!(!p.join("out/report.txt (1)").exists());
    fs::remove_dir_all(p).unwrap();
}
fn mixed_zip(p: &Path) {
    fs::create_dir(p.join("folder")).unwrap();
    fs::write(p.join("folder/one"), b"first").unwrap();
    fs::write(p.join("folder/two"), b"second").unwrap();
    for (name, password) in [("folder/one", "first"), ("folder/two", "second")] {
        let mut c = command().unwrap();
        c.current_dir(p)
            .args(["a", "-tzip", "-mem=AES256", "-sccUTF-8"])
            .arg(format!("-p{password}"))
            .arg("--")
            .arg(p.join("mixed.zip"))
            .arg(name);
        execute(c, &AtomicBool::new(false)).unwrap();
    }
}
#[test]
fn mixed_passwords_retry_and_folder_skip_preserve_originals() {
    let p = super::tests::fixture();
    mixed_zip(&p);
    let cancel = AtomicBool::new(false);
    let mut asked = 0;
    extract_interactive(
        &p.join("mixed.zip"),
        &p.join("out"),
        Some("wrong"),
        &cancel,
        &mut |_, _| ConflictChoice::Overwrite,
        &mut |_, entry| {
            asked += 1;
            Some(
                if entry.is_some_and(|s| s.ends_with("one")) {
                    "first"
                } else {
                    "second"
                }
                .into(),
            )
        },
    )
    .unwrap();
    assert!(asked >= 2);
    assert_eq!(fs::read(p.join("out/folder/one")).unwrap(), b"first");
    assert_eq!(fs::read(p.join("out/folder/two")).unwrap(), b"second");
    fs::write(p.join("out/folder/one"), b"protected").unwrap();
    extract_interactive(
        &p.join("mixed.zip"),
        &p.join("out"),
        None,
        &cancel,
        &mut |s, _| {
            assert!(s.is_dir());
            ConflictChoice::Skip
        },
        &mut |_, entry| {
            Some(
                if entry.is_some_and(|s| s.ends_with("one")) {
                    "first"
                } else {
                    "second"
                }
                .into(),
            )
        },
    )
    .unwrap();
    assert_eq!(fs::read(p.join("out/folder/one")).unwrap(), b"protected");
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn password_cancel_commits_only_successes_without_placeholders() {
    let p = super::tests::fixture();
    mixed_zip(&p);
    fs::create_dir_all(p.join("out/folder")).unwrap();
    fs::write(p.join("out/folder/two"), b"old second").unwrap();
    let cancel = AtomicBool::new(false);
    let result = extract_interactive(
        &p.join("mixed.zip"),
        &p.join("out"),
        Some("first"),
        &cancel,
        &mut |_, _| {
            assert!(
                !cancel.load(std::sync::atomic::Ordering::Relaxed),
                "declining a password must not make the partial commit look cancelled"
            );
            ConflictChoice::Overwrite
        },
        &mut |_, _| None,
    );
    assert!(result.is_err());
    assert_eq!(fs::read(p.join("out/folder/one")).unwrap(), b"first");
    assert_eq!(fs::read(p.join("out/folder/two")).unwrap(), b"old second");
    assert!(!cancel.load(std::sync::atomic::Ordering::Relaxed));
    fs::remove_dir_all(p).unwrap();
}
