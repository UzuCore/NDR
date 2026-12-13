use super::*;
use std::sync::mpsc;
use std::thread;

#[test]
fn listing_reuses_native_name_without_changing_path_or_metadata() {
    use std::os::windows::fs::MetadataExt;
    let root = fixture();
    for name in [
        "ascii.txt",
        "\u{ac00}\u{1f680}.txt",
        "\u{00e9}.log",
        "with spaces.txt",
    ] {
        fs::write(root.join(name), name.as_bytes()).unwrap();
    }
    fs::create_dir(root.join("folder")).unwrap();
    let hidden = root.join("hidden.txt");
    fs::write(&hidden, b"h").unwrap();
    let wide: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(hidden.as_os_str())
        .chain(Some(0))
        .collect();
    assert_ne!(
        unsafe { windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(wide.as_ptr(), 0x2) },
        0
    );
    for show in [false, true] {
        let listing = list_dir(&root, show).unwrap();
        let expected: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| show || e.metadata().unwrap().file_attributes() & (2 | 4) == 0)
            .collect();
        assert_eq!(listing.len(), expected.len());
        for row in &listing {
            let original = expected.iter().find(|e| e.path() == row.path).unwrap();
            let m = original.metadata().unwrap();
            assert_eq!(row.name, original.file_name().to_string_lossy());
            assert_eq!(row.is_dir, m.is_dir());
            assert_eq!(row.size, if m.is_dir() { 0 } else { m.len() });
            assert_eq!(row.modified, m.modified().ok());
            assert_eq!(row.attributes, m.file_attributes());
            assert_eq!(row.hidden, m.file_attributes() & 2 != 0);
        }
    }
    fs::remove_dir_all(root).unwrap();
}
pub(super) fn fixture() -> PathBuf {
    use std::sync::atomic::AtomicU64;
    static FIXTURE_ID: AtomicU64 = AtomicU64::new(0);
    let timestamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    loop {
        let id = FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("ndr-core-{}-{timestamp}-{id}", std::process::id()));
        // create_dir is exclusive. Do not silently reuse a folder left
        // by another concurrent test or a previously terminated process.
        match fs::create_dir(&p) {
            Ok(()) => return p,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("could not create isolated fixture {p:?}: {e}"),
        }
    }
}
#[test]
fn simultaneous_test_fixtures_never_share_a_directory() {
    let barrier = Arc::new(std::sync::Barrier::new(16));
    let workers: Vec<_> = (0..16)
        .map(|id| {
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                let root = fixture();
                fs::write(root.join("owner.txt"), id.to_string()).unwrap();
                (root, id)
            })
        })
        .collect();
    let roots: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    let unique: std::collections::HashSet<_> = roots.iter().map(|(root, _)| root).collect();
    assert_eq!(unique.len(), roots.len());
    for (root, id) in roots {
        assert_eq!(
            fs::read_to_string(root.join("owner.txt")).unwrap(),
            id.to_string()
        );
        fs::remove_dir_all(root).unwrap();
    }
}
#[test]
fn description_index_matches_the_sorted_case_insensitive_legacy_lookup() {
    let mut originals = std::collections::BTreeMap::new();
    for (name, value) in [
        ("README.TXT", "first sorted spelling"),
        ("readme.txt", "later spelling"),
        ("한글_문서.TXT", "한글 설명"),
        ("Straße.txt", "German"),
        ("İstanbul.TXT", "Turkish"),
        ("empty_note.txt", ""),
    ] {
        originals.insert(name.to_owned(), value.to_owned());
    }
    let indexed = index_descriptions(originals.clone());
    for name in [
        "Readme.TXT",
        "readme.txt",
        "한글_문서.txt",
        "straße.TXT",
        "İstanbul.txt",
        "empty_note.txt",
        "not-listed.txt",
    ] {
        let expected = originals
            .iter()
            .find(|(source, _)| source.to_lowercase() == name.to_lowercase())
            .map(|(_, note)| note);
        assert_eq!(
            indexed.get(&name.to_lowercase()),
            expected,
            "lookup changed for {name}"
        );
    }
    assert_eq!(
        indexed.get("readme.txt").map(String::as_str),
        Some("first sorted spelling")
    );
}

/// Benchmarks the comment lookup algorithm only, without disk caching.
#[test]
#[ignore = "run explicitly in Release to measure description lookup CPU"]
fn benchmark_many_description_lookups_against_the_old_linear_scan() {
    let source: std::collections::BTreeMap<String, String> = (0..4_000usize)
        .map(|i| {
            (
                format!("한글파일_{i:05}_WithDescription.TXT"),
                format!("설명 {i}"),
            )
        })
        .collect();
    let names: Vec<_> = (0..4_000usize)
        .step_by(2)
        .map(|i| format!("한글파일_{i:05}_withdescription.txt"))
        .collect();
    let start = Instant::now();
    let old_results: Vec<_> = names
        .iter()
        .map(|name| {
            source
                .iter()
                .find(|(candidate, _)| candidate.to_lowercase() == name.to_lowercase())
                .map(|(_, note)| note.clone())
        })
        .collect();
    let old_elapsed = start.elapsed();
    let start = Instant::now();
    let index = index_descriptions(source);
    let new_results: Vec<_> = names
        .iter()
        .map(|name| index.get(&name.to_lowercase()).cloned())
        .collect();
    let indexed_elapsed = start.elapsed();
    assert_eq!(new_results, old_results);
    println!(
        "description_lookup entries=4000 queries={} legacy_ms={:.3} indexed_ms={:.3} speedup={:.2}x",
        names.len(),
        old_elapsed.as_secs_f64() * 1000.0,
        indexed_elapsed.as_secs_f64() * 1000.0,
        old_elapsed.as_secs_f64() / indexed_elapsed.as_secs_f64(),
    );
}

#[test]
fn copying_many_files_preserves_all_descriptions_bytes_and_source() {
    let root = fixture();
    let source = root.join("source");
    let destination = root.join("destination");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&destination).unwrap();
    let mut descriptions = String::new();
    for number in 0..240u32 {
        let name = format!("파일_{number:04}_DATA.txt");
        let note = format!("설명_{number:04}_metadata");
        descriptions.push_str(&format!("{name}={note}\r\n"));
        let bytes: Vec<u8> = (0..1536)
            .map(|offset| (number as usize + offset) as u8)
            .collect();
        fs::write(source.join(&name), &bytes).unwrap();
    }
    let mut encoded = vec![0xff, 0xfe];
    encoded.extend(descriptions.encode_utf16().flat_map(u16::to_le_bytes));
    fs::write(source.join("descript.dat"), encoded).unwrap();
    let original = compat::read_descriptions(&source, true).unwrap();
    assert_eq!(original.len(), 240);

    let events = run_events(Operation::Copy {
        sources: vec![source.clone()],
        destination: destination.clone(),
        move_files: false,
    });
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Error { .. } | Event::Fatal(_))),
        "batch copy failed: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::Finished {
                cancelled: false,
                files: 240,
                bytes: 368640,
            }
        )),
        "unexpected copy totals: {events:?}"
    );
    let copied = destination.join("source");
    let transferred = compat::read_descriptions(&copied, true).unwrap();
    assert_eq!(transferred, original);
    for number in 0..240u32 {
        let file = format!("파일_{number:04}_DATA.txt");
        assert_eq!(
            fs::read(source.join(&file)).unwrap(),
            fs::read(copied.join(&file)).unwrap(),
            "content differs for {file}"
        );
    }
    assert!(
        !fs::read_dir(&copied).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".ndr-copy-")
        }),
        "atomic copy staging must be cleaned"
    );
    assert_eq!(
        compat::read_descriptions(&source, true).unwrap(),
        original,
        "source description was changed by a copy"
    );
    fs::remove_dir_all(root).unwrap();
}

