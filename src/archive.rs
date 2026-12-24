//! Archive operations use bundled 7-Zip, validated entries and isolated extraction.
use crate::fsops::{
    ConflictChoice, check_cancel, ensure_plain_path, is_reparse, rename_new, unique_path,
};
use crate::operation_diagnostic::OperationDiagnostic as Diag;
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
    thread,
    time::Duration,
};

/// Windows GetFinalPathNameByHandleW cannot canonicalize authenticated
/// WinFsp drives (error 1005), even though their files and directories
/// exist and are accessible to ordinary Windows file APIs.
/// Normal volumes preserve the existing canonical path behavior. On this
/// specific WinFsp error, use the absolute input path only after verifying
/// that none of its existing ancestors is a reparse point.
fn resolve_archive_path(path: &Path) -> Result<PathBuf, String> {
    match fs::canonicalize(path) {
        Ok(resolved) => Ok(resolved),
        Err(error) => {
            #[cfg(windows)]
            if error.raw_os_error() == Some(1005) && path.is_absolute() {
                ensure_plain_path(path)?;
                let metadata = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
                if !is_reparse(&metadata) {
                    return Ok(path.to_path_buf());
                }
            }
            Err(format!(
                "Cannot canonicalize archive path {}: {error}",
                path.display()
            ))
        }
    }
}

/// Extraction and archives staged beside an existing filesystem root must
/// stay on the SAME volume. In particular, Z:\ has no parent: defaulting to
/// the process working directory would leak decrypted temporary bytes from
/// an encrypted WinFsp drive onto the physical development folder.
fn stage_parent(destination: &Path) -> &Path {
    destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| {
            if destination.has_root() {
                destination
            } else {
                Path::new(".")
            }
        })
}

#[derive(Debug, Clone)]
pub struct ArchiveEntry {
    pub key: String,
    pub is_dir: bool,
    pub size: u64,
    /// Some raw streams do not report the uncompressed size in `7z l`.
    pub size_known: bool,
    /// "Modified = YYYY-MM-DD HH:MM:SS[.fffffff]" of a 7-Zip listing (local time). None when missing.
    pub modified: Option<std::time::SystemTime>,
}

/// 7-Zip -slt modification time (local time) -> SystemTime.
fn parse_modified(text: &str) -> Option<std::time::SystemTime> {
    use chrono::TimeZone;
    let naive = chrono::NaiveDateTime::parse_from_str(text.trim(), "%Y-%m-%d %H:%M:%S%.f").ok()?;
    chrono::Local
        .from_local_datetime(&naive)
        .earliest()
        .map(std::time::SystemTime::from)
}
pub fn create_configured(
    sources: &[PathBuf],
    output: &Path,
    options: &crate::commands::ArchiveOptions,
    cancel: &AtomicBool,
) -> Result<(), String> {
    create_with_progress(sources, output, options, cancel, None)
}
fn artifact_name(name: &str, expected: &str) -> bool {
    if name.eq_ignore_ascii_case(expected) {
        return true;
    }
    // Publication and confirmation must agree on the archive family. Reuse
    // the same format/base-name rules as output_family so unrelated files
    // such as report.zip.1 or report.part1.zip are never removed as volumes.
    let expected_path = Path::new(expected);
    let name_path = Path::new(name);
    let Some(expected_format) = archive_format(expected_path) else {
        return false;
    };
    archive_format(name_path).is_some_and(|format| format.eq_ignore_ascii_case(&expected_format))
        && base_name(name_path).to_lowercase() == base_name(expected_path).to_lowercase()
}
fn commit_artifacts(
    stage: &Path,
    parent: &Path,
    expected: &str,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let mut names = HashSet::new();
    for e in fs::read_dir(stage).map_err(|e| e.to_string())? {
        let e = e.map_err(|e| e.to_string())?;
        names.insert(e.file_name().to_string_lossy().to_lowercase());
    }
    let backup = unique_path(parent, "archive-backup");
    fs::create_dir(&backup).map_err(|e| e.to_string())?;
    let mut commit = Commit {
        installed: Vec::new(),
        backups: Vec::new(),
        dirs: Vec::new(),
    };
    let result = (|| {
        for e in fs::read_dir(parent).map_err(|e| e.to_string())? {
            check_cancel(cancel)?;
            let e = e.map_err(|e| e.to_string())?;
            let name = e.file_name().to_string_lossy().into_owned();
            if artifact_name(&name, expected) && !names.contains(&name.to_lowercase()) {
                ensure_plain_path(&e.path())?;
                if !e.file_type().map_err(|e| e.to_string())?.is_file() {
                    return Err("Archive output conflicts with a directory".into());
                }
                let saved = unique_path(&backup, "old-volume");
                rename_new(&e.path(), &saved)?;
                commit.backups.push((e.path(), saved));
            }
        }
        commit.merge_resolved(stage, parent, &backup, cancel, &mut |_, _| {
            ConflictChoice::Overwrite
        })
    })();
    if let Err(error) = result {
        if let Err(rollback) = commit.rollback() {
            return Err(format!(
                "{error}; archive rollback incomplete: {rollback}; backup retained at {}",
                backup.display()
            ));
        }
        let _ = remove_tree_clearing_readonly(&backup);
        return Err(error);
    }
    remove_tree_clearing_readonly(&backup).map_err(|e| {
        format!(
            "Archive committed; previous archive artifacts retained at {}: {e}",
            backup.display()
        )
    })
}
#[cfg(windows)]
struct DirectArchiveInputs {
    directory: PathBuf,
    paths: Vec<PathBuf>,
    _guards: Vec<fs::File>,
}

#[cfg(windows)]
fn direct_archive_inputs(
    sources: &[PathBuf],
    output: &Path,
    cancel: &AtomicBool,
) -> Result<Option<DirectArchiveInputs>, String> {
    use std::os::windows::fs::OpenOptionsExt;
    let mut directory = None;
    let mut paths = Vec::with_capacity(sources.len());
    let mut guards = Vec::with_capacity(sources.len());
    // Bound the number of open handles. The safe snapshot path still
    // handles larger selections, directories, virtual volumes and aliases.
    if sources.len() > 2048 {
        return Ok(None);
    }
    let output_existing = fs::canonicalize(output).ok();
    for source in sources {
        check_cancel(cancel)?;
        ensure_plain_path(source)?;
        let canonical = match fs::canonicalize(source) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let Some(parent) = canonical.parent() else {
            return Ok(None);
        };
        if canonical.file_name() != source.file_name()
            || output_existing.as_ref().is_some_and(|p| p == &canonical)
            || directory.as_ref().is_some_and(|p: &PathBuf| p != parent)
        {
            return Ok(None);
        }
        let before = fs::symlink_metadata(&canonical).map_err(|e| e.to_string())?;
        if !before.is_file() || is_reparse(&before) {
            return Ok(None);
        }
        // FILE_SHARE_READ only; FILE_FLAG_OPEN_REPARSE_POINT prevents a
        // link substituted at the final component from being followed.
        let guard = match fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .custom_flags(0x00200000)
            .open(&canonical)
        {
            Ok(f) => f,
            Err(_) => return Ok(None),
        };
        let m = guard.metadata().map_err(|e| e.to_string())?;
        if !m.is_file()
            || is_reparse(&m)
            || m.len() != before.len()
            || m.modified().ok() != before.modified().ok()
        {
            return Ok(None);
        }
        if directory.is_none() {
            directory = Some(parent.to_owned());
        }
        paths.push(canonical);
        guards.push(guard);
    }
    Ok(directory.map(|directory| DirectArchiveInputs {
        directory,
        paths,
        _guards: guards,
    }))
}
#[cfg(not(windows))]
struct DirectArchiveInputs {
    directory: PathBuf,
    paths: Vec<PathBuf>,
}
#[cfg(not(windows))]
fn direct_archive_inputs(
    _: &[PathBuf],
    _: &Path,
    _: &AtomicBool,
) -> Result<Option<DirectArchiveInputs>, String> {
    Ok(None)
}

pub fn create_with_progress(
    sources: &[PathBuf],
    output: &Path,
    options: &crate::commands::ArchiveOptions,
    cancel: &AtomicBool,
    progress: Option<ProgressSink>,
) -> Result<(), String> {
    create_with_progress_policy(sources, output, options, cancel, progress, false, false)
}

/// Archive the selected sources and then remove exactly those source objects
/// that still match the verified snapshot. This replaces the UI's unconditional
/// post-create path delete for Move to Archive.
pub fn create_with_progress_for_move(
    sources: &[PathBuf],
    output: &Path,
    options: &crate::commands::ArchiveOptions,
    cancel: &AtomicBool,
    progress: Option<ProgressSink>,
) -> Result<(), String> {
    create_with_progress_policy(sources, output, options, cancel, progress, false, true)
}

/// The ordinary archive editor can replace a confirmed archive family.
/// Individual compression must never replace or append to any destination.
fn create_with_progress_policy(
    sources: &[PathBuf],
    output: &Path,
    options: &crate::commands::ArchiveOptions,
    cancel: &AtomicBool,
    progress: Option<ProgressSink>,
    new_zip_only: bool,
    moving: bool,
) -> Result<(), String> {
    check_cancel(cancel)?;
    if new_zip_only
        && (options.append || options.volume_bytes.is_some() || options.extension != "zip")
    {
        return Err("Individual ZIP creation requires a new, unsplit ZIP archive".into());
    }
    if sources.is_empty() {
        return Err("No archive sources".into());
    }
    if options.volume_bytes == Some(0) {
        return Err("Archive volume size must be positive".into());
    }
    ensure_plain_path(output)?;
    let extension = options.extension.trim_start_matches('.').to_lowercase();
    // C# built-in TAR.GZ / TAR.BZ2: create a TAR, then wrap it with GZip/BZip2.
    let wrapped = match extension.as_str() {
        "tar.gz" | "tgz" => Some("gzip"),
        "tar.bz2" | "tbz" | "tbz2" | "tar.bzip2" => Some("bzip2"),
        _ => None,
    };
    if wrapped.is_none()
        && !["7z", "zip", "tar", "gz", "bz2", "xz", "wim", "alz", "egg"]
            .contains(&extension.as_str())
    {
        return Err("The bundled archive engine cannot create this format".into());
    }
    if !options.password.is_empty() && !matches!(extension.as_str(), "7z" | "zip") {
        return Err("Selected archive format does not support encryption".into());
    }
    let expected = output
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("Archive output must have a Unicode filename")?;
    validate_key(expected)?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    ensure_plain_path(parent)?;
    let temporary = if parent.is_absolute()
        && fs::canonicalize(parent).is_err_and(|e| e.raw_os_error() == Some(1005))
    {
        // WinFsp virtual directory: snapshot stays encrypted in the vault.
        parent.to_path_buf()
    } else {
        std::env::temp_dir()
    };
    ensure_plain_path(&temporary)?;
    let allow_direct = true;
    #[cfg(test)]
    let allow_direct = allow_direct && !ARCHIVE_TEST_FORCE_SNAPSHOT.with(|flag| flag.get());
    let direct = if allow_direct
        && !moving
        && wrapped.is_none()
        && !options.append
        && matches!(
            extension.as_str(),
            "7z" | "zip" | "tar" | "gz" | "bz2" | "xz" | "alz" | "egg"
        ) {
        direct_archive_inputs(sources, output, cancel)?
    } else {
        None
    };
    let snapshot = unique_path(&temporary, "archive-input");
    fs::create_dir(&snapshot).map_err(|e| e.to_string())?;
    let output_stage = unique_path(parent, "archive-output");
    let result = (|| {
        let mut names = HashSet::new();
        let mut source_paths = Vec::with_capacity(sources.len());
        let mut copy_buffer = Vec::new();
        let mut source_receipts = moving.then(Vec::new);
        let snapshot_canonical = resolve_archive_path(&snapshot)?;
        for (index, source) in sources.iter().enumerate() {
            ensure_plain_path(source)?;
            let canonical = if let Some(direct) = &direct {
                direct.paths[index].clone()
            } else {
                resolve_archive_path(source).map_err(|e| e.to_string())?
            };
            if snapshot_canonical.starts_with(&canonical) {
                return Err("Archive staging directory lies inside a selected source".into());
            }
            let name = source
                .file_name()
                .ok_or("Cannot archive a filesystem root")?;
            let text = name
                .to_str()
                .ok_or("Archive source filename must be Unicode")?;
            validate_key(text)?;
            if !names.insert(text.to_lowercase()) {
                return Err("Duplicate archive source names".into());
            }
            if direct.is_some() {
                source_paths.push(canonical);
            } else {
                let target = snapshot.join(name);
                copy_tree_recorded(
                    source,
                    &target,
                    cancel,
                    &mut copy_buffer,
                    &mut source_receipts,
                )?;
                source_paths.push(target);
            }
        }
        fs::create_dir(&output_stage).map_err(|e| e.to_string())?;
        let output_stage_abs = resolve_archive_path(&output_stage).map_err(|e| e.to_string())?;
        let archive = output_stage_abs.join(expected);
        // Add: copy the existing archive to a staging folder and add to that copy (the original stays intact on failure).
        if options.append && output.is_file() && wrapped.is_none() {
            copy_existing_archive(output, &archive, cancel)?;
            let mut permissions = fs::metadata(&archive)
                .map_err(|e| e.to_string())?
                .permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            fs::set_permissions(&archive, permissions).map_err(|e| e.to_string())?;
        }
        let snapshot_abs = snapshot_canonical;
        let input_dir = direct.as_ref().map_or(&snapshot_abs, |d| &d.directory);
        let source_paths: Vec<_> = source_paths
            .iter()
            .map(|p| input_dir.join(p.file_name().unwrap_or_default()))
            .collect();
        let mut cmd = command()?;
        cmd.current_dir(input_dir);
        // Progress reporting only for the bundled 7-Zip (-bsp1: percentage and file name to standard output).
        let sink = progress;
        let bsp: &[&str] = if sink.is_some() { &["-bsp1"] } else { &[] };
        let mut cmd_input = None;
        if let Some(outer) = wrapped {
            // 1) TAR (for an add, into the TAR extracted from the existing archive), 2) wrap.
            let tar = snapshot_abs.join(".ndr-inner.tar");
            if options.append && output.is_file() {
                let unpack = snapshot_abs.join(".ndr-inner");
                fs::create_dir(&unpack).map_err(|e| e.to_string())?;
                let mut x = command()?;
                x.args(["e", "-y", "-sccUTF-8", "-snl-"])
                    .arg(format!("-o{}", unpack.display()))
                    .arg("--")
                    .arg(resolve_archive_path(output).map_err(|e| e.to_string())?);
                execute(x, cancel)?;
                let inner = fs::read_dir(&unpack)
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .find(|p| p.is_file())
                    .ok_or("The existing archive holds no TAR")?;
                fs::rename(&inner, &tar).map_err(|e| e.to_string())?;
                let _ = remove_tree_clearing_readonly(&unpack);
            }
            let mut t = command()?;
            t.current_dir(&snapshot_abs)
                .args([
                    "a",
                    "-ttar",
                    "-sccUTF-8",
                    "-y",
                    if options.recursive { "-r" } else { "-r-" },
                ])
                .arg("--")
                .arg(&tar);
            for path in &source_paths {
                t.arg(path.file_name().ok_or("Archive source name missing")?);
            }
            execute_capture(t, cancel)?;
            cmd.args([
                "a",
                &format!("-t{outer}"),
                "-sccUTF-8",
                "-y",
                &format!("-mx={}", options.level.clamp(0, 9)),
            ])
            .args(bsp)
            .arg("--")
            .arg(&archive)
            .arg(&tar);
        } else {
            cmd.arg("a")
                .arg(format!("-t{extension}"))
                .args(["-sccUTF-8", "-y"]);
            if extension != "tar" {
                cmd.arg(format!("-mx={}", options.level.clamp(0, 9)));
            }
            if options.recursive && direct.is_none() {
                cmd.arg("-r");
            } else {
                cmd.arg("-r-");
            }
            if let Some(bytes) = options.volume_bytes {
                cmd.arg(format!("-v{bytes}b"));
            }
            if !options.password.is_empty() {
                cmd_input = password_stdin(&mut cmd, Some(&options.password), true)?;
                if extension == "7z" {
                    cmd.arg("-mhe=on");
                } else {
                    cmd.arg("-mem=AES256");
                }
            }
            // Use a UTF-8 literal list to avoid Windows command-line length
            // limits and accidental @listfile / wildcard interpretation.
            let listfile = unique_path(&snapshot_abs, "source-list");
            write_archive_listfile(
                &listfile,
                source_paths.iter().map(|path| {
                    path.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                }),
            )?;
            cmd.args(["-scsUTF-8", "-spd"])
                .arg(format!("-i@{}", listfile.display()))
                .args(bsp)
                .arg("--")
                .arg(&archive);
        }
        execute_capture_progress(cmd, cancel, sink, cmd_input)?;
        // Keep direct-source read locks through the integrity test below.
        inspect_tree(&output_stage)?;
        let mut generated = Vec::new();
        for e in fs::read_dir(&output_stage).map_err(|e| e.to_string())? {
            let e = e.map_err(|e| e.to_string())?;
            let name = e.file_name().to_string_lossy().into_owned();
            let metadata = e.metadata().map_err(|e| e.to_string())?;
            if !metadata.is_file() || metadata.len() == 0 || !artifact_name(&name, expected) {
                return Err(format!(
                    "Archive program produced an unexpected artifact: {name}"
                ));
            }
            generated.push(e.path());
            if generated.len() > 100000 {
                return Err("Archive program produced too many volumes".into());
            }
        }
        if generated.is_empty() {
            return Err("Archive program produced no archive".into());
        }
        generated.sort();
        let first = generated
            .iter()
            .find(|p| p.file_name().is_some_and(|n| n == expected))
            .unwrap_or(&generated[0]);
        let password = if options.password.is_empty() {
            None
        } else {
            Some(options.password.as_str())
        };
        let _entries = list_cancel(first, password, cancel)?;
        let mut verify = command()?;
        verify.args(["t", "-sccUTF-8"]);
        let verify_input = password_stdin(&mut verify, password, false)?;
        verify.arg("--").arg(first);
        execute_with_input(verify, cancel, verify_input)?;
        check_cancel(cancel)?;
        drop(direct);
        if new_zip_only {
            // A new ZIP is a single validated artifact. Publish with a
            // no-replace move, including if a competing file appeared
            // after the name was reserved. Never call the replacing
            // family commit used by the regular archive editor.
            let staged = output_stage.join(expected);
            ensure_plain_path(&staged)?;
            if !staged.is_file()
                || fs::read_dir(&output_stage)
                    .map_err(|e| e.to_string())?
                    .count()
                    != 1
            {
                return Err("Individual ZIP must produce exactly one archive".into());
            }
            ensure_plain_path(output)?;
            rename_new(&staged, output)
        } else {
            commit_artifacts(&output_stage, parent, expected, cancel)
        }?;
        if let Some(receipts) = source_receipts {
            let mut buffers = (Vec::new(), Vec::new());
            remove_moved_sources(receipts, cancel, &mut buffers)
                .map_err(|error| format!("Archive created; source removal incomplete: {error}"))?;
        }
        Ok(())
    })();
    let _ = remove_tree_clearing_readonly(&snapshot);
    let _ = remove_tree_clearing_readonly(&output_stage);
    result
}
/// UzuCore 7zip CompressFilesEach / GUI a-each: one independent ZIP
/// per source, file stem or full folder name, with numbered collisions.
/// Scan the destination directory once (not once per selected item).
/// Existing archives, directories, split ZIP families and sources are
/// never overwritten. Stop on cancellation/error; completed ZIPs stay.
pub type EachZipProgress = std::sync::Arc<dyn Fn(usize, &str) + Send + Sync>;
pub fn create_each_zip(
    sources: &[PathBuf],
    folder: &Path,
    cancel: &AtomicBool,
    progress: Option<EachZipProgress>,
) -> Result<Vec<PathBuf>, String> {
    check_cancel(cancel)?;
    if sources.is_empty() {
        return Err("No archive sources".into());
    }
    ensure_plain_path(folder)?;
    let directory = resolve_archive_path(folder)?;
    let mut occupied = HashSet::new();
    let mut zip_families = HashSet::new();
    for item in fs::read_dir(folder).map_err(|e| e.to_string())? {
        check_cancel(cancel)?;
        let item = item.map_err(|e| e.to_string())?;
        let path = item.path();
        if archive_format(&path).as_deref() == Some("zip") {
            occupied.insert(item.file_name().to_string_lossy().to_lowercase());
            zip_families.insert(base_name(&path).to_lowercase());
        }
    }
    let options = crate::commands::ArchiveOptions {
        extension: "zip".into(),
        level: 5,
        password: String::new(),
        volume_bytes: None,
        recursive: true,
        append: false,
    };
    let mut created = Vec::with_capacity(sources.len());
    for (index, source) in sources.iter().enumerate() {
        check_cancel(cancel)?;
        ensure_plain_path(source)?;
        let meta = fs::symlink_metadata(source).map_err(|e| e.to_string())?;
        if is_reparse(&meta) || (!meta.is_file() && !meta.is_dir()) {
            return Err("Unsupported archive source".into());
        }
        if meta.is_dir() && directory.starts_with(resolve_archive_path(source)?) {
            return Err("Archive destination lies inside a selected source folder".into());
        }
        let stem = if meta.is_dir() {
            source.file_name()
        } else {
            source.file_stem()
        }
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .ok_or("Invalid archive source name")?;
        let mut chosen = None;
        for number in 1..=100_000u32 {
            let base = if number == 1 {
                stem.to_owned()
            } else {
                format!("{stem} ({number})")
            };
            let name = format!("{base}.zip");
            validate_key(&name)?;
            let name_key = name.to_lowercase();
            let base_key = base.to_lowercase();
            if occupied.contains(&name_key) || zip_families.contains(&base_key) {
                continue;
            }
            let output = folder.join(&name);
            match fs::symlink_metadata(&output) {
                Ok(_) => {
                    occupied.insert(name_key);
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.to_string()),
            }
            // Also reserve the chosen name against later selected items.
            occupied.insert(name_key);
            zip_families.insert(base_key);
            chosen = Some(output);
            break;
        }
        let output = chosen.ok_or("No unused ZIP archive name")?;
        let label = source
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        // Progress counts completed selected items, not synthetic byte
        // totals. The source label updates before every individual ZIP.
        if let Some(sink) = &progress {
            sink(index, &label);
        }
        create_with_progress_policy(
            std::slice::from_ref(source),
            &output,
            &options,
            cancel,
            None,
            true,
            false,
        )?;
        created.push(output);
        if let Some(sink) = &progress {
            sink(index + 1, &label);
        }
    }
    Ok(created)
}

