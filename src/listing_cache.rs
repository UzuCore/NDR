//! Bounded, read-only directory snapshot reuse on local Windows volumes.
//! Never used to authorize an operation: writers still validate each path.
use crate::{
    fsops::{self, Entry, EntryPath},
    native,
};
use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr,
    sync::{
        Arc, Condvar, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_NO_MORE_FILES, GetLastError,
        HANDLE,
    },
    Storage::FileSystem::*,
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Threading::{CreateEventW, ResetEvent},
    },
};

const CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SNAPSHOTS: usize = 4;
const MAX_ROWS: usize = 100_000;
const MAX_CHANGED: usize = 128;
const MAX_AGE: Duration = Duration::from_secs(30);
// Bounded discovery of hard links created through another directory after
// the original snapshot. Large lists retain the existing known-link checks
// and explicit fresh reads rather than repeatedly stat every file.
pub const ALIAS_AUDIT_ROWS: usize = 2048;
pub const ALIAS_FULL_AUDIT_ROWS: usize = MAX_ROWS;
const ALIAS_AUDIT_AGE: Duration = Duration::from_secs(10);
// Directory contents can be briefly unavailable while Windows applies an ACL,
// finishes a rename, or releases an antivirus/indexer handle. Keep these
// retries short and bounded so a genuinely denied folder still reports its
// original diagnostic promptly.
const TRANSIENT_LISTING_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_millis(40),
    Duration::from_millis(100),
    Duration::from_millis(250),
    Duration::from_millis(500),
];
const NOTIFY_FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
    | FILE_NOTIFY_CHANGE_DIR_NAME
    | FILE_NOTIFY_CHANGE_ATTRIBUTES
    | FILE_NOTIFY_CHANGE_SIZE
    | FILE_NOTIFY_CHANGE_LAST_WRITE
    | FILE_NOTIFY_CHANGE_CREATION
    | FILE_NOTIFY_CHANGE_SECURITY;

#[derive(Debug, PartialEq, Eq)]
enum Changes {
    Modified(HashSet<OsString>),
    Structural(Vec<(u32, OsString)>),
    Full,
}

// FILE_NOTIFY_INFORMATION uses a 12-byte header followed by a UTF-16 name.
// A malformed record, overflow or incomplete rename requests a full scan.
// Ordinary bounded name changes are reconciled against the exact snapshot.
fn parse_changes(bytes: &[u8]) -> Changes {
    if bytes.is_empty() {
        return Changes::Full;
    }
    let mut offset = 0usize;
    let mut events = Vec::new();
    let mut structural = false;
    // Reuse one UTF-16 scratch allocation. Own each native name once;
    // transfer it to the modified set or retain it in the ordered journal.
    let mut wide = Vec::new();
    let word = |slice: &[u8]| u32::from_le_bytes(slice.try_into().unwrap());
    loop {
        let Some(h) = bytes.get(offset..offset.saturating_add(12)) else {
            return Changes::Full;
        };
        let next = word(&h[..4]) as usize;
        let action = word(&h[4..8]);
        let len = word(&h[8..12]) as usize;
        if !matches!(
            action,
            FILE_ACTION_ADDED
                | FILE_ACTION_REMOVED
                | FILE_ACTION_MODIFIED
                | FILE_ACTION_RENAMED_OLD_NAME
                | FILE_ACTION_RENAMED_NEW_NAME
        ) || len == 0
            || !len.is_multiple_of(2)
        {
            return Changes::Full;
        }
        let Some(raw) = bytes.get(offset + 12..(offset + 12).saturating_add(len)) else {
            return Changes::Full;
        };
        wide.clear();
        for unit in raw.as_chunks::<2>().0 {
            let unit = u16::from_le_bytes(*unit);
            if matches!(unit, 0 | 58 | 42 | 63) {
                return Changes::Full;
            }
            wide.push(unit);
        }
        let name = OsString::from_wide(&wide);
        let mut components = Path::new(&name).components();
        if !matches!(components.next(),Some(Component::Normal(n)) if n==name.as_os_str())
            || components.next().is_some()
        {
            return Changes::Full;
        }
        structural |= action != FILE_ACTION_MODIFIED;
        events.push((action, name));
        if events.len() > 512 {
            return Changes::Full;
        }
        if next == 0 {
            if !structural {
                let names: HashSet<_> = events.into_iter().map(|(_, name)| name).collect();
                return if names.len() > MAX_CHANGED {
                    Changes::Full
                } else {
                    Changes::Modified(names)
                };
            }
            if events
                .iter()
                .map(|(_, name)| name.as_os_str())
                .collect::<HashSet<_>>()
                .len()
                > MAX_CHANGED
            {
                return Changes::Full;
            }
            let mut rename_pending = false;
            for (action, _) in &events {
                match (*action, rename_pending) {
                    (FILE_ACTION_RENAMED_OLD_NAME, false) => rename_pending = true,
                    (FILE_ACTION_RENAMED_NEW_NAME, true) => rename_pending = false,
                    (FILE_ACTION_RENAMED_NEW_NAME, false) | (_, true) => return Changes::Full,
                    _ => {}
                }
            }
            return if rename_pending {
                Changes::Full
            } else {
                Changes::Structural(events)
            };
        }
        if next < 12 + len || !next.is_multiple_of(4) {
            return Changes::Full;
        }
        let Some(pos) = offset.checked_add(next) else {
            return Changes::Full;
        };
        if pos >= bytes.len() {
            return Changes::Full;
        }
        offset = pos;
    }
}

// Optional NTFS notification format. Load dynamically so unsupported Windows
// versions and filesystems retain the existing broad-invalidation observer.
type ReadChangesEx = unsafe extern "system" fn(
    HANDLE,
    *mut std::ffi::c_void,
    u32,
    i32,
    u32,
    *mut u32,
    *mut OVERLAPPED,
    windows_sys::Win32::System::IO::LPOVERLAPPED_COMPLETION_ROUTINE,
    i32,
) -> i32;
fn read_changes_ex() -> Option<ReadChangesEx> {
    use windows::{
        Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
        core::{s, w},
    };
    static API: OnceLock<Option<ReadChangesEx>> = OnceLock::new();
    *API.get_or_init(|| unsafe {
        let module = GetModuleHandleW(w!("kernel32.dll")).ok()?;
        let function = GetProcAddress(module, s!("ReadDirectoryChangesExW"))?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            ReadChangesEx,
        >(function))
    })
}

struct ChangeWatch {
    file: fs::File,
    event: HANDLE,
    overlapped: Box<OVERLAPPED>,
    buffer: Box<[u32; 4096]>,
    pending: bool,
    subtree: bool,
    filter: u32,
    extended: Option<ReadChangesEx>,
}
// The kernel references the boxed allocations, whose addresses remain
// stable when the exclusively owned watch moves between listing workers.
// The raw event belongs to this watch. Access is serialized, and Drop
// waits for cancellation completion before either allocation is freed.
unsafe impl Send for ChangeWatch {}
impl ChangeWatch {
    fn open(path: &Path) -> Option<Self> {
        Self::open_filtered(path, false, NOTIFY_FILTER)
    }
    fn open_filtered(path: &Path, subtree: bool, filter: u32) -> Option<Self> {
        Self::open_filtered_mode(path, subtree, filter, None)
    }
    fn open_filtered_mode(
        path: &Path,
        subtree: bool,
        filter: u32,
        extended: Option<ReadChangesEx>,
    ) -> Option<Self> {
        let exact = fsops::literal_io_path(path).ok()?;
        let file = fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OVERLAPPED,
            )
            .open(&exact)
            .ok()?;
        let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if event.is_null() {
            return None;
        }
        let mut w = Self {
            file,
            event,
            overlapped: Box::new(unsafe { std::mem::zeroed() }),
            buffer: Box::new([0; 4096]),
            pending: false,
            subtree,
            filter,
            extended,
        };
        w.arm().then_some(w)
    }
    fn arm(&mut self) -> bool {
        debug_assert!(!self.pending);
        unsafe {
            ResetEvent(self.event);
            *self.overlapped = std::mem::zeroed();
            self.overlapped.hEvent = self.event;
            let result = if let Some(read) = self.extended {
                read(
                    self.file.as_raw_handle(),
                    self.buffer.as_mut_ptr().cast(),
                    16384,
                    i32::from(self.subtree),
                    self.filter,
                    ptr::null_mut(),
                    &mut *self.overlapped,
                    None,
                    2,
                )
            } else {
                ReadDirectoryChangesW(
                    self.file.as_raw_handle(),
                    self.buffer.as_mut_ptr().cast(),
                    16384,
                    i32::from(self.subtree),
                    self.filter,
                    ptr::null_mut(),
                    &mut *self.overlapped,
                    None,
                )
            };
            self.pending = result != 0 || GetLastError() == ERROR_IO_PENDING;
        }
        self.pending
    }
    // Ok(None): still armed, no completed batch. Never read buffer while
    // the kernel owns it. After taking a completed batch, re-arm before
    // doing any directory metadata reads.
    fn poll(&mut self) -> Result<Option<Changes>, ()> {
        self.poll_with(parse_changes)
    }
    fn poll_with<T>(&mut self, parse: impl FnOnce(&[u8]) -> T) -> Result<Option<T>, ()> {
        if !self.pending {
            return Err(());
        }
        let mut bytes = 0;
        let ok = unsafe {
            GetOverlappedResult(self.file.as_raw_handle(), &*self.overlapped, &mut bytes, 0)
        };
        if ok == 0 {
            if unsafe { GetLastError() } == ERROR_IO_INCOMPLETE {
                return Ok(None);
            }
            self.pending = false;
            return Err(());
        }
        self.pending = false;
        if bytes as usize > 16384 {
            return Err(());
        }
        let data = unsafe {
            std::slice::from_raw_parts(self.buffer.as_ptr().cast::<u8>(), bytes as usize)
        };
        let changed = parse(data);
        if !self.arm() {
            return Err(());
        }
        Ok(Some(changed))
    }
    fn clean(&mut self) -> bool {
        matches!(self.poll(), Ok(None))
    }
    /// Observe the pending request without consuming or rearming it. A
    /// folder-tree reader must never steal a pane's structural journal.
    fn still_pending(&self) -> bool {
        if !self.pending {
            return false;
        }
        let mut bytes = 0;
        unsafe {
            GetOverlappedResult(self.file.as_raw_handle(), &*self.overlapped, &mut bytes, 0) == 0
                && GetLastError() == ERROR_IO_INCOMPLETE
        }
    }
}
impl Drop for ChangeWatch {
    fn drop(&mut self) {
        unsafe {
            if self.pending {
                CancelIoEx(self.file.as_raw_handle(), &*self.overlapped);
                let mut transferred = 0;
                GetOverlappedResult(
                    self.file.as_raw_handle(),
                    &*self.overlapped,
                    &mut transferred,
                    1,
                );
            }
            CloseHandle(self.event);
        }
    }
}

/// Recursive folder-name notifications used by F10. A batch is only
/// a hint to enumerate the indicated parents, never an authority to
/// create/remove a tree node. Directory contents are verified separately.
#[derive(Debug, PartialEq, Eq)]
pub enum TreeChanges {
    Parents(HashSet<PathBuf>),
    Resync,
}
const TREE_CHANGED_LIMIT: usize = 128;
fn parse_tree_changes(bytes: &[u8]) -> TreeChanges {
    if bytes.is_empty() {
        return TreeChanges::Resync;
    }
    let word = |s: &[u8]| u32::from_le_bytes(s.try_into().unwrap());
    let mut parents = HashSet::new();
    let mut offset = 0usize;
    let mut wide = Vec::new();
    loop {
        let Some(h) = bytes.get(offset..offset.saturating_add(12)) else {
            return TreeChanges::Resync;
        };
        let next = word(&h[..4]) as usize;
        let action = word(&h[4..8]);
        let len = word(&h[8..12]) as usize;
        if !matches!(
            action,
            FILE_ACTION_ADDED
                | FILE_ACTION_REMOVED
                | FILE_ACTION_MODIFIED
                | FILE_ACTION_RENAMED_OLD_NAME
                | FILE_ACTION_RENAMED_NEW_NAME
        ) || len == 0
            || !len.is_multiple_of(2)
        {
            return TreeChanges::Resync;
        }
        let Some(raw) = bytes.get(offset + 12..(offset + 12).saturating_add(len)) else {
            return TreeChanges::Resync;
        };
        wide.clear();
        wide.extend(
            raw.as_chunks::<2>()
                .0
                .iter()
                .map(|v| u16::from_le_bytes([v[0], v[1]])),
        );
        // Subtree names may contain separators; do not normalize away
        // absolute paths, parent traversal, or empty components.
        if wide.iter().any(|c| matches!(*c, 0 | 47 | 58 | 42 | 63))
            || wide
                .split(|c| *c == 92)
                .any(|p| p.is_empty() || p == [46] || p == [46, 46])
        {
            return TreeChanges::Resync;
        }
        let name = PathBuf::from(OsString::from_wide(&wide));
        if !name.components().all(|c| matches!(c, Component::Normal(_))) {
            return TreeChanges::Resync;
        }
        parents.insert(name.parent().unwrap_or(Path::new("")).to_path_buf());
        if parents.len() > TREE_CHANGED_LIMIT {
            return TreeChanges::Resync;
        }
        if next == 0 {
            return TreeChanges::Parents(parents);
        }
        if next < 12 + len || !next.is_multiple_of(4) {
            return TreeChanges::Resync;
        }
        let Some(pos) = offset.checked_add(next) else {
            return TreeChanges::Resync;
        };
        if pos >= bytes.len() {
            return TreeChanges::Resync;
        }
        offset = pos;
    }
}

/// Volume-root observation for the shared physical folder index. Holding a
/// descendant directory open prevents ancestor renames on Windows even with
/// FILE_SHARE_DELETE; root handles leave ordinary folder moves unrestricted.
const INDEX_SUBSCRIPTIONS: usize = 128;
const INDEX_NOTIFY_RECORDS: usize = 128;
const _: () = {
    assert!(std::mem::offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, FileId) == 64);
    assert!(std::mem::offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, ParentFileId) == 72);
    assert!(std::mem::offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, FileNameLength) == 80);
    assert!(std::mem::offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, FileName) == 84);
};