/// An opt-in end-to-end copy benchmark: includes conflict-safe staging,
/// Win32 path validation, progress accounting and metadata preservation.
/// Only writes inside its uniquely named temporary fixture.
#[test]
#[ignore = "isolated disk copy throughput measurement; run explicitly in Release"]
fn benchmark_real_copy_large_file_and_many_small_files() {
    use sha2::{Digest, Sha256};
    use std::io::Write;

    fn digest(path: &Path) -> [u8; 32] {
        let mut file = fs::File::open(path).unwrap();
        let mut hasher = Sha256::new();
        let mut bytes = [0; 65536];
        loop {
            let n = file.read(&mut bytes).unwrap();
            if n == 0 {
                break;
            }
            hasher.update(&bytes[..n]);
        }
        hasher.finalize().into()
    }
    fn copy_timed(sources: Vec<PathBuf>, target: PathBuf) -> (Duration, Vec<Event>) {
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        run_with_options(
            Operation::Copy {
                sources,
                destination: target,
                move_files: false,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
            OperationOptions {
                use_descriptions: false,
                ..Default::default()
            },
        );
        (started.elapsed(), rx.into_iter().collect())
    }

    let root = fixture();
    let large_source = root.join("large-source.bin");
    let mut file = fs::File::create(&large_source).unwrap();
    let pattern: Vec<u8> = (0..1024 * 1024)
        .map(|i| ((i * 73 + 31) % 251) as u8)
        .collect();
    for _ in 0..64 {
        file.write_all(&pattern).unwrap();
    }
    drop(file);
    let large_dest = root.join("large-dest");
    let (elapsed, events) = copy_timed(vec![large_source.clone()], large_dest.clone());
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Fatal(_) | Event::Error { .. })),
        "{events:?}"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        Event::Finished {
            cancelled: false,
            files: 1,
            bytes: 67108864,
        }
    )));
    assert_eq!(
        digest(&large_source),
        digest(&large_dest.join("large-source.bin"))
    );
    println!(
        "REAL_COPY_LARGE bytes=67108864 durationMs={:.3} MiBps={:.2} sha256=match",
        elapsed.as_secs_f64() * 1000.0,
        64.0 / elapsed.as_secs_f64(),
    );

    let small_source = root.join("small-source");
    let small_dest = root.join("small-dest");
    fs::create_dir(&small_source).unwrap();
    let sources: Vec<_> = (0..800)
        .map(|number| {
            let path = small_source.join(format!("sample_{number:04}.bin"));
            fs::write(&path, &pattern[..2048]).unwrap();
            path
        })
        .collect();
    let (elapsed, events) = copy_timed(sources.clone(), small_dest.clone());
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Fatal(_) | Event::Error { .. })),
        "{events:?}"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        Event::Finished {
            cancelled: false,
            files: 800,
            bytes: 1638400,
        }
    )));
    for source in &sources {
        assert_eq!(
            digest(source),
            digest(&small_dest.join(source.file_name().unwrap()))
        );
    }
    println!(
        "REAL_COPY_SMALL files=800 bytes=1638400 durationMs={:.3} filesPerSec={:.2} sha256=match",
        elapsed.as_secs_f64() * 1000.0,
        800.0 / elapsed.as_secs_f64(),
    );
    // Exercise the real movement, deletion and ZIP paths with owned
    // files after measuring ordinary copy. Keep fixture setup/verification
    // outside the measured durations.
    fn perform(operation: Operation) -> Duration {
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        run_with_options(
            operation,
            tx,
            Arc::new(AtomicBool::new(false)),
            OperationOptions {
                use_descriptions: false,
                ..Default::default()
            },
        );
        let elapsed = started.elapsed();
        let events: Vec<_> = rx.into_iter().collect();
        assert!(
            !events.iter().any(|event| matches!(
                event,
                Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
            )),
            "{events:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Finished {
                cancelled: false,
                ..
            }
        )));
        elapsed
    }
    let moved = root.join("moved");
    let elapsed = perform(Operation::Copy {
        sources: vec![small_source.clone()],
        destination: moved.clone(),
        move_files: true,
    });
    assert!(!small_source.exists());
    let moved = moved.join("small-source");
    assert_eq!(fs::read_dir(&moved).unwrap().count(), sources.len());
    for source in &sources {
        let name = source.file_name().unwrap();
        assert_eq!(digest(&moved.join(name)), digest(&small_dest.join(name)));
    }
    println!(
        "REAL_MOVE files=800 durationMs={:.3} sha256=match",
        elapsed.as_secs_f64() * 1000.0
    );

    let archive = root.join("roundtrip.zip");
    let extraction = root.join("extract");
    let cancel = AtomicBool::new(false);
    let options = crate::commands::ArchiveOptions {
        extension: "zip".into(),
        level: 5,
        password: String::new(),
        volume_bytes: None,
        recursive: true,
        append: false,
    };
    let started = Instant::now();
    crate::archive::create_configured(std::slice::from_ref(&moved), &archive, &options, &cancel)
        .unwrap();
    let pack = started.elapsed();
    let started = Instant::now();
    crate::archive::extract(&archive, &extraction, None, &cancel).unwrap();
    let unpack = started.elapsed();
    for source in &sources {
        let name = source.file_name().unwrap();
        assert_eq!(
            digest(&moved.join(name)),
            digest(&extraction.join("small-source").join(name))
        );
    }
    println!(
        "REAL_ZIP files=800 createMs={:.3} extractMs={:.3} sha256=match",
        pack.as_secs_f64() * 1000.0,
        unpack.as_secs_f64() * 1000.0
    );

    let elapsed = perform(Operation::Delete {
        sources: vec![moved.clone()],
        recycle: false,
    });
    assert!(!moved.exists());
    assert_eq!(fs::read_dir(&small_dest).unwrap().count(), sources.len());
    println!(
        "REAL_DELETE files=800 durationMs={:.3} sibling=preserved",
        elapsed.as_secs_f64() * 1000.0
    );
    assert_eq!(
        digest(&large_source),
        digest(&large_dest.join("large-source.bin"))
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "explicit 1 GiB local disk regression; owned temporary data only"]
fn batch90_large_copy_integrity_and_pre_cancel() {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    const BYTES: u64 = 1024 * 1024 * 1024;
    let root = fixture();
    let source = root.join("large.bin");
    let mut file = fs::File::create(&source).unwrap();
    let mut block: Vec<u8> = (0..1024 * 1024)
        .map(|i| ((i * 73 + 31) % 251) as u8)
        .collect();
    let mut expected = Sha256::new();
    for i in 0..1024u64 {
        block[..8].copy_from_slice(&i.to_le_bytes());
        file.write_all(&block).unwrap();
        expected.update(&block);
    }
    file.sync_all().unwrap();
    drop(file);
    let target = root.join("destination");
    let (tx, rx) = mpsc::channel();
    let started = Instant::now();
    run_with_options(
        Operation::Copy {
            sources: vec![source.clone()],
            destination: target.clone(),
            move_files: false,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
        OperationOptions {
            use_descriptions: false,
            ..Default::default()
        },
    );
    let elapsed = started.elapsed();
    let events: Vec<_> = rx.into_iter().collect();
    assert!(!events.iter().any(|event| matches!(
        event,
        Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::Finished {
            cancelled: false,
            files: 1,
            bytes: BYTES
        }
    )));
    let mut actual = Sha256::new();
    let mut file = fs::File::open(target.join("large.bin")).unwrap();
    loop {
        let n = file.read(&mut block).unwrap();
        if n == 0 {
            break;
        }
        actual.update(&block[..n]);
    }
    assert_eq!(actual.finalize(), expected.finalize());
    assert_eq!(fs::metadata(&source).unwrap().len(), BYTES);
    let cancelled = root.join("cancelled");
    let (tx, rx) = mpsc::channel();
    run_with_options(
        Operation::Copy {
            sources: vec![source.clone()],
            destination: cancelled.clone(),
            move_files: true,
        },
        tx,
        Arc::new(AtomicBool::new(true)),
        OperationOptions {
            use_descriptions: false,
            ..Default::default()
        },
    );
    let events: Vec<_> = rx.into_iter().collect();
    assert!(events.iter().any(|event| matches!(
        event,
        Event::Finished {
            cancelled: true,
            ..
        }
    )));
    assert!(source.is_file() && !cancelled.join("large.bin").exists());
    drop(file);
    eprintln!(
        "BATCH90 1GiB copy duration_ms={:.3} sha256=match pre_cancel_move=preserved",
        elapsed.as_secs_f64() * 1000.0
    );
    fs::remove_dir_all(root).unwrap();
}

/// Original GetFileListToWork (FUN_00413ac4) + FUN_004138d4: the totals of a folder copy are known before the first file.

#[test]
fn batch361_recursive_preflight_matches_legacy_with_absolute_and_relative_paths() {
    let root = fixture();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    let file = source.join("data.bin");
    fs::write(&file, b"data").unwrap();
    for source in [
        &source,
        &file,
        &root.join("missing"),
        &root.join("source/../source"),
        &PathBuf::from("."),
    ] {
        for destination in [
            &root.join("other"),
            &root.join("source/child"),
            &root.join("source"),
            &PathBuf::from("."),
        ] {
            let legacy = fs::symlink_metadata(source).is_ok_and(|meta| meta.is_dir())
                && inside(source, destination).unwrap();
            assert_eq!(
                recursive_transfer(
                    source,
                    destination,
                    absolute_preflight_path(destination).as_deref()
                )
                .unwrap(),
                legacy
            );
        }
    }
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn batch364_verified_move_handle_deletes_only_opened_link_and_keeps_locked_source() {
    let root = fixture();
    let source = root.join("source.bin");
    let alias = root.join("hardlink.bin");
    let target = root.join("target.bin");
    let replaced = root.join("renamed.bin");
    fs::write(&source, b"verified data").unwrap();
    fs::hard_link(&source, &alias).unwrap();
    let (mut input, right) = open_transfer_source(&source, 13, true).unwrap();
    assert!(right.is_ok());
    assert!(rename_new(&source, &replaced).is_err());
    assert!(fs::remove_file(&source).is_err());
    let mut data = Vec::new();
    input.read_to_end(&mut data).unwrap();
    fs::write(&target, &data).unwrap();
    finish_transfer_source(input, &source, right).unwrap();
    assert!(!source.exists());
    assert_eq!(fs::read(&alias).unwrap(), b"verified data");
    assert_eq!(fs::read(&target).unwrap(), b"verified data");
    fs::write(&source, b"locked reader").unwrap();
    let reader = open_read(&source).unwrap();
    let (input, right) = open_transfer_source(&source, 13, true).unwrap();
    assert!(right.is_err());
    assert!(finish_transfer_source(input, &source, right).is_err());
    drop(reader);
    assert_eq!(fs::read(&source).unwrap(), b"locked reader");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn batch364_overwrite_move_commits_data_then_removes_only_source_link() {
    let root = fixture();
    fs::create_dir(root.join("in")).unwrap();
    fs::create_dir(root.join("out")).unwrap();
    let source = root.join("in/a");
    let alias = root.join("in/alias");
    fs::write(&source, b"new content").unwrap();
    fs::hard_link(&source, &alias).unwrap();
    fs::write(root.join("out/a"), b"old destination").unwrap();
    let events = copy(&root, true, false, ConflictChoice::Overwrite);
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
        )),
        "{events:?}"
    );
    assert!(!source.exists());
    assert_eq!(fs::read(&alias).unwrap(), b"new content");
    assert_eq!(fs::read(root.join("out/a")).unwrap(), b"new content");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn batch364_resume_move_preserves_hardlink_and_rejects_mismatching_prefix() {
    let root = fixture();
    fs::create_dir(root.join("in")).unwrap();
    fs::create_dir(root.join("out")).unwrap();
    let source = root.join("in/a");
    let alias = root.join("in/alias");
    let target = root.join("out/a");
    fs::write(&source, b"abcdefgh").unwrap();
    fs::hard_link(&source, &alias).unwrap();
    fs::write(&target, b"wrong").unwrap();
    let mut permissions = fs::metadata(&target).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&target, permissions).unwrap();
    let events = copy(&root, true, false, ConflictChoice::Resume);
    assert!(events.iter().any(|e| matches!(
        e,
        Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
    )));
    assert_eq!(fs::read(&source).unwrap(), b"abcdefgh");
    assert_eq!(fs::read(&target).unwrap(), b"wrong");
    assert!(fs::metadata(&target).unwrap().permissions().readonly());
    clear_read_only(&target, &fs::metadata(&target).unwrap());
    fs::write(&target, b"abcd").unwrap();
    let events = copy(&root, true, false, ConflictChoice::Resume);
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
        )),
        "{events:?}"
    );
    assert!(!source.exists());
    assert_eq!(fs::read(&alias).unwrap(), b"abcdefgh");
    assert_eq!(fs::read(&target).unwrap(), b"abcdefgh");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn resume_write_open_failure_retains_readonly_destination() {
    for moving in [false, true] {
        let root = fixture();
        fs::create_dir(root.join("in")).unwrap();
        fs::create_dir(root.join("out")).unwrap();
        let source = root.join("in/a");
        let target = root.join("out/a");
        fs::write(&source, b"abcdefgh").unwrap();
        fs::write(&target, b"abcd").unwrap();
        let mut permissions = fs::metadata(&target).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&target, permissions).unwrap();
        // Attribute writes remain possible, but reopening for content
        // writes must fail while this real Windows reader is held.
        let reader = open_read(&target).unwrap();
        let events = copy(&root, moving, false, ConflictChoice::Resume);
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
            )),
            "{events:?}"
        );
        assert_eq!(fs::read(&source).unwrap(), b"abcdefgh");
        assert_eq!(fs::read(&target).unwrap(), b"abcd");
        assert!(fs::metadata(&target).unwrap().permissions().readonly());
        drop(reader);
        clear_read_only(&target, &fs::metadata(&target).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(windows)]
