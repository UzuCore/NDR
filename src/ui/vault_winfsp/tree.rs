//! One authenticated WinFsp volume per unlocked .ndr container. Unlike the
//! legacy single-file transport, this exposes the complete directory tree to
//! Explorer, ordinary Windows applications, and their copy/create/rename/delete
//! APIs. All bytes remain encrypted inside the physical .ndr file.
use super::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const NOT_EMPTY: i32 = 0xC0000101u32 as i32;
const NAME_COLLISION: i32 = 0xC0000035u32 as i32;
const FILE_IS_DIRECTORY: i32 = 0xC00000BAu32 as i32;
const SHARING_VIOLATION: i32 = 0xC0000043u32 as i32;
const DELETE_ON_CLOSE: u32 = 0x00001000;

fn key_for(path: &str) -> String {
    path.replace('/', "\\").to_lowercase()
}

/// A short-lived write reservation serializes an NDR multi-frame transfer
/// against the filesystem writer; it never keeps decrypted temp files.
pub(crate) struct TransferReservation(Arc<AtomicBool>);
impl Drop for TransferReservation {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct TreeData {
    vault: Vault,
    gate: Arc<Mutex<()>>,
    transfer_active: Arc<AtomicBool>,
    revoked: Arc<AtomicBool>,
    files: HashMap<String, Arc<Mutex<MountData>>>,
    revision: u64,
    open_handles: usize,
    pending_deletes: usize,
    last_error: Option<String>,
}

impl TreeData {
    /// Close has no way to report a failed final save to the application that
    /// supplied the handle. Retry those closed-but-dirty file objects before
    /// unmount admission so a transient failure does not strand edits behind
    /// an `open_handles` count that can never reach the failed object again.
    fn retry_closed_dirty_files(&mut self) -> Result<(), String> {
        let candidates: Vec<_> = self
            .files
            .values()
            .filter(|file| {
                file.lock()
                    .is_ok_and(|file| file.open_files == 0 && file.dirty)
            })
            .cloned()
            .collect();
        if candidates.is_empty() {
            return Ok(());
        }
        if self.transfer_active.load(Ordering::Acquire) {
            let error = "Cannot save closed encrypted files during an active transfer".to_owned();
            self.last_error = Some(error.clone());
            return Err(error);
        }
        // Callers hold the tree lock, which prevents a new open or transfer
        // reservation from racing this recovery. Keep the existing lock order:
        // TreeData -> writer gate -> per-file MountData.
        let gate = Arc::clone(&self.gate);
        let _writer = gate.lock().map_err(|error| error.to_string())?;
        let mut first_error = None;
        let mut committed = false;
        for file in candidates {
            let mut file = file.lock().map_err(|error| error.to_string())?;
            if file.open_files != 0 || !file.dirty {
                continue;
            }
            match file.commit_with_gate() {
                Ok(()) => committed = true,
                Err(error) => {
                    let message = format!("Unsaved encrypted file {}: {error}", file.name);
                    self.last_error = Some(message.clone());
                    first_error.get_or_insert(message);
                }
            }
        }
        if committed {
            self.revision = self.revision.wrapping_add(1);
            if first_error.is_none() {
                self.last_error = None;
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn check_disconnect(&self) -> Result<(), String> {
        if self.open_handles != 0 {
            return Err("Close external applications using the encrypted drive".into());
        }
        if self.files.values().any(|file| {
            !file
                .lock()
                .is_ok_and(|file| !file.dirty && file.last_error.is_none())
        }) {
            return Err("An encrypted file has uncommitted edits".into());
        }
        Ok(())
    }

    fn refresh(&mut self) -> winfsp::Result<()> {
        let result = {
            let _writer = self.gate.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
            self.vault.reload_after_mount()
        };
        result.map_err(|e| {
            eprintln!("NDR WinFsp tree refresh failed: {e}");
            fs_error(INTERNAL_ERROR)
        })
    }

    fn lookup(&self, path: &str) -> winfsp::Result<VaultItem> {
        if path.is_empty() || path == "\\" {
            return Ok(VaultItem {
                id: 1,
                name: String::new(),
                folder: true,
                size: 0,
                attributes: 0x10,
                creation_time: 0,
                last_access_time: 0,
                last_write_time: 0,
                change_time: 0,
            });
        }
        let mut current = 1;
        let mut last = None;
        for component in path.trim_matches('\\').split('\\') {
            if component.is_empty() || component == "." {
                continue;
            }
            if component == ".." {
                return Err(fs_error(ACCESS_DENIED));
            }
            let node = self
                .vault
                .find_child(current, component)
                .map_err(|_| fs_error(NOT_FOUND))?
                .ok_or_else(|| fs_error(NOT_FOUND))?;
            current = node.id;
            last = Some(node);
        }
        last.ok_or_else(|| fs_error(NOT_FOUND))
    }

    fn parent_name(&self, path: &str) -> winfsp::Result<(i64, String)> {
        let parts: Vec<_> = path
            .trim_matches('\\')
            .split('\\')
            .filter(|p| !p.is_empty())
            .collect();
        if parts.is_empty() {
            return Err(fs_error(ACCESS_DENIED));
        }
        let name = parts.last().unwrap().to_string();
        if name == "." || name == ".." {
            return Err(fs_error(ACCESS_DENIED));
        }
        let mut folder = 1;
        for part in &parts[..parts.len() - 1] {
            if *part == "." || *part == ".." {
                return Err(fs_error(ACCESS_DENIED));
            }
            let item = self
                .vault
                .find_child(folder, part)
                .map_err(|_| fs_error(NOT_FOUND))?
                .ok_or_else(|| fs_error(NOT_FOUND))?;
            if !item.folder {
                return Err(fs_error(NOT_FOUND));
            }
            folder = item.id;
        }
        Ok((folder, name))
    }

    fn create_file(
        &mut self,
        node: &VaultItem,
        key: String,
        parent: i64,
    ) -> winfsp::Result<Arc<Mutex<MountData>>> {
        if let Some(file) = self.files.get(&key) {
            let mut cached = file.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
            if cached.id == node.id {
                cached.open_files += 1;
                return Ok(Arc::clone(file));
            }
            // A panel-side replacement must never attach a new open
            // to the old file object's cached plaintext.
            if cached.open_files != 0 || cached.dirty || cached.last_error.is_some() {
                return Err(fs_error(SHARING_VIOLATION));
            }
            drop(cached);
            self.files.remove(&key);
        }
        let vault = self
            .vault
            .fork_for_mount()
            .map_err(|_| fs_error(INTERNAL_ERROR))?;
        let file = Arc::new(Mutex::new(MountData {
            vault,
            id: node.id,
            parent,
            name: node.name.clone(),
            size: node.size.max(0) as u64,
            original_size: node.size.max(0) as u64,
            pages: BTreeMap::new(),
            staged_pages: BTreeMap::new(),
            read_cache: None,
            previous_read: None,
            truncate_floor: None,
            dirty: false,
            last_error: None,
            saved_revision: 0,
            open_files: 1,
            closing: false,
            writer_gate: Arc::clone(&self.gate),
        }));
        self.files.insert(key, Arc::clone(&file));
        Ok(file)
    }

    fn metadata_write<T>(
        &mut self,
        f: impl FnOnce(&mut Vault) -> Result<T, String>,
    ) -> winfsp::Result<T> {
        self.metadata_write_impl(false, f)
    }

    fn metadata_write_impl<T>(
        &mut self,
        admitted_delete: bool,
        f: impl FnOnce(&mut Vault) -> Result<T, String>,
    ) -> winfsp::Result<T> {
        let gate = Arc::clone(&self.gate);
        let transfer = Arc::clone(&self.transfer_active);
        let result = {
            let _writer = gate.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
            if self.revoked.load(Ordering::Acquire) && !admitted_delete {
                return Err(fs_error(ACCESS_DENIED));
            }
            // We already own the TreeData mutex here. Waiting on an NDR
            // multi-frame transfer would deadlock the GUI: it polls the
            // same tree for status before advancing to its next chunk.
            // Return a standard Windows sharing violation instead; ordinary
            // Explorer copy/move can retry after the short transfer ends.
            if transfer.load(Ordering::Acquire) {
                return Err(fs_error(SHARING_VIOLATION));
            }
            self.vault.reload_after_mount().and_then(|()| {
                if self.vault.backing_removed() {
                    return Err("Encrypted container was removed or replaced".into());
                }
                f(&mut self.vault)
            })
        };
        let result = result.map_err(|error| {
            self.last_error = Some(error.clone());
            eprintln!("NDR WinFsp tree write failed: {error}");
            fs_error(INTERNAL_ERROR)
        })?;
        self.revision = self.revision.wrapping_add(1);
        Ok(result)
    }

    fn check_delete_admission(&self) -> winfsp::Result<()> {
        if self.revoked.load(Ordering::Acquire) {
            return Err(fs_error(ACCESS_DENIED));
        }
        if self.transfer_active.load(Ordering::Acquire) {
            return Err(fs_error(SHARING_VIOLATION));
        }
        Ok(())
    }

    fn set_delete_pending(&mut self, handle: &TreeHandle, pending: bool) {
        let was_pending = handle.delete_pending().swap(pending, Ordering::AcqRel);
        match (was_pending, pending) {
            (false, true) => self.pending_deletes += 1,
            (true, false) => self.pending_deletes = self.pending_deletes.saturating_sub(1),
            _ => {}
        }
    }
}

enum TreeHandle {
    Directory(i64, AtomicBool),
    File {
        state: Arc<Mutex<MountData>>,
        deleted: AtomicBool,
        delete_pending: AtomicBool,
    },
}
impl TreeHandle {
    fn delete_pending(&self) -> &AtomicBool {
        match self {
            Self::Directory(_, pending) => pending,
            Self::File { delete_pending, .. } => delete_pending,
        }
    }
}

struct TreeFs {
    state: Arc<Mutex<TreeData>>,
}

impl TreeFs {
    fn info(id: i64, folder: bool, size: u64) -> FileInfo {
        FileInfo {
            file_attributes: if folder { 0x10 } else { 0x20 },
            file_size: if folder { 0 } else { size },
            allocation_size: if folder {
                0
            } else {
                size.div_ceil(4096) * 4096
            },
            index_number: id as u64,
            ..FileInfo::default()
        }
    }

    fn info_item(item: &VaultItem, size: u64) -> FileInfo {
        let mut info = Self::info(item.id, item.folder, size);
        info.file_attributes = item.attributes;
        info.creation_time = item.creation_time;
        info.last_access_time = item.last_access_time;
        info.last_write_time = item.last_write_time;
        info.change_time = item.change_time;
        info
    }

    fn stat_handle(&self, handle: &TreeHandle) -> winfsp::Result<FileInfo> {
        let (id, size) = match handle {
            TreeHandle::Directory(id, _) => (*id, 0),
            TreeHandle::File { state, .. } => {
                let file = state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
                (file.id, file.size)
            }
        };
        let mut shared = self.state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
        // Flush/Close can commit a new authenticated index and replace a
        // file's internal id. Refresh this cached view before stat'ing that
        // open handle or Windows receives a false ERROR_FILE_NOT_FOUND on
        // FlushFileBuffers, even though the editor's save succeeded.
        shared.refresh()?;
        let item = shared
            .vault
            .entry_info(id)
            .map_err(|_| fs_error(NOT_FOUND))?;
        Ok(Self::info_item(&item, size))
    }

    fn with_file<R>(
        &self,
        context: &TreeHandle,
        f: impl FnOnce(&mut MountData) -> winfsp::Result<R>,
    ) -> winfsp::Result<R> {
        let TreeHandle::File { state, deleted, .. } = context else {
            return Err(fs_error(FILE_IS_DIRECTORY));
        };
        if deleted.load(Ordering::Acquire) {
            return Err(fs_error(NOT_FOUND));
        }
        let mut state = state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
        f(&mut state)
    }

    fn flush_file(&self, context: &TreeHandle) -> winfsp::Result<()> {
        let TreeHandle::File { state, deleted, .. } = context else {
            return Ok(());
        };
        if deleted.load(Ordering::Acquire) {
            return Ok(());
        }
        // Clean read handles do not need a writer reservation at all.
        // Otherwise their Close callback can wait for an unrelated
        // multi-frame import, despite having nothing to flush.
        if !state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?.dirty {
            return Ok(());
        }
        let shared = self.state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
        // Do not hold tree mutex while executing a file commit: the driver
        // may issue concurrent metadata callbacks.
        let gate = Arc::clone(&shared.gate);
        let pending = Arc::clone(&shared.transfer_active);
        drop(shared);
        let _writer = loop {
            let lock = gate.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
            if !pending.load(Ordering::Acquire) {
                break lock;
            }
            drop(lock);
            std::thread::sleep(Duration::from_millis(12));
        };
        let result = {
            let mut file = state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
            let before = file.saved_revision;
            match file.commit_with_gate() {
                Ok(()) => Ok(file.saved_revision != before),
                Err(error) => {
                    eprintln!("NDR WinFsp encrypted save failed: {error}");
                    Err(error)
                }
            }
        };
        drop(_writer);
        let result = match result {
            Ok(changed) => changed,
            Err(error) => {
                if let Ok(mut tree) = self.state.lock() {
                    tree.last_error = Some(error);
                }
                return Err(fs_error(INTERNAL_ERROR));
            }
        };
        if result {
            let mut shared = self.state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
            shared.revision = shared.revision.wrapping_add(1);
        }
        Ok(())
    }
}

impl FileSystemContext for TreeFs {
    type FileContext = TreeHandle;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _descriptor: Option<&mut [c_void]>,
        _resolve: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        let mut shared = self.state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
        if shared.revoked.load(Ordering::Acquire) {
            return Err(fs_error(ACCESS_DENIED));
        }
        shared.refresh()?;
        let node = shared.lookup(&file_name.to_string_lossy())?;
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: node.attributes,
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        options: u32,
        _access: u32,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<TreeHandle> {
        let path = file_name.to_string_lossy();
        let mut shared = self.state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
        if shared.revoked.load(Ordering::Acquire) {
            return Err(fs_error(ACCESS_DENIED));
        }
        shared.refresh()?;
        let node = shared.lookup(&path)?;
        let delete_on_close = options & DELETE_ON_CLOSE != 0;
        if delete_on_close {
            shared.check_delete_admission()?;
            if node.folder {
                if node.id == 1 {
                    return Err(fs_error(ACCESS_DENIED));
                }
                if !shared
                    .vault
                    .directory_is_empty(node.id)
                    .map_err(|_| fs_error(INTERNAL_ERROR))?
                {
                    return Err(fs_error(NOT_EMPTY));
                }
            } else if shared.files.values().any(|file| {
                file.lock()
                    .is_ok_and(|f| f.id == node.id && f.open_files != 0)
            }) {
                return Err(fs_error(SHARING_VIOLATION));
            }
        }
        let handle = if node.folder {
            TreeHandle::Directory(node.id, AtomicBool::new(false))
        } else {
            let (parent, _) = shared.parent_name(&path)?;
            let file = shared.create_file(&node, key_for(&path), parent)?;
            TreeHandle::File {
                state: file,
                deleted: AtomicBool::new(false),
                delete_pending: AtomicBool::new(false),
            }
        };
        let info = match &handle {
            TreeHandle::Directory(..) => Self::info_item(&node, 0),
            TreeHandle::File { state, .. } => {
                let file = state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
                Self::info_item(&node, file.size)
            }
        };
        shared.open_handles += 1;
        if delete_on_close {
            shared.set_delete_pending(&handle, true);
        }
        *file_info.as_mut() = info;
        Ok(handle)
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _access: u32,
        attrs: u32,
        _security: Option<&[c_void]>,
        _allocation_size: u64,
        _extra: Option<&[u8]>,
        reparse: bool,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<TreeHandle> {
        if reparse {
            return Err(fs_error(ACCESS_DENIED));
        }
        let path = file_name.to_string_lossy();
        let folder = create_options & 1 != 0 || attrs & 0x10 != 0;
        let mut shared = self.state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
        if shared.revoked.load(Ordering::Acquire) {
            return Err(fs_error(ACCESS_DENIED));
        }
        let (parent, name) = {
            shared.refresh()?;
            shared.parent_name(&path)?
        };
        if shared
            .vault
            .find_child(parent, &name)
            .map_err(|_| fs_error(INTERNAL_ERROR))?
            .is_some()
        {
            return Err(fs_error(NAME_COLLISION));
        }
        let id =
            shared.metadata_write(|vault| vault.add_mounted_entry(parent, &name, folder, attrs))?;
        let handle = if folder {
            TreeHandle::Directory(id, AtomicBool::new(false))
        } else {
            let item = shared
                .vault
                .find_child(parent, &name)
                .map_err(|_| fs_error(INTERNAL_ERROR))?
                .ok_or_else(|| fs_error(INTERNAL_ERROR))?;
            let data = shared.create_file(&item, key_for(&path), parent)?;
            TreeHandle::File {
                state: data,
                deleted: AtomicBool::new(false),
                delete_pending: AtomicBool::new(false),
            }
        };
        shared.open_handles += 1;
        if create_options & DELETE_ON_CLOSE != 0 {
            shared.set_delete_pending(&handle, true);
        }
        let item = shared
            .vault
            .entry_info(id)
            .map_err(|_| fs_error(INTERNAL_ERROR))?;
        *file_info.as_mut() = Self::info_item(&item, 0);
        Ok(handle)
    }

    fn close(&self, handle: TreeHandle) {
        if let TreeHandle::File { deleted, .. } = &handle
            && !deleted.load(Ordering::Acquire)
        {
            let _ = self.flush_file(&handle);
        }
        if let Ok(mut shared) = self.state.lock() {
            shared.set_delete_pending(&handle, false);
            // Match open's tree-then-file lock order, so a concurrent open
            // cannot reuse this file state between the last close and removal.
            if let TreeHandle::File { state, .. } = &handle
                && let Ok(mut file) = state.lock()
            {
                file.open_files = file.open_files.saturating_sub(1);
                if file.open_files == 0 {
                    if file.dirty || file.last_error.is_some() {
                        eprintln!(
                            "NDR WinFsp preserving unsaved virtual file state: {}",
                            file.name
                        );
                    } else {
                        shared.files.retain(|_, entry| !Arc::ptr_eq(entry, state));
                    }
                }
            }
            shared.open_handles = shared.open_handles.saturating_sub(1);
        }
    }

    fn get_file_info(&self, handle: &TreeHandle, out: &mut FileInfo) -> winfsp::Result<()> {
        *out = self.stat_handle(handle)?;
        Ok(())
    }

    fn read(&self, handle: &TreeHandle, out: &mut [u8], offset: u64) -> winfsp::Result<u32> {
        let done = self.with_file(handle, |file| {
            file.read_at(out, offset)
                .map_err(|_| fs_error(INTERNAL_ERROR))
        })?;
        if done == 0 {
            Err(fs_error(END_OF_FILE))
        } else {
            Ok(done as u32)
        }
    }

    fn write(
        &self,
        handle: &TreeHandle,
        data: &[u8],
        offset: u64,
        to_eof: bool,
        constrained: bool,
        info: &mut FileInfo,
    ) -> winfsp::Result<u32> {
        let done = self.with_file(handle, |file| {
            let offset = if to_eof { file.size } else { offset };
            let size = if constrained {
                file.size.saturating_sub(offset).min(data.len() as u64) as usize
            } else {
                data.len()
            };
            file.write_at(&data[..size], offset)
                .map_err(|_| fs_error(INTERNAL_ERROR))
        })?;
        *info = self.stat_handle(handle)?;
        Ok(done as u32)
    }

    fn set_file_size(
        &self,
        handle: &TreeHandle,
        new_size: u64,
        allocation_only: bool,
        info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        if new_size > 1u64 << 40 {
            return Err(fs_error(ACCESS_DENIED));
        }
        if !allocation_only {
            self.with_file(handle, |file| {
                file.resize(new_size);
                Ok(())
            })?;
        }
        *info = self.stat_handle(handle)?;
        Ok(())
    }

    fn overwrite(
        &self,
        handle: &TreeHandle,
        _attributes: u32,
        _replace: bool,
        _allocation_size: u64,
        _extra: Option<&[u8]>,
        info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        self.with_file(handle, |file| {
            file.overwrite();
            Ok(())
        })?;
        *info = self.stat_handle(handle)?;
        Ok(())
    }

    fn flush(&self, handle: Option<&TreeHandle>, out: &mut FileInfo) -> winfsp::Result<()> {
        if let Some(handle) = handle {
            self.flush_file(handle)?;
            *out = self.stat_handle(handle)?;
        } else {
            *out = Self::info(1, true, 0);
        }
        Ok(())
    }

    fn set_basic_info(
        &self,
        handle: &TreeHandle,
        attributes: u32,
        created: u64,
        accessed: u64,
        written: u64,
        changed: u64,
        out: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let id = match handle {
            TreeHandle::Directory(id, _) => *id,
            TreeHandle::File { state, deleted, .. } => {
                if deleted.load(Ordering::Acquire) {
                    return Err(fs_error(NOT_FOUND));
                }
                state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?.id
            }
        };
        // FileInfo refresh is OUTSIDE the state lock: other driver callbacks
        // need to read the same authenticated directory metadata.
        {
            let mut shared = self.state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
            shared.metadata_write(|vault| {
                vault.set_basic_info(id, attributes, created, accessed, written, changed)
            })?;
        }
        *out = self.stat_handle(handle)?;
        Ok(())
    }

    fn read_directory(
        &self,
        handle: &TreeHandle,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        let TreeHandle::Directory(id, _) = handle else {
            return Err(fs_error(ACCESS_DENIED));
        };
        let mut shared = self.state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
        if shared.revoked.load(Ordering::Acquire) {
            return Err(fs_error(ACCESS_DENIED));
        }
        shared.refresh()?;
        let marker = marker.inner_as_cstr().map(|s| s.to_string_lossy());
        let mut past_marker = marker.is_none();
        let mut should_emit = |name: &str| {
            if past_marker {
                true
            } else {
                if marker
                    .as_ref()
                    .is_some_and(|mark| ndr::vault::names_equal(name, mark))
                {
                    past_marker = true;
                }
                false
            }
        };
        let mut cursor = 0u32;
        let mut wide = Vec::with_capacity(255);
        let mut append = |name: &str, info: FileInfo| -> winfsp::Result<bool> {
            let mut entry = DirInfo::<255>::new();
            *entry.file_info_mut() = info;
            wide.clear();
            wide.extend(name.encode_utf16());
            entry.set_name_raw(wide.as_slice())?;
            Ok(entry.append_to_buffer(buffer, &mut cursor))
        };
        if *id != 1 {
            let parent = shared
                .vault
                .parent(*id)
                .map_err(|_| fs_error(INTERNAL_ERROR))?;
            for (name, folder) in [(".", *id), ("..", parent)] {
                if should_emit(name) && !append(name, Self::info(folder, true, 0))? {
                    DirInfo::<255>::finalize_buffer(buffer, &mut cursor);
                    return Ok(cursor);
                }
            }
        }
        // Reconstruct the directory path once only when staged open files
        // can have a size different from the committed index.
        let open_folder = (!shared.files.is_empty())
            .then(|| shared.vault.relative_folder_path(*id))
            .transpose()
            .map_err(|_| fs_error(INTERNAL_ERROR))?;
        for item in shared
            .vault
            .list(*id)
            .map_err(|_| fs_error(INTERNAL_ERROR))?
        {
            if !should_emit(&item.name) {
                continue;
            }
            let size = if item.folder {
                0
            } else {
                open_folder
                    .as_ref()
                    .and_then(|folder| {
                        let child = folder.join(&item.name);
                        let key = format!("\\{}", key_for(&child.to_string_lossy()));
                        shared
                            .files
                            .get(&key)
                            .and_then(|file| file.lock().ok().map(|f| f.size))
                    })
                    .unwrap_or(item.size.max(0) as u64)
            };
            if !append(&item.name, Self::info_item(&item, size))? {
                break;
            }
        }
        DirInfo::<255>::finalize_buffer(buffer, &mut cursor);
        Ok(cursor)
    }

    fn set_delete(&self, handle: &TreeHandle, _name: &U16CStr, delete: bool) -> winfsp::Result<()> {
        let mut shared = self.state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
        if !delete {
            shared.set_delete_pending(handle, false);
            return Ok(());
        }
        if handle.delete_pending().load(Ordering::Acquire) {
            return Ok(());
        }
        shared.check_delete_admission()?;
        shared.refresh()?;
        match handle {
            TreeHandle::Directory(id, _) => {
                if *id == 1 {
                    return Err(fs_error(ACCESS_DENIED));
                }
                if !shared
                    .vault
                    .directory_is_empty(*id)
                    .map_err(|_| fs_error(INTERNAL_ERROR))?
                {
                    return Err(fs_error(NOT_EMPTY));
                }
            }
            TreeHandle::File { state, deleted, .. } => {
                let file = state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
                if file.open_files > 1 {
                    return Err(fs_error(SHARING_VIOLATION));
                }
                shared
                    .vault
                    .entry_info(file.id)
                    .map_err(|_| fs_error(NOT_FOUND))?;
                deleted.store(false, Ordering::Release);
            }
        }
        shared.set_delete_pending(handle, true);
        Ok(())
    }

    fn cleanup(&self, handle: &TreeHandle, _file_name: Option<&U16CStr>, flags: u32) {
        let result: winfsp::Result<()> = (|| {
            let mut shared = self.state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
            let admitted = handle.delete_pending().load(Ordering::Acquire);
            // The state mutex serializes release and actual cleanup
            // against reserve_transfer, including an already revoked
            // session. An approved deletion is not a new access.
            shared.set_delete_pending(handle, false);
            if flags & 1 == 0 {
                return Ok(());
            }
            if !admitted {
                shared.check_delete_admission()?;
            }
            match handle {
                TreeHandle::Directory(id, _) => {
                    if *id == 1 {
                        return Err(fs_error(ACCESS_DENIED));
                    }
                    shared.metadata_write_impl(admitted, |v| {
                        // Recheck emptiness on the refreshed index under
                        // the writer lease, not before acquiring it.
                        if !v.directory_is_empty(*id)? {
                            return Err("Encrypted directory is not empty".into());
                        }
                        v.remove(*id)
                    })?;
                }
                TreeHandle::File { state, deleted, .. } => {
                    let file = state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
                    if file.open_files > 1 {
                        return Err(fs_error(SHARING_VIOLATION));
                    }
                    let id = file.id;
                    drop(file);
                    // A Windows handle identifies an item, not whichever
                    // file happens to occupy its former name after a change.
                    shared.metadata_write_impl(admitted, |v| v.remove(id))?;
                    deleted.store(true, Ordering::Release);
                    shared.files.retain(|_, f| !Arc::ptr_eq(f, state));
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            eprintln!("NDR WinFsp tree cleanup failed: {error}");
            if let Ok(mut shared) = self.state.lock() {
                shared.last_error = Some(format!("Cannot delete encrypted item: {error}"));
            }
        }
    }

    fn rename(
        &self,
        handle: &TreeHandle,
        from: &U16CStr,
        target: &U16CStr,
        replace: bool,
    ) -> winfsp::Result<()> {
        let old = from.to_string_lossy();
        let new = target.to_string_lossy();
        if old.eq_ignore_ascii_case("\\") {
            return Err(fs_error(ACCESS_DENIED));
        }
        if let TreeHandle::File { .. } = handle {
            self.flush_file(handle)?;
        }
        let mut shared = self.state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?;
        shared.refresh()?;
        let original = shared.lookup(&old)?;
        let handle_id = match handle {
            TreeHandle::Directory(id, _) => *id,
            TreeHandle::File { state, deleted, .. } => {
                if deleted.load(Ordering::Acquire) {
                    return Err(fs_error(NOT_FOUND));
                }
                state.lock().map_err(|_| fs_error(INTERNAL_ERROR))?.id
            }
        };
        if original.id != handle_id {
            return Err(fs_error(NOT_FOUND));
        }
        let (from_parent, from_name) = shared.parent_name(&old)?;
        let (to_parent, to_name) = shared.parent_name(&new)?;
        if from_parent == to_parent && ndr::vault::names_equal(&from_name, &to_name) {
            shared.metadata_write(|v| {
                if v.find_child(from_parent, &from_name)?
                    .is_none_or(|item| item.id != handle_id)
                {
                    return Err("Encrypted rename source changed".into());
                }
                v.rename(handle_id, &to_name)
            })?;
        } else {
            // A stale cached editor must not be evicted by inserting
            // another object at the same destination pathname.
            if shared.files.get(&key_for(&new)).is_some_and(|cached| {
                cached.lock().map_or(true, |file| {
                    file.open_files != 0 || file.dirty || file.last_error.is_some()
                })
            }) {
                return Err(fs_error(SHARING_VIOLATION));
            }
            let existing = shared
                .vault
                .find_child(to_parent, &to_name)
                .map_err(|_| fs_error(INTERNAL_ERROR))?;
            if let Some(existing) = &existing {
                if !replace {
                    return Err(fs_error(NAME_COLLISION));
                }
                if existing.folder != original.folder {
                    return Err(fs_error(ACCESS_DENIED));
                }
                if existing.folder
                    && !shared
                        .vault
                        .directory_is_empty(existing.id)
                        .map_err(|_| fs_error(INTERNAL_ERROR))?
                {
                    return Err(fs_error(NOT_EMPTY));
                }
                if shared.files.values().any(|item| {
                    item.lock()
                        .is_ok_and(|file| file.id == existing.id && file.open_files > 0)
                }) {
                    return Err(fs_error(SHARING_VIOLATION));
                }
            }
            if original.folder
                && shared
                    .files
                    .keys()
                    .any(|key| key.starts_with(&(key_for(&old) + "\\")))
            {
                return Err(fs_error(SHARING_VIOLATION));
            }
            shared.metadata_write(|v| {
                if v.find_child(from_parent, &from_name)?
                    .is_none_or(|item| item.id != handle_id)
                    || v.find_child(to_parent, &to_name)?
                        .as_ref()
                        .map(|item| item.id)
                        != existing.as_ref().map(|item| item.id)
                {
                    return Err("Encrypted rename source or destination changed".into());
                }
                if let Some(item) = &existing
                    && item.folder
                    && !v.directory_is_empty(item.id)?
                {
                    return Err("Encrypted rename destination is not empty".into());
                }
                v.transfer_one(from_parent, &from_name, to_parent, &to_name, true, replace)
                    .map(|_| ())
            })?;
        }
        if let TreeHandle::File { state, .. } = handle {
            if let Ok(mut file) = state.lock() {
                file.name = to_name;
                file.parent = to_parent;
            }
            shared.files.remove(&key_for(&old));
            shared.files.insert(key_for(&new), Arc::clone(state));
        }
        Ok(())
    }

    fn get_volume_info(&self, info: &mut VolumeInfo) -> winfsp::Result<()> {
        info.total_size = 1u64 << 40;
        info.free_size = 1u64 << 40;
        info.set_volume_label("NDR Vault");
        Ok(())
    }
}

pub(crate) struct VaultTreeMount {
    host: FileSystemHost<TreeFs, FineGuard>,
    state: Arc<Mutex<TreeData>>,
    pub vault_path: std::path::PathBuf,
    pub session_key: std::path::PathBuf,
    pub mount_root: std::path::PathBuf,
    observed_revision: u64,
}

impl VaultTreeMount {
    pub fn start(
        path: std::path::PathBuf,
        source: &Vault,
        gate: Arc<Mutex<()>>,
        occupied: &[char],
    ) -> Result<Self, String> {
        if !runtime_available() {
            return Err("WinFsp is not installed".into());
        }
        let session_key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let drives = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
        let letter = (b'T'..=b'Z')
            .rev()
            .find(|&c| drives & (1u32 << (c - b'A')) == 0 && !occupied.contains(&(c as char)))
            .ok_or("No free drive letter for NDR encrypted volume")?;
        let mountpoint = format!("{}:", letter as char);
        let state = Arc::new(Mutex::new(TreeData {
            vault: source.fork_for_mount()?,
            gate,
            transfer_active: Arc::new(AtomicBool::new(false)),
            revoked: Arc::new(AtomicBool::new(false)),
            files: HashMap::new(),
            revision: 0,
            open_handles: 0,
            pending_deletes: 0,
            last_error: None,
        }));
        let mut params = VolumeParams::new();
        params
            .filesystem_name("NDRVAULT")
            .sector_size(512)
            .sectors_per_allocation_unit(8)
            .case_sensitive_search(false)
            .case_preserved_names(true)
            .unicode_on_disk(true)
            .persistent_acls(false)
            .file_info_timeout(0)
            .flush_and_purge_on_cleanup(true);
        let config = FileSystemParams {
            use_dir_info_by_name: false,
            volume_params: params,
            debug_mode: DebugMode::none(),
        };
        let mut host = FileSystemHost::<TreeFs, FineGuard>::new_with_options(
            config,
            TreeFs {
                state: Arc::clone(&state),
            },
        )
        .map_err(|e| format!("WinFsp create failed: {e}"))?;
        host.mount(&mountpoint)
            .map_err(|e| format!("WinFsp mount failed: {e}"))?;
        host.start()
            .map_err(|e| format!("WinFsp start failed: {e}"))?;
        Ok(Self {
            host,
            state,
            vault_path: path,
            session_key,
            mount_root: std::path::PathBuf::from(format!("{mountpoint}\\")),
            observed_revision: 0,
        })
    }
    /// Expired/minimized sessions deny all NEW Windows file opens while
    /// retaining existing handles long enough to flush authenticated edits.
    pub fn revoke(&self) {
        if let Ok(state) = self.state.lock() {
            state.revoked.store(true, Ordering::Release);
        }
    }
    pub fn is_revoked(&self) -> bool {
        self.state
            .lock()
            .map_or(true, |state| state.revoked.load(Ordering::Acquire))
    }
    pub fn drive_letter(&self) -> Option<char> {
        self.mount_root.to_string_lossy().chars().next()
    }
    pub fn writer_gate(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.state.lock().unwrap().gate)
    }
    pub fn reserve_transfer(&self) -> Result<TransferReservation, String> {
        let state = self.state.lock().map_err(|e| e.to_string())?;
        if state.revoked.load(Ordering::Acquire) || state.pending_deletes != 0 {
            return Err("Encrypted drive is closing or has a pending deletion".into());
        }
        let busy = Arc::clone(&state.transfer_active);
        let gate = Arc::clone(&state.gate);
        let _g = gate.lock().map_err(|e| e.to_string())?;
        if busy.swap(true, Ordering::AcqRel) {
            return Err("An encrypted file transfer is already underway".into());
        }
        Ok(TransferReservation(busy))
    }
    pub fn backing_removed(&self) -> bool {
        self.state
            .try_lock()
            .is_ok_and(|state| state.vault.backing_removed())
    }
    pub fn has_open_files(&self) -> bool {
        self.state.lock().is_ok_and(|s| s.open_handles != 0)
    }
    pub fn prepare_shutdown(trees: &[Self], legacy: &[VaultMount]) -> Result<(), String> {
        // Keep every open guard until all mounts pass. A busy mount leaves
        // the others usable, including any already-revoked sessions.
        let mut trees = trees
            .iter()
            .map(|mount| mount.state.lock().map_err(|e| e.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        let mut legacy = legacy
            .iter()
            .map(|mount| mount.state.lock().map_err(|e| e.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        for tree in &mut trees {
            tree.retry_closed_dirty_files()?;
        }
        for tree in &trees {
            tree.check_disconnect()?;
        }
        for file in &legacy {
            if file.open_files != 0 || file.dirty || file.last_error.is_some() {
                return Err("An encrypted virtual file is open or has uncommitted edits".into());
            }
        }
        for tree in &trees {
            tree.revoked.store(true, Ordering::Release);
        }
        for file in &mut legacy {
            file.closing = true;
        }
        Ok(())
    }
    /// An individual file cannot be moved/deleted in NDR while another
    /// Windows program has it open; unrelated files remain writable.
    pub fn is_open_item(&self, parent: i64, name: &str) -> bool {
        self.state.lock().is_ok_and(|tree| {
            let prefix = tree
                .vault
                .relative_folder_path(parent)
                .unwrap_or_default()
                .join(name)
                .to_string_lossy()
                .replace('/', "\\")
                .to_lowercase();
            let prefix = format!("\\{prefix}");
            tree.files.iter().any(|(path, entry)| {
                (path == &prefix || path.starts_with(&(prefix.clone() + "\\")))
                    && entry.lock().is_ok_and(|file| file.open_files > 0)
            })
        })
    }
    pub fn take_saved_revision(&mut self) -> bool {
        poll_revision(&self.state, &mut self.observed_revision, |state| {
            state.revision
        })
        .unwrap_or(false)
    }
    pub fn take_save_error(&mut self) -> Option<String> {
        self.state
            .try_lock()
            .ok()
            .and_then(|mut s| s.last_error.take())
    }
    pub fn finish(&mut self) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|e| e.to_string())?;
        state.retry_closed_dirty_files()?;
        state.check_disconnect()?;
        state.revoked.store(true, Ordering::Release);
        drop(state);
        self.host.stop();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct OwnedMountTest(std::path::PathBuf);
    impl OwnedMountTest {
        fn new(label: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "ndr-vault-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for OwnedMountTest {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn closed_dirty_tree(
        owned: &OwnedMountTest,
    ) -> (TreeData, Arc<Mutex<MountData>>, std::path::PathBuf) {
        let path = owned.0.join("closed-dirty.ndr");
        let mut source = Vault::create(&path, "closed dirty recovery password".into()).unwrap();
        let id = source.add_file(1, "edited.txt", b"before").unwrap();
        let item = source.entry_info(id).unwrap();
        let tree_vault = source.fork_for_mount().unwrap();
        let file_vault = tree_vault.fork_for_mount().unwrap();
        let gate = Arc::new(Mutex::new(()));
        let file = Arc::new(Mutex::new(MountData {
            vault: file_vault,
            id,
            parent: 1,
            name: item.name.clone(),
            size: item.size as u64,
            original_size: item.size as u64,
            pages: std::collections::BTreeMap::new(),
            staged_pages: std::collections::BTreeMap::new(),
            read_cache: None,
            previous_read: None,
            truncate_floor: None,
            dirty: false,
            last_error: None,
            saved_revision: 0,
            open_files: 0,
            closing: false,
            writer_gate: Arc::clone(&gate),
        }));
        {
            let mut file = file.lock().unwrap();
            file.write_at(b"edited", 0).unwrap();
            assert!(file.dirty && file.open_files == 0);
        }
        let mut files = HashMap::new();
        files.insert(key_for("\\edited.txt"), Arc::clone(&file));
        (
            TreeData {
                vault: tree_vault,
                gate,
                transfer_active: Arc::new(AtomicBool::new(false)),
                revoked: Arc::new(AtomicBool::new(false)),
                files,
                revision: 0,
                open_handles: 0,
                pending_deletes: 0,
                last_error: None,
            },
            file,
            path,
        )
    }

    #[test]
    #[ignore = "real WinFsp mounted source/archive move, owned encrypted fixture"]
    fn mounted_archive_move_and_verified_receipts() {
        use ndr::archive::{self, AddConflict};
        use std::io::Read;
        let owned = OwnedMountTest::new("archive-move");
        let path = owned.0.join("data.ndr");
        let password = "owned mounted move test";
        let mut db = Vault::create(&path, password.into()).unwrap();
        db.add_file(1, "keep.txt", b"sentinel").unwrap();
        let folder = db.add_folder(1, "move-folder").unwrap();
        let nested = db.add_folder(folder, "nested").unwrap();
        db.add_folder(folder, "empty").unwrap();
        let payload: Vec<u8> = (0..2 * 1024 * 1024u32)
            .map(|i| (i.wrapping_mul(17) % 251) as u8)
            .collect();
        db.add_file(nested, "payload.bin", &payload).unwrap();
        db.add_file(folder, "zero.bin", b"").unwrap();
        db.add_file(1, "remote-proof.bin", &payload).unwrap();
        db.add_file(1, "remote-change.bin", b"before").unwrap();
        db.add_file(1, "cancel.txt", b"cancelled move").unwrap();
        let mut mount =
            VaultTreeMount::start(path.clone(), &db, Arc::new(Mutex::new(())), &[]).unwrap();
        let drive = mount.mount_root.clone();
        let cancel = AtomicBool::new(false);
        let seed = owned.0.join("seed.txt");
        std::fs::write(&seed, b"seed").unwrap();
        let zip = owned.0.join("result.zip");
        archive::create(&[seed], &zip, None, &cancel).unwrap();
        let start = std::time::Instant::now();
        archive::move_entries_with(
            &zip,
            "",
            &[drive.join("move-folder")],
            None,
            &cancel,
            &mut |_, _, _| AddConflict::Merge,
        )
        .unwrap();
        assert!(
            !drive.join("move-folder").exists(),
            "mounted folder was not removed after archive commit"
        );
        let extract = owned.0.join("extracted");
        archive::extract(&zip, &extract, None, &cancel).unwrap();
        assert_eq!(
            std::fs::read(extract.join("move-folder/nested/payload.bin")).unwrap(),
            payload
        );
        assert!(extract.join("move-folder/empty").is_dir());
        assert_eq!(
            std::fs::metadata(extract.join("move-folder/zero.bin"))
                .unwrap()
                .len(),
            0
        );
        assert_eq!(std::fs::read(extract.join("seed.txt")).unwrap(), b"seed");
        // Exercise the exact remote-move receipt implementation on a real
        // mounted handle. Actual protocol fixtures test server commits separately.
        let source = drive.join("remote-proof.bin");
        let mut proofs = ndr::remote::UploadedSources::default();
        let mut reader = ndr::remote::MoveUploadReader::open(&source).unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, payload);
        reader.committed(&mut proofs).unwrap();
        proofs.remove_after_upload(&cancel).unwrap();
        assert!(!source.exists());
        let changed = drive.join("remote-change.bin");
        let mut proofs = ndr::remote::UploadedSources::default();
        let mut reader = ndr::remote::MoveUploadReader::open(&changed).unwrap();
        let mut old = Vec::new();
        reader.read_to_end(&mut old).unwrap();
        reader.committed(&mut proofs).unwrap();
        std::fs::write(&changed, b"edited").unwrap();
        assert!(proofs.remove_after_upload(&cancel).is_err());
        assert_eq!(std::fs::read(&changed).unwrap(), b"edited");
        let original = std::fs::read(&zip).unwrap();
        cancel.store(true, Ordering::Relaxed);
        assert!(
            archive::move_entries_with(
                &zip,
                "",
                &[drive.join("cancel.txt")],
                None,
                &cancel,
                &mut |_, _, _| AddConflict::Merge
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&zip).unwrap(), original);
        assert_eq!(
            std::fs::read(drive.join("cancel.txt")).unwrap(),
            b"cancelled move"
        );
        assert_eq!(std::fs::read(drive.join("keep.txt")).unwrap(), b"sentinel");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while mount.has_open_files() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(mount.take_save_error().is_none());
        mount.finish().unwrap();
        drop(mount);
        drop(db);
        assert!(!drive.exists());
        let mut reopened = Vault::unlock(&path, password.into()).unwrap();
        reopened.verify_integrity().unwrap();
        assert!(reopened.find_child(1, "move-folder").unwrap().is_none());
        assert!(
            reopened
                .find_child(1, "remote-proof.bin")
                .unwrap()
                .is_none()
        );
        for (name, expected) in [
            ("keep.txt", b"sentinel".as_slice()),
            ("remote-change.bin", b"edited"),
            ("cancel.txt", b"cancelled move"),
        ] {
            let id = reopened.find_child(1, name).unwrap().unwrap().id;
            assert_eq!(reopened.read_file(id).unwrap(), expected);
        }
        println!(
            "MOUNT_ARCHIVE_MOVE_RECEIPTS_PASS elapsed_ms={:.3}",
            start.elapsed().as_secs_f64() * 1000.
        );
    }

    #[test]
    #[ignore = "real WinFsp ordinary and replacement cross-volume moves"]
    fn mounted_folder_move_and_replacement_preserve_data() {
        use ndr::fsops::{self, ConflictChoice, Event, Operation};
        use std::sync::mpsc;
        let owned = OwnedMountTest::new("folder-replacement");
        let path = owned.0.join("data.ndr");
        let password = "owned folder replacement";
        let mut db = Vault::create(&path, password.into()).unwrap();
        let folder = db.add_folder(1, "source").unwrap();
        let nested = db.add_folder(folder, "nested").unwrap();
        db.add_folder(folder, "empty").unwrap();
        let payload: Vec<u8> = (0..2 * 1024 * 1024u32)
            .map(|i| (i.wrapping_mul(13) % 251) as u8)
            .collect();
        db.add_file(nested, "data.bin", &payload).unwrap();
        db.add_file(folder, "zero.bin", b"").unwrap();
        db.add_file(folder, "descript.dat", b"orphan raw comment\r\n")
            .unwrap();
        db.add_file(1, "keep.txt", b"sentinel").unwrap();
        let mut mount =
            VaultTreeMount::start(path.clone(), &db, Arc::new(Mutex::new(())), &[]).unwrap();
        let drive = mount.mount_root.clone();
        let local = owned.0.join("local");
        std::fs::create_dir(&local).unwrap();
        let run = |source: std::path::PathBuf, destination: std::path::PathBuf, replace: bool| {
            let (tx, rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                fsops::run(
                    Operation::Copy {
                        sources: vec![source],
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
                    Event::Conflict { reply, .. } => reply
                        .send(if replace {
                            ConflictChoice::ReplaceFolder
                        } else {
                            ConflictChoice::Overwrite
                        })
                        .unwrap(),
                    Event::Error { message, .. }
                    | Event::Failure { message, .. }
                    | Event::Fatal(message) => errors.push(message),
                    _ => {}
                }
            }
            worker.join().unwrap();
            assert!(errors.is_empty(), "{errors:?}");
        };
        std::fs::create_dir(local.join("source")).unwrap();
        std::fs::write(local.join("source/old.bin"), b"old target").unwrap();
        run(drive.join("source"), local.clone(), true);
        assert!(!drive.join("source").exists());
        assert_eq!(
            std::fs::read(local.join("source/nested/data.bin")).unwrap(),
            payload
        );
        assert_eq!(
            std::fs::read(local.join("source/descript.dat")).unwrap(),
            b"orphan raw comment\r\n"
        );
        assert!(!local.join("source/old.bin").exists());
        std::fs::create_dir(drive.join("source")).unwrap();
        std::fs::write(drive.join("source/old.bin"), b"old encrypted target").unwrap();
        run(local.join("source"), drive.clone(), true);
        assert!(!local.join("source").exists());
        assert!(!drive.join("source/old.bin").exists());
        assert_eq!(
            std::fs::read(drive.join("source/nested/data.bin")).unwrap(),
            payload
        );
        assert_eq!(
            std::fs::read(drive.join("source/descript.dat")).unwrap(),
            b"orphan raw comment\r\n"
        );
        assert!(drive.join("source/empty").is_dir());
        // The ordinary recursive path has a distinct description policy.
        std::fs::create_dir_all(drive.join("ordinary/nested")).unwrap();
        std::fs::write(drive.join("ordinary/nested/data.bin"), b"ordinary move").unwrap();
        run(drive.join("ordinary"), local.clone(), false);
        assert!(!drive.join("ordinary").exists());
        assert_eq!(
            std::fs::read(local.join("ordinary/nested/data.bin")).unwrap(),
            b"ordinary move"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while mount.has_open_files() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(mount.take_save_error().is_none());
        mount.finish().unwrap();
        drop(mount);
        drop(db);
        let mut reopened = Vault::unlock(&path, password.into()).unwrap();
        reopened.verify_integrity().unwrap();
        assert!(reopened.find_child(1, "ordinary").unwrap().is_none());
        let source = reopened.find_child(1, "source").unwrap().unwrap().id;
        let nested = reopened.find_child(source, "nested").unwrap().unwrap().id;
        let data = reopened.find_child(nested, "data.bin").unwrap().unwrap().id;
        assert_eq!(reopened.read_file(data).unwrap(), payload);
        let desc = reopened
            .find_child(source, "descript.dat")
            .unwrap()
            .unwrap()
            .id;
        assert_eq!(reopened.read_file(desc).unwrap(), b"orphan raw comment\r\n");
        let keep = reopened.find_child(1, "keep.txt").unwrap().unwrap().id;
        assert_eq!(reopened.read_file(keep).unwrap(), b"sentinel");
        println!("MOUNT_FOLDER_MOVE_REPLACE_PASS both directions and ordinary");
    }

    #[test]
    #[ignore = "real WinFsp deletion admission and stale object handles"]
    fn mounted_delete_admission_and_replaced_path() {
        use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::{
            Foundation::GENERIC_READ,
            Storage::FileSystem::{
                DELETE, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
                FileRenameInfo, SetFileInformationByHandle,
            },
        };
        fn rename_handle(file: &std::fs::File, target: &std::path::Path) -> std::io::Result<()> {
            let name: Vec<u16> = target.as_os_str().encode_wide().collect();
            let offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
            let bytes = (offset + name.len() * 2).max(std::mem::size_of::<FILE_RENAME_INFO>());
            let mut buffer = vec![0u64; bytes.div_ceil(8)];
            let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
            // The aligned, zeroed allocation includes the variable-length UTF-16 tail.
            unsafe {
                (*info).FileNameLength = (name.len() * 2) as u32;
                std::ptr::copy_nonoverlapping(
                    name.as_ptr(),
                    buffer.as_mut_ptr().cast::<u8>().add(offset).cast::<u16>(),
                    name.len(),
                );
                if SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileRenameInfo,
                    info.cast(),
                    bytes as u32,
                ) == 0
                {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            }
        }
        let owned = OwnedMountTest::new("delete-admission");
        let path = owned.0.join("data.ndr");
        let mut db = Vault::create(&path, "owned delete test".into()).unwrap();
        db.add_file(1, "busy.txt", b"retain").unwrap();
        let original = db.add_file(1, "replaced.txt", b"old data").unwrap();
        let gate = Arc::new(Mutex::new(()));
        let mut mount = VaultTreeMount::start(path.clone(), &db, Arc::clone(&gate), &[]).unwrap();
        let drive = mount.mount_root.clone();
        let busy = drive.join("busy.txt");
        let reservation = mount.reserve_transfer().unwrap();
        let result = std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let result = std::fs::remove_file(busy);
                let _ = tx.send(result);
            });
            let result = rx.recv_timeout(Duration::from_secs(2));
            drop(reservation);
            result
        })
        .expect("delete during reservation must not hang");
        assert!(
            result.is_err(),
            "delete reported success although a transfer owns the writer"
        );
        assert_eq!(std::fs::read(drive.join("busy.txt")).unwrap(), b"retain");
        let open_rename = |name: &str| {
            std::fs::OpenOptions::new()
                .access_mode(GENERIC_READ | DELETE)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .open(drive.join(name))
                .unwrap()
        };
        // A positive control proves the handle-based rename request is valid.
        std::fs::write(drive.join("rename-control.txt"), b"control").unwrap();
        let control = open_rename("rename-control.txt");
        rename_handle(&control, &drive.join("renamed-control.txt")).unwrap();
        drop(control);
        assert_eq!(
            std::fs::read(drive.join("renamed-control.txt")).unwrap(),
            b"control"
        );
        let old = open_rename("replaced.txt");
        {
            let _writer = gate.lock().unwrap();
            db.reload_after_mount().unwrap();
            db.remove(original).unwrap();
            db.add_file(1, "replaced.txt", b"new data").unwrap();
        }
        assert!(
            rename_handle(&old, &drive.join("wrong-rename.txt")).is_err(),
            "a stale handle renamed the replacement object"
        );
        assert!(!drive.join("wrong-rename.txt").exists());
        // A second open must never reuse the first object's stale cached
        // state. Rejecting while the old handle is alive is also safe.
        if let Ok(bytes) = std::fs::read(drive.join("replaced.txt")) {
            assert_eq!(
                bytes, b"new data",
                "new open returned the old object's contents"
            );
        }
        drop(old);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while mount.has_open_files() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            std::fs::read(drive.join("replaced.txt")).unwrap(),
            b"new data"
        );
        assert!(mount.take_save_error().is_none());
        std::fs::remove_file(drive.join("busy.txt")).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while mount.has_open_files() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        mount.finish().unwrap();
        drop(mount);
        db.reload_after_mount().unwrap();
        assert!(db.find_child(1, "busy.txt").unwrap().is_none());
        let current = db.find_child(1, "replaced.txt").unwrap().unwrap().id;
        assert_eq!(db.read_file(current).unwrap(), b"new data");
        db.verify_integrity().unwrap();
    }

    #[test]
    #[ignore = "real WinFsp multiple directory handles and delete cancellation"]
    fn mounted_directory_delete_with_multiple_handles() {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo,
            SetFileInformationByHandle,
        };
        let owned = OwnedMountTest::new("directory-delete-handles");
        let path = owned.0.join("data.ndr");
        let password = "owned multi directory handle test";
        let db = Vault::create(&path, password.into()).unwrap();
        let mut mount =
            VaultTreeMount::start(path.clone(), &db, Arc::new(Mutex::new(())), &[]).unwrap();
        let folder = mount.mount_root.join("empty");
        std::fs::create_dir(&folder).unwrap();
        let open = || {
            std::fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES | DELETE)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(&folder)
                .unwrap()
        };
        let first = open();
        let second = open();
        let disposition = |file: &std::fs::File, delete: bool| {
            let info = FILE_DISPOSITION_INFO { DeleteFile: delete };
            if unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileDispositionInfo,
                    (&info as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of_val(&info) as u32,
                )
            } == 0
            {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        };
        disposition(&first, true).unwrap();
        assert!(mount.reserve_transfer().is_err());
        disposition(&first, false).unwrap();
        drop(mount.reserve_transfer().unwrap());
        disposition(&second, true).unwrap();
        assert!(mount.reserve_transfer().is_err());
        disposition(&second, false).unwrap();
        drop(first);
        drop(second);
        assert!(folder.is_dir());
        std::fs::write(folder.join("keep.txt"), b"kept").unwrap();
        assert!(std::fs::remove_dir(&folder).is_err());
        assert_eq!(std::fs::read(folder.join("keep.txt")).unwrap(), b"kept");
        std::fs::remove_file(folder.join("keep.txt")).unwrap();
        std::fs::remove_dir(&folder).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while mount.has_open_files() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(mount.take_save_error().is_none());
        drop(mount.reserve_transfer().unwrap());
        mount.finish().unwrap();
        drop(mount);
        drop(db);
        let reopened = Vault::unlock(&path, password.into()).unwrap();
        reopened.verify_integrity().unwrap();
        assert!(reopened.find_child(1, "empty").unwrap().is_none());
    }

    #[test]
    #[ignore = "real WinFsp pending delete cancellation, delete-on-close, and revocation"]
    fn mounted_pending_delete_blocks_transfer_and_survives_revocation() {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::{
            Foundation::GENERIC_READ,
            Storage::FileSystem::{
                DELETE, FILE_DISPOSITION_INFO, FILE_FLAG_DELETE_ON_CLOSE, FILE_SHARE_READ,
                FileDispositionInfo, SetFileInformationByHandle,
            },
        };
        let owned = OwnedMountTest::new("pending-delete");
        let path = owned.0.join("data.ndr");
        let password = "owned pending delete test";
        let mut db = Vault::create(&path, password.into()).unwrap();
        for name in [
            "keep.txt",
            "cancel-delete.txt",
            "delete-on-close.txt",
            "revoked-delete.txt",
        ] {
            db.add_file(1, name, b"test content").unwrap();
        }
        let mut mount =
            VaultTreeMount::start(path.clone(), &db, Arc::new(Mutex::new(())), &[]).unwrap();
        let drive = mount.mount_root.clone();
        let open_delete = |name: &str| {
            std::fs::OpenOptions::new()
                .read(true)
                .access_mode(GENERIC_READ | DELETE)
                .share_mode(FILE_SHARE_READ)
                .open(drive.join(name))
                .unwrap()
        };
        let disposition = |file: &std::fs::File, delete: bool| {
            let info = FILE_DISPOSITION_INFO { DeleteFile: delete };
            if unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileDispositionInfo,
                    (&info as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of_val(&info) as u32,
                )
            } == 0
            {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        };
        let file = open_delete("cancel-delete.txt");
        disposition(&file, true).unwrap();
        assert!(
            mount.reserve_transfer().is_err(),
            "approved deletion must reserve its commit"
        );
        disposition(&file, false).unwrap();
        let reservation = mount.reserve_transfer().unwrap();
        let doc = std::fs::OpenOptions::new()
            .read(true)
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(drive.join("delete-on-close.txt"));
        assert!(
            doc.is_err(),
            "delete-on-close must not be admitted during transfer"
        );
        let result = std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            scope.spawn(move || {
                drop(file);
                let _ = tx.send(());
            });
            let closed = rx.recv_timeout(Duration::from_secs(2));
            drop(reservation);
            closed
        });
        result.expect("clean read handle close must not wait for encrypted transfer");
        assert_eq!(
            std::fs::read(drive.join("cancel-delete.txt")).unwrap(),
            b"test content"
        );
        let file = std::fs::OpenOptions::new()
            .read(true)
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(drive.join("delete-on-close.txt"))
            .unwrap();
        assert!(mount.reserve_transfer().is_err());
        drop(file);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while mount.has_open_files() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!drive.join("delete-on-close.txt").exists());
        drop(mount.reserve_transfer().unwrap());
        let file = open_delete("revoked-delete.txt");
        disposition(&file, true).unwrap();
        mount.revoke();
        assert!(std::fs::File::open(drive.join("keep.txt")).is_err());
        drop(file);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while mount.has_open_files() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(mount.take_save_error().is_none());
        mount.finish().unwrap();
        drop(mount);
        drop(db);
        let mut reopened = Vault::unlock(&path, password.into()).unwrap();
        reopened.verify_integrity().unwrap();
        for name in ["delete-on-close.txt", "revoked-delete.txt"] {
            assert!(
                reopened.find_child(1, name).unwrap().is_none(),
                "{name} should be deleted"
            );
        }
        for name in ["cancel-delete.txt", "keep.txt"] {
            let id = reopened.find_child(1, name).unwrap().unwrap().id;
            assert_eq!(reopened.read_file(id).unwrap(), b"test content");
        }
        println!("MOUNT_DELETE_RESERVATION_PASS");
    }

    #[test]
    #[ignore = "real WinFsp source to owned localhost FTP, requires pyftpdlib"]
    fn mounted_ftp_move_preserves_changed_items_and_late_children() {
        mounted_remote_move_preserves_changed_items_and_late_children("ftp");
    }

    #[test]
    #[ignore = "real WinFsp source to owned localhost SFTP, requires paramiko"]
    fn mounted_sftp_move_preserves_changed_items_and_late_children() {
        mounted_remote_move_preserves_changed_items_and_late_children("sftp");
    }

    #[cfg(feature = "remote-fixture-audit")]
    #[test]
    #[ignore = "real WinFsp source to owned localhost FTPS, requires pyOpenSSL"]
    fn mounted_ftps_move_preserves_changed_items_and_late_children() {
        mounted_remote_move_preserves_changed_items_and_late_children("ftps");
    }

    fn mounted_remote_move_preserves_changed_items_and_late_children(protocol: &str) {
        use ndr::{
            fsops::ConflictChoice,
            remote::{Client, Config, UploadedSources},
        };
        use std::{
            io::{BufRead, BufReader},
            process::{Child, Command, Stdio},
        };
        struct Server(Child);
        impl Drop for Server {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let owned = OwnedMountTest::new("remote-move");
        let remote_root = owned.0.join("remote-root");
        std::fs::create_dir(&remote_root).unwrap();
        let mut server = Server(
            Command::new("python")
                .args([
                    "-u",
                    "-c",
                    include_str!("../../../tests/support/remote_fixture.py"),
                    protocol,
                ])
                .arg(&remote_root)
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        let mut ready = String::new();
        BufReader::new(server.0.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        let port = ready.trim().parse().expect("owned remote server port");
        let path = owned.0.join("data.ndr");
        let password = "owned remote vault move";
        let mut db = Vault::create(&path, password.into()).unwrap();
        let payload: Vec<u8> = (0..2 * 1024 * 1024u32)
            .map(|i| (i.wrapping_mul(31) % 251) as u8)
            .collect();
        let folder = db.add_folder(1, "complete").unwrap();
        let nested = db.add_folder(folder, "nested").unwrap();
        db.add_file(nested, "payload.bin", &payload).unwrap();
        db.add_folder(folder, "empty").unwrap();
        db.add_file(folder, "zero.bin", b"").unwrap();
        let late = db.add_folder(1, "late").unwrap();
        db.add_file(late, "old.txt", b"old").unwrap();
        db.add_file(1, "edit.bin", b"before").unwrap();
        db.add_file(1, "cancel.bin", b"cancel").unwrap();
        let mut mount =
            VaultTreeMount::start(path.clone(), &db, Arc::new(Mutex::new(())), &[]).unwrap();
        let drive = mount.mount_root.clone();
        let cancel = AtomicBool::new(false);
        let config = Config {
            host: if protocol == "ftps" {
                "localhost".into()
            } else {
                "127.0.0.1".into()
            },
            port,
            user: "fixture".into(),
            password: "owned-test-only".into(),
            protocol: protocol.into(),
            fingerprint: if protocol == "sftp" {
                std::fs::read_to_string(remote_root.join("host-fingerprint.txt")).unwrap()
            } else {
                String::new()
            },
            passive: true,
            encoding_name: "UTF-8".into(),
            ..Config::default()
        };
        #[cfg(feature = "remote-fixture-audit")]
        let mut client = if protocol == "ftps" {
            assert!(
                Client::connect(&config).is_err(),
                "untrusted fixture certificate must be rejected by the normal client"
            );
            Client::connect_owned_ftps_fixture(
                &config,
                &std::fs::read(remote_root.join("fixture-cert.pem")).unwrap(),
            )
            .unwrap()
        } else {
            Client::connect(&config).unwrap()
        };
        #[cfg(not(feature = "remote-fixture-audit"))]
        let mut client = Client::connect(&config).unwrap();
        let mut upload = |name: &str, proofs: &mut UploadedSources| {
            client.upload_tree_for_move(
                &drive.join(name),
                &format!("/{name}"),
                &cancel,
                &mut |_, _, _| ConflictChoice::Overwrite,
                &mut |_| {},
                proofs,
            )
        };
        let mut proofs = UploadedSources::default();
        upload("complete", &mut proofs).unwrap();
        assert_eq!(
            std::fs::read(remote_root.join("complete/nested/payload.bin")).unwrap(),
            payload
        );
        assert!(remote_root.join("complete/empty").is_dir());
        assert_eq!(
            std::fs::metadata(remote_root.join("complete/zero.bin"))
                .unwrap()
                .len(),
            0
        );
        proofs.remove_after_upload(&cancel).unwrap();
        assert!(!drive.join("complete").exists());
        let mut proofs = UploadedSources::default();
        upload("late", &mut proofs).unwrap();
        std::fs::write(drive.join("late/new.txt"), b"late child").unwrap();
        assert!(proofs.remove_after_upload(&cancel).is_err());
        assert_eq!(
            std::fs::read(drive.join("late/new.txt")).unwrap(),
            b"late child"
        );
        assert_eq!(
            std::fs::read(remote_root.join("late/old.txt")).unwrap(),
            b"old"
        );
        assert!(!remote_root.join("late/new.txt").exists());
        let mut proofs = UploadedSources::default();
        upload("edit.bin", &mut proofs).unwrap();
        std::fs::write(drive.join("edit.bin"), b"edited").unwrap();
        assert!(proofs.remove_after_upload(&cancel).is_err());
        assert_eq!(std::fs::read(drive.join("edit.bin")).unwrap(), b"edited");
        assert_eq!(
            std::fs::read(remote_root.join("edit.bin")).unwrap(),
            b"before"
        );
        let mut proofs = UploadedSources::default();
        upload("cancel.bin", &mut proofs).unwrap();
        cancel.store(true, Ordering::Relaxed);
        assert!(proofs.remove_after_upload(&cancel).is_err());
        assert_eq!(std::fs::read(drive.join("cancel.bin")).unwrap(), b"cancel");
        assert_eq!(
            std::fs::read(remote_root.join("cancel.bin")).unwrap(),
            b"cancel"
        );
        client.close().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while mount.has_open_files() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(mount.take_save_error().is_none());
        mount.finish().unwrap();
        drop(mount);
        drop(db);
        let mut reopened = Vault::unlock(&path, password.into()).unwrap();
        reopened.verify_integrity().unwrap();
        assert!(reopened.find_child(1, "complete").unwrap().is_none());
        let folder = reopened.find_child(1, "late").unwrap().unwrap().id;
        let child = reopened.find_child(folder, "new.txt").unwrap().unwrap().id;
        assert_eq!(reopened.read_file(child).unwrap(), b"late child");
        for (name, expected) in [
            ("edit.bin", b"edited".as_slice()),
            ("cancel.bin", b"cancel"),
        ] {
            let id = reopened.find_child(1, name).unwrap().unwrap().id;
            assert_eq!(reopened.read_file(id).unwrap(), expected);
        }
        println!("MOUNT_REMOTE_MOVE_PASS {protocol} exact_payload_late_child_edit_cancel");
    }

    #[test]
    #[ignore = "Real WinFsp: external backing rename with uncommitted mounted data"]
    fn batch391_replaced_backing_rejects_open_writer_edits() {
        use std::io::{Read, Seek, SeekFrom, Write};
        let base = std::env::var_os("NDR_QA_VAULT_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let root = base.join(format!(
            "NDR-QA-391-dirty-rename-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        struct Own(std::path::PathBuf);
        impl Drop for Own {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let own = Own(root);
        let path = own.0.join("original.ndr");
        let moved = own.0.join("moved.ndr");
        let mut db = Vault::create(&path, "test rename active edit".into()).unwrap();
        db.add_file(1, "edit.bin", b"original text").unwrap();
        let mut mount =
            VaultTreeMount::start(path.clone(), &db, Arc::new(Mutex::new(())), &[]).unwrap();
        let disk = mount.mount_root.clone();
        let target = disk.join("edit.bin");
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&target)
            .unwrap();
        let page = vec![0x62u8; 256 * 1024];
        file.seek(SeekFrom::Start(0)).unwrap();
        for _ in 0..(3 * PAGE / page.len() as u64) {
            file.write_all(&page).unwrap();
        }
        file.set_len(3 * PAGE).unwrap();
        std::fs::rename(&path, &moved).unwrap();
        assert!(mount.backing_removed());
        // A new object at the former name must never receive the old edits.
        std::fs::write(&path, b"unrelated replacement").unwrap();
        mount.revoke();
        assert!(std::fs::File::open(&target).is_err());
        assert!(
            mount.finish().is_err(),
            "active writer may not be disconnected"
        );
        file.seek(SeekFrom::Start(PAGE + 17)).unwrap();
        file.write_all(b"edited").unwrap();
        assert!(
            file.sync_all().is_err(),
            "a replaced backing container must reject encrypted commits"
        );
        let mut check = [0u8; 6];
        file.seek(SeekFrom::Start(PAGE + 17)).unwrap();
        file.read_exact(&mut check).unwrap();
        assert_eq!(&check, b"edited");
        let start = std::time::Instant::now();
        drop(file);
        let deadline = start + Duration::from_secs(10);
        while mount.has_open_files() {
            assert!(
                std::time::Instant::now() < deadline,
                "busy writer did not close"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            mount.finish().is_err(),
            "failed closed-file recovery must preserve edits and block finish"
        );
        drop(mount);
        drop(db);
        assert!(!disk.exists());
        assert_eq!(std::fs::read(&path).unwrap(), b"unrelated replacement");
        let reopened = Vault::unlock(&moved, "test rename active edit".into()).unwrap();
        reopened.verify_integrity().unwrap();
        let id = reopened.find_child(1, "edit.bin").unwrap().unwrap().id;
        assert_eq!(reopened.stream_file_size(id).unwrap(), 3 * PAGE);
        for i in 0..3 {
            let b = reopened.stream_read_chunk(id, i).unwrap().unwrap();
            assert!(b.iter().all(|&v| v == 0x62));
        }
        println!(
            "DIRTY_REPLACED_REJECT_PASS close_ms={:.3}",
            start.elapsed().as_secs_f64() * 1000.
        );
        drop(reopened);
        drop(own);
    }

    #[test]
    #[ignore = "Real WinFsp 64 MiB write/edit/truncate; disposable encrypted test data"]
    fn batch385_real_mount_large_write_and_partial_save() {
        use std::io::{Read, Seek, SeekFrom, Write};
        let base = std::env::var_os("NDR_QA_VAULT_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!(
            "NDR-QA-381-390-winfsp-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        struct Owned(std::path::PathBuf);
        impl Drop for Owned {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let owned = Owned(dir);
        let path = owned.0.join("large.ndr");
        let mut db = Vault::create(&path, "real mounted large test".into()).unwrap();
        let mut mount =
            VaultTreeMount::start(path.clone(), &db, Arc::new(Mutex::new(())), &[]).unwrap();
        let disk = mount.mount_root.clone();
        let target = disk.join("large.bin");
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&target)
            .unwrap();
        let buf = vec![0x57u8; 256 * 1024];
        let total = 8 * PAGE;
        let start = std::time::Instant::now();
        for _ in 0..(total / buf.len() as u64) {
            file.write_all(&buf).unwrap();
        }
        file.sync_all().unwrap();
        println!(
            "REAL_VAULT_INITIAL bytes={total} ms={:.3}",
            start.elapsed().as_secs_f64() * 1000.
        );
        db.reload_after_mount().unwrap();
        let id = db.find_child(1, "large.bin").unwrap().unwrap().id;
        assert_eq!(db.stream_file_size(id).unwrap(), total);
        // Change one page; the remaining seven must not be rewritten.
        let before = std::fs::metadata(&path).unwrap().len();
        file.seek(SeekFrom::Start(PAGE + 1234)).unwrap();
        file.write_all(&[0x91; 4096]).unwrap();
        let start = std::time::Instant::now();
        file.sync_all().unwrap();
        let growth = std::fs::metadata(&path).unwrap().len() - before;
        println!(
            "REAL_VAULT_PATCH growth={growth} ms={:.3}",
            start.elapsed().as_secs_f64() * 1000.
        );
        assert!(growth < 3 * PAGE, "partial edit rewrote too many pages");
        db.reload_after_mount().unwrap();
        let id = db.find_child(1, "large.bin").unwrap().unwrap().id;
        let page = db.stream_read_chunk(id, 1).unwrap().unwrap();
        assert_eq!(&page[1234..1234 + 4096], &[0x91; 4096]);
        assert_eq!(page[0], 0x57);
        assert_eq!(page[8192], 0x57);
        drop(page);
        file.set_len(PAGE + 5).unwrap();
        file.set_len(5 * PAGE).unwrap();
        file.seek(SeekFrom::Start(PAGE)).unwrap();
        let mut read = [0u8; 64];
        file.read_exact(&mut read).unwrap();
        assert_eq!(&read[..5], &[0x57; 5]);
        assert!(read[5..].iter().all(|&v| v == 0));
        file.seek(SeekFrom::Start(4 * PAGE + 42)).unwrap();
        file.write_all(b"retained").unwrap();
        file.sync_all().unwrap();
        let close_start = std::time::Instant::now();
        drop(file);
        let deadline = close_start + Duration::from_secs(10);
        while mount.has_open_files() {
            if std::time::Instant::now() >= deadline {
                let tree = mount.state.lock().unwrap();
                let files: Vec<_> = tree
                    .files
                    .values()
                    .filter_map(|f| {
                        f.lock()
                            .ok()
                            .map(|f| (f.open_files, f.dirty, f.last_error.is_some()))
                    })
                    .collect();
                panic!(
                    "real WinFsp close callback did not drain: handles={} files={files:?}",
                    tree.open_handles
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        println!(
            "REAL_VAULT_CLOSE ms={:.3}",
            close_start.elapsed().as_secs_f64() * 1000.
        );
        mount.finish().unwrap();
        drop(mount);
        drop(db);
        let reopened = Vault::unlock(&path, "real mounted large test".into()).unwrap();
        let id = reopened.find_child(1, "large.bin").unwrap().unwrap().id;
        assert_eq!(reopened.stream_file_size(id).unwrap(), 5 * PAGE);
        reopened.verify_integrity().unwrap();
        for i in 0..5 {
            let p = reopened.stream_read_chunk(id, i).unwrap().unwrap();
            if i == 0 {
                assert!(p.iter().all(|&v| v == 0x57));
            } else if i == 1 {
                assert_eq!(&p[..5], &[0x57; 5]);
                assert!(p[5..].iter().all(|&v| v == 0));
            } else if i == 4 {
                assert_eq!(&p[42..50], b"retained");
                assert!(p[..42].iter().chain(p[50..].iter()).all(|&v| v == 0));
            } else {
                assert!(p.iter().all(|&v| v == 0));
            }
        }
        drop(reopened);
        drop(owned);
        assert!(!disk.exists());
        println!("REAL_VAULT_LARGE_PASS");
    }

    #[test]
    #[ignore = "requires installed WinFsp and unused drive letter; disposable encrypted test data"]
    fn full_tree_mount_supports_explorer_create_copy_rename_and_delete() {
        use std::os::windows::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!(
            "ndr-winfsp-tree-real-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tree.ndr");
        let mut original = Vault::create(&path, "tree mount test password 2026".into()).unwrap();
        let sub = original.add_folder(1, "Subfolder").unwrap();
        original.add_file(sub, "Existing.txt", b"previous").unwrap();
        let mut mount =
            VaultTreeMount::start(path.clone(), &original, Arc::new(Mutex::new(())), &[]).unwrap();
        let root = mount.mount_root.clone();
        assert!(std::fs::read_dir(&root).unwrap().any(|r| {
            r.unwrap()
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case("Subfolder")
        }));
        assert_eq!(
            std::fs::read(root.join("Subfolder/Existing.txt")).unwrap(),
            b"previous"
        );
        std::fs::create_dir(root.join("Newfolder")).unwrap();
        std::fs::write(root.join("Newfolder/new.bin"), b"secure imported payload").unwrap();
        // Both copy directions must use actual Win32 file I/O, with
        // authenticated storage at the virtual destination and ordinary
        // plaintext only at the explicitly requested local destination.
        let incoming = dir.join("from-explorer.bin");
        let outgoing = dir.join("to-explorer.bin");
        std::fs::write(&incoming, b"external source 2026").unwrap();
        std::fs::copy(&incoming, root.join("Subfolder/imported.bin")).unwrap();
        std::fs::copy(root.join("Subfolder/imported.bin"), &outgoing).unwrap();
        assert_eq!(std::fs::read(&outgoing).unwrap(), b"external source 2026");
        assert_eq!(
            std::fs::metadata(root.join("Subfolder/Existing.txt"))
                .unwrap()
                .file_attributes()
                & 0x7,
            0,
            "source is a normal file without readonly, hidden or system flags"
        );
        std::fs::copy(root.join("Subfolder/Existing.txt"), root.join("copy.txt")).unwrap();
        assert_eq!(
            std::fs::metadata(root.join("copy.txt"))
                .unwrap()
                .file_attributes()
                & 0x7,
            0,
            "CopyFileW must not treat WinFsp's 0xffffffff sentinel as real attributes"
        );
        std::fs::rename(root.join("copy.txt"), root.join("renamed.txt")).unwrap();
        assert_eq!(
            std::fs::read(root.join("renamed.txt")).unwrap(),
            b"previous"
        );
        let renamed = root.join("renamed.txt");
        assert_eq!(
            std::fs::metadata(&renamed).unwrap().file_attributes() & 0x7,
            0,
            "renaming must preserve the ordinary removable-file attributes"
        );
        std::fs::remove_file(&renamed).unwrap();
        std::fs::remove_file(root.join("Newfolder/new.bin")).unwrap();
        std::fs::remove_dir(root.join("Newfolder")).unwrap();
        let closed = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while mount.has_open_files() {
            assert!(
                std::time::Instant::now() < closed,
                "Explorer file handles were not released after normal close"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        mount.finish().unwrap();
        drop(mount);
        original.reload_after_mount().unwrap();
        assert!(original.find_child(1, "Newfolder").unwrap().is_none());
        assert!(original.find_child(1, "renamed.txt").unwrap().is_none());
        let folder = original.find_child(1, "Subfolder").unwrap().unwrap().id;
        let file = original
            .find_child(folder, "Existing.txt")
            .unwrap()
            .unwrap();
        assert_eq!(original.read_file(file.id).unwrap(), b"previous");
        let imported = original
            .find_child(folder, "imported.bin")
            .unwrap()
            .unwrap();
        assert_eq!(
            original.read_file(imported.id).unwrap(),
            b"external source 2026"
        );
        drop(original);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires installed WinFsp and an unused drive letter; owned benchmark fixture"]
    fn mounted_directory_large_listing_round_trips_all_pages() {
        const FILES: usize = 1200;
        let temp = std::env::temp_dir();
        let root = temp.join(format!(
            "ndr-winfsp-listing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source");
        std::fs::create_dir_all(&source).unwrap();
        let mut expected: Vec<_> = (0..FILES)
            .map(|i| format!("test-item-{i:04}-viewer.txt"))
            .collect();
        for name in &expected {
            std::fs::write(source.join(name), b"x").unwrap();
        }
        // Verify a directory and the last file page are both retained.
        std::fs::create_dir(source.join("child")).unwrap();
        expected.push("child".into());
        expected.sort_unstable();
        let vault_path = root.join("listing.ndr");
        let mut vault = Vault::create(&vault_path, "winfsp listing fixture".into()).unwrap();
        let started_import = std::time::Instant::now();
        vault.import_one(1, &source, "Subfolder", false).unwrap();
        eprintln!(
            "WINFSP_IMPORT files={} durationMs={:.3}",
            FILES,
            started_import.elapsed().as_secs_f64() * 1000.0
        );
        let mut mount =
            VaultTreeMount::start(vault_path.clone(), &vault, Arc::new(Mutex::new(())), &[])
                .unwrap();
        let folder = mount.mount_root.join("Subfolder");
        let mut times = Vec::new();
        for _ in 0..9 {
            let started = std::time::Instant::now();
            let mut listing: Vec<String> = std::fs::read_dir(&folder)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            times.push(started.elapsed());
            listing.sort_unstable();
            assert_eq!(
                listing, expected,
                "every item must appear exactly once across WinFsp pages"
            );
        }
        assert!(
            std::fs::remove_dir(&folder).is_err(),
            "a non-empty directory must not be deleted"
        );
        let file = folder.join("test-item-1199-viewer.txt");
        assert_eq!(std::fs::read(&file).unwrap(), b"x");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), FILES + 1);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while mount.has_open_files() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        mount.finish().unwrap();
        drop(mount);
        drop(vault);
        times.sort_unstable();
        eprintln!(
            "WINFSP_LIST entries={} repeated=9 medianMs={:.3}",
            expected.len(),
            times[4].as_secs_f64() * 1000.0
        );
        assert_eq!(root.parent(), Some(temp.as_path()));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "requires installed WinFsp and unused drive letter; disposable encrypted test data"]
    fn encrypted_file_properties_persist_readonly_hidden_and_modified_time() {
        use std::os::windows::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!(
            "ndr-winfsp-props-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("properties.ndr");
        let mut vault = Vault::create(&path, "property test password 2026".into()).unwrap();
        vault.add_file(1, "file.txt", b"contents").unwrap();
        vault.add_folder(1, "folder").unwrap();
        let mut mount =
            VaultTreeMount::start(path.clone(), &vault, Arc::new(Mutex::new(())), &[]).unwrap();
        let mounted = mount.mount_root.clone();
        let file = mounted.join("file.txt");
        let folder = mounted.join("folder");
        // filetime opens FILE_WRITE_DATA in some versions, which Windows
        // disallows after READONLY is set. Apply time first, just like an
        // ordinary filesystem API sequence, then set READONLY/HIDDEN.
        let time = filetime::FileTime::from_unix_time(1_577_934_245, 0);
        filetime::set_file_mtime(&file, time).unwrap();
        ndr::native::set_attributes(&file, true, true).unwrap();
        ndr::native::set_attributes(&folder, false, true).unwrap();
        // Exercise the application's single-handle attribute/timestamp
        // route with an already read-only encrypted file.
        let changes = ndr::tools::AttributeChanges {
            modified: Some(std::time::SystemTime::from(time)),
            hidden: Some(true),
            read_only: Some(true),
            ..Default::default()
        };
        let errors = ndr::tools::change_attributes_and_time(std::slice::from_ref(&file), &changes);
        assert!(errors.is_empty(), "{errors:?}");
        let m = std::fs::metadata(&file).unwrap();
        assert_ne!(
            m.file_attributes() & 0x1,
            0,
            "readonly attribute from virtual drive"
        );
        assert_ne!(
            m.file_attributes() & 0x2,
            0,
            "hidden attribute from virtual drive"
        );
        assert_eq!(
            m.modified().unwrap(),
            std::time::SystemTime::from(time),
            "WinFsp file modified time must roundtrip"
        );
        assert_ne!(
            std::fs::metadata(&folder).unwrap().file_attributes() & 0x2,
            0,
            "directory hidden attribute must roundtrip"
        );
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while mount.has_open_files() {
            assert!(
                std::time::Instant::now() < limit,
                "open driver handles after SetFileTime"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        mount.finish().unwrap();
        drop(mount);
        vault.reload_after_mount().unwrap();
        let item = vault.find_child(1, "file.txt").unwrap().unwrap();
        assert_eq!(
            item.attributes & 0x3,
            0x3,
            "attributes persist in authenticated .ndr metadata"
        );
        assert_eq!(
            item.last_write_time,
            116_444_736_000_000_000 + 1_577_934_245u64 * 10_000_000
        );
        assert_eq!(
            vault.find_child(1, "folder").unwrap().unwrap().attributes & 0x2,
            0x2
        );
        drop(vault);
        let opened = Vault::unlock(&path, "property test password 2026".into()).unwrap();
        let item = opened.find_child(1, "file.txt").unwrap().unwrap();
        assert_eq!(
            item.attributes & 0x3,
            0x3,
            "unlock must keep original attributes"
        );
        drop(opened);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "requires installed WinFsp and unused drive letter; disposable encrypted test data"]
    fn shutdown_freezes_all_mounts_only_after_every_file_is_closed() {
        let dir = std::env::temp_dir().join(format!("ndr-winfsp-shutdown-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("shutdown.ndr");
        let mut vault = Vault::create(&path, "test shutdown password".into()).unwrap();
        vault.add_file(1, "Étude.txt", b"tree content").unwrap();
        let legacy_id = vault.add_file(1, "Legacy.txt", b"legacy content").unwrap();
        let gate = Arc::new(Mutex::new(()));
        let tree = VaultTreeMount::start(path.clone(), &vault, Arc::clone(&gate), &[]).unwrap();
        let occupied = [tree.drive_letter().unwrap()];
        let legacy = VaultMount::start(
            0,
            path,
            &vault,
            1,
            vault.entry_info(legacy_id).unwrap(),
            gate,
            &occupied,
        )
        .unwrap();
        let tree_path = tree.mount_root.join("étude.txt");
        let legacy_path = legacy.file_path.clone();
        let mut trees = [tree];
        let mut legacy = [legacy];

        let editor = std::fs::File::open(&legacy_path).unwrap();
        assert!(VaultTreeMount::prepare_shutdown(&trees, &legacy).is_err());
        assert!(!trees[0].is_revoked());
        assert_eq!(std::fs::read(&tree_path).unwrap(), b"tree content");
        drop(editor);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while trees[0].has_open_files() || legacy[0].has_open_files() {
            assert!(
                std::time::Instant::now() < deadline,
                "WinFsp did not release the test handles"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        VaultTreeMount::prepare_shutdown(&trees, &legacy).unwrap();
        assert!(
            std::fs::File::open(&tree_path).is_err(),
            "tree must deny a late open"
        );
        assert!(
            std::fs::File::open(&legacy_path).is_err(),
            "legacy mount must deny a late open"
        );
        assert!(std::fs::write(trees[0].mount_root.join("late.txt"), b"late create").is_err());
        trees[0].finish().unwrap();
        legacy[0].finish().unwrap();
        drop((trees, legacy, vault));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires installed WinFsp and unused drive letter; disposable encrypted test data"]
    fn mounted_tree_respects_transfer_reservation_and_session_revocation() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!(
            "ndr-winfsp-revocation-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("revoked.ndr");
        let mut original = Vault::create(&path, "test session expiry 2026".into()).unwrap();
        original.add_file(1, "already-open.txt", b"before").unwrap();
        let mut mount =
            VaultTreeMount::start(path, &original, Arc::new(Mutex::new(())), &[]).unwrap();
        let root = mount.mount_root.clone();
        let mut opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.join("already-open.txt"))
            .unwrap();
        assert!(mount.has_open_files());
        assert!(VaultTreeMount::prepare_shutdown(std::slice::from_ref(&mount), &[]).is_err());
        assert!(mount.finish().is_err());
        assert!(
            !mount.is_revoked(),
            "a busy drive must remain usable after a failed disconnect"
        );
        let reservation = mount.reserve_transfer().unwrap();
        assert!(
            std::fs::write(root.join("blocked-during-import.txt"), b"not committed").is_err(),
            "Windows file creation must fail quickly, not deadlock while NDR is transferring"
        );
        drop(reservation);
        std::fs::write(root.join("allowed.txt"), b"after transfer").unwrap();
        mount.revoke();
        assert!(mount.is_revoked());
        assert!(
            std::fs::File::open(root.join("already-open.txt")).is_err(),
            "session expiry must block new plaintext read handles"
        );
        opened.write_all(b"after!").unwrap();
        opened.sync_all().unwrap();
        drop(opened);
        let closed = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while mount.has_open_files() {
            assert!(
                std::time::Instant::now() < closed,
                "the last external editor handle did not close"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        mount.finish().unwrap();
        drop(mount);
        original.reload_after_mount().unwrap();
        let item = original.find_child(1, "already-open.txt").unwrap().unwrap();
        assert_eq!(
            original.read_file(item.id).unwrap(),
            b"after!",
            "an existing editor must be able to save before the revoked mount disconnects"
        );
        let allowed = original.find_child(1, "allowed.txt").unwrap().unwrap();
        assert_eq!(original.read_file(allowed.id).unwrap(), b"after transfer");
        assert!(
            original
                .find_child(1, "blocked-during-import.txt")
                .unwrap()
                .is_none()
        );
        drop(original);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn closed_dirty_file_is_retried_before_finish_admission() {
        let owned = OwnedMountTest::new("closed-dirty-recovery");
        let (mut tree, file, _path) = closed_dirty_tree(&owned);

        tree.retry_closed_dirty_files().unwrap();

        let file = file.lock().unwrap();
        assert!(!file.dirty);
        assert_eq!(file.open_files, 0);
        assert_eq!(file.saved_revision, 1);
        assert!(file.last_error.is_none());
        drop(file);
        tree.check_disconnect().unwrap();
        tree.vault.reload_after_mount().unwrap();
        let item = tree.vault.find_child(1, "edited.txt").unwrap().unwrap();
        assert_eq!(tree.vault.read_file(item.id).unwrap(), b"edited");
        drop(tree);
    }

    #[test]
    fn failed_closed_dirty_retry_preserves_edits_and_blocks_finish() {
        let owned = OwnedMountTest::new("closed-dirty-failure");
        let (mut tree, file, path) = closed_dirty_tree(&owned);
        std::fs::remove_file(path).unwrap();

        let error = tree.retry_closed_dirty_files().unwrap_err();
        assert!(error.contains("removed or replaced"), "{error}");
        assert!(tree.last_error.is_some());
        assert!(tree.check_disconnect().is_err());

        let file = file.lock().unwrap();
        assert!(file.dirty, "failed retry must retain edited plaintext");
        assert_eq!(file.open_files, 0);
        assert_eq!(file.saved_revision, 0);
        assert!(file.last_error.is_some());
        drop(file);

        // A second recovery attempt must keep reporting the still-unsaved
        // state instead of treating the closed file as disposable.
        assert!(tree.retry_closed_dirty_files().is_err());
        assert!(tree.check_disconnect().is_err());
        drop(tree);
    }
}