// FILE_NOTIFY_EXTENDED_INFORMATION has an 84-byte prefix before FileName.
// Consume the published offsets as bytes, never aligned references into a
// variable-length buffer. Names may be long OR short aliases; stable IDs
// avoid both alias and case-sensitive-directory ambiguity.
// https://learn.microsoft.com/windows/win32/api/winnt/ns-winnt-file_notify_extended_information
fn parse_index_changes(bytes: &[u8]) -> Option<Vec<u64>> {
    if bytes.is_empty() {
        return None;
    }
    let mut offset = 0usize;
    let mut ids = Vec::new();
    let mut records = 0usize;
    loop {
        let header = bytes.get(offset..offset.checked_add(84)?)?;
        let word = |start| u32::from_le_bytes(header[start..start + 4].try_into().unwrap());
        let next = word(0) as usize;
        let action = word(4);
        let len = word(80) as usize;
        if !matches!(
            action,
            FILE_ACTION_ADDED
                | FILE_ACTION_REMOVED
                | FILE_ACTION_MODIFIED
                | FILE_ACTION_RENAMED_OLD_NAME
                | FILE_ACTION_RENAMED_NEW_NAME
        ) || len == 0
            || !len.is_multiple_of(2)
        {
            return None;
        }
        let end = offset.checked_add(84)?.checked_add(len)?;
        let name = bytes.get(offset + 84..end)?;
        if name.as_chunks::<2>().0.iter().any(|v| *v == [0, 0]) {
            return None;
        }
        let file = u64::from_le_bytes(header[64..72].try_into().unwrap());
        let parent = u64::from_le_bytes(header[72..80].try_into().unwrap());
        if file == 0 || parent == 0 {
            return None;
        }
        ids.extend([file, parent]);
        records += 1;
        if records > INDEX_NOTIFY_RECORDS {
            return None;
        }
        if next == 0 {
            ids.sort_unstable();
            ids.dedup();
            return Some(ids);
        }
        if next < 84 + len || !next.is_multiple_of(4) {
            return None;
        }
        offset = offset.checked_add(next)?;
        if offset >= bytes.len() {
            return None;
        }
    }
}

#[derive(Default)]
struct IndexSubscriptions {
    items: HashMap<u64, Weak<AtomicBool>>,
}
impl IndexSubscriptions {
    fn register(&mut self, id: u64) -> Option<Arc<AtomicBool>> {
        if id == 0 {
            return None;
        }
        self.items.retain(|_, ticket| ticket.strong_count() != 0);
        if let Some(ticket) = self.items.get(&id).and_then(Weak::upgrade)
            && ticket.load(Ordering::Relaxed)
        {
            return Some(ticket);
        }
        if self.items.len() >= INDEX_SUBSCRIPTIONS {
            return None;
        }
        let ticket = Arc::new(AtomicBool::new(true));
        self.items.insert(id, Arc::downgrade(&ticket));
        Some(ticket)
    }
    fn invalidate(&mut self, ids: Option<&[u64]>) {
        if let Some(ids) = ids {
            for id in ids {
                if let Some(ticket) = self.items.remove(id).and_then(|ticket| ticket.upgrade()) {
                    ticket.store(false, Ordering::Relaxed);
                }
            }
        } else {
            for (_, ticket) in self.items.drain() {
                if let Some(ticket) = ticket.upgrade() {
                    ticket.store(false, Ordering::Relaxed);
                }
            }
        }
    }
}

pub(crate) struct FolderIndexWatch {
    watch: ChangeWatch,
    subscriptions: IndexSubscriptions,
    healthy: bool,
}
fn folder_index_guid_root(wide: &[u16]) -> Option<PathBuf> {
    let end = wide.iter().position(|&c| c == 0)?;
    let text = String::from_utf16(&wide[..end]).ok()?;
    let bytes = text.as_bytes();
    if bytes.len() != 49 || !text.starts_with(r"\\?\Volume{") || !text.ends_with("}\\") {
        return None;
    }
    let guid = &bytes[11..47];
    if !guid.iter().enumerate().all(|(i, c)| {
        if matches!(i, 8 | 13 | 18 | 23) {
            *c == b'-'
        } else {
            c.is_ascii_hexdigit()
        }
    }) {
        return None;
    }
    Some(PathBuf::from(text))
}
impl FolderIndexWatch {
    pub(crate) fn volume_root(path: &Path) -> Option<PathBuf> {
        if !supported_local_path(path) {
            return None;
        }
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return None;
        };
        let letter = match prefix.kind() {
            Prefix::Disk(d) | Prefix::VerbatimDisk(d) => d,
            _ => return None,
        };
        let mount = [u16::from(letter.to_ascii_uppercase()), 58, 92, 0];
        let mut name = [0u16; 64];
        if unsafe {
            GetVolumeNameForVolumeMountPointW(mount.as_ptr(), name.as_mut_ptr(), name.len() as u32)
        } == 0
        {
            return None;
        }
        // A drive letter can be SUBST or another DOS alias to a renameable
        // folder. Only the mount manager's immutable volume GUID is opened.
        folder_index_guid_root(&name)
    }
    pub(crate) fn open(path: &Path) -> Option<Self> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let root = folder_index_guid_root(&wide).or_else(|| Self::volume_root(path))?;
        if fsops::ensure_plain_path(&root).is_err() {
            return None;
        }
        let filter = FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_ATTRIBUTES
            | FILE_NOTIFY_CHANGE_SECURITY;
        let wide: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut filesystem = [0u16; 32];
        let ntfs = unsafe {
            GetVolumeInformationW(
                wide.as_ptr(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                filesystem.as_mut_ptr(),
                filesystem.len() as u32,
            )
        } != 0
            && filesystem.iter().position(|&c| c == 0).is_some_and(|end| {
                String::from_utf16_lossy(&filesystem[..end]).eq_ignore_ascii_case("NTFS")
            });
        if ntfs
            && let Some(watch) = read_changes_ex()
                .and_then(|api| ChangeWatch::open_filtered_mode(&root, true, filter, Some(api)))
        {
            let mut observer = Self {
                watch,
                subscriptions: IndexSubscriptions::default(),
                healthy: true,
            };
            if observer.refresh() {
                return Some(observer);
            }
        }
        ChangeWatch::open_filtered(&root, true, filter).map(|watch| Self {
            watch,
            subscriptions: IndexSubscriptions::default(),
            healthy: true,
        })
    }
    fn refresh(&mut self) -> bool {
        if !self.healthy {
            return false;
        }
        // Bound work even on a continuously busy volume. Overflow, malformed
        // records or the older name-only API invalidate every live ticket.
        for _ in 0..4 {
            let extended = self.watch.extended.is_some();
            match self.watch.poll_with(|bytes| {
                if extended {
                    parse_index_changes(bytes)
                } else {
                    None
                }
            }) {
                Ok(None) => return true,
                Ok(Some(ids)) => self.subscriptions.invalidate(ids.as_deref()),
                Err(()) => {
                    self.subscriptions.invalidate(None);
                    self.healthy = false;
                    return false;
                }
            }
        }
        self.subscriptions.invalidate(None);
        true
    }
    pub(crate) fn healthy(&mut self) -> bool {
        self.refresh()
    }
    pub(crate) fn register(&mut self, parent_id: u64) -> Option<Arc<AtomicBool>> {
        // Register BEFORE enumeration, after processing earlier notifications.
        // Notifications queued during/between reads remain attached to the
        // same kernel handle and invalidate the ticket at the next check.
        if !self.refresh() {
            return None;
        }
        self.subscriptions.register(parent_id)
    }
    pub(crate) fn unchanged(&mut self, ticket: &AtomicBool) -> bool {
        self.refresh() && ticket.load(Ordering::Relaxed)
    }
    pub(crate) fn allocated_bytes() -> usize {
        16_384
            + std::mem::size_of::<OVERLAPPED>()
            + INDEX_SUBSCRIPTIONS * (std::mem::size_of::<(u64, Weak<AtomicBool>)>() + 32)
    }
    #[cfg(test)]
    pub(crate) fn selective(&self) -> bool {
        self.watch.extended.is_some()
    }
}

#[test]
fn folder_index_volume_guid_parser_rejects_aliases_and_descendant_handles() {
    let encode = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let valid = r"\\?\Volume{26a21bda-a627-11d7-9931-806e6f6e6963}\";
    assert_eq!(
        folder_index_guid_root(&encode(valid)),
        Some(PathBuf::from(valid))
    );
    for bad in [
        r"C:\",
        r"X:\",
        r"\??\D:\renameable",
        r"\\server\share\",
        r"\\?\Volume{26a21bda-a627-11d7-9931-806e6f6e6963}\child",
        r"\\?\Volume{26a21bda-a627-11d7-9931-806e6f6e6963}",
        r"\\?\Volume{26a21bda-a627-11d7-9931-806e6f6e696Z}\",
    ] {
        assert!(folder_index_guid_root(&encode(bad)).is_none(), "{bad}");
    }
    assert!(folder_index_guid_root(&valid.encode_utf16().collect::<Vec<_>>()).is_none());
}