#[test]
fn resume_handle_keeps_verified_prefix_locked_through_append() {
    let root = fixture();
    let target = root.join("part.bin");
    fs::write(&target, b"abcd").unwrap();
    let (mut output, original) = open_resume_target(&target).unwrap();
    let mut prefix = [0u8; 4];
    output.read_exact(&mut prefix).unwrap();
    assert_eq!(&prefix, b"abcd");
    assert!(OpenOptions::new().write(true).open(&target).is_err());
    assert!(rename_new(&target, &root.join("replaced.bin")).is_err());
    assert!(fs::remove_file(&target).is_err());
    output.write_all(b"efgh").unwrap();
    output.sync_all().unwrap();
    output.set_permissions(original).unwrap();
    drop(output);
    assert_eq!(fs::read(&target).unwrap(), b"abcdefgh");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn directory_stage_collision_preserves_existing_tree() {
    let root = fixture();
    let existing = root.join("existing-stage");
    fs::create_dir(&existing).unwrap();
    fs::write(existing.join("original"), b"other writer's data").unwrap();
    assert!(DirectoryStage::create(existing.clone()).is_err());
    assert_eq!(
        fs::read(existing.join("original")).unwrap(),
        b"other writer's data"
    );
    let owned_path = {
        let owned = DirectoryStage::unique(&root, "replace-stage-test").unwrap();
        fs::create_dir(owned.path.join("data")).unwrap();
        fs::write(owned.path.join("data/partial"), b"uncommitted").unwrap();
        owned.path.clone()
    };
    assert!(!owned_path.exists(), "an owned partial stage is cleaned");
    assert_eq!(
        fs::read(existing.join("original")).unwrap(),
        b"other writer's data",
        "cleanup cannot claim a preexisting directory"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recursive_copy_and_move_are_rejected_before_creating_destination_folders() {
    let root = fixture();
    let source = root.join("source");
    fs::create_dir_all(source.join("nested")).unwrap();
    fs::write(source.join("nested/data.txt"), b"source remains intact").unwrap();
    for moving in [false, true] {
        let forbidden = source.join("nested/new/copies");
        assert!(!forbidden.exists());
        let events = run_events(Operation::Copy {
            sources: vec![source.clone()],
            destination: forbidden.clone(),
            move_files: moving,
        });
        assert!(
            events.iter().any(
                |event| matches!(event, Event::Fatal(message) if message.contains("inside it"))
            ),
            "a recursive copy/move must be refused: {events:?}"
        );
        assert!(
            !forbidden.exists(),
            "refused operation must not create even an empty destination folder"
        );
        assert!(
            !source.join("nested/new").exists(),
            "refused operation must not create any parent directories"
        );
        assert_eq!(
            fs::read(source.join("nested/data.txt")).unwrap(),
            b"source remains intact"
        );
    }
    let safe_destination = root.join("destination");
    let events = run_events(Operation::Copy {
        sources: vec![source.clone()],
        destination: safe_destination.clone(),
        move_files: false,
    });
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::Fatal(..) | Event::Error { .. })),
        "normal copy must still work: {events:?}"
    );
    assert_eq!(
        fs::read(safe_destination.join("source/nested/data.txt")).unwrap(),
        b"source remains intact"
    );
    fs::remove_dir_all(root).unwrap();
}

// Preflight totals are advisory: a slow/redirected provider may skip
// the entire estimate. If emitted, the one exact total must precede
// all actual progress. Final accounting is always mandatory.
fn assert_optional_preflight_totals(events: &[Event], files: u64, bytes: u64) {
    let first_progress = events
        .iter()
        .position(|e| matches!(e, Event::Progress { .. }))
        .expect("actual progress");
    let mut seen = false;
    for (index, event) in events.iter().enumerate() {
        if let Event::Totals {
            files: counted,
            bytes: size,
        } = event
        {
            assert!(!seen, "duplicate preflight totals");
            assert!(index < first_progress, "totals must precede work");
            assert_eq!(
                (*counted, *size),
                (Some(files), Some(bytes)),
                "inaccurate preflight total"
            );
            seen = true;
        }
    }
}

/// Original GetFileListToWork (FUN_00413ac4) + FUN_004138d4: when the bounded scan completes, totals precede the first file.
/// A move inside the same drive whose destination name is free counts as one item (renamed as a whole).
#[test]
fn replacement_sidecars_do_not_publish_incorrect_fixed_move_totals() {
    let p = fixture();
    let source = p.join("source");
    let destination = p.join("out");
    fs::create_dir_all(source.join("nested")).unwrap();
    fs::create_dir_all(destination.join("source")).unwrap();
    fs::write(source.join("data"), b"abc").unwrap();
    fs::write(source.join("nested/descript.ion"), b"raw sidecar").unwrap();
    let cancel = AtomicBool::new(false);
    let ample = || Instant::now() + Duration::from_secs(30);
    assert_eq!(
        tree_totals_before(
            std::slice::from_ref(&source),
            &destination,
            true,
            true,
            &cancel,
            ample()
        ),
        None
    );
    assert_eq!(
        tree_totals_before(
            std::slice::from_ref(&source),
            &destination,
            false,
            true,
            &cancel,
            ample()
        ),
        Some((1, 3))
    );
    assert_eq!(
        tree_totals_before(&[source], &destination, true, false, &cancel, ample()),
        Some((2, 14))
    );
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn copy_reports_tree_totals_before_the_first_file() {
    let p = fixture();
    fs::create_dir_all(p.join("in/a/sub")).unwrap();
    fs::write(p.join("in/a/x.txt"), [0u8; 5]).unwrap();
    fs::write(p.join("in/a/sub/y.txt"), [0u8; 7]).unwrap();
    let cancel = AtomicBool::new(false);
    let source = [p.join("in/a")];
    let destination = p.join("out");
    // Exercise the actual bounded scanner with a generous deadline,
    // independently of runner scheduling and disk classification.
    let ample = || Instant::now() + Duration::from_secs(30);
    assert_eq!(
        tree_totals_before(&source, &destination, false, false, &cancel, ample()),
        Some((2, 12))
    );
    assert_eq!(
        tree_totals_before(&source, &destination, false, false, &cancel, Instant::now()),
        None
    );
    let events = copy(&p, false, false, ConflictChoice::Overwrite);
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
        )),
        "{events:?}"
    );
    assert_optional_preflight_totals(&events, 2, 12);
    assert!(matches!(
        events.last(),
        Some(Event::Finished {
            cancelled: false,
            files: 2,
            bytes: 12
        })
    ));
    assert_eq!(fs::read(p.join("out/a/x.txt")).unwrap(), [0u8; 5]);
    assert_eq!(fs::read(p.join("out/a/sub/y.txt")).unwrap(), [0u8; 7]);
    assert_eq!(
        tree_totals_before(
            &[p.join("out/a")],
            &p.join("other"),
            true,
            false,
            &cancel,
            ample()
        ),
        Some((1, 0)),
        "a same-drive move renames the folder"
    );
    assert_eq!(
        tree_totals_before(
            &[p.join("out/a")],
            &p.join("in"),
            true,
            false,
            &cancel,
            ample()
        ),
        Some((2, 12)),
        "the destination name exists, so its files are moved one by one"
    );
    fs::remove_dir_all(&p).unwrap();
}

