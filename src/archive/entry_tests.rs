use super::*;

#[test]
fn selective_copy_refuses_missing_overlapping_or_colliding_keys_and_preserves_casefolded_paths() {
    let root = super::tests::fixture();
    let cancel = AtomicBool::new(false);
    let archive = root.join("selection.zip");
    let seed = root.join("seed.txt");
    fs::write(&seed, b"seed").unwrap();
    create(&[seed], &archive, None, &cancel).unwrap();
    fs::write(root.join("CaseSensitive.TXT"), b"safe selected payload").unwrap();
    add_entries(
        &archive,
        "Assets/Fonts",
        &[root.join("CaseSensitive.TXT")],
        None,
        &cancel,
    )
    .unwrap();
    for folder in ["One", "Two"] {
        let local = root.join(folder);
        fs::create_dir_all(&local).unwrap();
        fs::write(local.join("duplicate.txt"), folder.as_bytes()).unwrap();
        add_entries(
            &archive,
            folder,
            &[local.join("duplicate.txt")],
            None,
            &cancel,
        )
        .unwrap();
    }
    let original = fs::read(&archive).unwrap();
    for (label, keys, expected) in [
        ("absent", vec!["nonexistent.txt".into()], "not found"),
        (
            "mixed",
            vec!["seed.txt".into(), "nonexistent.txt".into()],
            "not found",
        ),
        ("empty", vec![String::new()], "Empty archive selection"),
        (
            "overlap",
            vec!["Assets".into(), "Assets/Fonts/CaseSensitive.TXT".into()],
            "overlapping",
        ),
        (
            "duplicate basename",
            vec!["One/duplicate.txt".into(), "Two/duplicate.txt".into()],
            "collide",
        ),
    ] {
        let destination = root.join(format!("should-not-exist-{label}"));
        let error = extract_entries(
            &archive,
            &destination,
            &keys,
            None,
            &cancel,
            &mut |_, _| ConflictChoice::Cancel,
            &mut |_, _| None,
            &mut |_, _, _| {},
        )
        .unwrap_err();
        assert!(
            error.contains(expected),
            "{label}: unexpected error: {error}"
        );
        assert!(
            !destination.exists(),
            "{label}: invalid selections must not create a destination"
        );
        assert_eq!(
            fs::read(&archive).unwrap(),
            original,
            "{label}: source archive is unchanged"
        );
    }
    // Windows archive selections are case-insensitive. The archive's
    // original capitalization must not make the inner parent reappear in
    // the destination when stripping a selected entry's parent prefix.
    let destination = root.join("casefolded-selected-copy");
    extract_entries(
        &archive,
        &destination,
        &["assets/fonts/casesensitive.txt".into()],
        None,
        &cancel,
        &mut |_, _| ConflictChoice::Cancel,
        &mut |_, _| None,
        &mut |_, _, _| {},
    )
    .unwrap();
    assert_eq!(
        fs::read(destination.join("CaseSensitive.TXT")).unwrap(),
        b"safe selected payload"
    );
    assert!(
        !destination.join("Assets").exists(),
        "do not re-create the archive's full path for a selected file"
    );
    assert_eq!(fs::read(&archive).unwrap(), original);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn reserved_windows_device_members_are_hidden_only_for_browsing() {
    let text = "Path = safe.txt\nSize = 3\nAttributes = A\n\nPath = nul\nSize = 0\nAttributes = A\n\nPath = folder\\good.txt\nSize = 4\nAttributes = A\n";
    assert!(
        parse_listing(text)
            .unwrap_err()
            .contains("Reserved device entry"),
        "strict validation remains available"
    );
    let (entries, skipped) = parse_listing_with_devices_filtered(text, true).unwrap();
    assert_eq!(skipped, ["nul"]);
    assert_eq!(
        entries.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(),
        ["safe.txt", "folder\\good.txt"]
    );
    assert!(validate_key("nul").is_err());
    assert!(validate_key("folder/NUL.txt").is_err());
    assert!(validate_key("folder/COM1.log").is_err());
    for name in ["COM¹.txt", "LPT².tar.gz", "com³", "NUL .txt"] {
        let text = format!(
            "Path = folder/{name}\nSize = 1\nAttributes = A\n\nPath = safe.txt\nSize = 2\nAttributes = A\n"
        );
        let (entries, skipped) = parse_listing_with_devices_filtered(&text, true).unwrap();
        assert_eq!(skipped, [format!("folder/{name}")]);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, "safe.txt");
        assert!(parse_listing(&text).is_err());
    }
    for unsafe_listing in [
        "Path = ../escape.txt\nSize = 1\nAttributes = A\n",
        "Path = NUL/../escape.txt\nSize = 1\nAttributes = A\n",
        "Path = COM¹//escape.txt\nSize = 1\nAttributes = A\n",
        "Path = safe.txt\nSize = 1\nAttributes = AL\n",
        "Path = safe.txt\nSize = 1\nAttributes = A\n\nPath = safe.txt\nSize = 1\nAttributes = A\n",
    ] {
        assert!(
            parse_listing_with_devices_filtered(unsafe_listing, true).is_err(),
            "all other safety checks must remain strict"
        );
    }
    assert!(
        reject_edit_if_device_entries(&skipped).is_err(),
        "editing an archive with unrepresentable names must be blocked"
    );
    assert!(reject_edit_if_device_entries(&[]).is_ok());
}