/// Locate configured/bundled resources, or the Rust project's debug resources.
pub fn seven_zip_path() -> Result<PathBuf, String> {
    let mut roots = Vec::new();
    if let Some(root) = std::env::var_os("NDR_RESOURCE_DIR") {
        roots.push(PathBuf::from(root));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        roots.push(parent.to_owned());
        roots.push(parent.join("Resources"));
    }
    #[cfg(debug_assertions)]
    roots.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Resources"));
    for root in roots {
        for relative in ["Tools/7zip/Full/7z.exe", "Tools/7zip/7za.exe"] {
            let candidate = root.join(relative);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err("Bundled 7-Zip not found; set NDR_RESOURCE_DIR to the resource directory".into())
}
fn command() -> Result<Command, String> {
    let mut c = Command::new(seven_zip_path()?);
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x08000000);
    }
    Ok(c)
}
fn execute(command: Command, cancel: &AtomicBool) -> Result<String, String> {
    execute_capture(command, cancel)
}
fn execute_with_input(
    command: Command,
    cancel: &AtomicBool,
    input: Option<Vec<u8>>,
) -> Result<String, String> {
    execute_capture_polled(command, cancel, None, &mut || {}, input)
}
/// Receiver of archive progress: (percentage 0-100, current file name (the relative name 7-Zip reported)).
pub type ProgressSink = std::sync::Arc<dyn Fn(u8, &str) + Send + Sync>;

/// (percentage, name) from one chunk of 7-Zip `-bsp1` progress text ("  23% 4 + name" or "  23%").
pub fn parse_seven_zip_progress(segment: &str) -> Option<(u8, String)> {
    let percent_at = segment.find('%')?;
    let digits: String = segment[..percent_at]
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let percent: u8 = digits.parse::<u32>().ok()?.min(100) as u8;
    let rest = &segment[percent_at + 1..];
    let name = rest
        .split_once(" + ")
        .or_else(|| rest.split_once(" U "))
        .or_else(|| rest.split_once(" - "))
        .map(|(_, name)| name.trim().to_owned())
        .unwrap_or_default();
    Some((percent, name))
}

fn execute_capture(command: Command, cancel: &AtomicBool) -> Result<String, String> {
    execute_capture_polled(command, cancel, None, &mut || {}, None)
}

fn execute_capture_progress(
    command: Command,
    cancel: &AtomicBool,
    progress: Option<ProgressSink>,
    input: Option<Vec<u8>>,
) -> Result<String, String> {
    execute_capture_polled(command, cancel, progress, &mut || {}, input)
}

fn execute_capture_with_input(
    command: Command,
    cancel: &AtomicBool,
    input: Option<Vec<u8>>,
) -> Result<String, String> {
    execute_capture_polled(command, cancel, None, &mut || {}, input)
}

#[cfg(test)]
thread_local! {
    static ARCHIVE_PROCESS_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ARCHIVE_TEST_FORCE_INDIVIDUAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ARCHIVE_TEST_FORCE_SNAPSHOT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn execute_capture_polled(
    mut command: Command,
    cancel: &AtomicBool,
    progress: Option<ProgressSink>,
    poll_progress: &mut dyn FnMut(),
    input: Option<Vec<u8>>,
) -> Result<String, String> {
    check_cancel(cancel)?;
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    #[cfg(test)]
    ARCHIVE_PROCESS_COUNT.with(|count| count.set(count.get() + 1));
    let stdout = child.stdout.take().ok_or("Missing stdout")?;
    let stderr = child.stderr.take().ok_or("Missing stderr")?;
    if let Some(input) = input
        && let Some(mut stdin) = child.stdin.take()
    {
        // A short-lived 7-Zip process may exit before consuming an unused
        // password (for example when listing an unencrypted archive). The
        // process status remains authoritative; a broken pipe is not fatal.
        let _ = stdin.write_all(&input);
        let _ = stdin.flush();
    }
    let read = |mut pipe: Box<dyn Read + Send>, progress: Option<ProgressSink>| {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let mut buffer = [0; 8192];
            let mut exceeded = false;
            // -bsp1 progress text overwrites itself with \r, \x08 (erase) and \n. Read at each chunk end.
            let mut pending = Vec::new();
            loop {
                let n = pipe.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                if let Some(sink) = &progress {
                    for &byte in &buffer[..n] {
                        if matches!(byte, b'\r' | b'\n' | 0x08) {
                            if let Some((percent, name)) = std::str::from_utf8(&pending)
                                .ok()
                                .and_then(parse_seven_zip_progress)
                            {
                                sink(percent, &name);
                            }
                            pending.clear();
                        } else if pending.len() < 4096 {
                            pending.push(byte);
                        }
                    }
                }
                if bytes.len() + n <= 64 * 1024 * 1024 {
                    bytes.extend_from_slice(&buffer[..n])
                } else {
                    exceeded = true;
                }
            }
            Ok::<_, std::io::Error>((bytes, exceeded))
        })
    };
    let out = read(Box::new(stdout), progress);
    let err = read(Box::new(stderr), None);
    let status = loop {
        poll_progress();
        if check_cancel(cancel).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out.join();
            let _ = err.join();
            return Err("Cancelled".into());
        }
        let status = match child.try_wait() {
            Ok(status) => status,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out.join();
                let _ = err.join();
                return Err(e.to_string());
            }
        };
        if let Some(status) = status {
            break status;
        }
        // Wait for short 7-Zip commands to finish immediately; a fixed sleep
        // used to add up to 50 ms even after the child had already exited.
        // Long jobs still check cancellation at most every 50 ms.
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::{
                Foundation::WAIT_FAILED, System::Threading::WaitForSingleObject,
            };
            // The Child owns a live Windows process handle until this loop ends.
            if unsafe { WaitForSingleObject(child.as_raw_handle().cast(), 50) } == WAIT_FAILED {
                thread::sleep(Duration::from_millis(50));
            }
        }
        #[cfg(not(windows))]
        thread::sleep(Duration::from_millis(50));
    };
    let (out, large) = out
        .join()
        .map_err(|_| "Archive output reader failed")?
        .map_err(|e| e.to_string())?;
    let (err, large_err) = err
        .join()
        .map_err(|_| "Archive error reader failed")?
        .map_err(|e| e.to_string())?;
    poll_progress();
    if large || large_err {
        return Err("Archive tool output exceeded 64 MiB".into());
    }
    if !status.success() {
        let message = String::from_utf8_lossy(&err);
        // Bundled 7-Zip: an "Enter password (will not be echoed):" line on standard output is also a password diagnostic.
        let prompt = if String::from_utf8_lossy(&out)
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case(SEVEN_ZIP_PASSWORD_PROMPT))
        {
            format!("\n{SEVEN_ZIP_PASSWORD_PROMPT}")
        } else {
            Default::default()
        };
        return Err(format!(
            "7-Zip failed ({status}): {}{prompt}",
            message.chars().take(2000).collect::<String>()
        ));
    }
    decode_tool_output(out)
}
/// 7-Zip output must be UTF-8 via -sccUTF-8. But the bundled 7zip+ (UzuCore) prints its header "7zip+α ... Copyright (c) ..."
/// in the OEM code page before -scc applies (Main.cpp ShowCopyrightAndHelp, α = CP949 A5 E1), so only that first line is read lossily.
fn decode_tool_output(out: Vec<u8>) -> Result<String, String> {
    let start = out
        .iter()
        .take_while(|b| matches!(b, b'\r' | b'\n'))
        .count();
    let end = out[start..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(out.len(), |p| start + p + 1);
    let banner = &out[start..end];
    if banner
        .windows(b"Copyright (c)".len())
        .any(|w| w == b"Copyright (c)")
    {
        let rest = std::str::from_utf8(&out[end..])
            .map_err(|e| format!("Invalid UTF-8 from archive tool: {e}"))?;
        return Ok(format!(
            "{}{}{rest}",
            String::from_utf8_lossy(&out[..start]),
            String::from_utf8_lossy(banner)
        ));
    }
    String::from_utf8(out).map_err(|e| format!("Invalid UTF-8 from archive tool: {e}"))
}
/// Supply a password through non-echoed stdin rather than the process command
/// line. `set_password` adds `-p` without a value, which asks 7-Zip for a new
/// password while creating/updating an archive. Read-only operations omit the
/// switch: 7-Zip prompts automatically when the archive needs a password.
fn password_stdin(
    command: &mut Command,
    password: Option<&str>,
    set_password: bool,
) -> Result<Option<Vec<u8>>, String> {
    let Some(password) = password.filter(|password| !password.is_empty()) else {
        return Ok(None);
    };
    if password.contains(['\0', '\n', '\r']) {
        return Err("Invalid archive password".into());
    }
    if set_password {
        command.arg("-p");
    }
    command.stdin(Stdio::piped());
    // A create/update with -p can prompt twice when the existing archive also
    // has an encrypted header: once to open it and once for the new password.
    // Supplying two identical lines covers that case; an unused trailing line
    // is harmlessly ignored because 7-Zip does not read input data from stdin.
    let repeats = if set_password { 2 } else { 1 };
    let mut input = Vec::with_capacity((password.len() + 1) * repeats);
    for _ in 0..repeats {
        input.extend_from_slice(password.as_bytes());
        input.push(b'\n');
    }
    Ok(Some(input))
}
/// Each prefix is checked before any descendant is admitted. Keep
/// malformed syntax distinct from a reserved device: a reserved parent
/// must never hide a malformed later component in an archive listing.
fn valid_member_component(component: &str) -> bool {
    !component.is_empty()
        && component != "."
        && component != ".."
        && !component.ends_with(['.', ' '])
        && !component
            .bytes()
            .any(|b| b < b' ' || b"<>\"|?*:".contains(&b))
}
fn validate_key(key: &str) -> Result<(), String> {
    let mut reserved_device = false;
    for (depth, component) in key.split(['/', '\\']).enumerate() {
        if depth >= 256 || !valid_member_component(component) {
            return Err(format!("Unsafe archive entry: {key:?}"));
        }
        reserved_device |= crate::names::is_reserved_device_name(component);
    }
    if reserved_device {
        return Err(format!("Reserved device entry: {key}"));
    }
    Ok(())
}
/// A decoded filesystem child is a single component, not an archive
/// pathname. Its already-admitted parent does not need validation again.
fn validate_decoded_child(relative: &str, name: &str, depth: usize) -> Result<(), String> {
    if depth > 256 || name.contains(['/', '\\']) || !valid_member_component(name) {
        return Err(format!("Unsafe archive entry: {relative:?}"));
    }
    if crate::names::is_reserved_device_name(name) {
        return Err(format!("Reserved device entry: {relative}"));
    }
    Ok(())
}
/// The common ASCII path needs no Unicode allocation. For Unicode keep
/// the full original lowercase operation, including contextual casing.
fn folded_manifest_key<'a>(relative: &'a str, scratch: &'a mut String) -> &'a str {
    if relative.is_ascii() {
        if !relative.bytes().any(|b| b.is_ascii_uppercase()) {
            return relative;
        }
        scratch.clear();
        scratch.push_str(relative);
        scratch.make_ascii_lowercase();
    } else {
        *scratch = relative.to_lowercase();
    }
    scratch
}
/// The bundled engine can list archives created on Unix that contain Windows
/// reserved device names (`NUL`, `CON`, `COM1`, etc.). These names must never
/// be materialized on Windows, but they should not prevent browsing and
/// extracting *other, safe* members. Only reserved-device names are skipped;
/// malformed paths, links, duplicate names and corrupt metadata still fail.
// Skip the intermediate separator-replacement allocation for the common
// forward-slash/no-separator member. Unicode folding and collision checks
// are byte-for-byte identical to the prior expression.
fn normalized_member_key(key: &str) -> String {
    if key.contains('\\') {
        key.replace('\\', "/").to_lowercase()
    } else {
        key.to_lowercase()
    }
}

#[test]
fn batch766_member_keys_match_prior_collision_normalization() {
    for key in [
        "",
        "ABC.TXT",
        "a/b.TXT",
        "a\\b.TXT",
        "\u{d55c}\u{ae00}\\\u{0130}.bin",
        "\u{039f}\u{03a3}/x",
        "\u{212a}.txt",
    ] {
        assert_eq!(
            normalized_member_key(key),
            key.replace('\\', "/").to_lowercase()
        );
    }
    assert_eq!(normalized_member_key("A\\B"), normalized_member_key("a/b"));
}

#[test]
#[ignore = "explicit archive member normalization benchmark"]
fn batch766_member_key_benchmark() {
    let keys: Vec<_> = (0..100_000)
        .map(|i| {
            if i % 10 == 0 {
                format!("folder\\File-{i}.TXT")
            } else {
                format!("folder/File-{i}.TXT")
            }
        })
        .collect();
    for _ in 0..3 {
        let t = std::time::Instant::now();
        let old: Vec<_> = keys
            .iter()
            .map(|k| k.replace('\\', "/").to_lowercase())
            .collect();
        let before = t.elapsed();
        let t = std::time::Instant::now();
        let new: Vec<_> = keys.iter().map(|k| normalized_member_key(k)).collect();
        let after = t.elapsed();
        assert_eq!(old, new);
        println!(
            "B766 names={} old_us={} new_us={}",
            keys.len(),
            before.as_micros(),
            after.as_micros()
        );
    }
}

fn parse_listing_with_devices_filtered(
    text: &str,
    skip_reserved: bool,
) -> Result<(Vec<ArchiveEntry>, Vec<String>), String> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut skipped_devices = Vec::new();
    // lines() understands both CRLF and LF. Do not allocate a second
    // complete copy of a potentially multi-megabyte 7-Zip listing.
    let mut lines = text.lines().peekable();
    while lines.peek().is_some() {
        let mut key = None;
        let mut dir = false;
        let mut size = 0;
        let mut size_known = true;
        let mut modified = None;
        for line in lines.by_ref().take_while(|line| !line.is_empty()) {
            if let Some(v) = line.strip_prefix("Path = ") {
                key = Some(v.to_owned())
            } else if let Some(v) = line.strip_prefix("Modified = ") {
                modified = parse_modified(v)
            } else if line == "Folder = +" {
                dir = true
            } else if let Some(v) = line.strip_prefix("Size = ") {
                if v.trim().is_empty() {
                    size_known = false;
                } else {
                    size = v.parse().map_err(|_| "Invalid archive entry size")?;
                }
            } else if let Some(v) = line.strip_prefix("Attributes = ") {
                dir |= v.starts_with('D');
                if v.contains('L') || v.contains("Reparse") {
                    return Err("Archive reparse entries are rejected".into());
                }
            } else if ["Symbolic Link = ", "Hard Link = ", "Reparse = "]
                .iter()
                .any(|prefix| {
                    line.strip_prefix(prefix)
                        .is_some_and(|value| !value.trim().is_empty())
                })
            {
                // 7-Zip writes an empty "Symbolic Link = " line for every TAR entry. Only links with a value are blocked.
                return Err("Archive links are rejected".into());
            }
        }
        if let Some(mut key) = key {
            // The ALZ and EGG handlers of the bundled 7zip+ report folders with a trailing separator like "folder\" (other formats "folder"). Strip it from folder entries only.
            if dir {
                key.truncate(key.trim_end_matches(['/', '\\']).len());
            }
            if let Err(error) = validate_key(&key) {
                if skip_reserved && error.starts_with("Reserved device entry: ") {
                    skipped_devices.push(key);
                    continue;
                }
                return Err(error);
            }
            if !seen.insert(normalized_member_key(&key)) {
                return Err("Duplicate archive entry names are rejected".into());
            }
            entries.push(ArchiveEntry {
                key,
                is_dir: dir,
                size,
                size_known,
                modified,
            })
        }
    }
    Ok((entries, skipped_devices))
}