#[test]
fn large_selection_starts_without_partial_totals_and_throttles_progress() {
    let root = fixture();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    let sources: Vec<_> = (0..64)
        .map(|index| {
            let path = source.join(format!("{index}.txt"));
            fs::write(&path, b"data").unwrap();
            path
        })
        .collect();
    let many: Vec<_> = sources.iter().cloned().cycle().take(2049).collect();
    let destination = root.join("destination");
    assert_eq!(
        tree_totals(&many, &destination, false, false, &AtomicBool::new(false)),
        None
    );

    let start = Instant::now();
    let events = run_events(Operation::Copy {
        sources,
        destination: destination.clone(),
        move_files: false,
    });
    let limit = start.elapsed().as_millis() / 40 + 1;
    let count = events
        .iter()
        .filter(|event| matches!(event, Event::Progress { .. }))
        .count();
    assert!(
        (1..=limit).contains(&(count as u128)),
        "{count} updates in {:?}",
        start.elapsed()
    );
    assert_eq!(
        count,
        events
            .iter()
            .filter(|event| matches!(event, Event::Target { .. }))
            .count()
    );
    assert!(matches!(
        events.last(),
        Some(Event::Finished {
            cancelled: false,
            files: 64,
            bytes: 256
        })
    ));
    assert_eq!(fs::read_dir(destination).unwrap().count(), 64);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn parallel_stages_are_private_until_publication_and_clean_on_cancel() {
    let root = fixture();
    let source = root.join("parallel-source");
    let destination = root.join("parallel-target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&destination).unwrap();
    let mut entries = Vec::new();
    for i in 0..32 {
        let name = format!("item-{i:02}.bin");
        fs::write(source.join(&name), vec![i as u8; 2048]).unwrap();
        entries.push((std::ffi::OsString::from(name), InventoryEntry::File(2048)));
    }
    // An existing target must not enter speculative staging.
    fs::write(destination.join(&entries[0].0), b"existing").unwrap();
    let cancel = AtomicBool::new(false);
    let mut prepared = with_copy_pipeline(
        &source,
        &destination,
        &entries,
        4,
        PARALLEL_COPY_MAX_FILE,
        CopyStagePolicy::Selected,
        &cancel,
        None,
        |lanes| {
            (0..entries.len())
                .map(|i| lanes[i % 4].recv().ok().flatten())
                .collect::<Vec<_>>()
        },
    );
    assert!(prepared[0].is_none());
    assert_eq!(prepared.iter().flatten().count(), 31);
    for (i, ((name, _), pending)) in entries.iter().zip(&prepared).enumerate().skip(1) {
        assert!(!destination.join(name).exists());
        let pending = pending.as_ref().unwrap();
        assert_eq!(fs::read(&pending.stage.path).unwrap(), vec![i as u8; 2048]);
    }
    // Even a target that appeared AFTER preparation is not overwritten.
    let conflict = destination.join(&entries[1].0);
    fs::write(&conflict, b"late collision").unwrap();
    let mut staged = prepared[1].take().unwrap();
    assert!(fs::rename(&staged.stage.path, destination.join("unwanted-rename")).is_err());
    staged.stage.close();
    assert!(commit_file(&staged.stage.path, &conflict, false).is_err());
    drop(staged);
    assert_eq!(fs::read(&conflict).unwrap(), b"late collision");
    cancel.store(true, Ordering::Relaxed);
    with_copy_pipeline(
        &source,
        &destination,
        &entries,
        4,
        PARALLEL_COPY_MAX_FILE,
        CopyStagePolicy::Selected,
        &cancel,
        None,
        |lanes| {
            assert!(lanes.iter().all(|lane| lane.recv().is_err()));
        },
    );
    drop(prepared);
    cancel.store(false, Ordering::Relaxed);
    with_copy_pipeline(
        &source,
        &destination,
        &entries,
        4,
        PARALLEL_COPY_MAX_FILE,
        CopyStagePolicy::Selected,
        &cancel,
        None,
        |lanes| {
            let _ = lanes[0].recv();
            // Stop without consuming the remaining results. Closing
            // the receivers must unblock every producer and clean stages.
        },
    );
    assert_eq!(fs::read_dir(&destination).unwrap().count(), 2);
    for (i, (name, _)) in entries.iter().enumerate() {
        assert_eq!(fs::read(source.join(name)).unwrap(), vec![i as u8; 2048]);
    }
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
#[ignore = "owned fixed-drive 800-file fresh folder copy A/B, including actual commits"]
fn bounded_parallel_copy_real_ab_benchmark() {
    let root = fixture();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let source = root.join("payload");
    fs::create_dir(&source).unwrap();
    assert!(fixed_local_copy_path(&source));
    let count = 800u64;
    for i in 0..count {
        let mut data = vec![0x61; 2048];
        data[..8].copy_from_slice(&i.to_le_bytes());
        fs::write(source.join(format!("item-{i:04}.bin")), data).unwrap();
    }
    for selected in [false, true] {
        let mut times = [Vec::new(), Vec::new()];
        let sources: Vec<PathBuf> = if selected {
            (0..count)
                .map(|i| source.join(format!("item-{i:04}.bin")))
                .collect()
        } else {
            vec![source.clone()]
        };
        for round in 0..3 {
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let target = root.join(format!("round-{round}-{mode}"));
                FORCE_SERIAL_COPY.with(|f| f.set(mode == 0));
                PARALLEL_COPY_PREPARED.with(|n| n.set(0));
                let (tx, rx) = mpsc::channel();
                let start = Instant::now();
                run_with_options(
                    Operation::Copy {
                        sources: sources.clone(),
                        destination: target.clone(),
                        move_files: false,
                    },
                    tx,
                    Arc::new(AtomicBool::new(false)),
                    OperationOptions {
                        use_descriptions: false,
                        incremental_progress: true,
                        ..Default::default()
                    },
                );
                let ms = start.elapsed().as_secs_f64() * 1000.;
                FORCE_SERIAL_COPY.with(|f| f.set(false));
                let staged = PARALLEL_COPY_PREPARED.with(|n| n.get());
                if mode == 0 {
                    assert_eq!(staged, 0);
                } else {
                    assert_eq!(staged, count as usize);
                }
                let events: Vec<_> = rx.into_iter().collect();
                assert!(!events.iter().any(|e| matches!(
                    e,
                    Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
                )));
                assert!(
                    matches!(events.last(),Some(Event::Finished{cancelled:false,files,bytes}) if *files==count && *bytes==count*2048)
                );
                let inventory = events
                    .iter()
                    .rev()
                    .find_map(|e| match e {
                        Event::Inventory(i) => Some(i),
                        _ => None,
                    })
                    .unwrap();
                assert!(inventory.complete());
                assert_eq!((inventory.files, inventory.bytes), (count, count * 2048));
                let output = if selected {
                    target.clone()
                } else {
                    target.join("payload")
                };
                assert_eq!(fs::read_dir(&output).unwrap().count(), count as usize);
                for i in 0..count {
                    let name = format!("item-{i:04}.bin");
                    assert_eq!(
                        fs::read(source.join(&name)).unwrap(),
                        fs::read(output.join(name)).unwrap()
                    );
                }
                println!(
                    "PARALLEL_COPY_AB selected={selected} round={round} mode={mode} files={count} staged={staged} ms={ms:.3}"
                );
                times[mode].push(ms);
                fs::remove_dir_all(target).unwrap();
            }
        }
        for group in &mut times {
            group.sort_by(f64::total_cmp);
        }
        println!(
            "PARALLEL_COPY_MEDIAN selected={selected} serial_ms={:.3} parallel_ms={:.3}",
            times[0][1], times[1][1]
        );
    }
}

#[cfg(windows)]
#[test]
fn pinned_copy_metadata_preserves_raw_times_and_attributes() {
    use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
    use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
    let root = fixture();
    let source = root.join("source");
    let target = root.join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    let cancel = AtomicBool::new(false);
    let mut scratch = Vec::new();
    for (i, attributes) in [0x80u32, 0x20, 0x22, 0x24, 0x21, 0x27, 0x01]
        .into_iter()
        .enumerate()
    {
        let p = source.join(format!("file-{i}"));
        fs::write(&p, b"test metadata").unwrap();
        let file = OpenOptions::new().write(true).open(&p).unwrap();
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000 + i as u64);
        file.set_times(
            fs::FileTimes::new()
                .set_modified(t)
                .set_accessed(t + Duration::from_secs(42)),
        )
        .unwrap();
        drop(file);
        let wide: Vec<_> = p.as_os_str().encode_wide().chain(Some(0)).collect();
        assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), attributes) }, 0);
        let meta = fs::symlink_metadata(&p).unwrap();
        for clear in [false, true] {
            let mut a = prepare_regular_copy(
                &p,
                &target.join("legacy"),
                &meta,
                false,
                clear,
                CopyStagePolicy::Selected,
                &mut scratch,
                &cancel,
                None,
                |_| {},
            )
            .unwrap();
            let mut b = prepare_regular_copy(
                &p,
                &target.join("combined"),
                &meta,
                false,
                clear,
                CopyStagePolicy::Directory,
                &mut scratch,
                &cancel,
                None,
                |_| {},
            )
            .unwrap();
            a.stage.close();
            b.stage.close();
            let read = |s: &PreparedCopy| {
                let m = fs::symlink_metadata(&s.stage.path).unwrap();
                (
                    m.creation_time(),
                    m.last_access_time(),
                    m.last_write_time(),
                    m.file_attributes(),
                    m.len(),
                )
            };
            assert_eq!(read(&a), read(&b), "attrs={attributes:#x} clear={clear}");
            assert_eq!(
                fs::read(&a.stage.path).unwrap(),
                fs::read(&b.stage.path).unwrap()
            );
            drop(a);
            drop(b);
            assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        }
        clear_read_only(&p, &meta);
    }
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
#[ignore = "owned actual file copy metadata A/B"]
fn bulk_copy_metadata_ab_benchmark() {
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
            LEGACY_COPY_METADATA.store(false, Ordering::Relaxed);
        }
    }
    let root = fixture();
    let _cleanup = Cleanup(root.clone());
    let source = root.join("metadata-payload");
    fs::create_dir(&source).unwrap();
    assert!(fixed_local_copy_path(&source));
    let count = 600usize;
    let paths: Vec<_> = (0..count)
        .map(|i| {
            let path = source.join(format!("item-{i:04}.bin"));
            let mut data = vec![(i % 251) as u8; [256, 2048, 16384, 65536][i % 4]];
            data[..8].copy_from_slice(&(i as u64).to_le_bytes());
            fs::write(&path, &data).unwrap();
            path
        })
        .collect();
    let total: u64 = paths.iter().map(|p| fs::metadata(p).unwrap().len()).sum();
    for selected in [true, false] {
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..5 {
            for mode in [round % 2, (round + 1) % 2] {
                LEGACY_COPY_METADATA.store(mode == 0, Ordering::Relaxed);
                COMBINED_COPY_METADATA_COUNT.store(0, Ordering::Relaxed);
                PARALLEL_COPY_PREPARED.with(|c| c.set(0));
                let target = root.join(format!("output-{selected}-{round}-{mode}"));
                let (tx, rx) = mpsc::channel();
                let sources = if selected {
                    paths.clone()
                } else {
                    vec![source.clone()]
                };
                let start = Instant::now();
                run_with_options(
                    Operation::Copy {
                        sources,
                        destination: target.clone(),
                        move_files: false,
                    },
                    tx,
                    Arc::new(AtomicBool::new(false)),
                    OperationOptions {
                        use_descriptions: false,
                        incremental_progress: true,
                        ..Default::default()
                    },
                );
                let ms = start.elapsed().as_secs_f64() * 1000.;
                assert_eq!(PARALLEL_COPY_PREPARED.with(|c| c.get()), count);
                let applied = COMBINED_COPY_METADATA_COUNT.load(Ordering::Relaxed);
                assert_eq!(applied, if mode == 0 || selected { 0 } else { count });
                let events: Vec<_> = rx.into_iter().collect();
                assert!(!events.iter().any(|e| matches!(
                    e,
                    Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
                )));
                assert!(
                    matches!(events.last(),Some(Event::Finished{cancelled:false,files,bytes}) if *files==count as u64 && *bytes==total)
                );
                let output = if selected {
                    target.clone()
                } else {
                    target.join("metadata-payload")
                };
                assert_eq!(fs::read_dir(&output).unwrap().count(), count);
                for p in &paths {
                    assert_eq!(
                        fs::read(p).unwrap(),
                        fs::read(output.join(p.file_name().unwrap())).unwrap()
                    );
                }
                times[mode].push(ms);
                fs::remove_dir_all(target).unwrap();
                println!(
                    "COPY_METADATA_AB selected={selected} round={round} mode={mode} applied={applied} ms={ms:.3}"
                );
            }
        }
        for samples in &mut times {
            samples.sort_by(f64::total_cmp);
        }
        println!(
            "COPY_METADATA_MEDIAN selected={selected} legacy={:.3} combined={:.3} samples={times:?}",
            times[0][2], times[1][2]
        );
    }
}

