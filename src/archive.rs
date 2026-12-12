//! Archive operations use bundled 7-Zip, validated entries and isolated extraction.
use crate::fsops::{
    ConflictChoice, check_cancel, ensure_plain_path, is_reparse, rename_new, unique_path,
};
use crate::operation_diagnostic::OperationDiagnostic as Diag;
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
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
    let name = name.to_lowercase();
    let expected = expected.to_lowercase();
    if name == expected {
        return true;
    }
    if let Some(suffix) = name.strip_prefix(&(expected.clone() + "."))
        && !suffix.is_empty()
        && suffix.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    let Some((stem, extension)) = expected.rsplit_once('.') else {
        return false;
    };
    if let Some(part) = name
        .strip_prefix(&(stem.to_owned() + ".part"))
        .and_then(|s| s.strip_suffix(&(".".to_owned() + extension)))
        && !part.is_empty()
        && part.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    let prefix = if extension == "rar" {
        Some(".r")
    } else if extension == "arj" {
        Some(".a")
    } else {
        None
    };
    if let Some(prefix) = prefix
        && let Some(number) = name.strip_prefix(&(stem.to_owned() + prefix))
    {
        return number.len() == 2 && number.bytes().all(|b| b.is_ascii_digit());
    }
    false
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
        let _ = fs::remove_dir_all(&backup);
        return Err(error);
    }
    fs::remove_dir_all(&backup).map_err(|e| {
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
    create_with_progress_policy(sources, output, options, cancel, progress, false)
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
                copy_tree(source, &target, cancel, &mut copy_buffer)?;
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
                let _ = fs::remove_dir_all(&unpack);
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
                password_arg(&mut cmd, Some(&options.password))?;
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
        execute_capture_progress(cmd, cancel, sink)?;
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
        password_arg(&mut verify, password)?;
        verify.arg("--").arg(first);
        execute(verify, cancel)?;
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
        }
    })();
    let _ = fs::remove_dir_all(&snapshot);
    let _ = fs::remove_dir_all(&output_stage);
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
    execute_capture_progress(command, cancel, None)
}

