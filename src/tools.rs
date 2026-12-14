//! Local file tools. All writers stage output beside its target before commit.
use crate::fsops::{
    self, Entry, check_cancel, commit_file, ensure_plain_path, open_read, unique_path,
};
use sha2::Digest;
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};
/// C# ChecksumService.ComputeFileAsync: reads once for CRC32 (X8), MD5, SHA1, SHA256 (upper-case hex).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checksums {
    pub crc32: String,
    pub md5: String,
    pub sha1: String,
    pub sha256: String,
}
pub fn checksums(path: &Path, cancel: &AtomicBool) -> Result<Checksums, String> {
    use md5::Digest;
    check_cancel(cancel)?;
    let exact = fsops::checked_literal_path(path)?;
    let input = fsops::open_read_sequential(&exact, 1024 * 1024)?;
    let mut input = input;
    check_cancel(cancel)?;
    let (mut md5, mut sha1, mut sha256, mut crc) = (
        md5::Md5::new(),
        sha1::Sha1::new(),
        sha2::Sha256::new(),
        crc32fast::Hasher::new(),
    );
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        check_cancel(cancel)?;
        let n = match input.read(&mut buffer) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            other => other.map_err(|e| e.to_string())?,
        };
        if n == 0 {
            break;
        }
        let data = &buffer[..n];
        md5.update(data);
        sha1.update(data);
        sha256.update(data);
        crc.update(data);
    }
    check_cancel(cancel)?;
    Ok(Checksums {
        crc32: format!("{:08X}", crc.finalize()),
        md5: format!("{:X}", md5.finalize()),
        sha1: format!("{:X}", sha1.finalize()),
        sha256: format!("{:X}", sha256.finalize()),
    })
}
pub fn checksum(path: &Path, algorithm: &str) -> Result<String, String> {
    let exact = fsops::checked_literal_path(path)?;
    let mut input = open_read(&exact)?;
    let mut md5 = md5::Md5::new();
    let mut sha1 = sha1::Sha1::new();
    let mut sha256 = sha2::Sha256::new();
    let mut crc = crc32fast::Hasher::new();
    let algo = algorithm.to_ascii_lowercase().replace('-', "");
    if !["md5", "sha1", "sha256", "crc32"].contains(&algo.as_str()) {
        return Err("Supported algorithms: CRC32, MD5, SHA1, SHA256".into());
    }
    let mut buf = vec![0; 1024 * 1024];
    loop {
        let n = input.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        let data = &buf[..n];
        match algo.as_str() {
            "md5" => md5.update(data),
            "sha1" => sha1.update(data),
            "sha256" => sha256.update(data),
            _ => crc.update(data),
        }
    }
    Ok(match algo.as_str() {
        "md5" => format!("{:X}", md5.finalize()),
        "sha1" => format!("{:X}", sha1.finalize()),
        "sha256" => format!("{:X}", sha256.finalize()),
        _ => format!("{:08X}", crc.finalize()),
    })
}
pub fn split_file(
    path: &Path,
    destination: &Path,
    part_size: u64,
    cancel: &AtomicBool,
) -> Result<Vec<PathBuf>, String> {
    if part_size == 0 {
        return Err("Part size must be greater than zero".into());
    }
    check_cancel(cancel)?;
    ensure_plain_path(path)?;
    ensure_plain_path(destination)?;
    fs::create_dir_all(destination).map_err(|e| e.to_string())?;
    let len = fs::metadata(path).map_err(|e| e.to_string())?.len();
    let count = len.div_ceil(part_size).max(1);
    if count > 100_000 {
        return Err("Too many split parts (limit 100000)".into());
    }
    let name = path
        .file_name()
        .ok_or("Missing file name")?
        .to_string_lossy();
    let outputs: Vec<_> = (1..=count)
        .map(|i| destination.join(format!("{name}.{i:03}")))
        .collect();
    if outputs.iter().any(|p| fs::symlink_metadata(p).is_ok()) {
        return Err("A split part already exists".into());
    }
    let mut staged = Vec::new();
    let mut committed = Vec::new();
    let result = (|| {
        let mut input = open_read(path)?;
        let mut buf = vec![0; 1024 * 1024];
        let mut total_read = 0u64;
        for target in &outputs {
            check_cancel(cancel)?;
            let stage = unique_path(destination, "split");
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&stage)
                .map_err(|e| e.to_string())?;
            staged.push(stage.clone());
            let mut remaining = part_size;
            while remaining > 0 {
                check_cancel(cancel)?;
                let want = remaining.min(buf.len() as u64) as usize;
                let n = input.read(&mut buf[..want]).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                remaining -= n as u64;
                total_read += n as u64;
            }
            out.sync_all().map_err(|e| e.to_string())?;
            drop(out);
            check_cancel(cancel)?;
            commit_file(&stage, target, false)?;
            committed.push(target.clone());
        }
        if total_read != len {
            return Err("Input shrank while splitting".into());
        }
        if input.read(&mut [0; 1]).map_err(|e| e.to_string())? != 0 {
            return Err("Input grew while splitting".into());
        }
        Ok(outputs)
    })();
    for s in staged {
        let _ = fs::remove_file(s);
    }
    if result.is_err() {
        for p in committed {
            let _ = fs::remove_file(p);
        }
    }
    result
}
pub fn join_files(parts: &[PathBuf], output: &Path, cancel: &AtomicBool) -> Result<(), String> {
    if parts.is_empty() {
        return Err("No input parts".into());
    }
    check_cancel(cancel)?;
    ensure_plain_path(output)?;
    if output.exists() {
        return Err("Join output already exists".into());
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let stage = unique_path(parent, "join");
    let result = (|| {
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&stage)
            .map_err(|e| e.to_string())?;
        let mut buf = vec![0; 1024 * 1024];
        for p in parts {
            ensure_plain_path(p)?;
            let mut input = open_read(p)?;
            loop {
                check_cancel(cancel)?;
                let n = input.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            }
        }
        out.sync_all().map_err(|e| e.to_string())?;
        drop(out);
        check_cancel(cancel)?;
        commit_file(&stage, output, false)
    })();
    let _ = fs::remove_file(stage);
    result
}
/// Compile encoded needles once per search, and reuse a bounded I/O
/// buffer. memmem uses the optimized byte search, including matches that
/// span chunk boundaries. Preserve the legacy UTF-8/UTF-16/EUC-KR semantics.
struct ByteContentSearch {
    finders: Vec<memchr::memmem::Finder<'static>>,
    overlap: usize,
    buffer: Vec<u8>,
    carry: Vec<u8>,
}
impl ByteContentSearch {
    fn new(text: &str) -> Self {
        let mut needles = vec![
            text.as_bytes().to_vec(),
            text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
        ];
        let (encoded, _, errors) = encoding_rs::EUC_KR.encode(text);
        if !errors {
            needles.push(encoded.into_owned());
        }
        needles.sort();
        needles.dedup();
        let overlap = needles
            .iter()
            .map(Vec::len)
            .max()
            .unwrap_or(1)
            .saturating_sub(1);
        let finders = needles
            .iter()
            .map(|n| memchr::memmem::Finder::new(n).into_owned())
            .collect();
        Self {
            finders,
            overlap,
            buffer: Vec::new(),
            carry: Vec::new(),
        }
    }
    fn contains(&mut self, path: &Path, cancel: &AtomicBool) -> Result<bool, String> {
        if self.finders.iter().any(|f| f.needle().is_empty()) {
            return Ok(true);
        }
        let exact = fsops::checked_literal_path(path)?;
        let mut input = open_read(&exact)?;
        if self.buffer.is_empty() {
            self.buffer.resize(64 * 1024, 0);
        }
        self.carry.clear();
        loop {
            check_cancel(cancel)?;
            let n = input.read(&mut self.buffer).map_err(|e| e.to_string())?;
            if n == 0 {
                return Ok(false);
            }
            self.carry.extend_from_slice(&self.buffer[..n]);
            if self.finders.iter().any(|f| f.find(&self.carry).is_some()) {
                return Ok(true);
            }
            let keep = self.overlap.min(self.carry.len());
            let start = self.carry.len() - keep;
            self.carry.copy_within(start.., 0);
            self.carry.truncate(keep);
        }
    }
}
pub fn search(
    root: &Path,
    pattern: &str,
    content: &str,
    recursive: bool,
    cancel: &AtomicBool,
) -> Result<Vec<Entry>, String> {
    ensure_plain_path(root)?;
    let mut masks = Vec::new();
    for mask in pattern
        .split([';', ',', '|'])
        .filter(|s| !s.trim().is_empty())
    {
        let mut expression = String::from("(?i)^");
        for c in mask.trim().chars() {
            match c {
                '*' => expression.push_str(".*"),
                '?' => expression.push('.'),
                _ => expression.push_str(&regex::escape(&c.to_string())),
            }
        }
        expression.push('$');
        masks.push(regex::Regex::new(&expression).map_err(|e| e.to_string())?)
    }
    let mut pending = vec![root.to_owned()];
    let mut found = Vec::new();
    let mut search = ByteContentSearch::new(content);
    while let Some(dir) = pending.pop() {
        check_cancel(cancel)?;
        fsops::visit_dir_with_metadata(&dir, true, Some(cancel), |e, m| {
            if fsops::is_reparse(&m) {
                return Ok(());
            }
            if e.is_dir && recursive {
                pending.push(e.path.to_path_buf());
            }
            if (masks.is_empty() || masks.iter().any(|m| m.is_match(&e.name)))
                && (content.is_empty()
                    || (!e.is_dir && search.contains(&e.path.as_path(), cancel)?))
            {
                found.push(e)
            }
            Ok(())
        })?;
    }
    Ok(found)
}
/// Walk a comparison inventory without keeping a second queue of every
/// file in a wide directory. The pending stack contains directories only.
/// Recheck each queued directory immediately before descending, and reject
/// reparse points exactly as the original inventory did.
fn visit_inventory(
    root: &Path,
    cancel: &AtomicBool,
    visit: impl FnMut(&Path, bool, u64) -> Result<(), String>,
) -> Result<(), String> {
    visit_inventory_impl(root, cancel, true, visit)
}
fn visit_inventory_impl(
    root: &Path,
    cancel: &AtomicBool,
    use_native_probe: bool,
    mut visit: impl FnMut(&Path, bool, u64) -> Result<(), String>,
) -> Result<(), String> {
    use std::os::windows::fs::MetadataExt;
    ensure_plain_path(root)?;
    let mut pending = vec![root.to_owned()];
    // The by-name probe is an existing verified ordinary-file metadata
    // API. Restrict it to local volumes; keep the original handle route
    // for UNC/WSL, unsupported systems, or failed native probes.
    let probe_enabled = use_native_probe && crate::native::folder_size_local_volume(root);
    let metadata = |path: &Path| -> Result<fs::Metadata, String> {
        let m = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        if fsops::is_reparse(&m) {
            return Err(format!(
                "Reparse point cannot be compared: {}",
                path.display()
            ));
        }
        Ok(m)
    };
    while let Some(p) = pending.pop() {
        check_cancel(cancel)?;
        let m = metadata(&p)?;
        let key = p.strip_prefix(root).map_err(|e| e.to_string())?;
        if !key.as_os_str().is_empty() || m.is_file() {
            visit(key, m.is_dir(), m.len())?;
        }
        if m.is_dir() {
            let mut probe = if probe_enabled {
                crate::listing_cache::FolderPathProbe::new(&p)
            } else {
                None
            };
            for e in fs::read_dir(&p).map_err(|e| e.to_string())? {
                check_cancel(cancel)?;
                let entry = e.map_err(|e| e.to_string())?;
                let ty = entry.file_type().map_err(|e| e.to_string())?;
                if ty.is_dir() {
                    pending.push(entry.path());
                    continue;
                }
                // ReadDirectory's cached length is not authoritative for
                // hardlinks. Cached attributes only decide eligibility;
                // stat() supplies a fresh verified size, or we fall back.
                if let Some(probe) = probe.as_mut()
                    && ty.is_file()
                    && entry
                        .metadata()
                        .is_ok_and(|m| m.file_attributes() & 0x400 == 0)
                {
                    let name = entry.file_name();
                    if let Some((_, bytes, _)) = probe.stat(&name) {
                        visit(&key.join(name), false, bytes)?;
                        continue;
                    }
                }
                let child = entry.path();
                let m = metadata(&child)?;
                if m.is_dir() {
                    pending.push(child);
                } else {
                    let key = child.strip_prefix(root).map_err(|e| e.to_string())?;
                    visit(key, false, m.len())?;
                }
            }
        }
    }
    Ok(())
}
fn inventory(root: &Path, cancel: &AtomicBool) -> Result<BTreeMap<PathBuf, (bool, u64)>, String> {
    inventory_with_probe(root, cancel, true)
}
fn inventory_with_probe(
    root: &Path,
    cancel: &AtomicBool,
    use_native_probe: bool,
) -> Result<BTreeMap<PathBuf, (bool, u64)>, String> {
    let mut result = BTreeMap::new();
    visit_inventory_impl(root, cancel, use_native_probe, |key, dir, bytes| {
        result.insert(key.to_owned(), (dir, bytes));
        Ok(())
    })?;
    Ok(result)
}
fn equal_bytes(a: &Path, b: &Path, cancel: &AtomicBool) -> Result<bool, String> {
    let mut buffers = CompareBuffers::default();
    equal_bytes_reusing(a, b, cancel, &mut buffers)
}