#[test]
fn medium_copy_lookahead_requires_enough_known_eligible_files() {
    let mut entries = Vec::new();
    for n in [0, PARALLEL_COPY_MAX_FILE, PARALLEL_DIRECTORY_MAX_FILE + 1] {
        for _ in 0..PARALLEL_COPY_MIN {
            entries.push(("ordinary".into(), InventoryEntry::File(n)));
        }
    }
    for _ in 0..PARALLEL_COPY_MIN {
        entries.push(("unknown".into(), InventoryEntry::Unknown));
    }
    assert!(!medium_lookahead_candidate(&entries));
    for _ in 1..PARALLEL_COPY_MIN {
        entries.push((
            "medium".into(),
            InventoryEntry::File(PARALLEL_COPY_MAX_FILE + 1),
        ));
    }
    assert!(!medium_lookahead_candidate(&entries));
    entries.push((
        "upper".into(),
        InventoryEntry::File(PARALLEL_DIRECTORY_MAX_FILE),
    ));
    assert!(medium_lookahead_candidate(&entries));
}

#[cfg(windows)]
#[test]
fn medium_copy_stages_keep_limits_conflicts_and_cancel_cleanup() {
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = fixture();
    let _cleanup = Cleanup(root.clone());
    let source = root.join("source");
    let target = root.join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    let maximum = PARALLEL_DIRECTORY_MAX_FILE;
    let mut entries = Vec::new();
    for (i, (name, len, advisory)) in [
        (
            "lower.bin",
            PARALLEL_COPY_MAX_FILE + 1,
            PARALLEL_COPY_MAX_FILE + 1,
        ),
        ("upper.bin", maximum, maximum),
        ("too-large.bin", maximum + 1, maximum + 1),
        ("stale-size.bin", maximum + 1, 2048),
        ("existing.bin", maximum / 2, maximum / 2),
        (".ndr-copy-test.bin", maximum / 2, maximum / 2),
    ]
    .into_iter()
    .enumerate()
    {
        fs::write(source.join(name), vec![i as u8; len as usize]).unwrap();
        entries.push((
            std::ffi::OsString::from(name),
            InventoryEntry::File(advisory),
        ));
    }
    fs::write(target.join("existing.bin"), b"keep original target").unwrap();
    let cancel = AtomicBool::new(false);
    let mut scratch = Vec::new();
    for (i, (name, entry)) in entries.iter().enumerate() {
        let stage = prepare_local_leaf(
            &source,
            &target,
            name,
            *entry,
            maximum,
            CopyStagePolicy::Directory,
            &mut scratch,
            &cancel,
            None,
        );
        assert_eq!(stage.is_some(), i < 2, "{name:?}");
        if let Some(stage) = stage {
            assert_eq!(stage.len, fs::metadata(source.join(name)).unwrap().len());
            assert_eq!(
                fs::read(&stage.stage.path).unwrap(),
                fs::read(source.join(name)).unwrap()
            );
            assert!(!target.join(name).exists());
            assert!(scratch.len() <= PARALLEL_COPY_MAX_FILE as usize);
        }
    }
    assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
    let mut queued = Vec::new();
    for i in 0..32 {
        let name = format!("queue-{i:02}.bin");
        let len = 384 * 1024;
        fs::write(source.join(&name), vec![i as u8; len]).unwrap();
        queued.push((
            std::ffi::OsString::from(name),
            InventoryEntry::File(len as u64),
        ));
    }
    with_copy_pipeline(
        &source,
        &target,
        &queued,
        4,
        maximum,
        CopyStagePolicy::Directory,
        &cancel,
        None,
        |lanes| {
            let ready = lanes[0].recv().unwrap().unwrap();
            assert_eq!(ready.len, 384 * 1024);
            cancel.store(true, Ordering::Relaxed);
            drop(ready);
        },
    );
    assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
    assert_eq!(
        fs::read(target.join("existing.bin")).unwrap(),
        b"keep original target"
    );
    for (i, (name, _)) in queued.iter().enumerate() {
        assert_eq!(
            fs::read(source.join(name)).unwrap(),
            vec![i as u8; 384 * 1024]
        );
    }
    assert_eq!(
        fs::read_dir(&source).unwrap().count(),
        entries.len() + queued.len()
    );
}

#[cfg(windows)]
#[test]
#[ignore = "explicit actual mixed-size copy pipeline A/B"]
fn bounded_medium_file_pipeline_ab_benchmark() {
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            COPY_PREPARE_LIMIT.with(|c| c.set(None));
        }
    }
    let _reset = Reset;
    let root = fixture();
    let _cleanup = Cleanup(root.clone());
    let source = root.join("mixed-payload");
    fs::create_dir(&source).unwrap();
    assert!(fixed_local_copy_path(&source));
    assert_eq!(
        crate::native::folder_size_media(&source),
        crate::native::FolderSizeMedia::Fast,
        "requires fast local fixture volume"
    );
    let count = 320usize;
    let lengths: Vec<usize> = (0..count)
        .map(|i| {
            if i % 16 == 0 {
                1536 * 1024
            } else {
                [2048, 384 * 1024, 768 * 1024, 64 * 1024][i % 4]
            }
        })
        .collect();
    let total: u64 = lengths.iter().map(|&n| n as u64).sum();
    let paths: Vec<_> = lengths
        .iter()
        .enumerate()
        .map(|(i, &n)| {
            let p = source.join(format!("mixed-{i:04}.bin"));
            let mut bytes = vec![(i % 251) as u8; n];
            bytes[..8].copy_from_slice(&(i as u64).to_le_bytes());
            fs::write(&p, bytes).unwrap();
            p
        })
        .collect();
    for selected in [false, true] {
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..5 {
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let limit = if mode == 0 || selected {
                    PARALLEL_COPY_MAX_FILE
                } else {
                    PARALLEL_DIRECTORY_MAX_FILE
                };
                // Compare the previous admission with the production
                // rule, including the cost of classifying both volumes.
                COPY_PREPARE_LIMIT.with(|c| c.set((mode == 0).then_some(PARALLEL_COPY_MAX_FILE)));
                PARALLEL_COPY_PREPARED.with(|c| c.set(0));
                let target = root.join(format!("mixed-{selected}-{round}-{mode}"));
                let sources = if selected {
                    paths.clone()
                } else {
                    vec![source.clone()]
                };
                let (tx, rx) = mpsc::channel();
                let start = Instant::now();
                run_with_options(
                    Operation::Copy {
                        sources,
                        destination: target.clone(),
                        move_files: false,
                    },
                    tx,
                    Arc::new(AtomicBool::new(false)),
                    OperationOptions {
                        use_descriptions: false,
                        incremental_progress: true,
                        ..Default::default()
                    },
                );
                let ms = start.elapsed().as_secs_f64() * 1000.0;
                let staged = PARALLEL_COPY_PREPARED.with(|n| n.get());
                assert_eq!(
                    staged,
                    lengths.iter().filter(|&&n| n as u64 <= limit).count()
                );
                let events: Vec<_> = rx.into_iter().collect();
                assert!(!events.iter().any(|e| matches!(
                    e,
                    Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
                )));
                assert!(
                    matches!(events.last(),Some(Event::Finished{cancelled:false,files,bytes}) if *files==count as u64&&*bytes==total)
                );
                let inv = events
                    .iter()
                    .rev()
                    .find_map(|e| {
                        if let Event::Inventory(i) = e {
                            Some(i)
                        } else {
                            None
                        }
                    })
                    .unwrap();
                assert!(inv.complete());
                assert_eq!((inv.files, inv.bytes), (count as u64, total));
                let output = if selected {
                    target.clone()
                } else {
                    target.join("mixed-payload")
                };
                assert_eq!(fs::read_dir(&output).unwrap().count(), count);
                for p in &paths {
                    assert_eq!(
                        fs::read(p).unwrap(),
                        fs::read(output.join(p.file_name().unwrap())).unwrap()
                    );
                }
                assert_eq!(fs::read_dir(&source).unwrap().count(), count);
                println!(
                    "MEDIUM_COPY_AB selected={selected} round={round} mode={mode} files={count} bytes={total} staged={staged} ms={ms:.3}"
                );
                times[mode].push(ms);
                fs::remove_dir_all(target).unwrap();
            }
        }
        for group in &mut times {
            group.sort_by(f64::total_cmp);
        }
        println!(
            "MEDIUM_COPY_MEDIAN selected={selected} old_ms={:.3} new_ms={:.3}",
            times[0][2], times[1][2]
        );
    }
}