#[test]
fn indexed_archive_transfer_matches_reference_and_scales() {
    fn old(keys: &[String], target_prefix: &str) -> Result<(), String> {
        if keys.is_empty() {
            return Err("No archive entries selected".into());
        }
        let raw = target_prefix.replace('\\', "/");
        let prefix = raw.trim_matches('/');
        if !prefix.is_empty() {
            validate_key(prefix)?;
        }
        let sources: Vec<String> = keys
            .iter()
            .map(|key| {
                let raw = key.replace('\\', "/");
                let source = raw.trim_end_matches('/');
                validate_key(source)?;
                Ok::<_, String>(source.to_lowercase())
            })
            .collect::<Result<_, _>>()?;
        let prefix = prefix.to_lowercase();
        let mut destinations = HashSet::new();
        for source in &sources {
            let name = source.rsplit('/').next().unwrap();
            let target = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            if !destinations.insert(target.clone()) {
                return Err(format!(
                    "Several selected entries would overwrite the same archive destination: {target}"
                ));
            }
            if sources.iter().any(|original| {
                original == &target
                    || target.starts_with(&format!("{original}/"))
                    || original.starts_with(&format!("{target}/"))
            }) {
                return Err(format!(
                    "Cannot copy or move an archive item onto itself or a selected ancestor/descendant: {target}"
                ));
            }
        }
        Ok(())
    }
    let paths = [
        "a",
        "A/b",
        "a0/x",
        "src/a",
        "src/b",
        "x\\a\\",
        "x/a/b",
        "x/a0",
        "x/a-foo",
        "\u{0130}/z",
        "\u{212a}/n",
        "../escape",
        "dir/foo",
        "dir/foo/child",
        "dir/foo2",
    ];
    let mut seed = 7u32;
    for _ in 0..2000 {
        let mut pick = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            paths[(seed >> 16) as usize % paths.len()]
        };
        let keys: Vec<_> = (0..5).map(|_| pick().to_owned()).collect();
        let prefix = pick();
        assert_eq!(
            validate_same_archive_transfer(&keys, prefix),
            old(&keys, prefix),
            "{keys:?} {prefix}"
        );
    }
    let keys: Vec<_> = (0..25_000)
        .map(|i| format!("source/nested/file-{i:05}.dat"))
        .collect();
    let start = std::time::Instant::now();
    validate_same_archive_transfer(&keys, "output").unwrap();
    println!(
        "ARCHIVE_PREFLIGHT 25000 distinct entries {:.3}ms",
        start.elapsed().as_secs_f64() * 1000.0
    );
    let mut conflict = keys;
    conflict.push("output/file-24999.dat/subdir".into());
    assert!(validate_same_archive_transfer(&conflict, "output").is_err());
}

