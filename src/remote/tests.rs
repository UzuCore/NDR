use super::*;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

/// Original FUN_004404c0: received lines as is, sent lines "current remote folder > command", "PASS " masked with '*' from the sixth character, last line selected.
#[test]
fn protocol_log_follows_the_original_ftp_log() {
    let log = std::sync::Arc::new(std::sync::Mutex::new(ProtocolLog::default()));
    with_protocol_log(Some(&log), || {
        log::trace!(target: "suppaftp::sync_ftp", "CC IN: {:?}", b"220 Ready\r\n".to_vec());
        log::trace!(target: "suppaftp::sync_ftp", "Code parsed from response: Ready (220)");
        log::trace!(target: "suppaftp::sync_ftp", "CC IN: {:?}", b"220 Ready\r\n".to_vec());
        log::trace!(target: "suppaftp::sync_ftp", "CC OUT: USER bob");
        log.lock().unwrap().prefix = "/pub".into();
        log::trace!(target: "suppaftp::sync_ftp", "CC OUT: PASS secret");
        log::trace!(target: "other", "CC OUT: NOT FTP");
    });
    log::trace!(target: "suppaftp::sync_ftp", "CC OUT: OUTSIDE");
    let log = log.lock().unwrap();
    assert_eq!(
        log.lines,
        ["220 Ready", " > USER bob", "/pub > PASS ******"]
    );
    assert_eq!(log.selected, Some(2));
}

struct Fixture {
    child: Child,
    root: PathBuf,
    port: u16,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}
impl Fixture {
    fn start(protocol: &str) -> Self {
        let root = std::env::temp_dir().join(temp_name());
        fs::create_dir(&root).unwrap();
        let mut child = Command::new("python")
            .args(["-u", "-c", PYTHON_FIXTURE, protocol])
            .arg(&root)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("Python fixture is required for this ignored integration test");
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        let port = ready
            .trim()
            .parse()
            .expect("Python fixture failed to start");
        Self { child, root, port }
    }
    fn config(&self, protocol: &str) -> Config {
        let ipv6 = protocol.ends_with("-ipv6");
        let protocol = protocol.trim_end_matches("-ipv6");
        Config {
            protocol: if protocol.starts_with("sftp") {
                "sftp".into()
            } else {
                protocol.trim_end_matches("-euc-kr").into()
            },
            encoding_name: if protocol.ends_with("-euc-kr") {
                "EUC-KR".into()
            } else {
                "UTF-8".into()
            },
            host: if ipv6 { "::1" } else { "127.0.0.1" }.into(),
            port: self.port,
            user: "fixture".into(),
            password: "owned-test-only".into(),
            passive: true,
            ..Config::default()
        }
    }
}

// Entirely owned localhost servers and throwaway keys. No user configuration,
// credentials, trust store, external address, or production server is used.
const PYTHON_FIXTURE: &str = include_str!("../../tests/support/remote_fixture.py");

#[test]
fn protocol_injection_is_rejected_without_rewriting_unicode_paths() {
    for value in ["/a\r\nDELE /b", "a\0b", "a\tb", "a\u{7f}b"] {
        assert!(validate_text(value).is_err(), "accepted {value:?}");
    }
    for value in ["/한글/공백 이름.txt", "/a\\b//../literal", " file "] {
        assert!(validate_text(value).is_ok());
    }
}

#[test]
fn sha256_fingerprints_normalize_padding_and_reject_other_hashes() {
    let digest = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    assert_eq!(
        normalize_fingerprint(&format!(" SHA256:{digest}= ")).unwrap(),
        format!("SHA256:{digest}")
    );
    for value in [
        "",
        "MD5:11:22",
        "SHA256:a",
        "SHA256:!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!",
    ] {
        assert!(normalize_fingerprint(value).is_err(), "accepted {value:?}");
    }
}

#[test]
fn mlsd_preserves_leading_trailing_spaces_and_link_boundaries() {
    let entry = parse_mlsd("type=file;size=7;  한글 이름 ")
        .unwrap()
        .unwrap();
    assert_eq!(entry.name, " 한글 이름 ");
    assert_eq!(entry.size, 7);
    assert!(
        !parse_mlsd("type=OS.unix=slink:/target;size=3; link")
            .unwrap()
            .unwrap()
            .is_dir
    );
    assert!(parse_mlsd("type=pdir; ..").unwrap().is_none());
    assert!(parse_mlsd("type=file; /escape").is_err());
}

#[test]
fn atomic_local_cancel_and_failure_preserve_existing_file() {
    let directory = std::env::temp_dir().join(temp_name());
    fs::create_dir(&directory).unwrap();
    let destination = directory.join("한글.txt");
    fs::write(&destination, b"old content").unwrap();
    {
        let (temp, mut output) = LocalTemp::create(&destination).unwrap();
        let cancelled = AtomicBool::new(true);
        assert!(copy_cancel(&mut &b"new content"[..], &mut output, &cancelled).is_err());
        drop(output);
        drop(temp);
    }
    assert_eq!(fs::read(&destination).unwrap(), b"old content");
    let (temp, mut output) = LocalTemp::create(&destination).unwrap();
    output.write_all(b"new content").unwrap();
    output.sync_all().unwrap();
    drop(output);
    temp.commit(&destination).unwrap();
    assert_eq!(fs::read(&destination).unwrap(), b"new content");
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn tree_local_names_cannot_escape_or_alias_windows_paths() {
    for name in [
        "..",
        ".",
        "/absolute",
        "a/b",
        "a\\b",
        "C:relative",
        "CON",
        "nul.txt",
        "LPT1.foo",
        "COM¹.txt",
        "LPT².tar.gz",
        "com³",
        "NUL .txt",
        "tail ",
        "tail.",
        "x?y",
    ] {
        assert!(validate_local_name(name).is_err(), "accepted {name:?}");
    }
    assert!(validate_local_name(" 한글 이름.txt").is_ok());
    for name in ["CON", "COM¹.txt", "LPT².tar.gz"] {
        assert!(
            validate_name(name).is_ok(),
            "remote names remain valid away from local download boundaries"
        );
    }
    for name in ["COM0.txt", "COM10.txt", "LPT⁴.txt"] {
        assert!(validate_local_name(name).is_ok());
    }
}

#[test]
fn uploaded_source_proofs_preserve_replaced_and_edited_objects() {
    let root = LocalTree(std::env::temp_dir().join(temp_name()));
    fs::create_dir(&root.0).unwrap();
    let cancel = AtomicBool::new(false);
    for mode in ["edited", "replaced", "cancelled", "unchanged"] {
        let path = root.0.join(mode);
        fs::write(&path, b"before").unwrap();
        let time = filetime::FileTime::from_last_modification_time(&fs::metadata(&path).unwrap());
        let mut reader = MoveUploadReader::open(&path).unwrap();
        assert!(
            OpenOptions::new().write(true).open(&path).is_err(),
            "upload handle excludes writes"
        );
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"before");
        let mut proofs = UploadedSources::default();
        reader.committed(&mut proofs).unwrap();
        match mode {
            "edited" => {
                fs::write(&path, b"edited").unwrap();
                filetime::set_file_mtime(&path, time).unwrap();
                assert!(proofs.remove_after_upload(&cancel).is_err());
                assert_eq!(fs::read(&path).unwrap(), b"edited");
            }
            "replaced" => {
                let held = root.0.join("held-original");
                fs::rename(&path, &held).unwrap();
                fs::write(&path, b"before").unwrap();
                filetime::set_file_mtime(&path, time).unwrap();
                assert!(proofs.remove_after_upload(&cancel).is_err());
                assert_eq!(fs::read(&path).unwrap(), b"before");
                assert_eq!(fs::read(&held).unwrap(), b"before");
            }
            "cancelled" => {
                cancel.store(true, Ordering::Relaxed);
                assert!(proofs.remove_after_upload(&cancel).is_err());
                assert_eq!(fs::read(&path).unwrap(), b"before");
                cancel.store(false, Ordering::Relaxed);
            }
            _ => {
                proofs.remove_after_upload(&cancel).unwrap();
                assert!(!path.exists());
            }
        }
    }
    let mut proofs = UploadedSources::default();
    proofs.begin_upload().unwrap();
    proofs.claim_destination("/root", true).unwrap();
    proofs.claim_destination("/root/nested", true).unwrap();
    proofs.claim_destination("/root/nested/a", false).unwrap();
    assert!(proofs.claim_destination("/root/nested/A", false).is_err());
    assert!(
        proofs
            .claim_destination("/root/nested/a/child", false)
            .is_err()
    );
    proofs.claim_destination("/other/item", false).unwrap();
    assert!(proofs.claim_destination("/other", false).is_err());
    proofs.begin_upload().unwrap();
    assert!(proofs.claim_destination("/root/b", false).is_err());
    assert!(proofs.claim_destination("/new/name.", false).is_err());
}