#[test]
fn incremental_inventory_executes_before_full_tree_discovery() {
    let root = fixture();
    let source = root.join("incremental-source");
    let destination = root.join("incremental-destination");
    fs::create_dir_all(source.join("a")).unwrap();
    fs::create_dir_all(source.join("b")).unwrap();
    let count = PROGRESS_SCAN_LIMIT + 7;
    for index in 0..count {
        fs::write(source.join("a").join(format!("{index}.txt")), b"data").unwrap();
    }
    fs::write(source.join("b/last.txt"), b"last").unwrap();
    assert_eq!(
        tree_totals(
            &[source.clone()],
            &destination,
            false,
            false,
            &AtomicBool::new(false)
        ),
        None
    );
    let (tx, rx) = mpsc::channel();
    run_with_options(
        Operation::Copy {
            sources: vec![source.clone()],
            destination: destination.clone(),
            move_files: false,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
        OperationOptions {
            use_descriptions: false,
            incremental_progress: true,
            ..Default::default()
        },
    );
    let events: Vec<_> = rx.into_iter().collect();
    let first = events
        .iter()
        .position(|e| matches!(e, Event::Progress { .. }))
        .unwrap();
    let discovery = events[..first]
        .iter()
        .find_map(|e| match e {
            Event::Inventory(inventory) => Some(*inventory),
            _ => None,
        })
        .unwrap();
    assert!(
        discovery.pending > 0,
        "the first transfer starts before the other branch is scanned"
    );
    let snapshots: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Inventory(i) => Some(*i),
            _ => None,
        })
        .collect();
    assert!(
        snapshots.windows(2).all(|pair| pair[0] != pair[1]),
        "duplicate inventory events"
    );
    let final_inventory = events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::Inventory(inventory) => Some(*inventory),
            _ => None,
        })
        .unwrap();
    assert!(final_inventory.complete());
    assert_eq!(
        (final_inventory.files, final_inventory.bytes),
        ((count + 1) as u64, (count + 1) as u64 * 4)
    );
    assert!(
        matches!(events.last(), Some(Event::Finished { cancelled: false, files, bytes }) if *files == (count + 1) as u64 && *bytes == (count + 1) as u64 * 4)
    );
    assert_eq!(
        fs::read_dir(destination.join("incremental-source/a"))
            .unwrap()
            .count(),
        count
    );
    assert_eq!(
        fs::read(destination.join("incremental-source/b/last.txt")).unwrap(),
        b"last"
    );
    assert_eq!(fs::read(source.join("a/0.txt")).unwrap(), b"data");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn incremental_atomic_move_resolves_roots_without_walking_their_contents() {
    let root = fixture();
    let source = root.join("source");
    fs::create_dir_all(source.join("nested")).unwrap();
    fs::write(source.join("nested/keep.txt"), b"payload").unwrap();
    let destination = root.join("dest");
    let (tx, rx) = mpsc::channel();
    run_with_options(
        Operation::Copy {
            sources: vec![source.clone()],
            destination: destination.clone(),
            move_files: true,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
        OperationOptions {
            incremental_progress: true,
            ..Default::default()
        },
    );
    let events: Vec<_> = rx.into_iter().collect();
    let last = events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::Inventory(i) => Some(*i),
            _ => None,
        })
        .unwrap();
    assert!(last.complete());
    assert_eq!((last.files, last.bytes, last.expanded), (1, 0, 0));
    assert!(!source.exists());
    assert_eq!(
        fs::read(destination.join("source/nested/keep.txt")).unwrap(),
        b"payload"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn incremental_delete_inventory_keeps_skipped_subtrees_and_counts_only_removals() {
    let root = fixture();
    let source = root.join("delete");
    fs::create_dir_all(source.join("remove")).unwrap();
    fs::create_dir_all(source.join("keep")).unwrap();
    fs::write(source.join("remove/a.txt"), b"a").unwrap();
    fs::write(source.join("remove/b.txt"), b"b").unwrap();
    fs::write(source.join("keep/untouched.txt"), b"untouched").unwrap();
    // A second selected, skipped root keeps the frontier open until
    // the first root finishes, independent of enumeration order.
    let keep_root = root.join("keep-root");
    fs::create_dir(&keep_root).unwrap();
    fs::write(keep_root.join("untouched.txt"), b"separate").unwrap();
    let (tx, rx) = mpsc::channel();
    run_with_options(
        Operation::DeleteSkipping {
            sources: vec![source.clone(), keep_root.clone()],
            skipped: vec![source.join("keep"), keep_root.clone()],
        },
        tx,
        Arc::new(AtomicBool::new(false)),
        OperationOptions {
            incremental_progress: true,
            use_descriptions: false,
            ..Default::default()
        },
    );
    let events: Vec<_> = rx.into_iter().collect();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Inventory(i) if i.pending > 0))
    );
    assert!(!events.iter().any(|e| matches!(e, Event::Totals { .. })));
    let last = events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::Inventory(i) => Some(*i),
            _ => None,
        })
        .unwrap();
    assert!(last.complete(), "{last:?}");
    assert_eq!(last.files, 3);
    assert!(matches!(
        events.last(),
        Some(Event::Finished {
            cancelled: false,
            files: 3,
            ..
        })
    ));
    assert!(!source.join("remove").exists());
    assert_eq!(
        fs::read(source.join("keep/untouched.txt")).unwrap(),
        b"untouched"
    );
    assert_eq!(
        fs::read(keep_root.join("untouched.txt")).unwrap(),
        b"separate"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn same_volume_merge_moves_unconflicted_files_without_copying_them() {
    let root = fixture();
    fs::create_dir_all(root.join("in/a")).unwrap();
    fs::create_dir_all(root.join("out/a")).unwrap();
    fs::write(root.join("in/a/item.txt"), b"original").unwrap();
    fs::hard_link(root.join("in/a/item.txt"), root.join("alias.txt")).unwrap();
    let events = copy(&root, true, false, ConflictChoice::Overwrite);
    assert!(matches!(
        events.last(),
        Some(Event::Finished {
            cancelled: false,
            files: 1,
            bytes: 8
        })
    ));
    assert!(!root.join("in/a").exists());
    fs::write(root.join("out/a/item.txt"), b"rewritten").unwrap();
    assert_eq!(fs::read(root.join("alias.txt")).unwrap(), b"rewritten");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn apply_to_all_skips_remaining_conflicts_in_one_worker_batch() {
    let root = fixture();
    let source = root.join("source");
    let destination = root.join("destination");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&destination).unwrap();
    let sources: Vec<_> = (0..24)
        .map(|index| {
            let name = format!("{index}.txt");
            let path = source.join(&name);
            fs::write(&path, b"source").unwrap();
            fs::write(destination.join(name), b"destination").unwrap();
            path
        })
        .collect();
    let (sender, receiver) = mpsc::channel();
    let policy = Arc::new(Mutex::new(None));
    let options = OperationOptions {
        copy_conflict_policy: Some(Arc::clone(&policy)),
        ..Default::default()
    };
    let dest = destination.clone();
    let worker = thread::spawn(move || {
        run_with_options(
            Operation::Copy {
                sources,
                destination: dest,
                move_files: true,
            },
            sender,
            Arc::new(AtomicBool::new(false)),
            options,
        )
    });
    let mut conflicts = 0;
    let mut counts = Vec::new();
    for event in receiver {
        match event {
            Event::Conflict { reply, .. } => {
                conflicts += 1;
                *policy.lock().unwrap() = Some(ConflictChoice::Skip);
                reply.send(ConflictChoice::Skip).unwrap();
            }
            Event::SkippedCount { count } => counts.push(count),
            Event::Error { message, .. } | Event::Fatal(message) => panic!("{message}"),
            _ => {}
        }
    }
    worker.join().unwrap();
    assert_eq!(conflicts, 1);
    assert_eq!(counts, [24]);
    assert_eq!(fs::read_dir(&source).unwrap().count(), 24);
    assert_eq!(
        fs::read(destination.join("23.txt")).unwrap(),
        b"destination"
    );
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn unique_path_skips_names_left_by_an_earlier_process_with_the_same_pid() {
    let p = fixture();
    let first = unique_path(&p, "probe");
    let id: u64 = first
        .file_name()
        .unwrap()
        .to_string_lossy()
        .rsplit('-')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    // Next-number names left by an earlier process with the same PID.
    let left: Vec<PathBuf> = (1..=3)
        .map(|n| p.join(format!(".ndr-probe-{}-{}", std::process::id(), id + n)))
        .collect();
    for path in &left {
        fs::create_dir(path).unwrap();
    }
    let next = unique_path(&p, "probe");
    assert!(!next.exists(), "{}", next.display());
    assert!(!left.contains(&next));
    fs::create_dir(&next).unwrap();
    fs::remove_dir_all(&p).unwrap();
}
pub(super) fn copy(p: &Path, moving: bool, cancel: bool, choice: ConflictChoice) -> Vec<Event> {
    let (tx, rx) = mpsc::channel();
    let s = p.join("in/a");
    let d = p.join("out");
    let flag = Arc::new(AtomicBool::new(cancel));
    let h = thread::spawn(move || {
        run(
            Operation::Copy {
                sources: vec![s],
                destination: d,
                move_files: moving,
            },
            tx,
            flag,
        )
    });
    let mut all = Vec::new();
    for e in rx {
        if let Event::Conflict { reply, .. } = &e {
            reply.send(choice).unwrap();
        }
        all.push(e);
    }
    h.join().unwrap();
    all
}
#[test]
fn cancelled_resume_restores_the_existing_part() {
    let p = fixture();
    fs::create_dir(p.join("in")).unwrap();
    fs::create_dir(p.join("out")).unwrap();
    let data: Vec<u8> = (0..48u32 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    fs::write(p.join("in/a"), &data).unwrap();
    let existing = 1024 * 1024;
    fs::write(p.join("out/a"), &data[..existing]).unwrap();
    let mut permissions = fs::metadata(p.join("out/a")).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(p.join("out/a"), permissions).unwrap();
    let (tx, rx) = mpsc::channel();
    let flag = Arc::new(AtomicBool::new(false));
    let (s, d, worker_flag) = (p.join("in/a"), p.join("out"), flag.clone());
    let h = thread::spawn(move || {
        run(
            Operation::Copy {
                sources: vec![s],
                destination: d,
                move_files: false,
            },
            tx,
            worker_flag,
        )
    });
    let mut resumed = false;
    for e in rx {
        match e {
            Event::Conflict { reply, .. } => {
                reply.send(ConflictChoice::Resume).unwrap();
                resumed = true;
            }
            // Cancel after the first resumed chunk.
            Event::Progress { bytes, .. } if resumed && bytes > 0 => {
                flag.store(true, Ordering::SeqCst)
            }
            _ => {}
        }
    }
    h.join().unwrap();
    assert!(resumed);
    assert_eq!(
        fs::metadata(p.join("out/a")).unwrap().len(),
        existing as u64,
        "the partly appended bytes are cut off again"
    );
    assert_eq!(fs::read(p.join("out/a")).unwrap(), &data[..existing]);
    assert!(
        fs::metadata(p.join("out/a"))
            .unwrap()
            .permissions()
            .readonly()
    );
    clear_read_only(&p.join("out/a"), &fs::metadata(p.join("out/a")).unwrap());
    fs::remove_dir_all(p).unwrap();
}
pub(super) fn prepared() -> PathBuf {
    let p = fixture();
    fs::create_dir(p.join("in")).unwrap();
    fs::create_dir(p.join("out")).unwrap();
    fs::write(p.join("in/a"), b"new").unwrap();
    fs::write(p.join("out/a"), b"old").unwrap();
    p
}
#[test]
fn overwrite_requires_reply_and_replaces_only_on_success() {
    let p = prepared();
    let events = copy(&p, false, false, ConflictChoice::Overwrite);
    assert!(events.iter().any(|e| matches!(e, Event::Conflict { .. })));
    assert_eq!(fs::read(p.join("out/a")).unwrap(), b"new");
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn cancellation_preserves_existing_destination() {
    let p = prepared();
    let events = copy(&p, true, true, ConflictChoice::Overwrite);
    assert_eq!(fs::read(p.join("out/a")).unwrap(), b"old");
    assert!(p.join("in/a").exists());
    assert!(events.iter().any(|e| matches!(
        e,
        Event::Finished {
            cancelled: true,
            ..
        }
    )));
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn batch97_locked_destination_preserves_source_and_destination_on_failed_copy_or_move() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    for moving in [false, true] {
        let p = prepared();
        let target = p.join("out/a");
        // Real Windows sharing violation: a reader prevents replacement
        // or deletion but still allows us to verify the existing bytes.
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&target)
            .unwrap();
        let events = copy(&p, moving, false, ConflictChoice::Overwrite);
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_)
            )),
            "{events:?}"
        );
        assert_eq!(fs::read(p.join("in/a")).unwrap(), b"new");
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(
            fs::read_dir(p.join("out")).unwrap().count(),
            1,
            "no abandoned staging file"
        );
        drop(locked);
        copy(&p, moving, false, ConflictChoice::Overwrite);
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(p.join("in/a").exists(), !moving);
        fs::remove_dir_all(p).unwrap();
    }
}