#[cfg(test)]
fn parse_listing(text: &str) -> Result<Vec<ArchiveEntry>, String> {
    parse_listing_with_devices_filtered(text, false).map(|(entries, _)| entries)
}
#[cfg(test)]
#[test]
fn batch415_listing_parses_crlf_lf_and_last_record_without_copy() {
    let text = "Path = dir\nFolder = +\nSize = 0\n\nPath = dir/a.txt\nSize = 7";
    let lf = parse_listing(text).unwrap();
    let crlf = parse_listing(&text.replace('\n', "\r\n")).unwrap();
    assert_eq!(lf.len(), 2);
    assert_eq!(crlf.len(), 2);
    for (a, b) in lf.iter().zip(&crlf) {
        assert_eq!(
            (&a.key, a.is_dir, a.size, a.size_known),
            (&b.key, b.is_dir, b.size, b.size_known)
        );
    }
    assert_eq!((&lf[1].key[..], lf[1].size), ("dir/a.txt", 7));
}
/// Some single-stream 7zip+ handlers emit `Size = ...` without `Path =`
/// under `l -slt -ba`, although extraction produces one real file.
/// Derive that one output file's name using the same wrapper suffix as 7z x.
fn stream_member_name(path: &Path) -> Option<String> {
    let filename = path.file_name()?.to_str()?;
    let lower = filename.to_ascii_lowercase();
    let suffixes = [
        (".tar.bzip2", ".tar"),
        (".tar.bz2", ".tar"),
        (".tar.zstd", ".tar"),
        (".tar.zst", ".tar"),
        (".tar.gzip", ".tar"),
        (".tar.gz", ".tar"),
        (".tar.xz", ".tar"),
        (".tar.z", ".tar"),
        (".tgz", ".tar"),
        (".tpz", ".tar"),
        (".tbz2", ".tar"),
        (".tbz", ".tar"),
        (".txz", ".tar"),
        (".tzst", ".tar"),
        (".taz", ".tar"),
        (".bzip2", ""),
        (".bz2", ""),
        (".gzip", ""),
        (".gz", ""),
        (".zstd", ""),
        (".zst", ""),
        (".lzma86", ""),
        (".lzma", ""),
        (".xz", ""),
        (".z", ""),
    ];
    let (suffix, append) = suffixes
        .into_iter()
        .find(|(suffix, _)| lower.ends_with(suffix))?;
    let stem = &filename[..filename.len().checked_sub(suffix.len())?];
    if stem.is_empty() {
        return None;
    }
    let member = format!("{stem}{append}");
    validate_key(&member).ok()?;
    Some(member)
}
/// For RPM with a bzip2-wrapped cpio member, `-ba` omits the only Path.
/// A regular 7zip+ listing exposes the nested filename. The decoder removes
/// the trailing `.bz2` when extracting; the outer .rpm name is unrelated.
fn rpm_member_name(
    archive: &Path,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let mut cmd = command()?;
    cmd.args(["l", "-slt", "-sccUTF-8"]);
    let input = password_stdin(&mut cmd, password, false)?;
    cmd.arg("--").arg(archive);
    let listing = execute_with_input(cmd, cancel, input)?;
    let archive_name = archive.to_string_lossy();
    let inner = listing
        .lines()
        .filter_map(|line| line.strip_prefix("Path = "))
        .rfind(|name| !name.is_empty() && !name.eq_ignore_ascii_case(&archive_name))
        .ok_or("RPM payload has no named member")?;
    let name = inner
        .strip_suffix(".bz2")
        .or_else(|| inner.strip_suffix(".BZ2"))
        .unwrap_or(inner);
    validate_key(name)?;
    Ok(name.to_owned())
}
/// Lists an archive for an archive pane. Original TNXArchiveEnumerator: SetArchive FUN_0045e8b0 re-opens only when the path changes
/// (lstrcmpiW); an empty path closes it, a missing file or a failed open (FUN_0040442c / FUN_00405858, the Ark reader) clears the path;
/// FUN_0045f01c closes it, the constructor FUN_0045e6b8 (enumerator kind 3) / destructor FUN_0045e7a0 create and free it, and
/// FUN_0045ea36 looks an inner path up (FUN_00406724 / FUN_004066e4).
/// NDR reads the whole listing with the bundled 7-Zip instead of keeping a reader open.
pub fn list(archive: &Path, password: Option<&str>) -> Result<Vec<ArchiveEntry>, String> {
    list_cancel(archive, password, &AtomicBool::new(false))
}
/// Same validated browsing result as `list`, plus Windows reserved device
/// entries that were intentionally hidden rather than exposed as filesystem
/// paths. Callers can show a warning without marking the entire archive bad.
pub fn list_with_skipped_devices(
    archive: &Path,
    password: Option<&str>,
) -> Result<(Vec<ArchiveEntry>, Vec<String>), String> {
    list_with_skipped_devices_cancel(archive, password, &AtomicBool::new(false))
}
/// Archive pane navigation must cancel a superseded engine listing.
pub fn list_with_skipped_devices_cancel(
    archive: &Path,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(Vec<ArchiveEntry>, Vec<String>), String> {
    list_details(archive, password, cancel).map(|(entries, _, _, skipped)| (entries, skipped))
}
fn list_cancel(
    archive: &Path,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Vec<ArchiveEntry>, String> {
    list_details(archive, password, cancel).map(|(entries, _, _, _)| entries)
}
fn list_details(
    archive: &Path,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(Vec<ArchiveEntry>, HashSet<String>, bool, Vec<String>), String> {
    if !bundled_can_browse(archive) {
        return Err(format!(
            "Archive format not supported by bundled 7-Zip: {}",
            archive.display()
        ));
    }
    ensure_plain_path(archive)?;
    let archive = resolve_archive_path(archive).map_err(|e| e.to_string())?;
    let mut cmd = command()?;
    cmd.args(["l", "-slt", "-ba", "-sccUTF-8"]);
    let input = password_stdin(&mut cmd, password, false)?;
    cmd.arg("--").arg(&archive);
    // Some real ISO9660/UDF hybrid discs have a broken UDF header. 7zip+
    // autodetects UDF and returns exit 2 even when ISO9660 is perfectly
    // readable. Retry *only .iso files*, and only after autodetect fails.
    // Extraction must use the same handler as the successful listing.
    let (text, iso9660_fallback) = match execute_with_input(cmd, cancel, input) {
        Ok(text) => (text, false),
        Err(first)
            if archive_format(&archive).as_deref() == Some("iso") && !password_failure(&first) =>
        {
            check_cancel(cancel)?;
            let mut retry = command()?;
            retry.args(["l", "-tiso", "-slt", "-ba", "-sccUTF-8"]);
            let input = password_stdin(&mut retry, password, false)?;
            retry.arg("--").arg(&archive);
            (
                execute_with_input(retry, cancel, input)
                    .map_err(|error| format!("{first}; ISO9660 fallback failed: {error}"))?,
                true,
            )
        }
        Err(error) => return Err(error),
    };
    reject_unavailable_archive_methods(&archive, &text)?;
    let (mut entries, skipped_devices) = parse_listing_with_devices_filtered(&text, true)?;
    // 7zip+ omits Path for many single-member wrapper streams (bzip2, xz,
    // Zstandard, compress .Z), despite being able to extract them normally.
    if entries.is_empty() {
        if archive_format(&archive).as_deref() == Some("rpm") {
            let inner = rpm_member_name(&archive, password, cancel)?;
            entries.push(ArchiveEntry {
                key: inner,
                is_dir: false,
                size: 0,
                size_known: false,
                modified: None,
            });
        } else if let Some(inner) = stream_member_name(&archive) {
            entries.push(ArchiveEntry {
                key: inner,
                is_dir: false,
                size: 0,
                size_known: false,
                modified: None,
            });
        }
    }
    // Concatenated GZip streams can report only the first member's ISIZE to
    // `l -slt -ba` (real tgz fixture: 168 bytes reported, 7168 extracted).
    // That Size is not reliable enough for the output-size assertion.
    if archive_format(&archive)
        .is_some_and(|f| matches!(f.as_str(), "gz" | "gzip" | "tar.gz" | "tgz" | "tpz"))
    {
        for entry in &mut entries {
            if !entry.is_dir {
                entry.size_known = false;
            }
        }
    }
    let mut encrypted = HashSet::new();
    let mut key: Option<&str> = None;
    let mut is_encrypted = false;
    for line in text.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if is_encrypted && let Some(path) = key {
                encrypted.insert(path.to_owned());
            }
            key = None;
            is_encrypted = false;
        } else if key.is_none() && line.starts_with("Path = ") {
            key = line.strip_prefix("Path = ");
        } else if line == "Encrypted = +" {
            is_encrypted = true;
        }
    }
    Ok((entries, encrypted, iso9660_fallback, skipped_devices))
}
/// The bundled 7zip+ can *list* a 7z with the proprietary extension codec ID
/// 04F71101 (Zstandard) but cannot decode its payload. Two independent public
/// test suites reproduce `7z t`: Unsupported Method. Reject before navigation
/// or extraction, while keeping ZIPX-ZSTD and tar.zst supported.
fn reject_unavailable_archive_methods(path: &Path, listing: &str) -> Result<(), String> {
    if archive_format(path).as_deref() == Some("7z")
        && listing
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case("Method = 04F71101"))
    {
        return Err("This 7z archive uses Zstandard method 04F71101, which the bundled archive engine cannot extract.".into());
    }
    Ok(())
}
fn inspect_tree(path: &Path) -> Result<(), String> {
    let mut pending = vec![path.to_owned()];
    while let Some(path) = pending.pop() {
        ensure_plain_path(&path)?;
        let metadata = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if is_reparse(&metadata) {
            return Err("Reparse point rejected".into());
        }
        if metadata.is_dir() {
            for e in fs::read_dir(&path).map_err(|e| e.to_string())? {
                pending.push(e.map_err(|e| e.to_string())?.path());
            }
        } else if !metadata.is_file() {
            return Err("Non-file archive entry rejected".into());
        }
    }
    Ok(())
}
/// Cancellable native copy for an existing archive. Unlike copying only
/// its main stream, CopyFileEx retains the Windows file-copy semantics
/// (including alternate data streams on supported volumes). Both paths
/// belong to the already validated archive transaction.
#[cfg(windows)]
fn copy_existing_archive(source: &Path, target: &Path, cancel: &AtomicBool) -> Result<(), String> {
    copy_existing_archive_inner(source, target, cancel, None)
}

#[cfg(windows)]
fn copy_existing_archive_inner(
    source: &Path,
    target: &Path,
    cancel: &AtomicBool,
    cancel_after_bytes: Option<u64>,
) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            COPY_FILE_FAIL_IF_EXISTS, CopyFileExW, PROGRESS_CANCEL, PROGRESS_CONTINUE,
        },
    };
    struct CopyContext<'a> {
        cancel: &'a AtomicBool,
        cancel_after_bytes: Option<u64>,
    }
    unsafe extern "system" fn progress(
        _: i64,
        transferred: i64,
        _: i64,
        _: i64,
        _: u32,
        _: u32,
        _: HANDLE,
        _: HANDLE,
        data: *const std::ffi::c_void,
    ) -> u32 {
        // CopyFileEx invokes this synchronously; context outlives the call.
        let context = unsafe { &*data.cast::<CopyContext<'_>>() };
        if context
            .cancel_after_bytes
            .is_some_and(|n| transferred >= 0 && transferred as u64 >= n)
        {
            context.cancel.store(true, Ordering::Relaxed);
        }
        if context.cancel.load(Ordering::Relaxed) {
            PROGRESS_CANCEL
        } else {
            PROGRESS_CONTINUE
        }
    }
    check_cancel(cancel)?;
    ensure_plain_path(source)?;
    let source = resolve_archive_path(source)?;
    let parent = resolve_archive_path(
        target
            .parent()
            .ok_or("Archive staging path has no parent")?,
    )?;
    let target = parent.join(
        target
            .file_name()
            .ok_or("Archive staging path has no name")?,
    );
    let wide = |p: &Path| {
        p.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<u16>>()
    };
    let (src, dst) = (wide(&source), wide(&target));
    let context = CopyContext {
        cancel,
        cancel_after_bytes,
    };
    let result = unsafe {
        CopyFileExW(
            src.as_ptr(),
            dst.as_ptr(),
            Some(progress),
            std::ptr::from_ref(&context).cast(),
            std::ptr::null_mut(),
            COPY_FILE_FAIL_IF_EXISTS,
        )
    };
    if result == 0 {
        let error = std::io::Error::last_os_error();
        check_cancel(cancel)?;
        return Err(error.to_string());
    }
    // Stage cleanup must remain possible even if the original is read-only
    // and cancellation arrives immediately after the native copy returns.
    let mut permissions = fs::metadata(&target)
        .map_err(|e| e.to_string())?
        .permissions();
    permissions.set_readonly(false);
    fs::set_permissions(&target, permissions).map_err(|e| e.to_string())?;
    check_cancel(cancel)
}
#[cfg(not(windows))]
fn copy_existing_archive(source: &Path, target: &Path, cancel: &AtomicBool) -> Result<(), String> {
    copy_tree(source, target, cancel, &mut Vec::new())
}

#[cfg(windows)]
#[test]
fn batch8101_existing_archive_native_copy_preserves_streams_and_refuses_overwrite() {
    let root = unique_path(&std::env::temp_dir(), "ndr-archive-native-copy");
    fs::create_dir(&root).unwrap();
    let src = root.join("source.zip");
    let dst = root.join("staged.zip");
    let data = vec![0x37u8; 8 * 1024 * 1024];
    fs::write(&src, &data).unwrap();
    let stream = |p: &Path| PathBuf::from(format!("{}:ndr-test-stream", p.display()));
    let has_stream = fs::write(stream(&src), b"alternate stream").is_ok();
    let flag = AtomicBool::new(false);
    copy_existing_archive(&src, &dst, &flag).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), data);
    if has_stream {
        assert_eq!(fs::read(stream(&dst)).unwrap(), b"alternate stream");
    }
    fs::write(&dst, b"existing").unwrap();
    assert!(copy_existing_archive(&src, &dst, &flag).is_err());
    assert_eq!(fs::read(&dst).unwrap(), b"existing");
    flag.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(copy_existing_archive(&src, &root.join("cancelled.zip"), &flag).is_err());
    assert!(!root.join("cancelled.zip").exists());
    assert_eq!(fs::read(&src).unwrap(), data);
    fs::remove_dir_all(&root).unwrap();
}

#[cfg(windows)]
#[test]
fn batch8521_native_archive_copy_cancels_in_callback_and_retains_readonly_source() {
    let root = unique_path(&std::env::temp_dir(), "ndr-archive-cancel-callback");
    fs::create_dir(&root).unwrap();
    let src = root.join("source.zip");
    let dst = root.join("staged.zip");
    let data = vec![0x59u8; 16 * 1024 * 1024];
    fs::write(&src, &data).unwrap();
    let mut permission = fs::metadata(&src).unwrap().permissions();
    permission.set_readonly(true);
    fs::set_permissions(&src, permission).unwrap();
    let flag = AtomicBool::new(false);
    let interrupted = copy_existing_archive_inner(&src, &dst, &flag, Some(1));
    assert_eq!(interrupted.unwrap_err(), "Cancelled");
    assert!(flag.load(std::sync::atomic::Ordering::Relaxed));
    assert!(
        !dst.exists(),
        "CopyFileEx PROGRESS_CANCEL removes partial destination"
    );
    assert_eq!(fs::read(&src).unwrap(), data);
    assert!(fs::metadata(&src).unwrap().permissions().readonly());
    flag.store(false, std::sync::atomic::Ordering::Relaxed);
    copy_existing_archive(&src, &dst, &flag).unwrap();
    assert!(!fs::metadata(&dst).unwrap().permissions().readonly());
    assert!(fs::metadata(&src).unwrap().permissions().readonly());
    let mut permission = fs::metadata(&src).unwrap().permissions();
    permission.set_readonly(false);
    fs::set_permissions(&src, permission).unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Receipts are collected only for move-into-archive operations. An
/// archive publication may take arbitrarily long after a file was copied.
/// Never recursively delete a live source tree on the strength of that
/// earlier copy. Verify the actual copied objects again after publication.
type MoveIdentity = (u32, u64, u64);

struct MoveReceipt {
    source: PathBuf,
    identity: Option<MoveIdentity>,
    file: Option<(PathBuf, u64, Option<std::time::SystemTime>)>,
}

fn record_move_directory(source: &Path, receipts: &mut Option<Vec<MoveReceipt>>) {
    if let Some(receipts) = receipts {
        receipts.push(MoveReceipt {
            source: source.to_owned(),
            identity: crate::native::folder_size_identity(source).filter(|(_, id, _)| *id != 0),
            file: None,
        });
    }
}

/// After a successful archive commit, delete only the exact, unchanged
/// file represented by the snapshot. Keep a single locked source handle
/// at a time, and compare bytes as well as identity/length/time so a
/// same-size edit with restored timestamps cannot be lost.
fn remove_moved_sources(
    receipts: Vec<MoveReceipt>,
    cancel: &AtomicBool,
    buffers: &mut (Vec<u8>, Vec<u8>),
) -> Result<(), String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    for receipt in receipts.into_iter().rev() {
        check_cancel(cancel)?;
        let source = &receipt.source;
        ensure_plain_path(source)?;
        let changed = || {
            format!(
                "Archive committed; source retained because it changed or cannot be verified: {}",
                source.display()
            )
        };
        let identity = receipt.identity.ok_or_else(changed)?;
        if let Some((stage, len, modified)) = receipt.file {
            let (mut input, delete_right) = crate::fsops::open_transfer_source(source, len, true)?;
            delete_right.as_ref().map_err(Clone::clone)?;
            let metadata = input.metadata().map_err(|e| e.to_string())?;
            if crate::fsops::file_object_identity(&input) != Some(identity)
                || !metadata.is_file()
                || metadata.len() != len
                || metadata.modified().ok() != modified
            {
                return Err(changed());
            }
            let mut snapshot = crate::fsops::open_read(&stage)?;
            if snapshot.metadata().map_err(|e| e.to_string())?.len() != len {
                return Err(changed());
            }
            let capacity = len.min(1024 * 1024) as usize;
            let (a, b) = buffers;
            if a.len() < capacity {
                a.resize(capacity, 0);
                b.resize(capacity, 0);
            }
            let mut remaining = len;
            while remaining > 0 {
                check_cancel(cancel)?;
                let count = remaining.min(capacity as u64) as usize;
                input
                    .read_exact(&mut a[..count])
                    .map_err(|e| e.to_string())?;
                snapshot
                    .read_exact(&mut b[..count])
                    .map_err(|e| e.to_string())?;
                if a[..count] != b[..count] {
                    return Err(changed());
                }
                remaining -= count as u64;
            }
            check_cancel(cancel)?;
            crate::fsops::finish_transfer_source(input, source, delete_right)?;
        } else {
            // The directory is removed by handle only if it is still the
            // same directory and empty. Never consume newly added children,
            // even if they appear after the last metadata check.
            let directory = fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES | DELETE)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(source)
                .map_err(|e| e.to_string())?;
            let meta = directory.metadata().map_err(|e| e.to_string())?;
            if !meta.is_dir() || crate::fsops::file_object_identity(&directory) != Some(identity) {
                return Err(changed());
            }
            check_cancel(cancel)?;
            crate::fsops::finish_transfer_source(directory, source, Ok(()))?;
        }
    }
    Ok(())
}

/// Verified move snapshots used by callers that publish an archive themselves
/// (for example the multi-volume rebuild path). Keep the snapshot directory
/// alive until `remove` runs: source files are compared byte-for-byte against
/// it before deletion.
pub struct MoveSnapshot {
    receipts: Vec<MoveReceipt>,
}

impl MoveSnapshot {
    pub fn remove(self, cancel: &AtomicBool) -> Result<(), String> {
        let mut buffers = (Vec::new(), Vec::new());
        remove_moved_sources(self.receipts, cancel, &mut buffers)
    }
}

/// Copy `sources` under `destination` and return the receipts that authorize
/// their later verified removal. The caller owns and must keep `destination`
/// until the returned snapshot is removed or dropped.
pub fn snapshot_sources_for_move(
    sources: &[PathBuf],
    destination: &Path,
    cancel: &AtomicBool,
) -> Result<MoveSnapshot, String> {
    check_cancel(cancel)?;
    ensure_plain_path(destination)?;
    fs::create_dir(destination).map_err(|e| e.to_string())?;
    let mut receipts = Some(Vec::new());
    let mut names = HashSet::new();
    let mut buffer = Vec::new();
    for source in sources {
        check_cancel(cancel)?;
        ensure_plain_path(source)?;
        let name = source.file_name().ok_or("Cannot move a filesystem root")?;
        let text = name
            .to_str()
            .ok_or("Archive source filename must be Unicode")?;
        validate_key(text)?;
        if !names.insert(text.to_lowercase()) {
            return Err("Duplicate archive source names".into());
        }
        copy_tree_recorded(
            source,
            &destination.join(name),
            cancel,
            &mut buffer,
            &mut receipts,
        )?;
    }
    Ok(MoveSnapshot {
        receipts: receipts.unwrap_or_default(),
    })
}