#[test]
#[ignore = "owned localhost move upload; requires Python, pyftpdlib, paramiko, cryptography and pyOpenSSL"]
fn owned_move_upload_proofs_fixture() {
    use crate::fsops::ConflictChoice;
    let cancel = AtomicBool::new(false);
    let data: Vec<u8> = (0..2 * 1024 * 1024u32)
        .map(|i| (i.wrapping_mul(17) % 251) as u8)
        .collect();
    for protocol in ["ftp", "ftps", "sftp"] {
        let fixture = Fixture::start(protocol);
        let mut config = fixture.config(protocol);
        let mut client = if protocol == "ftps" {
            config.host = "localhost".into();
            let cert = native_tls::Certificate::from_pem(
                &fs::read(fixture.root.join("fixture-cert.pem")).unwrap(),
            )
            .unwrap();
            let mut builder = native_tls::TlsConnector::builder();
            builder.add_root_certificate(cert);
            let ftp = Ftp::connect(
                &config,
                socket(&config.host, config.port).unwrap(),
                encoding_rs::UTF_8,
                Some(builder.build().unwrap()),
            )
            .unwrap();
            Client {
                backend: Some(Backend::Ftp(Box::new(ftp))),
                warnings: Vec::new(),
                browse_config: None,
                browse_epoch: 0,
                browse_cwd: None,
            }
        } else {
            if protocol == "sftp" {
                config.fingerprint =
                    fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
            }
            Client::connect(&config).unwrap()
        };
        let home = client.pwd().unwrap();
        let remote = |name: &str| format!("{}/{name}", home.trim_end_matches('/'));
        let local = fixture.root.join("local-sources");
        fs::create_dir(&local).unwrap();
        let start = Instant::now();
        let source = local.join("tree");
        fs::create_dir_all(source.join("nested/empty")).unwrap();
        fs::write(source.join("nested/payload.bin"), &data).unwrap();
        fs::write(source.join("zero"), b"").unwrap();
        let mut proofs = UploadedSources::default();
        client
            .upload_tree_for_move(
                &source,
                &remote("move-tree"),
                &cancel,
                &mut |_, _, _| ConflictChoice::Overwrite,
                &mut |_| {},
                &mut proofs,
            )
            .unwrap();
        assert_eq!(
            fs::read(fixture.root.join("move-tree/nested/payload.bin")).unwrap(),
            data
        );
        assert!(fixture.root.join("move-tree/nested/empty").is_dir());
        assert_eq!(fs::read(fixture.root.join("move-tree/zero")).unwrap(), b"");
        proofs.remove_after_upload(&cancel).unwrap();
        assert!(!source.exists());
        for replaced in [false, true] {
            let source = local.join(if replaced {
                "replace-tree"
            } else {
                "late-tree"
            });
            let name = source.file_name().unwrap().to_str().unwrap();
            fs::create_dir(&source).unwrap();
            fs::write(source.join("uploaded"), b"copied").unwrap();
            let target = format!("remote-{name}");
            let mut proofs = UploadedSources::default();
            client
                .upload_tree_for_move(
                    &source,
                    &remote(&target),
                    &cancel,
                    &mut |_, _, _| ConflictChoice::Overwrite,
                    &mut |_| {},
                    &mut proofs,
                )
                .unwrap();
            if replaced {
                fs::rename(&source, local.join("held-tree")).unwrap();
                fs::create_dir(&source).unwrap();
                fs::write(source.join("uploaded"), b"new object").unwrap();
            }
            fs::write(source.join("new-child"), b"not uploaded").unwrap();
            assert!(proofs.remove_after_upload(&cancel).is_err());
            assert_eq!(fs::read(source.join("new-child")).unwrap(), b"not uploaded");
            assert_eq!(
                fs::read(fixture.root.join(&target).join("uploaded")).unwrap(),
                b"copied"
            );
            assert!(!fixture.root.join(&target).join("new-child").exists());
            if replaced {
                assert_eq!(fs::read(source.join("uploaded")).unwrap(), b"new object");
                assert_eq!(
                    fs::read(local.join("held-tree/uploaded")).unwrap(),
                    b"copied"
                );
            } else {
                assert!(!source.join("uploaded").exists());
            }
        }
        let edited = local.join("edited");
        fs::write(&edited, b"before").unwrap();
        let time = filetime::FileTime::from_last_modification_time(&fs::metadata(&edited).unwrap());
        let mut proofs = UploadedSources::default();
        client
            .upload_tree_for_move(
                &edited,
                &remote("edit-target"),
                &cancel,
                &mut |_, _, _| ConflictChoice::Overwrite,
                &mut |_| {},
                &mut proofs,
            )
            .unwrap();
        fs::write(&edited, b"edited").unwrap();
        filetime::set_file_mtime(&edited, time).unwrap();
        assert!(proofs.remove_after_upload(&cancel).is_err());
        assert_eq!(fs::read(&edited).unwrap(), b"edited");
        assert_eq!(
            fs::read(fixture.root.join("edit-target")).unwrap(),
            b"before"
        );
        let a = local.join("one");
        let b = local.join("two");
        fs::write(&a, b"first").unwrap();
        fs::write(&b, b"second").unwrap();
        let mut proofs = UploadedSources::default();
        client
            .upload_tree_for_move(
                &a,
                &remote("same-target"),
                &cancel,
                &mut |_, _, _| ConflictChoice::Overwrite,
                &mut |_| {},
                &mut proofs,
            )
            .unwrap();
        let error = client
            .upload_tree_for_move(
                &b,
                &remote("same-target"),
                &cancel,
                &mut |_, _, _| ConflictChoice::Overwrite,
                &mut |_| {},
                &mut proofs,
            )
            .unwrap_err();
        assert!(
            error.contains("destinations overlap"),
            "{protocol}: {error}"
        );
        assert!(proofs.remove_after_upload(&cancel).is_err());
        assert_eq!(fs::read(&a).unwrap(), b"first");
        assert_eq!(fs::read(&b).unwrap(), b"second");
        assert_eq!(
            fs::read(fixture.root.join("same-target")).unwrap(),
            b"first"
        );
        let mut proofs = UploadedSources::default();
        client
            .upload_tree_for_move(
                &b,
                &remote("same-target"),
                &cancel,
                &mut |_, _, _| ConflictChoice::Skip,
                &mut |_| {},
                &mut proofs,
            )
            .unwrap();
        assert!(proofs.remove_after_upload(&cancel).is_err());
        assert_eq!(fs::read(&b).unwrap(), b"second");
        if protocol != "ftps" {
            fs::write(fixture.root.join("resume-target"), b"BAD").unwrap();
            let mut proofs = UploadedSources::default();
            let error = client
                .upload_tree_for_move(
                    &b,
                    &remote("resume-target"),
                    &cancel,
                    &mut |_, _, info| {
                        assert!(info.can_resume);
                        ConflictChoice::Resume
                    },
                    &mut |_| {},
                    &mut proofs,
                )
                .unwrap_err();
            assert!(
                error.contains("Resume prefix differs"),
                "{protocol}: {error}"
            );
            assert_eq!(
                fs::read(fixture.root.join("resume-target")).unwrap(),
                b"BAD"
            );
            assert!(proofs.remove_after_upload(&cancel).is_err());
            assert_eq!(fs::read(&b).unwrap(), b"second");
            // FTP aborts the failed data stream and retires that
            // transport; a fresh session can safely retry.
            if client.backend.is_none() {
                client = Client::connect(&config).unwrap();
            }
            fs::write(fixture.root.join("resume-target"), b"sec").unwrap();
            let mut proofs = UploadedSources::default();
            client
                .upload_tree_for_move(
                    &b,
                    &remote("resume-target"),
                    &cancel,
                    &mut |_, _, _| ConflictChoice::Resume,
                    &mut |_| {},
                    &mut proofs,
                )
                .unwrap();
            assert_eq!(
                fs::read(fixture.root.join("resume-target")).unwrap(),
                b"second"
            );
            proofs.remove_after_upload(&cancel).unwrap();
            assert!(!b.exists());
        }
        // Existing destination folder: merged subtree proofs must
        // authorize distinct child paths within that same upload only.
        let merge = local.join("merge");
        fs::create_dir_all(merge.join("nested")).unwrap();
        fs::write(merge.join("nested/new"), b"merge bytes").unwrap();
        fs::create_dir_all(fixture.root.join("merge-target/nested")).unwrap();
        fs::write(
            fixture.root.join("merge-target/nested/sentinel"),
            b"unrelated",
        )
        .unwrap();
        let mut proofs = UploadedSources::default();
        client
            .upload_tree_for_move(
                &merge,
                &remote("merge-target"),
                &cancel,
                &mut |_, _, _| ConflictChoice::Overwrite,
                &mut |_| {},
                &mut proofs,
            )
            .unwrap();
        proofs.remove_after_upload(&cancel).unwrap();
        assert!(!merge.exists());
        assert_eq!(
            fs::read(fixture.root.join("merge-target/nested/new")).unwrap(),
            b"merge bytes"
        );
        assert_eq!(
            fs::read(fixture.root.join("merge-target/nested/sentinel")).unwrap(),
            b"unrelated"
        );
        println!(
            "MOVE_UPLOAD_PROOF {protocol} verified elapsed_ms={:.3}",
            start.elapsed().as_secs_f64() * 1000.0
        );
        client.close().unwrap();
    }
}

