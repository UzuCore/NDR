use super::*;
use crate::commands::ArchiveOptions;
#[test]
fn configured_creation_honors_volume_size_encryption_and_rejects_unsupported_writer() {
    let p = super::tests::fixture();
    fs::write(p.join("data.bin"), vec![42; 65536]).unwrap();
    let cancel = AtomicBool::new(false);
    let options = ArchiveOptions {
        extension: "zip".into(),
        level: 0,
        password: String::new(),
        volume_bytes: Some(4096),
        recursive: true,
        append: false,
    };
    create_configured(
        &[p.join("data.bin")],
        &p.join("split.zip"),
        &options,
        &cancel,
    )
    .unwrap();
    assert!(p.join("split.zip.001").exists());
    assert!(p.join("split.zip.002").exists());
    for e in fs::read_dir(&p).unwrap() {
        let e = e.unwrap();
        if e.file_name().to_string_lossy().starts_with("split.zip.") {
            assert!(e.metadata().unwrap().len() <= 4096)
        }
    }
    let options = ArchiveOptions {
        volume_bytes: None,
        password: "secret".into(),
        ..options
    };
    create_configured(
        &[p.join("data.bin")],
        &p.join("encrypted.zip"),
        &options,
        &cancel,
    )
    .unwrap();
    let mut asked = 0;
    extract_interactive(
        &p.join("encrypted.zip"),
        &p.join("out"),
        None,
        &cancel,
        &mut |_, _| ConflictChoice::Overwrite,
        &mut |_, key| {
            assert!(key.is_some());
            asked += 1;
            Some("secret".into())
        },
    )
    .unwrap();
    assert_eq!(asked, 1);
    assert_eq!(fs::read(p.join("out/data.bin")).unwrap(), vec![42; 65536]);
    fs::write(p.join("protected.zip"), b"old archive").unwrap();
    let bad = ArchiveOptions {
        extension: "rar".into(),
        ..options.clone()
    };
    assert!(
        create_configured(
            &[p.join("data.bin")],
            &p.join("protected.zip"),
            &bad,
            &cancel
        )
        .is_err()
    );
    assert_eq!(fs::read(p.join("protected.zip")).unwrap(), b"old archive");
    fs::remove_dir_all(p).unwrap();
}
