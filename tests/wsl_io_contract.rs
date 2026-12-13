//! Opt-in contract for real WSL <-> Windows transfers. It operates only in
//! a freshly allocated fixture with an explicit ownership marker.
#[cfg(windows)]
#[test]
#[ignore = "requires NDR_WSL_IO_FIXTURE, an NDR-owned Ubuntu WSL test directory"]
fn wsl_checksum_attribute_and_shred_contract() {
    use ndr::{
        fsops::{self, Event, Operation},
        tools::{self, AttributeChanges},
    };
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::{Arc, atomic::AtomicBool, mpsc},
        time::{Duration, SystemTime, UNIX_EPOCH},
    };
    let root = PathBuf::from(std::env::var_os("NDR_WSL_IO_FIXTURE").expect("fixture"));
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
    let owned = root.join(format!(
        "tools-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&owned).unwrap();
    struct Owned(PathBuf);
    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _owned = Owned(owned.clone());
    // Recreate the same path repeatedly: this exercises redirector name
    // caches and the transition from a shared inode to a sole link.
    for round in 0..16 {
        let file = owned.join("data.txt");
        fs::write(&file, b"abc").unwrap();
        assert_eq!(
            tools::checksums(&file, &AtomicBool::new(false))
                .unwrap()
                .crc32,
            "352441C2"
        );
        let when = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        let errors = tools::change_attributes_and_time(
            &[file.clone()],
            &AttributeChanges {
                modified: Some(when),
                ..Default::default()
            },
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), when);
        let run = |path: PathBuf| {
            let (tx, rx) = mpsc::channel();
            fsops::run(
                Operation::Shred {
                    sources: vec![path],
                },
                tx,
                Arc::new(AtomicBool::new(false)),
            );
            rx.into_iter().collect::<Vec<_>>()
        };
        let alias = owned.join("alias.txt");
        // The WSL redirector does not implement CreateHardLinkW. Create
        // the link inside the owned Linux directory, as the transfer test does.
        let linux = format!(
            "/tmp/{}/{}",
            root.file_name().unwrap().to_str().unwrap(),
            owned.file_name().unwrap().to_str().unwrap()
        );
        assert!(
            std::process::Command::new("wsl")
                .args([
                    "-d",
                    "Ubuntu",
                    "--",
                    "ln",
                    "--",
                    &format!("{linux}/data.txt"),
                    &format!("{linux}/alias.txt")
                ])
                .status()
                .unwrap()
                .success()
        );
        let events = run(file.clone());
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Error { .. } | Event::Fatal(_))),
            "shared link round {round}: {events:?}"
        );
        assert_eq!(fs::read(&file).unwrap(), b"abc");
        assert_eq!(fs::read(&alias).unwrap(), b"abc");
        fs::remove_file(alias).unwrap();
        let events = run(file.clone());
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::Error { .. } | Event::Fatal(_))),
            "single link round {round}: {events:?}"
        );
        assert!(!file.exists());
        assert_eq!(fs::read_dir(&owned).unwrap().count(), 0);
    }
    println!("WSL_TOOLS_PASS checksum timestamp shared_link_refusal single_link_shred rounds=16");
}