#[test]
#[ignore = "owned localhost integration; requires Python, pyftpdlib, paramiko, cryptography and pyOpenSSL"]
fn owned_protocol_fixture() {
    for protocol in ["ftp", "ftp-euc-kr", "sftp"] {
        let fixture = Fixture::start(protocol);
        let mut config = fixture.config(protocol);
        if protocol == "sftp" {
            let error = Client::connect(&config)
                .err()
                .expect("unknown SSH host must be rejected");
            let error: serde_json::Value = serde_json::from_str(&error)
                .unwrap_or_else(|parse| panic!("Expected host-key JSON, got {error}; {parse}"));
            assert_eq!(error["kind"], "unknown_host_key");
            assert!(
                !fixture.root.join("auth.log").exists(),
                "authentication attempted before host verification"
            );
            config.fingerprint = error["candidate"].as_str().unwrap().into();
            let mut wrong = config.clone();
            wrong.fingerprint = format!("SHA256:{}", STANDARD_NO_PAD.encode([0u8; 32]));
            let error = Client::connect(&wrong)
                .err()
                .expect("changed SSH host must be rejected");
            assert!(error.contains("host_key_mismatch"));
            assert!(!fixture.root.join("auth.log").exists());
        }
        for passive in if protocol != "sftp" {
            vec![true, false]
        } else {
            vec![true]
        } {
            eprintln!("Protocol fixture {protocol}, passive={passive}");
            config.passive = passive;
            let mut client = Client::connect(&config).unwrap();
            assert!(client.pwd().unwrap().starts_with('/'));
            assert!(client.command("PWD\r\nDELE /oops").is_err());
            assert!(client.mkdir("/bad\nname").is_err());
            // Fixture storage is Windows, which strips trailing spaces.
            // Exact trailing-space parsing is covered separately above.
            let name = " 한글 이름.txt";
            let remote = format!("/{name}");
            let source = fixture.root.join("local-source");
            let destination = fixture.root.join("local-destination");
            fs::write(&source, b"first version\0binary").unwrap();
            filetime::set_file_mtime(
                &source,
                filetime::FileTime::from_unix_time(1_600_000_000, 0),
            )
            .unwrap();
            let cancel = AtomicBool::new(false);
            client.upload(&source, &remote, &cancel).unwrap();
            assert_eq!(
                filetime::FileTime::from_last_modification_time(
                    &fs::metadata(fixture.root.join(name)).unwrap()
                )
                .unix_seconds(),
                1_600_000_000,
                "upload must preserve modification time"
            );
            assert!(client.chmod(&remote, 0o10000).is_err());
            assert!(client.chmod("bad\r\npath", 0o644).is_err());
            client.chmod(&remote, 0o600).unwrap();
            if protocol == "sftp" {
                assert_eq!(
                    fs::read_to_string(fixture.root.join("chmod.log")).unwrap(),
                    "384"
                );
                assert!(client.permissions(&remote).unwrap().is_some());
            }
            assert!(
                client
                    .list("/")
                    .unwrap()
                    .iter()
                    .any(|e| e.name == name && !e.is_dir && e.size == 20)
            );
            fs::write(&source, b"second version").unwrap();
            filetime::set_file_mtime(
                &source,
                filetime::FileTime::from_unix_time(1_600_000_120, 0),
            )
            .unwrap();
            client.upload(&source, &remote, &cancel).unwrap();
            fs::write(&destination, b"old local").unwrap();
            cancel.store(true, Ordering::Relaxed);
            assert!(client.download(&remote, &destination, &cancel).is_err());
            assert_eq!(fs::read(&destination).unwrap(), b"old local");
            assert!(client.upload(&source, &remote, &cancel).is_err());
            assert_eq!(
                fs::read(fixture.root.join(name)).unwrap(),
                b"second version"
            );
            cancel.store(false, Ordering::Relaxed);
            assert!(
                client
                    .download("/missing-source", &destination, &cancel)
                    .is_err()
            );
            assert_eq!(fs::read(&destination).unwrap(), b"old local");
            // A missing path is rejected before opening a data channel, so
            // this healthy session remains usable without reconnecting.
            assert!(client.command("NOOP").is_ok());
            client.download(&remote, &destination, &cancel).unwrap();
            assert_eq!(fs::read(&destination).unwrap(), b"second version");
            assert_eq!(
                filetime::FileTime::from_last_modification_time(
                    &fs::metadata(&destination).unwrap()
                )
                .unix_seconds(),
                1_600_000_120,
                "download must preserve modification time"
            );
            client.rename(&remote, "/renamed").unwrap();
            client.delete("/renamed", false).unwrap();
            client.mkdir("/empty").unwrap();
            client.delete("/empty", true).unwrap();
            let tree = fixture.root.join("source-tree");
            fs::create_dir_all(tree.join("하위 폴더")).unwrap();
            fs::write(tree.join("하위 폴더").join("자료.txt"), b"nested content").unwrap();
            if protocol == "sftp" {
                filetime::set_file_mtime(
                    &tree,
                    filetime::FileTime::from_unix_time(1_600_000_300, 0),
                )
                .unwrap();
                filetime::set_file_mtime(
                    tree.join("하위 폴더"),
                    filetime::FileTime::from_unix_time(1_600_000_400, 0),
                )
                .unwrap();
            }
            let output_tree = fixture.root.join("downloaded-tree");
            eprintln!("Tree fixture {protocol}, passive={passive}");
            client.upload_tree(&tree, "/remote-tree", &cancel).unwrap();
            if protocol == "sftp" {
                assert_eq!(
                    filetime::FileTime::from_last_modification_time(
                        &fs::metadata(fixture.root.join("remote-tree")).unwrap()
                    )
                    .unix_seconds(),
                    1_600_000_300,
                    "SFTP tree upload must preserve directory time"
                );
            }
            client
                .download_tree("/remote-tree", &output_tree, &cancel)
                .unwrap();
            if protocol == "sftp" {
                assert_eq!(
                    filetime::FileTime::from_last_modification_time(
                        &fs::metadata(&output_tree).unwrap()
                    )
                    .unix_seconds(),
                    1_600_000_300,
                    "SFTP tree download must preserve directory time"
                );
                assert_eq!(
                    filetime::FileTime::from_last_modification_time(
                        &fs::metadata(output_tree.join("하위 폴더")).unwrap()
                    )
                    .unix_seconds(),
                    1_600_000_400
                );
            }
            assert_eq!(
                fs::read(output_tree.join("하위 폴더").join("자료.txt")).unwrap(),
                b"nested content"
            );
            assert!(
                client
                    .download_tree("/remote-tree", &output_tree, &cancel)
                    .is_err(),
                "existing tree must not be overwritten"
            );
            fs::write(output_tree.join("local-extra"), b"keep local extra").unwrap();
            fs::write(
                output_tree.join("하위 폴더").join("자료.txt"),
                b"stale local",
            )
            .unwrap();
            client
                .download_tree_with_conflicts(
                    "/remote-tree",
                    &output_tree,
                    &cancel,
                    &mut |_, _, _| crate::fsops::ConflictChoice::Overwrite,
                    &mut |_| {},
                )
                .unwrap();
            assert!(output_tree.join("local-extra").exists());
            assert_eq!(
                fs::read(output_tree.join("하위 폴더").join("자료.txt")).unwrap(),
                b"nested content"
            );
            client
                .download_tree_with_conflicts(
                    "/remote-tree",
                    &output_tree,
                    &cancel,
                    &mut |_, _, _| crate::fsops::ConflictChoice::ReplaceFolder,
                    &mut |_| {},
                )
                .unwrap();
            assert!(!output_tree.join("local-extra").exists());
            assert!(
                client
                    .download_tree_with_conflicts(
                        "/remote-tree",
                        &output_tree,
                        &cancel,
                        &mut |_, _, _| crate::fsops::ConflictChoice::Cancel,
                        &mut |_| {}
                    )
                    .is_err()
            );
            fs::write(
                fixture.root.join("remote-tree").join("remote-extra"),
                b"keep remote extra",
            )
            .unwrap();
            fs::write(tree.join("하위 폴더").join("자료.txt"), b"updated nested").unwrap();
            client
                .upload_tree_with_conflicts(
                    &tree,
                    "/remote-tree",
                    &cancel,
                    &mut |_, _, _| crate::fsops::ConflictChoice::Overwrite,
                    &mut |_| {},
                )
                .unwrap();
            assert!(
                fixture
                    .root
                    .join("remote-tree")
                    .join("remote-extra")
                    .exists()
            );
            assert_eq!(
                fs::read(
                    fixture
                        .root
                        .join("remote-tree")
                        .join("하위 폴더")
                        .join("자료.txt")
                )
                .unwrap(),
                b"updated nested"
            );
            fs::write(
                tree.join("하위 폴더").join("자료.txt"),
                b"replacement must roll back",
            )
            .unwrap();
            fs::write(fixture.root.join("inject-rename-failure"), b"true").unwrap();
            assert!(
                client
                    .upload_tree_with_conflicts(
                        &tree,
                        "/remote-tree",
                        &cancel,
                        &mut |_, _, _| crate::fsops::ConflictChoice::ReplaceFolder,
                        &mut |_| {}
                    )
                    .is_err()
            );
            assert_eq!(
                fs::read(
                    fixture
                        .root
                        .join("remote-tree")
                        .join("하위 폴더")
                        .join("자료.txt")
                )
                .unwrap(),
                b"updated nested"
            );
            client
                .upload_tree_with_conflicts(
                    &tree,
                    "/remote-tree",
                    &cancel,
                    &mut |_, _, _| crate::fsops::ConflictChoice::Skip,
                    &mut |_| {},
                )
                .unwrap();
            assert_eq!(
                fs::read(
                    fixture
                        .root
                        .join("remote-tree")
                        .join("하위 폴더")
                        .join("자료.txt")
                )
                .unwrap(),
                b"updated nested"
            );
            client
                .upload_tree_with_conflicts(
                    &tree,
                    "/remote-tree",
                    &cancel,
                    &mut |_, _, _| crate::fsops::ConflictChoice::Rename,
                    &mut |_| {},
                )
                .unwrap();
            assert!(fixture.root.join("remote-tree (1)").exists());
            client.delete_tree("/remote-tree (1)", &cancel).unwrap();
            client
                .download_tree_with_conflicts(
                    "/remote-tree",
                    &output_tree,
                    &cancel,
                    &mut |_, _, _| crate::fsops::ConflictChoice::Rename,
                    &mut |_| {},
                )
                .unwrap();
            let renamed_tree = fixture.root.join("downloaded-tree (1)");
            assert!(renamed_tree.exists());
            fs::remove_dir_all(renamed_tree).unwrap();
            client
                .upload_tree_with_conflicts(
                    &tree,
                    "/remote-tree",
                    &cancel,
                    &mut |_, _, _| crate::fsops::ConflictChoice::ReplaceFolder,
                    &mut |_| {},
                )
                .unwrap();
            assert!(
                !fixture
                    .root
                    .join("remote-tree")
                    .join("remote-extra")
                    .exists()
            );
            client.delete_tree("/remote-tree", &cancel).unwrap();
            fs::write(tree.join("virtual-link"), b"link metadata fixture").unwrap();
            fs::write(fixture.root.join("link-target-sentinel"), b"do not touch").unwrap();
            client.upload_tree(&tree, "/link-tree", &cancel).unwrap();
            let refused = fixture.root.join("refused-tree");
            assert!(
                client
                    .download_tree("/link-tree", &refused, &cancel)
                    .is_err()
            );
            assert!(!refused.exists());
            client.delete_tree("/link-tree", &cancel).unwrap();
            assert_eq!(
                fs::read(fixture.root.join("link-target-sentinel")).unwrap(),
                b"do not touch"
            );
            assert!(!fixture.root.join("link-followed").exists());
            fs::remove_dir_all(tree).unwrap();
            fs::remove_dir_all(output_tree).unwrap();
            assert!(client.take_warnings().is_empty());
            fs::write(fixture.root.join("reject-metadata"), b"true").unwrap();
            client
                .upload(&source, "/metadata-warning", &cancel)
                .unwrap();
            assert_eq!(
                client.take_warnings().len(),
                1,
                "unsupported timestamp update must produce a nonfatal warning"
            );
            assert!(
                client.take_warnings().is_empty(),
                "warnings must be drained exactly once"
            );
            fs::remove_file(fixture.root.join("reject-metadata")).unwrap();
            client.delete("/metadata-warning", false).unwrap();
            assert!(
                !client
                    .list("/")
                    .unwrap()
                    .iter()
                    .any(|e| e.name.starts_with(".ndr-transfer-"))
            );
            client.close().unwrap();
        }
        if protocol == "sftp" {
            let mut client = Client::connect(&config).unwrap();
            let destination = fixture.root.join("atomic-destination");
            fs::write(&destination, b"original local content").unwrap();
            let bytes = vec![0x5a; 1024 * 1024];
            fs::write(fixture.root.join("fail-read.bin"), &bytes).unwrap();
            fs::write(fixture.root.join("slow-read.bin"), &bytes).unwrap();
            let cancel = AtomicBool::new(false);
            assert!(
                client
                    .download("/fail-read.bin", &destination, &cancel)
                    .is_err()
            );
            assert_eq!(fs::read(&destination).unwrap(), b"original local content");
            let signal = fixture.root.join("read-started");
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while !signal.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    cancel.store(true, Ordering::Relaxed);
                });
                assert!(
                    client
                        .download("/slow-read.bin", &destination, &cancel)
                        .is_err()
                );
            });
            assert!(
                signal.exists(),
                "cancellation must occur after the remote read begins"
            );
            assert_eq!(fs::read(&destination).unwrap(), b"original local content");
            cancel.store(false, Ordering::Relaxed);
            // Cancellation during an outstanding SSH request may
            // require a fresh transport. Never reuse an aborted one.
            if client.backend.is_none() {
                client = Client::connect(&config).unwrap();
            }
            fs::write(
                fixture.root.join("failure-target"),
                b"original remote content",
            )
            .unwrap();
            fs::write(fixture.root.join("inject-write-failure"), b"true").unwrap();
            let source = fixture.root.join("big-source");
            fs::write(&source, bytes).unwrap();
            assert!(client.upload(&source, "/failure-target", &cancel).is_err());
            fs::remove_file(fixture.root.join("inject-write-failure")).unwrap();
            assert_eq!(
                fs::read(fixture.root.join("failure-target")).unwrap(),
                b"original remote content"
            );
            assert!(
                !client
                    .list("/")
                    .unwrap()
                    .iter()
                    .any(|e| e.name.starts_with(".ndr-transfer-"))
            );
            client.close().unwrap();
        }
    }
    let fixture = Fixture::start("ftps");
    let config = fixture.config("ftps");
    assert!(
        Client::connect(&config).is_err(),
        "self-signed certificate must not be trusted"
    );
    let mut plain = fixture.config("ftp");
    plain.password = "owned-test-only".into();
    assert!(
        Client::connect(&plain).is_err(),
        "TLS-required fixture must reject plaintext login"
    );
    for protocol in ["ftps", "ftps-euc-kr"] {
        let fixture = Fixture::start(protocol);
        let mut config = fixture.config(protocol);
        let cert = native_tls::Certificate::from_pem(
            &fs::read(fixture.root.join("fixture-cert.pem")).unwrap(),
        )
        .unwrap();
        let mut builder = native_tls::TlsConnector::builder();
        builder.add_root_certificate(cert);
        let connector = builder.build().unwrap();
        let encoding = if protocol.ends_with("-euc-kr") {
            encoding_rs::EUC_KR
        } else {
            encoding_rs::UTF_8
        };
        assert!(
            Ftp::connect(
                &config,
                socket(&config.host, config.port).unwrap(),
                encoding,
                Some(connector.clone())
            )
            .is_err(),
            "trusted certificate with wrong hostname must be rejected"
        );
        config.host = "localhost".into();
        for passive in [true, false] {
            eprintln!("TLS fixture {protocol}, passive={passive}");
            config.passive = passive;
            let ftp = Ftp::connect(
                &config,
                socket(&config.host, config.port).unwrap(),
                encoding,
                Some(connector.clone()),
            )
            .unwrap();
            let mut client = Client {
                backend: Some(Backend::Ftp(Box::new(ftp))),
                warnings: Vec::new(),
                browse_config: None,
                browse_epoch: 0,
                browse_cwd: None,
            };
            let source = fixture.root.join("tls-source");
            let output = fixture.root.join("tls-output");
            fs::write(&source, b"verified encrypted transfer").unwrap();
            let cancel = AtomicBool::new(false);
            client.upload(&source, "/암호화.txt", &cancel).unwrap();
            assert!(
                client
                    .list("/")
                    .unwrap()
                    .iter()
                    .any(|e| e.name == "암호화.txt")
            );
            client.download("/암호화.txt", &output, &cancel).unwrap();
            assert_eq!(fs::read(output).unwrap(), b"verified encrypted transfer");
            client.delete("/암호화.txt", false).unwrap();
            client.close().unwrap();
        }
    }
}