/// A directory comparison can inspect thousands of files. Allocate its
/// streaming buffers only on the first content comparison, and keep them
/// local to the operation rather than zeroing 2 MiB for every file pair.
#[derive(Default)]
struct CompareBuffers {
    left: Vec<u8>,
    right: Vec<u8>,
}

fn equal_bytes_reusing(
    a: &Path,
    b: &Path,
    cancel: &AtomicBool,
    buffers: &mut CompareBuffers,
) -> Result<bool, String> {
    equal_bytes_with_hint(a, b, cancel, buffers, None)
}
fn equal_bytes_with_hint(
    a: &Path,
    b: &Path,
    cancel: &AtomicBool,
    buffers: &mut CompareBuffers,
    bytes: Option<u64>,
) -> Result<bool, String> {
    check_cancel(cancel)?;
    let mut a = fsops::open_read_sequential(a, bytes.unwrap_or(0))?;
    let mut b = fsops::open_read_sequential(b, bytes.unwrap_or(0))?;
    // The size is a read hint, never an EOF limit. Small-file comparisons
    // need not allocate two MiB; grow the same buffers for larger pairs.
    let chunk = bytes.unwrap_or(1024 * 1024).clamp(4096, 1024 * 1024) as usize;
    if buffers.left.len() < chunk {
        buffers.left.resize(chunk, 0);
    }
    if buffers.right.len() < chunk {
        buffers.right.resize(chunk, 0);
    }
    let (x, y) = (&mut buffers.left[..chunk], &mut buffers.right[..chunk]);
    loop {
        check_cancel(cancel)?;
        let an = match a.read(x) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            r => r.map_err(|e| e.to_string())?,
        };
        let mut bn = 0;
        while bn < an {
            check_cancel(cancel)?;
            let n = match b.read(&mut y[bn..an]) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                r => r.map_err(|e| e.to_string())?,
            };
            if n == 0 {
                break;
            }
            bn += n;
        }
        if an != bn || x[..an] != y[..bn] {
            return Ok(false);
        }
        if an == 0 {
            return Ok(b.read(&mut [0; 1]).map_err(|e| e.to_string())? == 0);
        }
    }
}
/// Differences use stable human-readable prefixes: left-only, right-only, type, size, content.
pub fn compare(
    left: &Path,
    right: &Path,
    content: bool,
    cancel: &AtomicBool,
) -> Result<Vec<String>, String> {
    let a = inventory(left, cancel)?;
    let b = inventory(right, cancel)?;
    let mut differences = Vec::new();
    let mut right_only = Vec::new();
    let mut buffers = CompareBuffers::default();
    let mut right_rows = b.iter().peekable();
    // Both inventories are sorted by exactly the same PathBuf ordering.
    // Walk them once instead of searching both B-trees for every name.
    // Preserve the established output ordering: all left differences
    // first, then right-only names in their original sorted order.
    for (k, (dir, size)) in &a {
        check_cancel(cancel)?;
        while right_rows.peek().is_some_and(|(other, _)| *other < k) {
            check_cancel(cancel)?;
            let (other, _) = right_rows.next().unwrap();
            right_only.push(format!("right-only: {}", other.display()));
        }
        let matching = if right_rows.peek().is_some_and(|(other, _)| *other == k) {
            right_rows.next().map(|(_, value)| value)
        } else {
            None
        };
        let reason = match matching {
            None => Some("left-only"),
            Some((d, _)) if d != dir => Some("type"),
            Some((_, s)) if !dir && s != size => Some("size"),
            Some(_)
                if !dir
                    && content
                    && !equal_bytes_with_hint(
                        &left.join(k),
                        &right.join(k),
                        cancel,
                        &mut buffers,
                        Some(*size),
                    )? =>
            {
                Some("content")
            }
            _ => None,
        };
        if let Some(reason) = reason {
            differences.push(format!("{reason}: {}", k.display()));
        }
    }
    for (k, _) in right_rows {
        check_cancel(cancel)?;
        right_only.push(format!("right-only: {}", k.display()));
    }
    differences.append(&mut right_only);
    Ok(differences)
}
/// Sum ordinary file sizes without following directory links.
/// A size-only operation does not need to retain an inventory at all.
pub fn directory_size(path: &Path, cancel: &AtomicBool) -> Result<u64, String> {
    let mut total = 0u64;
    visit_inventory(path, cancel, |_, dir, bytes| {
        if !dir {
            total = total.checked_add(bytes).ok_or("Directory size overflow")?;
        }
        Ok(())
    })?;
    Ok(total)
}
/// C# FolderSizeSummary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderSizeSummary {
    pub total_bytes: u64,
    pub files: u64,
    pub folders: u64,
    /// Unreadable items (up to 100, "path: message").
    pub errors: Vec<String>,
    pub(crate) links: Vec<crate::native::FolderLinkProbe>,
    pub(crate) link_overflow: bool,
}
impl FolderSizeSummary {
    pub(crate) fn add_bytes(&mut self, bytes: u64) {
        match self.total_bytes.checked_add(bytes) {
            Some(n) => self.total_bytes = n,
            None => {
                self.total_bytes = u64::MAX;
                if self.errors.len() < 100 {
                    self.errors.push("Folder size exceeds u64".into());
                }
            }
        }
    }
    pub(crate) fn add_file(
        &mut self,
        path: &Path,
        index_bytes: u64,
        verify: bool,
        wide: &mut Vec<u16>,
    ) {
        let (id, bytes, links) = if verify {
            match crate::listing_cache::folder_file_stat(path, wide) {
                Ok(stat) => stat,
                Err(e) => {
                    if self.errors.len() < 100 {
                        self.errors.push(format!("{}: {e}", path.display()));
                    }
                    return;
                }
            }
        } else {
            (0, index_bytes, 1)
        };
        self.record_verified(path, id, bytes, links);
    }
    fn record_verified(&mut self, path: &Path, id: u64, bytes: u64, links: u32) {
        self.add_bytes(bytes);
        self.files += 1;
        if links > 1 {
            if self.links.len() < crate::native::FOLDER_LINK_LIMIT && path.as_os_str().len() <= 1024
            {
                self.links.push(crate::native::FolderLinkProbe {
                    path: path.to_path_buf(),
                    id,
                    bytes,
                });
            } else {
                self.link_overflow = true;
            }
        }
    }
    pub(crate) fn merge(&mut self, child: Self) {
        self.add_bytes(child.total_bytes);
        self.files += child.files;
        self.folders += child.folders;
        self.errors.extend(
            child
                .errors
                .into_iter()
                .take(100usize.saturating_sub(self.errors.len())),
        );
        self.link_overflow |= child.link_overflow
            || self.links.len() + child.links.len() > crate::native::FOLDER_LINK_LIMIT;
        self.links.extend(
            child
                .links
                .into_iter()
                .take(crate::native::FOLDER_LINK_LIMIT.saturating_sub(self.links.len())),
        );
    }
}