#[cfg(windows)]
#[test]
#[ignore = "requires NDR_WSL_IO_FIXTURE, an NDR-owned Ubuntu WSL test directory"]
fn wsl_cross_boundary_file_contract() {
    use ndr::fsops::{self, Event, Operation};
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::{Arc, atomic::AtomicBool, mpsc},
        time::{Instant, SystemTime, UNIX_EPOCH},
    };
    let root = PathBuf::from(std::env::var_os("NDR_WSL_IO_FIXTURE").expect("fixture"));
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
    let id = format!(
        "ndr-cross-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let windows = std::env::temp_dir().join(&id);
    let linux = root.join(&id);
    fs::create_dir(&windows).unwrap();
    fs::create_dir(&linux).unwrap();
    let mib = std::env::var("NDR_WSL_QA_TRANSFER_MIB")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1)
        .clamp(1, 128);
    let data = (0..mib * 1_048_576u32)
        .map(|x| (x.wrapping_mul(17) % 251) as u8)
        .collect::<Vec<_>>();
    for (label, source_dir, target_dir, moving) in [
        ("wsl-to-windows-copy", &linux, &windows, false),
        ("windows-to-wsl-copy", &windows, &linux, false),
        ("wsl-to-windows-move", &linux, &windows, true),
        ("windows-to-wsl-move", &windows, &linux, true),
    ] {
        let source = source_dir.join(format!("{label}.bin"));
        let target = target_dir.join(source.file_name().unwrap());
        assert!(!source.exists() && !target.exists());
        fs::write(&source, &data).unwrap();
        let (tx, rx) = mpsc::channel();
        let start = Instant::now();
        fsops::run(
            Operation::Copy {
                sources: vec![source.clone()],
                destination: target_dir.clone(),
                move_files: moving,
            },
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        let events = rx.try_iter().collect::<Vec<_>>();
        assert!(
            events.iter().any(
                |e| matches!(e,Event::Totals{files:Some(1),bytes:Some(n)} if *n==data.len() as u64)
            ),
            "missing flat WSL progress total: {events:?}"
        );
        let failed = events.iter().any(|e| {
            matches!(
                e,
                Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
            )
        });
        assert_eq!(
            fs::read(&target).unwrap(),
            data,
            "destination bytes {label}: {events:?}"
        );
        if moving && failed {
            // A filesystem that does not implement delete-by-handle must
            // keep the source. Never weaken this invariant for speed.
            assert_eq!(
                fs::read(&source).unwrap(),
                data,
                "unsafe failed move {label}: {events:?}"
            );
        } else if moving {
            assert!(!source.exists(), "move did not remove source: {events:?}");
        } else {
            assert!(!failed, "copy failed: {events:?}");
            assert_eq!(fs::read(&source).unwrap(), data);
        }
        println!(
            "CROSS {label} ms={:.3} success={} source_present={} bytes={}",
            start.elapsed().as_secs_f64() * 1000.0,
            !failed,
            source.exists(),
            data.len()
        );
        if failed {
            println!("CROSS_DETAIL {events:?}");
        }
    }
    // Keep Linux evidence for the handoff; remove only our generated Windows fixture.
    fs::remove_dir_all(windows).unwrap();
}