#[test]
#[ignore = "owned localhost SFTP with an exclusive temporary-name collision"]
fn owned_sftp_upload_collision_preserves_unowned_object() {
    let fixture = Fixture::start("sftp");
    let mut config = fixture.config("sftp");
    config.fingerprint = fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
    let source = fixture.root.join("source.bin");
    let destination = fixture.root.join("upload.bin");
    let payload = vec![0x5a; 65536];
    fs::write(&source, &payload).unwrap();
    fs::write(&destination, b"previous committed bytes").unwrap();
    fs::write(fixture.root.join("inject-upload-name-collision"), b"1").unwrap();
    let mut client = Client::connect(&config).unwrap();
    let cancel = AtomicBool::new(false);
    let error = client.upload(&source, "/upload.bin", &cancel).unwrap_err();
    let retained = fs::read_to_string(fixture.root.join("upload-name-collision-path")).unwrap();
    assert!(retained.starts_with("/.ndr-transfer-") && !retained[1..].contains('/'));
    assert!(
        error.contains("temporary remote file was not exclusively opened:")
            && error.ends_with(&retained),
        "{error}"
    );
    assert_eq!(
        fs::read(fixture.root.join(&retained[1..])).unwrap(),
        b"pre-existing remote object"
    );
    assert_eq!(fs::read(&destination).unwrap(), b"previous committed bytes");
    assert!(client.backend.is_some());
    client.upload(&source, "/upload.bin", &cancel).unwrap();
    assert_eq!(fs::read(&destination).unwrap(), payload);
    assert_eq!(
        fs::read(fixture.root.join(&retained[1..])).unwrap(),
        b"pre-existing remote object"
    );
    client.close().unwrap();
    println!("SFTP_EXCLUSIVE_NAME_COLLISION preserved=true retry=verified");
}

#[test]
#[ignore = "owned localhost SFTP; cancel before commit, preserve commit and rollback after rename"]
fn owned_sftp_commit_boundary_cancellation() {
    let fixture = Fixture::start("sftp");
    let mut config = fixture.config("sftp");
    config.fingerprint = fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
    let payload: Vec<u8> = (0..262144u32).map(|i| (i % 251) as u8).collect();
    let source = fixture.root.join("source.bin");
    let destination = fixture.root.join("commit-destination.bin");
    let downloaded = fixture.root.join("downloaded.bin");
    fs::write(&source, &payload).unwrap();
    let previous = b"previous committed bytes";
    let remote = "/commit-destination.bin";
    let mut independent = Client::connect(&config).unwrap();
    for exists in [true, false] {
        if exists {
            fs::write(&destination, previous).unwrap();
        } else {
            fs::remove_file(&destination).unwrap();
        }
        let mut client = Client::connect(&config).unwrap();
        let inject = fixture.root.join("inject-commit-stat-stall");
        let signal = fixture.root.join("commit-stat-started");
        fs::write(&inject, b"1").unwrap();
        let cancel = AtomicBool::new(false);
        let at = std::sync::Mutex::new(None);
        let error = std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !signal.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                *at.lock().unwrap() = Some(Instant::now());
                cancel.store(true, Ordering::Relaxed);
            });
            client.upload(&source, remote, &cancel)
        })
        .unwrap_err();
        let elapsed = at.lock().unwrap().unwrap().elapsed();
        assert!(signal.exists(), "destination lstat was not reached");
        assert!(error.contains("cancelled"), "{error}");
        assert!(elapsed < Duration::from_millis(1000), "{elapsed:?}");
        assert!(client.backend.is_none());
        if exists {
            assert_eq!(fs::read(&destination).unwrap(), previous);
        } else {
            assert!(!destination.exists());
        }
        let retained = error
            .split_once("temporary remote file may remain: ")
            .unwrap()
            .1;
        assert!(retained.starts_with('/') && !retained[1..].contains('/'));
        assert_eq!(
            fs::read(fixture.root.join(&retained[1..])).unwrap(),
            payload
        );
        fs::remove_file(&inject).unwrap();
        fs::remove_file(&signal).unwrap();
        independent
            .download("/source.bin", &downloaded, &AtomicBool::new(false))
            .unwrap();
        assert_eq!(fs::read(&downloaded).unwrap(), payload);
        independent.delete(retained, false).unwrap();
        let mut retry = Client::connect(&config).unwrap();
        retry
            .upload(&source, remote, &AtomicBool::new(false))
            .unwrap();
        assert_eq!(fs::read(&destination).unwrap(), payload);
        retry.close().unwrap();
        println!(
            "SFTP_COMMIT_ADMISSION_CANCEL exists={exists} ms={:.3}",
            elapsed.as_secs_f64() * 1000.
        );
    }
    for fail_replace in [false, true] {
        fs::write(&destination, previous).unwrap();
        let mut client = Client::connect(&config).unwrap();
        let inject = fixture.root.join("inject-commit-rename-stall");
        let signal = fixture.root.join("commit-rename-started");
        fs::write(&inject, b"1").unwrap();
        if fail_replace {
            fs::write(fixture.root.join("inject-commit-replace-failure"), b"1").unwrap();
        }
        let cancel = AtomicBool::new(false);
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !signal.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                cancel.store(true, Ordering::Relaxed);
            });
            client.upload(&source, remote, &cancel)
        });
        assert!(signal.exists());
        assert!(cancel.load(Ordering::Relaxed));
        assert!(client.backend.is_some());
        if fail_replace {
            assert!(result.is_err());
            assert_eq!(fs::read(&destination).unwrap(), previous);
        } else {
            result.unwrap();
            assert_eq!(fs::read(&destination).unwrap(), payload);
        }
        fs::remove_file(&inject).unwrap();
        fs::remove_file(&signal).unwrap();
        assert_eq!(
            fs::read_dir(&fixture.root)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".ndr-transfer-"))
                .count(),
            0
        );
        client.close().unwrap();
        println!("SFTP_COMMIT_BOUNDARY fail_replace={fail_replace} verified=true");
    }
    independent.close().unwrap();
}

#[test]
#[ignore = "owned localhost SFTP with intentionally stalled post-transfer verification"]
fn owned_sftp_stalled_upload_verification_cancellation() {
    let payload: Vec<u8> = (0..65536u32).map(|i| (i % 251) as u8).collect();
    for (resume, phase) in [
        (false, "stat"),
        (false, "setstat"),
        (true, "stat"),
        (true, "setstat"),
    ] {
        let fixture = Fixture::start("sftp");
        let mut config = fixture.config("sftp");
        config.fingerprint = fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
        let source = fixture.root.join("source.bin");
        let destination = fixture.root.join("upload.bin");
        let local = fixture.root.join("downloaded.bin");
        fs::write(&source, &payload).unwrap();
        let previous: &[u8] = if resume {
            &payload[..4096]
        } else {
            b"previous destination"
        };
        fs::write(&destination, previous).unwrap();
        let mut client = Client::connect(&config).unwrap();
        let mut independent = Client::connect(&config).unwrap();
        let inject = fixture.root.join(format!("inject-post-{phase}-stall"));
        let signal = fixture.root.join(format!("post-{phase}-started"));
        fs::write(&inject, b"1").unwrap();
        let cancel = AtomicBool::new(false);
        let at = std::sync::Mutex::new(None);
        let error = std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !signal.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                *at.lock().unwrap() = Some(Instant::now());
                cancel.store(true, Ordering::Relaxed);
            });
            if resume {
                client.upload_resume(&source, "/upload.bin", &cancel)
            } else {
                client.upload(&source, "/upload.bin", &cancel)
            }
        })
        .unwrap_err();
        let elapsed = at.lock().unwrap().unwrap().elapsed();
        assert!(signal.exists(), "server did not reach {phase}");
        assert!(error.contains("cancelled"), "{resume} {phase}: {error}");
        assert!(
            elapsed < Duration::from_millis(1000),
            "{resume} {phase}: {elapsed:?}"
        );
        assert!(
            client.backend.is_none(),
            "abandoned request must retire session"
        );
        fs::remove_file(&inject).unwrap();
        if resume {
            // Resume is explicitly in-place, not a transactional upload.
            // Cancellation must not truncate already transferred bytes.
            assert_eq!(fs::read(&destination).unwrap(), payload);
        } else {
            assert_eq!(fs::read(&destination).unwrap(), previous);
            let retained = error
                .split_once("temporary remote file may remain: ")
                .expect("recovery path")
                .1;
            assert!(retained.starts_with('/') && !retained[1..].contains('/'));
            assert_eq!(
                fs::read(fixture.root.join(&retained[1..])).unwrap(),
                payload
            );
        }
        independent
            .download("/source.bin", &local, &AtomicBool::new(false))
            .unwrap();
        assert_eq!(fs::read(&local).unwrap(), payload);
        independent.close().unwrap();
        let mut retry = Client::connect(&config).unwrap();
        retry
            .upload(&source, "/upload.bin", &AtomicBool::new(false))
            .unwrap();
        assert_eq!(fs::read(&destination).unwrap(), payload);
        retry.close().unwrap();
        println!(
            "SFTP_VERIFY_CANCEL resume={resume} phase={phase} ms={:.3}",
            elapsed.as_secs_f64() * 1000.
        );
    }
}

#[test]
#[ignore = "owned localhost SFTP with intentionally stalled admission responses"]
fn owned_sftp_stalled_preparation_cancellation() {
    let fixture = Fixture::start("sftp");
    let mut config = fixture.config("sftp");
    config.fingerprint = fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
    let payload = vec![0x5a; 65536];
    let source = fixture.root.join("source.bin");
    let local = fixture.root.join("local.bin");
    fs::write(&source, &payload).unwrap();
    fs::write(fixture.root.join("stalled-stat.bin"), b"partial").unwrap();
    fs::write(fixture.root.join("stalled-open.bin"), b"partial").unwrap();
    fs::write(fixture.root.join("upload.bin"), b"old destination").unwrap();
    let mut other = Client::connect(&config).unwrap();
    for (mode, marker) in [
        ("download-stat", "stall-stat-started"),
        ("download-open", "stall-open-started"),
        ("resume-download-stat", "stall-stat-started"),
        ("resume-upload-stat", "stall-stat-started"),
        ("resume-upload-open", "stall-open-started"),
        ("upload-open", "stall-open-started"),
    ] {
        let mut client = Client::connect(&config).unwrap();
        fs::write(&local, b"original local").unwrap();
        let signal = fixture.root.join(marker);
        let _ = fs::remove_file(&signal);
        if mode == "upload-open" {
            fs::write(fixture.root.join("inject-open-stall"), b"1").unwrap();
        }
        let cancel = AtomicBool::new(false);
        let at = std::sync::Mutex::new(None);
        let error = std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(4);
                while !signal.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                *at.lock().unwrap() = Some(Instant::now());
                cancel.store(true, Ordering::Relaxed);
            });
            match mode {
                "download-stat" => client.download("/stalled-stat.bin", &local, &cancel),
                "download-open" => client.download("/stalled-open.bin", &local, &cancel),
                "resume-download-stat" => {
                    client.download_resume("/stalled-stat.bin", &local, &cancel)
                }
                "resume-upload-stat" => client.upload_resume(&source, "/stalled-stat.bin", &cancel),
                "resume-upload-open" => client.upload_resume(&source, "/stalled-open.bin", &cancel),
                _ => client.upload(&source, "/upload.bin", &cancel),
            }
            .unwrap_err()
        });
        let elapsed = at.lock().unwrap().unwrap().elapsed();
        assert!(signal.exists(), "{mode}: no server admission request");
        assert!(error.contains("cancelled"), "{mode}: {error}");
        assert!(elapsed < Duration::from_millis(1000), "{mode}: {elapsed:?}");
        assert!(
            client.backend.is_none(),
            "{mode}: pending request must retire session"
        );
        assert_eq!(fs::read(&local).unwrap(), b"original local");
        assert_eq!(
            fs::read(fixture.root.join("stalled-stat.bin")).unwrap(),
            b"partial"
        );
        assert_eq!(
            fs::read(fixture.root.join("stalled-open.bin")).unwrap(),
            b"partial"
        );
        assert_eq!(
            fs::read(fixture.root.join("upload.bin")).unwrap(),
            b"old destination"
        );
        if mode == "upload-open" {
            fs::remove_file(fixture.root.join("inject-open-stall")).unwrap();
            assert!(
                error.contains("temporary remote file may remain:"),
                "{error}"
            );
        }
        println!(
            "SFTP_PREPARATION_CANCEL mode={mode} ms={:.3}",
            elapsed.as_secs_f64() * 1000.
        );
        assert_eq!(other.pwd().unwrap(), "/");
        other
            .download("/source.bin", &local, &AtomicBool::new(false))
            .unwrap();
        assert_eq!(fs::read(&local).unwrap(), payload);
    }
    let mut retry = Client::connect(&config).unwrap();
    retry
        .upload(&source, "/upload.bin", &AtomicBool::new(false))
        .unwrap();
    assert_eq!(fs::read(fixture.root.join("upload.bin")).unwrap(), payload);
    retry.close().unwrap();
    other.close().unwrap();
}