#[cfg(test)]
mod index_notification_tests {
    use super::*;
    fn record(action: u32, file: u64, parent: u64, name: &str, more: bool) -> Vec<u8> {
        let wide = name.encode_utf16().collect::<Vec<_>>();
        let size = (84 + wide.len() * 2 + 3) & !3;
        let mut data = vec![0u8; size];
        data[..4].copy_from_slice(&(if more { size as u32 } else { 0 }).to_le_bytes());
        data[4..8].copy_from_slice(&action.to_le_bytes());
        data[64..72].copy_from_slice(&file.to_le_bytes());
        data[72..80].copy_from_slice(&parent.to_le_bytes());
        data[80..84].copy_from_slice(&((wide.len() * 2) as u32).to_le_bytes());
        for (part, word) in data[84..84 + wide.len() * 2]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(wide)
        {
            part.copy_from_slice(&word.to_le_bytes());
        }
        data
    }
    #[test]
    fn index_notifications_invalidate_ids_independently_of_name_aliases() {
        let mut subscriptions = IndexSubscriptions::default();
        let parent = subscriptions.register(100).unwrap();
        let child = subscriptions.register(200).unwrap();
        let unrelated = subscriptions.register(300).unwrap();
        let long = record(
            FILE_ACTION_MODIFIED,
            200,
            100,
            r"Long Folder\MixedCase 한글",
            false,
        );
        let short = record(FILE_ACTION_MODIFIED, 200, 100, r"LONGFO~1\MIXEDC~1", false);
        assert_eq!(parse_index_changes(&long), parse_index_changes(&short));
        subscriptions.invalidate(parse_index_changes(&short).as_deref());
        assert!(!parent.load(Ordering::Relaxed));
        assert!(!child.load(Ordering::Relaxed));
        assert!(unrelated.load(Ordering::Relaxed));
        // A fresh enumeration starts a new ticket; an older invalid snapshot
        // stays invalid even when the same physical parent is registered again.
        let fresh = subscriptions.register(100).unwrap();
        assert!(fresh.load(Ordering::Relaxed));
        assert!(!parent.load(Ordering::Relaxed));
        let mut moved = record(FILE_ACTION_RENAMED_OLD_NAME, 200, 100, "old", true);
        moved.extend(record(FILE_ACTION_RENAMED_NEW_NAME, 200, 300, "new", false));
        subscriptions.invalidate(parse_index_changes(&moved).as_deref());
        assert!(!fresh.load(Ordering::Relaxed));
        assert!(!unrelated.load(Ordering::Relaxed));
    }
    #[test]
    fn index_notifications_reject_overflow_truncation_zero_ids_and_bad_offsets() {
        let valid = record(FILE_ACTION_ADDED, 2, 1, "child", false);
        for end in 0..94 {
            assert!(
                parse_index_changes(&valid[..end]).is_none(),
                "truncation {end}"
            );
        }
        for field in [64..72, 72..80] {
            let mut bad = valid.clone();
            bad[field].fill(0);
            assert!(parse_index_changes(&bad).is_none());
        }
        for next in [1u32, 84, 95, u32::MAX] {
            let mut bad = valid.clone();
            bad[..4].copy_from_slice(&next.to_le_bytes());
            assert!(parse_index_changes(&bad).is_none());
        }
        let mut bad = valid.clone();
        bad[80..84].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_index_changes(&bad).is_none());
        let mut bad = valid.clone();
        bad[4..8].copy_from_slice(&999u32.to_le_bytes());
        assert!(parse_index_changes(&bad).is_none());
        let mut large = Vec::new();
        for n in 0..=INDEX_NOTIFY_RECORDS {
            large.extend(record(
                FILE_ACTION_ADDED,
                2 + n as u64,
                1,
                "x",
                n < INDEX_NOTIFY_RECORDS,
            ));
        }
        assert!(parse_index_changes(&large).is_none());
        let mut subscriptions = IndexSubscriptions::default();
        let token = subscriptions.register(1).unwrap();
        subscriptions.invalidate(parse_index_changes(&large).as_deref());
        assert!(!token.load(Ordering::Relaxed));
    }
    #[test]
    fn index_subscriptions_are_bounded_weak_and_reuse_same_parent() {
        let mut subscriptions = IndexSubscriptions::default();
        let mut live = Vec::new();
        for id in 1..=INDEX_SUBSCRIPTIONS as u64 {
            live.push(subscriptions.register(id).unwrap());
        }
        assert!(Arc::ptr_eq(&live[0], &subscriptions.register(1).unwrap()));
        assert!(subscriptions.register(999).is_none());
        assert!(subscriptions.register(0).is_none());
        live.clear();
        let new = subscriptions.register(999).unwrap();
        assert_eq!(subscriptions.items.len(), 1);
        assert!(new.load(Ordering::Relaxed));
        subscriptions.invalidate(None);
        assert!(!new.load(Ordering::Relaxed));
        assert!(subscriptions.items.is_empty());
    }
    #[test]
    #[ignore = "bounded in-memory notification subscription stress; no filesystem tree is created"]
    fn index_subscriptions_million_event_resource_stress() {
        for events in [10_000u64, 100_000, 1_000_000] {
            let mut subscriptions = IndexSubscriptions::default();
            let live = (1..=64)
                .map(|id| subscriptions.register(id).unwrap())
                .collect::<Vec<_>>();
            let capacity = subscriptions.items.capacity();
            let start = Instant::now();
            for event in 0..events {
                subscriptions.invalidate(Some(&[1000 + event, 999]));
            }
            assert_eq!(subscriptions.items.len(), 64);
            assert_eq!(subscriptions.items.capacity(), capacity);
            assert!(live.iter().all(|ticket| ticket.load(Ordering::Relaxed)));
            subscriptions.invalidate(Some(&[1]));
            assert!(!live[0].load(Ordering::Relaxed));
            assert!(
                live[1..]
                    .iter()
                    .all(|ticket| ticket.load(Ordering::Relaxed))
            );
            eprintln!(
                "index_subscription_stress logical_events={events} live_parents=64 retained_capacity={capacity} elapsed_ms={:.3}",
                start.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
}

pub struct TreeChangeWatch(ChangeWatch);
impl TreeChangeWatch {
    /// Fixed local volumes only. Remote filesystems use demand polling.
    pub fn open(root: &Path) -> Option<Self> {
        if !supported_local_path(root) || fsops::ensure_plain_path(root).is_err() {
            return None;
        }
        ChangeWatch::open_filtered(root, true, FILE_NOTIFY_CHANGE_DIR_NAME).map(Self)
    }
    pub fn poll(&mut self) -> Result<Option<TreeChanges>, ()> {
        self.0.poll_with(parse_tree_changes)
    }
    pub fn wait_signalled(&self, millis: u32) -> Option<bool> {
        use windows_sys::Win32::{
            Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::WaitForSingleObject,
        };
        match unsafe { WaitForSingleObject(self.0.event, millis) } {
            WAIT_OBJECT_0 => Some(true),
            WAIT_TIMEOUT => Some(false),
            _ => None,
        }
    }
}
#[test]
fn tree_notification_parents_are_exact_and_bounded() {
    fn record(action: u32, name: &str, next: bool) -> Vec<u8> {
        let wide = name.encode_utf16().collect::<Vec<_>>();
        let len = wide.len() * 2;
        let size = (12 + len + 3) & !3;
        let mut b = Vec::with_capacity(size);
        b.extend((if next { size as u32 } else { 0 }).to_le_bytes());
        b.extend(action.to_le_bytes());
        b.extend((len as u32).to_le_bytes());
        for c in wide {
            b.extend(c.to_le_bytes());
        }
        b.resize(size, 0);
        b
    }
    let mut bytes = record(FILE_ACTION_RENAMED_OLD_NAME, r"a\old", true);
    bytes.extend(record(FILE_ACTION_RENAMED_NEW_NAME, r"b\new", true));
    bytes.extend(record(FILE_ACTION_ADDED, "root-child", false));
    assert_eq!(
        parse_tree_changes(&bytes),
        TreeChanges::Parents(
            [PathBuf::from("a"), PathBuf::from("b"), PathBuf::new()]
                .into_iter()
                .collect()
        )
    );
    for name in [
        r"..\x",
        r"a\..\x",
        r"C:\x",
        r"\x",
        r"a\\x",
        r"a\.\x",
        r"a\x:stream",
        "a/x",
    ] {
        assert_eq!(
            parse_tree_changes(&record(FILE_ACTION_ADDED, name, false)),
            TreeChanges::Resync,
            "{name}"
        );
    }
    let mut large = Vec::new();
    for i in 0..129 {
        large.extend(record(FILE_ACTION_ADDED, &format!("p{i}\\child"), i < 128));
    }
    assert_eq!(parse_tree_changes(&large), TreeChanges::Resync);
    assert_eq!(parse_tree_changes(&[]), TreeChanges::Resync);
    for end in 0..12 {
        assert_eq!(parse_tree_changes(&bytes[..end]), TreeChanges::Resync);
    }
}

// Store the native filename once, without repeating the directory path or
// keeping a second lossy display name. Reconstruct the exact original path
// from the native OsString only when a caller actually needs a full list.
#[derive(Debug)]
struct CachedEntry {
    // Immutable native filenames need no Vec capacity word or spare capacity.
    name: Box<OsStr>,
    size: u64,
    modified: Option<std::time::SystemTime>,
    attributes: u32,
    is_dir: bool,
}
impl CachedEntry {
    fn from_entry(entry: &Entry) -> Option<Self> {
        Some(Self {
            name: Box::from(entry.path.file_name()?),
            size: entry.size,
            modified: entry.modified,
            attributes: entry.attributes,
            is_dir: entry.is_dir,
        })
    }
    fn materialize(&self, path: &Arc<fsops::EntryParent>) -> Entry {
        Entry {
            path: EntryPath::child(path, self.name.as_ref()),
            name: self.name.to_string_lossy().into_owned(),
            size: self.size,
            modified: self.modified,
            attributes: self.attributes,
            is_dir: self.is_dir,
            hidden: self.attributes & 2 != 0,
            drive: false,
        }
    }
}
struct Snapshot {
    entries: Vec<CachedEntry>,
    // Compact indices avoid scanning tens of thousands of files during F10.
    folder_rows: Vec<u32>,
    folder_coverage: FolderCoverage,
    watch: ChangeWatch,
    identity: (u32, u64, u64),
    verified: Instant,
    created: Instant,
    bytes: usize,
    revision: u64,
    linked: HashSet<OsString>,
    alias_audited: Instant,
    order_dirty: bool,
    last_delta: Option<LastDelta>,
}
struct LastDelta {
    base: u64,
    changed: HashSet<OsString>,
    removed: Vec<OsString>,
    structural: bool,
}
impl LastDelta {
    fn bytes(&self) -> usize {
        link_weight(&self.changed)
            .saturating_add(self.removed.capacity() * std::mem::size_of::<OsString>())
            .saturating_add(self.removed.iter().map(|n| n.capacity()).sum::<usize>())
    }
}
type CacheKey = (PathBuf, bool);
#[derive(Default)]
struct Store {
    items: HashMap<CacheKey, Snapshot>,
    bytes: usize,
    leased: usize,
    active: HashSet<CacheKey>,
    epoch: u64,
    peak: usize,
}
struct Lease<'a> {
    cache: &'a ListingCache,
    key: CacheKey,
    epoch: u64,
    bytes: usize,
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Ok(mut store) = self.cache.store.lock() {
            store.active.remove(&self.key);
            store.leased = store.leased.saturating_sub(self.bytes);
        }
        self.cache.ready.notify_all();
    }
}
#[derive(Default)]
pub struct ListingCache {
    store: Mutex<Store>,
    ready: Condvar,
    expiry_thread: OnceLock<std::thread::Thread>,
    coalesced: AtomicU64,
    hits: AtomicU64,
    deltas: AtomicU64,
    changed: AtomicU64,
    full: AtomicU64,
    serial: AtomicU64,
    partial: AtomicU64,
    alias_rows: AtomicU64,
    unverified: AtomicU64,
    structural: AtomicU64,
    replays: AtomicU64,
    alias_audits: AtomicU64,
    enumerate_us: AtomicU64,
    compact_us: AtomicU64,
    reuse_us: AtomicU64,
}
pub struct ListingRead {
    pub entries: Vec<Entry>,
    pub revision: Option<u64>,
    /// Entries contain ONLY notified files when the caller supplied the
    /// precise revision of its currently displayed list.
    pub partial: bool,
    pub removed: Vec<OsString>,
    pub hardlinks: bool,
    pub structural: bool,
}
impl ListingRead {
    fn full(entries: Vec<Entry>) -> Self {
        Self {
            entries,
            revision: None,
            partial: false,
            removed: Vec::new(),
            hardlinks: false,
            structural: false,
        }
    }
}
pub fn supported_local_path(path: &Path) -> bool {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return false;
    };
    let letter = match prefix.kind() {
        Prefix::Disk(d) | Prefix::VerbatimDisk(d) => d,
        _ => return false,
    };
    if !path.is_absolute() {
        return false;
    }
    let root = [u16::from(letter), 58, 92, 0];
    unsafe { GetDriveTypeW(root.as_ptr()) == 3 }
}
// NTFS directory indexes store filename metadata for every hard link.
// A write through one link can leave another filename's size/time stale.
// Enumerate IDs in the same pass, then open only duplicated IDs to obtain
// authoritative metadata. No write permissions, path mutations, or per-file
// handles for the normal (unique-ID) listing. Unsupported filesystems keep
// the existing enumeration path. IDs only compare within this directory.
fn windows_ticks(ticks: i64) -> Option<std::time::SystemTime> {
    let unix = 116_444_736_000_000_000i64;
    let diff = ticks.checked_sub(unix)?;
    let magnitude = diff.unsigned_abs();
    let d = Duration::new(
        magnitude / 10_000_000,
        ((magnitude % 10_000_000) * 100) as u32,
    );
    if diff >= 0 {
        std::time::UNIX_EPOCH.checked_add(d)
    } else {
        std::time::UNIX_EPOCH.checked_sub(d)
    }
}
#[repr(C)]
#[derive(Default)]
struct ByNameStat {
    id: i64,
    creation: i64,
    access: i64,
    write: i64,
    change: i64,
    allocation: i64,
    size: i64,
    attributes: u32,
    tag: u32,
    links: u32,
    effective_access: u32,
}
type ByNameFn = unsafe extern "system" fn(*const u16, i32, *mut ByNameStat, u32) -> i32;
fn by_name_fn() -> Option<ByNameFn> {
    use windows::{
        Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
        core::{s, w},
    };
    static API: OnceLock<Option<ByNameFn>> = OnceLock::new();
    *API.get_or_init(|| unsafe {
        let module = GetModuleHandleW(w!("kernelbase.dll")).ok()?;
        let f = GetProcAddress(module, s!("GetFileInformationByName"))?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            ByNameFn,
        >(f))
    })
}
struct FreshFile {
    id: u64,
    size: u64,
    modified: Option<std::time::SystemTime>,
    attributes: u32,
    links: u32,
}
fn regular_by_name_wide(wide: &[u16]) -> Option<ByNameStat> {
    let f = by_name_fn()?;
    if wide.last() != Some(&0) {
        return None;
    }
    let mut stat = ByNameStat::default();
    (unsafe {
        f(
            wide.as_ptr(),
            0,
            &mut stat,
            std::mem::size_of::<ByNameStat>() as u32,
        )
    } != 0
        && stat.size >= 0
        && stat.links > 0
        && stat.attributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) == 0)
        .then_some(stat)
}
fn regular_by_name(path: &Path, wide: &mut Vec<u16>) -> Option<ByNameStat> {
    by_name_fn()?;
    let path = fsops::literal_io_path(path).ok()?;
    wide.clear();
    wide.extend(path.as_os_str().encode_wide());
    wide.push(0);
    regular_by_name_wide(wide)
}
/// A recursive walk enumerates siblings under one directory prefix.
/// Avoid converting or allocating that prefix for each file. Exact
/// native size and link-count verification are still mandatory.
pub(crate) struct FolderPathProbe {
    wide: Vec<u16>,
    prefix: usize,
}
impl FolderPathProbe {
    pub(crate) fn new(parent: &Path) -> Option<Self> {
        by_name_fn()?;
        // Limit the fast path to ordinary absolute drive paths. Other
        // namespace forms use the previous full-path/handle route.
        let mut components = parent.components();
        if !matches!(components.next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)|Prefix::VerbatimDisk(_)))
            || !parent.is_absolute()
        {
            return None;
        }
        // One exact prefix covers every child, including reserved names.
        // Do not rescan each basename or allow trailing-dot aliases.
        let parent = fsops::verbatim_disk_path(parent).ok()?;
        let mut wide: Vec<u16> = parent.as_os_str().encode_wide().collect();
        if !matches!(wide.last(), Some(92 | 47)) {
            wide.push(92)
        }
        let prefix = wide.len();
        Some(Self { wide, prefix })
    }
    fn stat_raw(&mut self, name: &std::ffi::OsStr) -> Option<ByNameStat> {
        self.wide.truncate(self.prefix);
        self.wide.extend(name.encode_wide());
        self.wide.push(0);
        regular_by_name_wide(&self.wide)
    }
    pub(crate) fn stat(&mut self, name: &std::ffi::OsStr) -> Option<(u64, u64, u32)> {
        let stat = self.stat_raw(name)?;
        Some((stat.id as u64, stat.size as u64, stat.links))
    }
    fn fresh(&mut self, name: &std::ffi::OsStr) -> Option<FreshFile> {
        self.stat_raw(name).map(fresh_from_stat)
    }
}
fn fresh_from_stat(stat: ByNameStat) -> FreshFile {
    FreshFile {
        id: stat.id as u64,
        size: stat.size as u64,
        modified: windows_ticks(stat.write),
        attributes: stat.attributes,
        links: stat.links,
    }
}
fn fresh_regular(path: &Path, wide: &mut Vec<u16>) -> Result<FreshFile, std::io::Error> {
    if let Some(stat) = regular_by_name(path, wide) {
        return Ok(fresh_from_stat(stat));
    }
    fresh_regular_handle(path)
}
fn fresh_regular_handle(path: &Path) -> Result<FreshFile, std::io::Error> {
    // Older Windows versions and unsupported requests retain the normal
    // read-attributes handle path; never open a reparse target.
    let exact = fsops::literal_io_path(path)?;
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&exact)?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0
        || info.nNumberOfLinks == 0
    {
        return Err(std::io::Error::other("Not a verified regular file"));
    }
    Ok(FreshFile {
        id: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        size: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
        modified: windows_ticks(
            ((u64::from(info.ftLastWriteTime.dwHighDateTime) << 32)
                | u64::from(info.ftLastWriteTime.dwLowDateTime)) as i64,
        ),
        attributes: info.dwFileAttributes,
        links: info.nNumberOfLinks,
    })
}
/// The NTFS filename index can retain a stale size for a hard-link alias.
pub(crate) fn folder_file_stat(
    path: &Path,
    wide: &mut Vec<u16>,
) -> Result<(u64, u64, u32), std::io::Error> {
    // Recursive size accounting does not need FILETIME conversion or
    // presentation fields. Preserve the authoritative handle fallback.
    if let Some(stat) = regular_by_name(path, wide) {
        return Ok((stat.id as u64, stat.size as u64, stat.links));
    }
    let fresh = fresh_regular_handle(path)?;
    Ok((fresh.id, fresh.size, fresh.links))
}
fn apply_fresh(entry: &mut Entry, fresh: &FreshFile) {
    entry.size = fresh.size;
    entry.modified = fresh.modified;
    entry.attributes = fresh.attributes;
    entry.hidden = fresh.attributes & FILE_ATTRIBUTE_HIDDEN != 0;
}
#[derive(Clone, Copy, Default)]
struct FolderCoverage {
    visible: bool,
    all: bool,
}
impl FolderCoverage {
    fn permits(self, show_hidden: bool) -> bool {
        if show_hidden { self.all } else { self.visible }
    }
}
fn physical_directory(is_dir: bool, attributes: u32) -> bool {
    is_dir && attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
}
fn folder_coverage(entries: &[Entry], show_hidden: bool) -> FolderCoverage {
    let mut coverage = FolderCoverage {
        visible: true,
        all: true,
    };
    if !show_hidden {
        for e in entries
            .iter()
            .filter(|e| physical_directory(e.is_dir, e.attributes))
        {
            if e.attributes & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0 {
                coverage.all = false;
                if e.attributes & FILE_ATTRIBUTE_HIDDEN == 0 {
                    coverage.visible = false;
                    break;
                }
            }
        }
    }
    coverage
}
fn folder_rows(entries: &[CachedEntry]) -> Vec<u32> {
    entries
        .iter()
        .enumerate()
        .filter(|(_, e)| physical_directory(e.is_dir, e.attributes))
        .map(|(i, _)| i as u32)
        .collect()
}
fn folder_rows_weight(rows: &Vec<u32>) -> usize {
    rows.capacity() * std::mem::size_of::<u32>()
}
struct Scan {
    entries: Vec<Entry>,
    linked: HashSet<OsString>,
    unverified: usize,
    folder_coverage: FolderCoverage,
}
// The directory index cannot identify links in a different directory.
// Verify regular rows without retaining a file handle per row. Keep
// inaccessible/racing rows visible as before but do not cache them.
fn verify_chunk(
    parent: &Path,
    rows: &mut [Entry],
    ids: &[u64],
    cancel: &AtomicBool,
) -> Result<(HashSet<OsString>, usize), String> {
    let mut links = HashSet::new();
    let mut unverified = 0;
    let mut wide = Vec::with_capacity(512);
    let mut probe = FolderPathProbe::new(parent);
    for (row, &id) in rows.iter_mut().zip(ids) {
        fsops::check_cancel(cancel)?;
        if row.is_dir || row.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            continue;
        }
        let fresh = if let Some(probe) = probe.as_mut() {
            row.path
                .file_name()
                .and_then(|name| probe.fresh(name))
                .map_or_else(|| fresh_regular_handle(&row.path.as_path()), Ok)
        } else {
            fresh_regular(&row.path.as_path(), &mut wide)
        };
        match fresh {
            Ok(fresh) if id == 0 || fresh.id == id => {
                apply_fresh(row, &fresh);
                if fresh.links > 1
                    && let Some(name) = row.path.file_name()
                {
                    links.insert(name.to_os_string());
                }
            }
            _ => unverified += 1,
        }
    }
    Ok((links, unverified))
}
static VERIFICATION_BUDGET: crate::listing_budget::VerificationBudget =
    crate::listing_budget::VerificationBudget::new();