/// The snapshot owns its destination and never changes the original.
/// Depth-first iteration avoids queuing every file/path pair in wide
/// directories; restore directory metadata immediately after its children.
#[cfg(test)]
fn copy_tree(
    source: &Path,
    target: &Path,
    cancel: &AtomicBool,
    buffer: &mut Vec<u8>,
) -> Result<(), String> {
    copy_tree_recorded(source, target, cancel, buffer, &mut None)
}

fn copy_tree_recorded(
    source: &Path,
    target: &Path,
    cancel: &AtomicBool,
    buffer: &mut Vec<u8>,
    receipts: &mut Option<Vec<MoveReceipt>>,
) -> Result<(), String> {
    struct Frame {
        target: PathBuf,
        metadata: fs::Metadata,
        children: fs::ReadDir,
    }
    fn enter(
        source: &Path,
        target: &Path,
        cancel: &AtomicBool,
        buffer: &mut Vec<u8>,
        receipts: &mut Option<Vec<MoveReceipt>>,
    ) -> Result<Option<Frame>, String> {
        use std::io::Write;
        check_cancel(cancel)?;
        let metadata = crate::fsops::plain_metadata(source)?
            .ok_or_else(|| format!("Archive source does not exist: {}", source.display()))?;
        if is_reparse(&metadata) {
            return Err("Archive source links are rejected".into());
        }
        if metadata.is_dir() {
            record_move_directory(source, receipts);
            fs::create_dir(target).map_err(|e| e.to_string())?;
            let children = fs::read_dir(source).map_err(|e| e.to_string())?;
            return Ok(Some(Frame {
                target: target.to_owned(),
                metadata,
                children,
            }));
        }
        if !metadata.is_file() {
            return Err("Only ordinary archive sources are supported".into());
        }
        let mut input = crate::fsops::open_read_sequential(source, metadata.len())?;
        let opened = input.metadata().map_err(|e| e.to_string())?;
        if !opened.is_file()
            || is_reparse(&opened)
            || opened.len() != metadata.len()
            || opened.modified().ok() != metadata.modified().ok()
        {
            return Err("Archive source changed before taking the snapshot".into());
        }
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)
            .map_err(|e| e.to_string())?;
        let buffer_len = metadata.len().min(1024 * 1024) as usize;
        // Empty/tiny files do not require a 4 KiB staging allocation.
        if buffer.len() < buffer_len {
            buffer.resize(buffer_len, 0);
        }
        let mut copied = 0;
        while copied < metadata.len() {
            check_cancel(cancel)?;
            let want = (metadata.len() - copied).min(buffer_len as u64) as usize;
            let n = match input.read(&mut buffer[..want]) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result.map_err(|e| e.to_string())?,
            };
            if n == 0 {
                break;
            }
            output.write_all(&buffer[..n]).map_err(|e| e.to_string())?;
            copied += n as u64;
        }
        check_cancel(cancel)?;
        let current = input.metadata().map_err(|e| e.to_string())?;
        if copied != metadata.len()
            || current.len() != metadata.len()
            || current.modified().ok() != metadata.modified().ok()
        {
            return Err("Archive source changed while taking the snapshot".into());
        }
        crate::fsops::preserve_times(&output, &metadata)?;
        output
            .set_permissions(metadata.permissions())
            .map_err(|e| e.to_string())?;
        if let Some(receipts) = receipts {
            receipts.push(MoveReceipt {
                source: source.to_owned(),
                identity: crate::fsops::file_object_identity(&input),
                file: Some((target.to_owned(), metadata.len(), metadata.modified().ok())),
            });
        }
        Ok(None)
    }
    let Some(root) = enter(source, target, cancel, buffer, receipts)? else {
        return Ok(());
    };
    let mut stack = vec![root];
    while let Some(frame) = stack.last_mut() {
        check_cancel(cancel)?;
        if let Some(child) = frame.children.next() {
            let child = child.map_err(|e| e.to_string())?;
            let target = frame.target.join(child.file_name());
            let source = child.path();
            if let Some(next) = enter(&source, &target, cancel, buffer, receipts)? {
                if stack.len() >= 256 {
                    return Err("Archive source exceeds supported directory depth".into());
                }
                stack.push(next);
            }
        } else {
            let Frame {
                target,
                metadata,
                children,
            } = stack.pop().unwrap();
            drop(children);
            let mut options = fs::OpenOptions::new();
            options.write(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                options.custom_flags(0x02000000);
            }
            let directory = options.open(&target).map_err(|e| e.to_string())?;
            crate::fsops::preserve_times(&directory, &metadata)?;
            directory
                .set_permissions(metadata.permissions())
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn set_readonly(path: &Path, readonly: bool) -> std::io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    if permissions.readonly() != readonly {
        permissions.set_readonly(readonly);
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

fn remove_file_clearing_readonly(path: &Path) -> std::io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if is_reparse(&metadata) || !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a plain file",
        ));
    }
    if !metadata.permissions().readonly() {
        return fs::remove_file(path);
    }
    set_readonly(path, false)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = set_readonly(path, true);
            Err(error)
        }
    }
}

fn remove_dir_clearing_readonly(path: &Path) -> std::io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if is_reparse(&metadata) || !metadata.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a plain directory",
        ));
    }
    if !metadata.permissions().readonly() {
        return fs::remove_dir(path);
    }
    set_readonly(path, false)?;
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = set_readonly(path, true);
            Err(error)
        }
    }
}

/// Best-effort removal for staging/backup trees owned by archive operations.
/// Read-only attributes are cleared only on ordinary files/directories and
/// restored if removal fails. Reparse points are never traversed.
pub(crate) fn remove_tree_clearing_readonly(path: &Path) -> std::io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if is_reparse(&metadata) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "reparse point in archive staging tree",
        ));
    }
    if metadata.is_dir() {
        for child in fs::read_dir(path)? {
            remove_tree_clearing_readonly(&child?.path())?;
        }
        remove_dir_clearing_readonly(path)
    } else if metadata.is_file() {
        remove_file_clearing_readonly(path)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "non-file in archive staging tree",
        ))
    }
}

/// Remove an archive-owned staging tree without following reparse points.
/// Read-only attributes copied from extracted files must not leave plaintext
/// or source snapshots behind.
pub fn remove_staging_tree(path: &Path) -> Result<(), String> {
    remove_tree_clearing_readonly(path).map_err(|e| e.to_string())
}

struct Commit {
    installed: Vec<PathBuf>,
    backups: Vec<(PathBuf, PathBuf)>,
    dirs: Vec<PathBuf>,
}
impl Commit {
    #[cfg(test)]
    fn merge(
        &mut self,
        stage: &Path,
        dest: &Path,
        backup: &Path,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        self.merge_resolved(stage, dest, backup, cancel, &mut |_, _| {
            ConflictChoice::Overwrite
        })
    }
    fn merge_resolved(
        &mut self,
        stage: &Path,
        dest: &Path,
        backup: &Path,
        cancel: &AtomicBool,
        resolver: &mut dyn FnMut(&Path, &Path) -> ConflictChoice,
    ) -> Result<(), String> {
        self.merge_entry(stage, dest, backup, cancel, resolver, false)
    }
    fn install_tree(
        &mut self,
        stage: &Path,
        dest: &Path,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        let mut pending = vec![(stage.to_owned(), dest.to_owned())];
        while let Some((source, target)) = pending.pop() {
            check_cancel(cancel)?;
            let m = fs::symlink_metadata(&source).map_err(|e| e.to_string())?;
            if is_reparse(&m) {
                return Err("Reparse point rejected".into());
            }
            if m.is_dir() {
                dirs.push(target.clone());
                for child in fs::read_dir(&source).map_err(|e| e.to_string())? {
                    let child = child.map_err(|e| e.to_string())?;
                    pending.push((child.path(), target.join(child.file_name())));
                }
            } else if m.is_file() {
                files.push(target);
            } else {
                return Err("Non-file archive entry rejected".into());
            }
        }
        check_cancel(cancel)?;
        rename_new(stage, dest)?;
        self.installed.extend(files);
        self.dirs.extend(dirs);
        Ok(())
    }

    fn merge_entry(
        &mut self,
        stage: &Path,
        dest: &Path,
        backup: &Path,
        cancel: &AtomicBool,
        resolver: &mut dyn FnMut(&Path, &Path) -> ConflictChoice,
        prompt_directory: bool,
    ) -> Result<(), String> {
        check_cancel(cancel)?;
        ensure_plain_path(dest)?;
        if stage.is_dir() {
            if dest.exists() {
                if !dest.is_dir() {
                    return Err(format!("Directory/file collision: {}", dest.display()));
                }
                if prompt_directory {
                    match resolver(stage, dest) {
                        ConflictChoice::Skip => return Ok(()),
                        // C# IsArchiveEntryNewer: merge only when the entry is newer.
                        ConflictChoice::OverwriteNewer if !entry_newer(stage, dest) => {
                            return Ok(());
                        }
                        ConflictChoice::Cancel => {
                            return Err("Archive extraction cancelled at a folder conflict".into());
                        }
                        ConflictChoice::Rename => {
                            let candidate = renamed_destination(dest)?;
                            return self.install_tree(stage, &candidate, cancel);
                        }
                        ConflictChoice::ReplaceFolder => {
                            // Only a subtree that will actually be replaced
                            // needs recursive destination validation.
                            inspect_tree(dest)?;
                            let saved = unique_path(backup, "folder");
                            rename_new(dest, &saved)?;
                            self.backups.push((dest.to_owned(), saved));
                            check_cancel(cancel)?;
                            return self.install_tree(stage, dest, cancel);
                        }
                        ConflictChoice::Overwrite
                        | ConflictChoice::OverwriteNewer
                        | ConflictChoice::Resume => {}
                    }
                }
            } else {
                // The source and target are on the same volume. A complete
                // validated subtree can be published as one no-replace move.
                // Keep the rollback journal at the subtree root.
                return self.install_tree(stage, dest, cancel);
            }
            for e in fs::read_dir(stage).map_err(|e| e.to_string())? {
                let e = e.map_err(|e| e.to_string())?;
                self.merge_entry(
                    &e.path(),
                    &dest.join(e.file_name()),
                    backup,
                    cancel,
                    resolver,
                    true,
                )?;
            }
        } else {
            let mut dest = dest.to_owned();
            if dest.exists() {
                if dest.is_dir() {
                    return Err(format!("File/directory collision: {}", dest.display()));
                }
                match resolver(stage, &dest) {
                    ConflictChoice::Skip => return Ok(()),
                    ConflictChoice::OverwriteNewer if !entry_newer(stage, &dest) => return Ok(()),
                    ConflictChoice::Cancel => {
                        return Err(
                            "Archive extraction cancelled at an existing-file conflict".into()
                        );
                    }
                    ConflictChoice::Rename => {
                        let name = dest
                            .file_name()
                            .ok_or("Invalid archive destination")?
                            .to_string_lossy()
                            .into_owned();
                        let parent = dest.parent().ok_or("Invalid archive destination parent")?;
                        // Fixed: for files the number goes before the extension ("report (1).txt"). Previously it became "report.txt (1)" and broke the extension association.
                        let (stem, extension) = match name.rfind('.') {
                            Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
                            _ => (name.as_str(), ""),
                        };
                        let mut index = 1;
                        loop {
                            let candidate = parent.join(format!("{stem} ({index}){extension}"));
                            if fs::symlink_metadata(&candidate).is_err() {
                                dest = candidate;
                                break;
                            }
                            index += 1;
                        }
                    }
                    ConflictChoice::Overwrite
                    | ConflictChoice::OverwriteNewer
                    | ConflictChoice::Resume
                    | ConflictChoice::ReplaceFolder => {
                        let saved = unique_path(backup, "old");
                        rename_new(&dest, &saved)?;
                        self.backups.push((dest.to_owned(), saved));
                    }
                }
            }
            check_cancel(cancel)?;
            rename_new(stage, &dest)?;
            self.installed.push(dest.to_owned());
        }
        Ok(())
    }
}
/// C# IsArchiveEntryNewer: whether an extracted entry (original time kept) is newer than the destination. Not when the time is unknown.
fn entry_newer(stage: &Path, dest: &Path) -> bool {
    match (
        fs::metadata(stage).and_then(|m| m.modified()),
        fs::metadata(dest).and_then(|m| m.modified()),
    ) {
        (Ok(entry), Ok(target)) => entry > target,
        _ => false,
    }
}
impl Commit {
    fn rollback(&self) -> Result<(), String> {
        let mut errors = Vec::new();
        for p in self.installed.iter().rev() {
            let result = remove_file_clearing_readonly(p);
            if let Err(e) = result {
                errors.push(e.to_string())
            }
        }
        for p in self.dirs.iter().rev() {
            if let Err(e) = remove_dir_clearing_readonly(p) {
                errors.push(e.to_string())
            }
        }
        for (p, saved) in self.backups.iter().rev() {
            if let Err(e) = rename_new(saved, p) {
                errors.push(format!(
                    "{} retained at {}: {e}",
                    p.display(),
                    saved.display()
                ))
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}
fn renamed_destination(dest: &Path) -> Result<PathBuf, String> {
    let name = dest
        .file_name()
        .ok_or("Invalid archive target name")?
        .to_string_lossy();
    let parent = dest.parent().ok_or("Invalid archive target parent")?;
    for index in 1..u64::MAX {
        let candidate = parent.join(format!("{name} ({index})"));
        if fs::symlink_metadata(&candidate).is_err() {
            return Ok(candidate);
        }
    }
    Err("No unused archive destination name".into())
}
fn commit_aggregate(
    stage: &Path,
    destination: &Path,
    cancel: &AtomicBool,
    resolver: &mut dyn FnMut(&Path, &Path) -> ConflictChoice,
) -> Result<(), String> {
    inspect_tree(stage)?;
    commit_checked_aggregate(stage, destination, cancel, resolver)
}

fn commit_checked_aggregate(
    stage: &Path,
    destination: &Path,
    cancel: &AtomicBool,
    resolver: &mut dyn FnMut(&Path, &Path) -> ConflictChoice,
) -> Result<(), String> {
    ensure_plain_path(stage)?;
    ensure_plain_path(destination)?;
    check_cancel(cancel)?;
    if !destination.exists() {
        return rename_new(stage, destination);
    }
    // Each destination actually touched is checked by merge_entry.
    // Unrelated directory trees are neither scanned nor modified.
    if !destination.is_dir() {
        return Err("Extraction destination is not a directory".into());
    }
    let parent = stage_parent(destination);
    let backup = unique_path(parent, "backup");
    fs::create_dir(&backup).map_err(|e| e.to_string())?;
    let mut commit = Commit {
        installed: Vec::new(),
        backups: Vec::new(),
        dirs: Vec::new(),
    };
    if let Err(error) = commit.merge_resolved(stage, destination, &backup, cancel, resolver) {
        if let Err(rollback) = commit.rollback() {
            return Err(format!(
                "{error}; rollback incomplete: {rollback}; backup retained: {}",
                backup.display()
            ));
        }
        let _ = remove_tree_clearing_readonly(&backup);
        return Err(error);
    }
    remove_tree_clearing_readonly(&backup).map_err(|e| {
        format!(
            "Extraction committed; backup retained at {}: {e}",
            backup.display()
        )
    })
}
pub fn extract(
    archive: &Path,
    destination: &Path,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    extract_with_conflicts(archive, destination, password, cancel, &mut |_, _| {
        ConflictChoice::Cancel
    })
}
/// Resolve each existing-file collision on the worker thread. Callers can bridge
/// this callback to the same UI reply channel used by filesystem operations.
pub fn extract_with_conflicts(
    archive: &Path,
    destination: &Path,
    password: Option<&str>,
    cancel: &AtomicBool,
    resolver: &mut dyn FnMut(&Path, &Path) -> ConflictChoice,
) -> Result<(), String> {
    check_cancel(cancel)?;
    ensure_plain_path(destination)?;
    let (entries, _, iso9660_fallback, skipped_devices) = list_details(archive, password, cancel)?;
    let parent = stage_parent(destination);
    ensure_plain_path(parent)?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let stage = unique_path(parent, "extract");
    fs::create_dir(&stage).map_err(|e| e.to_string())?;
    let archive = resolve_archive_path(archive).map_err(|e| e.to_string())?;
    let stage_absolute = resolve_archive_path(&stage).map_err(|e| e.to_string())?;
    let result = (|| {
        let mut cmd = command()?;
        cmd.args(["x", "-y", "-sccUTF-8", "-snl-", "-spd"])
            .arg(format!("-o{}", stage_absolute.display()));
        if iso9660_fallback {
            cmd.arg("-tiso");
        }
        // `NUL` and similar Unix-side member names are unsafe Windows device
        // paths. A whole-archive 7z `x` would otherwise try to write them even
        // though the validated NDR pane deliberately hides them.
        for name in &skipped_devices {
            cmd.arg(format!("-x!{name}"));
        }
        let input = password_stdin(&mut cmd, password, false)?;
        cmd.arg("--").arg(archive);
        execute_with_input(cmd, cancel, input)?;
        inspect_tree(&stage)?;
        for entry in &entries {
            let target = stage.join(entry.key.replace('\\', "/"));
            ensure_plain_path(&target)?;
            let m = fs::symlink_metadata(&target)
                .map_err(|e| format!("Missing extracted entry {}: {e}", entry.key))?;
            if m.is_dir() != entry.is_dir
                || (!entry.is_dir && entry.size_known && m.len() != entry.size)
            {
                return Err(format!("Extracted entry mismatch: {}", entry.key));
            }
        }
        check_cancel(cancel)?;
        if !destination.exists() {
            rename_new(&stage, destination)?;
            return Ok(());
        }
        inspect_tree(destination)?;
        if !destination.is_dir() {
            return Err("Extraction destination is not a directory".into());
        }
        let backup = unique_path(parent, "backup");
        fs::create_dir(&backup).map_err(|e| e.to_string())?;
        let mut commit = Commit {
            installed: Vec::new(),
            backups: Vec::new(),
            dirs: Vec::new(),
        };
        if let Err(error) = commit.merge_resolved(&stage, destination, &backup, cancel, resolver) {
            if let Err(rollback) = commit.rollback() {
                return Err(format!(
                    "{error}; rollback incomplete: {rollback}; backup retained: {}",
                    backup.display()
                ));
            }
            let _ = remove_tree_clearing_readonly(&backup);
            return Err(error);
        }
        remove_tree_clearing_readonly(&backup).map_err(|e| {
            format!(
                "Extraction committed; backup cleanup failed at {}: {e}",
                backup.display()
            )
        })?;
        Ok(())
    })();
    let _ = remove_tree_clearing_readonly(&stage);
    result
}
/// C# FileSystemService.ArchiveExtensions.
const ARCHIVE_EXTENSIONS: &[&str] = &[
    ".zip",
    ".zipx",
    ".7z",
    ".rar",
    ".arj",
    ".ace",
    ".alz",
    ".egg",
    ".iso",
    ".cab",
    ".tar",
    ".gz",
    ".gzip",
    ".bz2",
    ".bzip2",
    ".z",
    ".xz",
    ".lzma",
    ".lzma86",
    ".zst",
    ".zstd",
    ".tar.gz",
    ".tar.bz2",
    ".tar.bzip2",
    ".tar.xz",
    ".tar.lz",
    ".tar.zst",
    ".tgz",
    ".tpz",
    ".tbz",
    ".tbz2",
    ".txz",
    ".tlz",
    ".tzst",
    ".taz",
    ".apfs",
    ".apm",
    ".ar",
    ".deb",
    ".udeb",
    ".lib",
    ".cpio",
    ".cramfs",
    ".dmg",
    ".ext",
    ".ext2",
    ".ext3",
    ".ext4",
    ".fat",
    ".gpt",
    ".hfs",
    ".hfsx",
    ".ihex",
    ".lzh",
    ".lha",
    ".mbr",
    ".ntfs",
    ".qcow",
    ".qcow2",
    ".qcow2c",
    ".rpm",
    ".squashfs",
    ".udf",
    ".uefi",
    ".scap",
    ".vdi",
    ".vhd",
    ".vhdx",
    ".avhdx",
    ".vmdk",
    ".xar",
    ".xip",
    ".wim",
    ".swm",
    ".esd",
    ".ppkg",
];

fn archive_extensions_by_length() -> &'static [&'static str] {
    static EXTENSIONS_BY_LENGTH: std::sync::OnceLock<Vec<&'static str>> =
        std::sync::OnceLock::new();
    EXTENSIONS_BY_LENGTH.get_or_init(|| {
        let mut sorted = ARCHIVE_EXTENSIONS.to_vec();
        sorted.sort_by_key(|ext| std::cmp::Reverse(ext.len()));
        sorted
    })
}

/// C# FileSystemService.GetArchiveFormat(name): longest extensions first, split tails of 3+ digits allowed, .partN.rar, .rNN, .zNN, .aNN(N), .001.
pub fn archive_format(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy().into_owned();
    let lower = name.to_lowercase();
    let numeric_start = lower.rfind('.');
    let numeric = numeric_start.is_some_and(|i| {
        lower[i + 1..].len() >= 3 && lower[i + 1..].chars().all(|c| c.is_ascii_digit())
    });
    for &extension in archive_extensions_by_length() {
        if lower.ends_with(extension) {
            return Some(extension[1..].to_owned());
        }
        if numeric && lower[..numeric_start.unwrap_or(0)].ends_with(extension) {
            return Some(extension[1..].to_owned());
        }
    }
    if let Some(part) = lower.rfind(".part")
        && lower.ends_with(".rar")
        && part + 5 <= lower.len() - 4
        && lower[part + 5..lower.len() - 4]
            .chars()
            .all(|c| c.is_ascii_digit())
    {
        return Some("rar".into());
    }
    let extension = Path::new(&lower)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let chars: Vec<char> = extension.chars().collect();
    if chars.len() == 4 && chars[1] == 'r' && chars[2..].iter().all(|c| c.is_ascii_digit()) {
        return Some("rar".into());
    }
    if chars.len() == 4 && chars[1] == 'z' && chars[2..].iter().all(|c| c.is_ascii_digit()) {
        return Some("zip".into());
    }
    if let Some(dot) = lower.rfind(".a") {
        let digits = &lower[dot + 2..];
        if (2..=3).contains(&digits.len()) && digits.chars().all(|c| c.is_ascii_digit()) {
            return Some("arj".into());
        }
    }
    if extension == ".001" {
        let base = Path::new(&name[..name.len() - 4])
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))?;
        if ARCHIVE_EXTENSIONS.contains(&base.as_str()) {
            return Some(base[1..].to_owned());
        }
    }
    None
}
/// Formats NDR recognizes, including split-volume naming rules.
/// ALZ and EGG are added here because the bundled 7-Zip (UzuCore 7zip+) reads them. ACE is read by the C# version (SharpCompress sequential reading) but not by the bundled 7-Zip,
/// whose format list lacks it, so it is reported as unsupported.
pub fn can_read_internally(path: &Path) -> bool {
    if !bundled_can_browse(path) {
        return false;
    }
    const BUILT_IN: &[&str] = &[
        "zip",
        "7z",
        "rar",
        "arj",
        "alz",
        "egg",
        "tar",
        "gz",
        "bz2",
        "bzip2",
        "z",
        "tar.gz",
        "tar.bz2",
        "tar.bzip2",
        "tar.xz",
        "tar.lz",
        "tar.zst",
        "tgz",
        "tbz",
        "tbz2",
        "txz",
        "tlz",
        "tzst",
    ];
    let Some(format) = archive_format(path) else {
        return false;
    };
    if !BUILT_IN.contains(&format.as_str()) {
        return false;
    }
    let lower = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let ext = Path::new(&lower)
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    if ext.len() == 3
        && (ext.starts_with('r') || ext.starts_with('z'))
        && ext[1..].chars().all(|c| c.is_ascii_digit())
    {
        return false;
    }
    if let Some(part) = lower
        .strip_suffix(".rar")
        .and_then(|s| s.rsplit_once(".part"))
        .map(|(_, n)| n)
        && !part.is_empty()
        && part.chars().all(|c| c.is_ascii_digit())
        && part.trim_start_matches('0') != "1"
    {
        return false;
    }
    true
}