#[test]
fn same_archive_copy_move_rejects_self_overlap_and_duplicate_destinations() {
    let valid = ["source/a.txt".to_owned(), "source/sub/folder".to_owned()];
    assert!(validate_same_archive_transfer(&valid, "target/").is_ok());
    assert!(validate_same_archive_transfer(&["source/a.txt".into()], "").is_ok());
    assert!(validate_same_archive_transfer(&["a.txt".into()], "target").is_ok());
    assert!(
        validate_same_archive_transfer(&["source/a.txt".into()], "source").is_err(),
        "moving a file into its own parent may delete it"
    );
    assert!(
        validate_same_archive_transfer(&["folder".into()], "folder/child").is_err(),
        "cannot copy folder into its own descendant"
    );
    assert!(
        validate_same_archive_transfer(&["folder/file.txt".into()], "folder/file.txt/child")
            .is_err()
    );
    assert!(
        validate_same_archive_transfer(&["source/folder".into(), "target/folder".into()], "target")
            .is_err(),
        "selected destination cannot later be removed as a source"
    );
    assert!(
        validate_same_archive_transfer(&["one/a.txt".into(), "two/a.txt".into()], "target")
            .is_err(),
        "duplicate projected basenames are ambiguous"
    );
    assert!(
        validate_same_archive_transfer(&["dir/foo.txt".into()], "dir/../other").is_err(),
        "traversal is forbidden"
    );
    assert!(validate_same_archive_transfer(&["../malicious".into()], "target").is_err());
    assert!(validate_same_archive_transfer(&[], "target").is_err());
}