#[cfg(windows)]
#[test]
#[ignore = "requires NDR_WSL_IO_FIXTURE, an NDR-owned Ubuntu WSL test directory"]
fn wsl_alias_and_nested_move_contract() {
    use ndr::fsops::{self, Event, Operation};
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::{Arc, atomic::AtomicBool, mpsc},
        time::{SystemTime, UNIX_EPOCH},
    };
    let root = PathBuf::from(std::env::var_os("NDR_WSL_IO_FIXTURE").expect("fixture"));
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
    let name = format!(
        "alias-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let alias = PathBuf::from(r"\\wsl$\Ubuntu\tmp")
        .join(root.file_name().unwrap())
        .join(&name);
    let extended = PathBuf::from(r"\\?\UNC\wsl.localhost\Ubuntu\tmp")
        .join(root.file_name().unwrap())
        .join(&name);
    let base = root.join(&name);
    let windows = std::env::temp_dir().join(format!("ndr-wsl-{name}"));
    fs::create_dir(&base).unwrap();
    fs::create_dir(&windows).unwrap();
    struct Owned(PathBuf);
    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _owned = Owned(windows.clone());
    let run = |op| {
        let (tx, rx) = mpsc::channel();
        fsops::run(op, tx, Arc::new(AtomicBool::new(false)));
        rx.try_iter().collect::<Vec<_>>()
    };
    let failed = |events: &[Event]| {
        events.iter().any(|e| {
            matches!(
                e,
                Event::Fatal(_) | Event::Error { .. } | Event::Failure { .. }
            )
        })
    };
    let source = base.join("source");
    fs::create_dir_all(source.join("nested")).unwrap();
    fs::create_dir(source.join("empty")).unwrap();
    let payload: Vec<u8> = (0..2 * 1024 * 1024u32)
        .map(|i| (i.wrapping_mul(17) % 251) as u8)
        .collect();
    fs::write(source.join("nested/data.bin"), &payload).unwrap();
    fs::write(source.join("zero.bin"), b"").unwrap();
    for other in [&alias, &extended] {
        assert_eq!(
            fs::read(other.join("source/nested/data.bin")).unwrap(),
            payload
        );
        let destination = other.join("source/no-create");
        let events = run(Operation::Copy {
            sources: vec![source.clone()],
            destination,
            move_files: false,
        });
        assert!(failed(&events), "{events:?}");
        assert!(!source.join("no-create").exists());
        let events = run(Operation::Copy {
            sources: vec![source.join("zero.bin")],
            destination: other.join("source"),
            move_files: true,
        });
        assert!(!failed(&events), "{events:?}");
        assert!(source.join("zero.bin").is_file());
    }
    let events = run(Operation::Copy {
        sources: vec![source.clone()],
        destination: windows.clone(),
        move_files: true,
    });
    assert!(!failed(&events), "{events:?}");
    assert!(!source.exists());
    assert_eq!(
        fs::read(windows.join("source/nested/data.bin")).unwrap(),
        payload
    );
    assert!(windows.join("source/empty").is_dir());
    assert_eq!(
        fs::metadata(windows.join("source/zero.bin")).unwrap().len(),
        0
    );
    let events = run(Operation::Copy {
        sources: vec![windows.join("source")],
        destination: base.clone(),
        move_files: true,
    });
    assert!(!failed(&events), "{events:?}");
    assert!(!windows.join("source").exists());
    assert_eq!(fs::read(source.join("nested/data.bin")).unwrap(), payload);
    let events = run(Operation::DeleteSkipping {
        sources: vec![source.clone()],
        skipped: vec![extended.join("source/nested")],
    });
    assert!(!failed(&events), "{events:?}");
    assert_eq!(fs::read(source.join("nested/data.bin")).unwrap(), payload);
    assert!(!source.join("zero.bin").exists());
    assert!(!source.join("empty").exists());
    println!("WSL_ALIAS_NESTED_MOVE_PASS exact_payload aliases recursive_refusal protected_delete");

    // Replacing an existing folder exercises the separate stage/commit
    // engine, not the fresh same-volume rename or ordinary merge path.
    fs::create_dir_all(source.join("empty")).unwrap();
    fs::write(source.join("zero.bin"), b"").unwrap();
    fs::write(source.join("descript.dat"), b"orphan raw comment\r\n").unwrap();
    for (source_dir, destination) in [(&base, &windows), (&windows, &base)] {
        let from = source_dir.join("source");
        let target = destination.join("source");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("old.bin"), b"old destination").unwrap();
        let destination = destination.clone();
        let moving_source = from.clone();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            fsops::run(
                Operation::Copy {
                    sources: vec![moving_source],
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
                Event::Conflict { reply, .. } => {
                    reply.send(fsops::ConflictChoice::ReplaceFolder).unwrap()
                }
                Event::Error { message, .. }
                | Event::Fatal(message)
                | Event::Failure { message, .. } => errors.push(message),
                _ => {}
            }
        }
        worker.join().unwrap();
        assert!(errors.is_empty(), "{from:?}: {errors:?}");
        assert!(!from.exists());
        assert!(!target.join("old.bin").exists());
        assert_eq!(fs::read(target.join("nested/data.bin")).unwrap(), payload);
        assert_eq!(
            fs::read(target.join("descript.dat")).unwrap(),
            b"orphan raw comment\r\n"
        );
        assert!(target.join("empty").is_dir());
        assert_eq!(fs::metadata(target.join("zero.bin")).unwrap().len(), 0);
        println!("WSL_REPLACE_MOVE_PASS {from:?} exact bytes and sidecar");
    }
}