/// Reuse the UTF-16 directory prefix for sibling metadata probes.
/// For the common one-link case no full child PathBuf or parallel queue
/// is needed. Unsupported APIs and failed probes retain the original
/// authoritative handle fallback and error semantics.
pub(crate) struct FolderEntryProbe {
    verify: bool,
    path_probe: Option<crate::listing_cache::FolderPathProbe>,
    wide: Vec<u16>,
}
impl FolderEntryProbe {
    pub(crate) fn new(parent: &Path, verify: bool) -> Self {
        Self {
            verify,
            path_probe: if verify {
                crate::listing_cache::FolderPathProbe::new(parent)
            } else {
                None
            },
            wide: Vec::new(),
        }
    }
    pub(crate) fn add(
        &mut self,
        entry: &fs::DirEntry,
        index_bytes: u64,
        summary: &mut FolderSizeSummary,
    ) {
        if !self.verify {
            summary.add_bytes(index_bytes);
            summary.files += 1;
            return;
        }
        if let Some(stat) = self
            .path_probe
            .as_mut()
            .and_then(|probe| probe.stat(&entry.file_name()))
        {
            let (id, bytes, links) = stat;
            if links == 1 {
                summary.add_bytes(bytes);
                summary.files += 1;
            } else {
                summary.record_verified(&entry.path(), id, bytes, links);
            }
        } else {
            summary.add_file(&entry.path(), index_bytes, true, &mut self.wide);
        }
    }
}
/// C# FolderSizeService.CalculateAsync: skips reparse points per root, counts a file root as one file and a folder root as one folder,
/// then descends depth first (links are not followed). Collects up to 100 errors. None when cancelled.
pub fn folder_size_summary(roots: &[PathBuf], cancel: &AtomicBool) -> Option<FolderSizeSummary> {
    use std::os::windows::fs::MetadataExt;
    const REPARSE: u32 = 0x400;
    const DIRECTORY: u32 = 0x10;
    let mut summary = FolderSizeSummary::default();
    let error = |summary: &mut FolderSizeSummary, path: &Path, message: String| {
        if summary.errors.len() < 100 {
            summary
                .errors
                .push(format!("{}: {message}", path.display()));
        }
    };
    for root in roots {
        if check_cancel(cancel).is_err() {
            return None;
        }
        let exact = match fsops::literal_io_path(root) {
            Ok(path) => path,
            Err(e) => {
                error(&mut summary, root, e.to_string());
                continue;
            }
        };
        let metadata = match fs::symlink_metadata(&exact) {
            Ok(m) => m,
            Err(e) => {
                error(&mut summary, root, e.to_string());
                continue;
            }
        };
        let attributes = metadata.file_attributes();
        if attributes & REPARSE != 0 {
            continue;
        }
        if attributes & DIRECTORY == 0 {
            summary.add_file(
                root,
                metadata.len(),
                crate::native::folder_size_local_volume(root),
                &mut Vec::new(),
            );
            continue;
        }
        // Only the non-checkpoint scan uses WSL-local totals. Do not attach
        // Windows watch identities to native inode observations.
        #[cfg(windows)]
        if crate::fsops::is_wsl_unc(root) {
            // Small WSL directories enumerate quickly through Windows and
            // do not justify starting a process in the distribution. Publish
            // only a complete bounded scan; otherwise switch to Linux-local
            // enumeration, never combine partial counts from two backends.
            let mut quick = FolderSizeSummary::default();
            let mut budget = FolderScanBudget::wsl_quick();
            if scan_known_directory(root, cancel, &mut quick, false, Some(&mut budget)).is_some()
                && quick.errors.is_empty()
            {
                summary.merge(quick);
                continue;
            }
            if check_cancel(cancel).is_err() {
                return None;
            }
            if let Some(Ok(out)) = crate::wsl_delete::try_size(root, cancel) {
                summary.add_bytes(out.bytes);
                summary.files += out.files;
                summary.folders += out.folders;
                // The native scan counts hard-link names but cannot provide
                // Win32 alias identities for a reusable watch checkpoint.
                summary.link_overflow = true;
                continue;
            }
            if check_cancel(cancel).is_err() {
                return None;
            }
        }
        let verify = crate::native::folder_size_local_volume(root);
        scan_known_directory(root, cancel, &mut summary, verify, None)?;
    }
    Some(summary)
}

/// The parent enumeration already supplied non-reparse directory metadata.
/// Reuse the exact original iterative traversal rather than query that root twice.
pub(crate) fn folder_size_summary_known_directory(
    root: &Path,
    cancel: &AtomicBool,
    verify: bool,
) -> Option<FolderSizeSummary> {
    folder_size_summary_known_directory_monitored(root, cancel, verify, None)
}

pub(crate) fn folder_size_summary_known_directory_monitored(
    root: &Path,
    cancel: &AtomicBool,
    verify: bool,
    monitor: Option<&mut FolderScanMonitor<'_>>,
) -> Option<FolderSizeSummary> {
    let mut summary = FolderSizeSummary::default();
    scan_known_directory_monitored(root, cancel, &mut summary, verify, None, monitor)?;
    Some(summary)
}

// A bounded attempt returns None without publishing any partial total.
// The caller can defer that job to the ordinary checkpoint-aware worker.
pub(crate) fn folder_size_summary_bounded(
    root: &Path,
    cancel: &AtomicBool,
    limit: usize,
    deadline: std::time::Instant,
) -> Option<FolderSizeSummary> {
    let mut summary = FolderSizeSummary::default();
    let mut budget = FolderScanBudget {
        remaining: limit,
        deadline,
        max_folders: None,
    };
    scan_known_directory(root, cancel, &mut summary, true, Some(&mut budget))?;
    Some(summary)
}
/// A bounded attempt is all-or-nothing. A wide WSL tree is handed to the
/// native helper before descending hundreds of UNC directory handles.
/// Give genuinely small trees enough time to avoid process startup cost.
struct FolderScanBudget {
    remaining: usize,
    deadline: std::time::Instant,
    max_folders: Option<u64>,
}
impl FolderScanBudget {
    fn wsl_quick() -> Self {
        Self {
            remaining: 2048,
            deadline: std::time::Instant::now() + std::time::Duration::from_millis(180),
            max_folders: Some(64),
        }
    }
    fn take(&mut self) -> bool {
        if self.remaining == 0 || std::time::Instant::now() >= self.deadline {
            return false;
        }
        self.remaining -= 1;
        true
    }
    fn permits_folders(&self, count: u64) -> bool {
        self.max_folders.is_none_or(|limit| count <= limit)
    }
}
/// Only an automatic, notification-backed full scan may abandon work
/// whose root proof is already invalid. No partial totals are returned.
/// Leave small scans intact (including the bounded hard-link retry).
pub(crate) struct FolderScanMonitor<'a> {
    watch: &'a crate::native::FolderSizeWatch,
    pub(crate) examined: u64,
    pub(crate) interrupted: bool,
    preserve_full: bool,
}
impl<'a> FolderScanMonitor<'a> {
    pub(crate) fn new(watch: &'a crate::native::FolderSizeWatch) -> Self {
        Self {
            watch,
            examined: 0,
            interrupted: false,
            preserve_full: false,
        }
    }
    pub(crate) fn observe_aliases(&mut self, summary: &FolderSizeSummary) {
        // A native stat of a stale hard-link filename can itself signal
        // the watch. Finish reconciling the aliases in that attempt rather
        // than refreshing only an early prefix of a large linked tree.
        self.preserve_full |= !summary.links.is_empty() || summary.link_overflow;
    }
    pub(crate) fn visit(&mut self) -> bool {
        if self.preserve_full {
            return true;
        }
        self.examined += 1;
        if self.examined >= 4096 && self.examined.is_multiple_of(512) && !self.watch.unchanged() {
            self.interrupted = true;
        }
        !self.interrupted
    }
}

fn scan_known_directory(
    root: &Path,
    cancel: &AtomicBool,
    summary: &mut FolderSizeSummary,
    verify: bool,
    budget: Option<&mut FolderScanBudget>,
) -> Option<()> {
    scan_known_directory_monitored(root, cancel, summary, verify, budget, None)
}

fn scan_known_directory_monitored(
    root: &Path,
    cancel: &AtomicBool,
    summary: &mut FolderSizeSummary,
    verify: bool,
    mut budget: Option<&mut FolderScanBudget>,
    mut monitor: Option<&mut FolderScanMonitor<'_>>,
) -> Option<()> {
    use std::os::windows::fs::MetadataExt;
    const REPARSE: u32 = 0x400;
    const DIRECTORY: u32 = 0x10;
    let error = |summary: &mut FolderSizeSummary, path: &Path, message: String| {
        if summary.errors.len() < 100 {
            summary
                .errors
                .push(format!("{}: {message}", path.display()));
        }
    };
    summary.folders += 1;
    if budget
        .as_deref()
        .is_some_and(|b| !b.permits_folders(summary.folders))
    {
        return None;
    }
    let mut pending = vec![root.to_path_buf()];
    while let Some(folder) = pending.pop() {
        if check_cancel(cancel).is_err()
            || !budget.as_deref_mut().is_none_or(FolderScanBudget::take)
            || !monitor.as_deref_mut().is_none_or(FolderScanMonitor::visit)
        {
            return None;
        }
        // A directory could have become a junction after its parent's
        // enumeration. Recheck immediately before descending; never
        // intentionally enumerate a reparse target.
        let exact = match fsops::literal_io_path(&folder) {
            Ok(path) => path,
            Err(e) => {
                error(summary, &folder, e.to_string());
                continue;
            }
        };
        match fs::symlink_metadata(&exact) {
            Ok(m) if m.file_attributes() & REPARSE == 0 && m.is_dir() => {}
            Ok(_) => {
                error(summary, &folder, "Directory identity changed".into());
                continue;
            }
            Err(e) => {
                error(summary, &folder, e.to_string());
                continue;
            }
        }
        let entries = match fs::read_dir(&exact) {
            Ok(entries) => entries,
            Err(e) => {
                error(summary, &folder, e.to_string());
                continue;
            }
        };
        let child_start = pending.len();
        let mut files = FolderEntryProbe::new(&folder, verify);
        for entry in entries {
            // A single huge directory can contain millions of files.
            // Navigation and foreground file operations must cancel
            // automatic enumeration without waiting for that whole folder.
            if check_cancel(cancel).is_err()
                || !budget.as_deref_mut().is_none_or(FolderScanBudget::take)
                || !monitor.as_deref_mut().is_none_or(FolderScanMonitor::visit)
            {
                return None;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    error(summary, &folder, e.to_string());
                    break;
                }
            };
            let metadata = match entry.metadata() {
                Ok(m) => m,
                Err(e) => {
                    error(summary, &entry.path(), e.to_string());
                    continue;
                }
            };
            let attributes = metadata.file_attributes();
            if attributes & REPARSE != 0 {
                continue;
            }
            if attributes & DIRECTORY != 0 {
                summary.folders += 1;
                if budget
                    .as_deref()
                    .is_some_and(|b| !b.permits_folders(summary.folders))
                {
                    return None;
                }
                pending.push(folder.join(entry.file_name()));
            } else {
                files.add(&entry, metadata.len(), summary);
                if let Some(monitor) = monitor.as_deref_mut() {
                    monitor.observe_aliases(summary);
                }
            }
        }
        // It is a stack, so push in reverse to descend in list order.
        pending[child_start..].reverse();
    }
    Some(())
}

