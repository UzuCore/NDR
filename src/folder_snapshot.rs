//! Bounded persistent F10 coverage. A cached child list is never proof that
//! an unvisited descendant was scanned. All filesystem work runs on workers.
use crate::{
    folder_index, folder_journal,
    folder_tree::{self, ScanOptions, Tree},
};
use serde::{Deserialize, Serialize};
use std::os::windows::fs::MetadataExt;
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

// Logical coverage schema remains v3. The v4 wire envelope is binary;
// legacy JSON is accepted through the same structural and identity gates.
mod binary;
mod chunks;
mod coverage;
mod projection;
mod proofs;
pub use coverage::CoverageSet;
pub use proofs::Proofs;
const VERSION: u32 = 3;
// Separate coverage capacity from expensive native identity proofs.
const MAX_BYTES: usize = 128 * 1024 * 1024;
const MAX_NODES: usize = 500_000;
const MAX_PARENTS: usize = 200_000; // proof/journal budget, not tree coverage
const MAX_COVERED_PARENTS: usize = MAX_NODES;
const MAX_STAMP_BYTES: usize = 8 * 1024 * 1024;
const MAX_PROOF_BYTES: usize = 96 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct MetadataStamp {
    identity: folder_journal::Identity,
    modified: u64,
    attributes: u32,
}
impl MetadataStamp {
    fn read(path: &Path) -> Option<Self> {
        fast_directory_stamp(path).or_else(|| Self::read_fallback(path))
    }
    fn read_with_buffer(path: &Path, wide: &mut Vec<u16>) -> Option<Self> {
        fast_directory_stamp_with_buffer(path, wide).or_else(|| Self::read_fallback(path))
    }
    fn read_fallback(path: &Path) -> Option<Self> {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, GetFileInformationByHandle,
        };
        let meta = crate::fsops::plain_metadata(path).ok()??;
        if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
            return None;
        }
        // One current read-only handle proves list access and supplies all
        // stamp fields. No second identity handle or read_dir access probe.
        let file = fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
            || info.dwFileAttributes & 0x10 == 0
            || info.dwFileAttributes & 0x400 != 0
        {
            return None;
        }
        let identity = (
            info.dwVolumeSerialNumber,
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
                | u64::from(info.ftCreationTime.dwLowDateTime),
        );
        let modified = (u64::from(info.ftLastWriteTime.dwHighDateTime) << 32)
            | u64::from(info.ftLastWriteTime.dwLowDateTime);
        Some(Self {
            identity,
            modified,
            attributes: info.dwFileAttributes,
        })
    }
}

/// A current physical-directory and list-access proof shared with the small
/// interactive index. Nothing from this observation is cached by this helper.
pub(crate) fn current_directory_identity(path: &Path) -> Option<(u32, u64, u64, u64)> {
    let stamp = MetadataStamp::read(path)?;
    Some((
        stamp.identity.0,
        stamp.identity.1,
        stamp.identity.2,
        stamp.modified,
    ))
}

// Localized optional fast path. OBJ_DONT_REPARSE checks the entire pathname
// during each query; no previously checked ancestor is trusted or cached.
// The fallback above preserves support for older Windows/filesystem providers.
// Microsoft SDK ABI/contracts:
// https://learn.microsoft.com/windows/win32/api/ntdef/ns-ntdef-_object_attributes
// https://learn.microsoft.com/windows-hardware/drivers/ddi/ntifs/nf-ntifs-ntqueryinformationbyname
// https://learn.microsoft.com/windows-hardware/drivers/ddi/ntifs/ns-ntifs-_file_stat_information
// https://learn.microsoft.com/windows-hardware/drivers/ddi/ntifs/ns-ntifs-file_stat_basic_information
#[repr(C)]
struct NtName {
    length: u16,
    maximum: u16,
    buffer: *mut u16,
}
#[repr(C)]
struct NtAttributes {
    length: u32,
    root: *mut std::ffi::c_void,
    name: *const NtName,
    attributes: u32,
    security: *mut std::ffi::c_void,
    qos: *mut std::ffi::c_void,
}
#[repr(C)]
#[derive(Default)]
struct NtStatus {
    status: usize,
    information: usize,
}
#[repr(C)]
#[derive(Default)]
struct NtFileStat {
    id: i64,
    created: i64,
    accessed: i64,
    written: i64,
    changed: i64,
    allocation: i64,
    size: i64,
    attributes: u32,
    tag: u32,
    links: u32,
    effective_access: u32,
}
#[repr(C)]
#[derive(Default)]
struct NtFileBasic {
    id: i64,
    created: i64,
    accessed: i64,
    written: i64,
    changed: i64,
    allocation: i64,
    size: i64,
    attributes: u32,
    tag: u32,
    links: u32,
    device: u32,
    device_flags: u32,
    reserved: u32,
    serial: i64,
    id128: [u8; 16],
}
const _: () = {
    assert!(std::mem::size_of::<NtFileStat>() == 72);
    assert!(std::mem::offset_of!(NtFileStat, effective_access) == 68);
    assert!(std::mem::size_of::<NtFileBasic>() == 104);
    assert!(std::mem::offset_of!(NtFileBasic, serial) == 80);
    assert!(std::mem::offset_of!(NtFileBasic, id128) == 88);
    assert!(std::mem::size_of::<NtName>() == 2 * std::mem::size_of::<usize>());
    assert!(std::mem::offset_of!(NtName, buffer) == std::mem::size_of::<usize>());
    assert!(std::mem::size_of::<NtAttributes>() == 6 * std::mem::size_of::<usize>());
    assert!(std::mem::offset_of!(NtAttributes, attributes) == 3 * std::mem::size_of::<usize>());
    assert!(std::mem::size_of::<NtStatus>() == 2 * std::mem::size_of::<usize>());
};
type NtQueryByName = unsafe extern "system" fn(
    *const NtAttributes,
    *mut NtStatus,
    *mut std::ffi::c_void,
    u32,
    i32,
) -> i32;
fn nt_query_by_name() -> Option<NtQueryByName> {
    use windows::{
        Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
        core::{s, w},
    };
    static API: std::sync::OnceLock<Option<NtQueryByName>> = std::sync::OnceLock::new();
    *API.get_or_init(|| unsafe {
        let module = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let function = GetProcAddress(module, s!("NtQueryInformationByName"))?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            NtQueryByName,
        >(function))
    })
}
#[cfg(test)]
fn nt_directory_name(path: &Path) -> Option<Vec<u16>> {
    let mut wide = Vec::new();
    nt_directory_name_into(path, &mut wide)?;
    Some(wide)
}
fn nt_directory_name_into(path: &Path, wide: &mut Vec<u16>) -> Option<()> {
    wide.clear();
    use std::{
        os::windows::ffi::OsStrExt,
        path::{Component, Prefix},
    };
    if !path.is_absolute() {
        return None;
    }
    let mut components = path.components();
    let Component::Prefix(prefix) = components.next()? else {
        return None;
    };
    let (drive, verbatim) = match prefix.kind() {
        Prefix::Disk(d) => (d, false),
        Prefix::VerbatimDisk(d) => (d, true),
        _ => return None,
    };
    if components.next() != Some(Component::RootDir) {
        return None;
    }
    wide.extend_from_slice(&[92, 63, 63, 92, u16::from(drive), 58, 92]);
    let mut first = true;
    for component in components {
        let Component::Normal(name) = component else {
            return None;
        };
        // Do not reinterpret Win32 normalization or device/stream names.
        let text = name.to_string_lossy();
        if !verbatim {
            let base = text
                .split('.')
                .next()
                .unwrap_or_default()
                .trim_end_matches(' ');
            let device = crate::names::is_reserved_device_name(&text)
                || ["CLOCK$", "CONIN$", "CONOUT$"]
                    .iter()
                    .any(|s| base.eq_ignore_ascii_case(s));
            if text.ends_with(['.', ' ']) || device {
                return None;
            }
        }
        if !first {
            wide.push(92);
        }
        first = false;
        for unit in name.encode_wide() {
            if matches!(unit, 0 | 47 | 58 | 92) {
                return None;
            }
            wide.push(unit);
        }
    }
    if wide.len() > 32766 {
        return None;
    }
    wide.push(0);
    Some(())
}
fn fast_directory_stamp(path: &Path) -> Option<MetadataStamp> {
    fast_directory_stamp_with_buffer(path, &mut Vec::new())
}
fn fast_directory_stamp_with_buffer(path: &Path, wide: &mut Vec<u16>) -> Option<MetadataStamp> {
    let query = nt_query_by_name()?;
    nt_directory_name_into(path, wide)?;
    let name = NtName {
        length: ((wide.len() - 1) * 2) as u16,
        maximum: (wide.len() * 2) as u16,
        buffer: wide.as_mut_ptr(),
    };
    let attributes = NtAttributes {
        length: std::mem::size_of::<NtAttributes>() as u32,
        root: std::ptr::null_mut(),
        name: &name,
        attributes: 0x40 | 0x1000,
        security: std::ptr::null_mut(),
        qos: std::ptr::null_mut(),
    };
    let mut status = NtStatus::default();
    let mut stat = NtFileStat::default();
    let mut basic = NtFileBasic::default();
    // 68 supplies current effective LIST_DIRECTORY and READ_ATTRIBUTES access;
    // 77 supplies the actual volume serial. Require both observations to agree.
    // Any unsupported export/class/provider, failure, or disagreement falls
    // back to the original physical chain check plus a current access handle.
    if unsafe {
        query(
            &attributes,
            &mut status,
            (&mut stat as *mut NtFileStat).cast(),
            std::mem::size_of::<NtFileStat>() as u32,
            68,
        )
    } != 0
        || stat.attributes & 0x10 == 0
        || stat.attributes & 0x400 != 0
        || stat.tag != 0
        || stat.effective_access & 0x81 != 0x81
    {
        return None;
    }
    if unsafe {
        query(
            &attributes,
            &mut status,
            (&mut basic as *mut NtFileBasic).cast(),
            std::mem::size_of::<NtFileBasic>() as u32,
            77,
        )
    } != 0
        || stat.id == 0
        || stat.id != basic.id
        || stat.created != basic.created
        || stat.written != basic.written
        || stat.attributes != basic.attributes
        || basic.tag != 0
    {
        return None;
    }
    Some(MetadataStamp {
        identity: (basic.serial as u32, basic.id as u64, basic.created as u64),
        modified: basic.written as u64,
        attributes: basic.attributes,
    })
}
fn branch_stamp(path: &Path, local: bool) -> Option<Option<MetadataStamp>> {
    if local && let Some(stamp) = MetadataStamp::read(path) {
        return Some(Some(stamp));
    }
    // UNC/WSL cannot retain this native identity proof. Keep both physical
    // guards without spending two additional native-ID opens per branch.
    let meta = crate::fsops::plain_metadata(path).ok()??;
    (meta.is_dir() && meta.file_attributes() & 0x400 == 0).then_some(None)
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Stamp {
    parent: MetadataStamp,
    // Include hidden/reparse directories too: an attribute change on a
    // previously hidden child need not change its parent's last-write time.
    #[serde(with = "shared_children")]
    children: Arc<Vec<(String, u32)>>,
}
// Proofs are immutable after publication. Cloning a State now shares child
// names/attributes instead of allocating a second copy on the GUI thread.
// Preserve the original JSON representation without new serde features.
mod shared_children {
    use super::*;
    pub(super) fn owned(children: Vec<(String, u32)>) -> Arc<Vec<(String, u32)>> {
        static EMPTY: std::sync::OnceLock<Arc<Vec<(String, u32)>>> = std::sync::OnceLock::new();
        if children.is_empty() && children.capacity() == 0 {
            EMPTY.get_or_init(|| Arc::new(Vec::new())).clone()
        } else {
            Arc::new(children)
        }
    }
    pub(super) fn serialize<S: serde::Serializer>(
        children: &Arc<Vec<(String, u32)>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        children.as_ref().serialize(serializer)
    }
    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Arc<Vec<(String, u32)>>, D::Error> {
        Vec::deserialize(deserializer).map(owned)
    }
}
type CurrentStamps<'a> = HashMap<&'a Path, Option<MetadataStamp>>;
impl Stamp {
    fn unchanged(
        &self,
        path: &Path,
        cancel: &AtomicBool,
        journal_proven: bool,
        metadata_checks: &mut usize,
        observed: Option<&CurrentStamps<'_>>,
    ) -> bool {
        if !crate::listing_cache::supported_local_path(path) {
            return false;
        }
        self.unchanged_local(path, cancel, journal_proven, metadata_checks, observed)
    }
    fn unchanged_local(
        &self,
        path: &Path,
        cancel: &AtomicBool,
        journal_proven: bool,
        metadata_checks: &mut usize,
        observed: Option<&CurrentStamps<'_>>,
    ) -> bool {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let parent_matches = if let Some(stamp) = observed.and_then(|all| all.get(path)) {
            stamp.as_ref() == Some(&self.parent)
        } else {
            *metadata_checks = metadata_checks.saturating_add(1);
            MetadataStamp::read(path).as_ref() == Some(&self.parent)
        };
        if !parent_matches {
            return false;
        }
        if journal_proven || self.children.is_empty() {
            return true;
        }
        let mut child = path.to_path_buf();
        for (name, attributes) in self.children.iter() {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            child.push(name);
            if let Some(Some(stamp)) = observed.and_then(|all| all.get(child.as_path())) {
                // This child is itself a covered parent and was freshly
                // checked for list access, identity and every path component
                // in this reconciliation. Reuse that same attribute result.
                if stamp.attributes != *attributes {
                    return false;
                }
                child.pop();
                continue;
            }
            *metadata_checks = metadata_checks.saturating_add(1);
            let Ok(meta) = fs::symlink_metadata(&child) else {
                return false;
            };
            if !meta.is_dir() || meta.file_attributes() != *attributes {
                return false;
            }
            child.pop();
        }
        true
    }
}

#[derive(Default, Debug)]
pub struct State {
    pub cursor: Option<folder_journal::Cursor>,
    pub stamps: Proofs,
    root_identity: Option<folder_journal::Identity>,
    stamp_bytes: usize,
    pub stats: Revalidation,
}
#[derive(Clone, Copy, Default, Debug)]
pub struct Revalidation {
    pub checked: usize,
    pub enumerated: usize,
    pub changed: usize,
    pub journal: bool,
    /// Direct branch observations that could not be verified.
    pub unreadable: usize,
    /// Cached parent/child metadata observations, not a Win32 syscall count.
    pub metadata_checks: usize,
}
fn stamp_bytes(path: &Path, stamp: &Stamp) -> usize {
    path.as_os_str()
        .len()
        .saturating_mul(2)
        .saturating_add(128)
        .saturating_add(
            stamp
                .children
                .capacity()
                .saturating_mul(std::mem::size_of::<(String, u32)>()),
        )
        .saturating_add(
            stamp
                .children
                .iter()
                .map(|(name, _)| name.capacity())
                .sum::<usize>(),
        )
}
impl Clone for State {
    fn clone(&self) -> Self {
        Self {
            cursor: self.cursor.clone(),
            stamps: self.stamps.clone(),
            root_identity: self.root_identity,
            // The same conservative per-snapshot proof budget. Keys use
            // byte lengths and shared payload capacities are unchanged.
            stamp_bytes: self.stamp_bytes,
            stats: self.stats,
        }
    }
}
// The WSL redirector may synthesize a different creation timestamp for
// the same directory on each open (volume serial zero). Retain the nonzero
// file index as the root guard. WSL still requires fresh physical-path
// and membership checks for every visited branch, not cached local stamps.
fn root_identity(root: &Path) -> Option<folder_journal::Identity> {
    let (volume, index, created) = crate::native::folder_size_identity(root)?;
    if volume == 0 && crate::wsl_path::is_wsl(root) {
        return (index != 0).then_some((volume, index, 0));
    }
    Some((volume, index, created))
}

impl State {
    /// Reject a different (or no longer identifiable) root before reusing
    /// an older in-process tree. Short-lived provider snapshots without an
    /// identity still use the existing volume/branch verification path.
    pub fn matches_root(&self, root: &Path, require_identity: bool) -> bool {
        self.root_identity
            .map_or(!require_identity, |id| root_identity(root) == Some(id))
    }
    pub fn begin(root: &Path, cancel: &AtomicBool) -> Self {
        // Capture BEFORE the first read. Changes during enumeration must
        // remain covered by the saved cursor, even if a save is delayed.
        let root_identity = root_identity(root);
        Self {
            cursor: folder_journal::snapshot(root, cancel).ok(),
            root_identity,
            ..Default::default()
        }
    }
    /// True only if the persisted proof changed. Clean polling must not
    /// detach a shared shard or schedule another full cache encoding.
    pub fn record(
        &mut self,
        path: impl AsRef<Path> + Into<Arc<Path>>,
        stamp: Option<Stamp>,
    ) -> bool {
        let entry = self.stamps.entry(path.as_ref());
        let old = entry.map(|(_, stamp)| stamp);
        if old == stamp.as_ref()
            && old
                .zip(stamp.as_ref())
                .is_none_or(|(a, b)| stamp_bytes(path.as_ref(), a) == stamp_bytes(path.as_ref(), b))
        {
            return false;
        }
        let had = old.is_some();
        // A changed observation of the very same stored path can update
        // its value without replacing the key. Preserve the old remove-
        // and-insert behavior for spelling changes or rejected proofs.
        if let (Some((key, old)), Some(next)) = (entry, stamp.as_ref()) {
            if key.as_os_str() == path.as_ref().as_os_str() {
                let before = stamp_bytes(key, old);
                let after = stamp_bytes(key, next);
                let total = self
                    .stamp_bytes
                    .saturating_sub(before)
                    .saturating_add(after);
                if self.stamps.len() <= MAX_PARENTS
                    && after <= MAX_STAMP_BYTES
                    && total <= MAX_PROOF_BYTES
                {
                    let key = key.clone();
                    self.stamps.insert(key, stamp.unwrap());
                    self.stamp_bytes = total;
                    return true;
                }
            }
        }
        self.forget(path.as_ref());
        let retained = stamp.is_some_and(|stamp| self.record_new(path, stamp));
        had || retained
    }
    // The disk loader has already rejected duplicate proof keys. Reuse
    // the same retention budget without looking up and removing a key
    // that cannot be present.
    fn record_new(&mut self, path: impl Into<Arc<Path>>, stamp: Stamp) -> bool {
        let path = path.into();
        let bytes = stamp_bytes(&path, &stamp);
        self.record_new_with_cost(path, stamp, bytes, 0)
    }
    fn record_new_with_cost(
        &mut self,
        path: impl Into<Arc<Path>>,
        stamp: Stamp,
        bytes: usize,
        initial_capacity: usize,
    ) -> bool {
        // Missing proof forces revalidation on restart. Never retain an
        // older proof for a fresh observation that exceeded the budget.
        if self.stamps.len() < MAX_PARENTS
            && bytes <= MAX_STAMP_BYTES
            && self.stamp_bytes.saturating_add(bytes) <= MAX_PROOF_BYTES
        {
            self.stamp_bytes += bytes;
            self.stamps
                .insert_with_capacity(path, stamp, initial_capacity);
            true
        } else {
            false
        }
    }
    fn forget(&mut self, path: &Path) {
        if let Some((path, stamp)) = self.stamps.remove_entry(path) {
            self.stamp_bytes = self.stamp_bytes.saturating_sub(stamp_bytes(&path, &stamp));
        }
    }
    pub fn estimated_bytes(&self) -> usize {
        self.stamp_bytes
    }
}

/// A single shared raw directory observation supplies both the filtered
/// F10 names and the restart proof. Failed/cancelled reads publish neither.
pub fn read_branch(
    path: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    fresh: bool,
) -> Option<(Vec<String>, Option<Stamp>)> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    // Native IDs can be absent on UNC, but physical-directory safety cannot
    // be optional. A failed identity must not authorize following a reparse.
    let local = crate::listing_cache::supported_local_path(path);
    let before = branch_stamp(path, local)?;
    let raw = if fresh {
        folder_index::read_fresh_uncached(path, cancel)
    } else {
        folder_index::shared().read(path, cancel, false)
    }
    .ok()?;
    let names = folder_tree::names_from_directories(path, options, &raw)?;
    let after = branch_stamp(path, local)?;
    let proof_bytes = raw.iter().fold(
        path.as_os_str().len().saturating_mul(2).saturating_add(128),
        |bytes, d| {
            bytes
                .saturating_add(d.name.len())
                .saturating_add(std::mem::size_of::<(String, u32)>())
        },
    );
    let stamp = if proof_bytes <= MAX_STAMP_BYTES && local && before.is_some() && before == after {
        let children = raw
            .iter()
            .map(|d| Some((d.name.to_str()?.to_owned(), d.attributes)))
            .collect::<Option<Vec<_>>>();
        children.map(|children| Stamp {
            parent: before.unwrap(),
            children: shared_children::owned(children),
        })
    } else {
        None
    };
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    Some((names, stamp))
}

pub fn preview(
    root: &Path,
    target: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    state: &mut State,
) -> Option<(Tree, CoverageSet)> {
    folder_tree::preview_with_reader(root, target, options, cancel, |path| {
        let (names, stamp) = read_branch(path, options, cancel, false)?;
        state.record(path.to_owned(), stamp);
        Some(names)
    })
    .map(|(tree, known)| (tree, known.into_iter().collect()))
}

/// A root/provenance reset must not reuse a previous membership cache.
pub fn preview_fresh(
    root: &Path,
    target: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    state: &mut State,
    progress: &mut dyn FnMut(&Path),
) -> Option<(Tree, CoverageSet)> {
    let result = folder_tree::preview_with_reader(root, target, options, cancel, |path| {
        progress(path);
        let (names, stamp) = read_branch(path, options, cancel, true)?;
        state.record(path.to_owned(), stamp);
        Some(names)
    })?;
    if cancel.load(Ordering::Relaxed)
        || crate::fsops::ensure_plain_path(root).is_err()
        || state.root_identity.is_some() && root_identity(root) != state.root_identity
    {
        return None;
    }
    Some((result.0, result.1.into_iter().collect()))
}

#[derive(Serialize, Deserialize)]
struct Disk {
    version: u32,
    root: PathBuf,
    serial: Option<u32>,
    show_hidden: bool,
    excluded: Vec<String>,
    max_level: Option<usize>,
    root_identity: Option<folder_journal::Identity>,
    cursor: Option<folder_journal::Cursor>,
    lines: Vec<folder_tree::Line>,
    known: Vec<usize>,
    complete: bool,
    stamps: Vec<(PathBuf, Stamp)>,
    // Reject privileged snapshots written by retired experimental builds.
    // The marker remains solely for backward-compatible cache admission.
    #[serde(default, rename = "mft")]
    legacy_privileged_index: bool,
}
// Full coverage is an ordinal range, not an allocated Vec of every
// ID. The writer still emits the identical sequence of u32 records.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SaveKnown {
    All(usize),
    Sparse(Arc<Vec<u32>>),
}
impl SaveKnown {
    fn len(&self) -> usize {
        match self {
            Self::All(n) => *n,
            Self::Sparse(ids) => ids.len(),
        }
    }
}
// Borrow the large immutable strings and proofs while writing instead
// of cloning them into a second snapshot.
struct DiskView<'a> {
    version: u32,
    root: &'a Path,
    serial: Option<u32>,
    show_hidden: bool,
    excluded: Vec<String>,
    max_level: Option<usize>,
    root_identity: Option<folder_journal::Identity>,
    cursor: Option<&'a folder_journal::Cursor>,
    #[cfg(test)]
    lines: Vec<(bool, usize, &'a str)>,
    known: SaveKnown,
    complete: bool,
    stamps: Vec<(usize, &'a Stamp)>,
    legacy_privileged_index: bool,
}
struct LimitedWrite<W> {
    inner: W,
    remaining: usize,
}
impl<W: std::io::Write> std::io::Write for LimitedWrite<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.remaining {
            return Err(std::io::Error::other("folder coverage byte limit"));
        }
        let written = self.inner.write(buf)?;
        self.remaining -= written;
        Ok(written)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}