#[test]
fn real_zip_7z_tar_rename_and_delete_check_updates_and_preserve_originals() {
    let root = super::tests::fixture();
    let cancel = AtomicBool::new(false);
    let (a, b) = (root.join("a.txt"), root.join("b.txt"));
    fs::write(&a, b"a-original").unwrap();
    fs::write(&b, b"b-original").unwrap();
    for format in ["zip", "7z", "tar"] {
        let archive = root.join(format!("edit.{format}"));
        create(&[a.clone(), b.clone()], &archive, None, &cancel).unwrap();
        let before = fs::read(&archive).unwrap();
        assert!(
            delete_entries(&archive, &["missing.txt".into()], None, &cancel).is_err(),
            "{format}: missing delete must not falsely succeed"
        );
        assert!(
            rename_entry(&archive, "missing.txt", "surprise.txt", None, &cancel).is_err(),
            "{format}: missing rename must not falsely succeed"
        );
        assert!(
            rename_entries(
                &archive,
                &[
                    ("a.txt".into(), "same.txt".into()),
                    ("b.txt".into(), "same.txt".into())
                ],
                None,
                &cancel
            )
            .is_err(),
            "{format}: two sources may not target one name"
        );
        assert_eq!(
            fs::read(&archive).unwrap(),
            before,
            "{format}: invalid edits must not mutate archive bytes"
        );

        // A later failure after a successful staged rename must not
        // commit a partially renamed original archive.
        let forced_failure = modify_archive(&archive, &cancel, |staged| {
            let (mut cmd, input) = edit_command("rn", staged, None)?;
            cmd.arg("a.txt").arg("first-change.txt");
            execute_with_input(cmd, &cancel, input)?;
            Err("simulated second rename failure".into())
        });
        assert!(forced_failure.is_err());
        assert_eq!(
            fs::read(&archive).unwrap(),
            before,
            "{format}: transaction rollback must preserve original bytes"
        );

        rename_entries(
            &archive,
            &[
                ("a.txt".into(), "alpha.txt".into()),
                ("b.txt".into(), "beta.txt".into()),
            ],
            None,
            &cancel,
        )
        .unwrap_or_else(|error| panic!("{format} batch rename: {error}"));
        let names: Vec<_> = list(&archive, None)
            .unwrap()
            .into_iter()
            .map(|entry| entry.key)
            .collect();
        assert!(
            names.iter().any(|name| name == "alpha.txt")
                && names.iter().any(|name| name == "beta.txt"),
            "{format}: both renames must take effect"
        );
        assert!(
            !names.iter().any(|name| name == "a.txt" || name == "b.txt"),
            "{format}: original names must disappear"
        );
        delete_entries(&archive, &["alpha.txt".into()], None, &cancel)
            .unwrap_or_else(|error| panic!("{format} delete: {error}"));
        let after = list(&archive, None).unwrap();
        assert!(!after.iter().any(|entry| entry.key == "alpha.txt"));
        assert!(
            after.iter().any(|entry| entry.key == "beta.txt"),
            "{format}: unselected items must survive deletion"
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_format_and_entry_extraction_follow_filesystemservice() {
    for (name, format) in [
        ("a.ZIP", Some("zip")),
        ("a.tar.gz", Some("tar.gz")),
        ("a.7z.001", Some("7z")),
        ("a.part2.rar", Some("rar")),
        ("a.r01", Some("rar")),
        ("a.z02", Some("zip")),
        ("a.a01", Some("arj")),
        ("a.zip.123", Some("zip")),
        ("a.txt", None),
        ("a.001", None),
    ] {
        assert_eq!(archive_format(Path::new(name)).as_deref(), format, "{name}");
    }
    let root = std::env::temp_dir().join(format!(
        "ndr-entry-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("src/inner")).unwrap();
    fs::write(root.join("src/inner/b.txt"), b"inside").unwrap();
    fs::write(root.join("src/a[1].txt"), b"wild").unwrap();
    let output = root.join("pack.zip");
    let cancel = AtomicBool::new(false);
    create(
        &[root.join("src/inner"), root.join("src/a[1].txt")],
        &output,
        None,
        &cancel,
    )
    .unwrap();
    let keys: Vec<String> = list(&output, None)
        .unwrap()
        .into_iter()
        .map(|e| e.key)
        .collect();
    let inner = keys.iter().find(|k| k.ends_with("b.txt")).unwrap().clone();
    let extracted = extract_entry_to_temp(&output, None, &inner, &cancel).unwrap();
    assert_eq!(fs::read(&extracted).unwrap(), b"inside");
    let folder = extracted
        .ancestors()
        .find(|p| p.parent() == Some(temp_entry_root().as_path()))
        .unwrap()
        .to_path_buf();
    assert!(
        folder
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".ndr-entry-"),
        "a new folder under the archive cache"
    );
    fs::remove_dir_all(&folder).unwrap();
    let wild = extract_entry_to_temp(&output, None, "a[1].txt", &cancel).unwrap();
    assert_eq!(
        fs::read(&wild).unwrap(),
        b"wild",
        "-spd: brackets are not wildcards"
    );
    fs::remove_dir_all(wild.parent().unwrap()).unwrap();
    assert!(extract_entry_to_temp(&output, None, "../x", &cancel).is_err());
    // Fixed: when extraction fails, as for a missing item, the created folder is not left behind.
    let before: Vec<_> = fs::read_dir(temp_entry_root())
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert!(extract_entry_to_temp(&output, None, "missing.txt", &cancel).is_err());
    let after: Vec<_> = fs::read_dir(temp_entry_root())
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .filter(|n| !before.contains(n))
        .collect();
    assert!(
        after.iter().all(|n| !n
            .to_string_lossy()
            .starts_with(&format!(".ndr-entry-{}-", std::process::id()))),
        "{after:?}"
    );
    fs::remove_dir_all(root).unwrap();
}

/// Fixed: only old ".ndr-entry-*" are removed; recent ones, other names and ones that cannot be renamed because they are open stay.
#[test]
fn stale_temp_entry_folders_are_removed() {
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::{Duration, SystemTime};
    let root = std::env::temp_dir().join(format!(
        "ndr-clean-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let pid = crate::cache::fixture_dead_owner();
    let first = format!(".ndr-entry-{pid}-1");
    let second = format!(".ndr-entry-{pid}-2");
    let busy = format!(".ndr-entry-{pid}-3");
    let trash = format!(".ndr-trash-{pid}-4");
    for name in [first.as_str(), second.as_str(), busy.as_str(), "other"] {
        fs::create_dir_all(root.join(name).join("sub")).unwrap();
        fs::write(root.join(name).join("sub").join("a.txt"), b"x").unwrap();
    }
    fs::create_dir_all(root.join(&trash)).unwrap();
    let week = Duration::from_secs(7 * 24 * 3600);
    let now = crate::cache::fixture_clock(&root);
    // By the current time everything is recent: only the leftover trash folders are removed.
    assert_eq!(clean_stale_temp_entries(&root, week, now), 1);
    assert!(root.join(&first).is_dir() && !root.join(&trash).exists());
    // 8 days later: the folder with an open file (no delete sharing) and the folder with another name stay.
    let locked = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(root.join(&busy).join("sub").join("a.txt"))
        .unwrap();
    let later = now + Duration::from_secs(8 * 24 * 3600);
    assert_eq!(clean_stale_temp_entries(&root, week, later), 2);
    assert!(!root.join(&first).exists() && !root.join(&second).exists());
    assert!(
        root.join(&busy).join("sub").join("a.txt").is_file(),
        "in use: kept whole"
    );
    assert!(root.join("other").is_dir());
    drop(locked);
    assert_eq!(clean_stale_temp_entries(&root, week, later), 1);
    fs::remove_dir_all(root).unwrap();
}

/// Bundled 7-Zip (UzuCore 7zip+α 26.05): ALZ/EGG create, list and extract (including Korean names). 7-Zip refuses adding and the original stays.
#[test]
fn bundled_seven_zip_creates_lists_and_extracts_alz_and_egg() {
    let root = std::env::temp_dir().join(format!(
        "ndr-alzegg-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("src/폴더")).unwrap();
    fs::write(root.join("src/a.txt"), b"alpha").unwrap();
    fs::write(root.join("src/폴더/한글.txt"), "한글 내용".as_bytes()).unwrap();
    let cancel = AtomicBool::new(false);
    let options = |extension: &str, append: bool| crate::commands::ArchiveOptions {
        extension: extension.into(),
        level: 5,
        password: String::new(),
        volume_bytes: None,
        recursive: true,
        append,
    };
    for format in ["alz", "egg"] {
        let archive = root.join(format!("out.{format}"));
        create_configured(
            &[root.join("src/a.txt"), root.join("src/폴더")],
            &archive,
            &options(format, false),
            &cancel,
        )
        .unwrap();
        assert!(can_read_internally(&archive));
        let mut keys: Vec<String> = list(&archive, None)
            .unwrap()
            .into_iter()
            .filter(|e| !e.is_dir)
            .map(|e| e.key.replace('\\', "/"))
            .collect();
        keys.sort();
        assert_eq!(keys, ["a.txt", "폴더/한글.txt"], "{format}");
        let out = root.join(format!("out-{format}"));
        extract(&archive, &out, None, &cancel).unwrap();
        assert_eq!(
            fs::read_to_string(out.join("폴더/한글.txt")).unwrap(),
            "한글 내용",
            "{format}"
        );
        let before = fs::read(&archive).unwrap();
        assert!(
            create_configured(
                &[root.join("src/a.txt")],
                &archive,
                &options(format, true),
                &cancel
            )
            .is_err(),
            "{format} append is refused"
        );
        assert_eq!(
            fs::read(&archive).unwrap(),
            before,
            "{format} original untouched"
        );
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn archive_add_extract_keys_and_names_follow_the_csharp_flows() {
    let root = std::env::temp_dir().join(format!(
        "ndr-arcflow-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("src/dir/deep")).unwrap();
    fs::write(root.join("src/a.txt"), b"a").unwrap();
    fs::write(root.join("src/b.txt"), b"bb").unwrap();
    fs::write(root.join("src/dir/deep/c.txt"), b"ccc").unwrap();
    let cancel = AtomicBool::new(false);
    let options = |extension: &str, append: bool| crate::commands::ArchiveOptions {
        extension: extension.into(),
        level: 5,
        password: String::new(),
        volume_bytes: None,
        recursive: true,
        append,
    };
    let keys = |archive: &Path| {
        let mut keys: Vec<String> = list(archive, None)
            .unwrap()
            .into_iter()
            .filter(|e| !e.is_dir)
            .map(|e| e.key.replace('\\', "/"))
            .collect();
        keys.sort();
        keys
    };
    // ZIP: create anew; adding keeps existing items.
    let zip = root.join("out.zip");
    create_configured(
        &[root.join("src/a.txt")],
        &zip,
        &options("zip", false),
        &cancel,
    )
    .unwrap();
    create_configured(
        &[root.join("src/b.txt"), root.join("src/dir")],
        &zip,
        &options("zip", true),
        &cancel,
    )
    .unwrap();
    assert_eq!(keys(&zip), ["a.txt", "b.txt", "dir/deep/c.txt"]);
    create_configured(
        &[root.join("src/b.txt")],
        &zip,
        &options("zip", false),
        &cancel,
    )
    .unwrap();
    assert_eq!(
        keys(&zip),
        ["b.txt"],
        "without append the archive is replaced"
    );
    // TAR.GZ: create and add.
    let tgz = root.join("out.tar.gz");
    create_configured(
        &[root.join("src/a.txt")],
        &tgz,
        &options("tar.gz", false),
        &cancel,
    )
    .unwrap();
    create_configured(
        &[root.join("src/dir")],
        &tgz,
        &options("tar.gz", true),
        &cancel,
    )
    .unwrap();
    let unpacked = root.join("tgz");
    extract(&tgz, &unpacked, None, &cancel).unwrap();
    let inner = fs::read_dir(&unpacked)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .next()
        .unwrap();
    assert_eq!(keys(&inner), ["a.txt", "dir/deep/c.txt"]);
    // Extract only chosen keys (a folder with everything inside, full paths kept), with progress.
    let full = root.join("full.zip");
    create_configured(
        &[root.join("src/a.txt"), root.join("src/dir")],
        &full,
        &options("zip", false),
        &cancel,
    )
    .unwrap();
    let destination = root.join("picked");
    let mut steps = vec![];
    extract_entries(
        &full,
        &destination,
        &["DIR".into()],
        None,
        &cancel,
        &mut |_, _| ConflictChoice::Overwrite,
        &mut |_, _| None,
        &mut |done, total, _| steps.push((done, total)),
    )
    .unwrap();
    assert!(destination.join("dir/deep/c.txt").is_file() && !destination.join("a.txt").exists());
    assert_eq!(steps.last(), Some(&(3, 3)), "dir, deep, c.txt");
    let entries = list(&full, None).unwrap();
    assert!(!has_single_root_folder(&entries));
    let single = root.join("single.zip");
    create_configured(
        &[root.join("src/dir")],
        &single,
        &options("zip", false),
        &cancel,
    )
    .unwrap();
    assert!(has_single_root_folder(&list(&single, None).unwrap()));
    assert_eq!(
        summary(&entries),
        (2, 2, 4),
        "a.txt + c.txt, dir + dir/deep"
    );
    // Naming rules.
    assert_eq!(
        extract_folder_name(Path::new("C:\\x\\sample.7z.001")),
        "sample.7z"
    );
    assert_eq!(
        extract_folder_name(Path::new("C:\\x\\sample.zip")),
        "sample"
    );
    let first = create_unique_extract_folder(&root, "sample").unwrap();
    let second = create_unique_extract_folder(&root, "sample").unwrap();
    assert_eq!(
        (first, second),
        (
            root.join("sample"),
            PathBuf::from(format!("{}\\sample(2)", root.display()))
        )
    );
    assert_eq!(base_name(Path::new("a.part2.rar")), "a");
    assert_eq!(base_name(Path::new("İ⚙.7z.001")), "İ⚙");
    assert_eq!(base_name(Path::new("İ⚙.PART3.rar")), "İ⚙");
    assert_eq!(base_name(Path::new("a.7z.001")), "a");
    assert_eq!(base_name(Path::new("a.tar.gz")), "a");
    fs::write(root.join("vol.7z.001"), b"x").unwrap();
    fs::write(root.join("vol.7z.002"), b"x").unwrap();
    assert_eq!(
        first_volume_path(&root.join("vol.7z.002")),
        root.join("vol.7z.001")
    );
    fs::create_dir(root.join("vol.7z.003")).unwrap();
    fs::write(root.join("vol.zip"), b"different format").unwrap();
    fs::write(root.join("other.7z.004"), b"different set").unwrap();
    assert_eq!(
        output_family(&root.join("vol.7z.001")),
        [root.join("vol.7z.001"), root.join("vol.7z.002")]
    );
    assert!(
        can_read_internally(Path::new("a.zip"))
            && !can_read_internally(Path::new("a.iso"))
            && !can_read_internally(Path::new("a.part2.rar"))
    );
    assert!(can_read_internally(Path::new("a.alz")) && can_read_internally(Path::new("a.egg")));
    // The bundled 7-Zip cannot read ACE (not in its format list): neither internal reading nor entering.
    assert!(
        !can_read_internally(Path::new("a.ace"))
            && !bundled_can_browse(Path::new("a.ace"))
            && bundled_can_browse(Path::new("a.iso"))
    );
    fs::remove_dir_all(root).unwrap();
}

/// Exercise every format exposed by NDR's create dialog plus the two
/// additional bundled ALZ/EGG writers and WIM (browse-only). These are
/// real archives created, listed, and decoded by the shipped 7zip+.
#[test]
fn supported_archive_formats_round_trip_and_wim_is_not_editable() {
    let root = super::tests::fixture();
    let source = root.join("fixture.txt");
    fs::write(&source, b"ndr-format-verified").unwrap();
    let cancel = AtomicBool::new(false);
    for extension in ["zip", "7z", "tar", "tar.gz", "tar.bz2", "alz", "egg", "wim"] {
        let archive = root.join(format!("fixture.{extension}"));
        let options = crate::commands::ArchiveOptions {
            extension: extension.into(),
            level: 5,
            password: String::new(),
            volume_bytes: None,
            recursive: true,
            append: false,
        };
        create_configured(std::slice::from_ref(&source), &archive, &options, &cancel)
            .unwrap_or_else(|e| panic!("{extension} creation: {e}"));
        assert!(
            bundled_can_browse(&archive),
            "{extension} browse should be advertised"
        );
        assert!(
            !list(&archive, None)
                .unwrap_or_else(|e| panic!("{extension} list: {e}"))
                .is_empty(),
            "{extension} listing"
        );
        let dest = root.join(format!("extracted-{extension}"));
        extract(&archive, &dest, None, &cancel)
            .unwrap_or_else(|e| panic!("{extension} extract: {e}"));
        assert!(
            dest.is_dir() && fs::read_dir(&dest).unwrap().next().is_some(),
            "{extension} extraction should materialize at least one member"
        );
        assert_eq!(
            can_modify(&archive),
            matches!(extension, "zip" | "7z" | "tar"),
            "{extension} edit support"
        );
    }
    let renamed_zipx = root.join("fixture.zipx");
    fs::copy(root.join("fixture.zip"), &renamed_zipx).unwrap();
    assert_eq!(list(&renamed_zipx, None).unwrap()[0].key, "fixture.txt");
    assert!(!can_modify(&renamed_zipx));
    // BZip2 has neither Path nor Size in `7z l -slt -ba`. Give the stream
    // its derived name, then actually decode it (including .tbz2 alias).
    let alias = root.join("aliased.tbz2");
    fs::copy(root.join("fixture.tar.bz2"), &alias).unwrap();
    let streamed = list(&alias, None).unwrap();
    assert_eq!(streamed[0].key, "aliased.tar");
    assert!(!streamed[0].size_known && streamed[0].size == 0);
    let extracted = root.join("alias-extracted");
    extract(&alias, &extracted, None, &cancel).unwrap();
    assert!(extracted.join("aliased.tar").is_file());
    fs::remove_dir_all(root).unwrap();
}

/// All original advertised file extensions get a decision, but archive
/// names absent from `7z i` must not start a job or write a destination.
#[test]
fn every_declared_archive_extension_has_a_capability_and_unsupported_formats_stop_early() {
    let unsupported = ["ace", "tar.lz", "tlz", "uefi"];
    for extension in ARCHIVE_EXTENSIONS {
        let sample = PathBuf::from(format!("sample{extension}"));
        assert_eq!(
            archive_format(&sample).as_deref(),
            Some(&extension[1..]),
            "recognized extension: {extension}"
        );
        assert_eq!(
            bundled_can_browse(&sample),
            !unsupported.contains(&&extension[1..]),
            "7zip+ support: {extension}"
        );
    }
    let root = super::tests::fixture();
    for extension in unsupported {
        let source = root.join(format!("invalid.{extension}"));
        fs::write(&source, b"not a supported archive").unwrap();
        assert!(!can_read_internally(&source));
        let dest = root.join(format!("no-output-{extension}"));
        assert!(list(&source, None).unwrap_err().contains("not supported"));
        assert!(extract(&source, &dest, None, &AtomicBool::new(false)).is_err());
        assert!(
            !dest.exists(),
            "{extension}: failed archive must not create output directory"
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn real_web_corpus_rejects_7z_zstd_codec_before_opening_but_keeps_zipx_zstd() {
    let listing = "Path = a.txt\nSize = 3\nMethod = 04F71101\n";
    assert!(
        reject_unavailable_archive_methods(Path::new("a.7z"), listing)
            .unwrap_err()
            .contains("cannot extract")
    );
    assert!(reject_unavailable_archive_methods(Path::new("a.zipx"), listing).is_ok());
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/archive-web-corpus/samples");
    for name in [
        "test_read_format_7zip_zstd.7z",
        "test_read_format_7zip_solid_zstd.7z",
        "sharpcompress/7Zip.ZSTD.7z",
    ] {
        let archive = corpus.join(name);
        if archive.is_file() {
            let error = list(&archive, None).unwrap_err();
            assert!(error.contains("04F71101"), "{name}: {error}");
        }
    }
    for name in [
        "test_read_format_zip_zstd.zipx",
        "sharpcompress/WinZip27_ZSTD.zipx",
    ] {
        let archive = corpus.join(name);
        if archive.is_file() {
            assert!(
                !list(&archive, None)
                    .unwrap_or_else(|e| panic!("{name}: {e}"))
                    .is_empty()
            );
        }
    }
}

#[test]
fn single_stream_archives_expose_real_member_names_for_selective_copy() {
    for (name, expected) in [
        ("data.tar.zst", "data.tar"),
        ("data.tar.xz", "data.tar"),
        ("data.tar.bz2", "data.tar"),
        ("data.txz", "data.tar"),
        ("data.tbz", "data.tar"),
        ("data.tgz", "data.tar"),
        ("image.iso.Z", "image.iso"),
        ("plain.xz", "plain"),
        ("plain.zstd", "plain"),
    ] {
        assert_eq!(
            stream_member_name(Path::new(name)).as_deref(),
            Some(expected),
            "{name}"
        );
    }
    assert!(stream_member_name(Path::new("invalid.7z")).is_none());
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/archive-web-corpus/samples");
    for (name, expected) in [
        ("test_compat_xz_1.txz", "test_compat_xz_1.tar"),
        ("test_compat_zstd_1.tar.zst", "test_compat_zstd_1.tar"),
        ("test_read_format_iso.iso.Z", "test_read_format_iso.iso"),
        (
            "test_read_format_cpio_svr4_bzip2_rpm.rpm",
            "rpmsample-1.0.0-1.noarch.cpio",
        ),
    ] {
        let sample = corpus.join(name);
        if sample.is_file() {
            assert!(
                list(&sample, None)
                    .unwrap_or_else(|e| panic!("{name}: {e}"))
                    .iter()
                    .any(|e| e.key == expected),
                "{name}: missing {expected}"
            );
        }
    }
    let concatenated = corpus.join("test_compat_gzip_1.tgz");
    if concatenated.is_file() {
        let items = list(&concatenated, None).unwrap();
        assert!(
            items
                .iter()
                .any(|e| e.key == "test-split.taraa" && !e.size_known),
            "7zip+ can underreport concatenated GZip uncompressed sizes"
        );
    }
}