#[test]
fn move_only_removes_successful_source() {
    let p = prepared();
    copy(&p, true, false, ConflictChoice::Skip);
    assert!(p.join("in/a").exists());
    copy(&p, true, false, ConflictChoice::Overwrite);
    assert!(!p.join("in/a").exists());
    assert_eq!(fs::read(p.join("out/a")).unwrap(), b"new");
    fs::remove_dir_all(p).unwrap();
}
#[cfg(windows)]
#[test]
fn junction_is_never_followed() {
    let p = fixture();
    fs::create_dir(p.join("outside")).unwrap();
    fs::write(p.join("outside/secret"), b"safe").unwrap();
    let result = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(p.join("link"))
        .arg(p.join("outside"))
        .output()
        .unwrap();
    assert!(result.status.success(), "junction fixture failed");
    let (tx, rx) = mpsc::channel();
    run(
        Operation::Delete {
            sources: vec![p.join("link")],
            recycle: false,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
    );
    let events: Vec<_> = rx.into_iter().collect();
    // C# DeleteFilteredPath: the junction itself is removed, its target is never traversed.
    assert!(
        !events.iter().any(|e| matches!(e, Event::Error { .. })),
        "{events:?}"
    );
    assert!(fs::symlink_metadata(p.join("link")).is_err());
    assert_eq!(fs::read(p.join("outside/secret")).unwrap(), b"safe");
    fs::remove_dir_all(p).unwrap();
}

#[cfg(windows)]
#[test]
fn optimized_path_preflight_rejects_junction_ancestors_and_keeps_outside_data() {
    let root = fixture();
    let outside = root.join("outside");
    let source = root.join("input");
    fs::create_dir_all(outside.join("nested")).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(outside.join("nested/secret.txt"), b"untouched").unwrap();
    fs::write(source.join("a.txt"), b"source data").unwrap();
    let link = root.join("junction");
    let result = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(&link)
        .arg(&outside)
        .output()
        .unwrap();
    assert!(result.status.success(), "junction fixture failed");

    // Reject a reparse point at the leaf and in an ancestor, including
    // when the destination file or one of its descendants is missing.
    for path in [
        link.clone(),
        link.join("nested/secret.txt"),
        link.join("nested/not-created/child.txt"),
    ] {
        let error = ensure_plain_path(&path).unwrap_err();
        assert!(error.contains("Reparse point"), "{path:?}: {error}");
    }
    let direct = plain_metadata(&outside.join("nested/secret.txt"))
        .unwrap()
        .unwrap();
    assert_eq!(direct.len(), 9);
    assert!(
        plain_metadata(&outside.join("missing/child.txt"))
            .unwrap()
            .is_none()
    );

    let events = run_events(Operation::Copy {
        sources: vec![source.join("a.txt")],
        destination: link.join("nested"),
        move_files: false,
    });
    assert!(
        events.iter().any(
            |event| matches!(event, Event::Fatal(message) if message.contains("Reparse point"))
        ),
        "{events:?}"
    );
    assert!(!outside.join("nested/a.txt").exists());
    assert_eq!(
        fs::read(outside.join("nested/secret.txt")).unwrap(),
        b"untouched"
    );
    assert_eq!(fs::read(source.join("a.txt")).unwrap(), b"source data");
    fs::remove_dir(link).unwrap();
    fs::remove_dir_all(root).unwrap();
}

fn run_events(operation: Operation) -> Vec<Event> {
    let (tx, rx) = mpsc::channel();
    run(operation, tx, Arc::new(AtomicBool::new(false)));
    rx.into_iter().collect()
}
#[cfg(windows)]
#[test]
fn batch5882_comment_cleanup_is_not_a_delete_failure() {
    let root = fixture();
    let dir = root.join("descript.dat");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("keep"), b"must not change").unwrap();
    let file = root.join("owned.txt");
    fs::write(&file, b"owned").unwrap();
    let events = run_events(Operation::Delete {
        sources: vec![file.clone()],
        recycle: false,
    });
    assert!(!file.exists());
    assert_eq!(fs::read(dir.join("keep")).unwrap(), b"must not change");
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
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn permanent_delete_partial_failure_preserves_parent_description_and_successful_cleanup() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    let root = fixture();
    let folder = root.join("tree");
    fs::create_dir(&folder).unwrap();
    let locked_path = folder.join("locked.bin");
    fs::write(&locked_path, b"preserved").unwrap();
    fs::write(folder.join("other.bin"), b"remove").unwrap();
    let sibling = root.join("sibling.txt");
    fs::write(&sibling, b"remove this too").unwrap();
    compat::set_description(&root, "tree", "folder note", true).unwrap();
    compat::set_description(&root, "sibling.txt", "file note", true).unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&locked_path)
        .unwrap();
    let events = run_events(Operation::Delete {
        sources: vec![folder.clone(), sibling.clone()],
        recycle: false,
    });
    assert!(
        events.iter().any(|e| matches!(
            e,
            Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_)
        )),
        "{events:?}"
    );
    assert!(folder.is_dir());
    assert_eq!(fs::read(&locked_path).unwrap(), b"preserved");
    assert!(!sibling.exists());
    let notes = compat::read_descriptions(&root, true).unwrap();
    assert_eq!(notes.get("tree").map(String::as_str), Some("folder note"));
    assert!(!notes.contains_key("sibling.txt"));
    drop(lock);
    let retry = run_events(Operation::Delete {
        sources: vec![folder.clone()],
        recycle: false,
    });
    assert!(
        !retry.iter().any(|e| matches!(
            e,
            Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_)
        )),
        "{retry:?}"
    );
    assert!(!folder.exists());
    assert!(
        !compat::read_descriptions(&root, true)
            .unwrap()
            .contains_key("tree")
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn batched_delete_flushes_successes_when_interactive_failure_cancels() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    let root = fixture();
    let gone = root.join("gone.txt");
    let locked = root.join("locked.txt");
    let later = root.join("later.txt");
    for p in [&gone, &locked, &later] {
        fs::write(p, b"content").unwrap();
        compat::set_description(
            &root,
            p.file_name().unwrap().to_str().unwrap(),
            "note",
            false,
        )
        .unwrap();
    }
    let hold = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&locked)
        .unwrap();
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    let sources = vec![gone.clone(), locked.clone(), later.clone()];
    let worker = thread::spawn(move || {
        run_with_options(
            Operation::Delete {
                sources,
                recycle: false,
            },
            tx,
            c,
            OperationOptions {
                interactive_errors: true,
                ..Default::default()
            },
        )
    });
    let mut finished = false;
    for event in rx {
        match event {
            Event::Failure { reply, .. } => {
                let notes = compat::read_descriptions(&root, false).unwrap();
                assert!(
                    !notes.contains_key("gone.txt"),
                    "prior success flushed before asking"
                );
                reply.send(false).unwrap();
            }
            Event::Finished { cancelled, .. } => {
                assert!(cancelled);
                finished = true;
            }
            _ => {}
        }
    }
    worker.join().unwrap();
    assert!(finished);
    assert!(!gone.exists());
    assert_eq!(fs::read(&locked).unwrap(), b"content");
    assert_eq!(fs::read(&later).unwrap(), b"content");
    let notes = compat::read_descriptions(&root, false).unwrap();
    assert!(!notes.contains_key("gone.txt"));
    assert_eq!(notes.get("locked.txt").map(String::as_str), Some("note"));
    assert_eq!(notes.get("later.txt").map(String::as_str), Some("note"));
    drop(hold);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn batched_delete_crosses_boundaries_without_recreating_metadata_file() {
    let root = fixture();
    let first = root.join("first");
    let second = root.join("second");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    let mut sources = Vec::new();
    for dir in [&first, &second] {
        let mut text = String::from("keep.txt=keep\r\n");
        fs::write(dir.join("keep.txt"), b"preserve").unwrap();
        for i in 0..DELETE_DESCRIPTION_BATCH_LIMIT + 5 {
            let name = format!("gone-{i:04}.txt");
            let p = dir.join(&name);
            fs::write(&p, b"delete").unwrap();
            sources.push(p);
            text.push_str(&format!("{name}=remove\r\n"));
        }
        let mut bytes = vec![255, 254];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        fs::write(dir.join("descript.dat"), bytes).unwrap();
    }
    sources.push(second.join("descript.dat"));
    let events = run_events(Operation::Delete {
        sources: sources.clone(),
        recycle: false,
    });
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Event::Error { .. } | Event::Failure { .. } | Event::Fatal(_)
        )),
        "{events:?}"
    );
    assert!(sources.iter().all(|p| !p.exists()));
    let notes = compat::read_descriptions(&first, false).unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes.get("keep.txt").map(String::as_str), Some("keep"));
    assert!(!second.join("descript.dat").exists());
    assert_eq!(fs::read(first.join("keep.txt")).unwrap(), b"preserve");
    assert_eq!(fs::read(second.join("keep.txt")).unwrap(), b"preserve");
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "owned fixture: compare indexed and legacy protected deletion"]
fn protected_delete_index_real_ab_benchmark() {
    let root = fixture();
    let mut times = [Vec::new(), Vec::new()];
    // Alternate execution order to reduce warm filesystem bias.
    for round in 0..3 {
        for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            let dir = root.join(format!("round-{round}-mode-{mode}"));
            fs::create_dir(&dir).unwrap();
            let mut skipped = Vec::new();
            for i in 0..120 {
                let keep = dir.join(format!("keep-{i:03}"));
                fs::create_dir(&keep).unwrap();
                fs::write(keep.join("protected.bin"), b"keep").unwrap();
                skipped.push(keep);
            }
            for i in 0..240 {
                fs::write(dir.join(format!("remove-{i:03}.bin")), b"delete").unwrap();
            }
            let (events, rx) = mpsc::channel();
            let mut job = Job {
                events,
                cancel: Arc::new(AtomicBool::new(false)),
                files: 0,
                bytes: 0,
                descriptions: Default::default(),
                transfers: vec![],
                #[cfg(windows)]
                deleted_descriptions: None,
                options: OperationOptions {
                    use_descriptions: false,
                    ..Default::default()
                },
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
            let mut index = DeleteSkipRoots::new(&skipped);
            index.force_linear = mode == 0;
            assert_eq!(
                job.delete_filtered(&dir, &index, 0, false).unwrap(),
                Disposition::Skipped
            );
            let ms = start.elapsed().as_secs_f64() * 1000.;
            assert_eq!((job.files, job.bytes), (240, 1440));
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 120);
            assert!(
                rx.try_iter()
                    .all(|e| !matches!(e, Event::Error { .. } | Event::Fatal(_)))
            );
            for keep in &skipped {
                assert_eq!(fs::read(keep.join("protected.bin")).unwrap(), b"keep");
            }
            println!(
                "DELETE_SKIP_AB round={round} mode={mode} ms={ms:.3} removed=240 protected=120"
            );
            times[mode].push(ms);
            fs::remove_dir_all(dir).unwrap();
        }
    }
    for list in &mut times {
        list.sort_by(f64::total_cmp);
    }
    println!(
        "DELETE_SKIP_MEDIAN legacy_ms={:.3} indexed_ms={:.3}",
        times[0][1], times[1][1]
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn permanent_delete_skips_kept_items_and_clears_read_only() {
    let p = fixture();
    fs::create_dir_all(p.join("tree/keep")).unwrap();
    fs::write(p.join("tree/keep/protected.txt"), b"keep").unwrap();
    fs::write(p.join("tree/gone.txt"), b"gone").unwrap();
    fs::write(p.join("readonly.txt"), b"ro").unwrap();
    let mut permissions = fs::metadata(p.join("readonly.txt")).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(p.join("readonly.txt"), permissions).unwrap();
    let protected = find_protected_delete_items(&[p.join("tree"), p.join("readonly.txt")]);
    assert_eq!(protected.len(), 1);
    assert!(protected[0].0.ends_with("readonly.txt") && protected[0].1 & 1 == 1);
    let events = run_events(Operation::DeleteSkipping {
        sources: vec![p.join("tree"), p.join("readonly.txt")],
        skipped: vec![p.join("tree/keep/protected.txt")],
    });
    assert!(
        !events.iter().any(|e| matches!(e, Event::Error { .. })),
        "{events:?}"
    );
    assert!(
        p.join("tree/keep/protected.txt").exists(),
        "skipped item kept"
    );
    assert!(
        p.join("tree").exists() && !p.join("tree/gone.txt").exists(),
        "parents of skipped items stay, the rest goes"
    );
    assert!(
        !p.join("readonly.txt").exists(),
        "read-only cleared before delete"
    );
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn large_delete_starts_with_no_partial_total_and_preserves_skips() {
    let root = fixture();
    let tree = root.join("tree");
    let kept = tree.join("keep");
    fs::create_dir(&tree).unwrap();
    fs::write(&kept, b"keep").unwrap();
    for i in 0..PROGRESS_SCAN_LIMIT + 7 {
        fs::write(tree.join(format!("file_{i:05}")), b"delete").unwrap();
    }
    let events = run_events(Operation::DeleteSkipping {
        sources: vec![tree.clone()],
        skipped: vec![kept.clone()],
    });
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Totals { .. })),
        "do not show a partial estimate as the total"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Error { .. } | Event::Fatal(_)))
    );
    assert!(
        matches!(events.last(), Some(Event::Finished { cancelled: false, files, bytes })
            if *files == (PROGRESS_SCAN_LIMIT + 7) as u64 && *bytes == 6 * *files)
    );
    assert_eq!(fs::read(&kept).unwrap(), b"keep");
    assert_eq!(fs::read_dir(tree).unwrap().count(), 1);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shred_overwrites_and_removes_files_and_folders() {
    let p = fixture();
    fs::create_dir_all(p.join("folder/sub")).unwrap();
    fs::write(p.join("folder/sub/a.bin"), vec![7u8; 3 * 1024 * 1024 + 5]).unwrap();
    fs::write(p.join("b.txt"), b"secret").unwrap();
    let sources = vec![p.join("folder"), p.join("b.txt"), p.join("missing")];
    let total = 3 * 1024 * 1024 + 5 + 6;
    let cancel = AtomicBool::new(false);
    assert_eq!(
        delete_totals_before(
            &sources,
            &[],
            false,
            &cancel,
            Instant::now() + Duration::from_secs(30)
        ),
        Some((2, total))
    );
    assert_eq!(
        delete_totals_before(&sources, &[], false, &cancel, Instant::now()),
        None,
        "expired scan must not advertise partial totals"
    );
    let cancelled = AtomicBool::new(true);
    assert_eq!(
        delete_totals_before(
            &sources,
            &[],
            false,
            &cancelled,
            Instant::now() + Duration::from_secs(30)
        ),
        None
    );
    let events = run_events(Operation::Shred { sources });
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
        )),
        "{events:?}"
    );
    assert!(!p.join("folder").exists() && !p.join("b.txt").exists());
    assert!(
        fs::read_dir(&p).unwrap().next().is_none(),
        "no temporary shred names remain"
    );
    // Original GetFileListToWork mode 2 + flag 0x8: the total is the file bytes; FUN_00415128 reports bytes per 0xffff block.
    assert_optional_preflight_totals(&events, 2, total);
    let mut prior = (0u64, 0u64);
    let mut byte_steps = 0u64;
    for event in &events {
        if let Event::Progress { bytes, files, .. } = event {
            assert!(*bytes >= prior.0 && *bytes <= total && *files >= prior.1 && *files <= 2);
            assert!(
                *bytes - prior.0 <= 0xffff,
                "each overwrite block reports its own progress"
            );
            prior = (*bytes, *files);
            byte_steps += 1;
        }
    }
    assert!(
        byte_steps >= (3 * 1024 * 1024) / 0xffff,
        "progress per block: {byte_steps}"
    );
    assert_eq!(prior, (total, 2));
    assert!(
        matches!(events.last(), Some(Event::Finished { cancelled: false, bytes, files: 2 }) if *bytes == total)
    );
    fs::remove_dir_all(p).unwrap();
}
