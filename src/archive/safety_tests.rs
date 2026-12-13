use super::*;
fn zip(path: &Path, key: &str, data: &[u8], attributes: u32) {
    let mut crc = 0xffff_ffffu32;
    for b in data {
        crc ^= *b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            }
        }
    }
    let crc = !crc;
    let mut bytes = Vec::new();
    fn w(b: &mut Vec<u8>, v: u16) {
        b.extend(v.to_le_bytes())
    }
    fn d(b: &mut Vec<u8>, v: u32) {
        b.extend(v.to_le_bytes())
    }
    d(&mut bytes, 0x04034b50);
    for v in [20, 0, 0, 0, 0] {
        w(&mut bytes, v)
    }
    d(&mut bytes, crc);
    d(&mut bytes, data.len() as u32);
    d(&mut bytes, data.len() as u32);
    w(&mut bytes, key.len() as u16);
    w(&mut bytes, 0);
    bytes.extend(key.as_bytes());
    bytes.extend(data);
    let offset = bytes.len() as u32;
    d(&mut bytes, 0x02014b50);
    for v in [0x0314, 20, 0, 0, 0, 0] {
        w(&mut bytes, v)
    }
    d(&mut bytes, crc);
    d(&mut bytes, data.len() as u32);
    d(&mut bytes, data.len() as u32);
    w(&mut bytes, key.len() as u16);
    for _ in 0..4 {
        w(&mut bytes, 0)
    }
    d(&mut bytes, attributes);
    d(&mut bytes, 0);
    bytes.extend(key.as_bytes());
    let size = bytes.len() as u32 - offset;
    d(&mut bytes, 0x06054b50);
    w(&mut bytes, 0);
    w(&mut bytes, 0);
    w(&mut bytes, 1);
    w(&mut bytes, 1);
    d(&mut bytes, size);
    d(&mut bytes, offset);
    w(&mut bytes, 0);
    fs::write(path, bytes).unwrap();
}
#[test]
fn batch399_corrupt_bulk_decode_does_not_publish_any_output() {
    let p = super::tests::fixture();
    let archive = p.join("corrupt.zip");
    zip(&archive, "payload", b"payload data", 0x81a40000);
    let mut data = fs::read(&archive).unwrap();
    data[30 + "payload".len()] ^= 0x33;
    fs::write(&archive, data).unwrap();
    let destination = p.join("out");
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("payload"), b"original").unwrap();
    let result = extract_entries(
        &archive,
        &destination,
        &[],
        None,
        &AtomicBool::new(false),
        &mut |_, _| ConflictChoice::Overwrite,
        &mut |_, _| None,
        &mut |_, _, _| {},
    );
    assert!(result.is_err());
    assert_eq!(fs::read(destination.join("payload")).unwrap(), b"original");
    assert!(fs::read_dir(&p).unwrap().all(|e| {
        !e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".ndr-")
    }));
    fs::remove_dir_all(p).unwrap();
}