/// C# FileAttributeChanges: tri-state attributes (None = unchanged), modification time to set, include subfolders, apply to folders too.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AttributeChanges {
    pub archive: Option<bool>,
    pub hidden: Option<bool>,
    pub system: Option<bool>,
    pub read_only: Option<bool>,
    pub modified: Option<std::time::SystemTime>,
    pub recursive: bool,
    pub apply_to_folders: bool,
}

/// Depth first (stack); reparse points are never attribute-change targets.
fn safe_entries(root: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    use std::os::windows::fs::MetadataExt;
    let mut pending = vec![root.to_path_buf()];
    while let Some(folder) = pending.pop() {
        let exact = fsops::checked_literal_path(&folder)?;
        for entry in fs::read_dir(&exact).map_err(|e| format!("{}: {e}", folder.display()))? {
            let entry = entry.map_err(|e| format!("{}: {e}", folder.display()))?;
            // DirEntry::metadata (on Windows the FindNextFileW values, not following links) = same meaning as symlink_metadata, without opening each file.
            let metadata = entry
                .metadata()
                .map_err(|e| format!("{}: {e}", entry.path().display()))?;
            let attributes = metadata.file_attributes();
            if attributes & 0x400 != 0 {
                continue;
            }
            out.push(entry.path());
            if attributes & 0x10 != 0 {
                pending.push(entry.path());
            }
        }
    }
    Ok(())
}