/// Formats advertised by the original file-extension list are not necessarily
/// handlers in the shipped 7zip+ 26.05. `7z i` has no ACE, Lzip or `.uefi`
/// handler (UEFIc is `.scap`, UEFIf is `.uefif`, not `.uefi`). Refuse these
/// *before* opening a pane or an extraction destination dialog.
pub fn bundled_can_browse(path: &Path) -> bool {
    archive_format(path)
        .is_some_and(|format| !matches!(format.as_str(), "ace" | "tar.lz" | "tlz" | "uefi"))
}

/// C# GetExtractFolderName: PathRemoveExtensionW(file name), removing only the last extension (sample.7z.001 -> sample.7z).
pub fn extract_folder_name(archive: &Path) -> String {
    let name = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match name.rfind('.') {
        Some(dot) if !name[dot..].contains(' ') => name[..dot].to_owned(),
        _ => name,
    }
}

/// C# CreateUniqueExtractFolder (FUN_00438cb0): "{parent}\{name}", then "{...}(2)", "(3)"... when it exists; only folders newly created with CreateDirectoryW.
pub fn create_unique_extract_folder(parent: &Path, name: &str) -> Result<PathBuf, String> {
    let text = parent.to_string_lossy();
    let separator = if text.ends_with(['\\', '/']) {
        ""
    } else {
        "\\"
    };
    let base = format!("{text}{separator}{name}");
    for number in 1..=100_000u32 {
        let candidate = if number == 1 {
            base.clone()
        } else {
            format!("{base}({number})")
        };
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(PathBuf::from(candidate)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "압축 풀기 폴더를 만들 수 없습니다: {candidate}: {error}"
                ));
            }
        }
    }
    Err(format!("압축 풀기 폴더 이름을 정할 수 없습니다: {base}"))
}

/// Choose the same numbered folder name without creating an empty target.
/// Publication uses a no-replace rename; if a competing process creates the
/// name meanwhile, the job fails without merging into that foreign folder.
pub fn available_extract_folder(parent: &Path, name: &str) -> Result<PathBuf, String> {
    ensure_plain_path(parent)?;
    validate_key(name)?;
    if name.contains(['/', '\\']) {
        return Err("Invalid extraction folder name".into());
    }
    for number in 1..=100_000u32 {
        let candidate = parent.join(if number == 1 {
            name.to_owned()
        } else {
            format!("{name}({number})")
        });
        match fs::symlink_metadata(&candidate) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("No unused archive extraction folder".into())
}

/// C# GetArchiveBaseName (set name).
pub fn base_name(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lower = name.to_lowercase();
    if let Some(dot) = lower.rfind('.') {
        let tail = &lower[dot + 1..];
        if tail.len() >= 3 && tail.chars().all(|c| c.is_ascii_digit()) {
            for &extension in archive_extensions_by_length() {
                if lower[..dot].ends_with(extension) {
                    // Unicode lowercasing can change the byte length of the
                    // stem. Locate the ASCII-format suffix in the original name.
                    let suffix_chars = tail.len() + 1 + extension.len();
                    if let Some((start, _)) = name.char_indices().rev().nth(suffix_chars - 1) {
                        return name[..start].to_owned();
                    }
                }
            }
        }
    }
    for composite in [
        ".tar.bz2",
        ".tar.bzip2",
        ".tar.gz",
        ".tar.xz",
        ".tar.lz",
        ".tar.zst",
    ] {
        if lower.ends_with(composite) {
            return name[..name.len() - composite.len()].to_owned();
        }
    }
    if lower.ends_with(".rar")
        && let Some(part) = name
            .as_bytes()
            .windows(5)
            .rposition(|part| part.eq_ignore_ascii_case(b".part"))
    {
        return name[..part].to_owned();
    }
    let ext = Path::new(&lower)
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    if ext.len() == 3
        && (ext.starts_with('r') || ext.starts_with('z'))
        && ext[1..].chars().all(|c| c.is_ascii_digit())
    {
        return name[..name.len() - 4].to_owned();
    }
    Path::new(&name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or(name)
}

/// C# GetArchiveOutputFamilyFiles: files in the same folder with the same format and set name (by name).
pub fn output_family(path: &Path) -> Vec<PathBuf> {
    let Some(format) = archive_format(path) else {
        return vec![];
    };
    let full = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let Some(directory) = full.parent().filter(|d| d.is_dir()) else {
        return vec![];
    };
    let base = base_name(&full).to_lowercase();
    let mut files: Vec<PathBuf> = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        // Compare names before querying metadata for unrelated siblings.
        .filter(|p| {
            archive_format(p).is_some_and(|f| f.eq_ignore_ascii_case(&format))
                && base_name(p).to_lowercase() == base
                && p.is_file()
        })
        .collect();
    files.sort_by_cached_key(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
    files
}

/// User request (not in the original): add, delete and rename items inside an archive in place. Only single-volume zip, 7z, tar. The shipped 7zip+ can *create and list* WIM but `7z d` fails on it (exit code 2): don't advertise write support.
/// (not rar, alz, egg, iso, split archives, or single-file wrappers like gz).
pub fn can_modify(path: &Path) -> bool {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !matches!(extension.as_str(), "zip" | "7z" | "tar") || !path.is_file() {
        return false;
    }
    // Split zips (.z01 ...) are not modified.
    !(extension == "zip" && path.with_extension("z01").is_file())
}

/// Preflight for copying or moving entries between two panes of the same
/// archive. A destination that equals a selected key, is inside a selected
/// folder, or would replace an ancestor of a selected key is unsafe: in a
/// cut/paste the final delete could remove newly copied data. Reject before
/// touching the archive, and also reject duplicate destination basenames.
pub fn validate_same_archive_transfer(keys: &[String], target_prefix: &str) -> Result<(), String> {
    if keys.is_empty() {
        return Err("No archive entries selected".into());
    }
    let raw_prefix = target_prefix.replace('\\', "/");
    let prefix = raw_prefix.trim_matches('/');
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
    let source_set: HashSet<&str> = sources.iter().map(String::as_str).collect();
    let mut sorted: Vec<&str> = source_set.iter().copied().collect();
    sorted.sort_unstable();
    let mut destinations = HashSet::with_capacity(sources.len());
    for source in &sources {
        let name = source
            .rsplit('/')
            .next()
            .ok_or("Archive entry missing filename")?;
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
        // Exact/ancestor checks use the component-aware set lookup. A
        // descendant, if any, is the first sorted key at target + '/'.
        // This avoids quadratic scans and temporary strings per source pair.
        let descendant_prefix = format!("{target}/");
        let first = sorted.partition_point(|s| *s < descendant_prefix.as_str());
        if selected_owner(&target, &source_set).is_some()
            || sorted
                .get(first)
                .is_some_and(|s| s.starts_with(&descendant_prefix))
        {
            return Err(format!(
                "Cannot copy or move an archive item onto itself or a selected ancestor/descendant: {target}"
            ));
        }
    }
    Ok(())
}

/// An archive with Unix-only device-name entries may be browsed and its safe
/// members extracted, but 7-Zip's in-place editing on Windows could silently
/// discard the unrepresentable members. Never mutate such a source archive.
fn reject_edit_if_device_entries(skipped_devices: &[String]) -> Result<(), String> {
    if skipped_devices.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Archive editing is blocked because {} member name(s) are Windows reserved devices (e.g. {}). Copy/extract safe entries instead.",
        skipped_devices.len(),
        skipped_devices[0]
    ))
}

/// Cheap metadata guard for a staged edit. Recheck the live source after
/// the copy and immediately before commit. This detects ordinary external
/// edits/replacements without reading a large archive a second time; it is
/// not an atomic compare-and-swap against arbitrary external processes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveEditRevision {
    len: u64,
    modified: Option<std::time::SystemTime>,
    created: Option<std::time::SystemTime>,
    readonly: bool,
    identity: Option<(u32, u64)>,
    change_time: Option<i64>,
}
pub fn archive_edit_revision(path: &Path) -> Result<ArchiveEditRevision, String> {
    ensure_plain_path(path)?;
    let file = open_archive_revision(path, true).map_err(|e| e.to_string())?;
    archive_handle_revision(&file)
}

fn open_archive_revision(path: &Path, share_write: bool) -> std::io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };
    fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(
            FILE_SHARE_READ | FILE_SHARE_DELETE | if share_write { FILE_SHARE_WRITE } else { 0 },
        )
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn archive_handle_revision(file: &fs::File) -> Result<ArchiveEditRevision, String> {
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || is_reparse(&metadata) {
        return Err("Archive source is not a plain file".into());
    }
    // Observe writes even when another program restores last-write time.
    // Unsupported providers retain the existing metadata/identity fallback.
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
    };
    let mut info: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&mut info as *mut FILE_BASIC_INFO).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    let change_time = (ok != 0 && info.ChangeTime != 0).then_some(info.ChangeTime);
    Ok(ArchiveEditRevision {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        created: metadata.created().ok(),
        readonly: metadata.permissions().readonly(),
        identity: crate::fsops::file_object_identity(file).map(|(volume, id, _)| (volume, id)),
        change_time,
    })
}
pub fn verify_archive_edit_revision(
    path: &Path,
    expected: &ArchiveEditRevision,
) -> Result<(), String> {
    if archive_edit_revision(path).as_ref() == Ok(expected) {
        Ok(())
    } else {
        Err("Archive source changed during staged edit; original not replaced".into())
    }
}

/// Copies the archive to a staging folder in the same folder, modifies the copy with 7-Zip, then swaps it with the original when done (on failure or cancel the original stays).
#[cfg(test)]
fn modify_archive(
    archive: &Path,
    cancel: &AtomicBool,
    run: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let revision = archive_edit_revision(archive)?;
    modify_archive_from_revision(archive, cancel, &revision, run)
}

fn modify_archive_from_revision(
    archive: &Path,
    cancel: &AtomicBool,
    source_revision: &ArchiveEditRevision,
    run: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    modify_archive_transaction(archive, cancel, source_revision, false, run).map(|_| ())
}