/// Exercise retained WSL replacement receipts at a substantially larger
/// scale than the small alias contract, including obsolete target files.
#[cfg(windows)]
#[test]
#[ignore = "requires NDR_WSL_IO_FIXTURE, an NDR-owned Ubuntu WSL directory"]
fn wsl_replacement_pin_scale_contract() {
    use ndr::fsops::{self, Event, Operation};
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::{Arc, atomic::AtomicBool, mpsc},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    fn handles() -> u32 {
        let mut count = 0;
        assert_ne!(
            unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) },
            0
        );
        count
    }
    let root = PathBuf::from(std::env::var_os("NDR_WSL_IO_FIXTURE").expect("fixture"));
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
    let id = format!(
        "pin-scale-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let linux = root.join(&id);
    let windows = std::env::temp_dir().join(format!("ndr-wsl-{id}"));
    fs::create_dir(&linux).unwrap();
    fs::create_dir(&windows).unwrap();
    struct Owned(PathBuf);
    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _owned_windows = Owned(windows.clone());
    let _owned_linux = Owned(linux.clone());
    const COUNT: usize = 1024;
    let relative = |i: usize| format!("group-{:02}/file-{i:04}.bin", i % 16);
    let source = linux.join("tree");
    fs::create_dir(&source).unwrap();
    for n in 0..16 {
        fs::create_dir(source.join(format!("group-{n:02}"))).unwrap();
    }
    for i in 0..COUNT {
        fs::write(source.join(relative(i)), (i as u64).to_le_bytes()).unwrap();
    }
    for (from, to) in [(&linux, &windows), (&windows, &linux)] {
        let source = from.join("tree");
        let target = to.join("tree");
        fs::create_dir(&target).unwrap();
        for i in 0..COUNT {
            fs::write(target.join(format!("old-{i:04}.bin")), b"old").unwrap();
        }
        let baseline = handles();
        let start = Instant::now();
        let (tx, rx) = mpsc::channel();
        let src = source.clone();
        let dest = to.clone();
        let worker = std::thread::spawn(move || {
            fsops::run(
                Operation::Copy {
                    sources: vec![src],
                    destination: dest,
                    move_files: true,
                },
                tx,
                Arc::new(AtomicBool::new(false)),
            )
        });
        let mut peak = baseline;
        let mut errors = Vec::new();
        let mut replaced = false;
        let mut finished = false;
        loop {
            peak = peak.max(handles());
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(Event::Conflict { reply, .. }) => {
                    replaced = true;
                    reply.send(fsops::ConflictChoice::ReplaceFolder).unwrap();
                }
                Ok(
                    Event::Error { message, .. }
                    | Event::Fatal(message)
                    | Event::Failure { message, .. },
                ) => errors.push(message),
                Ok(Event::Finished {
                    cancelled: false, ..
                }) => finished = true,
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        worker.join().unwrap();
        let final_handles = handles();
        assert!(
            replaced && finished && errors.is_empty(),
            "{source:?}: {errors:?}"
        );
        assert!(!source.exists());
        assert_eq!(fs::read_dir(&target).unwrap().count(), 16);
        for i in 0..COUNT {
            assert_eq!(
                fs::read(target.join(relative(i))).unwrap(),
                (i as u64).to_le_bytes()
            );
        }
        for n in 0..16 {
            assert_eq!(
                fs::read_dir(target.join(format!("group-{n:02}")))
                    .unwrap()
                    .count(),
                COUNT / 16
            );
        }
        assert!(
            final_handles <= baseline + 16,
            "retained handles: {baseline} -> {final_handles}"
        );
        println!(
            "WSL_PIN_SCALE files={COUNT} ms={:.3} baseline_handles={baseline} sampled_peak_handles={peak} final_handles={final_handles} from={source:?}",
            start.elapsed().as_secs_f64() * 1000.0
        );
    }
}

/// Opt-in fixture: created under the test-owned Ubuntu directory, never in a
/// user's source tree. Verify Linux inode relation, bytes, mode and mtime.
#[cfg(windows)]
#[test]
#[ignore = "requires NDR_WSL_IO_FIXTURE and Ubuntu Python 3"]
fn wsl_hardlink_copy_contract() {
    use ndr::fsops::{self, Event, Operation};
    use std::{
        fs,
        path::{Path, PathBuf},
        process::Command,
        sync::{Arc, atomic::AtomicBool, mpsc},
        time::{SystemTime, UNIX_EPOCH},
    };
    let root = PathBuf::from(std::env::var_os("NDR_WSL_IO_FIXTURE").expect("fixture"));
    assert_eq!(
        root.parent(),
        Some(Path::new(r"\\wsl.localhost\Ubuntu\tmp"))
    );
    let name = root.file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with("ndr-wsl-io-qa-")
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    );
    assert_eq!(
        fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
        "ndr-wsl-io-owned-qa"
    );
    let id = format!(
        "hardlink-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let base = root.join(&id);
    let linux = format!("/tmp/{name}");
    let python = |script: &str| {
        let result = Command::new("wsl.exe")
            .args([
                "--distribution",
                "Ubuntu",
                "--exec",
                "/usr/bin/python3",
                "-I",
                "-S",
                "-c",
                script,
                &linux,
                &id,
            ])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    python(
        r#"import pathlib,os,sys
r=pathlib.Path(sys.argv[1]);assert (r/'.ndr-fixture-owner').read_text()=='ndr-wsl-io-owned-qa'
p=r/sys.argv[2];p.mkdir();s=p/'src';s.mkdir();(p/'dest').mkdir();(s/'nested').mkdir()
f=s/'Case';f.write_bytes(bytes(range(256))*4096);os.chmod(f,0o640);os.utime(f,ns=(1710000000000000000,1710000000000000000))
os.link(f,s/'case');os.link(f,s/'nested'/'alias');(s/'independent').write_bytes(b'other')"#,
    );
    let (tx, rx) = mpsc::channel();
    fsops::run(
        Operation::Copy {
            sources: vec![base.join("src")],
            destination: base.join("dest"),
            move_files: false,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
    );
    let events = rx.try_iter().collect::<Vec<_>>();
    let totals = events
        .iter()
        .position(|e| {
            matches!(
                e,
                Event::Totals {
                    files: Some(4),
                    bytes: Some(3145733)
                }
            )
        })
        .expect("native WSL copy preflight total");
    assert!(
        events[..totals]
            .iter()
            .all(|e| !matches!(e,Event::Progress{bytes,files,..} if *bytes>0||*files>0))
    );
    assert!(
        matches!(
            events.last(),
            Some(Event::Finished {
                cancelled: false,
                files: 4,
                bytes: 3145733
            })
        ),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
        )),
        "{events:?}"
    );
    python(
        r#"import pathlib,os,sys,stat
r=pathlib.Path(sys.argv[1]);assert (r/'.ndr-fixture-owner').read_text()=='ndr-wsl-io-owned-qa'
p=r/sys.argv[2];a=p/'src';b=p/'dest'/'src'
for rel in ('Case','case','nested/alias','independent'):
 x=a/rel;y=b/rel;mx=x.stat();my=y.stat();assert x.read_bytes()==y.read_bytes() and stat.S_IMODE(mx.st_mode)==stat.S_IMODE(my.st_mode) and mx.st_mtime_ns==my.st_mtime_ns
x=(a/'Case').stat();y=(b/'Case').stat();assert x.st_ino!=y.st_ino and y.st_nlink==3
assert (b/'case').stat().st_ino==y.st_ino and (b/'nested'/'alias').stat().st_ino==y.st_ino
assert not any(p.name.startswith('.ndr-wsl-copy-') for p in (p/'dest').iterdir())"#,
    );
    println!(
        "WSL_HARDLINK 3 names, shared destination inode, distinct source inode, 4 files and 3145733 logical bytes"
    );
}

/// A large protection list must match exact Linux path components, retain
/// ancestor directories and never delete a protected file or symlink target.
#[cfg(windows)]
#[test]
#[ignore = "requires NDR_WSL_IO_FIXTURE and Ubuntu Python 3"]
fn wsl_many_protected_paths_contract() {
    use ndr::fsops::{self, Event, Operation};
    use std::{
        fs,
        path::{Path, PathBuf},
        process::Command,
        sync::{Arc, atomic::AtomicBool, mpsc},
        time::{Instant, SystemTime, UNIX_EPOCH},
    };
    let root = PathBuf::from(std::env::var_os("NDR_WSL_IO_FIXTURE").expect("fixture"));
    assert_eq!(
        root.parent(),
        Some(Path::new(r"\\wsl.localhost\Ubuntu\tmp"))
    );
    let name = root.file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with("ndr-wsl-io-qa-")
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    );
    assert_eq!(
        fs::read_to_string(root.join(".ndr-fixture-owner")).unwrap(),
        "ndr-wsl-io-owned-qa"
    );
    let id = format!(
        "protected-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let base = root.join(&id);
    let linux = format!("/tmp/{name}");
    let python = |script: &str| {
        let result = Command::new("wsl.exe")
            .args([
                "--distribution",
                "Ubuntu",
                "--exec",
                "/usr/bin/python3",
                "-I",
                "-S",
                "-c",
                script,
                &linux,
                &id,
            ])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    python(
        r#"import pathlib,os,sys
r=pathlib.Path(sys.argv[1]);assert (r/'.ndr-fixture-owner').read_text()=='ndr-wsl-io-owned-qa'
p=r/sys.argv[2];p.mkdir();s=p/'tree';s.mkdir();(p/'outside').write_bytes(b'untouched')
for i in range(1000):
 (s/('keep-%04d'%i)).write_bytes(b'keep');(s/('gone-%04d'%i)).write_bytes(b'gone')
for name in ('Case','case','folder','folder2'):
 d=s/name;d.mkdir();(d/'payload').write_bytes(name.encode())
os.symlink(p/'outside',s/'link')"#,
    );
    let tree = base.join("tree");
    let cancel = AtomicBool::new(false);
    let (_, total) =
        fsops::inspect_protected_delete_items(std::slice::from_ref(&tree), &cancel).unwrap();
    assert_eq!(
        total,
        Some(2010),
        "reuse complete protected-item scan for deletion progress"
    );
    let (_, total) =
        fsops::inspect_protected_delete_items(&[tree.clone(), base.join("outside")], &cancel)
            .unwrap();
    assert_eq!(
        total,
        Some(2011),
        "distinct sibling roots have disjoint complete counts"
    );
    let (_, total) =
        fsops::inspect_protected_delete_items(&[tree.clone(), tree.join("folder")], &cancel)
            .unwrap();
    assert_eq!(total, None, "overlapping roots must stay indeterminate");
    let (_, total) =
        fsops::inspect_protected_delete_items(&[base.join("missing-owned-path")], &cancel).unwrap();
    assert_eq!(total, None, "an incomplete scan must stay indeterminate");
    assert!(
        fsops::inspect_protected_delete_items(std::slice::from_ref(&tree), &AtomicBool::new(true))
            .is_none()
    );
    let mut skipped = (0..1000)
        .map(|i| tree.join(format!("keep-{i:04}")))
        .collect::<Vec<_>>();
    skipped.extend([
        tree.join("folder/payload"),
        tree.join("folder"),
        tree.join("Case"),
        tree.join("Case"),
        base.join("outside"),
    ]);
    let (tx, rx) = mpsc::channel();
    let start = Instant::now();
    fsops::run(
        Operation::DeleteSkipping {
            sources: vec![tree],
            skipped,
        },
        tx,
        Arc::new(AtomicBool::new(false)),
    );
    let events = rx.try_iter().collect::<Vec<_>>();
    assert!(
        !events.iter().any(|e| matches!(
            e,
            Event::Error { .. } | Event::Fatal(_) | Event::Failure { .. }
        )),
        "{events:?}"
    );
    assert!(
        matches!(
            events.last(),
            Some(Event::Finished {
                cancelled: false,
                files: 1005,
                ..
            })
        ),
        "{events:?}"
    );
    println!(
        "WSL_PROTECTED_DELETE ms={:.3} removed=1005",
        start.elapsed().as_secs_f64() * 1000.0
    );
    python(
        r#"import pathlib,sys,shutil
r=pathlib.Path(sys.argv[1]);assert (r/'.ndr-fixture-owner').read_text()=='ndr-wsl-io-owned-qa'
p=r/sys.argv[2];s=p/'tree';expected={'keep-%04d'%i for i in range(1000)}|{'Case','Case/payload','folder','folder/payload'}
assert {str(x.relative_to(s)) for x in s.rglob('*')}==expected
assert all((s/('keep-%04d'%i)).read_bytes()==b'keep' for i in range(1000))
assert (s/'Case/payload').read_bytes()==b'Case' and (s/'folder/payload').read_bytes()==b'folder'
assert (p/'outside').read_bytes()==b'untouched'
shutil.rmtree(p)"#,
    );
}