/// Change attributes and time on the same exact opened object. Folders
/// are skipped when "apply to folders" is off; links are not followed.
pub fn change_attributes_and_time(paths: &[PathBuf], changes: &AttributeChanges) -> Vec<String> {
    use std::os::windows::fs::MetadataExt;
    let mut errors = Vec::new();
    let mut targets = Vec::new();
    for path in paths {
        let exact = match fsops::checked_literal_path(path) {
            Ok(exact) => exact,
            Err(error) => {
                errors.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        let metadata = match fs::symlink_metadata(&exact) {
            Ok(metadata) => metadata,
            Err(error) => {
                errors.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        targets.push(exact.to_path_buf());
        if changes.recursive
            && metadata.file_attributes() & (0x10 | 0x400) == 0x10
            && let Err(error) = safe_entries(&exact, &mut targets)
        {
            errors.push(error);
        }
    }
    let mut seen = std::collections::HashSet::new();
    for path in targets {
        // Preserve case-sensitive NTFS names. Deduplicate exact paths,
        // not distinct files which merely differ by case.
        if !seen.insert(path.clone()) {
            continue;
        }
        let result = (|| {
            let handle = attribute_handle(&path)?;
            let attributes = handle
                .metadata()
                .map_err(|e| e.to_string())?
                .file_attributes();
            if !changes.apply_to_folders && attributes & 0x10 != 0 {
                return Ok(());
            }
            let update = |value: u32, bit: u32, state: Option<bool>| match state {
                Some(true) => value | bit,
                Some(false) => value & !bit,
                None => value,
            };
            let mut value = attributes;
            value = update(value, 0x20, changes.archive);
            value = update(value, 0x2, changes.hidden);
            value = update(value, 0x4, changes.system);
            value = update(value, 0x1, changes.read_only);
            update_attribute_handle(&handle, value, changes.modified)
        })();
        if let Err(message) = result {
            errors.push(format!("{}: {message}", path.display()));
        }
    }
    errors
}

/// Read the same literal object that the attribute writer will address.
/// The dialog must never initialize flags from a trimmed DOS alias.
pub fn attribute_metadata(path: &Path) -> Result<fs::Metadata, String> {
    let exact = fsops::checked_literal_path(path)?;
    fs::symlink_metadata(&exact).map_err(|e| e.to_string())
}

fn attribute_handle(path: &Path) -> Result<fs::File, String> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::*;
    let exact = fsops::checked_literal_path(path)?;
    let handle = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&exact)
        .map_err(|e| e.to_string())?;
    if handle
        .metadata()
        .map_err(|e| e.to_string())?
        .file_attributes()
        & FILE_ATTRIBUTE_REPARSE_POINT
        != 0
    {
        return Err("Attribute target is a reparse point".into());
    }
    Ok(handle)
}

/// A single handle update prevents a rename between attribute and
/// timestamp writes. Zero timestamps leave existing times unchanged.
fn update_attribute_handle(
    handle: &fs::File,
    bits: u32,
    modified: Option<std::time::SystemTime>,
) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::*;
    let ticks = match modified {
        Some(time) => {
            let elapsed = time
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| e.to_string())?;
            i64::try_from(elapsed.as_nanos() / 100 + 116_444_736_000_000_000)
                .map_err(|e| e.to_string())?
        }
        None => 0,
    };
    let settable =
        bits & !(0x10 | 0x40 | 0x80 | 0x200 | 0x400 | 0x800 | 0x4000 | 0x8000 | 0x40000 | 0x400000);
    let info = FILE_BASIC_INFO {
        CreationTime: 0,
        LastAccessTime: 0,
        LastWriteTime: ticks,
        ChangeTime: 0,
        FileAttributes: if settable == 0 {
            FILE_ATTRIBUTE_NORMAL
        } else {
            settable
        },
    };
    if unsafe {
        SetFileInformationByHandle(
            handle.as_raw_handle(),
            FileBasicInfo,
            (&info as *const FILE_BASIC_INFO).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

/// Toggle only the read-only bit, preserving all other attributes.
pub fn set_readonly(path: &Path, readonly: bool) -> Result<(), String> {
    let handle = attribute_handle(path)?;
    let mut permissions = handle.metadata().map_err(|e| e.to_string())?.permissions();
    permissions.set_readonly(readonly);
    handle
        .set_permissions(permissions)
        .map_err(|e| e.to_string())
}
/// Read native Windows attribute bits (hidden/system/archive/read-only etc.).
#[cfg(windows)]
pub fn attributes(path: &Path) -> Result<u32, String> {
    use std::os::windows::fs::MetadataExt;
    let exact = fsops::literal_io_path(path).map_err(|e| e.to_string())?;
    fs::symlink_metadata(&exact)
        .map(|m| m.file_attributes())
        .map_err(|e| e.to_string())
}
/// Change explicit Windows attribute bits; reparse points are always rejected.
#[cfg(windows)]
pub fn set_attributes(path: &Path, bits: u32) -> Result<(), String> {
    if bits & !0x20a7 != 0 {
        return Err("Unsupported attribute bits".into());
    }
    update_attribute_handle(&attribute_handle(path)?, bits, None)
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchCategory {
    #[default]
    All,
    Documents,
    Pictures,
    Audio,
    Video,
    Archives,
    Applications,
    Folders,
    Other,
}
#[derive(Debug, Clone, Copy, Default)]
pub enum SearchTimeKind {
    #[default]
    Any,
    Modified,
    Created,
    Accessed,
}
#[derive(Debug, Clone)]
pub struct SearchCriteria {
    pub roots: Vec<PathBuf>,
    pub name_patterns: String,
    pub extension_patterns: String,
    pub content: String,
    pub recursive: bool,
    pub include_hidden: bool,
    pub include_files: bool,
    pub include_folders: bool,
    pub match_case: bool,
    pub minimum_bytes: Option<u64>,
    pub maximum_bytes: Option<u64>,
    pub date_from: Option<std::time::SystemTime>,
    pub date_to: Option<std::time::SystemTime>,
    pub time_kind: SearchTimeKind,
    pub category: SearchCategory,
}
impl Default for SearchCriteria {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            name_patterns: "*".into(),
            extension_patterns: String::new(),
            content: String::new(),
            recursive: true,
            include_hidden: false,
            include_files: true,
            include_folders: false,
            match_case: false,
            minimum_bytes: None,
            maximum_bytes: None,
            date_from: None,
            date_to: None,
            time_kind: SearchTimeKind::Any,
            category: SearchCategory::All,
        }
    }
}
/// The same wildcard syntax for local and session-scoped name searches.
pub fn search_name_masks(patterns: &str, case: bool) -> Result<Vec<regex::Regex>, String> {
    masks(patterns, case)
}

fn masks(patterns: &str, case: bool) -> Result<Vec<regex::Regex>, String> {
    patterns
        .split([';', ',', '|'])
        .filter(|p| !p.trim().is_empty())
        .map(|p| {
            let mut r = if case {
                String::from("^")
            } else {
                String::from("(?i)^")
            };
            for c in p.trim().chars() {
                match c {
                    '*' => r.push_str(".*"),
                    '?' => r.push('.'),
                    _ => r.push_str(&regex::escape(&c.to_string())),
                }
            }
            r.push('$');
            regex::Regex::new(&r).map_err(|e| e.to_string())
        })
        .collect()
}
const SEARCH_GROUPS: [(SearchCategory, &str); 6] = [
    (
        SearchCategory::Documents,
        "csv djvu doc docm docx dot dotm dotx epub html htm json key md numbers odf odg odp ods odt pages pdf pot potm potx ppt pptm pptx pps ppsm ppsx rtf tex txt xls xlsb xlsm xlsx xlt xltm xltx xml yaml yml",
    ),
    (
        SearchCategory::Pictures,
        "arw avif bmp cr2 cr3 dng emf gif heic heif ico jfi jfif jif jpe jpeg jpg jxl nef orf png psd raw rw2 svg tif tiff webp wmf xcf",
    ),
    (
        SearchCategory::Audio,
        "aac ac3 aif aiff alac amr ape dff dsf flac m4a m4b mid midi mka mp3 oga ogg opus wav wma",
    ),
    (
        SearchCategory::Video,
        "3g2 3gp asf avi f4v flv m2ts m4v mkv mov mp4 mpe mpeg mpg mxf ogv rm rmvb ts vob webm wmv",
    ),
    (
        SearchCategory::Archives,
        "7z ace alz arj br bz2 cab deb dmg egg esd gz iso lz lz4 lzh lzma lzo pkg rar rpm tar tgz wim xar xz z zip zst zstd",
    ),
    (
        SearchCategory::Applications,
        "appinstaller appx appxbundle bat cmd com cpl dll drv exe msi msix msixbundle msp msu ocx ps1 psd1 psm1 reg scr sys vbs wsf",
    ),
];
fn category_matches(category: SearchCategory, entry: &Entry) -> bool {
    if category == SearchCategory::All {
        return true;
    }
    if category == SearchCategory::Folders {
        return entry.is_dir;
    }
    if entry.is_dir {
        return false;
    }
    // Use exactly the legacy extension groups and Unicode lowercase
    // semantics. A bitset also preserves any overlapping categories.
    static INDEX: std::sync::OnceLock<std::collections::HashMap<&'static str, u8>> =
        std::sync::OnceLock::new();
    let index = INDEX.get_or_init(|| {
        let mut index = std::collections::HashMap::new();
        for (i, (_, extensions)) in SEARCH_GROUPS.iter().enumerate() {
            for extension in extensions.split_whitespace() {
                *index.entry(extension).or_insert(0) |= 1u8 << i;
            }
        }
        index
    });
    let ext = entry
        .path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let ext = if ext.is_ascii() && !ext.bytes().any(|b| b.is_ascii_uppercase()) {
        std::borrow::Cow::Borrowed(ext)
    } else {
        std::borrow::Cow::Owned(ext.to_lowercase())
    };
    let bits = index.get(ext.as_ref()).copied().unwrap_or(0);
    if category == SearchCategory::Other {
        return bits == 0;
    }
    SEARCH_GROUPS
        .iter()
        .position(|(c, _)| *c == category)
        .is_some_and(|i| bits & (1u8 << i) != 0)
}
#[derive(Default)]
struct DecodedTextScratch {
    buffer: Vec<u8>,
    text: String,
}
impl DecodedTextScratch {
    fn decode_chunks(
        &mut self,
        path: &Path,
        cancel: &AtomicBool,
        mut consume: impl FnMut(&str) -> Result<bool, String>,
    ) -> Result<bool, String> {
        check_cancel(cancel)?;
        let exact = fsops::checked_literal_path(path)?;
        let mut file = open_read(&exact)?;
        let Self { buffer, text } = self;
        if buffer.is_empty() {
            buffer.resize(64 * 1024, 0);
        }
        let first = file.read(buffer).map_err(|e| e.to_string())?;
        let sample = &buffer[..first];
        let (encoding, skip) = if sample.starts_with(&[0xef, 0xbb, 0xbf]) {
            (encoding_rs::UTF_8, 3)
        } else if sample.starts_with(&[0xff, 0xfe]) {
            (encoding_rs::UTF_16LE, 2)
        } else if sample.starts_with(&[0xfe, 0xff]) {
            (encoding_rs::UTF_16BE, 2)
        } else {
            let utf8 = match std::str::from_utf8(sample) {
                Ok(_) => true,
                Err(e) => e.error_len().is_none(),
            };
            (
                if utf8 {
                    encoding_rs::UTF_8
                } else {
                    encoding_rs::EUC_KR
                },
                0,
            )
        };
        let mut decoder = encoding.new_decoder_without_bom_handling();
        let mut pending = &buffer[skip..first];
        let mut eof = first == 0;
        loop {
            check_cancel(cancel)?;
            text.clear();
            text.reserve(pending.len() * 4 + 16);
            let (result, used, errors) = decoder.decode_to_string(pending, text, eof);
            if errors {
                return Err(format!(
                    "Invalid {} text in {}",
                    encoding.name(),
                    path.display()
                ));
            }
            if consume(text)? {
                return Ok(true);
            }
            if used < pending.len() {
                pending = &pending[used..];
                continue;
            }
            if eof {
                return Ok(false);
            }
            if matches!(result, encoding_rs::CoderResult::OutputFull) {
                pending = &[];
                continue;
            }
            let n = file.read(buffer).map_err(|e| e.to_string())?;
            pending = &buffer[..n];
            eof = n == 0;
        }
    }
}
struct FoldedContentSearch {
    needle: String,
    scratch: DecodedTextScratch,
    carry: String,
}
impl FoldedContentSearch {
    fn new(needle: &str) -> Self {
        Self {
            needle: needle.to_lowercase(),
            scratch: Default::default(),
            carry: String::new(),
        }
    }
    fn contains(&mut self, path: &Path, cancel: &AtomicBool) -> Result<bool, String> {
        let Self {
            needle,
            scratch,
            carry,
        } = self;
        carry.clear();
        scratch.decode_chunks(path, cancel, |chunk| {
            if chunk.is_ascii() {
                let start = carry.len();
                carry.push_str(chunk);
                carry[start..].make_ascii_lowercase();
            } else {
                // Preserve the existing context-sensitive Unicode folding
                // for each decoded chunk (e.g. Greek final sigma).
                carry.push_str(&chunk.to_lowercase());
            }
            if carry.contains(needle.as_str()) {
                return Ok(true);
            }
            let keep = needle.len().saturating_sub(1).min(carry.len());
            let mut start = carry.len() - keep;
            while !carry.is_char_boundary(start) {
                start += 1;
            }
            carry.drain(..start);
            Ok(false)
        })
    }
}
pub fn search_advanced(
    criteria: &SearchCriteria,
    cancel: &AtomicBool,
) -> Result<Vec<Entry>, String> {
    search_advanced_with_progress(criteria, cancel, &mut |_, _, _| {})
}
/// [`search_advanced`] that reports (items checked, matches, current folder) for each folder and every 256 items
/// (C# SearchProgress(Scanned, Matches, CurrentPath) for SearchProgressWindow).
pub fn search_advanced_with_progress(
    criteria: &SearchCriteria,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(usize, usize, &Path),
) -> Result<Vec<Entry>, String> {
    if criteria.roots.is_empty() {
        return Err("At least one search root is required".into());
    }
    if criteria
        .minimum_bytes
        .zip(criteria.maximum_bytes)
        .is_some_and(|(a, b)| a > b)
        || criteria
            .date_from
            .zip(criteria.date_to)
            .is_some_and(|(a, b)| a > b)
    {
        return Err("Search range minimum exceeds maximum".into());
    }
    let name_masks = masks(&criteria.name_patterns, criteria.match_case)?;
    let extensions = criteria
        .extension_patterns
        .split([';', ',', '|'])
        .filter(|e| !e.trim().is_empty())
        .map(|e| e.trim().trim_start_matches("*.").trim_start_matches('.'))
        .collect::<Vec<_>>()
        .join(";");
    let ext_masks = masks(&extensions, criteria.match_case)?;
    let mut pending = criteria.roots.clone();
    let mut visited = std::collections::HashSet::new();
    let mut found = Vec::new();
    let mut scanned = 0usize;
    // Build only the selected content matcher, and only for nonempty content.
    let mut byte_search = (!criteria.content.is_empty() && criteria.match_case)
        .then(|| ByteContentSearch::new(&criteria.content));
    let mut folded = (!criteria.content.is_empty() && !criteria.match_case)
        .then(|| FoldedContentSearch::new(&criteria.content));
    while let Some(root) = pending.pop() {
        check_cancel(cancel)?;
        let exact = fsops::checked_literal_path(&root)?;
        let canonical = fs::canonicalize(&exact).map_err(|e| e.to_string())?;
        if !visited.insert(canonical) {
            continue;
        }
        progress(scanned, found.len(), &root);
        fsops::visit_dir_with_metadata(
            &root,
            criteria.include_hidden,
            Some(cancel),
            |entry, metadata| {
                scanned += 1;
                if scanned & 255 == 0 {
                    progress(scanned, found.len(), &root);
                }
                if fsops::is_reparse(&metadata) {
                    return Ok(());
                }
                if entry.is_dir && criteria.recursive {
                    pending.push(entry.path.to_path_buf())
                }
                if (entry.is_dir
                    && !criteria.include_folders
                    && criteria.category != SearchCategory::Folders)
                    || (!entry.is_dir
                        && (!criteria.include_files
                            || criteria.category == SearchCategory::Folders))
                    || !category_matches(criteria.category, &entry)
                    || (!name_masks.is_empty()
                        && !name_masks.iter().any(|m| m.is_match(&entry.name)))
                {
                    return Ok(());
                }
                if !entry.is_dir {
                    let ext = entry
                        .path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("");
                    if !ext_masks.is_empty() && !ext_masks.iter().any(|m| m.is_match(ext)) {
                        return Ok(());
                    }
                    if criteria.minimum_bytes.is_some_and(|n| entry.size < n)
                        || criteria.maximum_bytes.is_some_and(|n| entry.size > n)
                    {
                        return Ok(());
                    }
                }
                if criteria.date_from.is_some() || criteria.date_to.is_some() {
                    let times = match criteria.time_kind {
                        SearchTimeKind::Modified => [metadata.modified().ok(), None, None],
                        SearchTimeKind::Created => [metadata.created().ok(), None, None],
                        SearchTimeKind::Accessed => [metadata.accessed().ok(), None, None],
                        SearchTimeKind::Any => [
                            metadata.modified().ok(),
                            metadata.created().ok(),
                            metadata.accessed().ok(),
                        ],
                    };
                    if !times.into_iter().flatten().any(|t| {
                        criteria.date_from.is_none_or(|d| t >= d)
                            && criteria.date_to.is_none_or(|d| t <= d)
                    }) {
                        return Ok(());
                    }
                }
                if !criteria.content.is_empty()
                    && (entry.is_dir
                        || if let Some(search) = byte_search.as_mut() {
                            !search.contains(&entry.path.as_path(), cancel)?
                        } else {
                            !folded
                                .as_mut()
                                .expect("nonempty folded content")
                                .contains(&entry.path.as_path(), cancel)?
                        })
                {
                    return Ok(());
                }
                found.push(entry);
                Ok(())
            },
        )?;
    }
    progress(scanned, found.len(), Path::new(""));
    // The last progress callback can request cancellation too. Never
    // publish a successful search after observing that request.
    check_cancel(cancel)?;
    Ok(found)
}
/// Decode UTF-8/UTF-16 BOM or Korean ANSI inputs, then write one selected encoding.
pub fn merge_text_files(
    parts: &[PathBuf],
    output: &Path,
    encoding: &str,
    separator: &str,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if parts.is_empty() {
        return Err("No text inputs".into());
    }
    check_cancel(cancel)?;
    ensure_plain_path(output)?;
    if output.exists() {
        return Err("Merge output already exists".into());
    }
    let label = encoding.to_ascii_lowercase();
    let utf16le = matches!(label.as_str(), "utf-16" | "utf-16le");
    let utf16be = label == "utf-16be";
    let selected = if label == "utf-8-bom" {
        encoding_rs::UTF_8
    } else {
        encoding_rs::Encoding::for_label(label.as_bytes()).ok_or("Unknown output encoding")?
    };
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let stage = unique_path(parent, "merge-text");
    let result = (|| {
        let mut writer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&stage)
            .map_err(|e| e.to_string())?;
        if utf16le {
            writer.write_all(&[0xff, 0xfe]).map_err(|e| e.to_string())?
        } else if utf16be {
            writer.write_all(&[0xfe, 0xff]).map_err(|e| e.to_string())?
        } else if label == "utf-8-bom" {
            writer
                .write_all(&[0xef, 0xbb, 0xbf])
                .map_err(|e| e.to_string())?
        }
        let mut write_text = |text: &str| -> Result<bool, String> {
            let bytes = if utf16le {
                text.encode_utf16().flat_map(u16::to_le_bytes).collect()
            } else if utf16be {
                text.encode_utf16().flat_map(u16::to_be_bytes).collect()
            } else {
                let (bytes, _, errors) = selected.encode(text);
                if errors {
                    return Err("Text cannot be represented in the output encoding".into());
                }
                bytes.into_owned()
            };
            writer.write_all(&bytes).map_err(|e| e.to_string())?;
            Ok(false)
        };
        let mut scratch = DecodedTextScratch::default();
        for (i, path) in parts.iter().enumerate() {
            if i > 0 {
                write_text(separator)?;
            }
            scratch.decode_chunks(path, cancel, &mut write_text)?;
        }
        writer.sync_all().map_err(|e| e.to_string())?;
        drop(writer);
        check_cancel(cancel)?;
        commit_file(&stage, output, false)
    })();
    let _ = fs::remove_file(stage);
    result
}
/// Copy and verify an ordinary disk-image file. Raw disks/volumes are deliberately rejected.
pub fn copy_image(source: &Path, output: &Path, cancel: &AtomicBool) -> Result<(), String> {
    for path in [source, output] {
        let raw = path.to_string_lossy().replace('/', "\\");
        if raw.starts_with("\\\\.\\") || raw.starts_with("\\\\?\\") || raw.ends_with(':') {
            return Err("Raw device image operations require a validated removable device and are unavailable in this file-copy API".into());
        }
        ensure_plain_path(path)?;
    }
    if !fs::metadata(source).map_err(|e| e.to_string())?.is_file() {
        return Err("Image source must be an ordinary file".into());
    }
    join_files(&[source.to_owned()], output, cancel)?;
    if !equal_bytes(source, output, cancel)? {
        return Err("Image verification failed; source may have changed".into());
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;
    pub(super) fn fixture() -> PathBuf {
        // Windows wall-clock timestamps can repeat across test threads.
        // Atomically claim a fresh directory rather than reusing one that
        // another test may remove while this test still needs it.
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        loop {
            let p = std::env::temp_dir().join(format!(
                "ndr-tools-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            match fs::create_dir(&p) {
                Ok(()) => return p,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create owned tool fixture {}: {e}", p.display()),
            }
        }
    }
    #[test]
    fn parallel_tool_fixtures_are_exclusively_owned() {
        let barrier = std::sync::Barrier::new(16);
        let paths = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..16)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        (0..16).map(|_| fixture()).collect::<Vec<_>>()
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        let distinct = paths.iter().collect::<std::collections::HashSet<_>>().len();
        for p in &paths {
            fs::remove_dir(p).unwrap();
        }
        assert_eq!(distinct, 256);
    }
    #[test]
    fn checksums_match_known_vectors() {
        let p = fixture();
        fs::write(p.join("a"), b"abc").unwrap();
        assert_eq!(
            checksum(&p.join("a"), "sha256").unwrap(),
            "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
        );
        assert_eq!(checksum(&p.join("a"), "crc32").unwrap(), "352441C2");
        let all = checksums(&p.join("a"), &AtomicBool::new(false)).unwrap();
        assert_eq!(all.crc32, "352441C2");
        assert_eq!(all.md5, "900150983CD24FB0D6963F7D28E17F72");
        assert_eq!(all.sha1, "A9993E364706816ABA3E25717850C26C9CD0D89D");
        assert_eq!(
            all.sha256,
            "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
        );
        assert!(checksums(&p.join("a"), &AtomicBool::new(true)).is_err());
        fs::write(p.join("empty"), []).unwrap();
        let empty = checksums(&p.join("empty"), &AtomicBool::new(false)).unwrap();
        assert_eq!(empty.crc32, "00000000");
        assert_eq!(empty.md5, "D41D8CD98F00B204E9800998ECF8427E");
        assert_eq!(empty.sha1, "DA39A3EE5E6B4B0D3255BFEF95601890AFD80709");
        assert_eq!(
            empty.sha256,
            "E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855"
        );
        assert!(checksum(&p.join("a"), "unknown").is_err());
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn split_join_roundtrip_and_preserve_existing_output() {
        let p = fixture();
        let flag = AtomicBool::new(false);
        fs::write(p.join("a"), b"abcdefgh").unwrap();
        let parts = split_file(&p.join("a"), &p, 3, &flag).unwrap();
        assert_eq!(parts.len(), 3);
        join_files(&parts, &p.join("joined"), &flag).unwrap();
        assert_eq!(fs::read(p.join("joined")).unwrap(), b"abcdefgh");
        assert!(join_files(&parts, &p.join("joined"), &AtomicBool::new(true)).is_err());
        assert_eq!(fs::read(p.join("joined")).unwrap(), b"abcdefgh");
        assert!(split_file(&p.join("a"), &p, 0, &flag).is_err());
        assert!(split_file(&p.join("a"), &p, 3, &flag).is_err());
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn search_and_compare_find_real_differences() {
        let p = fixture();
        fs::create_dir_all(p.join("left/sub")).unwrap();
        fs::create_dir_all(p.join("right/sub")).unwrap();
        let korean = "\u{D55C}\u{AD6D}\u{C5B4}";
        fs::write(p.join("left/sub/a.txt"), format!("hello {korean}")).unwrap();
        fs::write(p.join("right/sub/a.txt"), "hello english").unwrap();
        let flag = AtomicBool::new(false);
        let found = search(&p.join("left"), "*.txt", korean, true, &flag).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            compare(&p.join("left"), &p.join("right"), true, &flag)
                .unwrap()
                .len(),
            1
        );
        fs::remove_dir_all(p).unwrap();
    }
    // Keep the old implementation as a test-only reference for parity and
    // an explicit benchmark. It retains every queued file path.
    fn reference_inventory(
        root: &Path,
        cancel: &AtomicBool,
    ) -> Result<BTreeMap<PathBuf, (bool, u64)>, String> {
        ensure_plain_path(root)?;
        let mut result = BTreeMap::new();
        let mut pending = vec![root.to_owned()];
        while let Some(p) = pending.pop() {
            check_cancel(cancel)?;
            let m = fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
            if fsops::is_reparse(&m) {
                return Err(format!("Reparse point cannot be compared: {}", p.display()));
            }
            let key = p.strip_prefix(root).map_err(|e| e.to_string())?.to_owned();
            if !key.as_os_str().is_empty() || m.is_file() {
                result.insert(key, (m.is_dir(), m.len()));
            }
            if m.is_dir() {
                for e in fs::read_dir(&p).map_err(|e| e.to_string())? {
                    pending.push(e.map_err(|e| e.to_string())?.path());
                }
            }
        }
        Ok(result)
    }
    fn reference_compare(
        left: &Path,
        right: &Path,
        content: bool,
        cancel: &AtomicBool,
    ) -> Result<Vec<String>, String> {
        let a = reference_inventory(left, cancel)?;
        let b = reference_inventory(right, cancel)?;
        let mut differences = Vec::new();
        let mut buffers = CompareBuffers::default();
        for (k, (dir, size)) in &a {
            check_cancel(cancel)?;
            let reason = match b.get(k) {
                None => Some("left-only"),
                Some((d, _)) if d != dir => Some("type"),
                Some((_, s)) if !dir && s != size => Some("size"),
                Some(_)
                    if !dir
                        && content
                        && !equal_bytes_reusing(
                            &left.join(k),
                            &right.join(k),
                            cancel,
                            &mut buffers,
                        )? =>
                {
                    Some("content")
                }
                _ => None,
            };
            if let Some(reason) = reason {
                differences.push(format!("{reason}: {}", k.display()));
            }
        }
        for k in b.keys() {
            if !a.contains_key(k) {
                differences.push(format!("right-only: {}", k.display()));
            }
        }
        Ok(differences)
    }
    #[test]
    fn batch4111_streaming_inventory_and_merge_preserve_output_order_and_sizes() {
        let root = fixture();
        let a = root.join("left");
        let b = root.join("right");
        for p in [&a, &b] {
            fs::create_dir_all(p.join("nested")).unwrap();
        }
        fs::create_dir(a.join("type")).unwrap();
        fs::write(b.join("type"), b"type").unwrap();
        for i in 0..160 {
            let name = format!("nested/{i:04}-\u{D55C}.txt");
            if i % 5 != 0 {
                fs::write(a.join(&name), format!("{i:04}")).unwrap();
            }
            if i % 7 != 0 {
                fs::write(
                    b.join(&name),
                    if i % 11 == 0 {
                        "different".into()
                    } else if i % 3 == 0 {
                        "0000".into()
                    } else {
                        format!("{i:04}")
                    },
                )
                .unwrap();
            }
        }
        let cancel = AtomicBool::new(false);
        for p in [&a, &b] {
            let old = reference_inventory(p, &cancel).unwrap();
            assert_eq!(inventory(p, &cancel).unwrap(), old);
            assert_eq!(
                directory_size(p, &cancel).unwrap(),
                old.values()
                    .filter(|(dir, _)| !dir)
                    .map(|(_, n)| n)
                    .sum::<u64>()
            );
        }
        for content in [false, true] {
            assert_eq!(
                compare(&a, &b, content, &cancel).unwrap(),
                reference_compare(&a, &b, content, &cancel).unwrap()
            );
        }
        let f = root.join("single");
        fs::write(&f, b"123").unwrap();
        assert_eq!(directory_size(&f, &cancel).unwrap(), 3);
        assert_eq!(
            inventory(&f, &cancel).unwrap(),
            reference_inventory(&f, &cancel).unwrap()
        );
        assert!(directory_size(&a, &AtomicBool::new(true)).is_err());
        assert!(compare(&a, &b, false, &AtomicBool::new(true)).is_err());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn batch4381_inventory_native_probe_matches_handles_and_rejects_junction() {
        let root = fixture();
        let tree = root.join("tree");
        let outside = root.join("outside");
        fs::create_dir(&tree).unwrap();
        fs::create_dir(&outside).unwrap();
        let a = tree.join("native-\u{D55C}.txt");
        let link = tree.join("alias.txt");
        fs::write(&a, b"before").unwrap();
        fs::hard_link(&a, &link).unwrap();
        fs::write(&link, b"updated through hardlink").unwrap();
        let cancel = AtomicBool::new(false);
        let old = inventory_with_probe(&tree, &cancel, false).unwrap();
        assert_eq!(inventory(&tree, &cancel).unwrap(), old);
        assert_eq!(directory_size(&tree, &cancel).unwrap(), 2 * 24);
        fs::write(outside.join("protected.txt"), b"untouched").unwrap();
        let junction = tree.join("junction");
        let output = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(inventory(&tree, &cancel).is_err());
        assert!(inventory_with_probe(&tree, &cancel, false).is_err());
        assert!(directory_size(&tree, &cancel).is_err());
        fs::remove_dir(&junction).unwrap();
        assert_eq!(
            fs::read(outside.join("protected.txt")).unwrap(),
            b"untouched"
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn batch4382_compare_hint_bounds_buffers_without_trusting_size() {
        let root = fixture();
        let a = root.join("a");
        let b = root.join("b");
        let cancel = AtomicBool::new(false);
        let mut buffers = CompareBuffers::default();
        fs::write(&a, b"short").unwrap();
        fs::write(&b, b"short").unwrap();
        assert!(equal_bytes_with_hint(&a, &b, &cancel, &mut buffers, Some(5)).unwrap());
        assert_eq!((buffers.left.len(), buffers.right.len()), (4096, 4096));
        let mut payload = vec![0x45; 1024 * 1024 + 7];
        fs::write(&a, &payload).unwrap();
        fs::write(&b, &payload).unwrap();
        assert!(equal_bytes_with_hint(&a, &b, &cancel, &mut buffers, Some(1)).unwrap());
        payload[1024 * 1024] = 0x46;
        fs::write(&b, &payload).unwrap();
        assert!(!equal_bytes_with_hint(&a, &b, &cancel, &mut buffers, Some(1)).unwrap());
        assert!(
            !equal_bytes_with_hint(&a, &b, &cancel, &mut buffers, Some(payload.len() as u64))
                .unwrap()
        );
        assert_eq!(
            (buffers.left.len(), buffers.right.len()),
            (1024 * 1024, 1024 * 1024)
        );
        assert!(
            equal_bytes_with_hint(&a, &b, &AtomicBool::new(true), &mut buffers, Some(1)).is_err()
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[ignore = "explicit same-directory native metadata benchmark"]
    fn batch4383_native_inventory_benchmark() {
        let root = fixture();
        for i in 0..10000 {
            fs::write(root.join(format!("{i:06}.txt")), b"sample").unwrap();
        }
        let cancel = AtomicBool::new(false);
        let mut old = Vec::new();
        let mut new = Vec::new();
        for i in 0..6 {
            let timed = |native| {
                let start = std::time::Instant::now();
                let map = inventory_with_probe(&root, &cancel, native).unwrap();
                (start.elapsed().as_secs_f64() * 1000., map)
            };
            let (a, b) = if i % 2 == 0 {
                (timed(false), timed(true))
            } else {
                let b = timed(true);
                (timed(false), b)
            };
            assert_eq!(a.1, b.1);
            assert_eq!(a.1.len(), 10000);
            if i > 0 {
                old.push(a.0);
                new.push(b.0);
            }
        }
        eprintln!(
            "BATCH4383 native_probe_available={} handles_ms={old:?} native_ms={new:?}",
            crate::listing_cache::FolderPathProbe::new(&root).is_some()
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[ignore = "explicit owned wide-directory comparison benchmark"]
    fn batch4112_wide_inventory_benchmark() {
        let root = fixture();
        let a = root.join("left");
        let b = root.join("right");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        for i in 0..10000 {
            let name = format!("{i:06}.txt");
            if i % 13 != 0 {
                fs::write(a.join(&name), b"a").unwrap();
            }
            if i % 17 != 0 {
                fs::write(b.join(&name), b"a").unwrap();
            }
        }
        let cancel = AtomicBool::new(false);
        let mut old = Vec::new();
        let mut new = Vec::new();
        for i in 0..4 {
            let before = || {
                let t = std::time::Instant::now();
                let r = reference_compare(&a, &b, false, &cancel).unwrap();
                (t.elapsed().as_secs_f64() * 1000., r)
            };
            let after = || {
                let t = std::time::Instant::now();
                let r = compare(&a, &b, false, &cancel).unwrap();
                (t.elapsed().as_secs_f64() * 1000., r)
            };
            let (x, y) = if i % 2 == 0 {
                (before(), after())
            } else {
                let y = after();
                (before(), y)
            };
            assert_eq!(x.1, y.1);
            if i > 0 {
                old.push(x.0);
                new.push(y.0);
            }
        }
        eprintln!("BATCH4112 compare_wide old_ms={old:?} new_ms={new:?}");
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn reused_compare_buffers_preserve_boundary_eof_and_cancellation() {
        let root = fixture();
        let a = root.join("a");
        let b = root.join("b");
        let cancel = AtomicBool::new(false);
        let mut buffers = CompareBuffers::default();
        let mut payload = vec![0x6bu8; 2 * 1024 * 1024 + 7];
        fs::write(&a, &payload).unwrap();
        fs::write(&b, &payload).unwrap();
        assert!(equal_bytes_reusing(&a, &b, &cancel, &mut buffers).unwrap());
        let ptrs = (buffers.left.as_ptr(), buffers.right.as_ptr());
        payload[1024 * 1024] = 0x7a;
        fs::write(&b, &payload).unwrap();
        assert!(!equal_bytes_reusing(&a, &b, &cancel, &mut buffers).unwrap());
        fs::write(&a, []).unwrap();
        fs::write(&b, []).unwrap();
        assert!(equal_bytes_reusing(&a, &b, &cancel, &mut buffers).unwrap());
        fs::write(&b, [1]).unwrap();
        assert!(!equal_bytes_reusing(&a, &b, &cancel, &mut buffers).unwrap());
        fs::write(&a, [1, 2]).unwrap();
        assert!(!equal_bytes_reusing(&a, &b, &cancel, &mut buffers).unwrap());
        assert!(equal_bytes_reusing(&a, &b, &AtomicBool::new(true), &mut buffers).is_err());
        assert_eq!(ptrs, (buffers.left.as_ptr(), buffers.right.as_ptr()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "explicit Release benchmark with real files"]
    fn benchmark_reused_compare_buffers() {
        let root = fixture();
        let a = root.join("left");
        let b = root.join("right");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let pairs: Vec<_> = (0..1000)
            .map(|i| {
                let (l, r) = (a.join(format!("file{i}")), b.join(format!("file{i}")));
                fs::write(&l, format!("sample-{i}")).unwrap();
                fs::write(
                    &r,
                    format!("sample-{}", if i % 17 == 0 { i + 1 } else { i }),
                )
                .unwrap();
                (l, r)
            })
            .collect();
        let cancel = AtomicBool::new(false);
        let (mut old, mut new) = (Vec::new(), Vec::new());
        for i in 0..9 {
            let before = || {
                let t = std::time::Instant::now();
                let r: Vec<_> = pairs
                    .iter()
                    .map(|(a, b)| equal_bytes(a, b, &cancel).unwrap())
                    .collect();
                (t.elapsed().as_secs_f64() * 1000.0, r)
            };
            let after = || {
                let t = std::time::Instant::now();
                let mut buffers = CompareBuffers::default();
                let r: Vec<_> = pairs
                    .iter()
                    .map(|(a, b)| equal_bytes_reusing(a, b, &cancel, &mut buffers).unwrap())
                    .collect();
                (t.elapsed().as_secs_f64() * 1000.0, r)
            };
            let (a, b) = if i % 2 == 0 {
                (before(), after())
            } else {
                let b = after();
                (before(), b)
            };
            assert_eq!(a.1, b.1);
            assert_eq!(b.1.iter().filter(|v| !**v).count(), 59);
            if i > 0 {
                old.push(a.0);
                new.push(b.0);
            }
        }
        eprintln!("BATCH77 compare1000 old_ms={old:?} new_ms={new:?}");
        fs::remove_dir_all(root).unwrap();
    }
}
#[cfg(test)]
mod advanced_tests {
    use super::*;
    #[test]
    fn attribute_changes_follow_changeattributesandtime() {
        use std::os::windows::fs::MetadataExt;
        let p = super::tests::fixture();
        fs::create_dir_all(p.join("tree/sub")).unwrap();
        fs::write(p.join("tree/sub/a.txt"), b"a").unwrap();
        fs::write(p.join("b.txt"), b"b").unwrap();
        let when =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        let changes = AttributeChanges {
            read_only: Some(true),
            archive: Some(false),
            modified: Some(when),
            recursive: true,
            apply_to_folders: false,
            ..Default::default()
        };
        let errors = change_attributes_and_time(
            &[p.join("tree"), p.join("b.txt"), p.join("B.TXT")],
            &changes,
        );
        assert!(errors.is_empty(), "{errors:?}");
        let attributes = |path: &Path| fs::metadata(path).unwrap().file_attributes();
        assert_eq!(
            attributes(&p.join("tree/sub/a.txt")) & 0x21,
            0x1,
            "recursive: read-only on, archive off"
        );
        assert_eq!(attributes(&p.join("b.txt")) & 0x21, 0x1);
        assert_eq!(
            attributes(&p.join("tree")) & 0x1,
            0,
            "folders skipped when Apply to Folders is off"
        );
        assert_eq!(
            fs::metadata(p.join("b.txt")).unwrap().modified().unwrap(),
            when
        );
        let clear = AttributeChanges {
            read_only: Some(false),
            recursive: true,
            apply_to_folders: true,
            ..Default::default()
        };
        assert!(change_attributes_and_time(&[p.join("tree"), p.join("b.txt")], &clear).is_empty());
        assert_eq!(attributes(&p.join("tree/sub/a.txt")) & 0x1, 0);
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn batch3931_wsl_quick_budget_bounds_fanout_without_publishing_partial_counts() {
        use std::time::{Duration, Instant};
        let p = super::tests::fixture();
        for i in 0..8 {
            let d = p.join(format!("dir-{i}"));
            fs::create_dir(&d).unwrap();
            fs::write(d.join("data"), b"abcd").unwrap();
        }
        let cancel = AtomicBool::new(false);
        let mut limited = FolderScanBudget {
            remaining: 100,
            deadline: Instant::now() + Duration::from_secs(10),
            max_folders: Some(4),
        };
        let mut partial = FolderSizeSummary::default();
        assert!(
            scan_known_directory(&p, &cancel, &mut partial, false, Some(&mut limited)).is_none()
        );
        assert_eq!(partial.folders, 5);
        assert_eq!(partial.files, 0);
        let mut permitted = FolderScanBudget {
            remaining: 100,
            deadline: Instant::now() + Duration::from_secs(10),
            max_folders: Some(9),
        };
        let mut complete = FolderSizeSummary::default();
        assert!(
            scan_known_directory(&p, &cancel, &mut complete, false, Some(&mut permitted)).is_some()
        );
        assert_eq!(
            (complete.files, complete.folders, complete.total_bytes),
            (8, 9, 32)
        );
        let mut expired = FolderScanBudget {
            remaining: 100,
            deadline: Instant::now(),
            max_folders: None,
        };
        assert!(!expired.take());
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn folder_size_summary_counts_like_foldersizeservice() {
        let p = super::tests::fixture();
        fs::create_dir_all(p.join("a/b")).unwrap();
        fs::write(p.join("a/one.bin"), [0u8; 10]).unwrap();
        fs::write(p.join("a/b/two.bin"), [0u8; 5]).unwrap();
        fs::write(p.join("single.bin"), [0u8; 7]).unwrap();
        let cancel = AtomicBool::new(false);
        let summary = folder_size_summary(
            &[p.join("a"), p.join("single.bin"), p.join("missing")],
            &cancel,
        )
        .unwrap();
        assert_eq!(
            (summary.total_bytes, summary.files, summary.folders),
            (22, 3, 2),
            "the root folder counts"
        );
        assert_eq!(summary.errors.len(), 1, "a missing root is an error");
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(folder_size_summary(&[p.join("a")], &cancel).is_none());
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn advanced_search_filters_size_case_extensions_and_category() {
        let p = super::tests::fixture();
        fs::write(p.join("Report.TXT"), "HELLO \u{D55C}\u{AE00}").unwrap();
        fs::write(p.join("small.txt"), "x").unwrap();
        fs::write(p.join("image.png"), "HELLO").unwrap();
        let mut criteria = SearchCriteria {
            roots: vec![p.clone()],
            minimum_bytes: Some(4),
            extension_patterns: "txt".into(),
            content: "hello \u{D55C}\u{AE00}".into(),
            category: SearchCategory::Documents,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        assert_eq!(search_advanced(&criteria, &cancel).unwrap().len(), 1);
        criteria.match_case = true;
        assert!(search_advanced(&criteria, &cancel).unwrap().is_empty());
        criteria.minimum_bytes = Some(100);
        assert!(search_advanced(&criteria, &cancel).unwrap().is_empty());
        fs::remove_dir_all(p).unwrap();
    }
    #[test]
    fn text_merge_handles_mixed_bom_encoding_and_image_copy_rejects_device_paths() {
        let p = super::tests::fixture();
        fs::write(p.join("a"), b"\xef\xbb\xbfhello").unwrap();
        let mut b = vec![0xff, 0xfe];
        b.extend("\u{D55C}\u{AE00}".encode_utf16().flat_map(u16::to_le_bytes));
        fs::write(p.join("b"), b).unwrap();
        let cancel = AtomicBool::new(false);
        merge_text_files(
            &[p.join("a"), p.join("b")],
            &p.join("merged"),
            "utf-8",
            "\n",
            &cancel,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(p.join("merged")).unwrap(),
            "hello\n\u{D55C}\u{AE00}"
        );
        assert!(
            copy_image(
                Path::new("\\\\.\\PhysicalDrive0"),
                &p.join("image"),
                &cancel
            )
            .is_err()
        );
        copy_image(&p.join("merged"), &p.join("image"), &cancel).unwrap();
        assert_eq!(
            fs::read(p.join("image")).unwrap(),
            fs::read(p.join("merged")).unwrap()
        );
        fs::remove_dir_all(p).unwrap();
    }
}

#[cfg(test)]
mod optimized_search_tests {
    use super::*;
    #[test]
    fn indexed_categories_preserve_reference_for_every_extension() {
        let mut extensions: Vec<_> = SEARCH_GROUPS
            .iter()
            .flat_map(|(_, list)| list.split_whitespace())
            .map(str::to_owned)
            .collect();
        extensions.extend([
            "".into(),
            "unknown".into(),
            "\u{212a}ey".into(),
            "\u{0130}SO".into(),
        ]);
        extensions.extend(extensions.clone().into_iter().map(|e| e.to_uppercase()));
        for ext in extensions {
            for category in [
                SearchCategory::All,
                SearchCategory::Folders,
                SearchCategory::Other,
            ]
            .into_iter()
            .chain(SEARCH_GROUPS.iter().map(|(c, _)| *c))
            {
                for is_dir in [true, false] {
                    let path = PathBuf::from(if ext.is_empty() {
                        "item".into()
                    } else {
                        format!("item.{ext}")
                    });
                    let entry = Entry {
                        name: "item".into(),
                        path: path.into(),
                        is_dir,
                        size: 0,
                        modified: None,
                        hidden: false,
                        attributes: 0,
                        drive: false,
                    };
                    let lower = ext.to_lowercase();
                    let reference = match category {
                        SearchCategory::All => true,
                        SearchCategory::Folders => is_dir,
                        _ if is_dir => false,
                        SearchCategory::Other => !SEARCH_GROUPS
                            .iter()
                            .any(|(_, l)| l.split_whitespace().any(|e| e == lower)),
                        _ => SEARCH_GROUPS
                            .iter()
                            .find(|(c, _)| *c == category)
                            .unwrap()
                            .1
                            .split_whitespace()
                            .any(|e| e == lower),
                    };
                    assert_eq!(
                        category_matches(category, &entry),
                        reference,
                        "{ext} {category:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn folded_search_reuses_scratch_across_encodings_and_files() {
        let root = std::env::temp_dir().join(format!(
            "ndr-folded-search-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let cancel = AtomicBool::new(false);
        let mut search = FoldedContentSearch::new("AbCd\u{d55c}\u{ae00}");
        let value = "aBcD\u{d55c}\u{ae00}";
        let path = root.join("text");
        let (legacy, _, errors) = encoding_rs::EUC_KR.encode(value);
        assert!(!errors);
        // EUC-KR must expose invalid UTF-8 in the initial sample so the
        // original encoding detection selects it.
        let mut korean = legacy.into_owned();
        korean.extend_from_slice(b"tail");
        let mut utf8 = vec![b'x'; 65534];
        utf8.extend_from_slice(value.as_bytes());
        let mut utf16le = vec![0xff, 0xfe];
        utf16le.extend("x".repeat(32766).encode_utf16().flat_map(u16::to_le_bytes));
        utf16le.extend(value.encode_utf16().flat_map(u16::to_le_bytes));
        let mut utf16be = vec![0xfe, 0xff];
        utf16be.extend(value.encode_utf16().flat_map(u16::to_be_bytes));
        for bytes in [utf8, utf16le, utf16be, korean] {
            fs::write(&path, bytes).unwrap();
            assert!(search.contains(&path, &cancel).unwrap());
            let buffer = search.scratch.buffer.as_ptr();
            let capacity = search.scratch.buffer.capacity();
            for unrelated in ["aBcD", "\u{d55c}\u{ae00}", "", "unrelated"] {
                fs::write(&path, unrelated).unwrap();
                assert!(!search.contains(&path, &cancel).unwrap());
                assert_eq!(search.scratch.buffer.as_ptr(), buffer);
                assert_eq!(search.scratch.buffer.capacity(), capacity);
            }
        }
        let mut sigma = FoldedContentSearch::new("\u{03bf}\u{03c2}");
        fs::write(&path, "\u{039f}\u{03a3}").unwrap();
        assert!(sigma.contains(&path, &cancel).unwrap());
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(search.contains(&path, &cancel).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn encoded_search_reuses_matchers_without_losing_boundary_or_unicode_matches() {
        let root = std::env::temp_dir().join(format!(
            "ndr-search-reuse-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let text = "\u{d55c}\u{ae00}Search-needle";
        let mut search = ByteContentSearch::new(text);
        let cancel = AtomicBool::new(false);
        let (legacy, _, errors) = encoding_rs::EUC_KR.encode(text);
        assert!(!errors);
        for (i, needle) in [
            text.as_bytes().to_vec(),
            text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
            legacy.into_owned(),
        ]
        .into_iter()
        .enumerate()
        {
            let path = root.join(format!("encoded-{i}.txt"));
            let mut bytes = vec![b'x'; 65535];
            bytes.extend_from_slice(&needle);
            bytes.extend_from_slice(b"tail");
            fs::write(&path, bytes).unwrap();
            assert!(search.contains(&path, &cancel).unwrap(), "encoding {i}");
            fs::write(&path, b"unrelated text").unwrap();
            assert!(
                !search.contains(&path, &cancel).unwrap(),
                "carry from earlier file must not leak"
            );
            fs::write(&path, needle).unwrap();
        }
        let criteria = SearchCriteria {
            roots: vec![root.clone()],
            name_patterns: "encoded-?.txt".into(),
            content: text.into(),
            match_case: true,
            ..Default::default()
        };
        assert_eq!(search_advanced(&criteria, &cancel).unwrap().len(), 4);
        assert!(
            search_advanced_with_progress(&criteria, &cancel, &mut |_, _, path| {
                if path.as_os_str().is_empty() {
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            })
            .is_err(),
            "cancellation at the final progress publication must win"
        );
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(search_advanced(&criteria, &cancel).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