#[test]
#[ignore = "owned localhost SFTP with intentionally stalled payload responses"]
fn owned_sftp_stalled_payload_cancellation() {
    let fixture = Fixture::start("sftp");
    let mut config = fixture.config("sftp");
    config.fingerprint = fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
    let bytes = vec![0x5a; 1024 * 1024];
    let source = fixture.root.join("local-source.bin");
    let destination = fixture.root.join("local-destination.bin");
    fs::write(&source, &bytes).unwrap();
    fs::write(&destination, b"original local").unwrap();
    fs::write(fixture.root.join("stalled-read.bin"), &bytes).unwrap();
    fs::write(
        fixture.root.join("upload-destination.bin"),
        b"original remote",
    )
    .unwrap();
    let mut client = Client::connect(&config).unwrap();
    let mut independent = Client::connect(&config).unwrap();
    let cancel = AtomicBool::new(false);
    for upload in [false, true] {
        cancel.store(false, Ordering::Relaxed);
        let signal = fixture.root.join(if upload {
            "stall-write-started"
        } else {
            "stall-read-started"
        });
        if upload {
            fs::write(fixture.root.join("inject-write-stall"), b"1").unwrap();
        }
        let cancel_started = std::sync::Mutex::new(None);
        let error = std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(4);
                while !signal.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                *cancel_started.lock().unwrap() = Some(Instant::now());
                cancel.store(true, Ordering::Relaxed);
            });
            if upload {
                client.upload(&source, "/upload-destination.bin", &cancel)
            } else {
                client.download("/stalled-read.bin", &destination, &cancel)
            }
            .unwrap_err()
        });
        let elapsed = cancel_started.lock().unwrap().unwrap().elapsed();
        assert!(
            signal.exists(),
            "real payload request must precede cancellation"
        );
        assert!(error.contains("cancelled"), "{error}");
        assert!(
            elapsed < Duration::from_millis(1000),
            "cancel took {elapsed:?}"
        );
        assert!(
            client.backend.is_none(),
            "outstanding request must invalidate only this session"
        );
        assert_eq!(fs::read(&destination).unwrap(), b"original local");
        assert_eq!(
            fs::read(fixture.root.join("upload-destination.bin")).unwrap(),
            b"original remote"
        );
        if upload {
            fs::remove_file(fixture.root.join("inject-write-stall")).unwrap();
            assert!(
                error.contains("temporary remote file may remain:"),
                "{error}"
            );
        }
        println!(
            "SFTP_STALLED_CANCEL upload={upload} ms={:.3}",
            elapsed.as_secs_f64() * 1000.
        );
        cancel.store(false, Ordering::Relaxed);
        independent
            .download("/local-source.bin", &destination, &cancel)
            .unwrap();
        assert_eq!(fs::read(&destination).unwrap(), bytes);
        fs::write(&destination, b"original local").unwrap();
        client = Client::connect(&config).unwrap();
    }
    client
        .upload(&source, "/upload-destination.bin", &cancel)
        .unwrap();
    assert_eq!(
        fs::read(fixture.root.join("upload-destination.bin")).unwrap(),
        bytes
    );
    client.close().unwrap();
    independent.close().unwrap();
}

#[test]
#[ignore = "owned localhost integration; requires Python, pyftpdlib, paramiko, cryptography and pyOpenSSL"]
fn batch731_ftp_upload_rejects_truncated_acknowledged_data() {
    let fixture = Fixture::start("ftp");
    let mut client = Client::connect(&fixture.config("ftp")).unwrap();
    let source = fixture.root.join("source");
    fs::write(&source, b"new verified bytes").unwrap();
    fs::write(fixture.root.join("destination"), b"original").unwrap();
    fs::write(fixture.root.join("truncate-next-upload"), b"").unwrap();
    let error = client
        .upload(&source, "/destination", &AtomicBool::new(false))
        .unwrap_err();
    assert!(error.contains("size verification failed"), "{error}");
    assert_eq!(
        fs::read(fixture.root.join("destination")).unwrap(),
        b"original"
    );
    assert_eq!(fs::read(source).unwrap(), b"new verified bytes");
}

#[test]
#[ignore = "owned localhost integration; requires Python, pyftpdlib, paramiko, cryptography and pyOpenSSL"]
fn owned_navigation_fixture() {
    for protocol in ["ftp", "sftp"] {
        let fixture = Fixture::start(protocol);
        let mut config = fixture.config(protocol);
        if protocol == "sftp" {
            let error: serde_json::Value =
                serde_json::from_str(&Client::connect(&config).err().unwrap()).unwrap();
            config.fingerprint = error["candidate"].as_str().unwrap().into();
        }
        let mut client = Client::connect(&config).unwrap();
        let home = client.pwd().unwrap();
        client
            .mkdir(&format!("{}/sub", home.trim_end_matches('/')))
            .unwrap();
        fs::write(fixture.root.join("note.txt"), b"x").unwrap();
        let entries = client.list(&home).unwrap();
        let note = entries
            .iter()
            .find(|e| e.name == "note.txt")
            .expect("listed");
        assert!(
            note.modified.is_some_and(|t| t > 1_600_000_000),
            "{protocol}: listing carries the modification time"
        );
        let (inside, rejected) = client.change_directory(&home, "sub").unwrap();
        assert!(
            inside.ends_with("/sub") && rejected.is_none(),
            "{protocol}: {inside}"
        );
        let (back, _) = client
            .change_directory(&inside, if protocol == "ftp" { ".." } else { &home })
            .unwrap();
        assert_eq!(back.trim_end_matches('/'), home.trim_end_matches('/'));
        if protocol == "ftp" {
            // C# NavigateAsync: even after a refused CWD, reads PWD and shows the reply text in the status line.
            let (still, rejected) = client.change_directory(&back, "missing").unwrap();
            assert_eq!(still, back);
            assert!(rejected.is_some());
        } else {
            assert!(client.change_directory(&back, "missing").is_err());
        }
        let _ = client.close();
    }
}

#[test]
#[ignore = "requires an owned localhost FTP server"]
fn batch6301_cancelled_ftp_listing_is_drained_but_not_published() {
    let fixture = Fixture::start("ftp");
    let mut client = Client::connect_for_browse(&fixture.config("ftp")).unwrap();
    let home = client.pwd().unwrap();
    fs::write(fixture.root.join("note.txt"), b"owned").unwrap();
    let gate = fixture.root.join("pause-next-list");
    let entered = fixture.root.join("list-entered");
    fs::write(&gate, b"owned pause").unwrap();
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let signal = cancel.clone();
    let worker = std::thread::spawn(move || {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while !entered.exists() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let saw = entered.exists();
        signal.store(true, Ordering::Relaxed);
        fs::remove_file(gate).unwrap();
        saw
    });
    let epoch = client.browse_epoch();
    let result = client.list_for_browse(&home, &cancel);
    assert!(worker.join().unwrap(), "fixture did not enter MLSD");
    assert!(result.unwrap_err().contains("cancelled"));
    assert_eq!(client.browse_epoch(), epoch);
    assert!(client.backend.is_some());
    cancel.store(false, Ordering::Relaxed);
    let rows = client.list_for_browse(&home, &cancel).unwrap();
    assert!(rows.iter().any(|r| r.name == "note.txt"));
    println!("FTP_LIST_CANCEL_PASS same connection, next listing valid");
}

#[test]
#[ignore = "owned localhost integration; requires Python pyftpdlib and paramiko"]
fn owned_browse_reconnect_fixture() {
    let cancel = AtomicBool::new(false);
    for protocol in ["ftp", "sftp"] {
        let fixture = Fixture::start(protocol);
        let mut config = fixture.config(protocol);
        if protocol == "sftp" {
            config.fingerprint =
                fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
        }
        let mut client = Client::connect_for_browse(&config).unwrap();
        let home = client.pwd().unwrap();
        fs::write(fixture.root.join("note.txt"), b"x").unwrap();
        let sub = format!("{}/sub", home.trim_end_matches('/'));
        client.mkdir(&sub).unwrap();
        let (inside, _) = client.change_directory(&home, &sub).unwrap();
        let epoch = client.browse_epoch();
        if protocol == "ftp" {
            fs::write(fixture.root.join("drop-next-pwd"), b"x").unwrap();
        } else {
            client.invalidate();
        }
        let rows = client.list_for_browse(&home, &cancel).unwrap();
        assert!(rows.iter().any(|r| r.name == "note.txt"), "{protocol}");
        assert_eq!(client.browse_epoch(), epoch + 1);
        if protocol == "ftp" {
            assert_eq!(client.pwd().unwrap(), inside);
        }
        let epoch = client.browse_epoch();
        assert!(
            client
                .list_for_browse(&format!("{}/missing", home.trim_end_matches('/')), &cancel)
                .is_err()
        );
        assert_eq!(client.browse_epoch(), epoch);
        client.invalidate();
        assert!(
            client
                .mkdir(&format!("{}/never-replay", home.trim_end_matches('/')))
                .is_err()
        );
        assert!(!fixture.root.join("never-replay").exists());
        if protocol == "sftp" {
            client.browse_config.as_mut().unwrap().0.fingerprint =
                format!("SHA256:{}", STANDARD_NO_PAD.encode([0u8; 32]));
            assert!(
                client
                    .list_for_browse(&home, &cancel)
                    .unwrap_err()
                    .contains("host_key_mismatch")
            );
            assert!(client.backend.is_none());
        } else {
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            let epoch = client.browse_epoch();
            assert!(client.list_for_browse(&home, &cancel).is_err());
            assert_eq!(client.browse_epoch(), epoch);
            cancel.store(false, std::sync::atomic::Ordering::SeqCst);
            client.disable_browse_reconnect();
            assert!(client.list_for_browse(&home, &cancel).is_err());
        }
    }
}