#[test]
fn malicious_zip_paths_and_symlinks_rejected_before_extraction() {
    let p = super::tests::fixture();
    let cancel = AtomicBool::new(false);
    zip(&p.join("traversal.zip"), "../escaped", b"bad", 0x81a40000);
    assert!(extract(&p.join("traversal.zip"), &p.join("out"), None, &cancel).is_err());
    assert!(!p.join("escaped").exists());
    zip(&p.join("link.zip"), "link", b"../outside", 0xa1ff0000);
    assert!(extract(&p.join("link.zip"), &p.join("out"), None, &cancel).is_err());
    assert!(!p.join("out/link").exists());
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn create_with_output_inside_selected_source_does_not_recurse() {
    let p = super::tests::fixture();
    fs::create_dir(p.join("source")).unwrap();
    fs::write(p.join("source/Upper.TXT"), b"data").unwrap();
    let cancel = AtomicBool::new(false);
    create(
        &[p.join("source")],
        &p.join("source/out.zip"),
        None,
        &cancel,
    )
    .unwrap();
    let found = list(&p.join("source/out.zip"), None).unwrap();
    assert!(
        found
            .iter()
            .any(|e| e.key.replace('\\', "/") == "source/Upper.TXT")
    );
    assert!(!found.iter().any(|e| e.key.contains(".ndr-")));
    fs::remove_dir_all(p).unwrap();
}
#[test]
fn batch10001_staged_edit_preserves_external_source_changes_and_deletion() {
    let root = unique_path(&std::env::temp_dir(), "ndr-archive-edit-race");
    fs::create_dir(&root).unwrap();
    let archive = root.join("original.zip");
    let cancel = AtomicBool::new(false);
    fs::write(&archive, b"initial bytes").unwrap();
    let result = modify_archive(&archive, &cancel, |copy| {
        fs::write(copy, b"staged replacement").unwrap();
        fs::write(&archive, b"external modification with different length").unwrap();
        Ok(())
    });
    assert!(result.unwrap_err().contains("source changed"));
    assert_eq!(
        fs::read(&archive).unwrap(),
        b"external modification with different length"
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    let result = modify_archive(&archive, &cancel, |copy| {
        fs::write(copy, b"staged replacement").unwrap();
        fs::remove_file(&archive).unwrap();
        Ok(())
    });
    assert!(result.unwrap_err().contains("source changed"));
    assert!(!archive.exists(), "deleted archive must not be resurrected");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    fs::write(&archive, b"unchanged").unwrap();
    modify_archive(&archive, &cancel, |copy| {
        fs::write(copy, b"edited").map_err(|e| e.to_string())
    })
    .unwrap();
    assert_eq!(fs::read(&archive).unwrap(), b"edited");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(windows)]
#[test]
fn batch11681_archive_edit_rejects_same_size_timestamp_replacement() {
    use std::os::windows::fs::FileTimesExt;
    let root = unique_path(&std::env::temp_dir(), "ndr-archive-revision-id");
    fs::create_dir(&root).unwrap();
    let archive = root.join("original.zip");
    let saved = root.join("moved.zip");
    let replacement = root.join("replacement.zip");
    let cancel = AtomicBool::new(false);
    fs::write(&archive, b"original").unwrap();
    let metadata = fs::metadata(&archive).unwrap();
    let before = archive_edit_revision(&archive).unwrap();
    fs::write(&replacement, b"external").unwrap();
    let handle = fs::OpenOptions::new()
        .write(true)
        .open(&replacement)
        .unwrap();
    handle
        .set_times(
            fs::FileTimes::new()
                .set_modified(metadata.modified().unwrap())
                .set_created(metadata.created().unwrap()),
        )
        .unwrap();
    drop(handle);
    let replacement_revision = archive_edit_revision(&replacement).unwrap();
    assert_eq!(before.len, replacement_revision.len);
    assert_eq!(before.modified, replacement_revision.modified);
    assert_eq!(before.created, replacement_revision.created);
    if before.identity.is_some() && replacement_revision.identity.is_some() {
        assert_ne!(before.identity, replacement_revision.identity);
        let result = modify_archive(&archive, &cancel, |copy| {
            fs::write(copy, b"staged").unwrap();
            fs::rename(&archive, &saved).unwrap();
            fs::rename(&replacement, &archive).unwrap();
            Ok(())
        });
        assert!(result.unwrap_err().contains("source changed"));
        assert_eq!(fs::read(&archive).unwrap(), b"external");
        assert_eq!(fs::read(&saved).unwrap(), b"original");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn failed_commit_restores_every_existing_file() {
    let p = super::tests::fixture();
    let cancel = AtomicBool::new(false);
    fs::create_dir(p.join("stage")).unwrap();
    fs::create_dir(p.join("dest")).unwrap();
    fs::create_dir(p.join("backup")).unwrap();
    fs::write(p.join("stage/a"), b"new").unwrap();
    fs::write(p.join("dest/a"), b"old").unwrap();
    let mut commit = Commit {
        installed: Vec::new(),
        backups: Vec::new(),
        dirs: Vec::new(),
    };
    commit
        .merge(
            &p.join("stage/a"),
            &p.join("dest/a"),
            &p.join("backup"),
            &cancel,
        )
        .unwrap();
    fs::create_dir(p.join("stage/collision")).unwrap();
    fs::write(p.join("dest/collision"), b"keep").unwrap();
    assert!(
        commit
            .merge(
                &p.join("stage/collision"),
                &p.join("dest/collision"),
                &p.join("backup"),
                &cancel
            )
            .is_err()
    );
    commit.rollback().unwrap();
    assert_eq!(fs::read(p.join("dest/a")).unwrap(), b"old");
    assert_eq!(fs::read(p.join("dest/collision")).unwrap(), b"keep");
    fs::remove_dir_all(p).unwrap();
}