/// Partition by expensive regular-file work, not the total number of
/// visible rows. A folder-first or reparse-heavy enumeration should not
/// assign every regular-file probe to a single worker. All rows remain
/// covered exactly once, including leading and trailing directories.
fn verification_chunk_ends(entries: &[Entry], regulars: usize, workers: usize) -> Vec<usize> {
    debug_assert!(regulars > 0 && regulars <= entries.len() && workers > 0);
    let target = regulars.div_ceil(workers).max(1);
    if regulars == entries.len() {
        return (target..entries.len())
            .step_by(target)
            .chain(Some(entries.len()))
            .collect();
    }
    let mut ends = Vec::with_capacity(workers);
    let mut seen = 0usize;
    let mut in_chunk = 0usize;
    for (i, row) in entries.iter().enumerate() {
        if !row.is_dir && row.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            seen += 1;
            in_chunk += 1;
            if in_chunk == target && seen < regulars && ends.len() + 1 < workers {
                ends.push(i + 1);
                in_chunk = 0;
            }
        }
    }
    debug_assert_eq!(seen, regulars);
    ends.push(entries.len());
    ends
}
fn verify_regulars(
    path: &Path,
    entries: &mut [Entry],
    ids: &[u64],
    regulars: usize,
    cancel: &AtomicBool,
    scan: &mut crate::listing_budget::VerificationScan<'_>,
) -> Result<(HashSet<OsString>, usize), String> {
    // Keep exact native ID/link-count verification for every regular file.
    // On fast media the measured workload benefits from additional workers;
    // unknown/seek media retain conservative limits. The caller participates.
    if regulars == 0 {
        fsops::check_cancel(cancel)?;
        return Ok((HashSet::new(), 0));
    }
    let by_name = by_name_fn().is_some();
    let media = if regulars >= 4096 && by_name {
        native::folder_size_media(path)
    } else {
        native::FolderSizeMedia::Unknown
    };
    let requested = media.verification_workers(regulars, by_name);
    let parallelism = std::thread::available_parallelism().map_or(1, usize::from);
    let permit = scan.acquire(requested, parallelism);
    let workers = permit.workers();
    if workers <= 1 {
        return verify_chunk(path, entries, ids, cancel);
    }
    let ends = verification_chunk_ends(entries, regulars, workers);
    debug_assert_eq!(entries.len(), ids.len());
    std::thread::scope(|scope| {
        let first = ends[0];
        let (local_rows, mut remaining) = entries.split_at_mut(first);
        let mut start = first;
        let mut tasks = Vec::with_capacity(ends.len() - 1);
        for end in ends.into_iter().skip(1) {
            let (rows, rest) = remaining.split_at_mut(end - start);
            remaining = rest;
            let row_ids = &ids[start..end];
            tasks.push(scope.spawn(move || verify_chunk(path, rows, row_ids, cancel)));
            start = end;
        }
        let local = verify_chunk(path, local_rows, &ids[..first], cancel);
        // Join every worker even when the caller or another worker failed.
        let joined: Vec<_> = tasks.into_iter().map(|t| t.join()).collect();
        let (mut linked, mut unverified) = local?;
        for result in joined {
            let (names, count) = result.map_err(|_| "File metadata worker failed".to_owned())??;
            linked.extend(names);
            unverified += count;
        }
        Ok((linked, unverified))
    })
}
fn scan_ids(path: &Path, show_hidden: bool, cancel: &AtomicBool) -> Result<Option<Scan>, String> {
    if !supported_local_path(path) {
        return Ok(None);
    }
    fsops::check_cancel(cancel)?;
    let exact = fsops::checked_literal_path(path)?;
    let directory = match fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&exact)
    {
        Ok(file) => file,
        Err(_) => return Ok(None),
    };
    // FileIdBothDirectoryInfo is supported on NTFS. Other volume formats
    // may synthesize IDs; do not equate unrelated files on those formats.
    let mut fs_name = [0u16; 32];
    if unsafe {
        GetVolumeInformationByHandleW(
            directory.as_raw_handle(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    } == 0
        || fs_name[..5] != [78, 84, 70, 83, 0]
    {
        return Ok(None);
    }
    let mut verification_scan = VERIFICATION_BUDGET.begin_scan();
    let mut buffer = vec![0u64; 8192];
    let capacity = buffer.len() * std::mem::size_of::<u64>();
    let header = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
    let mut entries = Vec::new();
    let mut ids = Vec::<u64>::new();
    let shared_parent = EntryPath::shared_parent(path);
    let mut regulars = 0usize;
    loop {
        fsops::check_cancel(cancel)?;
        let ok = unsafe {
            GetFileInformationByHandleEx(
                directory.as_raw_handle(),
                FileIdBothDirectoryInfo,
                buffer.as_mut_ptr().cast(),
                capacity as u32,
            )
        };
        if ok == 0 {
            let error = unsafe { GetLastError() };
            if error == ERROR_NO_MORE_FILES {
                break;
            }
            // Do not return a partial listing on an unsupported/failed query.
            return Ok(None);
        }
        let mut offset = 0usize;
        loop {
            if entries.len() % 256 == 0 {
                fsops::check_cancel(cancel)?;
            }
            if !offset.is_multiple_of(8)
                || offset.saturating_add(std::mem::size_of::<FILE_ID_BOTH_DIR_INFO>()) > capacity
            {
                return Ok(None);
            }
            let raw = unsafe { buffer.as_ptr().cast::<u8>().add(offset) };
            let info = unsafe { std::ptr::read_unaligned(raw.cast::<FILE_ID_BOTH_DIR_INFO>()) };
            let length = info.FileNameLength as usize;
            if length == 0
                || !length.is_multiple_of(2)
                || offset.saturating_add(header).saturating_add(length) > capacity
            {
                return Ok(None);
            }
            let units =
                unsafe { std::slice::from_raw_parts(raw.add(header).cast::<u16>(), length / 2) };
            if units != [46] && units != [46, 46] {
                let filename = OsString::from_wide(units);
                let item_path = EntryPath::child(&shared_parent, &filename);
                let name = filename
                    .into_string()
                    .unwrap_or_else(|name| name.to_string_lossy().into_owned());
                // Win32 directory attributes alone do not distinguish a
                // directory symlink from a normal directory. Keep Rust's
                // no-follow FileType semantics for uncommon reparse rows.
                let (attr, is_dir, size, modified) =
                    if info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                        let m = match fs::symlink_metadata(item_path.as_path()) {
                            Ok(m) => m,
                            Err(_) => return Ok(None),
                        };
                        (
                            m.file_attributes(),
                            m.is_dir(),
                            if m.is_dir() { 0 } else { m.len() },
                            m.modified().ok(),
                        )
                    } else {
                        let attr = info.FileAttributes;
                        let is_dir = attr & FILE_ATTRIBUTE_DIRECTORY != 0;
                        (
                            attr,
                            is_dir,
                            if is_dir {
                                0
                            } else {
                                info.EndOfFile.max(0) as u64
                            },
                            windows_ticks(info.LastWriteTime),
                        )
                    };
                if !is_dir && attr & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                    regulars += 1;
                }
                ids.push(info.FileId as u64);
                entries.push(Entry {
                    path: (item_path).into(),
                    name,
                    is_dir,
                    size,
                    modified,
                    hidden: attr & FILE_ATTRIBUTE_HIDDEN != 0,
                    attributes: attr,
                    drive: false,
                });
            }
            let next = info.NextEntryOffset as usize;
            if next == 0 {
                break;
            }
            if next < header + length
                || !next.is_multiple_of(8)
                || offset.saturating_add(next) >= capacity
            {
                return Ok(None);
            }
            offset += next;
        }
    }
    let (linked, unverified) = verify_regulars(
        path,
        &mut entries,
        &ids,
        regulars,
        cancel,
        &mut verification_scan,
    )?;
    // F10 filters HIDDEN, not SYSTEM. Record the exact directory coverage
    // before filtering; ordinary hidden files do not affect this proof.
    let folder_coverage = folder_coverage(&entries, show_hidden);
    if !show_hidden {
        entries.retain(|e| e.attributes & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) == 0);
    }
    Ok(Some(Scan {
        entries,
        linked,
        unverified,
        folder_coverage,
    }))
}
fn list_with_alias_check(
    path: &Path,
    show_hidden: bool,
    cancel: &AtomicBool,
) -> Result<Scan, String> {
    retry_transient_listing(cancel, &TRANSIENT_LISTING_RETRY_DELAYS, || match scan_ids(
        path,
        show_hidden,
        cancel,
    )? {
        Some(scan) => Ok(scan),
        None => fsops::list_dir_with_cancel(path, show_hidden, Some(cancel)).map(|entries| Scan {
            entries,
            linked: HashSet::new(),
            unverified: 0,
            folder_coverage: FolderCoverage::default(),
        }),
    })
}

fn transient_listing_error(error: &str) -> bool {
    let code = error
        .rsplit_once(" (os error ")
        .and_then(|(_, tail)| tail.strip_suffix(')'))
        .and_then(|tail| tail.parse::<u32>().ok());
    // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
    matches!(code, Some(5 | 32 | 33))
}