#[test]
#[ignore = "owned localhost FTPS integration; requires Python pyftpdlib and pyOpenSSL"]
fn owned_ftps_browse_reconnect_fixture() {
    let fixture = Fixture::start("ftps");
    let mut config = fixture.config("ftps");
    config.host = "localhost".into();
    let cert = native_tls::Certificate::from_pem(
        &fs::read(fixture.root.join("fixture-cert.pem")).unwrap(),
    )
    .unwrap();
    let mut builder = native_tls::TlsConnector::builder();
    builder.add_root_certificate(cert);
    let tls = builder.build().unwrap();
    let connect = |config: &Config| -> Result<Client, String> {
        let ftp = Ftp::connect(
            config,
            socket(&config.host, config.port)?,
            encoding_rs::UTF_8,
            Some(tls.clone()),
        )?;
        Ok(Client {
            backend: Some(Backend::Ftp(Box::new(ftp))),
            warnings: Vec::new(),
            browse_config: None,
            browse_epoch: 0,
            browse_cwd: None,
        })
    };
    let cancel = AtomicBool::new(false);
    fs::write(fixture.root.join("note.txt"), b"TLS reconnect").unwrap();
    for passive in [true, false] {
        config.passive = passive;
        let mut client = connect(&config).unwrap();
        client.browse_config = Some(BrowseConfig(config.clone()));
        let home = client.pwd().unwrap();
        let sub = format!("{}/tls-{}", home.trim_end_matches('/'), passive);
        client.mkdir(&sub).unwrap();
        let (inside, rejected) = client.change_directory(&home, &sub).unwrap();
        assert!(rejected.is_none());
        let epoch = client.browse_epoch();
        fs::write(fixture.root.join("drop-next-pwd"), b"x").unwrap();
        let rows = client
            .list_for_browse_with_connect(&home, &cancel, connect)
            .unwrap();
        assert!(rows.iter().any(|r| r.name == "note.txt"));
        assert_eq!(client.browse_epoch(), epoch + 1);
        assert_eq!(client.pwd().unwrap(), inside);
        // The production connector cannot trust the test-only root.
        client.invalidate();
        assert!(client.list_for_browse(&home, &cancel).is_err());
        assert!(client.backend.is_none());
    }
}

#[test]
#[ignore = "owned localhost Ed25519 and encrypted ECDSA integration; requires Python paramiko and cryptography"]
fn owned_sftp_key_fixture() {
    let fixture = Fixture::start("sftp-ed25519");
    let mut config = fixture.config("sftp-ed25519");
    config.password = "unused-password-must-not-authenticate".into();
    config.private_key = fixture.root.join("user-ed25519-key");
    let challenge = Client::connect(&config)
        .err()
        .expect("unknown Ed25519 host must require approval");
    let challenge: serde_json::Value = serde_json::from_str(&challenge)
        .unwrap_or_else(|_| panic!("Expected Ed25519 host challenge, got {challenge}"));
    assert_eq!(challenge["kind"], "unknown_host_key");
    let candidate = challenge["candidate"].as_str().unwrap();
    assert_eq!(
        candidate,
        fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap()
    );
    assert!(
        !fixture.root.join("auth.log").exists(),
        "host verification must precede public-key authentication"
    );
    config.fingerprint = format!("SHA256:{}", STANDARD_NO_PAD.encode([0u8; 32]));
    let mismatch = Client::connect(&config).err().unwrap();
    assert!(mismatch.contains("host_key_mismatch"));
    assert!(!fixture.root.join("auth.log").exists());
    config.fingerprint = candidate.into();
    for (name, passphrase) in [
        ("user-ed25519-key", ""),
        ("user-ecdsa-encrypted-pem", "owned-key-passphrase"),
        ("user-ecdsa-encrypted-openssh", "owned-key-passphrase"),
    ] {
        config.private_key = fixture.root.join(name);
        config.key_passphrase = passphrase.into();
        let mut client = Client::connect(&config)
            .unwrap_or_else(|error| panic!("Key fixture {name} failed: {error}"));
        let source = fixture.root.join("key-source");
        let output = fixture.root.join("key-output");
        fs::write(&source, "키 인증 전송".as_bytes()).unwrap();
        let cancel = AtomicBool::new(false);
        client.upload(&source, "/키 인증.txt", &cancel).unwrap();
        client.download("/키 인증.txt", &output, &cancel).unwrap();
        assert_eq!(fs::read(&output).unwrap(), "키 인증 전송".as_bytes());
        client.delete("/키 인증.txt", false).unwrap();
        client.close().unwrap();
    }
    let passwords_before = fs::read_to_string(fixture.root.join("auth.log"))
        .unwrap()
        .lines()
        .filter(|line| *line == "password-auth")
        .count();
    config.key_passphrase = "incorrect-private-key-secret".into();
    let error = Client::connect(&config)
        .err()
        .expect("wrong key passphrase must fail");
    assert!(!error.contains("incorrect-private-key-secret"));
    assert!(!error.contains("unused-password-must-not-authenticate"));
    assert_eq!(
        fs::read_to_string(fixture.root.join("auth.log"))
            .unwrap()
            .lines()
            .filter(|line| *line == "password-auth")
            .count(),
        passwords_before,
        "an unreadable private key must not fall back to password authentication"
    );
}

/// Original FTP queue FUN_00467f0c (+0x40 resume, REST + RETR/STOR, SFTP seek) and FUN_00467dfc (overwrite if newer = time comparison).
#[test]
#[ignore = "owned localhost FTP/FTPS/SFTP two-session large transfer soak"]
fn owned_ftp_stalled_completion_cancellation() {
    let only = std::env::var("NDR_FTP_COMPLETION_PROTOCOL").ok();
    let payload: Vec<u8> = (0..300_000u32)
        .map(|i| (i.wrapping_mul(19) % 251) as u8)
        .collect();
    for (protocol, passive) in [
        ("ftp", true),
        ("ftp", false),
        ("ftp-euc-kr", true),
        ("ftp-euc-kr", false),
        ("ftps", true),
        ("ftps", false),
        ("ftps-euc-kr", true),
        ("ftps-euc-kr", false),
    ] {
        if only.as_deref().is_some_and(|p| p != protocol) {
            continue;
        }
        let fixture = Fixture::start(protocol);
        let mut config = fixture.config(protocol);
        config.passive = passive;
        let tls = if protocol.starts_with("ftps") {
            config.host = "localhost".into();
            let cert = native_tls::Certificate::from_pem(
                &fs::read(fixture.root.join("fixture-cert.pem")).unwrap(),
            )
            .unwrap();
            let mut builder = native_tls::TlsConnector::builder();
            builder.add_root_certificate(cert);
            Some(builder.build().unwrap())
        } else {
            None
        };
        let connect = || {
            if let Some(tls) = &tls {
                let encoding = if protocol.ends_with("-euc-kr") {
                    encoding_rs::EUC_KR
                } else {
                    encoding_rs::UTF_8
                };
                let ftp = Ftp::connect(
                    &config,
                    socket(&config.host, config.port).unwrap(),
                    encoding,
                    Some(tls.clone()),
                )
                .unwrap();
                Client {
                    backend: Some(Backend::Ftp(Box::new(ftp))),
                    warnings: Vec::new(),
                    browse_config: None,
                    browse_epoch: 0,
                    browse_cwd: None,
                }
            } else {
                Client::connect(&config).unwrap()
            }
        };
        let src = fixture.root.join("source.bin");
        let dst = fixture.root.join("downloaded.bin");
        let remote = fixture.root.join("size-stall.bin");
        let marker = fixture.root.join("inject-ftp-reply-stall");
        let started = fixture.root.join("ftp-reply-started");
        let release = fixture.root.join("ftp-reply-release");
        fs::write(&src, &payload).unwrap();
        let mut independent = connect();
        for (mode, phase) in [
            ("download", "RETR"),
            ("upload", "STOR"),
            ("upload-size", "temporary-size"),
            ("admission", "destination-size"),
            ("resume-download", "RETR"),
            ("resume-upload", "STOR"),
        ] {
            let mut client = connect();
            let uploading = mode.contains("upload") || mode == "admission";
            let resume = mode.starts_with("resume-");
            let old_local = if resume && !uploading {
                &payload[..4096]
            } else {
                b"old local destination".as_slice()
            };
            let old_remote = if uploading {
                if resume {
                    &payload[..4096]
                } else {
                    b"old remote destination".as_slice()
                }
            } else {
                &payload[..]
            };
            fs::write(&dst, old_local).unwrap();
            fs::write(&remote, old_remote).unwrap();
            let _ = fs::remove_file(&started);
            let _ = fs::remove_file(&release);
            fs::write(&marker, phase).unwrap();
            let cancel = AtomicBool::new(false);
            let at = std::sync::Mutex::new(None);
            let result = std::thread::scope(|scope| {
                scope.spawn(|| {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !started.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    *at.lock().unwrap() = Some(Instant::now());
                    cancel.store(true, Ordering::Relaxed);
                });
                match mode {
                    "download" => client.download("/size-stall.bin", &dst, &cancel),
                    "resume-download" => client.download_resume("/size-stall.bin", &dst, &cancel),
                    "resume-upload" => client.upload_resume(&src, "/size-stall.bin", &cancel),
                    _ => client.upload(&src, "/size-stall.bin", &cancel),
                }
            });
            let elapsed = at.lock().unwrap().unwrap().elapsed();
            // Always release the owned server before checking outcomes.
            fs::write(&release, b"1").unwrap();
            let error = result.unwrap_err();
            assert!(
                started.exists(),
                "{protocol} {mode}: stall not reached: {error}"
            );
            assert!(error.contains("cancelled"), "{protocol} {mode}: {error}");
            assert!(
                elapsed < Duration::from_secs(1),
                "{protocol} {mode}: {elapsed:?}"
            );
            assert!(
                client.backend.is_none(),
                "{protocol} {mode}: interrupted session retained"
            );
            if uploading {
                assert_eq!(fs::read(&dst).unwrap(), old_local);
                if resume {
                    assert!(
                        fs::read(&remote).unwrap() == payload,
                        "{protocol} {passive} {mode}: resumed remote payload"
                    );
                } else {
                    assert_eq!(fs::read(&remote).unwrap(), old_remote);
                    let retained = error
                        .split_once("temporary remote file may remain: ")
                        .expect("retained stage path")
                        .1;
                    assert!(retained.starts_with('/') && !retained[1..].contains('/'));
                    let actual = fs::read(fixture.root.join(&retained[1..])).unwrap();
                    assert!(
                        actual == payload,
                        "{protocol} {passive} {mode}: staged payload differs length {} expected {}",
                        actual.len(),
                        payload.len()
                    );
                    independent.delete(retained, false).unwrap();
                }
            } else {
                assert!(
                    fs::read(&remote).unwrap() == payload,
                    "{protocol} {passive} {mode}: remote source changed"
                );
                assert!(
                    fs::read(&dst).unwrap() == if resume { &payload[..] } else { old_local },
                    "{protocol} {passive} {mode}: local output changed"
                );
            }
            assert!(
                fs::read(&src).unwrap() == payload,
                "{protocol} {passive} {mode}: local source changed"
            );
            assert_eq!(independent.pwd().unwrap(), "/");
            let mut retry = connect();
            if uploading {
                retry
                    .upload(&src, "/size-stall.bin", &AtomicBool::new(false))
                    .unwrap();
            } else {
                retry
                    .download("/size-stall.bin", &dst, &AtomicBool::new(false))
                    .unwrap();
            }
            retry.close().unwrap();
            let actual = fs::read(if uploading { &remote } else { &dst }).unwrap();
            assert!(
                actual == payload,
                "{protocol} {passive} {mode}: retry payload differs length {}",
                actual.len()
            );
            println!(
                "FTP_COMPLETION_CANCEL {protocol} passive={passive} mode={mode} elapsed_ms={:.3}",
                elapsed.as_secs_f64() * 1000.
            );
        }
        independent.close().unwrap();
    }
}