fn execute_capture_progress(
    command: Command,
    cancel: &AtomicBool,
    progress: Option<ProgressSink>,
) -> Result<String, String> {
    execute_capture_polled(command, cancel, progress, &mut || {})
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
) -> Result<String, String> {
    check_cancel(cancel)?;
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    #[cfg(test)]
    ARCHIVE_PROCESS_COUNT.with(|count| count.set(count.get() + 1));
    let stdout = child.stdout.take().ok_or("Missing stdout")?;
    let stderr = child.stderr.take().ok_or("Missing stderr")?;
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
fn password_arg(command: &mut Command, password: Option<&str>) -> Result<(), String> {
    if let Some(p) = password {
        if p.contains('\0') || p.contains('\n') || p.contains('\r') {
            return Err("Invalid archive password".into());
        }
        command.arg(format!("-p{p}"));
    } else {
        command.arg("-p");
    }
    Ok(())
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
    password_arg(&mut cmd, password)?;
    cmd.arg("--").arg(archive);
    let listing = execute(cmd, cancel)?;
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
    password_arg(&mut cmd, password)?;
    cmd.arg("--").arg(&archive);
    // Some real ISO9660/UDF hybrid discs have a broken UDF header. 7zip+
    // autodetects UDF and returns exit 2 even when ISO9660 is perfectly
    // readable. Retry *only .iso files*, and only after autodetect fails.
    // Extraction must use the same handler as the successful listing.
    let (text, iso9660_fallback) = match execute(cmd, cancel) {
        Ok(text) => (text, false),
        Err(first)
            if archive_format(&archive).as_deref() == Some("iso") && !password_failure(&first) =>
        {
            check_cancel(cancel)?;
            let mut retry = command()?;
            retry.args(["l", "-tiso", "-slt", "-ba", "-sccUTF-8"]);
            password_arg(&mut retry, password)?;
            retry.arg("--").arg(&archive);
            (
                execute(retry, cancel)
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

fn move_identity(file: &fs::File) -> Option<MoveIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return None;
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    let created = (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
        | u64::from(info.ftCreationTime.dwLowDateTime);
    (index != 0).then_some((info.dwVolumeSerialNumber, index, created))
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
            if move_identity(&input) != Some(identity)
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
            if !meta.is_dir() || move_identity(&directory) != Some(identity) {
                return Err(changed());
            }
            check_cancel(cancel)?;
            crate::fsops::finish_transfer_source(directory, source, Ok(()))?;
        }
    }
    Ok(())
}

/// The snapshot owns its destination and never changes the original.
/// Depth-first iteration avoids queuing every file/path pair in wide
/// directories; restore directory metadata immediately after its children.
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
                identity: move_identity(&input),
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
            let result = fs::remove_file(p);
            if let Err(e) = result {
                errors.push(e.to_string())
            }
        }
        for p in self.dirs.iter().rev() {
            if let Err(e) = fs::remove_dir(p) {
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
        let _ = fs::remove_dir_all(&backup);
        return Err(error);
    }
    fs::remove_dir_all(&backup).map_err(|e| {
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
        password_arg(&mut cmd, password)?;
        cmd.arg("--").arg(archive);
        execute(cmd, cancel)?;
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
            let _ = fs::remove_dir_all(&backup);
            return Err(error);
        }
        fs::remove_dir_all(&backup).map_err(|e| {
            format!(
                "Extraction committed; backup cleanup failed at {}: {e}",
                backup.display()
            )
        })?;
        Ok(())
    })();
    let _ = fs::remove_dir_all(&stage);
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
        identity: move_identity(file).map(|(volume, id, _)| (volume, id)),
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
    let _ = fs::remove_dir_all(&stage);
    result
}

fn edit_command(verb: &str, archive: &Path, password: Option<&str>) -> Result<Command, String> {
    let mut command = command()?;
    command.args([verb, "-y", "-sccUTF-8"]);
    if let Some(p) = password.filter(|p| !p.is_empty()) {
        if p.contains('\0') || p.contains('\n') || p.contains('\r') {
            return Err("Invalid archive password".into());
        }
        command.arg(format!("-p{p}"));
    }
    command.arg("--").arg(archive);
    Ok(command)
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
    let mut command = edit_command("d", copy, password)?;
    command.args(&arguments);
    execute(command, cancel)?;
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
            let mut command = edit_command("rn", copy, password)?;
            command.arg(from_arg).arg(to_arg);
            execute(command, cancel)?;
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
    add_entries_with(archive, prefix, sources, password, cancel, &mut |_, _| {
        AddConflict::Merge
    })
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
    conflicts: &mut dyn FnMut(&Path, &ArchiveEntry) -> AddConflict,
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
        loop {
            let child_key = format!("{key}/{name}");
            let Some(entry) = existing.find(&child_key) else {
                break;
            };
            match conflicts(&child_path, &entry) {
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

/// add_entries plus name conflict handling (`conflicts(source, existing item)`).
/// Builds that path shape in a staging folder and copies into it (source files are not touched), then passes only the top names.
pub fn add_entries_with(
    archive: &Path,
    prefix: &str,
    sources: &[PathBuf],
    password: Option<&str>,
    cancel: &AtomicBool,
    conflicts: &mut dyn FnMut(&Path, &ArchiveEntry) -> AddConflict,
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
    conflicts: &mut dyn FnMut(&Path, &ArchiveEntry) -> AddConflict,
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
    conflicts: &mut dyn FnMut(&Path, &ArchiveEntry) -> AddConflict,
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
    conflicts: &mut dyn FnMut(&Path, &ArchiveEntry) -> AddConflict,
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
                match conflicts(source, &entry) {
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
                    let mut command = edit_command("d", copy, password)?;
                    command.args(&removals);
                    execute(command, cancel)?;
                }
                let mut command = edit_command("a", copy, password)?;
                command.current_dir(&snapshot_abs).args(&tops);
                execute(command, cancel)?;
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
    let _ = fs::remove_dir_all(&snapshot);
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
    let _ = fs::remove_dir_all(&holder);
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
        password_arg(&mut cmd, password)?;
        cmd.arg("--").arg(archive).arg(key);
        execute(cmd, cancel)?;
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
        let _ = fs::remove_dir_all(&folder);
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
        password_arg(&mut cmd, password)?;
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
        match execute_capture_polled(cmd, cancel, Some(sink), &mut poll) {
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
    let _ = fs::remove_dir_all(&work);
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
                password_arg(&mut cmd, password.as_deref())?;
                cmd.arg("--").arg(&archive).arg(&entry.key);
                execute_capture(cmd, cancel)?;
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
            let _ = fs::remove_dir_all(&attempt);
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
                            cancel.store(true, Ordering::Relaxed);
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
        if completed > 0
            && !(new_destination && stopped.as_deref().and_then(missing_volume).is_some())
        {
            let finish_cancel = AtomicBool::new(false);
            let commit_cancel = if cancel.load(Ordering::Relaxed) {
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
        }
        if let Some(error) = stopped {
            let preserved = if new_destination && missing_volume(&error).is_some() {
                0
            } else {
                completed
            };
            Err(Diag::ArchivePartial(&error, preserved).render(language))
        } else {
            Ok(())
        }
    })();
    let _ = fs::remove_dir_all(&aggregate);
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
mod interactive_tests {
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
            original_error_key(
                "ERROR: Can not open output file : Access is denied. : C:\\o\\a.txt"
            ),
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
            decode_tool_output(
                b"\r\n7zip+\xa5\xe1 : Copyright (c)\r\nPath = \xa5\xe1\r\n".to_vec()
            )
            .is_err()
        );
        assert!(decode_tool_output(b"Path = \xa5\xe1\r\n".to_vec()).is_err());
        assert_eq!(
            decode_tool_output(b"\r\n7-Zip 26.04 : Copyright (c) Igor Pavlov\r\nok".to_vec())
                .unwrap(),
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
                &mut |source, entry| {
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
            &mut |source, entry| {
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
            &mut |_, entry| {
                asked += 1;
                // If the first new name exists too, it asks again.
                if asked == 1 {
                    AddConflict::Rename("a.txt".into())
                } else {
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
            &mut |_, entry| {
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
                &mut |_, _| AddConflict::Cancel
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
            &mut |_, _| AddConflict::Replace,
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
            &mut |_, _| ConflictChoice::Overwrite,
            &mut |_, _| None,
        );
        assert!(result.is_err());
        assert_eq!(fs::read(p.join("out/folder/one")).unwrap(), b"first");
        assert_eq!(fs::read(p.join("out/folder/two")).unwrap(), b"old second");
        assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
        fs::remove_dir_all(p).unwrap();
    }
}
#[cfg(test)]
mod tests {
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
            &mut |_, _| {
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
                &mut |_, _| AddConflict::Rename("b".into()),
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
                &mut |_, _| AddConflict::Skip,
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
                &mut |_, _| AddConflict::Rename("new-a.txt".into()),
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
                &mut |source, _| {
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
            &mut |_, entry| {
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
            &mut |_, _| AddConflict::Rename("moved".into()),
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
            let mut hash =
                openssl::hash::Hasher::new(openssl::hash::MessageDigest::sha256()).unwrap();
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
                true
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
}

#[cfg(test)]
mod safety_tests {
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
}
#[cfg(test)]
mod configured_tests {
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
}

#[cfg(test)]
mod entry_tests {
    use super::*;

    #[test]
    fn selective_copy_refuses_missing_overlapping_or_colliding_keys_and_preserves_casefolded_paths()
    {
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
            validate_same_archive_transfer(
                &["source/folder".into(), "target/folder".into()],
                "target"
            )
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
                let mut cmd = edit_command("rn", staged, None)?;
                cmd.arg("a.txt").arg("first-change.txt");
                execute(cmd, &cancel)?;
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
        assert!(
            destination.join("dir/deep/c.txt").is_file() && !destination.join("a.txt").exists()
        );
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
        let corpus =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("target/archive-web-corpus/samples");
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
        let corpus =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("target/archive-web-corpus/samples");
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
}