/// Capture an optional new revision from the actual staged object after
/// publication, not a potentially unrelated subsequent path lookup.
fn modify_archive_transaction(
    archive: &Path,
    cancel: &AtomicBool,
    source_revision: &ArchiveEditRevision,
    record_revision: bool,
    run: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<Option<ArchiveEditRevision>, String> {
    check_cancel(cancel)?;
    if !can_modify(archive) {
        return Err("This archive format cannot be changed in place".into());
    }
    let archive = resolve_archive_path(archive).map_err(|e| e.to_string())?;
    // Listing and conflict decisions belong to the same archive
    // revision as the staged mutation, including long conflict prompts.
    verify_archive_edit_revision(&archive, source_revision)?;
    let parent = archive
        .parent()
        .ok_or("Archive has no folder")?
        .to_path_buf();
    let name = archive.file_name().ok_or("Archive has no name")?.to_owned();
    let stage = unique_path(&parent, "archive-edit");
    fs::create_dir(&stage).map_err(|e| e.to_string())?;
    let result = (|| {
        let copy = stage.join(&name);
        copy_existing_archive(&archive, &copy, cancel)?;
        verify_archive_edit_revision(&archive, source_revision)?;
        let mut permissions = fs::metadata(&copy)
            .map_err(|e| e.to_string())?
            .permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(&copy, permissions).map_err(|e| e.to_string())?;
        run(&copy)?;
        check_cancel(cancel)?;
        verify_archive_edit_revision(&archive, source_revision)?;
        check_cancel(cancel)?;
        let published = if record_revision {
            open_archive_revision(&copy, false).ok()
        } else {
            None
        };
        fs::rename(&copy, &archive).map_err(|e| e.to_string())?;
        Ok(published
            .as_ref()
            .and_then(|file| archive_handle_revision(file).ok()))
    })();
    let _ = remove_tree_clearing_readonly(&stage);
    result
}

fn edit_command(
    verb: &str,
    archive: &Path,
    password: Option<&str>,
) -> Result<(Command, Option<Vec<u8>>), String> {
    let mut command = command()?;
    command.args([verb, "-y", "-sccUTF-8"]);
    let input = password_stdin(&mut command, password, verb == "a")?;
    command.arg("--").arg(archive);
    Ok((command, input))
}

fn entry_arg(key: &str) -> Result<String, String> {
    let key = key.trim_end_matches('/');
    validate_key(key)?;
    Ok(key.replace('/', "\\"))
}

/// Deletes archive items (folders with their contents) (7-Zip d).
pub fn delete_entries(
    archive: &Path,
    keys: &[String],
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if keys.is_empty() {
        return Ok(());
    }
    let revision = archive_edit_revision(archive)?;
    delete_entries_at_revision(archive, keys, password, cancel, &revision, false).map(|_| ())
}

/// A completed extraction/upload does not authorize deleting a newer
/// revision of its source archive.
pub fn delete_entries_at_revision(
    archive: &Path,
    keys: &[String],
    password: Option<&str>,
    cancel: &AtomicBool,
    revision: &ArchiveEditRevision,
    record_revision: bool,
) -> Result<Option<ArchiveEditRevision>, String> {
    if keys.is_empty() {
        return Ok(Some(revision.clone()));
    }
    verify_archive_edit_revision(archive, revision)?;
    let (before, _, _, skipped_devices) = list_details(archive, password, cancel)?;
    reject_edit_if_device_entries(&skipped_devices)?;
    let before_index = ExistingArchiveIndex::new(&before);
    for key in keys {
        if before_index.find(key).is_none() {
            return Err(format!(
                "Archive entry does not exist; nothing deleted: {key}"
            ));
        }
    }
    modify_archive_transaction(archive, cancel, revision, record_revision, |copy| {
        delete_staged_entries(copy, keys, password, cancel)
    })
}

fn delete_staged_entries(
    copy: &Path,
    keys: &[String],
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if keys.is_empty() {
        return Ok(());
    }
    let arguments = keys
        .iter()
        .map(|k| entry_arg(k))
        .collect::<Result<Vec<_>, _>>()?;
    let (mut command, input) = edit_command("d", copy, password)?;
    command.args(&arguments);
    execute_with_input(command, cancel, input)?;
    let after = list_cancel(copy, password, cancel)?;
    let after_index = ExistingArchiveIndex::new(&after);
    if let Some(key) = keys.iter().find(|key| after_index.find(key).is_some()) {
        return Err(format!("Archive deletion was not applied: {key}"));
    }
    Ok(())
}

/// Renames an archive item (7-Zip rn; for a folder the paths of the items inside change too).
pub fn rename_entry(
    archive: &Path,
    from: &str,
    to: &str,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    rename_entries(
        archive,
        &[(from.to_owned(), to.to_owned())],
        password,
        cancel,
    )
}

/// Rename several archive entries in *one* transactional staging copy. 7zip+
/// returns exit code 0 even for a nonexistent `rn` source, so validate both
/// presence and postconditions rather than trusting only the process status.
/// If any later rename fails, no earlier rename reaches the original archive.
pub fn rename_entries(
    archive: &Path,
    renames: &[(String, String)],
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if renames.is_empty() {
        return Ok(());
    }
    let validated = renames
        .iter()
        .map(|(from, to)| {
            let (from_arg, to_arg) = (entry_arg(from)?, entry_arg(to)?);
            Ok::<_, String>((from.clone(), to.clone(), from_arg, to_arg))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let revision = archive_edit_revision(archive)?;
    let (entries, _, _, skipped_devices) = list_details(archive, password, cancel)?;
    reject_edit_if_device_entries(&skipped_devices)?;
    let index = ExistingArchiveIndex::new(&entries);
    let mut targets = HashSet::new();
    let mut sources = HashSet::new();
    for (from, to, _, _) in &validated {
        if !sources.insert(normalized_member_key(from)) {
            return Err(format!(
                "The same archive entry was selected for renaming more than once: {from}"
            ));
        }
        if !targets.insert(normalized_member_key(to)) {
            return Err(format!(
                "Multiple archive items cannot be renamed to the same destination: {to}"
            ));
        }
        if index.find(from).is_none() {
            return Err(format!(
                "Archive entry does not exist; nothing renamed: {from}"
            ));
        }
        if index.find(to).is_some() && !from.eq_ignore_ascii_case(to) {
            return Err(format!("Archive rename destination already exists: {to}"));
        }
        let normalized_from = normalized_member_key(from);
        let normalized_to = normalized_member_key(to);
        if normalized_to.starts_with(&format!("{normalized_from}/")) {
            return Err(format!(
                "Cannot rename an archive folder into itself: {from} -> {to}"
            ));
        }
    }
    modify_archive_from_revision(archive, cancel, &revision, |copy| {
        for (source, target, from_arg, to_arg) in &validated {
            let (mut command, input) = edit_command("rn", copy, password)?;
            command.arg(from_arg).arg(to_arg);
            execute_with_input(command, cancel, input)?;
            let actual = list_cancel(copy, password, cancel)?;
            let actual_index = ExistingArchiveIndex::new(&actual);
            if actual_index.find(target).is_none() {
                return Err(format!(
                    "Archive rename destination missing after update: {target}"
                ));
            }
            if source.eq_ignore_ascii_case(target) {
                if !actual
                    .iter()
                    .any(|e| e.key.replace('\\', "/") == target.replace('\\', "/"))
                {
                    return Err(format!(
                        "Archive case-only rename did not take effect: {source} -> {target}"
                    ));
                }
            } else if actual_index.find(source).is_some() {
                return Err(format!(
                    "Archive rename source still exists after update: {source}"
                ));
            }
        }
        Ok(())
    })
}

/// Choice when a name already exists while adding into an archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddConflict {
    /// Adds as is (files are replaced, folders merge).
    Merge,
    /// Deletes the existing item (a folder with its contents) and adds.
    Replace,
    Skip,
    /// Adds under this name (asks again if that name exists too).
    Rename(String),
    Cancel,
}

/// Adds files and folders under the archive `prefix` ("folder/below/" or "" for the top) (7-Zip a). Existing names are replaced.
pub fn add_entries(
    archive: &Path,
    prefix: &str,
    sources: &[PathBuf],
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    add_entries_with(
        archive,
        prefix,
        sources,
        password,
        cancel,
        &mut |_, _, _| AddConflict::Merge,
    )
    .map(|_| ())
}

/// An explicit directory entry is not required: an archive with "dir/file.txt"
/// already has a "dir" for purposes of collision detection.
struct ExistingArchiveIndex<'a> {
    entries: &'a [ArchiveEntry],
    keys: Vec<(String, usize)>,
}
impl<'a> ExistingArchiveIndex<'a> {
    fn new(entries: &'a [ArchiveEntry]) -> Self {
        let mut keys: Vec<_> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| {
                (
                    e.key
                        .replace('\\', "/")
                        .trim_end_matches('/')
                        .to_lowercase(),
                    i,
                )
            })
            .collect();
        keys.sort_unstable();
        Self { entries, keys }
    }
    fn find(&self, key: &str) -> Option<ArchiveEntry> {
        let wanted = key.replace('\\', "/").trim_end_matches('/').to_lowercase();
        let at = self.keys.partition_point(|(k, _)| k < &wanted);
        if let Some((k, index)) = self.keys.get(at)
            && k == &wanted
        {
            return Some(self.entries[*index].clone());
        }
        let mut prefix = wanted;
        prefix.push('/');
        let at = self.keys.partition_point(|(k, _)| k < &prefix);
        self.keys
            .get(at)
            .is_some_and(|(k, _)| k.starts_with(&prefix))
            .then(|| ArchiveEntry {
                key: key.to_owned(),
                is_dir: true,
                size: 0,
                size_known: true,
                modified: None,
            })
    }
}

#[cfg(test)]
#[test]
fn batch432_existing_index_resolves_implicit_and_exact_names() {
    let entries =
        parse_listing("Path = Top\\Sub\\file.txt\nSize = 7\n\nPath = Top\\other.txt\nSize = 4")
            .unwrap();
    let index = ExistingArchiveIndex::new(&entries);
    assert!(index.find("top").unwrap().is_dir);
    assert!(index.find("TOP/sub/").unwrap().is_dir);
    assert_eq!(index.find("top/sub/FILE.txt").unwrap().size, 7);
    assert!(index.find("to").is_none());
    assert!(index.find("Top/sub/file").is_none());
}

/// A merged folder must resolve *nested* name collisions too. Otherwise 7-Zip
/// silently replaces existing files, and a move could delete the skipped source.
/// Skipped children are reported by their original paths so callers can keep
/// the entire source folder if the transfer was only partially successful.
#[allow(clippy::too_many_arguments)]
fn stage_merged_archive_folder(
    source: &Path,
    target: &Path,
    key: &str,
    existing: &ExistingArchiveIndex<'_>,
    cancel: &AtomicBool,
    conflicts: &mut dyn FnMut(&Path, &ArchiveEntry, bool) -> AddConflict,
    skipped: &mut Vec<PathBuf>,
    removals: &mut Vec<String>,
    copy_buffer: &mut Vec<u8>,
    receipts: &mut Option<Vec<MoveReceipt>>,
) -> Result<(), String> {
    check_cancel(cancel)?;
    ensure_plain_path(source)?;
    let metadata = fs::symlink_metadata(source).map_err(|e| e.to_string())?;
    if !metadata.is_dir() || is_reparse(&metadata) {
        return Err(format!(
            "Unsafe archive source folder: {}",
            source.display()
        ));
    }
    record_move_directory(source, receipts);
    fs::create_dir(target).map_err(|e| e.to_string())?;
    for child in fs::read_dir(source).map_err(|e| e.to_string())? {
        check_cancel(cancel)?;
        let child = child.map_err(|e| e.to_string())?;
        let child_path = child.path();
        let metadata = fs::symlink_metadata(&child_path).map_err(|e| e.to_string())?;
        if is_reparse(&metadata) {
            return Err(format!(
                "Archive source links are rejected: {}",
                child_path.display()
            ));
        }
        let directory = metadata.is_dir();
        let mut name = child
            .file_name()
            .to_str()
            .ok_or("Archive source filename must be Unicode")?
            .to_owned();
        validate_key(&name)?;
        let mut merge_folder = false;
        let mut skip = false;
        let mut rename_retry = false;
        loop {
            let child_key = format!("{key}/{name}");
            let Some(entry) = existing.find(&child_key) else {
                break;
            };
            match conflicts(&child_path, &entry, rename_retry) {
                AddConflict::Merge if entry.is_dir == directory => {
                    merge_folder = directory;
                    break;
                }
                AddConflict::Merge | AddConflict::Replace => {
                    removals.push(child_key);
                    break;
                }
                AddConflict::Skip => {
                    skip = true;
                    break;
                }
                AddConflict::Rename(new_name) => {
                    validate_key(&new_name)?;
                    if new_name.contains(['/', '\\']) {
                        return Err(format!("Unsafe archive entry: {new_name:?}"));
                    }
                    name = new_name;
                    rename_retry = true;
                }
                AddConflict::Cancel => return Err("Archive add cancelled".into()),
            }
        }
        if skip {
            skipped.push(child_path);
            continue;
        }
        let staged = target.join(&name);
        if staged.exists() {
            return Err(format!(
                "Duplicate archive source names: {}",
                staged.display()
            ));
        }
        if merge_folder {
            stage_merged_archive_folder(
                &child_path,
                &staged,
                &format!("{key}/{name}"),
                existing,
                cancel,
                conflicts,
                skipped,
                removals,
                copy_buffer,
                receipts,
            )?;
        } else {
            copy_tree_recorded(&child_path, &staged, cancel, copy_buffer, receipts)?;
        }
    }
    Ok(())
}

/// add_entries plus name conflict handling (`conflicts(source, existing item, rename_retry)`).
/// Builds that path shape in a staging folder and copies into it (source files are not touched), then passes only the top names.
pub fn add_entries_with(
    archive: &Path,
    prefix: &str,
    sources: &[PathBuf],
    password: Option<&str>,
    cancel: &AtomicBool,
    conflicts: &mut dyn FnMut(&Path, &ArchiveEntry, bool) -> AddConflict,
) -> Result<Vec<PathBuf>, String> {
    add_entries_with_impl(
        archive, prefix, sources, password, cancel, conflicts, false, None,
    )
    .map(|(skipped, _)| skipped)
}

/// Move uses the same archive transaction as copy, but removes only the
/// exact source objects captured in its successful staging operation.
pub fn move_entries_with(
    archive: &Path,
    prefix: &str,
    sources: &[PathBuf],
    password: Option<&str>,
    cancel: &AtomicBool,
    conflicts: &mut dyn FnMut(&Path, &ArchiveEntry, bool) -> AddConflict,
) -> Result<Vec<PathBuf>, String> {
    add_entries_with_impl(
        archive, prefix, sources, password, cancel, conflicts, true, None,
    )
    .map(|(skipped, _)| skipped)
}

struct SameArchiveTransfer<'a> {
    keys: &'a [String],
    revision: &'a ArchiveEditRevision,
    moving: bool,
}

/// Pair extracted roots with their original keys and publish an in-archive
/// move as one staged edit. Validate resolved conflict names as well.
pub fn transfer_entries_within_archive(
    archive: &Path,
    prefix: &str,
    sources: &[PathBuf],
    keys: &[String],
    revision: &ArchiveEditRevision,
    password: Option<&str>,
    cancel: &AtomicBool,
    conflicts: &mut dyn FnMut(&Path, &ArchiveEntry, bool) -> AddConflict,
    moving: bool,
) -> Result<(Vec<PathBuf>, Option<ArchiveEditRevision>), String> {
    validate_same_archive_transfer(keys, prefix)?;
    if sources.len() != keys.len()
        || sources.iter().zip(keys).any(|(path, key)| {
            path.file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_none_or(|name| {
                    name.to_lowercase()
                        != member_slashes(key)
                            .trim_end_matches('/')
                            .rsplit('/')
                            .next()
                            .unwrap_or("")
                            .to_lowercase()
                })
        })
    {
        return Err("Archive transfer sources do not match the selected entries".into());
    }
    add_entries_with_impl(
        archive,
        prefix,
        sources,
        password,
        cancel,
        conflicts,
        false,
        Some(SameArchiveTransfer {
            keys,
            revision,
            moving,
        }),
    )
}

fn add_entries_with_impl(
    archive: &Path,
    prefix: &str,
    sources: &[PathBuf],
    password: Option<&str>,
    cancel: &AtomicBool,
    conflicts: &mut dyn FnMut(&Path, &ArchiveEntry, bool) -> AddConflict,
    moving: bool,
    within: Option<SameArchiveTransfer<'_>>,
) -> Result<(Vec<PathBuf>, Option<ArchiveEditRevision>), String> {
    if sources.is_empty() {
        return Ok((Vec::new(), None));
    }
    let prefix = prefix.trim_matches('/');
    if !prefix.is_empty() {
        validate_key(prefix)?;
    }
    // Existing items (a folder counts even without a separate folder entry when items below it exist).
    let revision = match &within {
        Some(transfer) => {
            verify_archive_edit_revision(archive, transfer.revision)?;
            transfer.revision.clone()
        }
        None => archive_edit_revision(archive)?,
    };
    let (existing, _, _, skipped_devices) = list_details(archive, password, cancel)?;
    reject_edit_if_device_entries(&skipped_devices)?;
    let existing = ExistingArchiveIndex::new(&existing);
    let original_keys: HashSet<String> = within.as_ref().map_or_else(HashSet::new, |transfer| {
        transfer
            .keys
            .iter()
            .map(|key| normalized_member_key(key.trim_end_matches('/')))
            .collect()
    });
    let original_set: HashSet<&str> = original_keys.iter().map(String::as_str).collect();
    let mut original_sorted: Vec<&str> = original_set.iter().copied().collect();
    original_sorted.sort_unstable();
    if let Some(transfer) = &within {
        for key in transfer.keys {
            if existing.find(key).is_none() {
                return Err(format!("Archive transfer source is missing: {key}"));
            }
        }
    }
    let find = |key: &str| existing.find(key);
    let snapshot = unique_path(&std::env::temp_dir(), "archive-add");
    fs::create_dir(&snapshot).map_err(|e| e.to_string())?;
    let result = (|| {
        let base = if prefix.is_empty() {
            snapshot.clone()
        } else {
            snapshot.join(prefix.replace('/', "\\"))
        };
        fs::create_dir_all(&base).map_err(|e| e.to_string())?;
        let mut names = HashSet::new();
        let mut removals = Vec::new();
        let mut skipped = Vec::new();
        let mut copy_buffer = Vec::new();
        let mut moved_roots = Vec::new();
        for source in sources {
            let name = source.file_name().ok_or("Cannot add a filesystem root")?;
            let mut text = name
                .to_str()
                .ok_or("Archive source filename must be Unicode")?
                .to_owned();
            validate_key(&text)?;
            let source_dir = source.is_dir();
            let mut skip = false;
            let mut merge_folder = false;
            let mut rename_retry = false;
            loop {
                let key = if prefix.is_empty() {
                    text.clone()
                } else {
                    format!("{prefix}/{text}")
                };
                if within.is_some() {
                    let target = normalized_member_key(&key);
                    let descendant_prefix = format!("{target}/");
                    let first =
                        original_sorted.partition_point(|s| *s < descendant_prefix.as_str());
                    if selected_owner(&target, &original_set).is_some()
                        || original_sorted
                            .get(first)
                            .is_some_and(|s| s.starts_with(&descendant_prefix))
                    {
                        return Err(format!(
                            "Archive transfer destination overlaps its source: {key}"
                        ));
                    }
                }
                let Some(entry) = find(&key) else { break };
                match conflicts(source, &entry, rename_retry) {
                    AddConflict::Merge if entry.is_dir == source_dir => {
                        merge_folder = source_dir;
                        break;
                    }
                    AddConflict::Merge | AddConflict::Replace => {
                        removals.push(key);
                        break;
                    }
                    AddConflict::Skip => {
                        skip = true;
                        break;
                    }
                    AddConflict::Rename(new_name) => {
                        validate_key(&new_name)?;
                        if new_name.contains(['/', '\\']) {
                            return Err(format!("Unsafe archive entry: {new_name:?}"));
                        }
                        text = new_name;
                        rename_retry = true;
                    }
                    AddConflict::Cancel => return Err("Archive add cancelled".into()),
                }
            }
            if skip {
                skipped.push(source.clone());
                continue;
            }
            if !names.insert(text.to_lowercase()) {
                return Err("Duplicate archive source names".into());
            }
            let mut receipts = moving.then(Vec::new);
            if merge_folder {
                let key = if prefix.is_empty() {
                    text.clone()
                } else {
                    format!("{prefix}/{text}")
                };
                stage_merged_archive_folder(
                    source,
                    &base.join(&text),
                    &key,
                    &existing,
                    cancel,
                    conflicts,
                    &mut skipped,
                    &mut removals,
                    &mut copy_buffer,
                    &mut receipts,
                )?;
            } else {
                copy_tree_recorded(
                    source,
                    &base.join(&text),
                    cancel,
                    &mut copy_buffer,
                    &mut receipts,
                )?;
            }
            if let Some(receipts) = receipts {
                moved_roots.push((source, receipts));
            }
        }
        if names.is_empty() {
            return Ok((
                skipped,
                within.as_ref().map(|transfer| transfer.revision.clone()),
            ));
        }
        let tops: Vec<String> = if prefix.is_empty() {
            names_in(&base)?
        } else {
            vec![prefix.split('/').next().unwrap_or(prefix).to_owned()]
        };
        let snapshot_abs = resolve_archive_path(&snapshot).map_err(|e| e.to_string())?;
        let removals = removals
            .iter()
            .map(|k| entry_arg(k))
            .collect::<Result<Vec<_>, _>>()?;
        let skipped_root = |source: &Path| {
            skipped.iter().any(|path| {
                crate::fsops::same_or_inside(path, source)
                    || crate::fsops::same_or_inside(source, path)
            })
        };
        let moved_keys = within
            .as_ref()
            .filter(|transfer| transfer.moving)
            .map_or_else(Vec::new, |transfer| {
                transfer
                    .keys
                    .iter()
                    .zip(sources)
                    .filter(|(_, source)| !skipped_root(source))
                    .map(|(key, _)| key.clone())
                    .collect::<Vec<_>>()
            });
        let published_revision = modify_archive_transaction(
            archive,
            cancel,
            &revision,
            within.as_ref().is_some_and(|transfer| transfer.moving),
            |copy| {
                if !removals.is_empty() {
                    let (mut command, input) = edit_command("d", copy, password)?;
                    command.args(&removals);
                    execute_with_input(command, cancel, input)?;
                }
                let (mut command, input) = edit_command("a", copy, password)?;
                command.current_dir(&snapshot_abs).args(&tops);
                execute_with_input(command, cancel, input)?;
                // A successful tool exit alone is not authority to remove
                // original members. Verify staged output names/types/sizes.
                if !moved_keys.is_empty() || moving {
                    verify_added_members(copy, &snapshot_abs, password, cancel)?;
                }
                delete_staged_entries(copy, &moved_keys, password, cancel)
            },
        )?;
        // A partial conflict within a selected root keeps that whole
        // source root, just as before. For complete roots, remove recorded
        // leaves before their parents without recursing into live additions.
        if !moved_roots.is_empty() {
            let mut buffers = (copy_buffer, Vec::new());
            buffers.1.resize(buffers.0.len(), 0);
            for (source, receipts) in moved_roots {
                if skipped.iter().any(|path| {
                    crate::fsops::same_or_inside(path, source)
                        || crate::fsops::same_or_inside(source, path)
                }) {
                    continue;
                }
                remove_moved_sources(receipts, cancel, &mut buffers).map_err(|error| {
                    format!("Archive committed; source removal incomplete: {error}")
                })?;
            }
        }
        Ok((skipped, published_revision))
    })();
    let _ = remove_tree_clearing_readonly(&snapshot);
    result
}