#[test]
#[ignore = "owned localhost IPv4/IPv6 FTP and FTPS incomplete reply fixture"]
fn owned_ftp_ipv6_truncated_reply_fixture() {
    let cancel = AtomicBool::new(false);
    let payload: Vec<u8> = (0..300_000u32)
        .map(|i| (i.wrapping_mul(13) % 251) as u8)
        .collect();
    for protocol in ["ftp", "ftp-ipv6", "ftps"] {
        let fixture = Fixture::start(protocol);
        let mut config = fixture.config(protocol);
        let tls = if protocol == "ftps" {
            config.host = "localhost".into();
            let cert = native_tls::Certificate::from_pem(
                &fs::read(fixture.root.join("fixture-cert.pem")).unwrap(),
            )
            .unwrap();
            let mut builder = native_tls::TlsConnector::builder();
            builder.add_root_certificate(cert);
            Some(builder.build().unwrap())
        } else {
            None
        };
        let source = fixture.root.join("local-source");
        let destination = fixture.root.join("local-destination");
        let marker = fixture.root.join("truncate-next-transfer-reply");
        let remote = fixture.root.join("remote-payload.bin");
        let sentinel = fixture.root.join("sentinel");
        fs::write(&source, &payload).unwrap();
        fs::write(&sentinel, b"untouched").unwrap();
        for passive in [true, false] {
            config.passive = passive;
            let connect = || {
                if let Some(tls) = &tls {
                    let ftp = Ftp::connect(
                        &config,
                        socket(&config.host, config.port).unwrap(),
                        encoding_rs::UTF_8,
                        Some(tls.clone()),
                    )
                    .unwrap();
                    Client {
                        backend: Some(Backend::Ftp(Box::new(ftp))),
                        warnings: Vec::new(),
                        browse_config: None,
                        browse_epoch: 0,
                        browse_cwd: None,
                    }
                } else {
                    Client::connect(&config).unwrap()
                }
            };
            let mut independent = connect();
            independent
                .upload(&source, "/remote-payload.bin", &cancel)
                .unwrap();
            assert_eq!(fs::read(&remote).unwrap(), payload);
            independent
                .download("/remote-payload.bin", &destination, &cancel)
                .unwrap();
            assert_eq!(fs::read(&destination).unwrap(), payload);
            assert!(
                independent
                    .list("/")
                    .unwrap()
                    .iter()
                    .any(|entry| entry.name == "remote-payload.bin")
            );
            fs::write(&destination, b"old local").unwrap();
            fs::write(&marker, b"1").unwrap();
            let mut client = connect();
            let error = client
                .download("/remote-payload.bin", &destination, &cancel)
                .unwrap_err();
            assert!(!marker.exists(), "{protocol} passive={passive}: {error}");
            assert!(client.backend.is_none());
            assert_eq!(fs::read(&destination).unwrap(), b"old local");
            assert_eq!(fs::read(&remote).unwrap(), payload);
            fs::write(&remote, b"old remote").unwrap();
            fs::write(&marker, b"1").unwrap();
            let mut client = connect();
            let error = client
                .upload(&source, "/remote-payload.bin", &cancel)
                .unwrap_err();
            assert!(!marker.exists(), "{protocol} passive={passive}: {error}");
            assert!(client.backend.is_none());
            assert_eq!(fs::read(&remote).unwrap(), b"old remote");
            assert_eq!(fs::read(&source).unwrap(), payload);
            let retained = error
                .split_once("temporary remote file may remain: ")
                .unwrap()
                .1;
            assert!(retained.starts_with('/') && !retained[1..].contains('/'));
            assert_eq!(
                fs::read(fixture.root.join(&retained[1..])).unwrap(),
                payload
            );
            independent.delete(retained, false).unwrap();
            independent
                .upload(&source, "/remote-payload.bin", &cancel)
                .unwrap();
            independent
                .download("/remote-payload.bin", &destination, &cancel)
                .unwrap();
            assert_eq!(fs::read(&destination).unwrap(), payload);
            assert_eq!(fs::read(&sentinel).unwrap(), b"untouched");
            independent.close().unwrap();
            println!(
                "FTP_TRUNCATED_REPLY {protocol} passive={passive} originals=preserved retry=verified"
            );
        }
    }
}

