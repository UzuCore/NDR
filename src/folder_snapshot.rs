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

const BRANCH_READ_ATTEMPTS: usize = 4;

#[derive(Debug)]
enum BranchRead {
    Stable(Branch),
    /// A change was observed between the two directory stamps. The partial
    /// name list is deliberately discarded; the caller must not publish it.
    Retry,
}

fn read_branch_once(
    path: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    fresh: bool,
    after_read: &mut dyn FnMut(&Path),
) -> Option<BranchRead> {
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
    after_read(path);
    let after = branch_stamp(path, local)?;
    if before != after {
        return (!cancel.load(Ordering::Relaxed)).then_some(BranchRead::Retry);
    }
    let names = folder_tree::names_from_directories(path, options, &raw)?;
    let proof_bytes = raw.iter().fold(
        path.as_os_str().len().saturating_mul(2).saturating_add(128),
        |bytes, d| {
            bytes
                .saturating_add(d.name.len())
                .saturating_add(std::mem::size_of::<(String, u32)>())
        },
    );
    let stamp = if proof_bytes <= MAX_STAMP_BYTES && local && before.is_some() {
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
    Some(BranchRead::Stable((names, stamp)))
}

fn read_branch_with_hook(
    path: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    fresh: bool,
    after_read: &mut dyn FnMut(&Path),
) -> Option<BranchRead> {
    for attempt in 0..BRANCH_READ_ATTEMPTS {
        let result = read_branch_once(path, options, cancel, fresh, after_read)?;
        match result {
            BranchRead::Retry if attempt + 1 < BRANCH_READ_ATTEMPTS => {
                crate::fsops::check_cancel(cancel).ok()?;
            }
            result => return Some(result),
        }
    }
    None
}

fn read_branch_result(
    path: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    fresh: bool,
) -> Option<BranchRead> {
    let mut no_hook = |_: &Path| {};
    read_branch_with_hook(path, options, cancel, fresh, &mut no_hook)
}

/// A single shared raw directory observation supplies both the filtered
/// F10 names and the restart proof. Failed/cancelled/unstable reads publish
/// neither.
pub fn read_branch(
    path: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    fresh: bool,
) -> Option<(Vec<String>, Option<Stamp>)> {
    match read_branch_result(path, options, cancel, fresh)? {
        BranchRead::Stable(branch) => Some(branch),
        BranchRead::Retry => None,
    }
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
fn same_snapshot_root(stored: &Path, root: &Path) -> bool {
    if stored == root {
        return true;
    }
    let normalize = |path: &Path| {
        let text = path.to_string_lossy().into_owned();
        if text.len() > 3 {
            text.trim_end_matches(['\\', '/']).to_owned()
        } else {
            text
        }
    };
    let stored_text = normalize(stored);
    let root_text = normalize(root);
    if stored_text == root_text {
        return true;
    }
    if !crate::names::equals_ignore_case(&stored_text, &root_text) {
        return false;
    }
    // Same spelling under case-insensitive rules. Resolve existing paths so
    // case-sensitive NTFS siblings remain distinct while drive-letter/folder
    // casing differences still reuse the same snapshot.
    match (fs::canonicalize(stored), fs::canonicalize(root)) {
        (Ok(a), Ok(b)) => a == b,
        _ => true,
    }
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
        || !same_snapshot_root(&data.root, root)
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
                match result {
                    Some(BranchRead::Stable((names, stamp))) => {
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
                    }
                    // The branch changed while it was being read. Abort this
                    // worker result instead of publishing a partial name list
                    // or weakening the previously verified model.
                    Some(BranchRead::Retry) => return None,
                    None => {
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
            .is_some_and(|i| same_snapshot_root(Path::new(tree.items[i].name.as_ref()), root))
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
            .is_some_and(|i| same_snapshot_root(Path::new(tree.items[i].name.as_ref()), root))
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
                Some(BranchRead::Stable((names, stamp))) => {
                    let changed = tree.reconcile_children(i, names)?;
                    if changed && let Some(stats) = refresh_stats.as_deref_mut() {
                        stats.changed += 1;
                    }
                    state.record(path, stamp);
                    known.insert(i);
                }
                // The directory changed while its children were read.
                // Leaving the branch unverified and aborting keeps the
                // previous complete snapshot authoritative.
                Some(BranchRead::Retry) => return None,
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
    rx: std::sync::mpsc::Receiver<Option<BranchRead>>,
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
                            .send(read_branch_result(&path, options, cancel, fresh))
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
) -> Option<[Option<BranchRead>; 4]> {
    if batch.is_empty() || batch.len() > 4 || cancel.load(Ordering::Relaxed) {
        return None;
    }
    let helpers = (batch.len() - 1).min(workers.len());
    for (worker, (_, path)) in workers.iter().zip(batch.iter().skip(1)).take(helpers) {
        worker.tx.send(path.clone()).ok()?;
    }
    let mut results: [Option<BranchRead>; 4] = std::array::from_fn(|_| None);
    results[0] = read_branch_result(&batch[0].1, options, cancel, fresh);
    for n in helpers + 1..batch.len() {
        results[n] = read_branch_result(&batch[n].1, options, cancel, fresh);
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
                .map(|result| match result {
                    Some(BranchRead::Stable(branch)) => Some(branch),
                    Some(BranchRead::Retry) | None => None,
                })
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
mod tests;