fn verify_added_members(
    archive: &Path,
    snapshot: &Path,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let (entries, _, _, skipped_devices) = list_details(archive, password, cancel)?;
    reject_edit_if_device_entries(&skipped_devices)?;
    let index = ExistingArchiveIndex::new(&entries);
    let mut dirs = vec![snapshot.to_owned()];
    while let Some(dir) = dirs.pop() {
        check_cancel(cancel)?;
        for child in fs::read_dir(&dir).map_err(|e| e.to_string())? {
            check_cancel(cancel)?;
            let path = child.map_err(|e| e.to_string())?.path();
            let key = path
                .strip_prefix(snapshot)
                .map_err(|e| e.to_string())?
                .to_str()
                .ok_or("Non-Unicode archive stage member")?
                .replace('\\', "/");
            let metadata = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            let entry = index
                .find(&key)
                .ok_or_else(|| format!("Added archive member missing: {key}"))?;
            if is_reparse(&metadata)
                || entry.is_dir != metadata.is_dir()
                || (!entry.is_dir && (!entry.size_known || entry.size != metadata.len()))
            {
                return Err(format!(
                    "Added archive member does not match the stage: {key}"
                ));
            }
            if metadata.is_dir() {
                dirs.push(path);
            }
        }
    }
    Ok(())
}

/// Names directly under a folder.
fn names_in(folder: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for item in fs::read_dir(folder).map_err(|e| e.to_string())? {
        names.push(
            item.map_err(|e| e.to_string())?
                .file_name()
                .to_string_lossy()
                .into_owned(),
        );
    }
    Ok(names)
}

/// Creates an empty folder `name` under the archive `prefix`.
pub fn add_folder(
    archive: &Path,
    prefix: &str,
    name: &str,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    validate_key(name)?;
    if name.contains(['/', '\\']) {
        return Err(format!("Unsafe archive folder name: {name:?}"));
    }
    let holder = unique_path(&std::env::temp_dir(), "archive-folder");
    fs::create_dir(&holder).map_err(|e| e.to_string())?;
    let result = (|| {
        fs::create_dir(holder.join(name)).map_err(|e| e.to_string())?;
        add_entries(archive, prefix, &[holder.join(name)], password, cancel)
    })();
    let _ = remove_tree_clearing_readonly(&holder);
    result
}

/// C# GetArchiveFirstVolumePath: .partN.rar -> .part1.rar, .rNN -> .rar, .zNN -> .zip, .aNN -> .arj, .NNN -> .00...1 (only when it exists).
pub fn first_volume_path(path: &Path) -> PathBuf {
    let full = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    // Only ASCII volume suffixes are recognized. Unicode case folding
    // changes byte lengths (e.g. Kelvin sign and dotted capital I), so
    // offsets from a fully folded name cannot index the original name.
    // Do not synthesize a different native filename from lossy UTF-8.
    let Some(name) = full.file_name().and_then(std::ffi::OsStr::to_str) else {
        return full;
    };
    let lower = name.to_ascii_lowercase();
    let digits_after = |s: &str, prefix: char| {
        s.len() >= 3 && s.starts_with(prefix) && s[1..].chars().all(|c| c.is_ascii_digit())
    };
    let ext = Path::new(&lower)
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    let first = if let Some((stem, part)) = lower
        .strip_suffix(".rar")
        .and_then(|s| s.rsplit_once(".part"))
        .filter(|(_, n)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
    {
        let _ = part;
        Some(format!("{}.part1.rar", &name[..stem.len()]))
    } else if ext.len() == 3 && digits_after(&ext, 'r') {
        Some(format!("{}.rar", &name[..name.len() - 4]))
    } else if ext.len() == 3 && digits_after(&ext, 'z') {
        Some(format!("{}.zip", &name[..name.len() - 4]))
    } else if (3..=4).contains(&ext.len()) && digits_after(&ext, 'a') {
        Some(format!("{}.arj", &name[..name.len() - ext.len() - 1]))
    } else if ext.len() >= 3 && ext.chars().all(|c| c.is_ascii_digit()) {
        Some(format!(
            "{}.{}1",
            &name[..name.len() - ext.len() - 1],
            "0".repeat(ext.len() - 1)
        ))
    } else {
        None
    };
    match first {
        Some(first) => {
            let candidate = full.with_file_name(first);
            if candidate.is_file() { candidate } else { full }
        }
        None => full,
    }
}

/// Listing (asks through passwords when the header needs a password). Also returns the chosen password.
pub fn list_with_passwords(
    archive: &Path,
    initial: Option<&str>,
    cancel: &AtomicBool,
    passwords: &mut dyn FnMut(&Path, Option<&str>) -> Option<String>,
) -> Result<(Vec<ArchiveEntry>, Option<String>), String> {
    let mut password = initial.map(str::to_owned);
    loop {
        match list_cancel(archive, password.as_deref(), cancel) {
            Ok(entries) => return Ok((entries, password)),
            Err(error) if password_failure(&error) => match passwords(archive, None) {
                Some(value) if !value.is_empty() => password = Some(value),
                _ => return Err("Archive password request cancelled".into()),
            },
            Err(error) => return Err(error),
        }
    }
}

/// Decision of C# GetAutoExtractLayoutAsync: whether there is a single top item and it is a folder.
pub fn has_single_root_folder(entries: &[ArchiveEntry]) -> bool {
    let mut first: Option<String> = None;
    let mut directory = false;
    for entry in entries {
        let key = entry.key.replace('\\', "/");
        let key = key.trim_matches('/');
        if key.is_empty() {
            continue;
        }
        let (root, nested) = key
            .split_once('/')
            .map_or((key, entry.is_dir), |(root, _)| (root, true));
        let root = root.to_lowercase();
        if first.as_ref().is_some_and(|known| known != &root) {
            return false;
        }
        if first.is_none() {
            first = Some(root);
        }
        directory |= nested;
    }
    first.is_some() && directory
}

/// C# GetArchiveSummary: (file count, folder count (including implied folders), unpacked size).
pub fn summary(entries: &[ArchiveEntry]) -> (usize, usize, u64) {
    let mut folders = HashSet::new();
    let mut files = 0;
    let mut bytes = 0u64;
    for entry in entries {
        let key = entry.key.replace('\\', "/");
        let key = key.trim_matches('/').to_lowercase();
        let parts: Vec<&str> = key.split('/').collect();
        for depth in 1..parts.len() {
            folders.insert(parts[..depth].join("/"));
        }
        if entry.is_dir {
            folders.insert(key.clone());
        } else {
            files += 1;
            if entry.size_known {
                bytes += entry.size;
            }
        }
    }
    (files, folders.len(), bytes)
}
/// Extract a single item (no wildcards) into NDR's private disk cache.
pub fn extract_entry_to_temp(
    archive: &Path,
    password: Option<&str>,
    key: &str,
    cancel: &AtomicBool,
) -> Result<PathBuf, String> {
    check_cancel(cancel)?;
    ensure_plain_path(archive)?;
    validate_key(key)?;
    let root = temp_entry_root();
    crate::cache::prepare(&root)?;
    let folder = unique_path(&root, "entry");
    fs::create_dir(&folder).map_err(|e| e.to_string())?;
    // Fixed: when extraction fails (wrong password, cancel etc.) the created folder is removed. Previously a folder was left behind for every failed attempt.
    let result = (|| {
        let archive = resolve_archive_path(archive).map_err(|e| e.to_string())?;
        // Opening an item must use the same ISO9660 fallback as the archive
        // pane. For non-ISO archives avoid the extra listing pass.
        let iso9660_fallback = archive_format(&archive).as_deref() == Some("iso")
            && list_details(&archive, password, cancel)?.2;
        let mut cmd = command()?;
        cmd.args(["x", "-y", "-sccUTF-8", "-snl-", "-spd"])
            .arg(format!("-o{}", folder.display()));
        if iso9660_fallback {
            cmd.arg("-tiso");
        }
        let input = password_stdin(&mut cmd, password, false)?;
        cmd.arg("--").arg(archive).arg(key);
        execute_with_input(cmd, cancel, input)?;
        inspect_tree(&folder)?;
        let extracted = folder.join(key.replace('/', "\\"));
        if !extracted.is_file() {
            return Err(format!(
                "The selected archive file could not be extracted: {}",
                extracted.display()
            ));
        }
        Ok(extracted)
    })();
    if result.is_err() {
        let _ = remove_tree_clearing_readonly(&folder);
    } else if !cfg!(test) {
        crate::cache::schedule_maintenance();
    }
    result
}

/// Archive preview/extracted-entry cache, isolated from other applications.
pub fn temp_entry_root() -> PathBuf {
    crate::cache::archive_entries()
}

/// Removes only safely identifiable, inactive preview sessions. Quotas
/// never override live owners, locked files, or the minimum retention age.
pub fn clean_stale_temp_entries(
    root: &Path,
    max_age: std::time::Duration,
    now: std::time::SystemTime,
) -> usize {
    crate::cache::clean_previews(
        root,
        max_age,
        now,
        crate::cache::PREVIEW_SOFT_BYTES,
        crate::cache::PREVIEW_SOFT_COUNT,
    )
    .removed
}

/// Shaped like C# ExtractExternalWithPasswordPromptAsync: on a password error asks again through `passwords` (None on cancel) and extracts again.
/// Returns (extracted path, password actually used).
pub fn extract_entry_to_temp_with_passwords(
    archive: &Path,
    password: Option<&str>,
    key: &str,
    cancel: &AtomicBool,
    passwords: &mut dyn FnMut(&Path) -> Option<String>,
) -> Result<(PathBuf, Option<String>), String> {
    let mut current = password.map(str::to_owned);
    loop {
        match extract_entry_to_temp(archive, current.as_deref(), key, cancel) {
            Ok(path) => return Ok((path, current)),
            Err(error) if password_failure(&error) => match passwords(archive) {
                Some(value) => current = Some(value),
                None => return Err("Archive password request cancelled".into()),
            },
            Err(error) => return Err(error),
        }
    }
}
pub fn create(
    sources: &[PathBuf],
    output: &Path,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let extension = output
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let options = crate::commands::ArchiveOptions {
        extension,
        level: 5,
        password: password.unwrap_or("").into(),
        volume_bytes: None,
        recursive: true,
        append: false,
    };
    create_configured(sources, output, &options, cancel)
}
/// Password-on-demand extraction. Successful entries are aggregated in an isolated
/// tree and committed once, including the completed subset after password cancel.
pub fn extract_interactive(
    archive: &Path,
    destination: &Path,
    initial_password: Option<&str>,
    cancel: &AtomicBool,
    conflicts: &mut dyn FnMut(&Path, &Path) -> ConflictChoice,
    passwords: &mut dyn FnMut(&Path, Option<&str>) -> Option<String>,
) -> Result<(), String> {
    extract_entries(
        archive,
        destination,
        &[],
        initial_password,
        cancel,
        conflicts,
        passwords,
        &mut |_, _, _| {},
    )
}

const SEVEN_ZIP_PASSWORD_PROMPT: &str = "Enter password (will not be echoed):";

/// C# ExtractArchiveWithProgress(requestedKeys): everything when keys is empty, otherwise only items with the same key or inside that folder (case-insensitive, full paths kept).
/// Progress is (items done, items chosen, key).
/// Remove the selected archive folder prefix case-insensitively, without
/// indexing UTF-8 using case-folded byte lengths (which are not stable).
fn selected_owner<'a>(folded: &str, wanted: &HashSet<&'a str>) -> Option<&'a str> {
    let mut prefix = folded;
    loop {
        if let Some(&owner) = wanted.get(prefix) {
            return Some(owner);
        }
        let (parent, _) = prefix.rsplit_once('/')?;
        prefix = parent;
    }
}
fn member_slashes(key: &str) -> std::borrow::Cow<'_, str> {
    if key.contains('\\') {
        std::borrow::Cow::Owned(key.replace('\\', "/"))
    } else {
        std::borrow::Cow::Borrowed(key)
    }
}
/// Component indices are independent of Unicode folding byte lengths.
/// Slice the original spelling without collecting or joining components.
fn member_suffix(relative: &str, depth: usize) -> &str {
    if depth == 0 {
        return relative;
    }
    relative
        .match_indices('/')
        .nth(depth - 1)
        .map_or("", |(i, _)| &relative[i + 1..])
}
fn member_prefix(relative: &str, depth: usize) -> &str {
    if depth == 0 {
        return "";
    }
    relative
        .match_indices('/')
        .nth(depth - 1)
        .map_or(relative, |(i, _)| &relative[..i])
}

fn select_extraction_entries(
    entries: Vec<ArchiveEntry>,
    keys: &[String],
    cancel: &AtomicBool,
    language: Option<&crate::compat::Language>,
) -> Result<(Vec<ArchiveEntry>, Vec<String>, Vec<String>), String> {
    let wanted: Vec<String> = keys
        .iter()
        .map(|k| k.replace('\\', "/").trim_end_matches('/').to_lowercase())
        .collect();
    let mut set = HashSet::with_capacity(wanted.len());
    for key in &wanted {
        check_cancel(cancel)?;
        if key.is_empty() {
            return Err(Diag::ArchiveEmptySelection.render(language));
        }
        validate_key(key)?;
        if !set.insert(key.as_str()) {
            return Err(Diag::ArchiveOverlapSelection(key).render(language));
        }
    }
    for key in &wanted {
        check_cancel(cancel)?;
        if key
            .rsplit_once('/')
            .is_some_and(|(parent, _)| selected_owner(parent, &set).is_some())
        {
            return Err(Diag::ArchiveOverlapSelection(key).render(language));
        }
    }
    let mut matched = HashSet::with_capacity(wanted.len());
    let mut selected = Vec::new();
    let mut placements = Vec::new();
    let mut projected = HashSet::new();
    for entry in entries {
        check_cancel(cancel)?;
        let relative = member_slashes(&entry.key);
        let folded = relative.to_lowercase();
        let (placed, projection_key) = if wanted.is_empty() {
            (relative.into_owned(), folded)
        } else if let Some(owner) = selected_owner(&folded, &set) {
            matched.insert(owner);
            let depth = owner.bytes().filter(|&c| c == b'/').count();
            let placed = member_suffix(&relative, depth).to_owned();
            let projection_key = if depth == 0 {
                folded
            } else {
                placed.to_lowercase()
            };
            (placed, projection_key)
        } else {
            continue;
        };
        if !projected.insert(projection_key) {
            return Err(Diag::ArchiveDestinationCollision(&placed).render(language));
        }
        selected.push(entry);
        placements.push(placed);
    }
    for key in &wanted {
        if !matched.contains(key.as_str()) {
            return Err(Diag::ArchiveMissingSelection(key).render(language));
        }
    }
    Ok((selected, wanted, placements))
}

#[allow(clippy::too_many_arguments)]
pub fn extract_entries(
    archive: &Path,
    destination: &Path,
    keys: &[String],
    initial_password: Option<&str>,
    cancel: &AtomicBool,
    conflicts: &mut dyn FnMut(&Path, &Path) -> ConflictChoice,
    passwords: &mut dyn FnMut(&Path, Option<&str>) -> Option<String>,
    progress: &mut dyn FnMut(usize, usize, &str),
) -> Result<(), String> {
    extract_entries_with_locale(
        archive,
        destination,
        keys,
        initial_password,
        cancel,
        conflicts,
        passwords,
        progress,
        None,
    )
}

/// Exact output manifest, including implicit directories in ZIP/TAR listings.
/// Case-folded keys match Windows semantics; a file cannot be an ancestor.
fn extraction_manifest(
    entries: &[ArchiveEntry],
    cancel: &AtomicBool,
) -> Result<HashMap<String, (bool, Option<u64>)>, String> {
    let mut expected: HashMap<String, (bool, Option<u64>)> = HashMap::with_capacity(entries.len());
    for entry in entries {
        check_cancel(cancel)?;
        let name = normalized_member_key(&entry.key);
        let mut parent = name.as_str();
        while let Some((ancestor, _)) = parent.rsplit_once('/') {
            match expected.get(ancestor) {
                Some((false, _)) => {
                    return Err(format!("Archive file/directory collision: {ancestor}"));
                }
                // Every inserted directory already has all its ancestors
                // present (or will have them by the end of this walk).
                Some((true, _)) => break,
                None => {
                    expected.insert(ancestor.to_owned(), (true, None));
                }
            }
            parent = ancestor;
        }
        let value = (
            entry.is_dir,
            (!entry.is_dir && entry.size_known).then_some(entry.size),
        );
        match expected.entry(name) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(value);
            }
            std::collections::hash_map::Entry::Occupied(slot) => {
                if slot.get().0 != value.0 || !value.0 {
                    return Err(format!("Archive file/directory collision: {}", slot.key()));
                }
            }
        }
    }
    Ok(expected)
}

fn verify_extracted_manifest(
    root: &Path,
    mut expected: HashMap<String, (bool, Option<u64>)>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    ensure_plain_path(root)?;
    let mut pending = vec![(root.to_owned(), String::new(), 0usize)];
    let mut folded = String::new();
    while let Some((dir, mut relative, depth)) = pending.pop() {
        check_cancel(cancel)?;
        ensure_plain_path(&dir)?;
        // Reuse the admitted prefix allocation for sibling files. Only
        // child directories retain their own path for later traversal.
        let prefix_len = relative.len();
        for child in fs::read_dir(&dir).map_err(|e| e.to_string())? {
            check_cancel(cancel)?;
            let child = child.map_err(|e| e.to_string())?;
            let name = child.file_name();
            let name = name.to_str().ok_or("Non-Unicode decoded archive entry")?;
            relative.truncate(prefix_len);
            if prefix_len != 0 {
                relative.push('/');
            }
            relative.push_str(name);
            validate_decoded_child(&relative, name, depth + 1)?;
            let path = child.path();
            let m = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            if is_reparse(&m) || (!m.is_file() && !m.is_dir()) {
                return Err(format!("Unsafe decoded archive entry: {relative}"));
            }
            let (is_dir, size) = expected
                .remove(folded_manifest_key(&relative, &mut folded))
                .ok_or_else(|| format!("Unexpected decoded archive entry: {relative}"))?;
            if m.is_dir() != is_dir || size.is_some_and(|n| n != m.len()) {
                return Err(format!("Extracted entry mismatch: {relative}"));
            }
            if is_dir {
                pending.push((path, relative.clone(), depth + 1));
            }
        }
    }
    if let Some(name) = expected.keys().next() {
        return Err(format!("Missing decoded archive entry: {name}"));
    }
    Ok(())
}

/// Project the selected roots, not every individual file. This preserves
/// the original archive capitalization and moves directory trees once.
fn selected_root_moves(
    entries: &[ArchiveEntry],
    wanted: &[String],
    cancel: &AtomicBool,
) -> Result<Vec<(String, String)>, String> {
    check_cancel(cancel)?;
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let wanted: HashSet<&str> = wanted.iter().map(String::as_str).collect();
    let mut roots = HashMap::with_capacity(wanted.len());
    let mut destinations = HashSet::with_capacity(wanted.len());
    for entry in entries {
        check_cancel(cancel)?;
        let actual = member_slashes(&entry.key);
        let folded = actual.to_lowercase();
        if let Some(owner) = selected_owner(&folded, &wanted)
            && let std::collections::hash_map::Entry::Vacant(slot) = roots.entry(owner)
        {
            let depth = owner.bytes().filter(|&b| b == b'/').count() + 1;
            let root = member_prefix(&actual, depth).to_owned();
            let name = root.rsplit('/').next().unwrap().to_owned();
            if !destinations.insert(name.to_lowercase()) {
                return Err(format!("Selected archive destinations collide: {name}"));
            }
            slot.insert((root, name));
            if roots.len() == wanted.len() {
                break;
            }
        }
    }
    check_cancel(cancel)?;
    if roots.len() != wanted.len() {
        return Err("Missing archive selection".into());
    }
    let mut moves: Vec<_> = roots.into_values().collect();
    moves.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(moves)
}