#[test]
#[ignore = "owned localhost FTP/FTPS/SFTP two-session large transfer soak"]
fn owned_two_session_large_transfer_soak() {
    let cancel = AtomicBool::new(false);
    let mib = std::env::var("NDR_REMOTE_SOAK_MIB")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(8)
        .clamp(1, 64);
    let rounds = std::env::var("NDR_REMOTE_SOAK_ROUNDS")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(3)
        .clamp(1, 16);
    let payload: Vec<u8> = (0..mib * 1024 * 1024u32)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 12)) % 251) as u8)
        .collect();
    let only = std::env::var("NDR_REMOTE_SOAK_PROTOCOL").ok();
    if let Some(value) = &only {
        assert!(["ftp", "ftps", "sftp"].contains(&value.as_str()));
    }
    for protocol in ["ftp", "ftps", "sftp"] {
        if only.as_deref().is_some_and(|p| p != protocol) {
            continue;
        }
        let fixture = Fixture::start(protocol);
        let mut config = fixture.config(protocol);
        let tls = if protocol == "ftps" {
            config.host = "localhost".into();
            let cert = native_tls::Certificate::from_pem(
                &fs::read(fixture.root.join("fixture-cert.pem")).unwrap(),
            )
            .unwrap();
            let mut builder = native_tls::TlsConnector::builder();
            builder.add_root_certificate(cert);
            Some(builder.build().unwrap())
        } else {
            None
        };
        if protocol == "sftp" {
            config.fingerprint =
                fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
        }
        let connect = || {
            if let Some(tls) = &tls {
                let ftp = Ftp::connect(
                    &config,
                    socket(&config.host, config.port).unwrap(),
                    encoding_rs::UTF_8,
                    Some(tls.clone()),
                )
                .unwrap();
                Client {
                    backend: Some(Backend::Ftp(Box::new(ftp))),
                    warnings: Vec::new(),
                    browse_config: None,
                    browse_epoch: 0,
                    browse_cwd: None,
                }
            } else {
                Client::connect(&config).unwrap()
            }
        };
        let mut first = connect();
        let mut second = connect();
        let home = first.pwd().unwrap();
        assert_eq!(home, second.pwd().unwrap());
        let source = fixture.root.join("soak-source");
        let output_a = fixture.root.join("soak-output-a");
        let output_b = fixture.root.join("soak-output-b");
        fs::write(&source, &payload).unwrap();
        let start = Instant::now();
        for round in 0..rounds {
            let a = format!("/session-a-{round}");
            let b = format!("/session-b-{round}");
            // Independent real protocol sessions execute at the same
            // time, rather than alternating on one test thread.
            std::thread::scope(|scope| {
                let pending = scope.spawn(|| first.upload(&source, &a, &cancel));
                second.upload(&source, &b, &cancel).unwrap();
                pending.join().unwrap().unwrap();
            });
            assert!(
                first
                    .list(&home)
                    .unwrap()
                    .iter()
                    .any(|r| r.name == b.trim_start_matches('/'))
            );
            std::thread::scope(|scope| {
                let pending = scope.spawn(|| second.download(&a, &output_a, &cancel));
                first.download(&b, &output_b, &cancel).unwrap();
                pending.join().unwrap().unwrap();
            });
            assert_eq!(fs::read(&output_a).unwrap(), payload);
            assert_eq!(fs::read(&output_b).unwrap(), payload);
            fs::remove_file(&output_a).unwrap();
            fs::remove_file(&output_b).unwrap();
            first.delete(&a, false).unwrap();
            second.delete(&b, false).unwrap();
        }
        // Abort a real download after its first reported bytes.
        // A pre-existing destination must remain exactly unchanged.
        let interrupted = "/interrupted-download";
        first.upload(&source, interrupted, &cancel).unwrap();
        fs::write(&output_a, b"existing local destination").unwrap();
        let abort = AtomicBool::new(false);
        let failure = second.download_reporting(interrupted, &output_a, &abort, &mut |_| {
            abort.store(true, Ordering::Relaxed);
        });
        assert!(failure.is_err());
        assert_eq!(fs::read(&output_a).unwrap(), b"existing local destination");
        assert_eq!(
            first.pwd().unwrap(),
            home,
            "one failed session must not affect the other"
        );
        // FTP cancellation invalidates its command channel. Use a
        // new session for retry; also exercise a new SSH session.
        let _ = second.close();
        second = connect();
        second.download(interrupted, &output_a, &cancel).unwrap();
        assert_eq!(fs::read(&output_a).unwrap(), payload);
        fs::remove_file(&output_a).unwrap();
        // An abruptly closed TLS data connection can leave a Windows
        // server holding the read handle during its shutdown. This
        // does not invalidate the successful retry or permit us to
        // ignore a failed remote deletion. Report that separately,
        // and remove only this owned fixture after stopping its server.
        let deadline = Instant::now() + Duration::from_secs(2);
        let deferred = loop {
            match first.delete(interrupted, false) {
                Ok(()) => break false,
                Err(e)
                    if protocol == "ftps"
                        && e.contains("550")
                        && e.contains("Permission denied") =>
                {
                    if Instant::now() >= deadline {
                        assert_eq!(
                            fs::read(fixture.root.join("interrupted-download")).unwrap(),
                            payload
                        );
                        eprintln!("FTPS_CANCEL_CLEANUP_DEFERRED server={e}");
                        break true;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(error) => panic!("Unexpected post-cancel delete failure: {error}"),
            }
        };
        first.close().unwrap();
        assert_eq!(second.pwd().unwrap(), home);
        second.close().unwrap();
        assert_eq!(fs::read(&source).unwrap(), payload);
        println!(
            "TWO_SESSION_SOAK {protocol}: rounds={rounds} file_mib={mib} completed_mib={} cancelled_download=preserved retry=verified deferred_cleanup={deferred} elapsed_ms={:.3}",
            (4 * rounds + 2) * mib,
            start.elapsed().as_secs_f64() * 1000.0
        );
        let owned_root = fixture.root.clone();
        drop(first);
        drop(second);
        drop(fixture);
        assert!(!owned_root.exists(), "Owned network fixture cleanup failed");
    }
}

#[test]
fn resume_download_stream_preserves_prefix_on_length_mismatch_and_cancel() {
    let root = LocalTree(std::env::temp_dir().join(temp_name()));
    fs::create_dir(&root.0).unwrap();
    let path = root.0.join("partial");
    let cancel = AtomicBool::new(false);
    for payload in [
        b"prefix-short".as_slice(),
        b"prefix-longer-than-expected".as_slice(),
    ] {
        fs::write(&path, b"prefix").unwrap();
        let mut output = open_resume_local(&path, true).unwrap();
        assert!(OpenOptions::new().write(true).open(&path).is_err());
        assert!(fs::rename(&path, root.0.join("unexpected")).is_err());
        let error = resume_download_stream(
            &mut &payload[..],
            &mut output,
            6,
            Some(16),
            &cancel,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(
            error.contains("original partial length restored"),
            "{error}"
        );
        drop(output);
        assert_eq!(fs::read(&path).unwrap(), b"prefix");
    }
    let mut output = open_resume_local(&path, true).unwrap();
    let error = resume_download_stream(
        &mut &b"prefix-and-more"[..],
        &mut output,
        6,
        Some(15),
        &cancel,
        &mut |_| cancel.store(true, Ordering::Relaxed),
    )
    .unwrap_err();
    assert!(error.to_lowercase().contains("cancel"));
    drop(output);
    assert_eq!(fs::read(&path).unwrap(), b"prefix");
}

#[test]
#[ignore = "owned localhost verified resume; requires Python, pyftpdlib, paramiko, cryptography and pyOpenSSL"]
fn owned_verified_resume_prefix_fixture() {
    use crate::fsops::ConflictChoice;
    let payload: Vec<u8> = (0..300_000u32)
        .map(|i| (i.wrapping_mul(19) % 251) as u8)
        .collect();
    let offset = 170_000;
    let mut wrong = payload[..offset].to_vec();
    wrong[offset - 1] ^= 1;
    for (protocol, passive) in [
        ("ftp", true),
        ("ftp", false),
        ("ftps", true),
        ("ftps", false),
        ("sftp", true),
    ] {
        let fixture = Fixture::start(protocol);
        let mut config = fixture.config(protocol);
        config.passive = passive;
        let tls = if protocol == "ftps" {
            config.host = "localhost".into();
            let cert = native_tls::Certificate::from_pem(
                &fs::read(fixture.root.join("fixture-cert.pem")).unwrap(),
            )
            .unwrap();
            let mut builder = native_tls::TlsConnector::builder();
            builder.add_root_certificate(cert);
            Some(builder.build().unwrap())
        } else {
            None
        };
        if protocol == "sftp" {
            config.fingerprint =
                fs::read_to_string(fixture.root.join("host-fingerprint.txt")).unwrap();
        }
        let connect = || {
            if let Some(tls) = &tls {
                let ftp = Ftp::connect(
                    &config,
                    socket(&config.host, config.port).unwrap(),
                    encoding_rs::UTF_8,
                    Some(tls.clone()),
                )
                .unwrap();
                Client {
                    backend: Some(Backend::Ftp(Box::new(ftp))),
                    warnings: Vec::new(),
                    browse_config: None,
                    browse_epoch: 0,
                    browse_cwd: None,
                }
            } else {
                Client::connect(&config).unwrap()
            }
        };
        let mut client = connect();
        let cancel = AtomicBool::new(false);
        let src = fixture.root.join("local-source");
        let dst = fixture.root.join("local-partial");
        let remote_src = fixture.root.join("remote-source");
        let remote_dst = fixture.root.join("remote-partial");
        fs::write(&src, &payload).unwrap();
        fs::write(&remote_src, &payload).unwrap();
        let start = Instant::now();
        for partial in [wrong.as_slice(), &payload[..offset], &payload[..], &[]] {
            fs::write(&dst, partial).unwrap();
            fs::write(&remote_dst, partial).unwrap();
            let mut progress = Vec::new();
            let result =
                client.download_resume_reporting("/remote-source", &dst, &cancel, &mut |n| {
                    progress.push(n)
                });
            if partial == wrong.as_slice() {
                assert!(result.unwrap_err().contains("Resume prefix differs"));
                assert_eq!(fs::read(&dst).unwrap(), partial);
            } else {
                assert_eq!(result.unwrap(), payload.len() as u64);
                assert_eq!(fs::read(&dst).unwrap(), payload);
            }
            assert!(progress.windows(2).all(|v| v[0] <= v[1]));
            if client.backend.is_none() {
                client = connect();
            }
            let result = client.upload_resume(&src, "/remote-partial", &cancel);
            if partial == wrong.as_slice() {
                assert!(result.unwrap_err().contains("Resume prefix differs"));
                assert_eq!(fs::read(&remote_dst).unwrap(), partial);
            } else {
                result.unwrap();
                assert_eq!(fs::read(&remote_dst).unwrap(), payload);
            }
            assert_eq!(fs::read(&src).unwrap(), payload);
            assert_eq!(fs::read(&remote_src).unwrap(), payload);
            if client.backend.is_none() {
                client = connect();
            }
        }
        // Equal-sized but different data and oversized targets must
        // not silently fall back to overwrite through the tree UI.
        let mut equal_wrong = payload.clone();
        equal_wrong[offset] ^= 1;
        let mut oversized = payload.clone();
        oversized.push(7);
        for partial in [&equal_wrong[..], &oversized[..]] {
            fs::write(&dst, partial).unwrap();
            fs::write(&remote_dst, partial).unwrap();
            assert!(
                client
                    .download_tree_with_conflicts(
                        "/remote-source",
                        &dst,
                        &cancel,
                        &mut |_, _, _| ConflictChoice::Resume,
                        &mut |_| {}
                    )
                    .is_err()
            );
            assert_eq!(fs::read(&dst).unwrap(), partial);
            if client.backend.is_none() {
                client = connect();
            }
            assert!(
                client
                    .upload_tree_with_conflicts(
                        &src,
                        "/remote-partial",
                        &cancel,
                        &mut |_, _, _| ConflictChoice::Resume,
                        &mut |_| {}
                    )
                    .is_err()
            );
            assert_eq!(fs::read(&remote_dst).unwrap(), partial);
            if client.backend.is_none() {
                client = connect();
            }
        }
        for uploading in [false, true] {
            fs::write(&dst, &payload[..offset]).unwrap();
            fs::write(&remote_dst, &payload[..offset]).unwrap();
            let mut reports = 0;
            let mut stop = |_| {
                reports += 1;
                cancel.store(true, Ordering::Relaxed);
            };
            let result = if uploading {
                client.upload_resume_reporting(&src, "/remote-partial", &cancel, &mut stop)
            } else {
                client.download_resume_reporting("/remote-source", &dst, &cancel, &mut stop)
            };
            assert!(result.unwrap_err().to_lowercase().contains("cancel"));
            assert_eq!(reports, 1);
            assert_eq!(fs::read(&dst).unwrap(), payload[..offset]);
            assert_eq!(fs::read(&remote_dst).unwrap(), payload[..offset]);
            cancel.store(false, Ordering::Relaxed);
            if client.backend.is_none() {
                client = connect();
            }
        }
        let mut proofs = UploadedSources::default();
        client
            .upload_tree_for_move(
                &src,
                "/remote-partial",
                &cancel,
                &mut |_, _, _| ConflictChoice::Resume,
                &mut |_| {},
                &mut proofs,
            )
            .unwrap();
        assert_eq!(fs::read(&remote_dst).unwrap(), payload);
        proofs.remove_after_upload(&cancel).unwrap();
        assert!(!src.exists());
        assert_eq!(fs::read(&remote_src).unwrap(), payload);
        client.close().unwrap();
        println!(
            "VERIFIED_RESUME {protocol} passive={passive} elapsed_ms={:.3}",
            start.elapsed().as_secs_f64() * 1000.
        );
    }
}

#[test]
#[ignore = "owned localhost integration; requires Python, pyftpdlib, paramiko, cryptography and pyOpenSSL"]
fn owned_resume_fixture() {
    use crate::fsops::ConflictChoice;
    let content: Vec<u8> = (0..100_000u32).map(|i| (i * 7 % 251) as u8).collect();
    for protocol in ["ftp", "ftp-euc-kr", "sftp"] {
        let fixture = Fixture::start(protocol);
        let mut config = fixture.config(protocol);
        if protocol == "sftp" {
            let error: serde_json::Value =
                serde_json::from_str(&Client::connect(&config).err().unwrap()).unwrap();
            config.fingerprint = error["candidate"].as_str().unwrap().into();
        }
        let mut client = Client::connect(&config).unwrap();
        let home = client.pwd().unwrap();
        let remote = |name: &str| format!("{}/{name}", home.trim_end_matches('/'));
        let cancel = AtomicBool::new(false);
        let local = fixture.root.join("local");
        fs::create_dir_all(&local).unwrap();
        assert!(
            client.can_resume(),
            "{protocol}: REST/seek must be available"
        );
        // Resume download: only the first 30000 bytes exist locally.
        fs::write(fixture.root.join("big.bin"), &content).unwrap();
        fs::write(local.join("big.bin"), &content[..30_000]).unwrap();
        let mut asked = None;
        client
            .download_tree_with_conflicts(
                &remote("big.bin"),
                &local.join("big.bin"),
                &cancel,
                &mut |_, _, info| {
                    asked = Some((info.remote.size, info.can_resume, info.remote_is_source));
                    ConflictChoice::Resume
                },
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(asked, Some((100_000, true, true)), "{protocol}");
        assert_eq!(
            fs::read(local.join("big.bin")).unwrap(),
            content,
            "{protocol}: resumed download"
        );
        // Resume upload: only the first 40000 bytes exist remotely.
        fs::write(fixture.root.join("up.bin"), &content[..40_000]).unwrap();
        fs::write(local.join("up.bin"), &content).unwrap();
        client
            .upload_tree_with_conflicts(
                &local.join("up.bin"),
                &remote("up.bin"),
                &cancel,
                &mut |_, _, info| {
                    assert!(
                        info.can_resume && !info.remote_is_source && info.remote.size == 40_000,
                        "{protocol}"
                    );
                    ConflictChoice::Resume
                },
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(
            fs::read(fixture.root.join("up.bin")).unwrap(),
            content,
            "{protocol}: resumed upload"
        );
        // Overwrite if newer: with an older remote file, the download skips and the upload overwrites.
        fs::write(fixture.root.join("old.txt"), b"remote").unwrap();
        filetime::set_file_mtime(
            fixture.root.join("old.txt"),
            filetime::FileTime::from_unix_time(1_600_000_000, 0),
        )
        .unwrap();
        fs::write(local.join("old.txt"), b"local").unwrap();
        client
            .download_tree_with_conflicts(
                &remote("old.txt"),
                &local.join("old.txt"),
                &cancel,
                &mut |_, _, _| ConflictChoice::OverwriteNewer,
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(
            fs::read(local.join("old.txt")).unwrap(),
            b"local",
            "{protocol}: an older remote file is skipped"
        );
        client
            .upload_tree_with_conflicts(
                &local.join("old.txt"),
                &remote("old.txt"),
                &cancel,
                &mut |_, _, _| ConflictChoice::OverwriteNewer,
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(
            fs::read(fixture.root.join("old.txt")).unwrap(),
            b"local",
            "{protocol}: a newer local file overwrites"
        );
        // Rename: download and upload under the name the asking side gave.
        fs::write(local.join("occupied.txt"), b"keep-local").unwrap();
        fs::write(fixture.root.join("occupied.bin"), b"keep-remote").unwrap();
        let mut download_attempts = 0;
        client
            .download_tree_with_conflicts(
                &remote("old.txt"),
                &local.join("old.txt"),
                &cancel,
                &mut |_, _, info| {
                    download_attempts += 1;
                    let name = match download_attempts {
                        1 => {
                            assert_eq!(info.rename_origin, None);
                            "occupied.txt"
                        }
                        2 => {
                            assert_eq!(info.rename_origin, Some("old.txt"));
                            "old.txt"
                        }
                        3 => {
                            assert_eq!(info.rename_origin, Some("old.txt"));
                            "renamed.txt"
                        }
                        _ => panic!("unexpected extra rename prompt"),
                    };
                    *info.new_name.borrow_mut() = Some(name.into());
                    ConflictChoice::Rename
                },
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(
            fs::read(local.join("renamed.txt")).unwrap(),
            b"local",
            "{protocol}: download to the typed name"
        );
        assert_eq!(download_attempts, 3);
        assert_eq!(fs::read(local.join("occupied.txt")).unwrap(), b"keep-local");
        assert_eq!(fs::read(local.join("old.txt")).unwrap(), b"local");
        let mut upload_attempts = 0;
        client
            .upload_tree_with_conflicts(
                &local.join("big.bin"),
                &remote("big.bin"),
                &cancel,
                &mut |_, _, info| {
                    upload_attempts += 1;
                    let name = match upload_attempts {
                        1 => {
                            assert_eq!(info.rename_origin, None);
                            "occupied.bin"
                        }
                        2 => {
                            assert_eq!(info.rename_origin, Some("big.bin"));
                            "big.bin"
                        }
                        3 => {
                            assert_eq!(info.rename_origin, Some("big.bin"));
                            "copy.bin"
                        }
                        _ => panic!("unexpected extra rename prompt"),
                    };
                    *info.new_name.borrow_mut() = Some(name.into());
                    ConflictChoice::Rename
                },
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(
            fs::read(fixture.root.join("copy.bin")).unwrap(),
            content,
            "{protocol}: upload to the typed name"
        );
        assert_eq!(upload_attempts, 3);
        assert_eq!(
            fs::read(fixture.root.join("occupied.bin")).unwrap(),
            b"keep-remote"
        );
        assert_eq!(fs::read(fixture.root.join("big.bin")).unwrap(), content);
        let _ = client.close();
    }
}