fn retry_transient_listing<T>(
    cancel: &AtomicBool,
    delays: &[Duration],
    mut attempt: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    let mut retries = 0usize;
    loop {
        fsops::check_cancel(cancel)?;
        match attempt() {
            Ok(value) => return Ok(value),
            Err(error) => {
                fsops::check_cancel(cancel)?;
                let Some(delay) = delays.get(retries).copied() else {
                    return Err(error);
                };
                if !transient_listing_error(&error) {
                    return Err(error);
                }
                retries += 1;
                let deadline = Instant::now() + delay;
                while Instant::now() < deadline {
                    fsops::check_cancel(cancel)?;
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    std::thread::sleep(remaining.min(Duration::from_millis(10)));
                }
            }
        }
    }
}
fn scan_read(scan: Scan) -> ListingRead {
    ListingRead {
        hardlinks: !scan.linked.is_empty(),
        ..ListingRead::full(scan.entries)
    }
}
fn weight(entries: &Vec<CachedEntry>) -> usize {
    entries.iter().fold(
        32768usize.saturating_add(
            entries
                .capacity()
                .saturating_mul(std::mem::size_of::<CachedEntry>()),
        ),
        |sum, e| sum.saturating_add(e.name.len() + 32),
    )
}
fn may_list(path: &Path) -> bool {
    // Old notification handles cannot authorize access after ACL changes.
    let Ok(exact) = fsops::literal_io_path(path) else {
        return false;
    };
    fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&exact)
        .is_ok()
}
fn update_modified(
    path: &Path,
    entries: &mut [CachedEntry],
    names: &HashSet<OsString>,
    linked: &mut HashSet<OsString>,
    show_hidden: bool,
    cancel: &AtomicBool,
) -> Result<HashSet<OsString>, ()> {
    // Borrow the notification names: unchanged entries no longer allocate a
    // second OsString solely to prove that every requested name was seen.
    let mut found = HashSet::<&OsStr>::with_capacity(names.len());
    let mut changed = HashSet::new();
    let mut wide = Vec::new();
    let mut probe = FolderPathProbe::new(path);
    for (i, entry) in entries.iter_mut().enumerate() {
        if i % 256 == 0 && cancel.load(Ordering::Relaxed) {
            return Err(());
        }
        let Some(name) = names.get(entry.name.as_ref()) else {
            continue;
        };
        if !found.insert(name.as_os_str())
            || entry.is_dir
            || entry.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(());
        }
        let m = match probe.as_mut().and_then(|p| p.fresh(entry.name.as_ref())) {
            Some(m) => m,
            None => fresh_regular(&path.join(entry.name.as_ref()), &mut wide).map_err(|_| ())?,
        };
        if !show_hidden && m.attributes & 6 != 0 {
            return Err(());
        }
        if m.links > 1 {
            linked.insert(entry.name.to_os_string());
        } else {
            linked.remove(entry.name.as_ref());
        }
        if entry.size != m.size || entry.modified != m.modified || entry.attributes != m.attributes
        {
            entry.size = m.size;
            entry.modified = m.modified;
            entry.attributes = m.attributes;
            changed.insert(entry.name.to_os_string());
        }
    }
    for name in names
        .iter()
        .filter(|name| !found.contains(name.as_os_str()))
    {
        if !linked.contains(name) {
            return Err(());
        }
        let m = match probe.as_mut().and_then(|p| p.fresh(name)) {
            Some(m) => m,
            None => fresh_regular(&path.join(name), &mut wide).map_err(|_| ())?,
        };
        if show_hidden || m.attributes & 6 == 0 {
            return Err(());
        }
    }
    Ok(changed)
}
// For structural edits we must know the exact enumerated long name,
// rather than accepting case folding or a short-name alias.
fn exact_present(path: &Path, name: &OsStr, wide: &mut Vec<u16>) -> Result<bool, ()> {
    let target = path.join(name);
    let target = fsops::literal_io_path(&target).map_err(|_| ())?;
    wide.clear();
    wide.extend(target.as_os_str().encode_wide());
    wide.push(0);
    // Reuse the same UTF-16 allocation for every name in the bounded
    // journal and compare the original native units, not a lossy string.
    const VERBATIM: [u16; 4] = [92, 92, 63, 92];
    if wide.len() >= 260 && !wide.starts_with(&VERBATIM) {
        let n = wide.len();
        wide.resize(n + 4, 0);
        wide.copy_within(..n, 4);
        wide[..4].copy_from_slice(&VERBATIM);
    }
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let h = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if h == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        return match unsafe { GetLastError() } {
            2 | 3 => Ok(false),
            _ => Err(()),
        };
    }
    unsafe {
        FindClose(h);
    }
    let len = data.cFileName.iter().position(|&u| u == 0).ok_or(())?;
    if !name.encode_wide().eq(data.cFileName[..len].iter().copied()) {
        return Err(());
    }
    if data.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(());
    }
    Ok(true)
}
fn ordinary_cached(e: &CachedEntry) -> bool {
    !e.is_dir
        && e.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
        && !Path::new(e.name.as_ref())
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("ndr"))
}
// Reconcile the final state of a bounded event batch. Never mutate the
// snapshot until every touched path has been validated. Unknown case/short
// names, directory/vault/reparse changes and hidden transitions relist.
fn reconcile_structural(
    path: &Path,
    old: &mut Snapshot,
    events: &[(u32, OsString)],
    show_hidden: bool,
    cancel: &AtomicBool,
) -> Result<(HashSet<OsString>, Vec<OsString>), ()> {
    if events.len() > 512 {
        return Err(());
    }
    // The journal owns the names for the entire reconciliation. Use one
    // borrowed-key map instead of a touched set followed by cloned names.
    let mut states: HashMap<&OsStr, (bool, bool)> = events
        .iter()
        .map(|(_, name)| (name.as_os_str(), (false, false)))
        .collect();
    if states.len() > MAX_CHANGED {
        return Err(());
    }
    for (i, row) in old.entries.iter().enumerate() {
        if i % 256 == 0 && cancel.load(Ordering::Relaxed) {
            return Err(());
        }
        if let Some(state) = states.get_mut(row.name.as_ref()) {
            if state.0 || !ordinary_cached(row) || old.linked.contains(row.name.as_ref()) {
                return Err(());
            }
            *state = (true, true);
        }
    }
    for (action, name) in events {
        let state = states.get_mut(name.as_os_str()).ok_or(())?;
        match (*action, state.1) {
            (FILE_ACTION_ADDED | FILE_ACTION_RENAMED_NEW_NAME, false) => state.1 = true,
            (FILE_ACTION_REMOVED | FILE_ACTION_RENAMED_OLD_NAME, true) => state.1 = false,
            (FILE_ACTION_MODIFIED, true) => {}
            _ => return Err(()),
        }
    }
    let mut removed = Vec::new();
    let mut updates = HashMap::new();
    let mut wide = Vec::new();
    let mut probe = FolderPathProbe::new(path);
    for (&name, (was, exists)) in &states {
        if cancel.load(Ordering::Relaxed)
            || old.linked.contains(name)
            || Path::new(name)
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("ndr"))
        {
            return Err(());
        }
        if exact_present(path, name, &mut wide)? != *exists {
            return Err(());
        }
        if *exists {
            let fresh = match probe.as_mut().and_then(|p| p.fresh(name)) {
                Some(m) => m,
                None => fresh_regular(&path.join(name), &mut wide).map_err(|_| ())?,
            };
            if fresh.links != 1 || (!show_hidden && fresh.attributes & 6 != 0) {
                return Err(());
            }
            updates.insert(
                name,
                CachedEntry {
                    name: Box::from(name),
                    size: fresh.size,
                    modified: fresh.modified,
                    attributes: fresh.attributes,
                    is_dir: false,
                },
            );
        } else if *was {
            removed.push(name.to_os_string());
        }
    }
    let changed: HashSet<_> = updates.keys().map(|name| name.to_os_string()).collect();
    let final_len = old
        .entries
        .len()
        .checked_sub(removed.len())
        .and_then(|n| {
            n.checked_add(
                states
                    .values()
                    .filter(|&&(was, exists)| !was && exists)
                    .count(),
            )
        })
        .ok_or(())?;
    if final_len > MAX_ROWS {
        return Err(());
    }
    old.entries
        .retain_mut(|row| match states.get(row.name.as_ref()) {
            Some(state) if !state.1 => false,
            Some(_) => {
                if let Some(new) = updates.remove(row.name.as_ref()) {
                    *row = new;
                }
                true
            }
            None => true,
        });
    old.entries.extend(updates.into_values());
    old.order_dirty = true;
    Ok((changed, removed))
}
fn link_weight(linked: &HashSet<OsString>) -> usize {
    linked
        .capacity()
        .saturating_mul(std::mem::size_of::<OsString>() + 16)
        .saturating_add(linked.iter().map(|n| n.capacity()).sum::<usize>())
}
impl ListingCache {
    /// Borrow only snapshots with proven coverage of the requested physical
    /// directories. Shell display names and namespace nodes remain separate.
    /// A native visible-only listing may cover F10 if enumeration proved
    /// that no required directories were filtered out.
    /// No notification is consumed, no revision is advanced and no I/O
    /// occurs under the shared lock except the nonblocking event query.
    pub fn current_folder_names(
        &self,
        path: &Path,
        show_hidden: bool,
        cancel: &AtomicBool,
    ) -> Option<Vec<String>> {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        // Reject a missing/incomplete observation before opening a volume.
        let (key, revision) = {
            let store = self.store.lock().ok()?;
            [true, false].into_iter().find_map(|all| {
                let key = (path.to_owned(), all);
                let snapshot = store.items.get(&key)?;
                (snapshot.folder_coverage.permits(show_hidden)
                    && snapshot.created.elapsed() < MAX_AGE
                    && snapshot.watch.still_pending())
                .then_some((key, snapshot.revision))
            })?
        };
        if !supported_local_path(path) {
            return None;
        }
        fsops::checked_literal_path(path).ok()?;
        // A cached observation does not confer current directory-list access.
        if !may_list(path) {
            return None;
        }
        let identity = native::folder_size_identity(path)?;
        let names = {
            let store = self.store.lock().ok()?;
            let snapshot = store.items.get(&key)?;
            if snapshot.revision != revision
                || snapshot.identity != identity
                || snapshot.created.elapsed() >= MAX_AGE
                || !snapshot.watch.still_pending()
            {
                return None;
            }
            let mut names = Vec::new();
            for (n, &i) in snapshot.folder_rows.iter().enumerate() {
                // Large shared folder lists can be abandoned without
                // retaining the store lock for the remaining allocations.
                if n % 256 == 0 && cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let e = &snapshot.entries[i as usize];
                if show_hidden || e.attributes & FILE_ATTRIBUTE_HIDDEN == 0 {
                    names.push(e.name.to_string_lossy().into_owned());
                }
            }
            names
        };
        if cancel.load(Ordering::Relaxed)
            || fsops::checked_literal_path(path).is_err()
            || native::folder_size_identity(path) != Some(identity)
        {
            return None;
        }
        let store = self.store.lock().ok()?;
        let snapshot = store.items.get(&key)?;
        if snapshot.revision != revision
            || snapshot.identity != identity
            || snapshot.created.elapsed() >= MAX_AGE
            || !snapshot.watch.still_pending()
        {
            return None;
        }
        Some(names)
    }