#[cfg(test)]
fn write_json_disk(
    writer: impl std::io::Write,
    data: &impl Serialize,
    limit: usize,
) -> std::io::Result<()> {
    use std::io::Write;
    let mut writer = LimitedWrite {
        inner: std::io::BufWriter::with_capacity(64 * 1024, writer),
        remaining: limit,
    };
    serde_json::to_writer(&mut writer, data).map_err(std::io::Error::other)?;
    writer.flush()
}
fn rules(options: &ScanOptions) -> Vec<String> {
    let mut result: Vec<_> = options
        .excluded
        .iter()
        .map(|s| s.trim_end_matches('\\').to_lowercase())
        .collect();
    result.sort_unstable();
    result.dedup();
    result
}
fn binary_file(legacy: &Path) -> PathBuf {
    legacy.with_extension("coverage-v4")
}
fn segmented_file(legacy: &Path) -> PathBuf {
    legacy.with_extension("coverage-v5")
}
// Preserve the active generation even when it is corrupt or inaccessible.
// Only an absent v5 manifest permits the v4/v3 compatibility path.
pub fn file(legacy: &Path) -> PathBuf {
    let current = segmented_file(legacy);
    match fs::symlink_metadata(&current) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => binary_file(legacy),
        _ => current,
    }
}
fn legacy_json_file(legacy: &Path) -> PathBuf {
    legacy.with_extension("coverage-v3")
}
fn readable_file(legacy: &Path) -> PathBuf {
    let current = file(legacy);
    // Fall back only when the new generation is absent, never on a
    // corrupted/inaccessible v4 file or a reparse point at its name.
    match fs::symlink_metadata(&current) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => legacy_json_file(legacy),
        _ => current,
    }
}
pub fn uses_segmented(legacy: &Path) -> bool {
    chunks::is_manifest(&file(legacy))
}
pub fn has_file(legacy: &Path) -> bool {
    readable_file(legacy).is_file()
}
pub fn has_snapshot(legacy: &Path) -> bool {
    !matches!(fs::symlink_metadata(readable_file(legacy)), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

#[derive(Default)]
pub struct SaveEncoder {
    pages: binary::PageWireCache,
    children: binary::ProofWireCache,
    mapping: Option<SaveMapping>,
    coverage: Option<CachedKnown>,
    #[cfg(test)]
    disable_mapping: bool,
}

/// Bounded cache of exact preorder ordinals and immutable proof key
/// locators. It owns no stamps, path strings, or old tree pages.
const MAX_SAVE_MAPPING_BYTES: usize = 4 * 1024 * 1024;
struct MappedProof {
    ordinal: u32,
    item: u32,
    key: proofs::Locator,
}
struct SaveMapping {
    membership: folder_tree::MembershipVersion,
    keys: std::sync::Weak<()>,
    line_count: usize,
    rows: Vec<MappedProof>,
}
struct SaveRecords<'a> {
    line_count: usize,
    known: SaveKnown,
    stamps: Vec<(usize, &'a Stamp)>,
}
// Coverage and proof keys change independently. Keep the exact ordinal
// selection in its own bounded cache, not tied to proof key identity.
const MAX_KNOWN_CACHE: usize = 2 * 1024 * 1024;
struct CachedKnown {
    membership: folder_tree::MembershipVersion,
    partial: Option<coverage::CoverageVersion>,
    max_level: Option<usize>,
    known: SaveKnown,
}
impl CachedKnown {
    fn matches(&self, tree: &Tree, partial: Option<&CoverageSet>, options: &ScanOptions) -> bool {
        self.membership.matches(tree)
            && match (&self.partial, partial) {
                (Some(version), Some(set)) => version.matches(set),
                (None, None) => self.max_level == options.max_level,
                _ => false,
            }
    }
    fn new(
        tree: &Tree,
        partial: Option<&CoverageSet>,
        options: &ScanOptions,
        known: &SaveKnown,
    ) -> Option<Self> {
        let SaveKnown::Sparse(ids) = known else {
            return None;
        };
        if tree.items.len() < chunks::MIN_TREE_NODES
            || ids.capacity() > MAX_KNOWN_CACHE / std::mem::size_of::<u32>()
        {
            return None;
        }
        Some(Self {
            membership: tree.membership_version(),
            partial: partial.map(CoverageSet::version),
            max_level: options.max_level,
            known: known.clone(),
        })
    }
}
fn save_covered(
    tree: &Tree,
    id: usize,
    partial: Option<&CoverageSet>,
    options: &ScanOptions,
) -> bool {
    partial.map_or_else(
        || {
            options
                .max_level
                .is_none_or(|d| d == 0 || tree.items[id].level < d)
        },
        |set| set.contains(&id),
    )
}
impl SaveMapping {
    #[cfg(test)]
    fn reuse<'a>(
        &self,
        tree: &Tree,
        partial: Option<&CoverageSet>,
        state: &'a State,
        options: &ScanOptions,
    ) -> Option<SaveRecords<'a>> {
        self.reuse_with_known(tree, partial, state, options, None)
    }
    fn reuse_with_known<'a>(
        &self,
        tree: &Tree,
        partial: Option<&CoverageSet>,
        state: &'a State,
        options: &ScanOptions,
        cached_known: Option<&SaveKnown>,
    ) -> Option<SaveRecords<'a>> {
        self.reuse_with_known_using::<true>(tree, partial, state, options, cached_known)
    }
    fn reuse_with_known_using<'a, const ORDINAL: bool>(
        &self,
        tree: &Tree,
        partial: Option<&CoverageSet>,
        state: &'a State,
        options: &ScanOptions,
        cached_known: Option<&SaveKnown>,
    ) -> Option<SaveRecords<'a>> {
        if !self.membership.matches(tree) || !state.stamps.matches_keys(&self.keys) {
            return None;
        }
        let known = if let Some(known) = cached_known {
            known.clone()
        } else if partial.is_none() && options.max_level.is_none_or(|d| d == 0) {
            SaveKnown::All(self.line_count)
        } else {
            let mut known = Vec::new();
            let mut at = tree.root;
            let mut ordinal = 0;
            while let Some(id) = at {
                if save_covered(tree, id, partial, options) {
                    known.push(ordinal as u32);
                }
                ordinal += 1;
                at = tree.next_any(id);
            }
            if ordinal != self.line_count {
                return None;
            }
            SaveKnown::Sparse(Arc::new(known))
        };
        let mut stamps = Vec::with_capacity(self.rows.len().min(known.len()));
        // Both the exact coverage ordinals and the mapped proof rows
        // are in current preorder. Consume that already validated
        // coverage once instead of probing a tree page/coverage set
        // again for each proof. A coverage change builds new ordinals
        // above; key membership and current stamp lookup remain exact.
        let mut sparse = match &known {
            SaveKnown::Sparse(ids) => ids.as_slice(),
            SaveKnown::All(_) => &[],
        };
        for row in &self.rows {
            let covered = if !ORDINAL {
                save_covered(tree, row.item as usize, partial, options)
            } else if matches!(known, SaveKnown::All(_)) {
                true
            } else {
                while sparse.first().is_some_and(|&id| id < row.ordinal) {
                    sparse = &sparse[1..];
                }
                sparse.first() == Some(&row.ordinal)
            };
            if covered {
                // Always retrieve the CURRENT stamp, even if its key is
                // unchanged. A missing locator abandons the optimization.
                stamps.push((row.ordinal as usize, state.stamps.located(row.key)?));
            }
        }
        Some(SaveRecords {
            line_count: self.line_count,
            known,
            stamps,
        })
    }
}
#[cfg(test)]
fn collect_save_records<'a>(
    tree: &Tree,
    partial: Option<&CoverageSet>,
    state: &'a State,
    options: &ScanOptions,
    cache: Option<&mut Option<SaveMapping>>,
) -> SaveRecords<'a> {
    collect_save_records_with_known(tree, partial, state, options, cache, None)
}
fn collect_save_records_with_known<'a>(
    tree: &Tree,
    partial: Option<&CoverageSet>,
    state: &'a State,
    options: &ScanOptions,
    mut cache: Option<&mut Option<SaveMapping>>,
    mut known_cache: Option<&mut Option<CachedKnown>>,
) -> SaveRecords<'a> {
    if let Some(slot) = known_cache.as_mut() {
        if slot
            .as_ref()
            .is_some_and(|known| !known.matches(tree, partial, options))
        {
            **slot = None;
        }
    }
    let cached_known = known_cache
        .as_ref()
        .and_then(|slot| slot.as_ref())
        .map(|known| known.known.clone());
    if let Some(result) = cache
        .as_ref()
        .and_then(|slot| slot.as_ref())
        .and_then(|mapping| {
            mapping.reuse_with_known(tree, partial, state, options, cached_known.as_ref())
        })
    {
        if let Some(slot) = known_cache.as_mut()
            && slot.is_none()
        {
            **slot = CachedKnown::new(tree, partial, options, &result.known);
        }
        return result;
    }
    // Do not retain a stale plan while allocating its replacement.
    if let Some(slot) = cache.as_mut() {
        **slot = None;
    }
    let eligible = cache.is_some()
        && tree.items.len() >= chunks::MIN_TREE_NODES
        && tree.items.len() <= MAX_NODES
        && state.stamps.len() >= 512
        && state.stamps.len() <= MAX_SAVE_MAPPING_BYTES / std::mem::size_of::<MappedProof>();
    let mut rows = eligible.then(|| Vec::with_capacity(state.stamps.len()));
    let full = partial.is_none() && options.max_level.is_none_or(|d| d == 0);
    let mut known = Vec::new();
    let build_known = !full && cached_known.is_none();
    let mut result = SaveRecords {
        line_count: 0,
        known: SaveKnown::All(0),
        stamps: Vec::new(),
    };
    let mut append = |id: usize, path: Option<&Path>| {
        let ordinal = result.line_count;
        let covered = save_covered(tree, id, partial, options);
        if covered && build_known {
            known.push(ordinal as u32);
        }
        if let Some(path) = path {
            if let Some(mapped) = rows.as_mut() {
                // Map every live proof, not just currently covered ones,
                // so a changed partial-coverage set can reuse the plan.
                if let Some((key, stamp)) = state.stamps.locate(path) {
                    if mapped.len() == mapped.capacity() {
                        // Duplicate/equivalent paths must not grow the
                        // bounded cache beyond its original allocation.
                        rows = None;
                    } else {
                        mapped.push(MappedProof {
                            ordinal: ordinal as u32,
                            item: id as u32,
                            key,
                        });
                    }
                    if covered {
                        result.stamps.push((ordinal, stamp));
                    }
                }
            } else if covered {
                if let Some(stamp) = state.stamps.get(path) {
                    result.stamps.push((ordinal, stamp));
                }
            }
        }
        result.line_count += 1;
    };
    if state.stamps.is_empty() {
        let mut at = tree.root;
        while let Some(id) = at {
            append(id, None);
            at = tree.next_any(id);
        }
    } else if let Some(root) = tree.root {
        tree.visit_paths(root, |id, path| {
            append(id, Some(path));
            true
        });
    }
    if full {
        result.known = SaveKnown::All(result.line_count);
    } else {
        result.known = cached_known.unwrap_or_else(|| SaveKnown::Sparse(Arc::new(known)));
    }
    if let Some(slot) = known_cache.as_mut()
        && slot.is_none()
    {
        **slot = CachedKnown::new(tree, partial, options, &result.known);
    }
    if let Some(cache) = cache {
        *cache = rows
            .filter(|rows| {
                rows.capacity() <= MAX_SAVE_MAPPING_BYTES / std::mem::size_of::<MappedProof>()
            })
            .map(|rows| SaveMapping {
                membership: tree.membership_version(),
                keys: state.stamps.key_version(),
                line_count: result.line_count,
                rows,
            });
    }
    result
}

pub fn save(
    tree: &Tree,
    partial: Option<&CoverageSet>,
    state: &State,
    options: &ScanOptions,
    legacy: &Path,
) -> Result<(), String> {
    save_inner(tree, partial, state, options, legacy, None)
}

/// The ordered background writer retains a bounded encoding context.
pub fn save_reusing(
    tree: &Tree,
    partial: Option<&CoverageSet>,
    state: &State,
    options: &ScanOptions,
    legacy: &Path,
    encoder: &mut SaveEncoder,
) -> Result<(), String> {
    save_inner(tree, partial, state, options, legacy, Some(encoder))
}
fn save_inner(
    tree: &Tree,
    partial: Option<&CoverageSet>,
    state: &State,
    options: &ScanOptions,
    legacy: &Path,
    encoder: Option<&mut SaveEncoder>,
) -> Result<(), String> {
    if partial.is_some_and(|known| known.is_empty()) {
        return Err("no verified folder coverage to save".into());
    }
    if tree.is_empty() || tree.items.len() > MAX_NODES {
        return Err("folder coverage exceeds limit".into());
    }
    let root = PathBuf::from(tree.items[tree.root.ok_or("missing root")?].name.as_ref());
    let mut encoder = encoder;
    let (mapping, coverage) = if let Some(encoder) = encoder.as_deref_mut() {
        #[cfg(test)]
        let mapping = (!encoder.disable_mapping).then_some(&mut encoder.mapping);
        #[cfg(not(test))]
        let mapping = Some(&mut encoder.mapping);
        (mapping, Some(&mut encoder.coverage))
    } else {
        (None, None)
    };
    let SaveRecords {
        line_count,
        known,
        stamps,
    } = collect_save_records_with_known(tree, partial, state, options, mapping, coverage);
    if known.len() > MAX_COVERED_PARENTS {
        return Err("folder coverage parent limit".into());
    }
    let data = DiskView {
        version: VERSION,
        serial: crate::native::volume_serial(&root),
        root: &root,
        show_hidden: options.show_hidden,
        excluded: rules(options),
        max_level: options.max_level,
        root_identity: state.root_identity,
        cursor: state.cursor.as_ref(),
        #[cfg(test)]
        lines: Vec::new(),
        known,
        complete: partial.is_none(),
        stamps,
        legacy_privileged_index: false,
    };
    let current = file(legacy);
    crate::cache::prepare(current.parent().ok_or("invalid cache path")?)?;
    if line_count >= chunks::MIN_TREE_NODES || chunks::is_manifest(&current) {
        let manifest = segmented_file(legacy);
        chunks::save_indexed(&manifest, |writer| {
            let (pages, proofs) = match encoder {
                Some(e) => (Some(&mut e.pages), Some(&mut e.children)),
                None => (None, None),
            };
            binary::write_tree_indexed(writer, &data, tree, line_count, MAX_BYTES, pages, proofs)
        })
        .map(|_| ())
    } else {
        crate::fsops::ensure_plain_path(&current)?;
        crate::settings::atomic_write_with(&current, |writer| {
            binary::write_tree(writer, &data, tree, line_count, MAX_BYTES)
        })
    }
}

/// Optional path-only UI preview. Always follow with load_with_hint_progress
/// before treating any folder membership as verified.
pub fn cached_path_preview(
    legacy: &Path,
    root: &Path,
    target: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
) -> Option<Tree> {
    let file = readable_file(legacy);
    if !chunks::is_manifest(&file) {
        return None;
    }
    binary::preview_segmented(&file, root, target, options, cancel)
}