fn write_archive_listfile(
    path: &Path,
    names: impl Iterator<Item = impl AsRef<str>>,
) -> Result<(), String> {
    use std::io::Write;
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    let mut writer = std::io::BufWriter::new(file);
    for name in names {
        let name = name.as_ref();
        // The validated list contains literal names, not switches or lines.
        if name.contains(['\r', '\n', '\0', '"']) {
            return Err("Unsafe archive list name".into());
        }
        // 7-Zip trims unquoted leading spaces in list files. Quoted literal
        // names also preserve names starting with @ or -.
        writer
            .write_all(b"\"")
            .and_then(|_| writer.write_all(name.as_bytes()))
            .and_then(|_| writer.write_all(b"\"\n"))
            .map_err(|e| e.to_string())?;
    }
    writer.flush().map_err(|e| e.to_string())
}

enum BatchExtraction {
    Complete,
    RetryIndividually,
}

#[allow(clippy::too_many_arguments)]
fn extract_batch(
    archive: &Path,
    destination: &Path,
    entries: &[ArchiveEntry],
    wanted: &[String],
    password: Option<&str>,
    iso9660_fallback: bool,
    skipped_devices: &[String],
    may_need_password_retry: bool,
    new_destination: bool,
    cancel: &AtomicBool,
    conflicts: &mut dyn FnMut(&Path, &Path) -> ConflictChoice,
    progress: &mut dyn FnMut(usize, usize, &str),
    engine_progress: &mut dyn FnMut(u8, Option<u64>, &str),
) -> Result<BatchExtraction, String> {
    let expected = extraction_manifest(entries, cancel)?;
    let moves = selected_root_moves(entries, wanted, cancel)?;
    let total = entries.len();
    let unpacked_bytes = entries
        .iter()
        .try_fold(0u64, |sum, entry| {
            if entry.is_dir {
                Some(sum)
            } else if entry.size_known {
                sum.checked_add(entry.size)
            } else {
                None
            }
        })
        .filter(|&bytes| bytes > 0);
    engine_progress(0, unpacked_bytes, "");
    let parent = stage_parent(destination);
    ensure_plain_path(parent)?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let work = unique_path(parent, "batch-extract");
    fs::create_dir(&work).map_err(|e| e.to_string())?;
    let result = (|| {
        let decoded = work.join("decoded");
        fs::create_dir(&decoded).map_err(|e| e.to_string())?;
        let absolute = resolve_archive_path(&decoded)?;
        let work_absolute = resolve_archive_path(&work)?;
        let mut cmd = command()?;
        cmd.current_dir(&absolute)
            .args([
                "x",
                "-y",
                "-sccUTF-8",
                "-scsUTF-8",
                "-spd",
                "-snl-",
                "-bso0",
                "-bsp1",
                "-bse2",
            ])
            .arg(format!("-o{}", absolute.display()));
        if iso9660_fallback {
            cmd.arg("-tiso");
        }
        if !wanted.is_empty() {
            let include = work_absolute.join("include.txt");
            write_archive_listfile(&include, entries.iter().map(|e| e.key.as_str()))?;
            cmd.arg(format!("-i@{}", include.display()));
        }
        if !skipped_devices.is_empty() {
            let exclude = work_absolute.join("exclude.txt");
            write_archive_listfile(&exclude, skipped_devices.iter())?;
            cmd.arg(format!("-x@{}", exclude.display()));
        }
        let input = password_stdin(&mut cmd, password, false)?;
        cmd.arg("--").arg(archive);
        let latest = std::sync::Arc::new(std::sync::Mutex::new(None::<(u8, String)>));
        let writer = latest.clone();
        let sink: ProgressSink = std::sync::Arc::new(move |p, name| {
            if let Ok(mut slot) = writer.lock() {
                *slot = Some((p, name.to_owned()));
            }
        });
        let mut reported = 0;
        let mut poll = || {
            if let Some((percent, name)) = latest.lock().ok().and_then(|mut slot| slot.take()) {
                let percent = percent.min(99);
                if percent > reported {
                    reported = percent;
                    engine_progress(percent, unpacked_bytes, &name);
                }
            }
        };
        match execute_capture_polled(cmd, cancel, Some(sink), &mut poll, input) {
            Ok(_) => {}
            Err(error) => {
                // Preserve per-member password recovery and legacy handling
                // of exceptional decoder failures. Cancel never retries.
                check_cancel(cancel)?;
                let terminal = matches!(
                    original_error_key(&error),
                    Some("DISKISFULL" | "CANNOT_FIND_NEXTVOLUME" | "CANNOT_CREATEFILE")
                );
                if !terminal && (may_need_password_retry || password_failure(&error)) {
                    engine_progress(0, None, "");
                    return Ok(BatchExtraction::RetryIndividually);
                }
                return Err(error);
            }
        }
        check_cancel(cancel)?;
        verify_extracted_manifest(&decoded, expected, cancel)?;
        let aggregate = if moves.iter().all(|(from, to)| from == to) {
            decoded
        } else {
            let aggregate = work.join("selected");
            fs::create_dir(&aggregate).map_err(|e| e.to_string())?;
            for (from, to) in moves {
                check_cancel(cancel)?;
                rename_new(&decoded.join(from), &aggregate.join(to))?;
            }
            aggregate
        };
        check_cancel(cancel)?;
        // Commit errors must NEVER trigger a second decode/retry.
        if new_destination {
            ensure_plain_path(destination)?;
            rename_new(&aggregate, destination)?;
        } else {
            commit_checked_aggregate(&aggregate, destination, cancel, conflicts)?;
        }
        let last = entries.last().map_or("", |e| e.key.as_str());
        engine_progress(100, unpacked_bytes, last);
        progress(total, total, last);
        Ok(BatchExtraction::Complete)
    })();
    let _ = remove_tree_clearing_readonly(&work);
    result
}

#[allow(clippy::too_many_arguments)]
pub fn extract_entries_with_locale(
    archive: &Path,
    destination: &Path,
    keys: &[String],
    initial_password: Option<&str>,
    cancel: &AtomicBool,
    conflicts: &mut dyn FnMut(&Path, &Path) -> ConflictChoice,
    passwords: &mut dyn FnMut(&Path, Option<&str>) -> Option<String>,
    progress: &mut dyn FnMut(usize, usize, &str),
    language: Option<&crate::compat::Language>,
) -> Result<(), String> {
    let prepared = prepare_extraction(archive, initial_password, cancel, passwords, language)?;
    extract_prepared_with_locale(
        prepared,
        destination,
        keys,
        cancel,
        conflicts,
        passwords,
        progress,
        &mut |_, _, _| {},
        false,
        language,
    )
}

pub struct PreparedExtraction {
    archive: PathBuf,
    header_password: Option<String>,
    entries: Vec<ArchiveEntry>,
    encrypted: HashSet<String>,
    iso9660_fallback: bool,
    skipped_devices: Vec<String>,
    _source_guard: Option<fs::File>,
}
impl PreparedExtraction {
    pub fn single_root_folder(&self) -> bool {
        has_single_root_folder(&self.entries)
    }
    pub fn password(&self) -> Option<&str> {
        self.header_password.as_deref()
    }
}

pub fn prepare_extraction(
    archive: &Path,
    initial_password: Option<&str>,
    cancel: &AtomicBool,
    passwords: &mut dyn FnMut(&Path, Option<&str>) -> Option<String>,
    language: Option<&crate::compat::Language>,
) -> Result<PreparedExtraction, String> {
    use std::sync::atomic::Ordering;
    check_cancel(cancel)?;
    if !bundled_can_browse(archive) {
        return Err(Diag::ArchiveUnsupported(archive).render(language));
    }
    ensure_plain_path(archive)?;
    let archive = resolve_archive_path(archive).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    let source_guard = {
        use std::os::windows::fs::OpenOptionsExt;
        if fs::canonicalize(&archive).is_ok() {
            let guard = fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .custom_flags(0x00200000)
                .open(&archive)
                .map_err(|e| e.to_string())?;
            let metadata = guard.metadata().map_err(|e| e.to_string())?;
            if !metadata.is_file() || is_reparse(&metadata) {
                return Err("Archive source is not an ordinary file".into());
            }
            Some(guard)
        } else {
            None
        }
    };
    #[cfg(not(windows))]
    let source_guard = None;
    let mut header_password = initial_password.map(str::to_owned);
    let (entries, encrypted, iso9660_fallback, skipped_devices) = loop {
        match list_details(&archive, header_password.as_deref(), cancel) {
            Ok(details) => break details,
            Err(error) if password_failure(&error) => match passwords(&archive, None) {
                Some(value) if !value.is_empty() => header_password = Some(value),
                _ => {
                    cancel.store(true, Ordering::Relaxed);
                    return Err("Archive password request cancelled".into());
                }
            },
            Err(error) => return Err(error),
        }
    };
    Ok(PreparedExtraction {
        archive,
        header_password,
        entries,
        encrypted,
        iso9660_fallback,
        skipped_devices,
        _source_guard: source_guard,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn extract_prepared_with_locale(
    prepared: PreparedExtraction,
    destination: &Path,
    keys: &[String],
    cancel: &AtomicBool,
    conflicts: &mut dyn FnMut(&Path, &Path) -> ConflictChoice,
    passwords: &mut dyn FnMut(&Path, Option<&str>) -> Option<String>,
    progress: &mut dyn FnMut(usize, usize, &str),
    engine_progress: &mut dyn FnMut(u8, Option<u64>, &str),
    new_destination: bool,
    language: Option<&crate::compat::Language>,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    check_cancel(cancel)?;
    ensure_plain_path(destination)?;
    let PreparedExtraction {
        archive,
        mut header_password,
        entries,
        encrypted,
        iso9660_fallback,
        skipped_devices,
        _source_guard,
    } = prepared;
    let (entries, wanted, placements) = select_extraction_entries(entries, keys, cancel, language)?;
    let total = entries.len();
    progress(0, total, "");
    if new_destination && total == 0 {
        check_cancel(cancel)?;
        return fs::create_dir(destination).map_err(|e| e.to_string());
    }
    if new_destination && destination.exists() {
        return Err("Extraction destination already exists".into());
    }
    // Restrict the optimized path to formats with a named multi-member
    // decoder. Single-stream wrappers and unusual disk-image handlers retain
    // the existing member decoder, which has format-specific compatibility
    // behavior and no N-times launch cost for one stream.
    let named_archive = archive_format(&archive).is_some_and(|f| {
        matches!(
            f.as_str(),
            "7z" | "zip"
                | "zipx"
                | "rar"
                | "arj"
                | "alz"
                | "egg"
                | "tar"
                | "iso"
                | "cab"
                | "wim"
                | "swm"
                | "esd"
        )
    });
    let use_bulk = named_archive && total > 0;
    #[cfg(test)]
    let use_bulk = use_bulk && !ARCHIVE_TEST_FORCE_INDIVIDUAL.with(|flag| flag.get());
    let encrypted_files = entries
        .iter()
        .filter(|e| !e.is_dir && encrypted.contains(&e.key))
        .count();
    let files = entries.iter().filter(|e| !e.is_dir).count();
    if use_bulk && header_password.is_none() && encrypted_files > 0 && encrypted_files == files {
        let first = entries.iter().find(|e| !e.is_dir).unwrap();
        match passwords(&archive, Some(&first.key)) {
            Some(value) if !value.is_empty() => header_password = Some(value),
            _ => {
                cancel.store(true, Ordering::Relaxed);
                return Err("Archive password request cancelled".into());
            }
        }
    }
    // Known-password archives are tried as one set. On a mixed-password
    // diagnostic the previous per-member retries preserve successful entries.
    if use_bulk && (encrypted_files == 0 || header_password.is_some()) {
        match extract_batch(
            &archive,
            destination,
            &entries,
            &wanted,
            header_password.as_deref(),
            iso9660_fallback,
            &skipped_devices,
            !encrypted.is_empty(),
            new_destination,
            cancel,
            conflicts,
            progress,
            engine_progress,
        )? {
            BatchExtraction::Complete => return Ok(()),
            BatchExtraction::RetryIndividually => progress(0, total, ""),
        }
    }
    let parent = stage_parent(destination);
    ensure_plain_path(parent)?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let aggregate = unique_path(parent, "aggregate");
    fs::create_dir(&aggregate).map_err(|e| e.to_string())?;
    let mut known = vec![header_password];
    let mut completed = 0usize;
    let mut stopped = None;
    let mut password_request_cancelled = false;
    for (entry, placed) in entries.iter().zip(&placements) {
        if let Err(error) = check_cancel(cancel) {
            stopped = Some(error);
            break;
        }
        let relative = entry.key.replace('\\', "/");
        // Fixed: extracting items chosen in an archive subfolder recreated that subfolder path ("dir/sub/c.txt" -> destination\dir\sub\c.txt).
        // Now the parent path of chosen items is removed so they land directly under the destination (destination\c.txt). Full extraction (no keys) is unchanged.
        let target = aggregate.join(placed);
        if entry.is_dir {
            if let Err(e) = fs::create_dir_all(&target) {
                stopped = Some(e.to_string());
                break;
            }
            completed += 1;
            progress(completed, total, &entry.key);
            continue;
        }
        let mut candidate_index = 0;
        let mut supplied = None;
        loop {
            if let Err(error) = check_cancel(cancel) {
                stopped = Some(error);
                break;
            }
            let password = if candidate_index < known.len() {
                let value = known[candidate_index].clone();
                candidate_index += 1;
                value
            } else {
                supplied.take()
            };
            let attempt = unique_path(parent, "decode");
            if let Err(e) = fs::create_dir(&attempt) {
                stopped = Some(e.to_string());
                break;
            }
            let decoded = (|| {
                let attempt_absolute = resolve_archive_path(&attempt).map_err(|e| e.to_string())?;
                let mut cmd = command()?;
                cmd.current_dir(&attempt_absolute);
                cmd.args(["x", "-y", "-sccUTF-8", "-spd", "-snl-"])
                    .arg(format!("-o{}", attempt_absolute.display()));
                if iso9660_fallback {
                    cmd.arg("-tiso");
                }
                let input = password_stdin(&mut cmd, password.as_deref(), false)?;
                cmd.arg("--").arg(&archive).arg(&entry.key);
                execute_capture_with_input(cmd, cancel, input)?;
                inspect_tree(&attempt)?;
                let source = attempt.join(&relative);
                let metadata = fs::symlink_metadata(&source)
                    .map_err(|e| format!("Missing decoded entry {}: {e}", entry.key))?;
                if !metadata.is_file() || (entry.size_known && metadata.len() != entry.size) {
                    return Err(Diag::ArchiveDecodedMismatch(&entry.key).render(language));
                }
                let target_parent = target
                    .parent()
                    .ok_or_else(|| Diag::ArchiveDecodedParent.render(language))?;
                fs::create_dir_all(target_parent).map_err(|e| e.to_string())?;
                rename_new(&source, &target)
            })();
            let _ = remove_tree_clearing_readonly(&attempt);
            match decoded {
                Ok(()) => {
                    if !known.contains(&password) {
                        known.push(password)
                    }
                    completed += 1;
                    progress(completed, total, &entry.key);
                    break;
                }
                Err(error) if password_failure(&error) => {
                    if candidate_index < known.len() {
                        continue;
                    }
                    match passwords(&archive, Some(&entry.key)) {
                        Some(value) => supplied = Some(value),
                        None => {
                            password_request_cancelled = true;
                            stopped = Some("Archive password request cancelled".into());
                            break;
                        }
                    }
                }
                Err(error) => {
                    stopped = Some(error);
                    break;
                }
            }
        }
        if stopped.is_some() {
            break;
        }
    }
    let result = (|| {
        // A user/operator Cancel must not publish a partially completed
        // extraction. Password-decline still intentionally preserves entries
        // that were decoded before the unknown-password member.
        let operation_cancelled = cancel.load(Ordering::Relaxed) && !password_request_cancelled;
        if operation_cancelled && stopped.is_none() {
            return Err("Cancelled".into());
        }
        let mut preserved = 0;
        if completed > 0
            && !operation_cancelled
            && !(new_destination && stopped.as_deref().and_then(missing_volume).is_some())
        {
            let finish_cancel = AtomicBool::new(false);
            let commit_cancel = if password_request_cancelled {
                &finish_cancel
            } else {
                cancel
            };
            if new_destination {
                inspect_tree(&aggregate)?;
                ensure_plain_path(destination)?;
                check_cancel(commit_cancel)?;
                rename_new(&aggregate, destination)?;
            } else {
                commit_aggregate(&aggregate, destination, commit_cancel, conflicts)?;
            }
            preserved = completed;
        }
        if let Some(error) = stopped {
            let preserved = if new_destination && missing_volume(&error).is_some() {
                0
            } else {
                preserved
            };
            Err(Diag::ArchivePartial(&error, preserved).render(language))
        } else {
            Ok(())
        }
    })();
    let _ = remove_tree_clearing_readonly(&aggregate);
    result
}

/// 7-Zip diagnostic classification matching original FUN_00404890 (archive engine error number -> [RES] key). It reads 7-Zip text instead of the original engine number.
/// None when unknown (the 7-Zip text as is).
pub fn original_error_key(message: &str) -> Option<&'static str> {
    if password_failure(message) {
        return Some("INVALID_PASSWORD");
    }
    let lower = message.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
    Some(if has(&["bundled 7-zip not found"]) {
        "7ZDLL_LOAD_FAILED"
    } else if has(&["not enough space on the disk", "disk is full", "disk full"]) {
        "DISKISFULL"
    } else if has(&["missing volume"]) {
        "CANNOT_FIND_NEXTVOLUME"
    } else if has(&[
        "cannot open the file as archive",
        "can not open the file as archive",
        "is not archive",
        "unsupported archive",
    ]) {
        "UNSUPPORTED_ARCHIVE_FILE"
    } else if has(&[
        "data error",
        "crc failed",
        "headers error",
        "unexpected end of archive",
    ]) {
        "RAR_INVALIDFILE_OR_CORRUPTED"
    } else if has(&[
        "can not open output file",
        "cannot open output file",
        "cannot create",
        "can not create",
    ]) {
        "CANNOT_CREATEFILE"
    } else if has(&["write error", "cannot write", "can not write"]) {
        "WRITE_FAILED"
    } else if has(&["read error", "cannot read", "can not read"]) {
        "CANNOT_READFILE"
    } else if has(&[
        "cannot open",
        "can not open",
        "cannot find the file",
        "cannot find the path",
    ]) {
        "CANNOT_OPEN_FILE"
    } else {
        return None;
    })
}

/// The name in a 7-Zip "ERROR: Missing volume : name" line (%s of the original ARC_CHANGEVOL). None when absent.
pub fn missing_volume(message: &str) -> Option<String> {
    message.lines().find_map(|line| {
        let lower = line.to_lowercase();
        let at = lower.find("missing volume")?;
        let rest = line[at + "missing volume".len()..].trim_start();
        let name = rest.strip_prefix(':').unwrap_or(rest).trim();
        (!name.is_empty()).then(|| name.to_owned())
    })
}

/// Match 7-Zip's diagnostic grammar, never a filename merely containing password words.
fn password_failure(message: &str) -> bool {
    message.lines().any(|line| {
        let line = line.trim();
        let line = line.split_once("): ").map(|(_, s)| s).unwrap_or(line);
        line.starts_with("ERROR: Wrong password : ")
            || line.starts_with("ERROR: Data Error in encrypted file. Wrong password? : ")
            || (line.starts_with("ERROR: ")
                && (line.ends_with(" : Cannot open encrypted archive. Wrong password?")
                    || line.ends_with(" : Can not open encrypted archive. Wrong password?")))
    })
}

#[cfg(test)]
mod interactive_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod configured_tests;
#[cfg(test)]
mod safety_tests;

#[cfg(test)]
mod entry_tests;

#[cfg(test)]
mod regression_tests;