    /// Only one cache owner per path. Overlapping requests still enumerate
    /// independently, but cannot overwrite a newer snapshot or duplicate it.
    fn begin(&self, key: CacheKey) -> Option<(Lease<'_>, Option<Snapshot>)> {
        self.expire();
        let mut store = self.store.lock().ok()?;
        if !store.active.insert(key.clone()) {
            return None;
        }
        let old = store.items.remove(&key);
        let bytes = old.as_ref().map_or(0, |s| s.bytes);
        store.bytes = store.bytes.saturating_sub(bytes);
        store.leased = store.leased.saturating_add(bytes);
        store.peak = store.peak.max(store.bytes.saturating_add(store.leased));
        Some((
            Lease {
                cache: self,
                key,
                epoch: store.epoch,
                bytes,
            },
            old,
        ))
    }
    fn expire(&self) {
        let _ = self.expire_and_next();
    }
    // Return the next absolute deadline while retiring expired snapshots
    // outside the lock. Empty caches have no periodic expiry work.
    fn expire_and_next(&self) -> Option<Instant> {
        let mut retired = Vec::new();
        let mut next = None;
        if let Ok(mut store) = self.store.lock() {
            let now = Instant::now();
            let mut retired_bytes = 0usize;
            // Remove expired snapshots in one map traversal. No cloned keys
            // and no second pass over the live snapshots. The expensive
            // watch/entry destruction remains outside the shared lock.
            for (_, old) in store.items.extract_if(|_, s| {
                let due = s.created + MAX_AGE;
                if due <= now {
                    true
                } else {
                    next = Some(next.map_or(due, |earliest: Instant| earliest.min(due)));
                    false
                }
            }) {
                retired_bytes = retired_bytes.saturating_add(old.bytes);
                retired.push(old);
            }
            store.bytes = store.bytes.saturating_sub(retired_bytes);
        }
        drop(retired);
        next
    }
    fn wake_expiry(&self) {
        if let Some(thread) = self.expiry_thread.get() {
            thread.unpark();
        }
    }
    fn clear(&self) {
        let retired = if let Ok(mut store) = self.store.lock() {
            store.epoch = store.epoch.wrapping_add(1);
            store.bytes = 0;
            std::mem::take(&mut store.items)
        } else {
            return;
        };
        drop(retired);
        self.wake_expiry();
    }
    fn start_expiry_worker(cache: &Arc<Self>) -> std::io::Result<std::thread::JoinHandle<()>> {
        let weak = Arc::downgrade(cache);
        std::thread::Builder::new()
            .name("ndr-list-cache-expiry".into())
            .spawn(move || {
                // park/unpark preserves a wake token even when publication races
                // with the transition into sleep. Do not hold a strong Arc
                // while waiting, otherwise dropping the cache could never exit.
                if let Some(cache) = weak.upgrade() {
                    let _ = cache.expiry_thread.set(std::thread::current());
                } else {
                    return;
                }
                loop {
                    let Some(cache) = weak.upgrade() else { break };
                    let next = cache.expire_and_next();
                    drop(cache);
                    if let Some(deadline) = next {
                        std::thread::park_timeout(
                            deadline.saturating_duration_since(Instant::now()),
                        );
                    } else {
                        std::thread::park();
                    }
                }
            })
    }
    pub fn managed() -> Arc<Self> {
        let cache = Arc::new(Self::default());
        if !cfg!(test) {
            let _ = Self::start_expiry_worker(&cache);
        }
        cache
    }
    fn put(&self, lease: &mut Lease<'_>, snapshot: Snapshot) -> bool {
        if snapshot.bytes > CACHE_BYTES {
            return false;
        }
        let mut retired = Vec::new();
        if let Ok(mut store) = self.store.lock() {
            if store.epoch != lease.epoch {
                return false;
            }
            let key = lease.key.clone();
            if let Some(old) = store.items.remove(&key) {
                store.bytes = store.bytes.saturating_sub(old.bytes);
                retired.push(old)
            }
            let other_leased = store.leased.saturating_sub(lease.bytes);
            if other_leased.saturating_add(snapshot.bytes) > CACHE_BYTES {
                return false;
            }
            while store.items.len() >= MAX_SNAPSHOTS
                || store
                    .bytes
                    .saturating_add(other_leased)
                    .saturating_add(snapshot.bytes)
                    > CACHE_BYTES
            {
                let Some(old) = store
                    .items
                    .iter()
                    .min_by_key(|(_, s)| s.verified)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                if let Some(old) = store.items.remove(&old) {
                    store.bytes = store.bytes.saturating_sub(old.bytes);
                    retired.push(old)
                }
            }
            store.bytes += snapshot.bytes;
            // Transfer ownership and accounting in the same critical
            // section. The active key still prevents competing readers.
            store.leased = other_leased;
            lease.bytes = 0;
            store.peak = store.peak.max(store.bytes.saturating_add(store.leased));
            store.items.insert(key, snapshot);
        } else {
            return false;
        }
        // Cancel retired I/O outside the shared lock.
        drop(retired);
        self.wake_expiry();
        true
    }
    pub fn read(
        &self,
        path: &Path,
        show_hidden: bool,
        allow_reuse: bool,
        enabled: bool,
        cancel: &AtomicBool,
    ) -> Result<Vec<Entry>, String> {
        self.read_revision(path, show_hidden, allow_reuse, enabled, cancel, None)
            .map(|r| r.entries)
    }
    pub fn read_revision(
        &self,
        path: &Path,
        show_hidden: bool,
        allow_reuse: bool,
        enabled: bool,
        cancel: &AtomicBool,
        base: Option<u64>,
    ) -> Result<ListingRead, String> {
        let started = Instant::now();
        fsops::check_cancel(cancel)?;
        if !enabled {
            self.clear();
            return list_with_alias_check(path, show_hidden, cancel).map(scan_read);
        }
        if !supported_local_path(path) {
            return list_with_alias_check(path, show_hidden, cancel).map(scan_read);
        }
        fsops::checked_literal_path(path)?;
        let key = (path.to_owned(), show_hidden);
        // Only reuse-eligible navigation/watch requests may wait for an
        // already-running same-directory owner. Manual refresh still reads
        // fresh; no waiting on the UI thread or indefinite worker wait.
        let mut lease = self.begin(key.clone());
        if lease.is_none() && allow_reuse {
            let deadline = Instant::now() + Duration::from_secs(2);
            if let Ok(mut store) = self.store.lock() {
                while store.active.contains(&key) && !cancel.load(Ordering::Relaxed) {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    match self
                        .ready
                        .wait_timeout(store, left.min(Duration::from_millis(20)))
                    {
                        Ok((next, _)) => store = next,
                        Err(_) => return Err("Listing cache lock failed".into()),
                    }
                }
                drop(store);
                fsops::check_cancel(cancel)?;
                lease = self.begin(key);
                if lease.as_ref().is_some_and(|(_, s)| s.is_some()) {
                    self.coalesced.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        let Some((mut lease, old)) = lease else {
            self.full.fetch_add(1, Ordering::Relaxed);
            return list_with_alias_check(path, show_hidden, cancel).map(scan_read);
        };
        if allow_reuse {
            if let Some(mut old) = old
                && old.created.elapsed() < MAX_AGE
                && may_list(path)
                && native::folder_size_identity(path) == Some(old.identity)
            {
                // Writes often produce multiple separate notifications
                // (size and last-write time). Drain a bounded number of
                // batches and reconcile again, rather than mistaking the
                // second notification for a journal overflow.
                let linked_before = link_weight(&old.linked);
                let delta_before = old.last_delta.as_ref().map_or(0, LastDelta::bytes);
                let mut changed_names = HashSet::new();
                let mut removed = Vec::new();
                let mut events = Vec::new();
                let mut structural = false;
                let mut clean = false;
                for _ in 0..8 {
                    match old.watch.poll() {
                        Ok(None) => {
                            clean = true;
                            break;
                        }
                        Ok(Some(Changes::Modified(names))) => {
                            events
                                .extend(names.into_iter().map(|name| (FILE_ACTION_MODIFIED, name)));
                        }
                        Ok(Some(Changes::Structural(batch))) => {
                            structural = true;
                            events.extend(batch);
                        }
                        _ => break,
                    }
                    if events.len() > 512 {
                        break;
                    }
                }
                if clean && structural {
                    if base != Some(old.revision) {
                        clean = false;
                    } else {
                        match reconcile_structural(path, &mut old, &events, show_hidden, cancel) {
                            Ok((changed, deleted)) => {
                                changed_names = changed;
                                removed = deleted;
                            }
                            Err(_) => clean = false,
                        }
                    }
                } else if clean && !events.is_empty() {
                    let names: HashSet<_> = events.into_iter().map(|(_, name)| name).collect();
                    if names.len() > MAX_CHANGED {
                        clean = false;
                    } else {
                        match update_modified(
                            path,
                            &mut old.entries,
                            &names,
                            &mut old.linked,
                            show_hidden,
                            cancel,
                        ) {
                            Ok(changed) => changed_names.extend(changed),
                            Err(_) => clean = false,
                        }
                    }
                }
                // A different folder can acquire the FIRST additional
                // alias without notifying this directory. For small
                // cached listings, periodically verify all displayed
                // ordinary files, not just already-known aliases.
                if clean {
                    let audit = old.entries.len() <= ALIAS_AUDIT_ROWS
                        && old.alias_audited.elapsed() >= ALIAS_AUDIT_AGE;
                    // Periodic alias discovery already visits every
                    // ordinary displayed file. Include hidden known
                    // aliases in that pass instead of verifying the
                    // known displayed aliases a second time.
                    let prior_links = if audit {
                        Some(old.linked.clone())
                    } else {
                        None
                    };
                    let mut names = old.linked.clone();
                    if audit {
                        names.extend(
                            old.entries
                                .iter()
                                .filter(|e| {
                                    !e.is_dir && e.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
                                })
                                .map(|e| e.name.to_os_string()),
                        );
                    }
                    if !names.is_empty() {
                        match update_modified(
                            path,
                            &mut old.entries,
                            &names,
                            &mut old.linked,
                            show_hidden,
                            cancel,
                        ) {
                            Ok(changed) => changed_names.extend(changed),
                            Err(_) => clean = false,
                        }
                    }
                    if clean && audit {
                        let discovered: HashSet<_> = old
                            .linked
                            .iter()
                            .filter(|name| {
                                !prior_links.as_ref().unwrap().contains(name.as_os_str())
                            })
                            .cloned()
                            .collect();
                        if !discovered.is_empty() {
                            match update_modified(
                                path,
                                &mut old.entries,
                                &discovered,
                                &mut old.linked,
                                show_hidden,
                                cancel,
                            ) {
                                Ok(changed) => changed_names.extend(changed),
                                Err(_) => clean = false,
                            }
                        }
                    }
                    if clean && audit {
                        old.alias_audited = Instant::now();
                        self.alias_audits.fetch_add(1, Ordering::Relaxed);
                    }
                }
                if clean
                    && (!old.watch.clean()
                        || changed_names.len().saturating_add(removed.len()) > MAX_CHANGED)
                {
                    clean = false;
                }
                let replay = clean
                    && changed_names.is_empty()
                    && removed.is_empty()
                    && !structural
                    && base.is_some_and(|b| old.last_delta.as_ref().is_some_and(|d| d.base == b));
                if old.order_dirty && base != Some(old.revision) && !replay {
                    clean = false;
                }
                if clean
                    && !cancel.load(Ordering::Relaxed)
                    && fsops::checked_literal_path(path).is_ok()
                    && native::folder_size_identity(path) == Some(old.identity)
                {
                    let partial = base == Some(old.revision) || replay;
                    if replay {
                        let d = old.last_delta.as_ref().unwrap();
                        changed_names = d.changed.clone();
                        removed = d.removed.clone();
                        structural = d.structural;
                        self.replays.fetch_add(1, Ordering::Relaxed);
                    } else if !changed_names.is_empty() || !removed.is_empty() {
                        let previous = old.revision;
                        old.revision = self.serial.fetch_add(1, Ordering::Relaxed) + 1;
                        old.last_delta = Some(LastDelta {
                            base: previous,
                            changed: changed_names.clone(),
                            removed: removed.clone(),
                            structural,
                        });
                    }
                    let entries = if partial && changed_names.is_empty() {
                        Vec::new()
                    } else {
                        let shared_parent = EntryPath::shared_parent(path);
                        old.entries
                            .iter()
                            .filter(|e| !partial || changed_names.contains(e.name.as_ref()))
                            .map(|e| e.materialize(&shared_parent))
                            .collect()
                    };
                    old.verified = Instant::now();
                    let revision = old.revision;
                    let hardlinks = !old.linked.is_empty();
                    let base_weight = if structural {
                        // Only ordinary file edits are patched; directory
                        // membership/visibility still forces a full scan.
                        old.folder_rows = folder_rows(&old.entries);
                        weight(&old.entries).saturating_add(folder_rows_weight(&old.folder_rows))
                    } else {
                        old.bytes
                            .saturating_sub(linked_before)
                            .saturating_sub(delta_before)
                    };
                    old.bytes = base_weight
                        .saturating_add(link_weight(&old.linked))
                        .saturating_add(old.last_delta.as_ref().map_or(0, LastDelta::bytes));
                    // A rejected publication must not pretend to own cache bytes.
                    // The returned delta remains valid for the supplied base.
                    let _ = self.put(&mut lease, old);
                    if partial {
                        self.partial.fetch_add(1, Ordering::Relaxed);
                    }
                    if !partial {
                        removed.clear();
                    }
                    if replay || changed_names.is_empty() && removed.is_empty() {
                        self.hits.fetch_add(1, Ordering::Relaxed);
                    } else {
                        self.deltas.fetch_add(1, Ordering::Relaxed);
                        self.changed.fetch_add(
                            (changed_names.len() + removed.len()) as u64,
                            Ordering::Relaxed,
                        );
                    }
                    self.reuse_us
                        .fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
                    if structural {
                        self.structural.fetch_add(1, Ordering::Relaxed);
                    }
                    return Ok(ListingRead {
                        entries,
                        revision: Some(revision),
                        partial,
                        removed,
                        hardlinks,
                        structural,
                    });
                }
            }
        } else {
            drop(old)
        }
        fsops::check_cancel(cancel)?;
        let created = Instant::now();
        let identity = native::folder_size_identity(path);
        let watch = identity.and_then(|_| ChangeWatch::open(path));
        let enumerating = Instant::now();
        let Scan {
            entries,
            linked,
            unverified,
            folder_coverage,
        } = list_with_alias_check(path, show_hidden, cancel)?;
        let hardlinks = !linked.is_empty();
        self.alias_rows
            .fetch_add(linked.len() as u64, Ordering::Relaxed);
        self.unverified
            .fetch_add(unverified as u64, Ordering::Relaxed);
        self.enumerate_us
            .fetch_add(enumerating.elapsed().as_micros() as u64, Ordering::Relaxed);
        let compacting = Instant::now();
        self.full.fetch_add(1, Ordering::Relaxed);
        let mut revision = None;
        if entries.len() <= MAX_ROWS
            && unverified == 0
            && let (Some(mut watch), Some(identity)) = (watch, identity)
            && !cancel.load(Ordering::Relaxed)
            && watch.clean()
            && fsops::checked_literal_path(path).is_ok()
            && native::folder_size_identity(path) == Some(identity)
        {
            // Reject very long-name collections before allocating a
            // second representation. The estimate is conservative.
            let estimate = entries.iter().fold(32768usize, |sum, e| {
                sum.saturating_add(
                    std::mem::size_of::<CachedEntry>()
                        + 32
                        + e.path.file_name().map_or(0, |n| n.as_encoded_bytes().len()),
                )
            });
            let compact: Option<Vec<_>> = if estimate <= CACHE_BYTES {
                entries.iter().map(CachedEntry::from_entry).collect()
            } else {
                None
            };
            if let Some(compact) = compact {
                let folder_rows = folder_rows(&compact);
                let bytes = weight(&compact)
                    .saturating_add(link_weight(&linked))
                    .saturating_add(folder_rows_weight(&folder_rows));
                if bytes <= CACHE_BYTES && !cancel.load(Ordering::Relaxed) && watch.clean() {
                    let id = self.serial.fetch_add(1, Ordering::Relaxed) + 1;
                    if self.put(
                        &mut lease,
                        Snapshot {
                            entries: compact,
                            folder_rows,
                            folder_coverage,
                            watch,
                            identity,
                            verified: Instant::now(),
                            created,
                            bytes,
                            revision: id,
                            linked,
                            alias_audited: Instant::now(),
                            order_dirty: false,
                            last_delta: None,
                        },
                    ) {
                        revision = Some(id);
                    }
                }
            }
        }
        self.compact_us
            .fetch_add(compacting.elapsed().as_micros() as u64, Ordering::Relaxed);
        Ok(ListingRead {
            entries,
            revision,
            partial: false,
            removed: Vec::new(),
            hardlinks,
            structural: false,
        })
    }
    pub fn report(&self) -> serde_json::Value {
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        serde_json::json!({"hits":self.hits.load(Ordering::Relaxed),"deltas":self.deltas.load(Ordering::Relaxed),
            "changed":self.changed.load(Ordering::Relaxed),"full":self.full.load(Ordering::Relaxed),
            "entries":store.items.len(),"estimatedBytes":store.bytes,"activeReads":store.active.len(),"coalescedReads":self.coalesced.load(Ordering::Relaxed),"partialReads":self.partial.load(Ordering::Relaxed),
            "leasedBytes":store.leased,"peakStoredAndLeasedEstimate":store.peak,
            "enumerateUs":self.enumerate_us.load(Ordering::Relaxed),"compactUs":self.compact_us.load(Ordering::Relaxed),
            "reuseUs":self.reuse_us.load(Ordering::Relaxed),"aliasRows":self.alias_rows.load(Ordering::Relaxed),"aliasAudits":self.alias_audits.load(Ordering::Relaxed),"unverifiedRows":self.unverified.load(Ordering::Relaxed),"structuralReads":self.structural.load(Ordering::Relaxed),"deltaReplays":self.replays.load(Ordering::Relaxed)})
    }
}

impl Drop for ListingCache {
    fn drop(&mut self) {
        self.wake_expiry();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    fn record(action: u32, name: &str) -> Vec<u8> {
        let wide: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        [
            0u32.to_le_bytes().as_slice(),
            action.to_le_bytes().as_slice(),
            (wide.len() as u32).to_le_bytes().as_slice(),
            &wide,
        ]
        .concat()
    }
    // Build 43 parser retained as a test-only reference.
    fn parse_changes_reference(bytes: &[u8]) -> Changes {
        if bytes.is_empty() {
            return Changes::Full;
        }
        let mut offset = 0usize;
        let mut names = HashSet::new();
        let mut events = Vec::new();
        let mut structural = false;
        let word = |slice: &[u8]| u32::from_le_bytes(slice.try_into().unwrap());
        loop {
            let Some(h) = bytes.get(offset..offset.saturating_add(12)) else {
                return Changes::Full;
            };
            let next = word(&h[..4]) as usize;
            let action = word(&h[4..8]);
            let len = word(&h[8..12]) as usize;
            if !matches!(
                action,
                FILE_ACTION_ADDED
                    | FILE_ACTION_REMOVED
                    | FILE_ACTION_MODIFIED
                    | FILE_ACTION_RENAMED_OLD_NAME
                    | FILE_ACTION_RENAMED_NEW_NAME
            ) || len == 0
                || !len.is_multiple_of(2)
            {
                return Changes::Full;
            }
            let Some(raw) = bytes.get(offset + 12..(offset + 12).saturating_add(len)) else {
                return Changes::Full;
            };
            let name = OsString::from_wide(
                &raw.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|v| u16::from_le_bytes([v[0], v[1]]))
                    .collect::<Vec<_>>(),
            );
            let mut components = Path::new(&name).components();
            if !matches!(components.next(),Some(Component::Normal(n)) if n==name.as_os_str())
                || components.next().is_some()
                || raw
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .any(|v| matches!(v, [0, 0] | [58, 0] | [42, 0] | [63, 0]))
            {
                return Changes::Full;
            }
            structural |= action != FILE_ACTION_MODIFIED;
            names.insert(name.clone());
            events.push((action, name));
            if names.len() > MAX_CHANGED || events.len() > 512 {
                return Changes::Full;
            }
            if next == 0 {
                if !structural {
                    return Changes::Modified(names);
                }
                let mut rename_pending = false;
                for (action, _) in &events {
                    match (*action, rename_pending) {
                        (FILE_ACTION_RENAMED_OLD_NAME, false) => rename_pending = true,
                        (FILE_ACTION_RENAMED_NEW_NAME, true) => rename_pending = false,
                        (FILE_ACTION_RENAMED_NEW_NAME, false) | (_, true) => return Changes::Full,
                        _ => {}
                    }
                }
                return if rename_pending {
                    Changes::Full
                } else {
                    Changes::Structural(events)
                };
            }
            if next < 12 + len || !next.is_multiple_of(4) {
                return Changes::Full;
            }
            let Some(pos) = offset.checked_add(next) else {
                return Changes::Full;
            };
            if pos >= bytes.len() {
                return Changes::Full;
            }
            offset = pos;
        }
    }
    fn burst(records: &[(u32, String)]) -> Vec<u8> {
        let mut result = Vec::new();
        for (i, (action, name)) in records.iter().enumerate() {
            let mut bytes = record(*action, name);
            if i + 1 < records.len() {
                let padded = (bytes.len() + 3) & !3;
                bytes.resize(padded, 0);
                bytes[..4].copy_from_slice(&(padded as u32).to_le_bytes());
            }
            result.extend(bytes);
        }
        result
    }
    #[test]
    fn batch611_notification_bursts_match_build43() {
        for count in [0, 1, 16, 128, 129, 512, 513] {
            for distinct in [1, 8, 128, 129, 513] {
                let events: Vec<_> = (0..count)
                    .map(|i| {
                        (
                            FILE_ACTION_MODIFIED,
                            format!("\u{d55c}{}-item.txt", i % distinct),
                        )
                    })
                    .collect();
                let data = burst(&events);
                assert_eq!(parse_changes(&data), parse_changes_reference(&data));
            }
        }
        let events = vec![
            (FILE_ACTION_MODIFIED, "a".into()),
            (FILE_ACTION_RENAMED_OLD_NAME, "a".into()),
            (FILE_ACTION_RENAMED_NEW_NAME, "A".into()),
            (FILE_ACTION_MODIFIED, "A".into()),
            (FILE_ACTION_REMOVED, "A".into()),
            (FILE_ACTION_ADDED, "b".into()),
        ];
        let data = burst(&events);
        assert_eq!(
            parse_changes(&data),
            Changes::Structural(
                events
                    .into_iter()
                    .map(|(a, n)| (a, OsString::from(n)))
                    .collect()
            )
        );
        for i in 0..data.len() {
            assert_eq!(
                parse_changes(&data[..i]),
                parse_changes_reference(&data[..i])
            );
        }
        for i in 0..data.len() {
            let mut corrupted = data.clone();
            corrupted[i] ^= 0xff;
            assert_eq!(
                parse_changes(&corrupted),
                parse_changes_reference(&corrupted)
            );
        }
    }
    #[test]
    #[ignore = "explicit notification parser benchmark"]
    fn batch611_notification_parser_benchmark() {
        use std::hint::black_box;
        for distinct in [8, 128] {
            let events: Vec<_> = (0..384)
                .map(|i| {
                    (
                        FILE_ACTION_MODIFIED,
                        format!("\u{d55c}\u{ae00}-file-{:04}.txt", i % distinct),
                    )
                })
                .collect();
            let data = burst(&events);
            assert_eq!(parse_changes(&data), parse_changes_reference(&data));
            for _ in 0..3 {
                let t = Instant::now();
                for _ in 0..100 {
                    black_box(parse_changes_reference(black_box(&data)));
                }
                let before = t.elapsed();
                let t = Instant::now();
                for _ in 0..100 {
                    black_box(parse_changes(black_box(&data)));
                }
                let after = t.elapsed();
                println!(
                    "B611 distinct={distinct} records=384 loops=100 before_us={} after_us={}",
                    before.as_micros(),
                    after.as_micros()
                );
            }
        }
    }
    #[test]
    fn verification_chunks_balance_actual_regular_file_work() {
        fn row(i: usize, dir: bool, reparse: bool) -> Entry {
            Entry {
                path: (PathBuf::from(format!("item-{i}"))).into(),
                name: format!("item-{i}"),
                is_dir: dir,
                size: 0,
                modified: None,
                hidden: false,
                attributes: if reparse {
                    FILE_ATTRIBUTE_REPARSE_POINT
                } else {
                    0
                },
                drive: false,
            }
        }
        for layout in 0..4 {
            let rows: Vec<_> = (0..12_301)
                .map(|i| match layout {
                    0 => row(i, false, false),
                    1 => row(i, i < 8000, i >= 12_101),
                    2 => row(i, i % 5 == 0, i % 7 == 0),
                    _ => row(i, i >= 4101, false),
                })
                .collect();
            let regulars = rows
                .iter()
                .filter(|e| !e.is_dir && e.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0)
                .count();
            for workers in [1, 2, 4, 8, 11] {
                let ends = verification_chunk_ends(&rows, regulars, workers);
                assert!(ends.len() <= workers);
                assert_eq!(ends.last(), Some(&rows.len()));
                let mut start = 0;
                let mut covered = 0;
                let target = regulars.div_ceil(workers);
                for end in ends {
                    assert!(end > start);
                    let count = rows[start..end]
                        .iter()
                        .filter(|e| !e.is_dir && e.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0)
                        .count();
                    assert!((1..=target).contains(&count));
                    covered += count;
                    start = end;
                }
                assert_eq!(covered, regulars);
                assert_eq!(start, rows.len());
            }
        }
    }
    #[test]
    fn native_directory_ids_correct_stale_hardlink_metadata() {
        let root = std::env::temp_dir().join(format!(
            "ndr-link-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let a = root.join("a.bin");
        let b = root.join("alias.bin");
        let c = root.join("c.bin");
        fs::write(&a, b"short").unwrap();
        fs::hard_link(&a, &b).unwrap();
        fs::write(&c, b"other").unwrap();
        fs::write(&a, vec![7; 500]).unwrap();
        let cancel = AtomicBool::new(false);
        let first = scan_ids(&root, true, &cancel)
            .unwrap()
            .expect("NTFS test fixture")
            .entries;
        assert_eq!(first.len(), 3);
        for e in first.iter().filter(|e| e.path == a || e.path == b) {
            let fresh = fs::symlink_metadata(e.path.as_path()).unwrap();
            assert_eq!(e.size, 500);
            assert_eq!(e.modified, fresh.modified().ok());
            assert_eq!(e.attributes, fresh.file_attributes());
        }
        let legacy = fsops::list_dir(&root, true).unwrap();
        assert_eq!(
            first.iter().map(|e| &e.name).collect::<Vec<_>>(),
            legacy.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        let cache = ListingCache::default();
        let initial = cache
            .read_revision(&root, false, false, true, &cancel, None)
            .unwrap();
        fs::write(&b, vec![1; 702]).unwrap();
        std::thread::sleep(Duration::from_millis(180));
        let changed = cache
            .read_revision(&root, false, true, true, &cancel, initial.revision)
            .unwrap();
        assert!(changed.hardlinks);
        assert_eq!(
            changed
                .entries
                .iter()
                .filter(|e| e.path == a || e.path == b)
                .map(|e| e.size)
                .collect::<Vec<_>>(),
            vec![702, 702]
        );
        let uncached = cache
            .read_revision(&root, false, false, false, &cancel, None)
            .unwrap();
        assert_eq!(
            uncached
                .entries
                .iter()
                .filter(|e| e.path == a || e.path == b)
                .map(|e| e.size)
                .collect::<Vec<_>>(),
            vec![702, 702]
        );
        drop(cache);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cross_directory_aliases_are_fresh_on_initial_and_cached_read() {
        let root = std::env::temp_dir().join(format!(
            "ndr-cross-links-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let left = root.join("left");
        let right = root.join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        let a = left.join("a.bin");
        let b = right.join("alias.bin");
        fs::write(&a, vec![0; 100]).unwrap();
        fs::hard_link(&a, &b).unwrap();
        fs::write(&a, vec![1; 32768]).unwrap();
        let cache = ListingCache::default();
        let cancel = AtomicBool::new(false);
        let first = cache
            .read_revision(&right, true, true, true, &cancel, None)
            .unwrap();
        assert!(first.hardlinks);
        assert_eq!(first.entries[0].size, 32768);
        fs::write(&a, vec![2; 65536]).unwrap();
        let next = cache
            .read_revision(&right, true, true, true, &cancel, first.revision)
            .unwrap();
        assert_eq!(next.entries[0].size, 65536);
        assert!(next.hardlinks);
        drop(cache);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn periodic_alias_audit_discovers_a_new_external_hardlink() {
        let root = std::env::temp_dir().join(format!(
            "ndr-late-link-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let left = root.join("left");
        let outside = root.join("outside");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let a = left.join("a.bin");
        let b = outside.join("alias.bin");
        fs::write(&a, [0u8; 100]).unwrap();
        let cache = ListingCache::default();
        let cancel = AtomicBool::new(false);
        let initial = cache
            .read_revision(&left, true, true, true, &cancel, None)
            .unwrap();
        assert!(!initial.hardlinks);
        assert_eq!(initial.entries[0].size, 100);
        fs::hard_link(&a, &b).unwrap();
        fs::write(&b, vec![1u8; 65536]).unwrap();
        // Age the audit timestamp, not the directory snapshot. This is the
        // same path as the real 10-second background verification.
        {
            let mut store = cache.store.lock().unwrap();
            store
                .items
                .get_mut(&(left.clone(), true))
                .unwrap()
                .alias_audited = Instant::now() - ALIAS_AUDIT_AGE;
        }
        let changed = cache
            .read_revision(&left, true, true, true, &cancel, initial.revision)
            .unwrap();
        assert!(changed.hardlinks);
        assert_eq!(changed.entries[0].size, 65536);
        assert_eq!(cache.report()["aliasAudits"], 1);
        drop(cache);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn compact_native_name_and_single_owner() {
        use std::os::windows::ffi::OsStringExt;
        let root = PathBuf::from(r"C:\fixture");
        let native = OsString::from_wide(&[0x0061, 0xd800, 0x002e, 0x0074]);
        let entry = Entry {
            path: (root.join(&native)).into(),
            name: native.to_string_lossy().into_owned(),
            is_dir: false,
            size: 42,
            modified: None,
            hidden: true,
            attributes: 2,
            drive: false,
        };
        let compact = CachedEntry::from_entry(&entry).unwrap();
        assert_eq!(compact.name.as_ref(), native.as_os_str());
        assert_eq!(
            std::mem::size_of::<Box<OsStr>>(),
            2 * std::mem::size_of::<usize>()
        );
        assert!(std::mem::size_of::<Box<OsStr>>() < std::mem::size_of::<OsString>());
        let rebuilt = compact.materialize(&EntryPath::shared_parent(&root));
        assert_eq!(rebuilt.path, entry.path);
        assert_eq!(rebuilt.name, entry.name);
        assert_eq!(rebuilt.size, 42);
        assert!(rebuilt.hidden);
        let cache = ListingCache::default();
        let key = (root, false);
        let (lease, _) = cache.begin(key.clone()).unwrap();
        assert!(cache.begin(key.clone()).is_none());
        cache.clear();
        assert_ne!(lease.epoch, cache.store.lock().unwrap().epoch);
        drop(lease);
        assert!(cache.begin(key).is_some());
    }

    #[test]
    fn batch4161_exact_native_name_probe_reuses_buffer_without_accepting_aliases() {
        let root = std::env::temp_dir().join(format!(
            "ndr-exact-probe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("Exact-\u{D55C}.txt"), b"owned").unwrap();
        fs::create_dir(root.join("folder")).unwrap();
        let mut wide = Vec::with_capacity(1024);
        let ptr = wide.as_ptr();
        assert_eq!(
            exact_present(&root, OsStr::new("Exact-\u{D55C}.txt"), &mut wide),
            Ok(true)
        );
        assert_ne!(
            exact_present(&root, OsStr::new("EXACT-\u{D55C}.TXT"), &mut wide),
            Ok(true)
        );
        assert_eq!(
            exact_present(&root, OsStr::new("missing.txt"), &mut wide),
            Ok(false)
        );
        assert_eq!(
            exact_present(&root, OsStr::new("folder"), &mut wide),
            Err(())
        );
        assert_eq!(wide.as_ptr(), ptr);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn batch4681_publish_transfers_lease_accounting_and_clear_rejects_old_epoch() {
        let root = std::env::temp_dir().join(format!(
            "ndr-lease-transfer-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("owned.txt"), b"x").unwrap();
        let cache = ListingCache::default();
        let cancel = AtomicBool::new(false);
        let read = cache
            .read_revision(&root, false, false, true, &cancel, None)
            .unwrap();
        if read.revision.is_some() {
            let key = (root.clone(), false);
            let (mut lease, old) = cache.begin(key.clone()).unwrap();
            let old = old.unwrap();
            let bytes = old.bytes;
            assert_eq!(cache.report()["leasedBytes"], bytes);
            assert!(cache.put(&mut lease, old));
            assert_eq!(cache.report()["leasedBytes"], 0);
            assert_eq!(cache.report()["estimatedBytes"], bytes);
            assert_eq!(cache.report()["activeReads"], 1);
            assert!(cache.begin(key.clone()).is_none());
            drop(lease);
            let (mut lease, old) = cache.begin(key).unwrap();
            cache.clear();
            assert!(!cache.put(&mut lease, old.unwrap()));
            drop(lease);
            assert_eq!(cache.report()["leasedBytes"], 0);
            assert_eq!(cache.report()["entries"], 0);
        }
        drop(cache);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn batch4682_expiry_worker_wakes_on_publication_and_exits_when_empty() {
        let root = std::env::temp_dir().join(format!(
            "ndr-expiry-wake-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("owned.txt"), b"x").unwrap();
        let cache = Arc::new(ListingCache::default());
        let worker = ListingCache::start_expiry_worker(&cache).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while cache.expiry_thread.get().is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let cancel = AtomicBool::new(false);
        if cache
            .read_revision(&root, false, false, true, &cancel, None)
            .unwrap()
            .revision
            .is_some()
        {
            let key = (root.clone(), false);
            let (mut lease, old) = cache.begin(key).unwrap();
            let mut old = old.unwrap();
            old.created = Instant::now() - MAX_AGE + Duration::from_millis(120);
            assert!(cache.put(&mut lease, old));
            drop(lease);
            let deadline = Instant::now() + Duration::from_secs(5);
            while cache.report()["entries"] != 0 {
                assert!(Instant::now() < deadline, "expiry worker did not wake");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let weak = Arc::downgrade(&cache);
        drop(cache);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !worker.is_finished() {
            assert!(
                Instant::now() < deadline,
                "worker retained cache while parked"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        worker.join().unwrap();
        assert!(weak.upgrade().is_none());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn revision_delta_expiry_and_structural_patch() {
        let root = std::env::temp_dir().join(format!(
            "ndr-delta-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        fs::write(&a, b"a").unwrap();
        fs::write(&b, b"bb").unwrap();
        let cache = ListingCache::default();
        let cancel = AtomicBool::new(false);
        let first = cache
            .read_revision(&root, false, false, true, &cancel, None)
            .unwrap();
        let Some(base) = first.revision else {
            fs::remove_dir_all(&root).unwrap();
            return;
        };
        fs::write(&a, b"longer").unwrap();
        std::thread::sleep(Duration::from_millis(180));
        let partial = cache
            .read_revision(&root, false, true, true, &cancel, Some(base))
            .unwrap();
        assert!(partial.partial);
        assert_eq!(partial.entries.len(), 1);
        assert_eq!(partial.entries[0].size, 6);
        assert_ne!(partial.revision, Some(base));
        let stale = cache
            .read_revision(&root, false, true, true, &cancel, Some(base))
            .unwrap();
        assert!(stale.partial);
        assert_eq!(stale.entries.len(), 1);
        assert_eq!(stale.revision, partial.revision);
        assert_eq!(cache.report()["deltaReplays"], 1);
        fs::rename(&a, root.join("c.txt")).unwrap();
        std::thread::sleep(Duration::from_millis(180));
        let renamed = cache
            .read_revision(&root, false, true, true, &cancel, stale.revision)
            .unwrap();
        assert!(renamed.partial);
        assert!(renamed.structural);
        assert_eq!(renamed.entries.len(), 1);
        assert_eq!(renamed.removed, vec![OsString::from("a.txt")]);
        assert!(renamed.entries.iter().any(|e| e.name == "c.txt"));
        if let Some(snapshot) = cache
            .store
            .lock()
            .unwrap()
            .items
            .get_mut(&(root.clone(), false))
        {
            snapshot.created = Instant::now() - MAX_AGE - Duration::from_secs(1);
        }
        cache.expire();
        assert_eq!(cache.report()["entries"], 0);
        drop(cache);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn batch1101_folder_names_borrow_preserves_pane_notifications() {
        let root = std::env::temp_dir().join(format!(
            "ndr-tree-shared-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir(root.join("hidden")).unwrap();
        native::set_attributes(&root.join("hidden"), false, true).unwrap();
        fs::write(root.join("ordinary.txt"), b"x").unwrap();
        let cache = ListingCache::default();
        let cancel = AtomicBool::new(false);
        cache
            .read_revision(&root, false, false, true, &cancel, None)
            .unwrap();
        assert_eq!(
            cache.current_folder_names(&root, false, &cancel).unwrap(),
            vec!["a"]
        );
        assert!(cache.current_folder_names(&root, true, &cancel).is_none());
        let first = cache
            .read_revision(&root, true, false, true, &cancel, None)
            .unwrap();
        assert!(
            first.revision.is_some(),
            "local fixture must support the directory journal"
        );
        assert_eq!(
            cache.current_folder_names(&root, false, &cancel).unwrap(),
            vec!["a"]
        );
        let mut all = cache.current_folder_names(&root, true, &cancel).unwrap();
        all.sort();
        assert_eq!(all, vec!["a", "hidden"]);
        fs::write(root.join("new.txt"), b"new").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(cache.current_folder_names(&root, true, &cancel).is_none());
        let read = cache
            .read_revision(&root, true, true, true, &cancel, first.revision)
            .unwrap();
        assert!(
            read.partial && read.structural,
            "F10 must not consume the pane journal"
        );
        assert!(
            read.entries
                .iter()
                .any(|e| e.name == "new.txt" && !e.is_dir)
        );
        fs::create_dir(root.join("b")).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(cache.current_folder_names(&root, true, &cancel).is_none());
        let refreshed = cache
            .read_revision(&root, true, true, true, &cancel, read.revision)
            .unwrap();
        assert!(
            !refreshed.partial,
            "directory edits use the original safe full fallback"
        );
        assert!(refreshed.entries.iter().any(|e| e.name == "b" && e.is_dir));
        let mut names = cache.current_folder_names(&root, false, &cancel).unwrap();
        names.sort();
        assert_eq!(names, vec!["a", "b"]);
        cancel.store(true, Ordering::Relaxed);
        assert!(cache.current_folder_names(&root, true, &cancel).is_none());
        drop(cache);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn batch1361_folder_coverage_matches_f10_visibility() {
        let root = PathBuf::from(r"C:\fixture");
        let entry = |name: &str, is_dir: bool, attributes: u32| Entry {
            path: (root.join(name)).into(),
            name: name.into(),
            is_dir,
            size: 0,
            modified: None,
            hidden: attributes & 2 != 0,
            attributes,
            drive: false,
        };
        let mut entries = vec![
            entry("system-file", false, 4),
            entry("plain", true, 16),
            entry("hidden", true, 18),
            entry("reparse", true, 16 | 4 | 1024),
        ];
        let c = folder_coverage(&entries, false);
        assert!(c.visible && !c.all);
        assert!(folder_coverage(&entries, true).all);
        entries.push(entry("system-dir", true, 16 | 4));
        let c = folder_coverage(&entries, false);
        assert!(!c.visible && !c.all);
        let compact: Vec<_> = entries
            .iter()
            .map(|e| CachedEntry::from_entry(e).unwrap())
            .collect();
        assert_eq!(folder_rows(&compact), vec![1, 2, 4]);
        assert!(!FolderCoverage::default().permits(false));
    }

    #[test]
    fn real_create_remove_and_raw_order_fallback() {
        let root = std::env::temp_dir().join(format!(
            "ndr-structure-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("m.txt"), b"x").unwrap();
        let cache = ListingCache::default();
        let cancel = AtomicBool::new(false);
        let first = cache
            .read_revision(&root, true, true, true, &cancel, None)
            .unwrap();
        fs::write(root.join("a.txt"), b"new").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let add = cache
            .read_revision(&root, true, true, true, &cancel, first.revision)
            .unwrap();
        assert!(add.partial && add.structural);
        assert_eq!(add.entries[0].name, "a.txt");
        assert!(add.removed.is_empty());
        let twin = cache
            .read_revision(&root, true, true, true, &cancel, first.revision)
            .unwrap();
        assert!(twin.partial && twin.structural);
        assert_eq!(twin.revision, add.revision);
        assert_eq!(twin.entries[0].name, "a.txt");
        fs::remove_file(root.join("m.txt")).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let del = cache
            .read_revision(&root, true, true, true, &cancel, add.revision)
            .unwrap();
        assert!(del.partial && del.structural);
        assert!(del.entries.is_empty());
        assert_eq!(del.removed, vec![OsString::from("m.txt")]);
        let raw = cache
            .read_revision(&root, true, true, true, &cancel, None)
            .unwrap();
        assert!(!raw.partial);
        assert_eq!(raw.entries.len(), 1);
        assert_eq!(raw.entries[0].name, "a.txt");
        drop(cache);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn parser_rejects_overflow_invalid_paths_and_rename() {
        assert_eq!(parse_changes(&[]), Changes::Full);
        assert_eq!(
            parse_changes(&record(FILE_ACTION_RENAMED_OLD_NAME, "a.txt")),
            Changes::Full
        );
        for name in ["", "..", r"dir\child", r"C:\a", "a:stream", "a\0b"] {
            assert_eq!(
                parse_changes(&record(FILE_ACTION_MODIFIED, name)),
                Changes::Full,
                "{name}"
            )
        }
        let b = record(FILE_ACTION_MODIFIED, "\u{d55c}\u{ae00}.txt");
        assert!(
            matches!(parse_changes(&b),Changes::Modified(n) if n.contains(&OsString::from("\u{d55c}\u{ae00}.txt")))
        );
        for n in 0..b.len() {
            assert_eq!(parse_changes(&b[..n]), Changes::Full)
        }
    }
    #[test]
    fn actual_directory_cache_reuses_and_updates_only_modified_file() {
        let root = std::env::temp_dir().join(format!(
            "ndr-list-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        fs::write(&a, b"a").unwrap();
        fs::write(&b, b"bb").unwrap();
        let cache = ListingCache::default();
        let cancel = AtomicBool::new(false);
        assert_eq!(
            cache
                .read(&root, false, false, true, &cancel)
                .unwrap()
                .len(),
            2
        );
        if !supported_local_path(&root) || cache.report()["entries"] != 1 {
            println!("SKIP unsupported directory notification environment");
            fs::remove_dir_all(&root).unwrap();
            return;
        }
        assert_eq!(
            cache.read(&root, false, true, true, &cancel).unwrap().len(),
            2
        );
        assert_eq!(cache.report()["hits"], 1);
        fs::write(&a, b"updated").unwrap();
        std::thread::sleep(Duration::from_millis(180));
        let entries = cache.read(&root, false, true, true, &cancel).unwrap();
        assert_eq!(entries.iter().find(|e| e.path == a).unwrap().size, 7);
        assert_eq!(cache.report()["deltas"], 1, "{}", cache.report());
        assert_eq!(cache.report()["changed"], 1);
        fs::rename(&a, root.join("c.txt")).unwrap();
        std::thread::sleep(Duration::from_millis(120));
        let entries = cache.read(&root, false, true, true, &cancel).unwrap();
        assert!(
            entries.iter().any(|e| e.name == "c.txt") && !entries.iter().any(|e| e.name == "a.txt")
        );
        assert_eq!(cache.report()["full"], 2, "{}", cache.report());
        drop(cache);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn replaced_directory_is_never_replayed_and_cache_is_bounded() {
        let root = std::env::temp_dir().join(format!(
            "ndr-cache-replace-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let dir = root.join("current");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("old.txt"), b"old").unwrap();
        let cache = ListingCache::default();
        let cancel = AtomicBool::new(false);
        cache.read(&dir, false, false, true, &cancel).unwrap();
        fs::rename(&dir, root.join("previous")).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("new.txt"), b"new").unwrap();
        let rows = cache.read(&dir, false, true, true, &cancel).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "new.txt");
        for i in 0..8 {
            let dir = root.join(format!("dir-{i}"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("file.txt"), b"fixture").unwrap();
            cache.read(&dir, false, false, true, &cancel).unwrap();
        }
        let report = cache.report();
        assert!(report["entries"].as_u64().unwrap() <= MAX_SNAPSHOTS as u64);
        assert!(report["estimatedBytes"].as_u64().unwrap() <= CACHE_BYTES as u64);
        drop(cache);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn directory_access_denied_and_sharing_violations_retry_with_a_bound() {
        let cancel = AtomicBool::new(false);
        let attempts = Cell::new(0);
        let result = retry_transient_listing(&cancel, &[Duration::ZERO; 3], || {
            attempts.set(attempts.get() + 1);
            if attempts.get() < 3 {
                Err("Access is denied. (os error 5)".into())
            } else {
                Ok("listed")
            }
        });
        assert_eq!(result, Ok("listed"));
        assert_eq!(attempts.get(), 3);

        let attempts = Cell::new(0);
        let result = retry_transient_listing(&cancel, &[Duration::ZERO; 2], || {
            attempts.set(attempts.get() + 1);
            if attempts.get() == 1 {
                Err("The process cannot access the file because it is being used by another process. (os error 32)".into())
            } else if attempts.get() == 2 {
                Err("The process cannot access the file because another process has locked a portion of the file. (os error 33)".into())
            } else {
                Ok(42)
            }
        });
        assert_eq!(result, Ok(42));
        assert_eq!(attempts.get(), 3);

        let attempts = Cell::new(0);
        let result = retry_transient_listing(&cancel, &[Duration::ZERO; 3], || {
            attempts.set(attempts.get() + 1);
            Err::<(), _>("Access is denied. (os error 5)".into())
        });
        assert_eq!(result, Err("Access is denied. (os error 5)".into()));
        assert_eq!(attempts.get(), 4, "initial attempt plus three retries");
    }

    #[test]
    fn non_transient_listing_errors_and_cancellation_are_not_retried() {
        let cancel = AtomicBool::new(false);
        let attempts = Cell::new(0);
        let result = retry_transient_listing(&cancel, &[Duration::ZERO; 3], || {
            attempts.set(attempts.get() + 1);
            Err::<(), _>("The system cannot find the file specified. (os error 2)".into())
        });
        assert_eq!(
            result,
            Err("The system cannot find the file specified. (os error 2)".into())
        );
        assert_eq!(attempts.get(), 1);

        let attempts = Cell::new(0);
        let result = retry_transient_listing(&cancel, &[Duration::ZERO; 3], || {
            attempts.set(attempts.get() + 1);
            cancel.store(true, Ordering::Relaxed);
            Err::<(), _>("Access is denied. (os error 5)".into())
        });
        assert_eq!(result, Err("Cancelled".into()));
        assert_eq!(attempts.get(), 1);
    }
}