pub struct Restored {
    pub tree: Tree,
    pub partial: Option<CoverageSet>,
    pub state: State,
}
pub fn load(
    legacy: &Path,
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
) -> Option<Restored> {
    load_with_hint(legacy, root, options, cancel, &mut |_| {})
}
pub fn load_with_hint(
    legacy: &Path,
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    hint: &mut dyn FnMut(&Tree),
) -> Option<Restored> {
    load_with_hint_progress(legacy, root, options, cancel, hint, &mut |_| {})
}
pub fn load_with_hint_progress(
    legacy: &Path,
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    hint: &mut dyn FnMut(&Tree),
    progress: &mut dyn FnMut(&Path),
) -> Option<Restored> {
    let file = readable_file(legacy);
    let mut restored = if chunks::is_manifest(&file) {
        binary::read_segmented(&file, root, options, cancel, Some(hint))?
    } else {
        let restored = decode_snapshot(legacy, root, options, cancel)?;
        hint(&restored.tree);
        restored
    };
    reconcile_with_progress(
        &mut restored.tree,
        &mut restored.partial,
        &mut restored.state,
        root,
        options,
        cancel,
        progress,
        None,
    )?;
    Some(restored)
}
fn decode_snapshot(
    legacy: &Path,
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
) -> Option<Restored> {
    let file = readable_file(legacy);
    if chunks::is_manifest(&file) {
        return binary::read_segmented(&file, root, options, cancel, None);
    }
    let bytes = read_payload(&file, cancel)?;
    decode_payload(bytes, root, options, cancel)
}
fn read_payload(file: &Path, cancel: &AtomicBool) -> Option<Vec<u8>> {
    crate::fsops::ensure_plain_path(file).ok()?;
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    if chunks::is_manifest(file) {
        return chunks::read(file, cancel);
    }
    let input = fs::File::open(file).ok()?;
    let length = usize::try_from(input.metadata().ok()?.len()).ok()?;
    if length > MAX_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(length.saturating_add(1));
    input
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_BYTES {
        return None;
    }
    Some(bytes)
}
fn decode_payload(
    bytes: Vec<u8>,
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
) -> Option<Restored> {
    let proof_ids_validated = bytes.starts_with(binary::MAGIC);
    let mut data = binary::read_compatible(&bytes, cancel)?;
    // Deserialization owns its strings. Do not retain the serialized file
    // alongside the reconstructed tree and proof tables.
    drop(bytes);
    let (tree, identity) = validate_topology(&mut data, root, options, cancel)?;
    finish_decoded(data, tree, identity, root, proof_ids_validated, cancel)
}
fn validate_header(
    data: &Disk,
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
) -> Option<Option<folder_journal::Identity>> {
    if data.legacy_privileged_index
        || cancel.load(Ordering::Relaxed)
        || data.version != VERSION
        || data.root != root
        || data.serial != crate::native::volume_serial(root)
        || data.show_hidden != options.show_hidden
        || data.excluded != rules(options)
        || data.max_level != options.max_level
        || data.known.len() > MAX_COVERED_PARENTS
        || data.stamps.len() > MAX_PARENTS
    {
        return None;
    }
    let identity = root_identity(root);
    if data.root_identity.is_some() && data.root_identity != identity {
        return None;
    }
    Some(identity)
}
fn valid_cache_name(root: &Path, i: usize, level: usize, name: &str) -> bool {
    if i == 0 {
        level == 0 && Path::new(name) == root
    } else {
        level > 0
            && level <= 99
            && !name.is_empty()
            && name != "."
            && name != ".."
            && !name.contains(['\\', '/', ':', '\0'])
    }
}
fn validate_coverage(
    data: &Disk,
    tree: &Tree,
    options: &ScanOptions,
    cancel: &AtomicBool,
) -> Option<()> {
    if data.known.len() > MAX_COVERED_PARENTS
        || data.stamps.len() > MAX_PARENTS
        || data.known.iter().any(|&i| i >= tree.items.len())
        || !data.known.windows(2).all(|w| w[0] < w[1])
    {
        return None;
    }
    if data.complete {
        let expected = (0..tree.items.len()).filter(|&i| {
            tree.is_live(i)
                && options
                    .max_level
                    .is_none_or(|d| d == 0 || tree.items[i].level < d)
        });
        if !expected.eq(data.known.iter().copied()) {
            return None;
        }
    }
    (!cancel.load(Ordering::Relaxed)).then_some(())
}
fn validate_topology(
    data: &mut Disk,
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
) -> Option<(Tree, Option<folder_journal::Identity>)> {
    let identity = validate_header(data, root, options, cancel)?;
    if data.lines.is_empty()
        || data.lines.len() > MAX_NODES
        || data
            .lines
            .iter()
            .enumerate()
            .any(|(i, (_, level, name))| !valid_cache_name(root, i, *level, name))
    {
        return None;
    }
    let tree = Tree::from_cache_lines(std::mem::take(&mut data.lines))?;
    validate_coverage(data, &tree, options, cancel)?;
    Some((tree, identity))
}
fn finish_decoded(
    data: Disk,
    tree: Tree,
    identity: Option<folder_journal::Identity>,
    root: &Path,
    proof_ids_validated: bool,
    cancel: &AtomicBool,
) -> Option<Restored> {
    // Borrow existing disk proof keys. Reconstruct paths in original node
    // order and consume matching keys; no duplicate path strings are needed.
    if !data.stamps.is_empty() {
        let mut paths = HashSet::with_capacity(if proof_ids_validated {
            0
        } else {
            data.stamps.len()
        });
        for (path, stamp) in &data.stamps {
            if cancel.load(Ordering::Relaxed)
                || !path.starts_with(root)
                || stamp.children.iter().any(|(name, _)| {
                    name.is_empty()
                        || name == "."
                        || name == ".."
                        || name.contains(['\\', '/', ':', '\0'])
                })
                || (!proof_ids_validated && !paths.insert(path.as_path()))
            {
                return None;
            }
        }
        // Binary proof IDs are strictly increasing covered line IDs and
        // their paths have already been reconstructed from that topology.
        // The legacy JSON format needs this additional key-consumption pass.
        if !proof_ids_validated {
            let mut known = vec![false; tree.items.len()];
            for &i in &data.known {
                known[i] = true;
            }
            tree.visit_paths(tree.root?, |i, path| {
                if cancel.load(Ordering::Relaxed) || paths.is_empty() {
                    return false;
                }
                if known[i] {
                    paths.remove(path);
                }
                true
            });
            if cancel.load(Ordering::Relaxed) || !paths.is_empty() {
                return None;
            }
        }
    }
    let partial = if data.complete {
        None
    } else {
        Some(data.known.iter().copied().collect())
    };
    drop(data.known);
    let mut state = State {
        root_identity: identity,
        cursor: data.cursor,
        ..Default::default()
    };
    for (path, stamp) in data.stamps {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        state.record_new(path, stamp);
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    Some(Restored {
        tree,
        partial,
        state,
    })
}

/// Compare cached parents, then enumerate only changed direct child lists.
/// Providers lacking reliable local metadata are conservatively read again.
pub fn reconcile(
    tree: &mut Tree,
    partial: &mut Option<CoverageSet>,
    state: &mut State,
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
) -> Option<Revalidation> {
    reconcile_with_progress(
        tree,
        partial,
        state,
        root,
        options,
        cancel,
        &mut |_| {},
        None,
    )
}

fn read_current_stamps<'a>(
    paths: &[&'a Path],
    cancel: &AtomicBool,
    width: usize,
) -> Option<CurrentStamps<'a>> {
    // Keep at most a small staging batch per worker rather than all
    // observations twice. A worker reuses its UTF-16 path buffer.
    let mut current = CurrentStamps::with_capacity(paths.len());
    if width <= 1 || paths.len() < 2 {
        let mut wide = Vec::new();
        for &path in paths {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            current.insert(path, MetadataStamp::read_with_buffer(path, &mut wide));
        }
        return Some(current);
    }
    let current = std::sync::Mutex::new(current);
    std::thread::scope(|scope| {
        let collect = |chunk: &[&'a Path]| -> Option<()> {
            let mut wide = Vec::new();
            let mut batch = Vec::with_capacity(128);
            for &path in chunk {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                batch.push((path, MetadataStamp::read_with_buffer(path, &mut wide)));
                if batch.len() == 128 {
                    current.lock().ok()?.extend(batch.drain(..));
                }
            }
            current.lock().ok()?.extend(batch);
            Some(())
        };
        let mut chunks = paths.chunks(paths.len().div_ceil(width));
        let first = chunks.next()?;
        let mut helpers = Vec::new();
        for chunk in chunks {
            match std::thread::Builder::new()
                .name("ndr-folder-proof".into())
                .spawn_scoped(scope, move || collect(chunk))
            {
                Ok(handle) => helpers.push(handle),
                Err(_) => collect(chunk)?,
            }
        }
        collect(first)?;
        for handle in helpers {
            handle.join().ok()??;
        }
        (!cancel.load(Ordering::Relaxed)).then_some(())
    })?;
    current.into_inner().ok()
}
fn audit_cached_stamps<P: AsRef<Path> + Sync>(
    paths: &[(usize, P)],
    state: &State,
    dirty: &HashSet<PathBuf>,
    cancel: &AtomicBool,
    journal: bool,
    observed: &CurrentStamps<'_>,
    width: usize,
) -> Option<Vec<(bool, usize)>> {
    let mut result = vec![(false, 0); paths.len()];
    let collect = |chunk: &[(usize, P)], out: &mut [(bool, usize)]| -> Option<()> {
        for ((_, path), slot) in chunk.iter().zip(out) {
            let path = path.as_ref();
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let mut checks = 0;
            let unchanged = !dirty.contains(path)
                && state.stamps.get(path).is_some_and(|stamp| {
                    stamp.unchanged_local(path, cancel, journal, &mut checks, Some(observed))
                });
            *slot = (unchanged, checks);
        }
        Some(())
    };
    if width <= 1 || paths.len() < 2 {
        collect(paths, &mut result)?;
        return Some(result);
    }
    let completed = std::thread::scope(|scope| {
        // Workers write disjoint slots. Never concatenate/reallocate large
        // vectors of already validated rows after their reads finish.
        let count = paths.len().div_ceil(width);
        let mut chunks = paths.chunks(count).zip(result.chunks_mut(count));
        let (first, first_out) = chunks.next()?;
        let mut helpers = Vec::new();
        for (chunk, out) in chunks {
            helpers.push(
                std::thread::Builder::new()
                    .name("ndr-folder-audit".into())
                    .spawn_scoped(scope, move || collect(chunk, out))
                    .ok()?,
            );
        }
        collect(first, first_out)?;
        for handle in helpers {
            handle.join().ok()??;
        }
        (!cancel.load(Ordering::Relaxed)).then_some(())
    });
    // Resource pressure may prevent a worker from starting. All scoped
    // borrows have ended, so retry serially rather than aborting NDR.
    if completed.is_none() {
        collect(paths, &mut result)?;
    }
    Some(result)
}
/// Remove retired proofs without copying the path of every surviving
/// directory. Borrow keys until the stale-key set is known, then mutate.
fn prune_retired_stamps(
    tree: &Tree,
    state: &mut State,
    scope: Option<usize>,
    scope_path: Option<&Path>,
    cancel: &AtomicBool,
) -> Option<()> {
    let stale: Vec<PathBuf> = {
        let mut unseen: HashSet<&Path> = state
            .stamps
            .keys()
            .filter(|p| scope_path.is_none_or(|scope| p.starts_with(scope)))
            .collect();
        if let Some(start) = scope.or(tree.root) {
            tree.visit_paths(start, |_, path| {
                if cancel.load(Ordering::Relaxed) || unseen.is_empty() {
                    return false;
                }
                unseen.remove(path);
                true
            });
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        unseen.into_iter().map(Path::to_owned).collect()
    };
    for path in stale {
        state.forget(&path);
    }
    Some(())
}
struct AuditPath {
    path: Arc<Path>,
    has_proof: bool,
}
impl AsRef<Path> for AuditPath {
    fn as_ref(&self) -> &Path {
        self.path.as_ref()
    }
}

fn collect_covered_paths(
    tree: &Tree,
    partial: Option<&CoverageSet>,
    state: &State,
    options: &ScanOptions,
    scope: Option<usize>,
    cancel: &AtomicBool,
) -> Option<Vec<(usize, AuditPath)>> {
    let mut paths = Vec::new();
    if let Some(start) = scope.or(tree.root) {
        tree.visit_paths(start, |i, path| {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            if tree.items[i].level < 99
                && partial.map_or_else(
                    || {
                        options
                            .max_level
                            .is_none_or(|d| d == 0 || tree.items[i].level < d)
                    },
                    |known| known.contains(&i),
                )
            {
                let (path, has_proof) = state.stamps.audit_key(path);
                paths.push((i, AuditPath { path, has_proof }));
            }
            true
        });
    }
    if cancel.load(Ordering::Relaxed) || scope.is_none() && paths.len() > MAX_COVERED_PARENTS {
        return None;
    }
    Some(paths)
}

fn reconcile_with_progress(
    tree: &mut Tree,
    partial: &mut Option<CoverageSet>,
    state: &mut State,
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
    scope: Option<usize>,
) -> Option<Revalidation> {
    let scope_path = scope.map(|i| PathBuf::from(tree.full_path(i)));
    let paths = collect_covered_paths(tree, partial.as_ref(), state, options, scope, cancel)?;
    // A branch-only refresh cannot consume the drive-wide journal cursor:
    // an unrelated dirty parent may still need that history on the next F5.
    // Fresh metadata proofs keep F6 local, including repeated small edits.
    let (journal, replay) = {
        let known: Vec<_> = if scope.is_none() && state.cursor.is_some() {
            paths
                .iter()
                .filter_map(|(_, p)| {
                    state
                        .stamps
                        .get(p.as_ref())
                        .map(|s| (p.as_ref(), s.parent.identity))
                })
                .collect()
        } else {
            Vec::new()
        };
        let replay = if scope.is_none() && known.len() <= MAX_PARENTS && !known.is_empty() {
            state
                .cursor
                .as_ref()
                .and_then(|cursor| folder_journal::changes(root, cursor, &known, cancel).ok())
        } else {
            None
        };
        (replay.is_some() && known.len() == paths.len(), replay)
    };
    let (dirty, next_cursor) = if let Some(replay) = replay {
        (
            replay.dirty_paths.into_iter().collect::<HashSet<_>>(),
            Some(replay.cursor),
        )
    } else {
        (
            HashSet::new(),
            if scope.is_none() {
                folder_journal::snapshot(root, cancel).ok()
            } else {
                None
            },
        )
    };
    let mut stats = Revalidation {
        journal,
        ..Default::default()
    };
    // A fallback audit used to read a covered child's attributes once from
    // its parent and then read its full stamp again. Gather each current
    // covered-parent proof once instead. References borrow the bounded path
    // list, so no extra copies of potentially long paths are retained.
    // No proof survives this operation; UNC and missing/failed observations
    // keep their existing fresh checks and never receive a cached shortcut.
    let local = crate::listing_cache::supported_local_path(root);
    let width = if local
        && paths.len() >= 512
        && crate::native::folder_size_media(root) == crate::native::FolderSizeMedia::Fast
    {
        3
    } else {
        1
    };
    let observed = if local {
        let selected: Vec<&Path> = paths
            .iter()
            .filter_map(|(_, path)| {
                (path.has_proof && !dirty.contains(path.as_ref())).then_some(path.as_ref())
            })
            .collect();
        stats.metadata_checks += selected.len();
        Some(read_current_stamps(&selected, cancel, width)?)
    } else {
        None
    };
    // Reuse the same read-only parent observations for the child-attribute
    // audit. Bound parallel readers to confirmed non-seeking local media.
    let audited = if width > 1 {
        Some(audit_cached_stamps(
            &paths,
            state,
            &dirty,
            cancel,
            journal,
            observed.as_ref()?,
            width,
        )?)
    } else {
        None
    };
    // Keep seek-sensitive local devices serial. Remote providers and
    // confirmed fast local volumes can overlap independent enumerations.
    let branch_width = if !local { 4 } else { width };
    let failed = reconcile_covered_paths(
        tree,
        partial,
        state,
        &paths,
        options,
        cancel,
        progress,
        &dirty,
        journal,
        observed.as_ref(),
        audited.as_deref(),
        branch_width,
        &mut stats,
    )?;
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    drop(audited);
    drop(observed);
    drop(paths);
    prune_retired_stamps(tree, state, scope, scope_path.as_deref(), cancel)?;
    if !failed && scope.is_none() {
        state.cursor = next_cursor;
    }
    if stats.changed != 0 {
        tree.assign_rows();
    }
    state.stats = stats;
    Some(stats)
}

/// Apply cached parents in preorder. Only independent paths may be in
/// flight together; commit every parent before inspecting its descendants.
/// An ancestor's deletion or case-only rename therefore cannot authorize a
/// read or publish a result at an obsolete descendant path.
fn reconcile_covered_paths(
    tree: &mut Tree,
    partial: &mut Option<CoverageSet>,
    state: &mut State,
    paths: &[(usize, impl AsRef<Path>)],
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
    dirty: &HashSet<PathBuf>,
    journal: bool,
    observed: Option<&CurrentStamps<'_>>,
    audited: Option<&[(bool, usize)]>,
    width: usize,
    stats: &mut Revalidation,
) -> Option<bool> {
    let width = width.clamp(1, 4);
    with_branch_workers(options, cancel, true, width, |workers| {
        let mut failed = false;
        let mut spelling_changed = false;
        let mut next = 0;
        let mut scratch = PathBuf::new();
        let mut ancestors = Vec::new();
        let mut batch = Vec::with_capacity(width);
        let mut pending: Vec<usize> = Vec::with_capacity(width);
        while next < paths.len() {
            batch.clear();
            pending.clear();
            while next < paths.len() && batch.len() < width {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let (i, old_path) = &paths[next];
                let old_path = old_path.as_ref();
                // These are the original tree's exact paths; even if a
                // previously committed ancestor changed spelling, their
                // prefix relation remains valid until that subtree ends.
                if pending
                    .iter()
                    .any(|&n| old_path.starts_with(paths[n].1.as_ref()))
                {
                    break;
                }
                let index = next;
                next += 1;
                let i = *i;
                if !tree.is_live(i) {
                    state.forget(old_path);
                    continue;
                }
                let path = if !spelling_changed {
                    old_path
                } else {
                    tree.write_full_path(i, &mut scratch, &mut ancestors);
                    scratch.as_path()
                };
                let renamed = path != old_path;
                if renamed {
                    state.forget(old_path);
                }
                stats.checked += 1;
                let unchanged = if renamed {
                    false
                } else if let Some(audited) = audited {
                    let (same, checks) = audited[index];
                    stats.metadata_checks += checks;
                    same
                } else {
                    !dirty.contains(old_path)
                        && state.stamps.get(path).is_some_and(|s| {
                            s.unchanged(path, cancel, journal, &mut stats.metadata_checks, observed)
                        })
                };
                if unchanged {
                    continue;
                }
                stats.enumerated += 1;
                progress(path);
                batch.push((i, path.to_owned()));
                pending.push(index);
            }
            if batch.is_empty() {
                continue;
            }
            let results = read_batch(&batch, options, cancel, true, workers)?;
            for ((i, path), result) in batch.drain(..).zip(results) {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                // Independent pending parents have no ancestor in this
                // batch; still verify the current model path before commit.
                if !tree.is_live(i) {
                    return None;
                }
                tree.write_full_path(i, &mut scratch, &mut ancestors);
                if scratch != path {
                    return None;
                }
                if let Some((names, stamp)) = result {
                    let before = tree.items.len();
                    let (changed, renamed) = tree.reconcile_children_with_renames(i, names)?;
                    spelling_changed |= renamed;
                    if changed {
                        stats.changed += 1;
                    }
                    state.record(path, stamp);
                    if let Some(known) = partial.as_mut() {
                        for n in before..tree.items.len() {
                            tree.items.set_expanded(n, false);
                        }
                        known.insert(i);
                    } else if tree.items.len() > before {
                        *partial = Some(
                            (0..before)
                                .filter(|&n| {
                                    tree.is_live(n)
                                        && options
                                            .max_level
                                            .is_none_or(|d| d == 0 || tree.items[n].level < d)
                                })
                                .collect(),
                        );
                    }
                } else {
                    state.forget(&path);
                    failed = true;
                    stats.unreadable += 1;
                    // Do not turn a failed observation into verified coverage.
                    let covered = partial.get_or_insert_with(|| {
                        (0..tree.items.len())
                            .filter(|&n| {
                                tree.is_live(n)
                                    && options
                                        .max_level
                                        .is_none_or(|d| d == 0 || tree.items[n].level < d)
                            })
                            .collect()
                    });
                    covered.remove(&i);
                }
            }
        }
        Some(failed)
    })
}

/// Manual F5 refresh of an existing model. Keep unknown branches lazy;
/// a previously complete model additionally discovers new subtrees.
/// The caller owns a worker copy and publishes only a non-cancelled result.
pub fn refresh(
    tree: &mut Tree,
    partial: &mut Option<CoverageSet>,
    state: &mut State,
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> Option<Revalidation> {
    if cancel.load(Ordering::Relaxed)
        || !tree
            .root
            .is_some_and(|i| Path::new(tree.items[i].name.as_ref()) == root)
    {
        return None;
    }
    crate::fsops::ensure_plain_path(root).ok()?;
    let identity = root_identity(root);
    if state.root_identity.is_some() && state.root_identity != identity {
        return None;
    }
    let was_complete = partial.is_none();
    let before = tree.items.len();
    // Failed observations revoke coverage but can leave displayed children.
    // Retry those parents and the root, not every never-visited leaf.
    if let Some(known) = partial.as_mut() {
        let mut at = tree.root;
        while let Some(i) = at {
            let item = &tree.items[i];
            if (Some(i) == tree.root || item.child.is_some() || item.expanded)
                && item.level < 99
                && options.max_level.is_none_or(|d| d == 0 || item.level < d)
                && known.insert(i)
            {
                state.forget(Path::new(&tree.full_path(i)));
            }
            at = tree.next_any(i);
        }
    }
    let mut stats =
        reconcile_with_progress(tree, partial, state, root, options, cancel, progress, None)?;
    if was_complete && partial.is_some() {
        let known = partial.as_mut().unwrap();
        let width = scan_width(root, true);
        extend_frontier_mode(
            tree,
            known,
            state,
            root,
            options,
            cancel,
            progress,
            true,
            width,
            Some(&mut stats),
        )?;
        if (0..tree.items.len()).all(|i| {
            !tree.is_live(i)
                || options
                    .max_level
                    .is_some_and(|d| d != 0 && tree.items[i].level >= d)
                || known.contains(&i)
        }) {
            *partial = None;
        }
    }
    if cancel.load(Ordering::Relaxed)
        || crate::fsops::ensure_plain_path(root).is_err()
        || identity.is_some() && root_identity(root) != identity
    {
        return None;
    }
    state.root_identity = identity;
    // New branches should not open dozens of rows or disturb the viewport.
    if tree.items.len() > before {
        for i in before..tree.items.len() {
            tree.items.set_expanded(i, false);
        }
        tree.assign_rows();
    }
    if let Some(known) = partial.as_mut() {
        known.retain(|&i| tree.is_live(i));
    }
    state.stats = stats;
    Some(stats)
}

/// F6: reuse the same membership validator only within the requested branch,
/// then enumerate previously unknown descendants there. The outer coverage
/// and drive-wide journal cursor are retained. Non-root explicit refresh
/// retains the original F6 behavior of ignoring the global scan-depth limit.
pub fn refresh_subtree(
    tree: &mut Tree,
    partial: &mut Option<CoverageSet>,
    state: &mut State,
    root: &Path,
    scope: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> Option<Revalidation> {
    if cancel.load(Ordering::Relaxed)
        || !tree
            .root
            .is_some_and(|i| Path::new(tree.items[i].name.as_ref()) == root)
    {
        return None;
    }
    crate::fsops::ensure_plain_path(root).ok()?;
    let identity = root_identity(root);
    if state.root_identity.is_some() && state.root_identity != identity {
        return None;
    }
    let start = tree.find_path(&scope.to_string_lossy())?;
    let actual = PathBuf::from(tree.full_path(start));
    if !crate::fsops::plain_metadata(&actual)
        .ok()
        .flatten()
        .is_some_and(|m| m.is_dir())
    {
        return None;
    }
    let before = tree.items.len();
    let level = tree.items[start].level;
    let mut scoped = options.clone();
    if Some(start) != tree.root {
        scoped.max_level = None;
    }
    // Only covered parents may skip enumeration. A full but depth-limited
    // tree becomes explicit coverage when F6 visits beyond that limit.
    if partial.is_none() && options.max_level.is_some_and(|d| d != 0) {
        *partial = Some(
            (0..tree.items.len())
                .filter(|&i| {
                    tree.is_live(i)
                        && options
                            .max_level
                            .is_none_or(|d| d == 0 || tree.items[i].level < d)
                })
                .collect(),
        );
    }
    let mut stats = reconcile_with_progress(
        tree,
        partial,
        state,
        root,
        options,
        cancel,
        progress,
        Some(start),
    )?;
    if let Some(known) = partial.as_mut() {
        let width = scan_width(scope, true);
        extend_frontier_mode(
            tree,
            known,
            state,
            &actual,
            &scoped,
            cancel,
            progress,
            true,
            width,
            Some(&mut stats),
        )?;
        known.retain(|&i| tree.is_live(i));
        // Keep explicit coverage beyond the ordinary depth; it is not safe
        // to turn a depth-limited tree into a complete unlimited model.
        if options.max_level.is_none_or(|d| d == 0)
            && (0..tree.items.len()).all(|i| !tree.is_live(i) || known.contains(&i))
        {
            *partial = None;
        }
    }
    if cancel.load(Ordering::Relaxed)
        || crate::fsops::ensure_plain_path(root).is_err()
        || !crate::fsops::plain_metadata(&actual)
            .ok()
            .flatten()
            .is_some_and(|m| m.is_dir())
        || identity.is_some() && root_identity(root) != identity
    {
        return None;
    }
    state.root_identity = identity;
    // Retain existing expansion, and do not open every newly found branch.
    if tree.items.len() > before {
        for i in before..tree.items.len() {
            tree.items.set_expanded(i, false);
        }
        tree.assign_rows();
    }
    debug_assert_eq!(tree.items[start].level, level);
    state.stats = stats;
    Some(stats)
}

/// Resume an explicit search/recursive operation from verified coverage.
/// Work is bounded to the requested branch and configured depth.
pub fn extend(
    tree: &mut Tree,
    known: &mut CoverageSet,
    state: &mut State,
    scope: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> Option<()> {
    extend_mode(tree, known, state, scope, options, cancel, progress, true)
}

/// Finish a previously verified preview on the same worker. Unlike a
/// fresh build this does not re-read already verified parents. The cursor
/// predates those observations, and the root guard still applies.
pub fn complete_coverage(
    tree: &mut Tree,
    known: &mut CoverageSet,
    state: &mut State,
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> Option<()> {
    complete_coverage_with_checkpoint(
        tree,
        known,
        state,
        root,
        options,
        cancel,
        progress,
        &mut |_, _, _| {},
    )
}
pub fn complete_coverage_with_checkpoint(
    tree: &mut Tree,
    known: &mut CoverageSet,
    state: &mut State,
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
    checkpoint: &mut dyn FnMut(&Tree, &CoverageSet, &State),
) -> Option<()> {
    let width = scan_width(root, true);
    with_branch_workers(options, cancel, true, width, |workers| {
        extend_frontier_inner(
            tree, known, state, root, options, cancel, progress, true, width, None, workers,
            checkpoint,
        )
    })?;
    if cancel.load(Ordering::Relaxed)
        || crate::fsops::ensure_plain_path(root).is_err()
        || state.root_identity.is_some() && root_identity(root) != state.root_identity
    {
        return None;
    }
    if (0..tree.items.len()).any(|i| {
        tree.is_live(i)
            && options
                .max_level
                .is_none_or(|d| d == 0 || tree.items[i].level < d)
            && !known.contains(&i)
    }) {
        return None;
    }
    Some(())
}

/// Explicit forced full scan collects restart proofs during the same fresh walk.
/// Its cursor predates every directory read; no second enumeration is needed.
pub fn build_fresh(
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> Option<(Tree, State)> {
    build_fresh_mode(root, options, cancel, progress, false)
}

/// Full-window F10 needs all rows. Do not collapse a newly built tree only
/// to expand it and recompute its geometry again on the GUI thread.
pub fn build_fresh_expanded(
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> Option<(Tree, State)> {
    build_fresh_mode(root, options, cancel, progress, true)
}

fn build_fresh_mode(
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
    expanded: bool,
) -> Option<(Tree, State)> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let mut state = State::begin(root, cancel);
    let mut tree = Tree::with_root(&root.to_string_lossy());
    let mut known = CoverageSet::new();
    extend_mode(
        &mut tree, &mut known, &mut state, root, options, cancel, progress, true,
    )?;
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    if crate::fsops::ensure_plain_path(root).is_err()
        || state.root_identity.is_some() && root_identity(root) != state.root_identity
    {
        return None;
    }
    if expanded {
        tree.expand_all();
    } else {
        let mut changed = false;
        for i in 0..tree.items.len() {
            let next = tree.items[i].level <= 3;
            changed |= tree.items.set_expanded(i, next);
        }
        if changed {
            tree.assign_rows();
        }
    }
    Some((tree, state))
}

fn extend_mode(
    tree: &mut Tree,
    known: &mut CoverageSet,
    state: &mut State,
    scope: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
    fresh: bool,
) -> Option<()> {
    // Remote metadata round trips dominate small branch reads. Keep every
    // before/after physical-path guard, but overlap independent frontier
    // branches. Seek-sensitive local disks retain single-worker traversal.
    extend_frontier(
        tree,
        known,
        state,
        scope,
        options,
        cancel,
        progress,
        fresh,
        scan_width(scope, fresh),
    )
}
fn scan_width(scope: &Path, fresh: bool) -> usize {
    if !fresh {
        1
    } else if !crate::listing_cache::supported_local_path(scope) {
        4
    } else if crate::native::folder_size_media(scope) == crate::native::FolderSizeMedia::Fast {
        3
    } else {
        1
    }
}

fn extend_frontier(
    tree: &mut Tree,
    known: &mut CoverageSet,
    state: &mut State,
    scope: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
    fresh: bool,
    width: usize,
) -> Option<()> {
    extend_frontier_mode(
        tree, known, state, scope, options, cancel, progress, fresh, width, None,
    )
}

fn extend_frontier_mode(
    tree: &mut Tree,
    known: &mut CoverageSet,
    state: &mut State,
    scope: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
    fresh: bool,
    width: usize,
    refresh_stats: Option<&mut Revalidation>,
) -> Option<()> {
    with_branch_workers(options, cancel, fresh, width, |workers| {
        extend_frontier_inner(
            tree,
            known,
            state,
            scope,
            options,
            cancel,
            progress,
            fresh,
            width,
            refresh_stats,
            workers,
            &mut |_, _, _| {},
        )
    })
}

fn extend_frontier_inner(
    tree: &mut Tree,
    known: &mut CoverageSet,
    state: &mut State,
    scope: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
    fresh: bool,
    width: usize,
    mut refresh_stats: Option<&mut Revalidation>,
    workers: &[BranchWorker],
    checkpoint: &mut dyn FnMut(&Tree, &CoverageSet, &State),
) -> Option<()> {
    let start = tree.find_path(&scope.to_string_lossy())?;
    let mut stack = vec![start];
    let mut batch = Vec::with_capacity(width.clamp(1, 4));
    while !stack.is_empty() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        batch.clear();
        while batch.len() < width.clamp(1, 4) {
            let Some(i) = stack.pop() else {
                break;
            };
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            if !tree.is_live(i)
                || options
                    .max_level
                    .is_some_and(|d| d != 0 && tree.items[i].level >= d)
            {
                continue;
            }
            if tree.items[i].level >= 99 {
                known.insert(i);
                continue;
            }
            if known.contains(&i) {
                stack.extend(tree.children(i));
                continue;
            }
            let path = PathBuf::from(tree.full_path(i));
            progress(&path);
            if let Some(stats) = refresh_stats.as_deref_mut() {
                stats.checked += 1;
                stats.enumerated += 1;
            }
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            // Children enter the frontier only after this parent's result
            // is applied, so simultaneous paths cannot be ancestors of one
            // another. A batch contains at most four independent branches.
            batch.push((i, path));
        }
        if batch.is_empty() {
            continue;
        }
        let results = read_batch(&batch, options, cancel, fresh, workers)?;
        for ((i, path), result) in batch.drain(..).zip(results) {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            if !tree.is_live(i) || Path::new(&tree.full_path(i)) != path {
                return None;
            }
            match result {
                Some((names, stamp)) => {
                    let changed = tree.reconcile_children(i, names)?;
                    if changed && let Some(stats) = refresh_stats.as_deref_mut() {
                        stats.changed += 1;
                    }
                    state.record(path, stamp);
                    known.insert(i);
                }
                None => {
                    if cancel.load(Ordering::Relaxed) {
                        return None;
                    }
                    // Manual refresh keeps the last visible subtree on a
                    // failed read, but must not label it verified coverage.
                    if let Some(stats) = refresh_stats.as_deref_mut() {
                        stats.unreadable += 1;
                        state.forget(&path);
                        continue;
                    }
                    let skippable = fs::read_dir(&path).err().is_some_and(|e| {
                        matches!(
                            e.kind(),
                            std::io::ErrorKind::PermissionDenied
                                | std::io::ErrorKind::NotFound
                                | std::io::ErrorKind::NotADirectory
                        )
                    });
                    if skippable && Some(i) != tree.root && tree.items[i].child.is_none() {
                        // The visible membership no longer matches the
                        // parent's observation. Retry it on the next refresh,
                        // including an ACL change with unchanged timestamps.
                        if let Some(parent) = tree.items[i].parent {
                            state.forget(Path::new(&tree.full_path(parent)));
                        }
                        state.forget(&path);
                        tree.remove(i);
                        continue;
                    }
                    return None;
                }
            }
            stack.extend(tree.children(i));
        }
        if !cancel.load(Ordering::Relaxed) {
            checkpoint(tree, known, state);
        }
    }
    tree.assign_rows();
    Some(())
}

type Branch = (Vec<String>, Option<Stamp>);
struct BranchWorker {
    tx: std::sync::mpsc::SyncSender<PathBuf>,
    rx: std::sync::mpsc::Receiver<Option<Branch>>,
}
fn with_branch_workers<T>(
    options: &ScanOptions,
    cancel: &AtomicBool,
    fresh: bool,
    width: usize,
    work: impl FnOnce(&[BranchWorker]) -> Option<T>,
) -> Option<T> {
    std::thread::scope(|scope| {
        let mut workers = Vec::with_capacity(width.clamp(1, 4) - 1);
        let mut handles = Vec::new();
        for _ in 1..width.clamp(1, 4) {
            let (tx, paths) = std::sync::mpsc::sync_channel::<PathBuf>(1);
            let (results, rx) = std::sync::mpsc::sync_channel(1);
            if let Ok(handle) = std::thread::Builder::new()
                .name("ndr-folder-branch".into())
                .spawn_scoped(scope, move || {
                    while let Ok(path) = paths.recv() {
                        if results
                            .send(read_branch(&path, options, cancel, fresh))
                            .is_err()
                        {
                            break;
                        }
                    }
                })
            {
                workers.push(BranchWorker { tx, rx });
                handles.push(handle);
            }
        }
        let result = work(&workers);
        drop(workers);
        let mut failed = false;
        for handle in handles {
            failed |= handle.join().is_err();
        }
        if failed || cancel.load(Ordering::Relaxed) {
            None
        } else {
            result
        }
    })
}
fn read_batch(
    batch: &[(usize, PathBuf)],
    options: &ScanOptions,
    cancel: &AtomicBool,
    fresh: bool,
    workers: &[BranchWorker],
) -> Option<[Option<Branch>; 4]> {
    if batch.is_empty() || batch.len() > 4 || cancel.load(Ordering::Relaxed) {
        return None;
    }
    let helpers = (batch.len() - 1).min(workers.len());
    for (worker, (_, path)) in workers.iter().zip(batch.iter().skip(1)).take(helpers) {
        worker.tx.send(path.clone()).ok()?;
    }
    let mut results: [Option<Branch>; 4] = std::array::from_fn(|_| None);
    results[0] = read_branch(&batch[0].1, options, cancel, fresh);
    for n in helpers + 1..batch.len() {
        results[n] = read_branch(&batch[n].1, options, cancel, fresh);
    }
    for (n, worker) in workers.iter().take(helpers).enumerate() {
        results[n + 1] = worker.rx.recv().ok()?;
    }
    (!cancel.load(Ordering::Relaxed)).then_some(results)
}
#[cfg(test)]
fn read_frontier(
    batch: &[(usize, PathBuf)],
    options: &ScanOptions,
    cancel: &AtomicBool,
    fresh: bool,
) -> Option<Vec<Option<Branch>>> {
    with_branch_workers(options, cancel, fresh, batch.len(), |workers| {
        Some(
            read_batch(batch, options, cancel, fresh, workers)?
                .into_iter()
                .take(batch.len())
                .collect(),
        )
    })
}

pub fn prune(folder: &Path, keep: &Path) {
    if crate::fsops::ensure_plain_path(folder).is_err() {
        return;
    }
    let cancel = AtomicBool::new(false);
    let segmented_guard = if chunks::has_store(folder) {
        let Ok(guard) = chunks::lock(folder, &cancel) else {
            return;
        };
        chunks::clean_orphans(folder);
        Some(guard)
    } else {
        None
    };
    let Ok(read) = fs::read_dir(folder) else {
        return;
    };
    let mut files = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(key) = name.strip_prefix("tree-v2-").and_then(|s| {
            s.strip_suffix(".coverage-v5")
                .or_else(|| s.strip_suffix(".coverage-v4"))
                .or_else(|| s.strip_suffix(".coverage-v3"))
        }) else {
            continue;
        };
        if key.len() != 64 || !key.bytes().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_file() || meta.file_attributes() & 0x400 != 0 {
            continue;
        }
        let path = entry.path();
        let bytes = if chunks::is_manifest(&path) {
            if segmented_guard.is_none() {
                continue;
            }
            meta.len().saturating_add(chunks::disk_bytes(&path))
        } else {
            meta.len()
        };
        files.push((meta.modified().ok(), bytes, path));
    }
    files.sort_by_key(|f| f.0);
    let mut total = files.iter().map(|f| f.1).sum::<u64>();
    let mut count = files.len();
    for (_, bytes, path) in files {
        if total <= 256 * 1024 * 1024 && count <= 8 {
            break;
        }
        if path == keep || crate::fsops::ensure_plain_path(&path).is_err() {
            continue;
        }
        // Retire older generations before removing a v5 manifest, so
        // quota pruning cannot revive an obsolete coverage hint.
        if chunks::is_manifest(&path) {
            if segmented_guard.is_none() {
                continue;
            }
            let mut safe = true;
            for ext in ["coverage-v4", "coverage-v3"] {
                let old = path.with_extension(ext);
                match fs::symlink_metadata(&old) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Ok(m)
                        if m.is_file()
                            && m.file_attributes() & 0x400 == 0
                            && crate::fsops::ensure_plain_path(&old).is_ok() =>
                    {
                        if fs::remove_file(&old).is_err() {
                            safe = false;
                            break;
                        }
                        total = total.saturating_sub(m.len());
                        count = count.saturating_sub(1);
                    }
                    _ => {
                        safe = false;
                        break;
                    }
                }
            }
            if !safe {
                continue;
            }
        }
        if fs::remove_file(&path).is_ok() {
            if chunks::is_manifest(&path) {
                chunks::remove_parts(&path);
            }
            total = total.saturating_sub(bytes);
            count -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::AtomicU64,
        time::{Instant, SystemTime, UNIX_EPOCH},
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Fixture {
        base: PathBuf,
        root: PathBuf,
        legacy: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let base = std::env::temp_dir().join(format!(
                "ndr-folder-snapshot-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let root = base.join("root");
            fs::create_dir_all(&root).unwrap();
            let legacy = folder_tree::cache_file(
                &base.join("cache"),
                &root,
                crate::native::volume_serial(&root),
                &ScanOptions::default(),
            );
            Self { base, root, legacy }
        }
        fn seed(&self) -> (Tree, CoverageSet, State) {
            let cancel = AtomicBool::new(false);
            let options = ScanOptions::default();
            let mut state = State::begin(&self.root, &cancel);
            let (tree, known) =
                preview(&self.root, &self.root, &options, &cancel, &mut state).unwrap();
            (tree, known, state)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            folder_index::shared().invalidate(&self.base);
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn borrowed_retired_proof_cleanup_preserves_outside_scope_and_accounting() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let cancel = AtomicBool::new(false);
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(a.join("old")).unwrap();
        fs::create_dir_all(b.join("old")).unwrap();
        let (mut tree, mut state) =
            build_fresh(root, &ScanOptions::default(), &cancel, &mut |_| {}).unwrap();
        for path in [a.join("old"), b.join("old")] {
            let i = tree.find_path(&path.to_string_lossy()).unwrap();
            tree.remove(i);
        }
        let scope = tree.find_path(&a.to_string_lossy()).unwrap();
        let before = state.estimated_bytes();
        let stopped = AtomicBool::new(true);
        assert!(prune_retired_stamps(&tree, &mut state, Some(scope), Some(&a), &stopped).is_none());
        assert_eq!(state.estimated_bytes(), before);
        prune_retired_stamps(&tree, &mut state, Some(scope), Some(&a), &cancel).unwrap();
        assert!(!state.stamps.contains_key(&a.join("old")));
        assert!(state.stamps.contains_key(&b.join("old")));
        assert!(
            state.stamps.contains_key(root)
                && state.stamps.contains_key(&a)
                && state.stamps.contains_key(&b)
        );
        assert_eq!(
            state.estimated_bytes(),
            state
                .stamps
                .iter()
                .map(|(p, s)| stamp_bytes(p, s))
                .sum::<usize>()
        );
        prune_retired_stamps(&tree, &mut state, None, None, &cancel).unwrap();
        assert!(!state.stamps.contains_key(&b.join("old")));
        assert_eq!(state.stamps.len(), 3);
        assert_eq!(
            state.estimated_bytes(),
            state
                .stamps
                .iter()
                .map(|(p, s)| stamp_bytes(p, s))
                .sum::<usize>()
        );
    }

    #[test]
    fn bounded_stamp_workers_match_serial_results_and_cancel() {
        let fixture = Fixture::new();
        let mut paths = Vec::new();
        for i in 0..513 {
            let path = fixture.root.join(format!("branch-{i}"));
            fs::create_dir(&path).unwrap();
            paths.push(path);
        }
        paths.push(fixture.root.join("missing"));
        let borrowed: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
        let cancel = AtomicBool::new(false);
        let serial = read_current_stamps(&borrowed, &cancel, 1).unwrap();
        let parallel = read_current_stamps(&borrowed, &cancel, 3).unwrap();
        assert_eq!(serial, parallel);
        assert_eq!(parallel.len(), paths.len());
        assert_eq!(parallel.get(paths.last().unwrap().as_path()), Some(&None));
        let mut wide = Vec::new();
        for path in &paths[..3] {
            assert_eq!(
                MetadataStamp::read_with_buffer(path, &mut wide),
                MetadataStamp::read(path)
            );
        }
        cancel.store(true, Ordering::Relaxed);
        assert!(read_current_stamps(&borrowed, &cancel, 3).is_none());
    }

    #[test]
    fn directory_stamp_matches_forced_fallback_and_native_volume_identity() {
        let fixture = Fixture::new();
        let child = fixture.root.join("unicode-한글-🌲");
        fs::create_dir(&child).unwrap();
        for path in [&fixture.root, &child] {
            let fallback = MetadataStamp::read_fallback(path).unwrap();
            assert_eq!(
                fallback.identity,
                crate::native::folder_size_identity(path).unwrap()
            );
            let volume_root = path.ancestors().last().unwrap();
            assert_eq!(
                Some(fallback.identity.0),
                crate::native::volume_serial(volume_root)
            );
            assert_eq!(MetadataStamp::read(path), Some(fallback.clone()));
            let fast = fast_directory_stamp(path);
            if let Some(ref fast) = fast {
                assert_eq!(fast, &fallback);
            }
            eprintln!(
                "NDR directory stamp probe: volume={:08X}, fast_available={}, native_identity_match=true",
                fallback.identity.0,
                fast.is_some()
            );
        }
    }

    #[test]
    fn directory_stamp_rejects_reparse_leaf_and_replaced_ancestor() {
        let fixture = Fixture::new();
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        let branch = fixture.root.join("branch");
        let leaf = branch.join("child");
        fs::create_dir_all(&leaf).unwrap();
        let proof = Stamp {
            parent: MetadataStamp::read(&leaf).unwrap(),
            children: Arc::new(Vec::new()),
        };
        let relocated = fixture.base.join("relocated");
        fs::rename(&branch, &relocated).unwrap();
        fs::write(
            relocated.join("untouched.txt"),
            b"owned target stays intact",
        )
        .unwrap();
        let junction = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&branch)
            .arg(&relocated)
            .output()
            .unwrap();
        assert!(junction.status.success(), "owned junction fixture failed");
        for path in [&branch, &leaf] {
            assert!(fast_directory_stamp(path).is_none());
            assert!(MetadataStamp::read_fallback(path).is_none());
            assert!(MetadataStamp::read(path).is_none());
            assert!(
                branch_stamp(path, false).is_none(),
                "provider guard followed a junction"
            );
            assert!(read_branch(path, &options, &cancel, true).is_none());
        }
        assert!(!proof.unchanged(&leaf, &cancel, true, &mut 0, None));
        fs::remove_dir(&branch).unwrap();
        match std::os::windows::fs::symlink_dir(&relocated, &branch) {
            Ok(()) => {
                for path in [&branch, &leaf] {
                    assert!(fast_directory_stamp(path).is_none());
                    assert!(MetadataStamp::read_fallback(path).is_none());
                    assert!(MetadataStamp::read(path).is_none());
                    assert!(read_branch(path, &options, &cancel, true).is_none());
                }
                fs::remove_dir(&branch).unwrap();
            }
            Err(error) if error.raw_os_error() == Some(1314) => eprintln!(
                "owned symlink fixture unavailable without privilege; junction guards verified"
            ),
            Err(error) => panic!("owned symlink fixture failed: {error}"),
        }
        assert_eq!(
            fs::read(relocated.join("untouched.txt")).unwrap(),
            b"owned target stays intact"
        );
    }

    #[test]
    fn parallel_cached_audit_matches_serial_with_dirty_missing_and_cancelled_proofs() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let options = ScanOptions::default();
        let stop = AtomicBool::new(false);
        for n in 0..12 {
            fs::create_dir_all(root.join(format!("p{n:02}/child"))).unwrap();
        }
        let (tree, mut state) = build_fresh(root, &options, &stop, &mut |_| {}).unwrap();
        let mut paths = Vec::new();
        let mut at = tree.root;
        while let Some(i) = at {
            paths.push((i, PathBuf::from(tree.full_path(i))));
            at = tree.next_any(i);
        }
        let dirty = HashSet::from([root.join("p03")]);
        state.forget(&root.join("p04"));
        fs::remove_dir(root.join("p05/child")).unwrap();
        let selected: Vec<&Path> = paths
            .iter()
            .filter_map(|(_, p)| state.stamps.contains_key(p).then_some(p.as_path()))
            .collect();
        let observed = read_current_stamps(&selected, &stop, 3).unwrap();
        let sequential =
            audit_cached_stamps(&paths, &state, &dirty, &stop, false, &observed, 1).unwrap();
        let parallel =
            audit_cached_stamps(&paths, &state, &dirty, &stop, false, &observed, 3).unwrap();
        assert_eq!(sequential, parallel);
        for name in ["p03", "p04", "p05"] {
            let index = paths
                .iter()
                .position(|(_, p)| *p == root.join(name))
                .unwrap();
            assert!(!parallel[index].0);
        }
        stop.store(true, Ordering::Relaxed);
        assert!(audit_cached_stamps(&paths, &state, &dirty, &stop, false, &observed, 3).is_none());
    }

    #[test]
    fn nt_name_encoding_preserves_unicode_and_rejects_ambiguous_namespaces() {
        let path = Path::new("C:\\한글\\🌲");
        let encoded = nt_directory_name(path).unwrap();
        assert_eq!(
            String::from_utf16(&encoded[..encoded.len() - 1]).unwrap(),
            "\\??\\C:\\한글\\🌲"
        );
        assert_eq!(encoded.last(), Some(&0));
        for path in [
            r"relative\child",
            r"C:relative",
            r"C:\first\..\second",
            r"\\server\share\child",
            r"\\?\UNC\server\share\child",
            r"\\.\C:\child",
            r"C:\trailing.",
            "C:\\bad\0name",
            r"C:\stream:other",
            r"C:\CON",
            r"C:\NUL",
            r"C:\con.txt",
            r"C:\COM1",
            r"C:\COM1.log",
            r"C:\CON .txt",
            r"C:\COM1 .log",
            r"C:\LPT¹.txt",
            r"C:\CLOCK$",
            r"C:\CONIN$ .log",
            r"C:\CONOUT$",
        ] {
            assert!(
                nt_directory_name(Path::new(path)).is_none(),
                "accepted unsupported fast pathname {path:?}"
            );
        }
        for path in [
            r"C:\CONSOLE.txt",
            r"C:\COM10.log",
            r"C:\LPT0",
            r"\\?\C:\CON .txt",
        ] {
            assert!(
                nt_directory_name(Path::new(path)).is_some(),
                "rejected unambiguous pathname {path:?}"
            );
        }
    }

    #[test]
    fn persistent_partial_restart_enumerates_only_changed_known_parent() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        for path in [
            root.join("changed").join("old"),
            root.join("untouched").join("stable"),
            root.join("unvisited").join("deeper"),
        ] {
            fs::create_dir_all(path).unwrap();
        }
        let (mut tree, mut known, mut state) = fixture.seed();
        for branch in ["changed", "untouched"] {
            extend(
                &mut tree,
                &mut known,
                &mut state,
                &root.join(branch),
                &options,
                &cancel,
                &mut |_| {},
            )
            .unwrap();
        }
        // Exercise the non-admin/no-journal fallback independently of the
        // current test process's volume access or elevation state.
        state.cursor = None;
        let previous_known = known.len();
        save(&tree, Some(&known), &state, &options, &fixture.legacy).unwrap();
        drop((tree, known, state));
        let clean = load(&fixture.legacy, root, &options, &cancel).unwrap();
        assert!(!clean.state.stats.journal);
        assert_eq!(clean.state.stats.enumerated, 0);
        assert_eq!(clean.partial.as_ref().unwrap().len(), previous_known);
        assert!(
            clean
                .tree
                .find_path(&root.join("unvisited").join("deeper").to_string_lossy())
                .is_none()
        );
        fs::create_dir(root.join("changed").join("new")).unwrap();
        let started = Instant::now();
        let changed = load(&fixture.legacy, root, &options, &cancel).unwrap();
        assert_eq!(changed.state.stats.checked, previous_known);
        assert_eq!(changed.state.stats.enumerated, 1);
        assert_eq!(changed.state.stats.changed, 1);
        let new = changed
            .tree
            .find_path(&root.join("changed").join("new").to_string_lossy())
            .unwrap();
        assert!(!changed.partial.as_ref().unwrap().contains(&new));
        assert!(
            changed
                .tree
                .find_path(&root.join("untouched").join("stable").to_string_lossy())
                .is_some()
        );
        eprintln!(
            "NDR persisted partial fallback: {} known parents checked, {} enumerated, {:.3} ms",
            changed.state.stats.checked,
            changed.state.stats.enumerated,
            started.elapsed().as_secs_f64() * 1000.0
        );
    }

    fn restore_directory_modified(path: &Path, modified: std::time::SystemTime) {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_WRITE_ATTRIBUTES,
        };
        let file = fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .unwrap();
        file.set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
    }

    #[test]
    fn independent_reconciliation_batches_preserve_preorder_rename_delete_and_scope() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        for branch in ["a", "b", "c", "d", "gone"] {
            fs::create_dir_all(root.join(branch).join("child")).unwrap();
        }
        let (tree, state) = build_fresh(root, &options, &cancel, &mut |_| {}).unwrap();
        // Case rename via an intermediate name also works on a
        // case-insensitive volume. Retain the original node IDs.
        fs::rename(root.join("a"), root.join("temp-rename")).unwrap();
        fs::rename(root.join("temp-rename"), root.join("A")).unwrap();
        fs::remove_dir_all(root.join("gone")).unwrap();
        fs::create_dir_all(root.join("b/new/sub")).unwrap();
        fs::create_dir_all(root.join("d/extra")).unwrap();
        let mut paths = Vec::new();
        let mut at = tree.root;
        while let Some(i) = at {
            paths.push((i, PathBuf::from(tree.full_path(i))));
            at = tree.next_any(i);
        }
        let dirty: HashSet<_> = paths.iter().map(|(_, p)| p.clone()).collect();
        let run = |width| {
            let mut tree = tree.clone();
            let mut partial = None;
            let mut state = state.clone();
            let mut stats = Revalidation::default();
            let mut reads = Vec::new();
            let failed = reconcile_covered_paths(
                &mut tree,
                &mut partial,
                &mut state,
                &paths,
                &options,
                &cancel,
                &mut |p| reads.push(p.to_owned()),
                &dirty,
                false,
                None,
                None,
                width,
                &mut stats,
            )
            .unwrap();
            assert!(!failed);
            assert!(!reads.iter().any(|p| p.starts_with(root.join("gone"))));
            assert!(reads.contains(&root.join("A").join("child")));
            assert!(!reads.contains(&root.join("a").join("child")));
            assert!(partial.is_some());
            prune_retired_stamps(&tree, &mut state, None, None, &cancel).unwrap();
            assert!(
                !state
                    .stamps
                    .keys()
                    .any(|p| p.starts_with(root.join("gone")))
            );
            tree.assign_rows();
            (
                tree.to_lines(),
                partial,
                stats.checked,
                stats.changed,
                stats.enumerated,
                reads,
            )
        };
        assert_eq!(run(1), run(3));
        cancel.store(true, Ordering::Relaxed);
        let mut copy = tree.clone();
        let mut cached = state;
        let mut coverage = None;
        let mut stats = Revalidation::default();
        assert!(
            reconcile_covered_paths(
                &mut copy,
                &mut coverage,
                &mut cached,
                &paths,
                &options,
                &cancel,
                &mut |_| panic!("cancelled read"),
                &dirty,
                false,
                None,
                None,
                3,
                &mut stats
            )
            .is_none()
        );
        assert_eq!(copy.to_lines(), tree.to_lines());
    }

    #[test]
    fn fallback_reuses_each_current_covered_parent_observation_once() {
        let fixture = Fixture::new();
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        for branch in 0..8 {
            for leaf in 0..3 {
                fs::create_dir_all(
                    fixture
                        .root
                        .join(format!("b{branch}"))
                        .join(format!("l{leaf}")),
                )
                .unwrap();
            }
        }
        let (mut tree, mut state) =
            build_fresh(&fixture.root, &options, &cancel, &mut |_| {}).unwrap();
        state.cursor = None;
        let mut complete = None;
        let count = tree.count();
        let stats = reconcile(
            &mut tree,
            &mut complete,
            &mut state,
            &fixture.root,
            &options,
            &cancel,
        )
        .unwrap();
        assert!(!stats.journal);
        assert_eq!(stats.checked, count);
        assert_eq!(stats.enumerated, 0);
        assert_eq!(
            stats.metadata_checks, count,
            "covered child metadata was read again from its parent"
        );
        assert!(complete.is_none());
        let root = &fixture.root;
        let proof = state.stamps.get(root).unwrap();
        let failed = HashMap::from([(root.as_path(), None)]);
        let mut checks = 0;
        assert!(
            !proof.unchanged(root, &cancel, false, &mut checks, Some(&failed)),
            "failed current access/identity observation reused old proof"
        );
        assert_eq!(
            checks, 0,
            "failed current observation was silently replaced"
        );
    }

    #[test]
    fn fallback_detects_child_attributes_and_identity_with_unchanged_parent_time() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, SetFileAttributesW};
        let fixture = Fixture::new();
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        let child = fixture.root.join("child");
        fs::create_dir_all(child.join("old")).unwrap();
        let (mut tree, mut state) =
            build_fresh(&fixture.root, &options, &cancel, &mut |_| {}).unwrap();
        state.cursor = None;
        let mut complete = None;
        let modified = fs::symlink_metadata(&fixture.root)
            .unwrap()
            .modified()
            .unwrap();
        let retired = fixture.base.join("retired");
        fs::rename(&child, &retired).unwrap();
        fs::create_dir_all(child.join("replacement")).unwrap();
        restore_directory_modified(&fixture.root, modified);
        let stats = reconcile(
            &mut tree,
            &mut complete,
            &mut state,
            &fixture.root,
            &options,
            &cancel,
        )
        .unwrap();
        assert_eq!(
            stats.enumerated, 1,
            "identity replacement must refresh the child even when parent time matches"
        );
        assert!(
            tree.find_path(&child.join("old").to_string_lossy())
                .is_none()
        );
        assert!(
            tree.find_path(&child.join("replacement").to_string_lossy())
                .is_some()
        );
        assert!(retired.join("old").is_dir());
        let mut known = complete.take().unwrap();
        extend(
            &mut tree,
            &mut known,
            &mut state,
            &fixture.root,
            &options,
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        state.cursor = None;
        complete = None;
        let modified = fs::symlink_metadata(&fixture.root)
            .unwrap()
            .modified()
            .unwrap();
        let original = fs::symlink_metadata(&child).unwrap().file_attributes();
        let wide: Vec<u16> = child.as_os_str().encode_wide().chain(Some(0)).collect();
        assert_ne!(
            unsafe { SetFileAttributesW(wide.as_ptr(), original | FILE_ATTRIBUTE_HIDDEN) },
            0
        );
        restore_directory_modified(&fixture.root, modified);
        let stats = reconcile(
            &mut tree,
            &mut complete,
            &mut state,
            &fixture.root,
            &options,
            &cancel,
        )
        .unwrap();
        assert_eq!(
            stats.enumerated, 1,
            "parent must be refreshed when its covered child becomes hidden"
        );
        assert!(tree.find_path(&child.to_string_lossy()).is_none());
        assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), original) }, 0);
        assert!(child.join("replacement").is_dir());
    }

    #[test]
    fn fallback_and_parallel_frontier_reject_replaced_reparse_children() {
        let fixture = Fixture::new();
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        let child = fixture.root.join("child");
        let good = fixture.root.join("good");
        fs::create_dir_all(child.join("original")).unwrap();
        fs::create_dir(&good).unwrap();
        let (mut tree, mut state) =
            build_fresh(&fixture.root, &options, &cancel, &mut |_| {}).unwrap();
        state.cursor = None;
        let mut complete = None;
        let modified = fs::symlink_metadata(&fixture.root)
            .unwrap()
            .modified()
            .unwrap();
        let target = fixture.base.join("retired");
        fs::rename(&child, &target).unwrap();
        fs::write(
            target.join("untouched.txt"),
            b"owned target remains unchanged",
        )
        .unwrap();
        let junction = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&child)
            .arg(&target)
            .output()
            .unwrap();
        assert!(junction.status.success());
        restore_directory_modified(&fixture.root, modified);
        let results =
            read_frontier(&[(0, child.clone()), (1, good)], &options, &cancel, true).unwrap();
        assert!(results[0].is_none());
        assert!(results[1].is_some());
        let stats = reconcile(
            &mut tree,
            &mut complete,
            &mut state,
            &fixture.root,
            &options,
            &cancel,
        )
        .unwrap();
        assert_eq!(stats.enumerated, 1);
        assert!(tree.find_path(&child.to_string_lossy()).is_none());
        fs::remove_dir(&child).unwrap();
        assert_eq!(
            fs::read(target.join("untouched.txt")).unwrap(),
            b"owned target remains unchanged"
        );
        assert!(target.join("original").is_dir());
    }

    #[test]
    fn bounded_frontier_preserves_scope_depth_membership_and_cancellation() {
        let fixture = Fixture::new();
        let options = ScanOptions {
            max_level: Some(3),
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        for branch in 0..9 {
            for leaf in 0..3 {
                fs::create_dir_all(
                    fixture
                        .root
                        .join("requested")
                        .join(format!("b{branch}"))
                        .join(format!("l{leaf}"))
                        .join("beyond-depth"),
                )
                .unwrap();
            }
        }
        fs::create_dir_all(fixture.root.join("unrequested").join("later")).unwrap();
        let (tree, known, state) = fixture.seed();
        let requested = fixture.root.join("requested");
        let mut expected = tree.clone();
        let mut expected_known = known.clone();
        let mut expected_state = state.clone();
        let mut serial_reads = Vec::new();
        extend_frontier(
            &mut expected,
            &mut expected_known,
            &mut expected_state,
            &requested,
            &options,
            &cancel,
            &mut |p| serial_reads.push(p.to_owned()),
            true,
            1,
        )
        .unwrap();
        let mut parallel = tree.clone();
        let mut parallel_known = known.clone();
        let mut parallel_state = state.clone();
        let mut parallel_reads = Vec::new();
        extend_frontier(
            &mut parallel,
            &mut parallel_known,
            &mut parallel_state,
            &requested,
            &options,
            &cancel,
            &mut |p| parallel_reads.push(p.to_owned()),
            true,
            4,
        )
        .unwrap();
        assert_eq!(parallel.to_lines(), expected.to_lines());
        serial_reads.sort();
        parallel_reads.sort();
        assert_eq!(parallel_reads, serial_reads);
        assert_eq!(parallel_reads.len(), 10);
        assert!(parallel_reads.iter().all(|p| p.starts_with(&requested)));
        assert!(
            parallel
                .find_path(&fixture.root.join("unrequested/later").to_string_lossy())
                .is_none()
        );
        assert!(
            parallel
                .to_lines()
                .iter()
                .all(|(_, _, name)| name != "beyond-depth")
        );
        let coverage = |tree: &Tree, set: &CoverageSet| {
            set.iter()
                .filter(|&i| tree.is_live(i))
                .map(|i| tree.full_path(i))
                .collect::<HashSet<_>>()
        };
        assert_eq!(
            coverage(&parallel, &parallel_known),
            coverage(&expected, &expected_known)
        );
        let mut cancelled_tree = tree;
        let mut cancelled_known = known.clone();
        let mut cancelled_state = state;
        let before = cancelled_tree.to_lines();
        let stamps = cancelled_state.stamps.len();
        assert!(
            extend_frontier(
                &mut cancelled_tree,
                &mut cancelled_known,
                &mut cancelled_state,
                &requested,
                &options,
                &cancel,
                &mut |_| cancel.store(true, Ordering::Relaxed),
                true,
                4
            )
            .is_none()
        );
        assert_eq!(cancelled_tree.to_lines(), before);
        assert_eq!(cancelled_known, known);
        assert_eq!(cancelled_state.stamps.len(), stamps);
    }

    #[test]
    fn persistent_cache_rejects_forged_coverage_root_and_option_mismatches() {
        let fixture = Fixture::new();
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        fs::create_dir_all(fixture.root.join("unknown").join("unvisited")).unwrap();
        let (tree, known, state) = fixture.seed();
        save(&tree, Some(&known), &state, &options, &fixture.legacy).unwrap();
        let cache = file(&fixture.legacy);
        let original = fs::read(&cache).unwrap();
        let mut data: Disk = binary::read_compatible(&original, &cancel).unwrap();
        data.complete = true;
        fs::write(&cache, serde_json::to_vec(&data).unwrap()).unwrap();
        assert!(
            load(&fixture.legacy, &fixture.root, &options, &cancel).is_none(),
            "partial coverage forged as complete"
        );
        let mut data: Disk = binary::read_compatible(&original, &cancel).unwrap();
        data.known.push(data.lines.len());
        fs::write(&cache, serde_json::to_vec(&data).unwrap()).unwrap();
        assert!(
            load(&fixture.legacy, &fixture.root, &options, &cancel).is_none(),
            "out-of-range coverage"
        );
        let mut data: Disk = binary::read_compatible(&original, &cancel).unwrap();
        data.root_identity = Some((u32::MAX, u64::MAX, u64::MAX));
        fs::write(&cache, serde_json::to_vec(&data).unwrap()).unwrap();
        assert!(
            load(&fixture.legacy, &fixture.root, &options, &cancel).is_none(),
            "wrong root identity"
        );
        fs::write(&cache, &original).unwrap();
        let changed = ScanOptions {
            show_hidden: true,
            ..options.clone()
        };
        assert!(
            load(&fixture.legacy, &fixture.root, &changed, &cancel).is_none(),
            "different options"
        );
        assert!(
            load(
                &fixture.legacy,
                &fixture.root.join("unknown"),
                &options,
                &cancel
            )
            .is_none(),
            "different root"
        );
        fs::write(&cache, b"{broken cache").unwrap();
        assert!(
            load(&fixture.legacy, &fixture.root, &options, &cancel).is_none(),
            "malformed file"
        );
    }

    #[test]
    fn binary_snapshot_atomic_limit_and_v3_migration() {
        let fixture = Fixture::new();
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        fs::create_dir_all(fixture.root.join("child/sub")).unwrap();
        let (tree, state) = build_fresh(&fixture.root, &options, &cancel, &mut |_| {}).unwrap();
        save(&tree, None, &state, &options, &fixture.legacy).unwrap();
        let cache = file(&fixture.legacy);
        let original = fs::read(&cache).unwrap();
        let disk: Disk = binary::read_compatible(&original, &cancel).unwrap();
        let view = binary::view(&disk);
        assert!(original.starts_with(binary::MAGIC));
        assert!(
            crate::settings::atomic_write_with(&cache, |w| binary::write(
                w,
                &view,
                original.len() - 1
            ))
            .is_err()
        );
        assert_eq!(fs::read(&cache).unwrap(), original);
        let mut exact = Vec::new();
        binary::write(&mut exact, &view, original.len()).unwrap();
        assert_eq!(exact, original);
        assert!(load(&fixture.legacy, &fixture.root, &options, &cancel).is_some());
        // v3 migration leaves the original cache intact until ordinary
        // pruning. A newer invalid generation never falls back silently.
        let old = legacy_json_file(&fixture.legacy);
        let mut json = Vec::new();
        write_json_disk(&mut json, &disk, MAX_BYTES).unwrap();
        fs::write(&old, &json).unwrap();
        fs::remove_file(&cache).unwrap();
        assert!(has_file(&fixture.legacy));
        let restored = load(&fixture.legacy, &fixture.root, &options, &cancel).unwrap();
        save(
            &restored.tree,
            restored.partial.as_ref(),
            &restored.state,
            &options,
            &fixture.legacy,
        )
        .unwrap();
        assert!(fs::read(&cache).unwrap().starts_with(binary::MAGIC));
        assert_eq!(fs::read(&old).unwrap(), json);
        fs::write(&cache, b"broken v4").unwrap();
        assert!(decode_snapshot(&fixture.legacy, &fixture.root, &options, &cancel).is_none());
    }

    #[test]
    fn disk_proof_path_consumption_rejects_duplicates_and_outside_coverage() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        fs::create_dir(root.join("child")).unwrap();
        let (tree, state) = build_fresh(root, &options, &cancel, &mut |_| {}).unwrap();
        save(&tree, None, &state, &options, &fixture.legacy).unwrap();
        let cache = file(&fixture.legacy);
        let original = fs::read(&cache).unwrap();
        let mut data: Disk = binary::read_compatible(&original, &cancel).unwrap();
        let duplicate = data.stamps.first().unwrap().clone();
        data.stamps.push(duplicate);
        fs::write(&cache, serde_json::to_vec(&data).unwrap()).unwrap();
        assert!(decode_snapshot(&fixture.legacy, root, &options, &cancel).is_none());
        let mut data: Disk = binary::read_compatible(&original, &cancel).unwrap();
        data.stamps[0].0 = root.join("not-covered");
        fs::write(&cache, serde_json::to_vec(&data).unwrap()).unwrap();
        assert!(decode_snapshot(&fixture.legacy, root, &options, &cancel).is_none());
        fs::write(&cache, original).unwrap();
        assert!(decode_snapshot(&fixture.legacy, root, &options, &cancel).is_some());
    }

    #[test]
    fn replaced_root_cannot_reuse_same_path_persistent_membership() {
        let fixture = Fixture::new();
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        fs::create_dir(fixture.root.join("original")).unwrap();
        let (tree, known, state) = fixture.seed();
        save(&tree, Some(&known), &state, &options, &fixture.legacy).unwrap();
        fs::rename(&fixture.root, fixture.base.join("retired-root")).unwrap();
        fs::create_dir(&fixture.root).unwrap();
        fs::create_dir(fixture.root.join("replacement")).unwrap();
        assert!(load(&fixture.legacy, &fixture.root, &options, &cancel).is_none());
        assert!(fixture.base.join("retired-root").join("original").is_dir());
    }

    #[test]
    fn failed_read_preserves_visible_tree_but_revokes_verified_coverage() {
        let fixture = Fixture::new();
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        fs::create_dir(fixture.root.join("retained")).unwrap();
        let (mut tree, mut known, mut state) = fixture.seed();
        extend(
            &mut tree,
            &mut known,
            &mut state,
            &fixture.root,
            &options,
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        let lines = tree.to_lines();
        let before_cursor = state.cursor.clone();
        let mut complete = None;
        // A restart has no process-local index handles. Retire our own
        // descendant watches before simulating a disappeared directory.
        folder_index::shared().invalidate(&fixture.root);
        let moved = fixture.base.join("temporarily-unavailable");
        fs::rename(&fixture.root, &moved).unwrap();
        let stats = reconcile(
            &mut tree,
            &mut complete,
            &mut state,
            &fixture.root,
            &options,
            &cancel,
        )
        .unwrap();
        assert!(stats.enumerated > 0);
        assert_eq!(stats.unreadable, stats.enumerated);
        assert_eq!(
            tree.to_lines(),
            lines,
            "failed observation erased retained data"
        );
        assert!(
            complete.as_ref().unwrap().is_empty(),
            "failed branches still marked verified"
        );
        assert_eq!(
            state.cursor, before_cursor,
            "failed reconciliation advanced journal cursor"
        );
        fs::rename(&moved, &fixture.root).unwrap();
        let mut retried = Vec::new();
        extend(
            &mut tree,
            complete.as_mut().unwrap(),
            &mut state,
            &fixture.root,
            &options,
            &cancel,
            &mut |p| retried.push(p.to_owned()),
        )
        .unwrap();
        assert!(retried.contains(&fixture.root));
        assert!(complete.as_ref().unwrap().contains(&tree.root.unwrap()));
        assert_eq!(tree.to_lines(), lines);
    }

    #[test]
    fn failed_discovery_is_reported_and_keeps_unverified_membership() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        let missing = root.join("unavailable");
        fs::create_dir(&missing).unwrap();
        let (mut tree, mut known, mut state) = fixture.seed();
        let child = tree.find_path(&missing.to_string_lossy()).unwrap();
        let mut stats = Revalidation::default();
        extend_frontier_mode(
            &mut tree,
            &mut known,
            &mut state,
            root,
            &options,
            &cancel,
            &mut |path| {
                if path == missing {
                    fs::remove_dir(&missing).unwrap();
                }
            },
            true,
            3,
            Some(&mut stats),
        )
        .unwrap();
        assert_eq!(
            (stats.checked, stats.enumerated, stats.unreadable),
            (1, 1, 1)
        );
        assert!(
            tree.is_live(child),
            "failed refresh erased displayed membership"
        );
        assert!(
            !known.contains(&child),
            "failed discovery was marked verified"
        );
        assert!(!state.stamps.contains_key(&missing));
    }

    #[test]
    fn skipped_child_invalidates_parent_proof_and_can_be_rediscovered() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        let child = root.join("recoverable");
        fs::create_dir(&child).unwrap();
        let modified = fs::metadata(root).unwrap().modified().unwrap();
        let (mut tree, mut state) = build_fresh(root, &options, &cancel, &mut |path| {
            if path == child {
                fs::remove_dir(&child).unwrap();
            }
        })
        .unwrap();
        assert!(tree.find_path(&child.to_string_lossy()).is_none());
        assert!(
            !state.stamps.contains_key(root),
            "pruned membership retained its old proof"
        );
        // Model access returning without a parent timestamp change. The
        // ordinary metadata fallback must rediscover the omitted branch.
        fs::create_dir_all(child.join("now-readable")).unwrap();
        restore_directory_modified(root, modified);
        state.cursor = None;
        let mut partial = None;
        let stats = refresh(
            &mut tree,
            &mut partial,
            &mut state,
            root,
            &options,
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(stats.unreadable, 0);
        assert!(partial.is_none());
        assert!(
            tree.find_path(&child.join("now-readable").to_string_lossy())
                .is_some()
        );
    }

    #[test]
    fn failed_cold_preview_cannot_replace_a_verified_persistent_cache() {
        let fixture = Fixture::new();
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        fs::create_dir(fixture.root.join("retained")).unwrap();
        let (tree, known, state) = fixture.seed();
        save(&tree, Some(&known), &state, &options, &fixture.legacy).unwrap();
        let original = fs::read(file(&fixture.legacy)).unwrap();
        folder_index::shared().invalidate(&fixture.root);
        let moved = fixture.base.join("temporarily-unavailable");
        fs::rename(&fixture.root, &moved).unwrap();
        let mut failed_state = State::begin(&fixture.root, &cancel);
        assert!(
            preview(
                &fixture.root,
                &fixture.root,
                &options,
                &cancel,
                &mut failed_state
            )
            .is_none()
        );
        let fallback = Tree::with_root(&fixture.root.to_string_lossy());
        assert!(
            save(
                &fallback,
                Some(&CoverageSet::new()),
                &failed_state,
                &options,
                &fixture.legacy
            )
            .is_err()
        );
        assert_eq!(fs::read(file(&fixture.legacy)).unwrap(), original);
        fs::rename(&moved, &fixture.root).unwrap();
        assert!(load(&fixture.legacy, &fixture.root, &options, &cancel).is_some());
    }

    #[test]
    fn cancelled_revalidation_preserves_cursor_and_previous_coverage() {
        let fixture = Fixture::new();
        let options = ScanOptions::default();
        fs::create_dir(fixture.root.join("retained")).unwrap();
        let (mut tree, known, mut state) = fixture.seed();
        let old_cursor = state.cursor.clone();
        let old_lines = tree.to_lines();
        let old_stamps = state.stamps.len();
        let mut partial = Some(known.clone());
        let cancel = AtomicBool::new(true);
        assert!(
            reconcile(
                &mut tree,
                &mut partial,
                &mut state,
                &fixture.root,
                &options,
                &cancel
            )
            .is_none()
        );
        assert_eq!(partial, Some(known));
        assert_eq!(state.cursor, old_cursor);
        assert_eq!(tree.to_lines(), old_lines);
        assert_eq!(state.stamps.len(), old_stamps);
        assert!(
            extend(
                &mut tree,
                partial.as_mut().unwrap(),
                &mut state,
                &fixture.root,
                &options,
                &cancel,
                &mut |_| panic!("cancelled work enumerated a directory")
            )
            .is_none()
        );
    }

    #[test]
    fn scoped_extension_reads_only_unknown_requested_descendants() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        fs::create_dir_all(root.join("requested").join("one").join("two")).unwrap();
        fs::create_dir_all(root.join("unrequested").join("later")).unwrap();
        let (mut tree, mut known, mut state) = fixture.seed();
        let mut reads = Vec::new();
        extend(
            &mut tree,
            &mut known,
            &mut state,
            &root.join("requested"),
            &options,
            &cancel,
            &mut |p| reads.push(p.to_owned()),
        )
        .unwrap();
        assert_eq!(reads.len(), 3);
        assert!(reads.iter().all(|p| p.starts_with(root.join("requested"))));
        assert!(
            tree.find_path(&root.join("unrequested").join("later").to_string_lossy())
                .is_none()
        );
        let unrequested = tree
            .find_path(&root.join("unrequested").to_string_lossy())
            .unwrap();
        assert!(!known.contains(&unrequested));
        reads.clear();
        extend(
            &mut tree,
            &mut known,
            &mut state,
            root,
            &options,
            &cancel,
            &mut |p| reads.push(p.to_owned()),
        )
        .unwrap();
        assert_eq!(reads.len(), 2);
        assert!(
            reads
                .iter()
                .all(|p| p.starts_with(root.join("unrequested")))
        );
    }

    fn mapping_fixture(count: usize) -> (Tree, State) {
        let root = PathBuf::from(r"D:\ndr-owned-mapping");
        let mut lines = Vec::with_capacity(count + 1);
        lines.push((true, 0, root.to_string_lossy().into_owned()));
        for i in 0..count {
            lines.push((true, 1, format!("folder-{i:07}")));
        }
        let tree = Tree::from_cache_lines(lines).unwrap();
        let mut state = State::default();
        for i in 0..count {
            if i % 3 == 0 {
                continue;
            }
            state.record(
                root.join(format!("folder-{i:07}")),
                Some(Stamp {
                    parent: MetadataStamp {
                        identity: (1, i as u64, 2),
                        modified: 3,
                        attributes: 16,
                    },
                    children: shared_children::owned(vec![("child".into(), 16)]),
                }),
            );
        }
        (tree, state)
    }
    fn compare_save_records(a: &SaveRecords<'_>, b: &SaveRecords<'_>) {
        assert_eq!(a.line_count, b.line_count);
        assert_eq!(a.known, b.known);
        assert_eq!(a.stamps, b.stamps);
    }
    #[test]
    fn save_mapping_reuses_exact_topology_and_latest_proof_values() {
        let (mut tree, mut state) = mapping_fixture(18000);
        let root = PathBuf::from(tree.items[tree.root.unwrap()].name.as_ref());
        let mut mapping = None;
        let options = ScanOptions::default();
        let check = |tree: &Tree,
                     state: &State,
                     partial: Option<&CoverageSet>,
                     options: &ScanOptions,
                     mapping: &mut Option<SaveMapping>| {
            let old = collect_save_records(tree, partial, state, options, None);
            let new = collect_save_records(tree, partial, state, options, Some(mapping));
            compare_save_records(&old, &new);
            assert!(
                mapping.as_ref().unwrap().rows.capacity() * std::mem::size_of::<MappedProof>()
                    <= MAX_SAVE_MAPPING_BYTES
            );
        };
        check(&tree, &state, None, &options, &mut mapping);
        let original_tree = tree.clone();
        let original_state = state.clone();
        let previous = mapping.as_ref().unwrap().rows.as_ptr();
        assert!(tree.items.set_expanded(700, false));
        let path = root.join("folder-0000001");
        let mut stamp = state.stamps.get(&path).unwrap().clone();
        stamp.parent.modified += 100;
        let key_version = state.stamps.key_version();
        let before = state.estimated_bytes();
        assert!(state.record(path.clone(), Some(stamp.clone())));
        assert_eq!(state.estimated_bytes(), before);
        assert!(state.stamps.matches_keys(&key_version));
        assert_ne!(original_state.stamps.get(&path), Some(&stamp));
        assert_eq!(state.stamps.get(&path), Some(&stamp));
        assert!(
            mapping
                .as_ref()
                .unwrap()
                .reuse(&tree, None, &state, &options)
                .is_some()
        );
        check(&tree, &state, None, &options, &mut mapping);
        assert_eq!(mapping.as_ref().unwrap().rows.as_ptr(), previous);
        let partial: CoverageSet = (0..tree.items.len()).filter(|i| i % 7 == 0).collect();
        check(&tree, &state, Some(&partial), &options, &mut mapping);
        let shallow = ScanOptions {
            max_level: Some(1),
            ..options.clone()
        };
        check(&tree, &state, None, &shallow, &mut mapping);
        // Value-only mutation did not invalidate the original snapshot
        // or a changed coverage selection.
        check(
            &original_tree,
            &original_state,
            None,
            &options,
            &mut mapping,
        );
        assert_eq!(mapping.as_ref().unwrap().rows.as_ptr(), previous);
        // Add/remove a proof, change topology, then return to a prior
        // snapshot. None of these may reuse stale ordinals or locators.
        assert!(state.record(root.join("folder-0000000"), Some(stamp.clone())));
        assert!(
            mapping
                .as_ref()
                .unwrap()
                .reuse(&tree, None, &state, &options)
                .is_none()
        );
        check(&tree, &state, None, &options, &mut mapping);
        assert!(state.record(path.clone(), None));
        assert!(
            mapping
                .as_ref()
                .unwrap()
                .reuse(&tree, None, &state, &options)
                .is_none()
        );
        check(&tree, &state, None, &options, &mut mapping);
        tree.remove(701);
        tree.add_child(tree.root.unwrap(), "A-inserted").unwrap();
        assert!(
            mapping
                .as_ref()
                .unwrap()
                .reuse(&tree, None, &state, &options)
                .is_none()
        );
        check(&tree, &state, Some(&partial), &options, &mut mapping);
        assert!(
            mapping
                .as_ref()
                .unwrap()
                .reuse(&original_tree, None, &original_state, &options)
                .is_none()
        );
        check(
            &original_tree,
            &original_state,
            None,
            &options,
            &mut mapping,
        );
        let separate = Tree::from_cache_lines(original_tree.to_lines()).unwrap();
        assert!(
            mapping
                .as_ref()
                .unwrap()
                .reuse(&separate, None, &original_state, &options)
                .is_none()
        );
        check(&separate, &original_state, None, &options, &mut mapping);
    }

    #[test]
    fn independent_known_cache_tracks_coverage_topology_and_proof_key_changes() {
        let (mut tree, mut state) = mapping_fixture(18000);
        let root = PathBuf::from(tree.items[tree.root.unwrap()].name.as_ref());
        let options = ScanOptions::default();
        let mut partial: CoverageSet = (0..tree.items.len()).filter(|i| i % 3 != 0).collect();
        let mut mapping = None;
        let mut known = None;
        let check = |tree: &Tree,
                     state: &State,
                     partial: Option<&CoverageSet>,
                     options: &ScanOptions,
                     mapping: &mut Option<SaveMapping>,
                     known: &mut Option<CachedKnown>| {
            let expected = collect_save_records(tree, partial, state, options, None);
            let got = collect_save_records_with_known(
                tree,
                partial,
                state,
                options,
                Some(mapping),
                Some(known),
            );
            compare_save_records(&expected, &got);
            got.known
        };
        let sparse = |known: SaveKnown| match known {
            SaveKnown::Sparse(ids) => ids,
            _ => panic!("expected sparse coverage"),
        };
        let before = sparse(check(
            &tree,
            &state,
            Some(&partial),
            &options,
            &mut mapping,
            &mut known,
        ));
        assert!(before.capacity() * 4 <= MAX_KNOWN_CACHE);
        tree.items.set_expanded(700, false);
        let path = root.join("folder-0000001");
        let stamp = state.stamps.get(&path).unwrap().clone();
        assert!(state.record(root.join("folder-0000000"), Some(stamp)));
        assert!(state.record(path, None));
        let same = sparse(check(
            &tree,
            &state,
            Some(&partial),
            &options,
            &mut mapping,
            &mut known,
        ));
        assert!(
            Arc::ptr_eq(&before, &same),
            "proof keys and expansion are independent of coverage ordinals"
        );
        let old_partial = partial.clone();
        partial.insert(0);
        partial.remove(&1);
        let changed = sparse(check(
            &tree,
            &state,
            Some(&partial),
            &options,
            &mut mapping,
            &mut known,
        ));
        assert_ne!(same, changed);
        assert!(!Arc::ptr_eq(&same, &changed));
        let restored = sparse(check(
            &tree,
            &state,
            Some(&old_partial),
            &options,
            &mut mapping,
            &mut known,
        ));
        assert_eq!(restored, before);
        tree.remove(701);
        tree.add_child(tree.root.unwrap(), "A inserted").unwrap();
        let edited = sparse(check(
            &tree,
            &state,
            Some(&partial),
            &options,
            &mut mapping,
            &mut known,
        ));
        assert!(!Arc::ptr_eq(&restored, &edited));
        let shallow = ScanOptions {
            max_level: Some(1),
            ..options.clone()
        };
        let shallow_ids = sparse(check(
            &tree,
            &state,
            None,
            &shallow,
            &mut mapping,
            &mut known,
        ));
        assert_eq!(shallow_ids.as_slice(), &[0]);
        assert!(matches!(
            check(&tree, &state, None, &options, &mut mapping, &mut known),
            SaveKnown::All(_)
        ));
        assert!(known.is_none());
    }

    #[test]
    #[ignore = "owned actual cache copy; compare previous warm writer with independent ordinal and projection reuse"]
    fn actual_save_independent_reuse_ab_benchmark() {
        let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
        let cancel = AtomicBool::new(false);
        let bytes = fs::read(&old).unwrap();
        let data = binary::read_compatible(&bytes, &cancel).unwrap();
        let options = ScanOptions {
            show_hidden: data.show_hidden,
            excluded: data.excluded.clone(),
            max_level: data.max_level,
        };
        let root = data.root.clone();
        drop(data);
        let mut restored = decode_payload(bytes, &root, &options, &cancel).unwrap();
        let mut encoders = [SaveEncoder::default(), SaveEncoder::default()];
        encoders[0].pages.disable_projection_reuse = true;
        let mut times = [[Vec::new(), Vec::new()], [Vec::new(), Vec::new()]];
        for round in 0..8 {
            restored.tree.items.set_expanded(700, round % 2 == 0);
            let mut output = [Vec::new(), Vec::new()];
            let mut indexes = [None, None];
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let e = &mut encoders[mode];
                let t = Instant::now();
                let records = collect_save_records_with_known(
                    &restored.tree,
                    restored.partial.as_ref(),
                    &restored.state,
                    &options,
                    Some(&mut e.mapping),
                    (mode == 1).then_some(&mut e.coverage),
                );
                let prepare = t.elapsed().as_secs_f64() * 1000.;
                let data = DiskView {
                    version: VERSION,
                    root: &root,
                    serial: None,
                    show_hidden: options.show_hidden,
                    excluded: rules(&options),
                    max_level: options.max_level,
                    root_identity: restored.state.root_identity,
                    cursor: restored.state.cursor.as_ref(),
                    lines: vec![],
                    known: records.known,
                    complete: restored.partial.is_none(),
                    stamps: records.stamps,
                    legacy_privileged_index: false,
                };
                let t = Instant::now();
                let index = binary::write_tree_indexed(
                    &mut output[mode],
                    &data,
                    &restored.tree,
                    records.line_count,
                    MAX_BYTES,
                    Some(&mut e.pages),
                    Some(&mut e.children),
                )
                .unwrap();
                let encoded = index.clone();
                let serialize = t.elapsed().as_secs_f64() * 1000.;
                let index_bytes = index.as_ref().map_or(0, |i| i.retained_bytes());
                let known_bytes = match &data.known {
                    SaveKnown::Sparse(ids) => ids.capacity() * 4,
                    _ => 0,
                };
                println!(
                    "F10_INDEPENDENT_AB nodes={} round={round} mode={mode} prepare_ms={prepare:.3} serialize_ms={serialize:.3} known_bytes={known_bytes} index_bytes={index_bytes}",
                    restored.tree.count()
                );
                if round != 0 {
                    times[mode][0].push(prepare);
                    times[mode][1].push(serialize);
                }
                indexes[mode] = encoded;
            }
            assert_eq!(output[0], output[1]);
            assert_eq!(
                indexes[0].as_ref().map(|i| i.as_bytes()),
                indexes[1].as_ref().map(|i| i.as_bytes())
            );
        }
        for group in &mut times {
            for metric in group {
                metric.sort_by(f64::total_cmp);
            }
        }
        println!(
            "F10_INDEPENDENT_MEDIAN nodes={} prior_prepare_ms={:.3} new_prepare_ms={:.3} prior_serialize_ms={:.3} new_serialize_ms={:.3}",
            restored.tree.count(),
            times[0][0][3],
            times[1][0][3],
            times[0][1][3],
            times[1][1][3]
        );
    }

    #[test]
    #[ignore = "owned actual cache copy; exact warm proof coverage ordinal merge A/B"]
    fn actual_proof_ordinal_merge_ab_benchmark() {
        let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
        let cancel = AtomicBool::new(false);
        let bytes = fs::read(&old).unwrap();
        let data = binary::read_compatible(&bytes, &cancel).unwrap();
        let options = ScanOptions {
            show_hidden: data.show_hidden,
            excluded: data.excluded.clone(),
            max_level: data.max_level,
        };
        let root = data.root.clone();
        drop(data);
        let restored = decode_payload(bytes, &root, &options, &cancel).unwrap();
        let mut mapping = None;
        let mut coverage = None;
        let reference = collect_save_records_with_known(
            &restored.tree,
            restored.partial.as_ref(),
            &restored.state,
            &options,
            Some(&mut mapping),
            Some(&mut coverage),
        );
        let mapping = mapping.expect("actual proof mapping budget");
        let known = reference.known.clone();
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..7 {
            for mode in [round % 2, (round + 1) % 2] {
                let start = Instant::now();
                let result = if mode == 0 {
                    mapping.reuse_with_known_using::<false>(
                        &restored.tree,
                        restored.partial.as_ref(),
                        &restored.state,
                        &options,
                        Some(&known),
                    )
                } else {
                    mapping.reuse_with_known_using::<true>(
                        &restored.tree,
                        restored.partial.as_ref(),
                        &restored.state,
                        &options,
                        Some(&known),
                    )
                }
                .unwrap();
                let ms = start.elapsed().as_secs_f64() * 1000.;
                assert_eq!(result.line_count, reference.line_count);
                assert_eq!(result.known.len(), reference.known.len());
                assert_eq!(result.stamps.len(), reference.stamps.len());
                for ((id, stamp), (expected_id, expected_stamp)) in
                    result.stamps.iter().zip(&reference.stamps)
                {
                    assert_eq!(id, expected_id);
                    assert!(std::ptr::eq(*stamp, *expected_stamp));
                }
                times[mode].push(ms);
                println!(
                    "PROOF_ORDINAL_AB nodes={} stamps={} round={round} mode={mode} ms={ms:.3}",
                    restored.tree.count(),
                    reference.stamps.len()
                );
            }
        }
        for group in &mut times {
            group.sort_by(f64::total_cmp);
        }
        println!(
            "PROOF_ORDINAL_MEDIAN nodes={} prior_ms={:.3} merge_ms={:.3} samples={times:?}",
            restored.tree.count(),
            times[0][3],
            times[1][3]
        );
    }

    #[test]
    #[ignore = "actual installed cache copy; compare previous cached writer with bounded proof mapping"]
    fn actual_save_mapping_ab_benchmark() {
        let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
        let cancel = AtomicBool::new(false);
        let bytes = fs::read(&old).unwrap();
        let data = binary::read_compatible(&bytes, &cancel).unwrap();
        let options = ScanOptions {
            show_hidden: data.show_hidden,
            excluded: data.excluded.clone(),
            max_level: data.max_level,
        };
        let root = data.root.clone();
        drop(data);
        let mut restored = decode_payload(bytes, &root, &options, &cancel).unwrap();
        let nodes = restored.tree.count();
        let proofs = restored.state.stamps.len();
        let mut mapping = None;
        let start = Instant::now();
        let reference = collect_save_records(
            &restored.tree,
            restored.partial.as_ref(),
            &restored.state,
            &options,
            None,
        );
        let prior_cold_ms = start.elapsed().as_secs_f64() * 1000.;
        let start = Instant::now();
        let warm = collect_save_records(
            &restored.tree,
            restored.partial.as_ref(),
            &restored.state,
            &options,
            Some(&mut mapping),
        );
        let cold_mapping_ms = start.elapsed().as_secs_f64() * 1000.;
        compare_save_records(&reference, &warm);
        println!(
            "F10_MAPPING_COLD prior_ms={prior_cold_ms:.3} mapping_ms={cold_mapping_ms:.3} known_ids={} full_range={} avoided_known_vec_bytes={}",
            reference.known.len(),
            matches!(reference.known, SaveKnown::All(_)),
            if matches!(reference.known, SaveKnown::All(_)) {
                reference.known.len() * std::mem::size_of::<usize>()
            } else {
                0
            }
        );
        drop((reference, warm));
        let cached = mapping.as_ref().unwrap();
        let mapping_bytes = cached.rows.capacity() * std::mem::size_of::<MappedProof>();
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..5 {
            let mut results = [None, None];
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let t = Instant::now();
                results[mode] = Some(collect_save_records(
                    &restored.tree,
                    restored.partial.as_ref(),
                    &restored.state,
                    &options,
                    if mode == 1 { Some(&mut mapping) } else { None },
                ));
                let ms = t.elapsed().as_secs_f64() * 1000.;
                times[mode].push(ms);
                println!(
                    "F10_MAPPING_AB round={round} mode={mode} nodes={nodes} proofs={proofs} map_bytes={mapping_bytes} ms={ms:.3}"
                );
            }
            compare_save_records(results[0].as_ref().unwrap(), results[1].as_ref().unwrap());
        }
        for group in &mut times {
            group.sort_by(f64::total_cmp);
        }
        println!(
            "F10_MAPPING_MEDIAN prior_ms={:.3} reused_ms={:.3}",
            times[0][2], times[1][2]
        );
        // Full disk save, same previous wire page/proof-body caches.
        // Warm both writers first, then change expansion and a proof value
        // each round, without changing its stored key.
        let mut encoders = [
            SaveEncoder {
                disable_mapping: true,
                ..Default::default()
            },
            SaveEncoder::default(),
        ];
        let paths = [
            old.with_extension("baseline.xcd"),
            old.with_extension("mapped.xcd"),
        ];
        let files = paths.each_ref().map(|p| segmented_file(p));
        for mode in 0..2 {
            assert!(!has_snapshot(&paths[mode]));
            save_reusing(
                &restored.tree,
                restored.partial.as_ref(),
                &restored.state,
                &options,
                &paths[mode],
                &mut encoders[mode],
            )
            .unwrap();
        }
        assert_eq!(
            chunks::read(&files[0], &cancel),
            chunks::read(&files[1], &cancel)
        );
        let key_path = restored.state.stamps.keys().next().unwrap().to_path_buf();
        let mut save_times = [Vec::new(), Vec::new()];
        for round in 0..5 {
            restored.tree.items.set_expanded(701 + round, false);
            let mut stamp = restored.state.stamps.get(&key_path).unwrap().clone();
            stamp.parent.modified ^= 1;
            assert!(restored.state.record(key_path.clone(), Some(stamp)));
            let mut payloads = [None, None];
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let t = Instant::now();
                save_reusing(
                    &restored.tree,
                    restored.partial.as_ref(),
                    &restored.state,
                    &options,
                    &paths[mode],
                    &mut encoders[mode],
                )
                .unwrap();
                let ms = t.elapsed().as_secs_f64() * 1000.;
                save_times[mode].push(ms);
                payloads[mode] = Some(chunks::read(&files[mode], &cancel).unwrap());
                println!("F10_MAPPING_SAVE_AB round={round} mode={mode} ms={ms:.3}");
            }
            assert_eq!(payloads[0], payloads[1]);
        }
        for group in &mut save_times {
            group.sort_by(f64::total_cmp);
        }
        println!(
            "F10_MAPPING_SAVE_MEDIAN prior_ms={:.3} reused_ms={:.3}",
            save_times[0][2], save_times[1][2]
        );
        for file in files {
            fs::remove_file(&file).unwrap();
            chunks::remove_parts(&file);
        }
    }

    #[test]
    fn equal_proof_observation_keeps_shared_payload_and_budget() {
        let mut state = State::default();
        let path = PathBuf::from(r"C:\fixture");
        let proof = || Stamp {
            parent: MetadataStamp {
                identity: (1, 2, 3),
                modified: 4,
                attributes: 16,
            },
            children: shared_children::owned(vec![("child".into(), 16)]),
        };
        assert!(state.record(path.clone(), Some(proof())));
        let snapshot = state.clone();
        let bytes = state.estimated_bytes();
        assert!(!state.record(path.clone(), Some(proof())));
        assert!(Arc::ptr_eq(
            &state.stamps.get(&path).unwrap().children,
            &snapshot.stamps.get(&path).unwrap().children
        ));
        assert_eq!(state.estimated_bytes(), bytes);
        assert!(state.record(path.clone(), None));
        assert!(!state.record(path.clone(), None));
        assert_eq!(state.estimated_bytes(), 0);
    }

    #[test]
    fn proof_memory_caps_drop_old_proof_and_recover_accounting_on_removal() {
        let proof = |capacity| {
            let mut name = String::with_capacity(capacity);
            name.push('x');
            Stamp {
                parent: MetadataStamp {
                    identity: (1, 2, 3),
                    modified: 4,
                    attributes: 0x10,
                },
                children: Arc::new(vec![(name, 0x10)]),
            }
        };
        let mut state = State::default();
        let max = MAX_PROOF_BYTES / (7 * 1024 * 1024);
        let paths: Vec<_> = (0..=max)
            .map(|i| PathBuf::from(format!(r"C:\owned-proof-{i}")))
            .collect();
        for path in &paths {
            state.record(path.clone(), Some(proof(7 * 1024 * 1024)));
        }
        assert_eq!(state.stamps.len(), max);
        assert!(state.estimated_bytes() <= MAX_PROOF_BYTES);
        assert!(!state.stamps.contains_key(&paths[max]));
        state.record(paths[0].clone(), None);
        state.record(paths[max].clone(), Some(proof(7 * 1024 * 1024)));
        assert!(state.stamps.contains_key(&paths[max]));
        state.record(paths[max].clone(), Some(proof(MAX_STAMP_BYTES + 1)));
        assert!(
            !state.stamps.contains_key(&paths[max]),
            "oversize replacement retained an obsolete proof"
        );
        let clone = state.clone();
        assert_eq!(
            clone.estimated_bytes(),
            clone
                .stamps
                .iter()
                .map(|(p, s)| stamp_bytes(p, s))
                .sum::<usize>()
        );
        assert_eq!(clone.estimated_bytes(), state.estimated_bytes());
        for (path, stamp) in state.stamps.iter() {
            assert!(Arc::ptr_eq(
                &stamp.children,
                &clone.stamps.get(path).unwrap().children
            ));
        }
        for path in &paths {
            state.record(path.clone(), None);
        }
        assert_eq!(state.estimated_bytes(), 0);
    }

    #[test]
    fn seekable_preview_reads_selected_branch_and_rejects_stale_or_corrupt_index() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        let mut lines = vec![(true, 0, root.to_string_lossy().into_owned())];
        for branch in 0..96 {
            lines.push((true, 1, format!("branch-{branch:04}")));
            for i in 0..700 {
                lines.push((false, 2, format!("folder-{i:05}-{}", "x".repeat(24))));
            }
        }
        lines.push((true, 1, "z-target".into()));
        lines.push((true, 2, "nested".into()));
        lines.push((true, 3, "alpha".into()));
        lines.push((false, 3, "beta".into()));
        let tree = Tree::from_cache_lines(lines).unwrap();
        let state = State::begin(root, &cancel);
        assert!(state.root_identity.is_some());
        save(&tree, None, &state, &options, &fixture.legacy).unwrap();
        let manifest = file(&fixture.legacy);
        let index_path = manifest
            .with_extension("coverage-v5.parts")
            .join("topology.idx");
        let reference_path = index_path.with_file_name("topology.ref");
        let before = fs::read(&index_path).unwrap();
        let old_reference = fs::read(&reference_path).unwrap();
        let target = root.join("z-target").join("nested");
        let preview =
            cached_path_preview(&fixture.legacy, root, &target, &options, &cancel).unwrap();
        assert_eq!(preview.count(), 5);
        let selected = preview.find_path(&target.to_string_lossy()).unwrap();
        assert_eq!(
            preview
                .children(selected)
                .map(|id| preview.items[id].name.as_ref())
                .collect::<Vec<_>>(),
            ["alpha", "beta"]
        );
        assert!(
            preview
                .find_path(&root.join("branch-0095").to_string_lossy())
                .is_none()
        );
        let full = decode_snapshot(&fixture.legacy, root, &options, &cancel).unwrap();
        assert_eq!(full.tree.to_lines(), tree.to_lines());
        let modified = fs::metadata(&index_path).unwrap().modified().unwrap();
        save(&tree, None, &state, &options, &fixture.legacy).unwrap();
        assert_eq!(fs::read(&index_path).unwrap(), before);
        assert_eq!(
            fs::metadata(&index_path).unwrap().modified().unwrap(),
            modified
        );
        let mut changed = tree.clone();
        changed.items.set_expanded(changed.root.unwrap(), false);
        save(&changed, None, &state, &options, &fixture.legacy).unwrap();
        let current = fs::read(&index_path).unwrap();
        let current_reference = fs::read(&reference_path).unwrap();
        // Expansion-only changes preserve every topology record offset.
        // Only the small generation reference is rewritten.
        assert_eq!(current, before);
        assert_eq!(
            fs::metadata(&index_path).unwrap().modified().unwrap(),
            modified
        );
        assert_ne!(old_reference, current_reference);
        fs::write(&reference_path, old_reference).unwrap();
        assert!(cached_path_preview(&fixture.legacy, root, &target, &options, &cancel).is_none());
        assert!(decode_snapshot(&fixture.legacy, root, &options, &cancel).is_some());
        fs::write(&reference_path, current_reference).unwrap();
        let mut corrupt = current.clone();
        corrupt[60] ^= 1;
        fs::write(&index_path, &corrupt).unwrap();
        assert!(cached_path_preview(&fixture.legacy, root, &target, &options, &cancel).is_none());
        fs::write(&index_path, current).unwrap();
        cancel.store(true, Ordering::Relaxed);
        assert!(cached_path_preview(&fixture.legacy, root, &target, &options, &cancel).is_none());
        cancel.store(false, Ordering::Relaxed);
        let bytes = fs::read(&manifest).unwrap();
        let first_part = bytes[24..56]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
            + ".part";
        let first_path = manifest
            .with_extension("coverage-v5.parts")
            .join(first_part);
        let mut bad_part = fs::read(&first_path).unwrap();
        bad_part[0] ^= 1;
        fs::write(first_path, bad_part).unwrap();
        assert!(cached_path_preview(&fixture.legacy, root, &target, &options, &cancel).is_none());
        assert!(decode_snapshot(&fixture.legacy, root, &options, &cancel).is_none());
    }

    #[test]
    #[ignore = "actual cache copy: compare old two-hash and new prehashed proof work lists"]
    fn actual_cache_prehashed_audit_ab_benchmark() {
        use std::hash::BuildHasher;
        let file =
            PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
        let cancel = AtomicBool::new(false);
        let bytes = fs::read(&file).unwrap();
        let validated = bytes.starts_with(binary::MAGIC);
        let mut data = binary::read_compatible(&bytes, &cancel).unwrap();
        drop(bytes);
        let root = data.root.clone();
        let options = ScanOptions {
            show_hidden: data.show_hidden,
            excluded: data.excluded.clone(),
            max_level: data.max_level,
        };
        let (tree, identity) = validate_topology(&mut data, &root, &options, &cancel).unwrap();
        let restored = finish_decoded(data, tree, identity, &root, validated, &cancel).unwrap();
        let tree = &restored.tree;
        let state = &restored.state;
        let partial = restored.partial.as_ref();
        // Recreate the previous standard-library COW table with its
        // independent per-shard hasher, sharing the exact same keys.
        let hash = std::collections::hash_map::RandomState::new();
        let mut old: Vec<std::collections::HashMap<Arc<Path>, Stamp>> =
            (0..128).map(|_| std::collections::HashMap::new()).collect();
        for (path, stamp) in state.stamps.iter() {
            let (key, known) = state.stamps.audit_key(path);
            assert!(known);
            old[hash.hash_one(path) as usize & 127].insert(key, stamp.clone());
        }
        let reference = || {
            let mut paths = Vec::new();
            tree.visit_paths(tree.root.unwrap(), |i, path| {
                if tree.items[i].level < 99
                    && partial.map_or_else(
                        || {
                            options
                                .max_level
                                .is_none_or(|d| d == 0 || tree.items[i].level < d)
                        },
                        |known| known.contains(&i),
                    )
                {
                    let (key, has_proof) =
                        match old[hash.hash_one(path) as usize & 127].get_key_value(path) {
                            Some((key, _)) if key.as_os_str() == path.as_os_str() => {
                                (key.clone(), true)
                            }
                            Some(_) => (Arc::from(path), true),
                            None => (Arc::from(path), false),
                        };
                    paths.push((
                        i,
                        AuditPath {
                            path: key,
                            has_proof,
                        },
                    ));
                }
                true
            });
            paths
        };
        let optimized =
            || collect_covered_paths(tree, partial, state, &options, None, &cancel).unwrap();
        let mut old_times = Vec::new();
        let mut new_times = Vec::new();
        for round in 0..5 {
            let measure = |f: &dyn Fn() -> Vec<(usize, AuditPath)>| {
                let start = Instant::now();
                let result = f();
                (result, start.elapsed().as_secs_f64() * 1000.)
            };
            let ((a, ams), (b, bms)) = if round % 2 == 0 {
                (measure(&reference), measure(&optimized))
            } else {
                let b = measure(&optimized);
                (measure(&reference), b)
            };
            assert_eq!(a.len(), b.len());
            for ((ai, ap), (bi, bp)) in a.iter().zip(&b) {
                assert_eq!(ai, bi);
                assert_eq!(ap.path.as_os_str(), bp.path.as_os_str());
                assert_eq!(ap.has_proof, bp.has_proof);
                if ap.has_proof {
                    assert!(Arc::ptr_eq(&ap.path, &bp.path));
                }
            }
            old_times.push(ams);
            new_times.push(bms);
            eprintln!(
                "F10_PREHASH_AB round={round} paths={} old_ms={ams:.3} new_ms={bms:.3}",
                a.len()
            );
        }
        old_times.sort_by(f64::total_cmp);
        new_times.sort_by(f64::total_cmp);
        eprintln!(
            "F10_PREHASH_MEDIAN old_ms={:.3} new_ms={:.3}",
            old_times[2], new_times[2]
        );
    }

    #[test]
    #[ignore = "isolated actual-cache audit work-list allocation measurement"]
    fn actual_cache_audit_path_allocation_benchmark() {
        let file =
            PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
        let cancel = AtomicBool::new(false);
        let bytes = fs::read(&file).unwrap();
        let validated = bytes.starts_with(binary::MAGIC);
        let mut data = binary::read_compatible(&bytes, &cancel).unwrap();
        drop(bytes);
        let root = data.root.clone();
        let options = ScanOptions {
            show_hidden: data.show_hidden,
            excluded: data.excluded.clone(),
            max_level: data.max_level,
        };
        let (tree, identity) = validate_topology(&mut data, &root, &options, &cancel).unwrap();
        let restored = finish_decoded(data, tree, identity, &root, validated, &cancel).unwrap();
        let tree = &restored.tree;
        let state = &restored.state;
        let partial = restored.partial.as_ref();
        let mode = std::env::var("NDR_F10_AUDIT_MODE").unwrap();
        let memory = || {
            use windows_sys::Win32::System::{
                ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
                Threading::GetCurrentProcess,
            };
            let mut m = PROCESS_MEMORY_COUNTERS_EX::default();
            m.cb = std::mem::size_of_val(&m) as u32;
            assert_ne!(
                unsafe {
                    K32GetProcessMemoryInfo(
                        GetCurrentProcess(),
                        (&mut m as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
                        m.cb,
                    )
                },
                0
            );
            (m.PrivateUsage, m.WorkingSetSize)
        };
        let before = memory();
        let started = Instant::now();
        if mode == "copy" {
            let mut paths = Vec::new();
            tree.visit_paths(tree.root.unwrap(), |i, path| {
                if tree.items[i].level < 99
                    && partial.map_or_else(
                        || {
                            options
                                .max_level
                                .is_none_or(|d| d == 0 || tree.items[i].level < d)
                        },
                        |known| known.contains(&i),
                    )
                {
                    paths.push((i, path.to_owned()));
                }
                true
            });
            let proofs = paths
                .iter()
                .filter(|(_, p)| state.stamps.contains_key(p))
                .count();
            let ms = started.elapsed().as_secs_f64() * 1000.;
            let retained = paths.capacity() * std::mem::size_of::<(usize, PathBuf)>()
                + paths.iter().map(|(_, p)| p.capacity()).sum::<usize>();
            let after = memory();
            eprintln!(
                "F10_AUDIT_ALLOC mode=copy paths={} proofs={proofs} list_bytes={retained} private_delta={} working_delta={} elapsed_ms={ms:.3}",
                paths.len(),
                after.0 as i64 - before.0 as i64,
                after.1 as i64 - before.1 as i64
            );
            std::hint::black_box(paths);
        } else {
            assert_eq!(mode, "shared");
            let paths =
                collect_covered_paths(tree, partial, state, &options, None, &cancel).unwrap();
            let proofs = paths.iter().filter(|(_, p)| p.has_proof).count();
            let ms = started.elapsed().as_secs_f64() * 1000.;
            let reused = paths
                .iter()
                .filter(|(_, p)| Arc::strong_count(&p.path) > 1)
                .count();
            let retained = paths.capacity() * std::mem::size_of::<(usize, AuditPath)>()
                + paths
                    .iter()
                    .filter(|(_, p)| Arc::strong_count(&p.path) == 1)
                    .map(|(_, p)| p.path.as_os_str().len() + 2 * std::mem::size_of::<usize>())
                    .sum::<usize>();
            let after = memory();
            eprintln!(
                "F10_AUDIT_ALLOC mode=shared paths={} proofs={proofs} reused={reused} list_bytes={retained} private_delta={} working_delta={} elapsed_ms={ms:.3}",
                paths.len(),
                after.0 as i64 - before.0 as i64,
                after.1 as i64 - before.1 as i64
            );
            std::hint::black_box(paths);
        }
    }

    #[test]
    #[ignore = "owned copy of an actual v3/v4 cache; NDR_F10_QA_COVERAGE points to the copy"]
    fn selected_path_projection_actual_cache_benchmark() {
        let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("cache copy"));
        let cancel = AtomicBool::new(false);
        let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
        let options = ScanOptions {
            show_hidden: data.show_hidden,
            excluded: data.excluded.clone(),
            max_level: data.max_level,
        };
        let root = data.root.clone();
        let restored = decode_payload(fs::read(&old).unwrap(), &root, &options, &cancel).unwrap();
        let file = old.with_extension("coverage-v5");
        assert!(!file.exists());
        let started = Instant::now();
        save(
            &restored.tree,
            restored.partial.as_ref(),
            &restored.state,
            &options,
            &old,
        )
        .unwrap();
        let save_ms = started.elapsed().as_secs_f64() * 1000.0;
        let mut encoder = SaveEncoder::default();
        save_reusing(
            &restored.tree,
            restored.partial.as_ref(),
            &restored.state,
            &options,
            &old,
            &mut encoder,
        )
        .unwrap();
        let manifest_before = fs::read(&file).unwrap();
        for round in 0..3 {
            let plain = || {
                let t = Instant::now();
                save(
                    &restored.tree,
                    restored.partial.as_ref(),
                    &restored.state,
                    &options,
                    &old,
                )
                .unwrap();
                t.elapsed().as_secs_f64() * 1000.
            };
            let mut memo = || {
                let t = Instant::now();
                save_reusing(
                    &restored.tree,
                    restored.partial.as_ref(),
                    &restored.state,
                    &options,
                    &old,
                    &mut encoder,
                )
                .unwrap();
                t.elapsed().as_secs_f64() * 1000.
            };
            let (plain_ms, memo_ms) = if round % 2 == 0 {
                (plain(), memo())
            } else {
                let m = memo();
                (plain(), m)
            };
            assert_eq!(fs::read(&file).unwrap(), manifest_before);
            eprintln!(
                "F10_WIRE_SAVE_AB round={round} reference_ms={plain_ms:.3} cached_ms={memo_ms:.3}"
            );
        }
        let nodes = restored.tree.count();
        let candidate = (0..restored.tree.items.len())
            .rev()
            .find(|&id| {
                let item = &restored.tree.items[id];
                item.level >= 2
                    && item.child.is_some()
                    && restored.tree.children(id).take(32).count() < 32
            })
            .unwrap();
        let target = PathBuf::from(restored.tree.full_path(candidate));
        let expected = restored
            .tree
            .children(candidate)
            .map(|id| restored.tree.items[id].name.clone())
            .collect::<Vec<_>>();
        for _ in 0..3 {
            let start = Instant::now();
            let preview = cached_path_preview(&old, &root, &target, &options, &cancel).unwrap();
            let partial_ms = start.elapsed().as_secs_f64() * 1000.;
            let selected = preview.find_path(&target.to_string_lossy()).unwrap();
            assert_eq!(
                preview
                    .children(selected)
                    .map(|id| preview.items[id].name.clone())
                    .collect::<Vec<_>>(),
                expected
            );
            let start = Instant::now();
            let mut hint_ms = 0.;
            let full = binary::read_segmented(
                &file,
                &root,
                &options,
                &cancel,
                Some(&mut |hint| {
                    hint_ms = start.elapsed().as_secs_f64() * 1000.;
                    assert_eq!(hint.count(), nodes);
                }),
            )
            .unwrap();
            assert_eq!(full.tree.count(), nodes);
            eprintln!(
                "F10_PATH_PROJECTION nodes={nodes} preview_nodes={} partial_ms={partial_ms:.3} full_hint_ms={hint_ms:.3} full_decode_ms={:.3} indexed_save_ms={save_ms:.3} index_bytes={}",
                preview.count(),
                start.elapsed().as_secs_f64() * 1000.,
                fs::metadata(
                    file.with_extension("coverage-v5.parts")
                        .join("topology.idx")
                )
                .unwrap()
                .len()
            );
        }
        fs::remove_file(&file).unwrap();
        chunks::remove_parts(&file);
    }

    #[test]
    fn segmented_stream_hint_is_unverified_until_complete_tail_admission() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let cancel = AtomicBool::new(false);
        let options = ScanOptions::default();
        let mut lines = vec![(true, 0, root.to_string_lossy().into_owned())];
        for i in 0..17_000 {
            lines.push((true, 1, format!("folder-{i:06}")));
        }
        let tree = Tree::from_owned_lines(lines).unwrap();
        let mut state = State::begin(root, &cancel);
        assert!(state.root_identity.is_some());
        // A large proof tail makes this a true split read, without creating
        // thousands of physical directories. This is an admission-only test.
        for i in 0..16_000 {
            state.record(
                root.join(format!("folder-{i:06}")),
                Some(Stamp {
                    parent: MetadataStamp {
                        identity: (1, i, 3),
                        modified: 4,
                        attributes: 16,
                    },
                    children: shared_children::owned(vec![(
                        format!("child-{i:06}-{}", "x".repeat(96)),
                        16,
                    )]),
                }),
            );
        }
        save(&tree, None, &state, &options, &fixture.legacy).unwrap();
        let file = file(&fixture.legacy);
        assert!(chunks::is_manifest(&file));
        let mut hinted = 0;
        let restored = binary::read_segmented(
            &file,
            root,
            &options,
            &cancel,
            Some(&mut |hint| {
                hinted += 1;
                assert_eq!(hint.count(), 17_001);
            }),
        )
        .unwrap();
        assert_eq!(hinted, 1);
        assert_eq!(restored.tree.to_lines(), tree.to_lines());
        assert_eq!(restored.state.stamps.len(), state.stamps.len());
        let mut part_paths = fs::read_dir(file.with_extension("coverage-v5.parts"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "part"))
            .collect::<Vec<_>>();
        assert!(part_paths.len() > 2);
        // Corrupt the final manifest-listed part, not an arbitrary chunk.
        let manifest = fs::read(&file).unwrap();
        let last = manifest.len() - 4 - 32;
        let name = manifest[last..last + 32]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
            + ".part";
        let tail = file.with_extension("coverage-v5.parts").join(name);
        assert!(part_paths.contains(&tail));
        let mut bytes = fs::read(&tail).unwrap();
        bytes[0] ^= 1;
        fs::write(&tail, bytes).unwrap();
        hinted = 0;
        assert!(
            binary::read_segmented(
                &file,
                root,
                &options,
                &cancel,
                Some(&mut |_| { hinted += 1 })
            )
            .is_none()
        );
        assert_eq!(hinted, 1, "valid topology must precede damaged proof tail");
        assert!(decode_snapshot(&fixture.legacy, root, &options, &cancel).is_none());
        part_paths.clear();
    }

    #[test]
    #[ignore = "owned actual cache copy; dense coverage restore, clone and save compatibility"]
    fn actual_partial_coverage_storage_contract() {
        let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
        let cancel = AtomicBool::new(false);
        let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
        let source_complete = data.complete;
        let options = ScanOptions {
            show_hidden: data.show_hidden,
            excluded: data.excluded.clone(),
            max_level: data.max_level,
        };
        let root = data.root.clone();
        let expected: HashSet<_> = data.known.iter().copied().collect();
        let file = old.with_extension("coverage-v5");
        assert!(!file.exists());
        chunks::save(&file, |out| {
            binary::write(out, &binary::view(&data), MAX_BYTES)
        })
        .unwrap();
        let before = chunks::read(&file, &cancel).unwrap();
        drop(data);
        let restored = binary::read_segmented(&file, &root, &options, &cancel, None).unwrap();
        if source_complete {
            // A complete depth-bounded or unlimited source deliberately
            // has no retained partial set. Do not manufacture a claimed
            // memory saving for that case.
            assert!(restored.partial.is_none());
            save(&restored.tree, None, &restored.state, &options, &old).unwrap();
            assert_eq!(chunks::read(&file, &cancel).unwrap(), before);
            let reload = binary::read_segmented(&file, &root, &options, &cancel, None).unwrap();
            assert_eq!(reload.tree.to_lines(), restored.tree.to_lines());
            assert!(reload.partial.is_none());
            assert_eq!(reload.state.stamps.len(), restored.state.stamps.len());
            for (p, stamp) in restored.state.stamps.iter() {
                assert_eq!(reload.state.stamps.get(p), Some(stamp));
            }
            println!(
                "ACTUAL_COVERAGE_COMPLETE nodes={} known={} retained_partial_bytes=0 payload_equal=true",
                restored.tree.count(),
                expected.len()
            );
            fs::remove_file(&file).unwrap();
            chunks::remove_parts(&file);
            return;
        }
        let known = restored.partial.as_ref().unwrap();
        assert_eq!(known.len(), expected.len());
        assert_eq!(known.iter().collect::<HashSet<_>>(), expected);
        let reference_budget = expected.capacity() * 2 * std::mem::size_of::<usize>();
        let compact_budget = known.estimated_bytes();
        let mut clone_times = [Vec::new(), Vec::new()];
        let mut lookup_times = [Vec::new(), Vec::new()];
        for round in 0..5 {
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = Instant::now();
                if mode == 0 {
                    let snapshots: Vec<_> = (0..16).map(|_| expected.clone()).collect();
                    assert!(snapshots.iter().all(|s| s.len() == known.len()));
                    std::hint::black_box(&snapshots);
                } else {
                    let snapshots: Vec<_> = (0..16).map(|_| known.clone()).collect();
                    assert!(snapshots.iter().all(|s| s.len() == known.len()));
                    std::hint::black_box(&snapshots);
                }
                clone_times[mode].push(start.elapsed().as_secs_f64() * 1000.);
                let start = Instant::now();
                let count = (0..restored.tree.items.len())
                    .filter(|i| {
                        if mode == 0 {
                            expected.contains(i)
                        } else {
                            known.contains(i)
                        }
                    })
                    .count();
                lookup_times[mode].push(start.elapsed().as_secs_f64() * 1000.);
                assert_eq!(count, expected.len());
            }
        }
        for group in clone_times.iter_mut().chain(lookup_times.iter_mut()) {
            group.sort_by(f64::total_cmp);
        }
        let snapshot = known.clone();
        let mut changed = snapshot.clone();
        let existing = changed.iter().next().unwrap();
        assert!(changed.remove(&existing));
        assert!(snapshot.contains(&existing));
        assert!(changed.insert(existing));
        assert_eq!(changed, snapshot);
        // Persist the actual restored model through the same production
        // save path and require the exact logical v4 payload bytes. No
        // live filesystem enumeration or proof policy changes.
        save(
            &restored.tree,
            restored.partial.as_ref(),
            &restored.state,
            &options,
            &old,
        )
        .unwrap();
        let after = chunks::read(&file, &cancel).unwrap();
        assert_eq!(after, before);
        let reload = binary::read_segmented(&file, &root, &options, &cancel, None).unwrap();
        assert_eq!(reload.tree.to_lines(), restored.tree.to_lines());
        assert_eq!(reload.partial, restored.partial);
        assert_eq!(reload.state.stamps.len(), restored.state.stamps.len());
        for (p, stamp) in restored.state.stamps.iter() {
            assert_eq!(reload.state.stamps.get(p), Some(stamp));
        }
        println!(
            "ACTUAL_COVERAGE nodes={} known={} prior_budget={reference_budget} compact_budget={compact_budget} clone16_prior_ms={:.3} clone16_compact_ms={:.3} lookup_prior_ms={:.3} lookup_compact_ms={:.3} payload_equal=true",
            restored.tree.count(),
            known.len(),
            clone_times[0][2],
            clone_times[1][2],
            lookup_times[0][2],
            lookup_times[1][2]
        );
        fs::remove_file(&file).unwrap();
        chunks::remove_parts(&file);
    }

    #[test]
    #[ignore = "owned actual cache copy; cold name index variants with identical ordered postings"]
    fn actual_cache_cold_name_index_ab_benchmark() {
        let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
        let cancel = AtomicBool::new(false);
        let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
        let tree = Tree::from_cache_lines(data.lines).unwrap();
        folder_tree::NameIndex::benchmark_cold_build_ab(&tree);
    }

    #[test]
    #[ignore = "owned actual cache copy; same decoded records for fresh page restoration A/B"]
    fn actual_cache_fresh_page_restore_ab_benchmark() {
        let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
        let cancel = AtomicBool::new(false);
        let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
        let records: Vec<(bool, usize, Arc<str>)> = data
            .lines
            .into_iter()
            .map(|(expanded, level, name)| (expanded, level, Arc::from(name)))
            .collect();
        let nodes = records.len();
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..5 {
            let mut trees = [None, None];
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = Instant::now();
                let records = records.iter().cloned().map(Some);
                let tree = if mode == 0 {
                    Tree::from_cache_iter_shared_for_test(records, nodes)
                } else {
                    Tree::from_cache_iter(records, nodes)
                }
                .unwrap();
                let ms = start.elapsed().as_secs_f64() * 1000.;
                times[mode].push(ms);
                println!(
                    "ACTUAL_FRESH_RESTORE nodes={nodes} mode={mode} round={round} ms={ms:.3} resident={}",
                    tree.estimated_bytes()
                );
                trees[mode] = Some(tree);
            }
            let a = trees[0].as_ref().unwrap();
            let b = trees[1].as_ref().unwrap();
            assert!(a.same_membership(b));
            assert_eq!(a.items, b.items);
            assert_eq!(a.row_starts, b.row_starts);
            assert_eq!(a.last, b.last);
            assert_eq!(a.max_level, b.max_level);
            assert!(b.estimated_bytes() <= a.estimated_bytes());
        }
        for group in &mut times {
            group.sort_by(f64::total_cmp);
        }
        println!(
            "ACTUAL_FRESH_RESTORE_MEDIAN nodes={nodes} shared_ms={:.3} fresh_ms={:.3}",
            times[0][2], times[1][2]
        );
    }

    #[test]
    #[ignore = "owned actual cache copy; prior versus optimized segmented proof restoration"]
    fn segmented_proof_restore_actual_ab_benchmark() {
        segmented_proof_restore_actual_ab(false);
    }

    #[test]
    #[ignore = "owned actual cache copy; redundant proof path validation A/B"]
    fn segmented_admitted_path_restore_actual_ab_benchmark() {
        segmented_proof_restore_actual_ab(true);
    }

    fn segmented_proof_restore_actual_ab(admitted: bool) {
        let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
        let cancel = AtomicBool::new(false);
        let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
        let options = ScanOptions {
            show_hidden: data.show_hidden,
            excluded: data.excluded.clone(),
            max_level: data.max_level,
        };
        let root = data.root.clone();
        let nodes = data.lines.len();
        let proofs = data.stamps.len();
        let known = data.known.len();
        let file = old.with_extension("coverage-v5");
        assert!(!file.exists());
        chunks::save(&file, |w| binary::write(w, &binary::view(&data), MAX_BYTES)).unwrap();
        drop(data);
        let mut times = [Vec::new(), Vec::new()];
        let mut hints = [Vec::new(), Vec::new()];
        for round in 0..5 {
            let mut results = [None, None];
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let t = Instant::now();
                let mut hint_ms = 0.;
                results[mode] = binary::with_legacy_proof_restore(!admitted && mode == 0, || {
                    binary::with_rechecked_proof_path(admitted && mode == 0, || {
                        binary::read_segmented(
                            &file,
                            &root,
                            &options,
                            &cancel,
                            Some(&mut |tree| {
                                hint_ms = t.elapsed().as_secs_f64() * 1000.;
                                assert_eq!(tree.count(), nodes);
                            }),
                        )
                    })
                });
                let ms = t.elapsed().as_secs_f64() * 1000.;
                times[mode].push(ms);
                hints[mode].push(hint_ms);
                let restored = results[mode].as_ref().unwrap();
                assert_eq!(restored.tree.count(), nodes);
                assert_eq!(restored.state.stamps.len(), proofs);
                println!(
                    "F10_PROOF_RESTORE_AB admitted={admitted} round={round} mode={mode} nodes={nodes} proofs={proofs} known={known} hint_ms={hint_ms:.3} total_ms={ms:.3} retained_proof_budget={} table_capacity={}",
                    restored.state.estimated_bytes(),
                    restored.state.stamps.capacity()
                );
            }
            let a = results[0].take().unwrap();
            let b = results[1].take().unwrap();
            assert_eq!(a.tree.to_lines(), b.tree.to_lines());
            assert_eq!(a.partial, b.partial);
            assert_eq!(a.state.root_identity, b.state.root_identity);
            assert_eq!(a.state.cursor, b.state.cursor);
            assert_eq!(a.state.estimated_bytes(), b.state.estimated_bytes());
            for (path, stamp) in a.state.stamps.iter() {
                assert_eq!(b.state.stamps.get(path), Some(stamp));
            }
        }
        for group in times.iter_mut().chain(hints.iter_mut()) {
            group.sort_by(f64::total_cmp);
        }
        println!(
            "F10_PROOF_RESTORE_MEDIAN admitted={admitted} prior_ms={:.3} optimized_ms={:.3} prior_hint_ms={:.3} optimized_hint_ms={:.3} prior_coverage_bytes={} compact_coverage_bytes={}",
            times[0][2],
            times[1][2],
            hints[0][2],
            hints[1][2],
            known * std::mem::size_of::<usize>(),
            nodes.div_ceil(64) * 8
        );
        fs::remove_file(&file).unwrap();
        chunks::remove_parts(&file);
    }

    #[test]
    #[ignore = "owned copy of an actual v3/v4 cache; NDR_F10_QA_COVERAGE points to the copy"]
    fn segmented_stream_actual_cache_benchmark() {
        let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("cache copy"));
        let cancel = AtomicBool::new(false);
        let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
        let options = ScanOptions {
            show_hidden: data.show_hidden,
            excluded: data.excluded.clone(),
            max_level: data.max_level,
        };
        let root = data.root.clone();
        let nodes = data.lines.len();
        let proofs = data.stamps.len();
        let file = old.with_extension("coverage-v5");
        assert!(!file.exists());
        chunks::save(&file, |w| binary::write(w, &binary::view(&data), MAX_BYTES)).unwrap();
        drop(data);
        for i in 0..3 {
            let reference = || {
                let t = Instant::now();
                let data = decode_payload(
                    chunks::read(&file, &cancel).unwrap(),
                    &root,
                    &options,
                    &cancel,
                )
                .unwrap();
                (data, t.elapsed().as_secs_f64() * 1000.)
            };
            let streaming = || {
                let t = Instant::now();
                let mut hint_ms = 0.;
                let data = binary::read_segmented(
                    &file,
                    &root,
                    &options,
                    &cancel,
                    Some(&mut |hint| {
                        hint_ms = t.elapsed().as_secs_f64() * 1000.;
                        assert_eq!(hint.count(), nodes);
                    }),
                )
                .unwrap();
                (data, t.elapsed().as_secs_f64() * 1000., hint_ms)
            };
            let (a, b) = if i % 2 == 0 {
                (reference(), streaming())
            } else {
                let b = streaming();
                (reference(), b)
            };
            assert_eq!(a.0.tree.to_lines(), b.0.tree.to_lines());
            assert_eq!(a.0.partial, b.0.partial);
            assert_eq!(a.0.state.stamps.len(), proofs);
            assert_eq!(b.0.state.stamps.len(), proofs);
            eprintln!(
                "F10_STREAM_AB nodes={nodes} proofs={proofs} reference_ms={:.3} stream_total_ms={:.3} hint_ms={:.3}",
                a.1, b.1, b.2
            );
        }
        fs::remove_file(&file).unwrap();
        chunks::remove_parts(&file);
    }

    #[test]
    #[ignore = "owned actual cache copy; compare native row table encoding with final projection wire reuse"]
    fn actual_projection_wire_reuse_ab_benchmark() {
        let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
        let cancel = AtomicBool::new(false);
        let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
        projection::benchmark_wire_reuse(&data.lines);
    }

    #[test]
    #[ignore = "owned actual cache copy; compare regular chunking with authenticated prior-part reuse"]
    fn actual_direct_part_reuse_ab_benchmark() {
        let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
        let cancel = AtomicBool::new(false);
        let mut data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
        let nodes = data.lines.len();
        let proof_count = data.stamps.len();
        let paths = [
            old.with_extension("prior.coverage-v5"),
            old.with_extension("direct.coverage-v5"),
        ];
        assert!(paths.iter().all(|p| !p.exists()));
        let mut times: [[Vec<f64>; 2]; 2] =
            std::array::from_fn(|_| std::array::from_fn(|_| Vec::new()));
        // Initial generation, then alternating proof-only changes and no-op
        // saves. Generate the exact logical bytes outside the timed region.
        for round in 0..15 {
            if round > 0 && round % 2 == 0 {
                let middle = proof_count / 2;
                data.stamps[middle].1.parent.modified ^= 1;
            }
            let mut payload = Vec::new();
            binary::write(&mut payload, &binary::view(&data), MAX_BYTES).unwrap();
            let mut results = [None, None];
            for mode in if (round / 2) % 2 == 0 { [0, 1] } else { [1, 0] } {
                let t = Instant::now();
                let written = chunks::save_indexed_using(
                    &paths[mode],
                    |w| {
                        for part in payload.chunks(64 * 1024) {
                            w.write_all(part)?;
                        }
                        Ok(None)
                    },
                    mode == 1,
                )
                .unwrap();
                let ms = t.elapsed().as_secs_f64() * 1000.;
                if round != 0 {
                    times[mode][round % 2].push(ms);
                }
                println!(
                    "F10_DIRECT_PART_AB nodes={nodes} round={round} mode={mode} ms={ms:.3} new_bytes={} reused={}/{} direct={}",
                    written.bytes, written.reused, written.parts, written.direct_reused
                );
                assert_eq!(chunks::read(&paths[mode], &cancel).unwrap(), payload);
                results[mode] = Some(written);
            }
            let a = results[0].as_ref().unwrap();
            let b = results[1].as_ref().unwrap();
            assert_eq!(
                (a.bytes, a.reused, a.parts, a.manifest_changed),
                (b.bytes, b.reused, b.parts, b.manifest_changed)
            );
            assert_eq!(fs::read(&paths[0]).unwrap(), fs::read(&paths[1]).unwrap());
            if round > 0 && round % 2 != 0 {
                assert_eq!(b.direct_reused, b.parts - 1);
                assert_eq!(b.bytes, 0);
            }
        }
        for metrics in &mut times {
            for values in metrics {
                values.sort_by(f64::total_cmp);
            }
        }
        println!(
            "F10_DIRECT_PART_MEDIAN nodes={nodes} proofs={proof_count} prior_delta_ms={:.3} new_delta_ms={:.3} prior_noop_ms={:.3} new_noop_ms={:.3}",
            times[0][0][3], times[1][0][3], times[0][1][3], times[1][1][3]
        );
        for path in paths {
            fs::remove_file(&path).unwrap();
            chunks::remove_parts(&path);
        }
    }

    #[test]
    #[ignore = "owned copy of an actual v3/v4 cache; NDR_F10_QA_COVERAGE points to the copy"]
    fn segmented_actual_cache_delta_benchmark() {
        let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("cache copy"));
        let cancel = AtomicBool::new(false);
        let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
        let options = ScanOptions {
            show_hidden: data.show_hidden,
            excluded: data.excluded.clone(),
            max_level: data.max_level,
        };
        let root = data.root.clone();
        let nodes = data.lines.len();
        let proofs = data.stamps.len();
        let mut view = binary::view(&data);
        let path = old.with_extension("coverage-v5");
        assert!(!path.exists());
        let t = Instant::now();
        let first = chunks::save(&path, |w| binary::write(w, &view, MAX_BYTES)).unwrap();
        let first_ms = t.elapsed().as_secs_f64() * 1000.;
        let bytes = chunks::read(&path, &cancel).unwrap();
        let decoded = decode_payload(bytes.clone(), &root, &options, &cancel).unwrap();
        assert_eq!(decoded.tree.count(), nodes);
        assert_eq!(decoded.state.stamps.len(), proofs);
        let t = Instant::now();
        let noop = chunks::save(&path, |w| binary::write(w, &view, MAX_BYTES)).unwrap();
        let noop_ms = t.elapsed().as_secs_f64() * 1000.;
        assert_eq!(noop.bytes, 0);
        assert!(!noop.manifest_changed);
        assert_eq!(noop.reused, first.parts);
        let middle = view.lines.len() / 2;
        view.lines[middle].0 = !view.lines[middle].0;
        let t = Instant::now();
        let delta = chunks::save(&path, |w| binary::write(w, &view, MAX_BYTES)).unwrap();
        let delta_ms = t.elapsed().as_secs_f64() * 1000.;
        assert!(delta.bytes < first.bytes / 3, "{delta:?}");
        let payload = chunks::read(&path, &cancel).unwrap();
        let mut expected = Vec::new();
        binary::write(&mut expected, &view, MAX_BYTES).unwrap();
        assert_eq!(payload, expected);
        let t = Instant::now();
        for _ in 0..1000 {
            std::hint::black_box(decoded.tree.clone());
        }
        let tree_us = t.elapsed().as_secs_f64() * 1000.;
        let t = Instant::now();
        for _ in 0..1000 {
            std::hint::black_box(decoded.state.clone());
        }
        let proof_us = t.elapsed().as_secs_f64() * 1000.;
        eprintln!(
            "F10_SEGMENT_AB nodes={nodes} proofs={proofs} bytes={} first_ms={first_ms:.3} noop_ms={noop_ms:.3} delta_ms={delta_ms:.3} changed_bytes={} reused={}/{} tree_clone_us={tree_us:.3} proof_clone_us={proof_us:.3}",
            first.bytes, delta.bytes, delta.reused, delta.parts
        );
        // All writes and cleanup stay under the explicitly supplied owned copy.
        fs::remove_file(&path).unwrap();
        chunks::remove_parts(&path);
    }

    #[test]
    #[ignore = "owned copy of an actual v3 cache; NDR_F10_QA_COVERAGE points to the copy"]
    fn binary_vs_json_actual_cache_benchmark() {
        let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("cache copy"));
        assert_eq!(old.extension().unwrap(), "coverage-v3");
        let old_bytes = fs::read(&old).unwrap();
        let cancel = AtomicBool::new(false);
        let data = binary::read_compatible(&old_bytes, &cancel).unwrap();
        let root = data.root.clone();
        let options = ScanOptions {
            show_hidden: data.show_hidden,
            excluded: data.excluded.clone(),
            max_level: data.max_level,
        };
        let nodes = data.lines.len();
        let proofs = data.stamps.len();
        let legacy = old.with_extension("xcd");
        let new = file(&legacy);
        assert!(!new.exists());
        let started = Instant::now();
        let mut bytes = Vec::new();
        binary::write(&mut bytes, &binary::view(&data), MAX_BYTES).unwrap();
        let binary_bytes = bytes.len();
        fs::write(&new, &bytes).unwrap();
        let encode_ms = started.elapsed().as_secs_f64() * 1000.;
        let parsed = binary::read_compatible(&bytes, &cancel).unwrap();
        assert_eq!(
            serde_json::to_vec(&parsed).unwrap(),
            serde_json::to_vec(&data).unwrap()
        );
        drop((bytes, parsed, data));
        let old_only = old.with_file_name(format!(
            "legacy-only-{}",
            old.file_name().unwrap().to_string_lossy()
        ));
        fs::copy(&old, &old_only).unwrap();
        let old_base = old_only.with_extension("xcd");
        let mut times = Vec::new();
        for trial in 0..3 {
            let decode = |path: &Path| {
                let t = Instant::now();
                let result = decode_snapshot(path, &root, &options, &cancel).unwrap();
                (result, t.elapsed().as_secs_f64() * 1000.)
            };
            let (a, b) = if trial % 2 == 0 {
                (decode(&old_base), decode(&legacy))
            } else {
                let b = decode(&legacy);
                (decode(&old_base), b)
            };
            assert_eq!(a.0.tree.to_lines(), b.0.tree.to_lines());
            assert_eq!(a.0.partial, b.0.partial);
            assert_eq!(a.0.state.cursor, b.0.state.cursor);
            assert_eq!(a.0.state.stamps.len(), b.0.state.stamps.len());
            let start = Instant::now();
            let cloned = b.0.tree.clone();
            let tree_clone = start.elapsed().as_secs_f64() * 1000.;
            let start = Instant::now();
            let state_clone = b.0.state.clone();
            let proof_clone = start.elapsed().as_secs_f64() * 1000.;
            assert!(cloned.same_membership(&b.0.tree));
            assert_eq!(state_clone.stamps.len(), b.0.state.stamps.len());
            eprintln!(
                "F10_BINARY_AB nodes={nodes} proofs={proofs} json_bytes={} binary_bytes={binary_bytes} json_ms={:.3} binary_ms={:.3} tree_clone_ms={tree_clone:.3} proof_clone_ms={proof_clone:.3} encode_ms={encode_ms:.3}",
                old_bytes.len(),
                a.1,
                b.1
            );
            times.push((a.1, b.1));
        }
        fs::remove_file(old_only).unwrap();
        fs::remove_file(new).unwrap();
    }

    #[test]
    #[ignore = "read-only user-authorized existing cache benchmark; NDR_F10_QA_COVERAGE points to a copy"]
    fn actual_large_cache_hint_and_validation_benchmark() {
        let file = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("cache copy"));
        let data: Disk =
            binary::read_compatible(&fs::read(&file).unwrap(), &AtomicBool::new(false)).unwrap();
        let root = data.root.clone();
        let options = ScanOptions {
            show_hidden: data.show_hidden,
            excluded: data.excluded.clone(),
            max_level: data.max_level,
        };
        let total = data.lines.len();
        let proofs = data.stamps.len();
        drop(data);
        assert!(
            file.extension()
                .is_some_and(|ext| ext == "coverage-v3" || ext == "coverage-v4")
        );
        let legacy = file.with_extension("xcd");
        let cancel = AtomicBool::new(false);
        let start = Instant::now();
        let mut hint_ms = 0.;
        let mut hint_nodes = 0;
        let restored = load_with_hint(&legacy, &root, &options, &cancel, &mut |tree| {
            hint_ms = start.elapsed().as_secs_f64() * 1000.;
            hint_nodes = tree.count();
            eprintln!("F10_ACTUAL_HINT nodes={hint_nodes} elapsed_ms={hint_ms:.3}");
        })
        .expect("valid cache");
        assert_eq!(hint_nodes, total);
        eprintln!(
            "F10_ACTUAL_CACHE nodes={total} proofs={proofs} hint_ms={hint_ms:.3} validate_total_ms={:.3} checked={} enumerated={} metadata={} complete={}",
            start.elapsed().as_secs_f64() * 1000.,
            restored.state.stats.checked,
            restored.state.stats.enumerated,
            restored.state.stats.metadata_checks,
            restored.partial.is_none()
        );
    }

    #[test]
    fn retired_privileged_cache_rejected_without_exposing_hint_and_normal_cache_survives() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        fs::create_dir(root.join("folder")).unwrap();
        let (tree, state) = build_fresh(root, &options, &cancel, &mut |_| {}).unwrap();
        save(&tree, None, &state, &options, &fixture.legacy).unwrap();
        let cache = file(&fixture.legacy);
        let original = fs::read(&cache).unwrap();
        let mut disk: Disk = binary::read_compatible(&original, &cancel).unwrap();
        assert!(!disk.legacy_privileged_index);
        disk.legacy_privileged_index = true;
        let retired = serde_json::to_vec(&disk).unwrap();
        fs::write(&cache, &retired).unwrap();
        assert!(
            load_with_hint(&fixture.legacy, root, &options, &cancel, &mut |_| panic!(
                "privileged hint leaked"
            ))
            .is_none()
        );
        assert_eq!(fs::read(&cache).unwrap(), retired);
        // A newly verified ordinary tree can replace the retired snapshot.
        save(&tree, None, &state, &options, &fixture.legacy).unwrap();
        let restored = load(&fixture.legacy, root, &options, &cancel).unwrap();
        assert_eq!(restored.tree.to_lines(), tree.to_lines());
        let mut old =
            serde_json::to_value(binary::read_compatible(&original, &cancel).unwrap()).unwrap();
        old.as_object_mut().unwrap().remove("mft");
        fs::write(&cache, serde_json::to_vec(&old).unwrap()).unwrap();
        assert!(load(&fixture.legacy, root, &options, &cancel).is_some());
    }

    #[test]
    fn large_coverage_is_independent_of_native_proof_limit() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let options = ScanOptions::default();
        let mut lines = vec![(true, 0, root.to_string_lossy().into_owned())];
        lines.extend((0..70_000).map(|n| (true, 1, format!("folder-{n:06}"))));
        let tree = Tree::from_owned_lines(lines).unwrap();
        save(&tree, None, &State::default(), &options, &fixture.legacy).unwrap();
        let parsed: Disk = binary::read_compatible(
            &read_payload(&file(&fixture.legacy), &AtomicBool::new(false)).unwrap(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(chunks::is_manifest(&file(&fixture.legacy)));
        assert!(parsed.complete);
        assert_eq!(parsed.lines.len(), 70_001);
        assert_eq!(parsed.known.len(), 70_001);
        assert!(parsed.stamps.is_empty());
    }

    #[test]
    fn cached_search_hint_precedes_reconciliation_and_never_authorizes_stale_membership() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        let old = root.join("old-needle");
        fs::create_dir(&old).unwrap();
        let (tree, state) = build_fresh(root, &options, &cancel, &mut |_| {}).unwrap();
        save(&tree, None, &state, &options, &fixture.legacy).unwrap();
        fs::remove_dir(&old).unwrap();
        fs::create_dir(root.join("new-needle")).unwrap();
        let mut hinted = false;
        let restored = load_with_hint(&fixture.legacy, root, &options, &cancel, &mut |cached| {
            hinted = true;
            assert!(cached.find_path(&old.to_string_lossy()).is_some());
        })
        .unwrap();
        assert!(hinted);
        assert!(restored.tree.find_path(&old.to_string_lossy()).is_none());
        assert!(
            restored
                .tree
                .find_path(&root.join("new-needle").to_string_lossy())
                .is_some()
        );
    }

    #[test]
    fn completed_preview_does_not_repeat_its_verified_parents() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        fs::create_dir_all(root.join("a").join("child")).unwrap();
        fs::create_dir_all(root.join("b").join("leaf")).unwrap();
        let (mut tree, mut known, mut state) = fixture.seed();
        let initial = known.len();
        let mut reads = Vec::new();
        complete_coverage(
            &mut tree,
            &mut known,
            &mut state,
            root,
            &options,
            &cancel,
            &mut |p| reads.push(p.to_owned()),
        )
        .unwrap();
        assert_eq!(initial, 1);
        assert_eq!(known.len(), 5);
        assert_eq!(reads.len(), 4);
        assert!(!reads.iter().any(|p| p == root));
        assert_eq!(tree.count(), 5);
    }

    #[test]
    fn fresh_build_records_full_coverage_in_one_walk_and_roundtrips() {
        let fixture = Fixture::new();
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        fs::create_dir_all(
            fixture
                .root
                .join("one")
                .join("two")
                .join("three")
                .join("four"),
        )
        .unwrap();
        let mut visited = Vec::new();
        let (tree, state) = build_fresh(&fixture.root, &options, &cancel, &mut |p| {
            visited.push(p.to_owned())
        })
        .unwrap();
        assert_eq!(visited.len(), 5);
        assert_eq!(state.stamps.len(), 5);
        assert!(
            tree.items
                .iter()
                .all(|item| item.expanded == (item.level <= 3))
        );
        save(&tree, None, &state, &options, &fixture.legacy).unwrap();
        let restored = load(&fixture.legacy, &fixture.root, &options, &cancel).unwrap();
        assert!(restored.partial.is_none());
        assert_eq!(restored.tree.to_lines(), tree.to_lines());
        assert_eq!(restored.state.stats.enumerated, 0);
    }

    #[test]
    #[ignore = "Owned 10101 physical directories: full proof build, cache storage/parse costs, exact changed-branch fallback and fresh-reference comparison"]
    fn persistent_ten_thousand_directory_scale_and_storage() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        for branch in 0..100 {
            for leaf in 0..100 {
                fs::create_dir_all(
                    root.join(format!("branch-{branch:03}"))
                        .join(format!("leaf-{leaf:03}")),
                )
                .unwrap();
            }
        }
        let mut reads = 0usize;
        let started = Instant::now();
        let (tree, mut state) = build_fresh(root, &options, &cancel, &mut |_| reads += 1).unwrap();
        let build_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(tree.count(), 10_101);
        assert_eq!(reads, 10_101);
        assert_eq!(state.stamps.len(), 10_101);
        let proof_bytes = state.estimated_bytes();
        assert!(proof_bytes <= MAX_PROOF_BYTES);
        // Deliberately exercise the standard-user/no-journal fallback on any
        // local test volume. No journal or volume configuration is modified.
        state.cursor = None;
        let started = Instant::now();
        save(&tree, None, &state, &options, &fixture.legacy).unwrap();
        let save_ms = started.elapsed().as_secs_f64() * 1000.0;
        drop((tree, state));
        let bytes = fs::read(file(&fixture.legacy)).unwrap();
        let serialized_bytes = bytes.len();
        assert!(serialized_bytes <= MAX_BYTES);
        let started = Instant::now();
        let parsed: Disk = binary::read_compatible(&bytes, &cancel).unwrap();
        let parse_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(parsed.lines.len(), 10_101);
        assert_eq!(parsed.known.len(), 10_101);
        assert_eq!(parsed.stamps.len(), 10_101);
        drop((parsed, bytes));
        for branch in (0..100).step_by(10) {
            fs::create_dir(root.join(format!("branch-{branch:03}")).join("new-child")).unwrap();
        }
        let started = Instant::now();
        let restored = load(&fixture.legacy, root, &options, &cancel).unwrap();
        let restart_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert!(!restored.state.stats.journal);
        assert_eq!(restored.state.stats.checked, 10_101);
        if restored.state.stats.enumerated != 10 {
            // Preserve reasons before the fixture is dropped. An unexpected
            // read count alone cannot distinguish changed metadata, missing
            // access proofs and a reconciliation defect. Collect diagnostics
            // only on failure so the normal benchmark adds no extra reads.
            let saved: Disk =
                binary::read_compatible(&fs::read(file(&fixture.legacy)).unwrap(), &cancel)
                    .unwrap();
            let mut mismatches = std::collections::BTreeMap::<&str, usize>::new();
            let mut samples = Vec::new();
            for (path, stamp) in saved.stamps {
                let current = MetadataStamp::read(&path);
                let reason = match current.as_ref() {
                    None => Some("current_proof_unavailable"),
                    Some(now) if now.identity != stamp.parent.identity => Some("identity_changed"),
                    Some(now) if now.attributes != stamp.parent.attributes => {
                        Some("attributes_changed")
                    }
                    Some(now) if now.modified != stamp.parent.modified => Some("modified_changed"),
                    _ => None,
                };
                if let Some(reason) = reason {
                    *mismatches.entry(reason).or_default() += 1;
                    if samples.len() < 12 {
                        samples.push(serde_json::json!({"path":path.strip_prefix(root).unwrap_or(&path),"reason":reason,"before":stamp.parent,"after":current}));
                    }
                }
            }
            eprintln!(
                "NDR unexpected fallback enumeration diagnostics: {}",
                serde_json::json!({"enumerated":restored.state.stats.enumerated,"changed":restored.state.stats.changed,"unreadable":restored.state.stats.unreadable,"post_refresh_stamp_mismatches":mismatches,"samples":samples})
            );
        }
        assert_eq!(restored.tree.count(), 10_111);
        assert!(restored.partial.is_some());
        let mut reference_reads = 1usize;
        let started = Instant::now();
        let reference =
            folder_tree::build_checked(root, &options, &cancel, &mut |_| reference_reads += 1)
                .unwrap();
        let reference_ms = started.elapsed().as_secs_f64() * 1000.0;
        let membership = |tree: &Tree| {
            tree.to_lines()
                .into_iter()
                .map(|(_, level, name)| (level, name))
                .collect::<Vec<_>>()
        };
        assert_eq!(membership(&restored.tree), membership(&reference));
        assert_eq!(reference_reads, 10_111);
        eprintln!(
            "NDR 10101-directory physical scale/storage: {}",
            serde_json::json!({
            "initial_directories":reads,"full_proof_build_ms":build_ms,"proof_memory_estimate_bytes":proof_bytes,
            "serialized_bytes":serialized_bytes,"save_ms":save_ms,"parse_only_ms":parse_ms,
            "fallback_restart_ms":restart_ms,"metadata_observations":restored.state.stats.metadata_checks,
            "changed_parent_enumerations":restored.state.stats.enumerated,"final_directories":restored.tree.count(),
            "reference_reads":reference_reads,"reference_ms":reference_ms,"exact_membership_match":true,
            "note":"Single owned debug fixture; parse measurement warms the cache file. Explicit full reference omits durable proof collection."})
        );
        // Establish exact membership and retain its evidence even when a
        // performance assertion fails. Do not silently weaken the target.
        assert_eq!(restored.state.stats.enumerated, 10);
        assert_eq!(restored.state.stats.changed, 10);
        assert_eq!(restored.state.stats.metadata_checks, 10_101);
    }

    #[test]
    #[ignore = "Owned 1153-directory journal and fallback restart benchmark; records metadata checks separately from enumeration"]
    fn persistent_fallback_restart_benchmark() {
        let fixture = Fixture::new();
        let root = &fixture.root;
        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        for branch in 0..128 {
            for child in 0..8 {
                fs::create_dir_all(
                    root.join(format!("branch-{branch:03}"))
                        .join(format!("leaf-{child:02}")),
                )
                .unwrap();
            }
        }
        let mut build_reads = 0usize;
        let build_started = Instant::now();
        let (tree, mut state) =
            build_fresh(root, &options, &cancel, &mut |_| build_reads += 1).unwrap();
        let build_ms = build_started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(tree.count(), 1153);
        assert_eq!(build_reads, 1153);
        let journal_legacy = fixture.legacy.with_file_name("journal-restart.cache");
        let saved_journal_cursor = state.cursor.is_some();
        save(&tree, None, &state, &options, &journal_legacy).unwrap();
        state.cursor = None;
        save(&tree, None, &state, &options, &fixture.legacy).unwrap();
        let proof_bytes = state.estimated_bytes();
        drop((tree, state));
        for branch in (0..128).step_by(32) {
            fs::create_dir(root.join(format!("branch-{branch:03}")).join("new")).unwrap();
        }
        let journal_restarted = Instant::now();
        let journal_restored = load(&journal_legacy, root, &options, &cancel).unwrap();
        let journal_restart_ms = journal_restarted.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(journal_restored.state.stats.checked, 1153);
        assert_eq!(journal_restored.state.stats.enumerated, 4);
        assert_eq!(journal_restored.state.stats.changed, 4);
        assert_eq!(journal_restored.tree.count(), 1157);
        assert!(journal_restored.partial.is_some());
        let restarted = Instant::now();
        let restored = load(&fixture.legacy, root, &options, &cancel).unwrap();
        let restart_ms = restarted.elapsed().as_secs_f64() * 1000.0;
        assert!(!restored.state.stats.journal);
        assert_eq!(restored.state.stats.checked, 1153);
        assert_eq!(restored.state.stats.enumerated, 4);
        assert_eq!(restored.state.stats.changed, 4);
        assert_eq!(restored.tree.count(), 1157);
        assert!(restored.partial.is_some());
        let mut full_reads = 1usize;
        let full_started = Instant::now();
        let full =
            folder_tree::build_checked(root, &options, &cancel, &mut |_| full_reads += 1).unwrap();
        let full_ms = full_started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(full.count(), restored.tree.count());
        let membership = |tree: &Tree| {
            tree.to_lines()
                .into_iter()
                .map(|(_, level, name)| (level, name))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            membership(&restored.tree),
            membership(&full),
            "incremental restart changed directory names or hierarchy"
        );
        assert_eq!(
            membership(&journal_restored.tree),
            membership(&full),
            "journal restart changed directory names or hierarchy"
        );
        eprintln!(
            "NDR restart journal benchmark: cursor_available={}, journal={}, cached parents {}, metadata observations {}, enumerated {}, changed {}, restart {:.3} ms; fresh reference {} reads / {:.3} ms. Sequential single debug fixture; journal replay still validates cached parents.",
            saved_journal_cursor,
            journal_restored.state.stats.journal,
            journal_restored.state.stats.checked,
            journal_restored.state.stats.metadata_checks,
            journal_restored.state.stats.enumerated,
            journal_restored.state.stats.changed,
            journal_restart_ms,
            full_reads,
            full_ms
        );
        eprintln!(
            "NDR restart fallback benchmark: initial {} dirs / {:.3} ms; cached parents {}, metadata observations {}, enumerated {}, changed {}, restart {:.3} ms; fresh reference {} reads / {:.3} ms; retained proof {} bytes. Single debug fixture; metadata checks remain O(cached directories/children).",
            build_reads,
            build_ms,
            restored.state.stats.checked,
            restored.state.stats.metadata_checks,
            restored.state.stats.enumerated,
            restored.state.stats.changed,
            restart_ms,
            full_reads,
            full_ms,
            proof_bytes
        );
    }
}
