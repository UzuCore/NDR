//! NDR single-file encrypted filesystem, format v2.
//! Inspired by the appendable single-file block index of CoverFS, but not
//! derived from its crypto implementation. AES-256-GCM is provided by OpenSSL.
//! No SQL, no virtual-drive driver, no plaintext staging on normal operations.
use openssl::{
    hash::MessageDigest,
    pkcs5::pbkdf2_hmac,
    pkey::PKey,
    rand::rand_bytes,
    sign::Signer,
    symm::{Cipher, Crypter, Mode},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use zeroize::{Zeroize, Zeroizing};

pub const EXTENSION: &str = "ndr";
pub const STREAM_CHUNK_SIZE: usize = 8 * 1024 * 1024;
pub const MAX_FILE_SIZE: usize = 64 * 1024 * 1024;
const MAGIC: &[u8; 8] = b"NDRV3FS!";
const HEADER_SIZE: u64 = 128;
const SLOT_SIZE: u64 = 48;
const KDF_ITERATIONS: usize = 600_000;
const MAX_META: usize = 64 * 1024 * 1024;
const RECORD_HEADER: usize = 33; // kind, ciphertext length, random nonce, GCM tag
const KIND_META: u8 = 0x4d;
const KIND_DATA: u8 = 0x44;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionPolicy {
    CloseOnLeave,
    Inactive(Duration),
    Elapsed(Duration),
    UntilExit,
}
impl SessionPolicy {
    pub fn from_settings(settings: &crate::settings::Settings) -> Self {
        let minutes = settings
            .values
            .get("VaultSessionMinutes")
            .and_then(|v| v.as_i64())
            .unwrap_or(10)
            .clamp(1, 1440) as u64;
        match settings.text("VaultSessionPolicy", "elapsed").as_str() {
            "exit" => Self::UntilExit,
            _ => Self::Elapsed(Duration::from_secs(minutes * 60)),
        }
    }
    pub fn expired(self, opened: Instant, last_used: Instant, now: Instant) -> bool {
        match self {
            Self::Inactive(duration) => now.saturating_duration_since(last_used) >= duration,
            Self::Elapsed(duration) => now.saturating_duration_since(opened) >= duration,
            Self::CloseOnLeave | Self::UntilExit => false,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaultItem {
    pub id: i64,
    pub name: String,
    pub folder: bool,
    pub size: i64,
    pub attributes: u32,
    pub creation_time: u64,
    pub last_access_time: u64,
    pub last_write_time: u64,
    pub change_time: u64,
}
impl Drop for VaultItem {
    fn drop(&mut self) {
        self.name.zeroize();
    }
}

// Already lowercase ASCII needs no extra decrypted-name allocation.
// Other names retain Rust's exact Unicode lowercase semantics and the
// same zeroizing temporary storage as before.
enum VaultListKey<'a> {
    Borrowed(&'a str),
    Owned(Zeroizing<String>),
}
impl<'a> VaultListKey<'a> {
    fn new(name: &'a str) -> Self {
        if name
            .bytes()
            .all(|b| b.is_ascii() && !b.is_ascii_uppercase())
        {
            Self::Borrowed(name)
        } else {
            Self::Owned(Zeroizing::new(name.to_lowercase()))
        }
    }
    fn as_str(&self) -> &str {
        match self {
            Self::Borrowed(name) => name,
            Self::Owned(name) => name.as_str(),
        }
    }
}

impl PartialEq for VaultListKey<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}
impl Eq for VaultListKey<'_> {}
impl std::hash::Hash for VaultListKey<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(self.as_str(), state);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Block {
    offset: u64,
    size: u32,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Item {
    id: i64,
    parent: i64,
    name: String,
    folder: bool,
    size: u64,
    blocks: Vec<Block>,
    // Backward-compatible optional authenticated metadata. Older NDRV3
    // indexes omit these fields; they remain readable without migration.
    #[serde(default)]
    attributes: u32,
    #[serde(default)]
    creation_time: u64,
    #[serde(default)]
    last_access_time: u64,
    #[serde(default)]
    last_write_time: u64,
    #[serde(default)]
    change_time: u64,
}
impl Item {
    fn public(&self) -> Result<VaultItem, String> {
        Ok(VaultItem {
            id: self.id,
            name: self.name.clone(),
            folder: self.folder,
            size: i64::try_from(self.size).map_err(|_| "File size overflow")?,
            attributes: if self.attributes == 0 {
                if self.folder { 0x10 } else { 0x20 }
            } else {
                self.attributes
            },
            creation_time: self.creation_time,
            last_access_time: self.last_access_time,
            last_write_time: self.last_write_time,
            change_time: self.change_time,
        })
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Index {
    next_id: i64,
    items: BTreeMap<i64, Item>,
}
// Short-lived copies of the decrypted directory tree exist during atomic
// edits and compaction. Scrub their filenames when those snapshots drop.
impl Drop for Index {
    fn drop(&mut self) {
        for item in self.items.values_mut() {
            item.name.zeroize();
        }
    }
}
impl Index {
    fn child(&self, parent: i64, name: &str) -> Option<&Item> {
        let mut key = None;
        self.items
            .values()
            .filter(|item| item.parent == parent)
            .find(|item| {
                if name.is_ascii() && item.name.is_ascii() {
                    return name.eq_ignore_ascii_case(&item.name);
                }
                let key = key.get_or_insert_with(|| Zeroizing::new(name.to_lowercase()));
                if item.name.is_ascii() {
                    item.name.eq_ignore_ascii_case(key.as_str())
                } else {
                    *Zeroizing::new(item.name.to_lowercase()) == **key
                }
            })
    }
    /// Batch selection uses a bounded map of requested names, not a
    /// retained decrypted directory index. Return the first missing name
    /// in input order, and preserve duplicates for the caller's policy.
    fn select_children<'a>(
        &'a self,
        parent: i64,
        names: &[String],
        mut missing: impl FnMut(&str) -> String,
    ) -> Result<Vec<&'a Item>, String> {
        let mut selected = Vec::with_capacity(names.len());
        self.visit_children(parent, names, |name, item| {
            selected.push(item.ok_or_else(|| missing(name))?);
            Ok(())
        })?;
        Ok(selected)
    }
    fn visit_children<'a>(
        &'a self,
        parent: i64,
        names: &[String],
        mut visit: impl FnMut(&str, Option<&'a Item>) -> Result<(), String>,
    ) -> Result<(), String> {
        const BATCH: usize = 8192;
        for names in names.chunks(BATCH) {
            if names.len() < 16 || self.items.len() < 256 {
                for name in names {
                    visit(name, self.child(parent, name))?;
                }
                continue;
            }
            let mut wanted = HashMap::with_capacity(names.len());
            // Reuse the same zeroizing Unicode keys as listing and index
            // validation. ASCII lowercase keys borrow input names.
            for name in names {
                wanted
                    .entry(VaultListKey::new(name))
                    .or_insert(None::<&Item>);
            }
            let mut remaining = wanted.len();
            for item in self.items.values().filter(|item| item.parent == parent) {
                if let Some(slot) = wanted.get_mut(&VaultListKey::new(&item.name))
                    && slot.is_none()
                {
                    *slot = Some(item);
                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                }
            }
            for name in names {
                visit(
                    name,
                    wanted.get(&VaultListKey::new(name)).and_then(|slot| *slot),
                )?;
            }
        }
        Ok(())
    }
    fn empty() -> Self {
        let mut items = BTreeMap::new();
        items.insert(
            1,
            Item {
                id: 1,
                parent: 0,
                name: String::new(),
                folder: true,
                size: 0,
                blocks: vec![],
                attributes: 0x10,
                creation_time: 0,
                last_access_time: 0,
                last_write_time: 0,
                change_time: 0,
            },
        );
        Self { next_id: 2, items }
    }
    fn check(&self) -> Result<(), String> {
        if self.items.len() > 2_000_000 {
            return Err("Encrypted index exceeds safety limit".into());
        }
        if !self
            .items
            .get(&1)
            .is_some_and(|r| r.folder && r.parent == 0)
        {
            return Err("Encrypted root is invalid".into());
        }
        if self.next_id <= 1 || self.next_id <= *self.items.keys().next_back().unwrap_or(&1) {
            return Err("Encrypted item numbering is invalid".into());
        }
        let mut pairs = HashSet::new();
        for (&key, item) in &self.items {
            if item.id != key {
                return Err("Encrypted item ID does not match index".into());
            }
            if item.id == 1 {
                continue;
            }
            valid_name(&item.name)?;
            if !self.items.get(&item.parent).is_some_and(|p| p.folder) {
                return Err("Invalid encrypted parent reference".into());
            }
            if !pairs.insert((item.parent, VaultListKey::new(&item.name))) {
                return Err("Duplicate encrypted names".into());
            }
            if item.folder && (item.size != 0 || !item.blocks.is_empty()) {
                return Err("Invalid encrypted folder contents".into());
            }
            if !item.folder {
                let mut sum = 0u64;
                for block in &item.blocks {
                    if block.size as usize > STREAM_CHUNK_SIZE {
                        return Err("Encrypted data block is too large".into());
                    }
                    sum = sum
                        .checked_add(block.size as u64)
                        .ok_or("Encrypted file size overflow")?;
                }
                if sum != item.size {
                    return Err("Encrypted file block lengths are inconsistent".into());
                }
            }
            // Bound traversal even for a malicious authenticated metadata
            // snapshot (e.g. tampering through a leaked password).
            let mut ancestor = item.parent;
            let mut depth = 0usize;
            while ancestor != 1 {
                if ancestor == item.id || depth >= 64 {
                    return Err("Encrypted directory cycle or excessive depth".into());
                }
                ancestor = self
                    .items
                    .get(&ancestor)
                    .ok_or("Invalid encrypted ancestor")?
                    .parent;
                depth += 1;
            }
        }
        Ok(())
    }
}
// A named, process-shared semaphore holds the vault write lease even while
// an atomic rewrite briefly closes/replaces the underlying file handle.
struct VaultGate(usize);
impl VaultGate {
    fn acquire(path: &Path) -> Result<Self, String> {
        #[cfg(windows)]
        {
            use windows_sys::Win32::{
                Foundation::{CloseHandle, WAIT_OBJECT_0},
                System::Threading::{CreateSemaphoreW, WaitForSingleObject},
            };
            let path = fs::canonicalize(path).map_err(|e| e.to_string())?;
            let identity = path.to_string_lossy().to_lowercase();
            let digest = openssl::sha::sha256(identity.as_bytes());
            let mut name = "Local\\NDR-Vault-".to_string();
            for byte in &digest[..16] {
                name.push_str(&format!("{byte:02x}"));
            }
            let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
            let handle = unsafe { CreateSemaphoreW(std::ptr::null(), 1, 1, wide.as_ptr()) };
            if handle.is_null() {
                return Err(format!(
                    "Cannot create encrypted session lock: {}",
                    std::io::Error::last_os_error()
                ));
            }
            if unsafe { WaitForSingleObject(handle, 0) } != WAIT_OBJECT_0 {
                unsafe {
                    CloseHandle(handle);
                }
                return Err("This encrypted folder is already unlocked in another session".into());
            }
            Ok(Self(handle as usize))
        }
        #[cfg(not(windows))]
        {
            let _ = path;
            Ok(Self(0))
        }
    }
}
impl Drop for VaultGate {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::{
                Foundation::CloseHandle, System::Threading::ReleaseSemaphore,
            };
            let handle = self.0 as windows_sys::Win32::Foundation::HANDLE;
            unsafe {
                ReleaseSemaphore(handle, 1, std::ptr::null_mut());
                CloseHandle(handle);
            }
        }
    }
}

struct TemporaryEncryptedFile(PathBuf);
impl Drop for TemporaryEncryptedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
/// An unpublished, authenticated data record, bound to the shared physical
/// writer identity. It cannot be constructed from an arbitrary file offset.
/// Dropping it leaves only unreachable ciphertext in the append-only vault.
pub struct StagedVaultChunk {
    block: Block,
    owner: std::sync::Arc<std::sync::Mutex<()>>,
}
impl StagedVaultChunk {
    pub fn len(&self) -> usize {
        self.block.size as usize
    }
    pub fn is_empty(&self) -> bool {
        self.block.size == 0
    }
}

pub struct Vault {
    /// Append/index writer. Cloned mounts share this Windows file cursor.
    handle: File,
    /// Independent read-only Windows file object: seek_read on a synchronous
    /// duplicated HANDLE actually changes the underlying shared file cursor.
    /// A separate read handle prevents any reader from moving the writer.
    read_handle: File,
    pub file: PathBuf,
    key: Zeroizing<[u8; 32]>,
    index: Index,
    generation: u64,
    pending: Option<Index>,
    opened: Instant,
    last_used: Instant,
    gate: Option<VaultGate>,
    // All forked Windows writer handles share a synchronous seek cursor.
    // Serialize the whole physical append and slot update independently
    // of the higher-level writer reservation (unpublished pages may be
    // appended between NDR transfer chunks, but never change its index).
    writer_io: std::sync::Arc<std::sync::Mutex<()>>,
    // Exact authenticated header bytes and the file length they were
    // checked against. A reload still reads the backing file every time.
    verified_header: Option<([u8; 128], u64)>,
    // Ciphertext only; bounded to one data record, never retained by an
    // idle pane or cloned mount. Release before publishing the index.
    write_buffer: RecordWriteBuffer,
}
/// Windows FILETIME (100 ns ticks from 1601-01-01 UTC).
fn current_filetime() -> u64 {
    const EPOCH: u64 = 116_444_736_000_000_000;
    let duration = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    EPOCH.saturating_add((duration.as_nanos() / 100).min(u64::MAX as u128) as u64)
}

fn valid_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.len() > 255
        || name.trim() != name
        || name
            .chars()
            .any(|c| c.is_control() || "/\\:*?\"<>|".contains(c))
    {
        return Err("Invalid container entry name".into());
    }
    Ok(())
}

/// Match the Unicode lowercase keys used by the on-disk index's duplicate check.
pub fn names_equal(left: &str, right: &str) -> bool {
    if left.is_ascii() && right.is_ascii() {
        left.eq_ignore_ascii_case(right)
    } else {
        *Zeroizing::new(left.to_lowercase()) == *Zeroizing::new(right.to_lowercase())
    }
}
fn reserved(name: &str) -> bool {
    name.ends_with(['.', ' ']) || crate::names::is_reserved_device_name(name)
}
fn derive(password: String, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, String> {
    if password.chars().count() < 6 {
        return Err("Password must contain at least 6 characters".into());
    }
    let password = Zeroizing::new(password);
    let mut key = Zeroizing::new([0u8; 32]);
    pbkdf2_hmac(
        password.as_bytes(),
        salt,
        KDF_ITERATIONS,
        MessageDigest::sha256(),
        &mut *key,
    )
    .map_err(|e| format!("Key derivation failed: {e}"))?;
    Ok(key)
}
// Hold an exclusive OS handle across the entire authenticated session.
// This rejects stale concurrent writers even across independent NDR processes.
fn exclusive(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Read-only metadata probes and backup readers remain possible, but
        // other read-write openers cannot acquire a writer handle.
        // Continue to deny concurrent writers, but allow Explorer to
        // rename or delete the physical encrypted container. All writes
        // stay on the authenticated handle, never a replacement pathname.
        options.share_mode(1 | 4);
    }
    options
}
#[cfg(windows)]
fn file_identity(handle: &File) -> Option<(u32, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
    (unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } != 0).then_some((
        info.dwVolumeSerialNumber,
        ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
    ))
}

#[cfg(windows)]
fn reopen_handle(handle: &File, access: u32, share: u32) -> Result<File, String> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::{Foundation::INVALID_HANDLE_VALUE, Storage::FileSystem::ReOpenFile};
    let opened = unsafe { ReOpenFile(handle.as_raw_handle(), access, share, 0) };
    if opened == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(unsafe { File::from_raw_handle(opened) })
}

/// A separate synchronous file object, not a duplicate shared seek cursor.
/// Reopening the original handle avoids accidentally reading a replacement
/// file if Explorer renames or removes the container during authentication.
fn independent_reader(handle: &File, path: &Path) -> Result<File, String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::GENERIC_READ;
        if let Ok(file) = reopen_handle(handle, GENERIC_READ, 1 | 2 | 4) {
            return Ok(file);
        }
        // Some providers do not implement ReOpenFile. Accept a pathname
        // reader only after both handles report the same identity.
        let file = File::open(path).map_err(|e| e.to_string())?;
        if file_identity(handle).is_some_and(|id| file_identity(&file) == Some(id)) {
            return Ok(file);
        }
        Err("Encrypted container file identity changed".into())
    }
    #[cfg(not(windows))]
    {
        let _ = handle;
        File::open(path).map_err(|e| e.to_string())
    }
}

/// An ordinary session may be removed externally, but compaction and
/// initialization must not replace a different file at the original name.
/// Hold a metadata-only, delete-denying guard during the preparation phase.
fn protect_backing_name(handle: &File, path: &Path) -> Result<File, String> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let mut options = OpenOptions::new();
        options.read(true).share_mode(1 | 2);
        let guard = options.open(path).map_err(|e| e.to_string())?;
        if !file_identity(handle).is_some_and(|id| file_identity(&guard) == Some(id)) {
            return Err("Encrypted container file identity changed".into());
        }
        Ok(guard)
    }
    #[cfg(not(windows))]
    {
        let _ = handle;
        File::open(path).map_err(|e| e.to_string())
    }
}

/// Clean up only the newly created file object on initialization failure.
/// Never remove a pathname that another process could have replaced.
fn discard_failed_creation(handle: &File, path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
        };
        let _ = path;
        if let Ok(delete) = reopen_handle(handle, DELETE, 1 | 2 | 4) {
            let info = FILE_DISPOSITION_INFO { DeleteFile: true };
            unsafe {
                SetFileInformationByHandle(
                    delete.as_raw_handle(),
                    FileDispositionInfo,
                    (&info as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of_val(&info) as u32,
                );
            }
        }
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (handle.metadata(), fs::symlink_metadata(path)) {
            if (a.dev(), a.ino()) == (b.dev(), b.ino()) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

fn record_size(len: usize) -> Result<u64, String> {
    u64::try_from(
        RECORD_HEADER
            .checked_add(len)
            .ok_or("Encrypted record length overflow")?,
    )
    .map_err(|e| e.to_string())
}
fn put_record(
    handle: &mut File,
    key: &[u8; 32],
    kind: u8,
    plaintext: &[u8],
) -> Result<Block, String> {
    let offset = handle.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    RecordWriteBuffer::default().put_at(handle, key, kind, plaintext, offset)
}
#[derive(Default)]
struct RecordWriteBuffer {
    // A complete authenticated header followed by ciphertext. OpenSSL
    // writes directly into the initialized tail; no plaintext is stored here.
    bytes: Vec<u8>,
}
impl RecordWriteBuffer {
    fn clear(&mut self) {
        self.bytes = Vec::new();
    }

    fn put(
        &mut self,
        handle: &mut File,
        key: &[u8; 32],
        kind: u8,
        plaintext: &[u8],
    ) -> Result<Block, String> {
        let offset = handle.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
        self.put_at(handle, key, kind, plaintext, offset)
    }

    /// Caller owns the writer lock and positioned the file at offset.
    /// Each record still gets a fresh nonce and independent GCM context.
    fn put_at(
        &mut self,
        handle: &mut File,
        key: &[u8; 32],
        kind: u8,
        plaintext: &[u8],
        offset: u64,
    ) -> Result<Block, String> {
        let limit = if kind == KIND_META {
            MAX_META
        } else if kind == KIND_DATA {
            STREAM_CHUNK_SIZE
        } else {
            return Err("Invalid encrypted record type".into());
        };
        if plaintext.len() > limit {
            return Err("Encrypted record exceeds size limit".into());
        }
        let length = u32::try_from(plaintext.len()).map_err(|_| "Encrypted record is too large")?;
        let mut nonce = [0u8; 12];
        rand_bytes(&mut nonce).map_err(|e| e.to_string())?;
        let mut aad = [0u8; 5];
        aad[0] = kind;
        aad[1..5].copy_from_slice(&length.to_le_bytes());
        // Bind authenticated ciphertext to its immutable physical record offset.
        // In-vault references may share the record, but swapping record bytes
        // between offsets cannot substitute an authenticated plaintext chunk.
        let mut record_aad = [0u8; 13];
        record_aad[..5].copy_from_slice(&aad);
        record_aad[5..].copy_from_slice(&offset.to_le_bytes());
        let mut tag = [0u8; 16];
        let algorithm = Cipher::aes_256_gcm();
        let needed = RECORD_HEADER
            .checked_add(plaintext.len())
            .and_then(|n| n.checked_add(algorithm.block_size()))
            .ok_or("Encrypted record length overflow")?;
        // Keep the previous initialized length while subsequent records are
        // smaller. Do not repeatedly zero the tail before OpenSSL overwrites it.
        if self.bytes.len() < needed {
            // Never double an existing multi-megabyte allocation merely
            // to accommodate a slightly larger final data page.
            if needed > self.bytes.capacity() {
                self.bytes = vec![0; needed];
            } else {
                self.bytes.resize(needed, 0);
            }
        }
        let ciphertext = &mut self.bytes[RECORD_HEADER..needed];
        let encrypted = (|| -> Result<usize, openssl::error::ErrorStack> {
            let mut crypter = Crypter::new(algorithm, Mode::Encrypt, key, Some(&nonce))?;
            crypter.aad_update(&record_aad)?;
            let count = crypter.update(plaintext, ciphertext)?;
            let rest = crypter.finalize(&mut ciphertext[count..])?;
            crypter.get_tag(&mut tag)?;
            Ok(count + rest)
        })()
        .map_err(|e| format!("Encryption failed: {e}"))?;
        if encrypted != plaintext.len() {
            return Err("Encrypted record length mismatch".into());
        }
        // Assemble only after successful authentication/tag generation.
        // The exact original wire format is retained, now in one write.
        self.bytes[..5].copy_from_slice(&aad);
        self.bytes[5..17].copy_from_slice(&nonce);
        self.bytes[17..RECORD_HEADER].copy_from_slice(&tag);
        handle
            .write_all(&self.bytes[..RECORD_HEADER + encrypted])
            .map_err(|e| e.to_string())?;
        Ok(Block {
            offset,
            size: length,
        })
    }
}
/// Reads authenticated records through a separately opened read-only file
/// object. Windows synchronous HANDLEs share a cursor across try_clone(),
/// and even FileExt::seek_read moves that shared cursor (verified by an
/// independent Windows executable). Never pass a writer or its clone here.
fn read_exact_at(handle: &File, mut target: &mut [u8], offset: u64) -> Result<(), String> {
    #[cfg(not(windows))]
    use std::os::unix::fs::FileExt;
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;
    let mut cursor = offset;
    while !target.is_empty() {
        #[cfg(windows)]
        let n = handle
            .seek_read(target, cursor)
            .map_err(|e| e.to_string())?;
        #[cfg(not(windows))]
        let n = handle.read_at(target, cursor).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("Unexpected end of encrypted record".into());
        }
        cursor = cursor
            .checked_add(n as u64)
            .ok_or("Encrypted file offset overflow")?;
        target = &mut target[n..];
    }
    Ok(())
}

/// Operation-local scratch space, never a plaintext page cache. Each read
/// verifies the record's current bytes. Plaintext is zeroized on drop or
/// failed authentication, and never returned before GCM finalize succeeds.
#[derive(Default)]
pub struct VaultReadBuffer {
    record: Vec<u8>,
    plain: Zeroizing<Vec<u8>>,
}
impl VaultReadBuffer {
    /// Retain the allocation, but erase authenticated plaintext between
    /// cooperative transfer frames, including when the UI is paused.
    pub fn wipe_plaintext(&mut self) {
        self.plain.as_mut_slice().zeroize();
    }
    fn read<'a>(
        &'a mut self,
        handle: &File,
        key: &[u8; 32],
        size: u64,
        block: &Block,
        expected: u8,
    ) -> Result<&'a [u8], String> {
        let result = self.decrypt_record(handle, key, size, block, expected);
        if let Err(error) = result {
            self.plain.zeroize();
            return Err(error);
        }
        Ok(&self.plain)
    }

    fn decrypt_record(
        &mut self,
        handle: &File,
        key: &[u8; 32],
        size: u64,
        block: &Block,
        expected: u8,
    ) -> Result<(), String> {
        let limit = if expected == KIND_META {
            MAX_META
        } else if expected == KIND_DATA {
            STREAM_CHUNK_SIZE
        } else {
            return Err("Invalid encrypted record type".into());
        };
        if block.size as usize > limit {
            return Err("Encrypted record exceeds size limit".into());
        }
        if block.offset < HEADER_SIZE
            || block
                .offset
                .checked_add(record_size(block.size as usize)?)
                .is_none_or(|end| end > size)
        {
            return Err("Encrypted block points outside container".into());
        }
        self.record.resize(RECORD_HEADER + block.size as usize, 0);
        read_exact_at(handle, &mut self.record, block.offset)?;
        let (header, cipher) = self.record.split_at(RECORD_HEADER);
        if header[0] != expected
            || u32::from_le_bytes(header[1..5].try_into().unwrap()) != block.size
        {
            return Err("Encrypted record header mismatch".into());
        }
        let mut record_aad = [0u8; 13];
        record_aad[..5].copy_from_slice(&header[..5]);
        record_aad[5..].copy_from_slice(&block.offset.to_le_bytes());
        let algorithm = Cipher::aes_256_gcm();
        let needed = cipher
            .len()
            .checked_add(algorithm.block_size())
            .ok_or("Encrypted record length overflow")?;
        // Avoid reallocating a live plaintext buffer. The old allocation
        // is scrubbed by Zeroizing before it is released.
        if needed > self.plain.capacity() {
            self.plain = Zeroizing::new(vec![0; needed]);
        } else {
            if needed < self.plain.len() {
                self.plain[needed..].zeroize();
            }
            self.plain.resize(needed, 0);
        }
        // Same AES-GCM operations as openssl::symm::decrypt_aead, writing
        // into reusable, zeroizing storage instead of a fresh Vec.
        let decrypted = (|| -> Result<usize, openssl::error::ErrorStack> {
            let mut crypter = Crypter::new(algorithm, Mode::Decrypt, key, Some(&header[5..17]))?;
            crypter.aad_update(&record_aad)?;
            let count = crypter.update(cipher, &mut self.plain)?;
            crypter.set_tag(&header[17..33])?;
            Ok(count + crypter.finalize(&mut self.plain[count..])?)
        })()
        .map_err(|_| {
            "Wrong password, damaged encrypted container, or authentication failure".to_owned()
        })?;
        if decrypted != block.size as usize {
            return Err("Encrypted record length mismatch".into());
        }
        self.plain[decrypted..].zeroize();
        self.plain.truncate(decrypted);
        Ok(())
    }
}

/// Capture the backing length once for a synchronous operation over its
/// authenticated index. For UI streaming, recheck the backing length on
/// every call rather than retaining a length across frames.
struct RecordReader<'a> {
    handle: &'a File,
    key: &'a [u8; 32],
    size: u64,
    scratch: VaultReadBuffer,
}
impl<'a> RecordReader<'a> {
    fn new(handle: &'a File, key: &'a [u8; 32]) -> Result<Self, String> {
        Ok(Self {
            handle,
            key,
            size: handle.metadata().map_err(|e| e.to_string())?.len(),
            scratch: Default::default(),
        })
    }
    fn read(&mut self, block: &Block, expected: u8) -> Result<&[u8], String> {
        self.scratch
            .read(self.handle, self.key, self.size, block, expected)
    }
}
fn get_record(
    handle: &File,
    key: &[u8; 32],
    block: &Block,
    expected: u8,
) -> Result<Zeroizing<Vec<u8>>, String> {
    let mut reader = RecordReader::new(handle, key)?;
    reader.read(block, expected)?;
    Ok(std::mem::take(&mut reader.scratch.plain))
}
// Authenticate both metadata pointers using a keyed HMAC over the v3 header
// prefix, slot index, and generation/offset/length. A silent downgrade on
// corrupt latest pointer is forbidden. Full-file replay needs a trusted
// external monotonic counter; no self-contained file can prevent it.
fn slot_mac(
    key: &[u8; 32],
    header_prefix: &[u8],
    index: usize,
    slot: &[u8],
) -> Result<[u8; 16], String> {
    let pkey = PKey::hmac(key).map_err(|e| e.to_string())?;
    let mut signer = Signer::new(MessageDigest::sha256(), &pkey).map_err(|e| e.to_string())?;
    signer
        .update(b"NDRV3 metadata slot")
        .map_err(|e| e.to_string())?;
    signer.update(header_prefix).map_err(|e| e.to_string())?;
    signer.update(&[index as u8]).map_err(|e| e.to_string())?;
    signer.update(&slot[..24]).map_err(|e| e.to_string())?;
    let tag = signer.sign_to_vec().map_err(|e| e.to_string())?;
    Ok(tag[..16].try_into().unwrap())
}
fn slot_bytes(
    generation: u64,
    block: &Block,
    key: &[u8; 32],
    prefix: &[u8],
    index: usize,
) -> Result<[u8; 48], String> {
    let mut out = [0u8; 48];
    out[..8].copy_from_slice(&generation.to_le_bytes());
    out[8..16].copy_from_slice(&block.offset.to_le_bytes());
    out[16..24].copy_from_slice(&record_size(block.size as usize)?.to_le_bytes());
    let mac = slot_mac(key, prefix, index, &out)?;
    out[24..40].copy_from_slice(&mac);
    Ok(out)
}
fn read_slot(
    header: &[u8; 128],
    index: usize,
    len: u64,
    key: &[u8; 32],
) -> Result<(u64, Block), String> {
    let at = 32 + index * SLOT_SIZE as usize;
    let slot = &header[at..at + SLOT_SIZE as usize];
    let mac = slot_mac(key, &header[..32], index, slot)?;
    if !openssl::memcmp::eq(&mac, &slot[24..40]) || slot[40..48].iter().any(|&b| b != 0) {
        return Err("Encrypted container metadata pointer has been altered".into());
    }
    let generation = u64::from_le_bytes(slot[..8].try_into().unwrap());
    let offset = u64::from_le_bytes(slot[8..16].try_into().unwrap());
    let record_len = u64::from_le_bytes(slot[16..24].try_into().unwrap());
    if generation == 0
        || record_len < RECORD_HEADER as u64
        || record_len > MAX_META as u64 + RECORD_HEADER as u64
        || offset < HEADER_SIZE
        || offset.checked_add(record_len).is_none_or(|end| end > len)
    {
        return Err("Encrypted container metadata pointer is invalid".into());
    }
    Ok((
        generation,
        Block {
            offset,
            size: u32::try_from(record_len - RECORD_HEADER as u64).map_err(|e| e.to_string())?,
        },
    ))
}

impl Vault {
    /// A second authenticated handle for an in-process WinFsp mount. The
    /// original Vault retains the exclusive path gate. Never open a second
    /// independent writer or use this handle outside the mount lifetime.
    pub fn fork_for_mount(&self) -> Result<Self, String> {
        if self.pending.is_some() {
            return Err("An encrypted transfer is already in progress".into());
        }
        Ok(Self {
            handle: self.handle.try_clone().map_err(|e| e.to_string())?,
            read_handle: independent_reader(&self.handle, &self.file)?,
            file: self.file.clone(),
            key: Zeroizing::new(*self.key),
            index: self.index.clone(),
            generation: self.generation,
            pending: None,
            opened: self.opened,
            last_used: self.last_used,
            gate: None,
            writer_io: self.writer_io.clone(),
            verified_header: self.verified_header,
            write_buffer: RecordWriteBuffer::default(),
        })
    }

    /// Refresh the original in-memory view after a virtual filesystem writer
    /// commits an authenticated index, without requiring the password again.
    pub fn reload_after_mount(&mut self) -> Result<(), String> {
        if self.pending.is_some() {
            return Err("Cannot refresh during encrypted transfer".into());
        }
        let verified = self.verified_header.take();
        let mut header = [0u8; 128];
        let len = {
            let io = self.writer_io.clone();
            let _io = io.lock().map_err(|_| "Encrypted writer lock poisoned")?;
            read_exact_at(&self.read_handle, &mut header, 0)?;
            self.handle.metadata().map_err(|e| e.to_string())?.len()
        };
        if verified.as_ref() == Some(&(header, len)) {
            self.verified_header = verified;
            self.touch();
            return Ok(());
        }
        // Do not reuse any previous verification after a changed or
        // truncated header. Changed bytes always take both HMAC checks.
        self.verified_header = None;
        if &header[..8] != MAGIC {
            return Err("Encrypted container header changed".into());
        }
        let first = read_slot(&header, 0, len, &self.key)?;
        let second = read_slot(&header, 1, len, &self.key)?;
        if first.0.abs_diff(second.0) > 1
            || (first.0 == second.0
                && (first.1.offset != second.1.offset || first.1.size != second.1.size))
        {
            return Err("Encrypted metadata pointer generations are inconsistent".into());
        }
        let (generation, block) = if first.0 >= second.0 { first } else { second };
        // Opening a tree with many files should not decode and parse the
        // entire authenticated index for every Explorer attribute query.
        if generation == self.generation {
            self.verified_header = Some((header, len));
            self.touch();
            return Ok(());
        }
        let bytes = get_record(&self.read_handle, &self.key, &block, KIND_META)?;
        let index: Index =
            serde_json::from_slice(&bytes).map_err(|_| "Encrypted metadata invalid")?;
        index.check()?;
        for item in index.items.values() {
            if !item.folder {
                for block in &item.blocks {
                    if block.offset < HEADER_SIZE
                        || block.size as usize > STREAM_CHUNK_SIZE
                        || block
                            .offset
                            .checked_add(record_size(block.size as usize)?)
                            .is_none_or(|end| end > len)
                    {
                        return Err("Encrypted data block points outside container".into());
                    }
                }
            }
        }
        self.index = index;
        self.generation = generation;
        self.verified_header = Some((header, len));
        self.touch();
        Ok(())
    }
    pub fn create(path: &Path, password: String) -> Result<Self, String> {
        let password = Zeroizing::new(password);
        if password.chars().count() < 6 {
            return Err("Password must contain at least 6 characters".into());
        }
        if !path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(EXTENSION))
        {
            return Err("Encrypted containers must use .ndr extension".into());
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        let mut handle = exclusive(&mut options)
            .open(path)
            .map_err(|e| e.to_string())?;
        let cleanup_handle = match handle.try_clone() {
            Ok(clone) => clone,
            Err(error) => {
                discard_failed_creation(&handle, path);
                return Err(error.to_string());
            }
        };
        let gate = match VaultGate::acquire(path) {
            Ok(gate) => gate,
            Err(error) => {
                discard_failed_creation(&cleanup_handle, path);
                return Err(error);
            }
        };
        let creation_guard = match protect_backing_name(&handle, path) {
            Ok(guard) => guard,
            Err(error) => {
                discard_failed_creation(&cleanup_handle, path);
                return Err(error);
            }
        };
        let result = (|| {
            let mut header = [0u8; 128];
            header[..8].copy_from_slice(MAGIC);
            rand_bytes(&mut header[8..24]).map_err(|e| e.to_string())?;
            header[24..28].copy_from_slice(&(KDF_ITERATIONS as u32).to_le_bytes());
            handle.write_all(&header).map_err(|e| e.to_string())?;
            let key = derive((*password).clone(), &header[8..24])?;
            let read_handle = independent_reader(&handle, path)?;
            let mut result = Self {
                handle,
                read_handle,
                file: path.to_path_buf(),
                key,
                index: Index::empty(),
                generation: 0,
                pending: None,
                opened: Instant::now(),
                last_used: Instant::now(),
                gate: Some(gate),
                writer_io: Default::default(),
                verified_header: None,
                write_buffer: RecordWriteBuffer::default(),
            };
            result.commit_index()?;
            Ok::<_, String>(result)
        })();
        drop(creation_guard);
        if result.is_err() {
            discard_failed_creation(&cleanup_handle, path);
        }
        drop(cleanup_handle);
        result
    }
    pub fn unlock(path: &Path, password: String) -> Result<Self, String> {
        let gate = VaultGate::acquire(path)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        let mut handle = exclusive(&mut options)
            .open(path)
            .map_err(|e| format!("Cannot open encrypted container exclusively: {e}"))?;
        let mut header = [0u8; 128];
        handle
            .read_exact(&mut header)
            .map_err(|_| "Not an NDR v3 container".to_owned())?;
        if &header[..8] != MAGIC
            || u32::from_le_bytes(header[24..28].try_into().unwrap()) as usize != KDF_ITERATIONS
        {
            return Err("Unsupported NDR encrypted container format".into());
        }
        let key = derive(password, &header[8..24])?;
        Self::from_open(handle, path.to_path_buf(), key, gate, header)
    }
    fn from_open(
        mut handle: File,
        file: PathBuf,
        key: Zeroizing<[u8; 32]>,
        gate: VaultGate,
        header: [u8; 128],
    ) -> Result<Self, String> {
        if &header[..8] != MAGIC
            || u32::from_le_bytes(header[24..28].try_into().unwrap()) as usize != KDF_ITERATIONS
        {
            return Err("Unsupported NDR encrypted container format".into());
        }
        let len = handle.metadata().map_err(|e| e.to_string())?.len();
        let first = read_slot(&header, 0, len, &key)?;
        let second = read_slot(&header, 1, len, &key)?;
        if first.0.abs_diff(second.0) > 1
            || (first.0 == second.0
                && (first.1.offset != second.1.offset || first.1.size != second.1.size))
        {
            return Err("Encrypted metadata pointer generations are inconsistent".into());
        }
        let (generation, block) = if first.0 >= second.0 { first } else { second };
        let bytes = get_record(&handle, &key, &block, KIND_META)?;
        let index: Index = serde_json::from_slice(&bytes)
            .map_err(|_| "Wrong password or encrypted metadata damaged".to_owned())?;
        index.check()?;
        for item in index.items.values() {
            if item.folder {
                continue;
            }
            for block in &item.blocks {
                if block.offset < HEADER_SIZE
                    || block.size as usize > STREAM_CHUNK_SIZE
                    || block
                        .offset
                        .checked_add(record_size(block.size as usize)?)
                        .is_none_or(|end| end > len)
                {
                    return Err("Encrypted data block points outside its container".into());
                }
            }
        }
        handle.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
        let read_handle = independent_reader(&handle, &file)?;
        Ok(Self {
            handle,
            read_handle,
            file,
            key,
            index,
            generation,
            pending: None,
            opened: Instant::now(),
            last_used: Instant::now(),
            gate: Some(gate),
            writer_io: Default::default(),
            verified_header: Some((header, len)),
            write_buffer: RecordWriteBuffer::default(),
        })
    }
    fn commit_index(&mut self) -> Result<(), String> {
        self.verified_header = None;
        self.index.check()?;
        let data = Zeroizing::new(serde_json::to_vec(&self.index).map_err(|e| e.to_string())?);
        if data.len() > MAX_META {
            return Err("Encrypted folder index exceeds 64 MiB".into());
        }
        // Hold through both durability barriers and the authenticated slot
        // update: no fork may move the writer cursor during publication.
        let io = self.writer_io.clone();
        let _io = io.lock().map_err(|_| "Encrypted writer lock poisoned")?;
        let block = put_record(&mut self.handle, &self.key, KIND_META, &data)?;
        self.handle.sync_data().map_err(|e| e.to_string())?;
        let generation = self
            .generation
            .checked_add(1)
            .ok_or("Encrypted generation overflow")?;
        let mut prefix = [0u8; 32];
        self.handle
            .seek(SeekFrom::Start(0))
            .map_err(|e| e.to_string())?;
        self.handle
            .read_exact(&mut prefix)
            .map_err(|e| e.to_string())?;
        if generation == 1 {
            // Both slots are populated from the beginning so zeroing either
            // one cannot be confused with an unused slot later.
            for index in 0..2usize {
                let slot = slot_bytes(generation, &block, &self.key, &prefix, index)?;
                self.handle
                    .seek(SeekFrom::Start(32 + index as u64 * SLOT_SIZE))
                    .map_err(|e| e.to_string())?;
                self.handle.write_all(&slot).map_err(|e| e.to_string())?;
            }
        } else {
            let index = (generation % 2) as usize;
            let slot = slot_bytes(generation, &block, &self.key, &prefix, index)?;
            self.handle
                .seek(SeekFrom::Start(32 + index as u64 * SLOT_SIZE))
                .map_err(|e| e.to_string())?;
            self.handle.write_all(&slot).map_err(|e| e.to_string())?;
        }
        self.handle.sync_all().map_err(|e| e.to_string())?;
        self.generation = generation;
        self.touch();
        Ok(())
    }
    fn append_data(&mut self, bytes: &[u8]) -> Result<Block, String> {
        let io = self.writer_io.clone();
        let _io = io.lock().map_err(|_| "Encrypted writer lock poisoned")?;
        self.write_buffer
            .put(&mut self.handle, &self.key, KIND_DATA, bytes)
    }

    fn append_blocks(&mut self, bytes: &[u8]) -> Result<Vec<Block>, String> {
        let io = self.writer_io.clone();
        let _io = io.lock().map_err(|_| "Encrypted writer lock poisoned")?;
        let mut blocks = Vec::with_capacity(bytes.len().div_ceil(STREAM_CHUNK_SIZE));
        if bytes.is_empty() {
            return Ok(blocks);
        }
        let mut offset = self
            .handle
            .seek(SeekFrom::End(0))
            .map_err(|e| e.to_string())?;
        for chunk in bytes.chunks(STREAM_CHUNK_SIZE) {
            let next = offset
                .checked_add(record_size(chunk.len())?)
                .ok_or("Encrypted record offset overflow")?;
            blocks.push(self.write_buffer.put_at(
                &mut self.handle,
                &self.key,
                KIND_DATA,
                chunk,
                offset,
            )?);
            offset = next;
        }
        Ok(blocks)
    }

    /// Write only ciphertext to this container. No plaintext scratch file,
    /// metadata publication, generation update or durability claim.
    pub fn stage_chunk(&mut self, bytes: &[u8]) -> Result<StagedVaultChunk, String> {
        if self.pending.is_some() {
            return Err("Cannot stage data during this encrypted stream".into());
        }
        // Unpublished mount staging may run outside a transaction; don't
        // hold a large scratch allocation until the next unrelated call.
        let result = self.append_data(bytes);
        self.write_buffer.clear();
        let block = result?;
        Ok(StagedVaultChunk {
            block,
            owner: self.writer_io.clone(),
        })
    }
    pub fn read_staged_chunk(
        &self,
        chunk: &StagedVaultChunk,
    ) -> Result<Zeroizing<Vec<u8>>, String> {
        if !std::sync::Arc::ptr_eq(&self.writer_io, &chunk.owner) {
            return Err("Encrypted staged chunk belongs to a different container".into());
        }
        get_record(&self.read_handle, &self.key, &chunk.block, KIND_DATA)
    }

    fn transaction<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        if self.pending.is_some() {
            return Err("Encrypted file stream is in progress".into());
        }
        let old = self.index.clone();
        let result = operation(self);
        self.write_buffer.clear();
        match result.and_then(|value| {
            self.commit_index()?;
            Ok(value)
        }) {
            Ok(value) => Ok(value),
            Err(error) => {
                self.index = old;
                Err(error)
            }
        }
    }
    /// Detect both Windows delete-pending (the directory entry can remain
    /// until the last handle closes) and Explorer recycle/rename/replacement.
    /// Access-denied or provider errors alone are not proof of deletion.
    pub fn backing_removed(&self) -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_STANDARD_INFO, FileStandardInfo,
                GetFileInformationByHandleEx,
            };
            let mut info = unsafe { std::mem::zeroed::<FILE_STANDARD_INFO>() };
            if unsafe {
                GetFileInformationByHandleEx(
                    self.handle.as_raw_handle(),
                    FileStandardInfo,
                    (&mut info as *mut FILE_STANDARD_INFO).cast(),
                    std::mem::size_of_val(&info) as u32,
                )
            } != 0
                && info.DeletePending
            {
                return true;
            }
            let mut options = OpenOptions::new();
            options
                .access_mode(0)
                .share_mode(1 | 2 | 4)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            match options.open(&self.file) {
                Ok(file) => match (file_identity(&self.handle), file_identity(&file)) {
                    (Some(old), Some(current)) => old != current,
                    _ => false,
                },
                Err(error) => matches!(error.raw_os_error(), Some(2 | 3 | 303)),
            }
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::MetadataExt;
            match (self.handle.metadata(), fs::metadata(&self.file)) {
                (Ok(old), Ok(current)) => (old.dev(), old.ino()) != (current.dev(), current.ino()),
                (_, Err(error)) => error.kind() == std::io::ErrorKind::NotFound,
                _ => false,
            }
        }
    }

    pub fn expired(&self, policy: SessionPolicy) -> bool {
        policy.expired(self.opened, self.last_used, Instant::now())
    }
    pub fn touch(&mut self) {
        self.last_used = Instant::now();
    }
    fn folder(&self, id: i64) -> Result<(), String> {
        if self.index.items.get(&id).is_some_and(|i| i.folder) {
            Ok(())
        } else {
            Err("Encrypted folder was not found".into())
        }
    }
    fn item(&self, id: i64) -> Result<&Item, String> {
        self.index
            .items
            .get(&id)
            .ok_or_else(|| "Encrypted item not found".into())
    }
    fn child(&self, parent: i64, name: &str) -> Option<&Item> {
        self.index.child(parent, name)
    }
    fn new_item(&mut self, parent: i64, name: &str, folder: bool) -> Result<i64, String> {
        valid_name(name)?;
        self.folder(parent)?;
        if self.child(parent, name).is_some() {
            return Err(format!("Destination already exists: {name}"));
        }
        self.insert_unique_item(parent, name, folder)
    }
    // Call only after proving uniqueness. Nested children copied from a
    // checked index into a newly created parent have no competing entries.
    // Still validate the name and parent, and retain commit_index's checks.
    fn insert_unique_item(&mut self, parent: i64, name: &str, folder: bool) -> Result<i64, String> {
        valid_name(name)?;
        self.folder(parent)?;
        let id = self.index.next_id;
        self.index.next_id = id.checked_add(1).ok_or("Encrypted item ID overflow")?;
        let now = current_filetime();
        self.index.items.insert(
            id,
            Item {
                id,
                parent,
                name: name.into(),
                folder,
                size: 0,
                blocks: Vec::new(),
                attributes: if folder { 0x10 } else { 0x20 },
                creation_time: now,
                last_access_time: now,
                last_write_time: now,
                change_time: now,
            },
        );
        Ok(id)
    }
    fn is_within(&self, mut folder: i64, ancestor: i64) -> Result<bool, String> {
        while folder != 1 {
            if folder == ancestor {
                return Ok(true);
            }
            folder = self.item(folder)?.parent;
        }
        Ok(ancestor == 1)
    }

    fn erase(&mut self, ids: &[i64]) -> Result<(), String> {
        let mut includes_folder = false;
        for &id in ids {
            if id == 1 {
                return Err("Cannot delete container root".into());
            }
            includes_folder |= self.item(id)?.folder;
        }

        let mut children = HashMap::<i64, Vec<i64>>::new();
        if includes_folder {
            for item in self.index.items.values() {
                children.entry(item.parent).or_default().push(item.id);
            }
        }
        let mut remaining = ids.to_vec();
        while let Some(id) = remaining.pop() {
            if let Some(mut item) = self.index.items.remove(&id) {
                item.name.zeroize();
            }
            if let Some(descendants) = children.remove(&id) {
                remaining.extend(descendants);
            }
        }
        Ok(())
    }
    fn replace(&mut self, parent: i64, name: &str, replace: bool) -> Result<(), String> {
        if let Some(existing) = self.child(parent, name).map(|i| i.id) {
            if !replace {
                return Err(format!("Destination already exists: {name}"));
            }
            self.erase(&[existing])?;
        }
        Ok(())
    }
    /// The mount only needs to know whether a directory has a child before
    /// deleting it, not build, sort and clone its entire listing.
    pub fn directory_is_empty(&self, id: i64) -> Result<bool, String> {
        self.folder(id)?;
        Ok(!self
            .index
            .items
            .values()
            .any(|item| item.id != id && item.parent == id))
    }
    pub fn list(&mut self, parent: i64) -> Result<Vec<VaultItem>, String> {
        self.folder(parent)?;
        let mut items: Vec<_> = self
            .index
            .items
            .values()
            .filter(|item| item.parent == parent)
            .map(|item| (item, VaultListKey::new(&item.name)))
            .collect();
        items.sort_unstable_by(|(a, a_name), (b, b_name)| {
            b.folder
                .cmp(&a.folder)
                .then_with(|| a_name.as_str().cmp(b_name.as_str()))
                .then_with(|| a.id.cmp(&b.id))
        });
        items.into_iter().map(|(item, _)| item.public()).collect()
    }
    pub fn entry_info(&self, id: i64) -> Result<VaultItem, String> {
        self.item(id)?.public()
    }
    /// Bounded name-only query of the authenticated index. No decrypted
    /// files, paths or results are persisted.
    pub fn search_name_ids(
        &self,
        folder: i64,
        masks: &[regex::Regex],
        limit: usize,
        deadline: Instant,
    ) -> Result<(Vec<i64>, bool), String> {
        self.folder(folder)?;
        let mut hits = Vec::new();
        for (examined, item) in self.index.items.values().enumerate() {
            if examined >= 100_000 || Instant::now() >= deadline || hits.len() >= limit {
                return Ok((hits, true));
            }
            if item.id != folder
                && item.id != 1
                && (masks.is_empty() || masks.iter().any(|mask| mask.is_match(&item.name)))
                && self.search_item_under(folder, item.id)
            {
                hits.push(item.id);
            }
        }
        Ok((hits, false))
    }

    fn search_item_under(&self, folder: i64, id: i64) -> bool {
        if id == folder || id == 1 {
            return false;
        }
        let Ok(item) = self.item(id) else {
            return false;
        };
        let mut parent = item.parent;
        for _ in 0..65 {
            if parent == folder {
                return true;
            }
            if parent == 1 {
                return false;
            }
            let Ok(item) = self.item(parent) else {
                return false;
            };
            if !item.folder || item.parent == parent {
                return false;
            }
            parent = item.parent;
        }
        false
    }

    /// Recheck the ID and original subtree before navigating to a hit.
    pub fn search_name_location(&self, folder: i64, id: i64) -> Result<(PathBuf, String), String> {
        if !self.search_item_under(folder, id) {
            return Err("Encrypted search item is no longer in this folder".into());
        }
        let item = self.item(id)?;
        Ok((self.relative_folder_path(item.parent)?, item.name.clone()))
    }
    pub fn find_child(&self, parent: i64, name: &str) -> Result<Option<VaultItem>, String> {
        self.folder(parent)?;
        self.child(parent, name).map(Item::public).transpose()
    }
    /// Windows file attributes and timestamps stored INSIDE the authenticated
    /// encrypted index. Zero times, zero attributes or INVALID_FILE_ATTRIBUTES
    /// (u32::MAX, emitted by WinFsp for timestamp-only operations) mean
    /// "leave attributes unchanged".
    /// The directory bit is immutable; filesystem metadata cannot turn a
    /// directory into a regular file or bypass authenticated access.
    pub fn set_basic_info(
        &mut self,
        id: i64,
        attrs: u32,
        created: u64,
        accessed: u64,
        written: u64,
        changed: u64,
    ) -> Result<(), String> {
        let entry = self.item(id)?;
        let old = entry.public()?;
        // WinFsp sends INVALID_FILE_ATTRIBUTES (0xffffffff) when it only
        // changes timestamps (e.g. CopyFileW). Never mask this sentinel into
        // READONLY | HIDDEN | SYSTEM | ARCHIVE: the resulting copy would be
        // impossible to delete with ordinary Windows/NDR file operations.
        let allowed = 0x1 | 0x2 | 0x4 | 0x20 | 0x80;
        let attrs = if attrs == u32::MAX || attrs & allowed == 0 {
            old.attributes
        } else {
            // Keep user-settable bits only; separate driver reparse/EFS
            // operations stay unsupported and cannot be introduced here.
            let mut safe = attrs & allowed;
            if safe & !0x80 != 0 {
                safe &= !0x80;
            }
            if entry.folder && safe == 0x80 {
                safe = 0;
            }
            safe | if entry.folder { 0x10 } else { 0 }
        };
        if attrs == old.attributes
            && (created == 0 || created == old.creation_time)
            && (accessed == 0 || accessed == old.last_access_time)
            && (written == 0 || written == old.last_write_time)
            && (changed == 0 || changed == old.change_time)
        {
            return Ok(());
        }
        self.transaction(|this| {
            let e = this
                .index
                .items
                .get_mut(&id)
                .ok_or("Encrypted item missing")?;
            e.attributes = attrs;
            if created != 0 {
                e.creation_time = created;
            }
            if accessed != 0 {
                e.last_access_time = accessed;
            }
            if written != 0 {
                e.last_write_time = written;
            }
            if changed != 0 {
                e.change_time = changed;
            }
            Ok(())
        })
    }

    pub fn parent(&self, id: i64) -> Result<i64, String> {
        let item = self.item(id)?;
        if !item.folder {
            return Err("Encrypted item is not a folder".into());
        }
        Ok(item.parent)
    }
    pub fn relative_folder_path(&self, mut folder: i64) -> Result<PathBuf, String> {
        let mut parts = Vec::new();
        while folder != 1 {
            if parts.len() > 64 {
                return Err("Encrypted folder depth exceeded".into());
            }
            let item = self.item(folder)?;
            if !item.folder {
                return Err("Encrypted path is not a folder".into());
            }
            parts.push(item.name.clone());
            folder = item.parent;
        }
        let mut path = PathBuf::new();
        for part in parts.into_iter().rev() {
            path.push(part);
        }
        Ok(path)
    }
    pub fn resolve_folder(&mut self, path: &str) -> Result<i64, String> {
        let mut id = 1;
        for part in path.trim_matches('/').split('/') {
            if part.is_empty() {
                continue;
            }
            valid_name(part)?;
            id = self
                .child(id, part)
                .filter(|i| i.folder)
                .ok_or_else(|| format!("Encrypted destination folder not found: {part}"))?
                .id;
        }
        Ok(id)
    }
    fn child_ids(&self) -> HashMap<i64, Vec<i64>> {
        let mut children = HashMap::<i64, Vec<i64>>::new();
        for entry in self.index.items.values() {
            children.entry(entry.parent).or_default().push(entry.id);
        }
        children
    }
    fn clone_tree(
        &mut self,
        source_id: i64,
        to: i64,
        name: &str,
        depth: usize,
        children: &HashMap<i64, Vec<i64>>,
        root_prechecked: bool,
    ) -> Result<usize, String> {
        if depth > 64 {
            return Err("Encrypted folder depth exceeded".into());
        }
        // Copy metadata and block references without cloning decrypted names.
        let source = self.item(source_id)?;
        let (folder, size, blocks, attributes, created, accessed, written, changed) = (
            source.folder,
            source.size,
            source.blocks.clone(),
            source.attributes,
            source.creation_time,
            source.last_access_time,
            source.last_write_time,
            source.change_time,
        );
        let id = if depth == 0 && !root_prechecked {
            self.new_item(to, name, folder)?
        } else {
            self.insert_unique_item(to, name, folder)?
        };
        {
            let item = self.index.items.get_mut(&id).unwrap();
            item.attributes = attributes;
            item.creation_time = created;
            item.last_access_time = accessed;
            item.last_write_time = written;
            item.change_time = changed;
            item.size = size;
            item.blocks = blocks;
        }
        if !folder {
            return Ok(1);
        }
        let mut count = 1;
        for &child in children.get(&source_id).into_iter().flatten() {
            let name = Zeroizing::new(self.item(child)?.name.clone());
            count += self.clone_tree(child, id, &name, depth + 1, children, root_prechecked)?;
        }
        Ok(count)
    }
    fn other_tree(
        &mut self,
        source: &Vault,
        source_id: i64,
        to: i64,
        name: &str,
        depth: usize,
        reader: &mut RecordReader<'_>,
        children: &HashMap<i64, Vec<&Item>>,
    ) -> Result<usize, String> {
        if depth > 64 {
            return Err("Encrypted folder depth exceeded".into());
        }
        let entry = source.item(source_id)?;
        let id = if depth == 0 {
            self.new_item(to, name, entry.folder)?
        } else {
            self.insert_unique_item(to, name, entry.folder)?
        };
        {
            let copy = self.index.items.get_mut(&id).unwrap();
            copy.attributes = entry.attributes;
            copy.creation_time = entry.creation_time;
            copy.last_access_time = entry.last_access_time;
            copy.last_write_time = entry.last_write_time;
            copy.change_time = entry.change_time;
        }
        if !entry.folder {
            let mut copied = Vec::with_capacity(entry.blocks.len());
            for block in &entry.blocks {
                let plain = reader.read(block, KIND_DATA)?;
                copied.push(self.append_data(plain)?);
            }
            let target = self.index.items.get_mut(&id).unwrap();
            target.size = entry.size;
            target.blocks = copied;
            return Ok(1);
        }
        let mut count = 1;
        for child in children.get(&source_id).into_iter().flatten() {
            count += self.other_tree(
                source,
                child.id,
                id,
                &child.name,
                depth + 1,
                reader,
                children,
            )?;
        }
        Ok(count)
    }
    pub fn transfer_items(
        &mut self,
        from: i64,
        names: &[String],
        to: i64,
        moving: bool,
    ) -> Result<usize, String> {
        self.transfer_items_using::<true>(from, names, to, moving)
    }
    fn transfer_items_using<const BATCH: bool>(
        &mut self,
        from: i64,
        names: &[String],
        to: i64,
        moving: bool,
    ) -> Result<usize, String> {
        if names.is_empty() {
            return Ok(0);
        }
        self.folder(from)?;
        self.folder(to)?;
        let ids: Vec<_> = if BATCH {
            self.index
                .select_children(from, names, |name| {
                    format!("Encrypted source item is missing: {name}")
                })?
                .into_iter()
                .map(|item| item.id)
                .collect()
        } else {
            names
                .iter()
                .map(|name| {
                    self.child(from, name)
                        .map(|i| i.id)
                        .ok_or_else(|| format!("Encrypted source item is missing: {name}"))
                })
                .collect::<Result<_, _>>()?
        };
        if ids.iter().collect::<HashSet<_>>().len() != ids.len() {
            return Err("Duplicate encrypted selection".into());
        }
        self.transaction(|this| {
            // All selected IDs are distinct and the authenticated index
            // enforces unique folded names within a parent. Hence none of
            // these roots can become another selected root's collision.
            // Keep this lookup and subsequent writes in the same exclusive
            // metadata transaction; no long-lived decrypted-name index.
            let mut occupied = Vec::new();
            if BATCH && !(moving && from == to) {
                this.index.visit_children(to, names, |_, item| {
                    occupied.push(item.is_some());
                    Ok(())
                })?;
            }
            let children = if !moving
                && ids
                    .iter()
                    .any(|id| this.index.items.get(id).is_some_and(|i| i.folder))
            {
                this.child_ids()
            } else {
                HashMap::new()
            };
            let mut count = 0;
            for (ordinal, (id, name)) in ids.iter().zip(names).enumerate() {
                if moving && from == to {
                    continue;
                }
                let exists = if BATCH {
                    occupied[ordinal]
                } else {
                    this.child(to, name).is_some()
                };
                if exists {
                    return Err(format!("Destination already exists: {name}"));
                }
                if this.item(*id)?.folder && this.is_within(to, *id)? {
                    return Err("Cannot move a folder inside itself".into());
                }
                if moving {
                    let item = this.index.items.get_mut(id).unwrap();
                    item.parent = to;
                    count += 1;
                } else {
                    count += this.clone_tree(*id, to, name, 0, &children, BATCH)?;
                }
            }
            Ok(count)
        })
    }
    pub fn transfer_one(
        &mut self,
        from: i64,
        name: &str,
        to: i64,
        target_name: &str,
        moving: bool,
        replace: bool,
    ) -> Result<usize, String> {
        valid_name(target_name)?;
        self.folder(from)?;
        self.folder(to)?;
        let id = self
            .child(from, name)
            .ok_or("Encrypted source item is missing")?
            .id;
        if self.item(id)?.folder && self.is_within(to, id)? {
            return Err("Cannot transfer a folder into its descendants".into());
        }
        if from == to && names_equal(name, target_name) {
            if moving {
                return Ok(0);
            } else {
                return Err("Copying an item over itself is not permitted".into());
            }
        }
        self.transaction(|this| {
            this.replace(to, target_name, replace)?;
            if moving {
                let entry = this.index.items.get_mut(&id).ok_or("Source disappeared")?;
                entry.parent = to;
                entry.name = target_name.into();
                Ok(1)
            } else {
                let children = if this.item(id)?.folder {
                    this.child_ids()
                } else {
                    HashMap::new()
                };
                this.clone_tree(id, to, target_name, 0, &children, false)
            }
        })
    }
    pub fn copy_from_vault(
        &mut self,
        source: &mut Vault,
        from: i64,
        names: &[String],
        to: i64,
    ) -> Result<usize, String> {
        if names.is_empty() {
            return Ok(0);
        }
        if fs::canonicalize(&self.file).map_err(|e| e.to_string())?
            == fs::canonicalize(&source.file).map_err(|e| e.to_string())?
        {
            return Err("Use internal transfer for same container".into());
        }
        self.folder(to)?;
        source.folder(from)?;
        let selected = source
            .index
            .select_children(from, names, |_| "Encrypted source item is missing".into())?;
        let children = if selected.iter().any(|item| item.folder) {
            source.export_children()
        } else {
            HashMap::new()
        };
        let mut reader = RecordReader::new(&source.read_handle, &source.key)?;
        self.transaction(|this| {
            let mut count = 0;
            for (item, name) in selected.iter().zip(names) {
                count += this.other_tree(source, item.id, to, name, 0, &mut reader, &children)?;
            }
            Ok(count)
        })
    }
    pub fn copy_from_vault_item(
        &mut self,
        source: &mut Vault,
        from: i64,
        name: &str,
        to: i64,
        target_name: &str,
        replace: bool,
    ) -> Result<usize, String> {
        valid_name(target_name)?;
        self.folder(to)?;
        source.folder(from)?;
        if fs::canonicalize(&self.file).map_err(|e| e.to_string())?
            == fs::canonicalize(&source.file).map_err(|e| e.to_string())?
        {
            return Err("Use same-container transfer for same encrypted file".into());
        }
        let item = source
            .child(from, name)
            .ok_or("Encrypted source item is missing")?;
        let id = item.id;
        let children = if item.folder {
            source.export_children()
        } else {
            HashMap::new()
        };
        let mut reader = RecordReader::new(&source.read_handle, &source.key)?;
        self.transaction(|this| {
            this.replace(to, target_name, replace)?;
            this.other_tree(source, id, to, target_name, 0, &mut reader, &children)
        })
    }
    pub fn add_folder(&mut self, parent: i64, name: &str) -> Result<i64, String> {
        self.transaction(|this| this.new_item(parent, name, true))
    }
    pub fn add_mounted_entry(
        &mut self,
        parent: i64,
        name: &str,
        folder: bool,
        attributes: u32,
    ) -> Result<i64, String> {
        self.transaction(|this| {
            let id = this.new_item(parent, name, folder)?;
            let allowed = 0x1 | 0x2 | 0x4 | 0x20 | 0x80;
            let mut attr = attributes & allowed;
            if attr & !0x80 != 0 {
                attr &= !0x80;
            }
            if folder && attr == 0x80 {
                attr = 0;
            }
            this.index.items.get_mut(&id).unwrap().attributes =
                (if attr == 0 && !folder { 0x20 } else { attr }) | if folder { 0x10 } else { 0 };
            Ok(id)
        })
    }
    pub fn add_file(&mut self, parent: i64, name: &str, data: &[u8]) -> Result<i64, String> {
        if data.len() > MAX_FILE_SIZE {
            return Err("File exceeds in-memory editing safety limit".into());
        }
        self.transaction(|this| {
            let id = this.new_item(parent, name, false)?;
            let blocks = this.append_blocks(data)?;
            let item = this.index.items.get_mut(&id).unwrap();
            item.blocks = blocks;
            item.size = data.len() as u64;
            Ok(id)
        })
    }
    pub fn begin_stream_file(
        &mut self,
        parent: i64,
        name: &str,
        replace: bool,
    ) -> Result<i64, String> {
        if self.pending.is_some() {
            return Err("Another encrypted stream is open".into());
        }
        valid_name(name)?;
        self.folder(parent)?;
        let old = self.index.clone();
        let result = (|| {
            let previous = self.child(parent, name).cloned();
            self.replace(parent, name, replace)?;
            let id = self.new_item(parent, name, false)?;
            if let Some(original) = previous {
                let item = self.index.items.get_mut(&id).unwrap();
                item.attributes = original.attributes;
                item.creation_time = original.creation_time;
                item.last_access_time = original.last_access_time;
                item.last_write_time = original.last_write_time;
                item.change_time = original.change_time;
            }
            Ok(id)
        })();
        match result {
            Ok(id) => {
                self.pending = Some(old);
                Ok(id)
            }
            Err(error) => {
                self.index = old;
                Err(error)
            }
        }
    }
    pub fn stream_write_chunk(
        &mut self,
        id: i64,
        ordinal: i64,
        bytes: &[u8],
    ) -> Result<(), String> {
        if self.pending.is_none() {
            return Err("No encrypted stream open".into());
        }
        if ordinal < 0 || bytes.len() > STREAM_CHUNK_SIZE {
            return Err("Invalid encrypted chunk".into());
        }
        let entry = self.item(id)?;
        if entry.folder || entry.blocks.len() != ordinal as usize {
            return Err("Encrypted stream chunk order is invalid".into());
        }
        let block = self.append_data(bytes)?;
        self.push_stream_block(id, ordinal, block)
    }

    fn push_stream_block(&mut self, id: i64, ordinal: i64, block: Block) -> Result<(), String> {
        if self.pending.is_none() || ordinal < 0 {
            return Err("No encrypted stream open".into());
        }
        let item = self
            .index
            .items
            .get_mut(&id)
            .ok_or("Encrypted item not found")?;
        if item.folder || item.blocks.len() != ordinal as usize {
            return Err("Encrypted stream chunk order is invalid".into());
        }
        item.size = item
            .size
            .checked_add(block.size as u64)
            .ok_or("Encrypted file size overflow")?;
        item.blocks.push(block);
        Ok(())
    }

    /// Adopt a staged ciphertext block without encrypting and writing it
    /// twice. Authenticate it again before publishing the index.
    pub fn stream_use_staged_chunk(
        &mut self,
        id: i64,
        ordinal: i64,
        chunk: &StagedVaultChunk,
    ) -> Result<(), String> {
        let plain = self.read_staged_chunk(chunk)?;
        drop(plain);
        self.push_stream_block(id, ordinal, chunk.block.clone())
    }

    fn previous_stream_block(
        &self,
        original_id: i64,
        ordinal: i64,
    ) -> Result<Option<&Block>, String> {
        if ordinal < 0 {
            return Err("Invalid encrypted chunk ordinal".into());
        }
        let previous = self
            .pending
            .as_ref()
            .ok_or("No encrypted stream open")?
            .items
            .get(&original_id)
            .ok_or("Encrypted source item not found")?;
        if previous.folder {
            return Err("Encrypted item is a folder".into());
        }
        Ok(previous.blocks.get(ordinal as usize))
    }

    pub fn stream_read_previous_chunk(
        &self,
        original_id: i64,
        ordinal: i64,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
        self.previous_stream_block(original_id, ordinal)?
            .map(|block| get_record(&self.read_handle, &self.key, block, KIND_DATA))
            .transpose()
    }

    /// Immutable records are already bound to their physical offset by GCM.
    /// Preserve existing corruption checks, but do not append duplicate
    /// ciphertext for a completely unchanged page.
    pub fn stream_reuse_previous_chunk(
        &mut self,
        id: i64,
        ordinal: i64,
        original_id: i64,
        length: usize,
    ) -> Result<bool, String> {
        let Some(block) = self
            .previous_stream_block(original_id, ordinal)?
            .filter(|b| b.size as usize == length)
            .cloned()
        else {
            return Ok(false);
        };
        let plain = get_record(&self.read_handle, &self.key, &block, KIND_DATA)?;
        drop(plain);
        self.push_stream_block(id, ordinal, block)?;
        Ok(true)
    }

    pub fn stream_file_size(&self, id: i64) -> Result<u64, String> {
        let item = self.item(id)?;
        if item.folder {
            return Err("Encrypted item is a folder".into());
        }
        Ok(item.size)
    }
    pub fn stream_read_chunk(
        &self,
        id: i64,
        ordinal: i64,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
        if ordinal < 0 {
            return Err("Invalid encrypted chunk ordinal".into());
        }
        let item = self.item(id)?;
        if item.folder {
            return Err("Encrypted item is a folder".into());
        }
        item.blocks
            .get(ordinal as usize)
            .map(|block| get_record(&self.read_handle, &self.key, block, KIND_DATA))
            .transpose()
    }
    /// Read into operation-owned scratch; no unauthenticated bytes escape.
    /// The caller cannot retain the borrowed bytes while reading another page.
    pub fn stream_read_chunk_buffered<'a>(
        &self,
        id: i64,
        ordinal: i64,
        scratch: &'a mut VaultReadBuffer,
    ) -> Result<Option<&'a [u8]>, String> {
        // Clear previous plaintext on all invalid/EOF paths as well.
        let block = (|| {
            if ordinal < 0 {
                return Err("Invalid encrypted chunk ordinal".to_owned());
            }
            let item = self.item(id)?;
            if item.folder {
                return Err("Encrypted item is a folder".into());
            }
            Ok(item.blocks.get(ordinal as usize))
        })();
        let block = match block {
            Ok(Some(block)) => block,
            Ok(None) => {
                scratch.plain.zeroize();
                return Ok(None);
            }
            Err(error) => {
                scratch.plain.zeroize();
                return Err(error);
            }
        };
        let size = match self.read_handle.metadata() {
            Ok(m) => m.len(),
            Err(error) => {
                scratch.plain.zeroize();
                return Err(error.to_string());
            }
        };
        scratch
            .read(&self.read_handle, &self.key, size, block, KIND_DATA)
            .map(Some)
    }
    pub fn commit_stream_file(&mut self) -> Result<(), String> {
        let before = self.pending.take().ok_or("No encrypted stream open")?;
        self.write_buffer.clear();
        if let Err(error) = self.commit_index() {
            self.index = before;
            return Err(error);
        }
        Ok(())
    }
    pub fn rollback_stream_file(&mut self) -> Result<(), String> {
        self.index = self.pending.take().ok_or("No encrypted stream open")?;
        self.write_buffer.clear();
        self.touch();
        Ok(())
    }
    fn import_tree(
        &mut self,
        parent: i64,
        path: &Path,
        name: &str,
        depth: usize,
        buffer: &mut Zeroizing<Vec<u8>>,
    ) -> Result<usize, String> {
        if depth > 64 {
            return Err("Encrypted folder depth exceeded".into());
        }
        valid_name(name)?;
        let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        if is_reparse(&meta) {
            return Err("Cannot import symbolic links, junctions or reparse points".into());
        }
        if meta.is_dir() {
            let id = if depth == 0 {
                self.new_item(parent, name, true)?
            } else {
                self.insert_unique_item(parent, name, true)?
            };
            let mut count = 1;
            let mut siblings = HashSet::<VaultListKey<'static>>::new();
            for child in fs::read_dir(path).map_err(|e| e.to_string())? {
                let child = child.map_err(|e| e.to_string())?;
                let name = Zeroizing::new(child.file_name().to_string_lossy().into_owned());
                if !siblings.insert(VaultListKey::Owned(Zeroizing::new(name.to_lowercase()))) {
                    return Err(format!("Destination already exists: {}", name.as_str()));
                }
                count += self.import_tree(id, &child.path(), &name, depth + 1, buffer)?;
            }
            Ok(count)
        } else if meta.is_file() {
            let id = if depth == 0 {
                self.new_item(parent, name, false)?
            } else {
                self.insert_unique_item(parent, name, false)?
            };
            let mut source = File::open(path).map_err(|e| e.to_string())?;
            // Reuse one scratch buffer for the whole import. Small files no
            // longer allocate and wipe an entire 8 MiB page individually.
            let capacity = meta.len().clamp(1, STREAM_CHUNK_SIZE as u64) as usize;
            if buffer.len() < capacity {
                buffer.resize(capacity, 0);
            }
            loop {
                // Keep every nonfinal record page-sized for seek/read on WinFsp,
                // even if the OS returns a short read before EOF.
                let mut length = 0;
                while length < capacity {
                    match source.read(&mut buffer[length..capacity]) {
                        Ok(0) => break,
                        Ok(n) => length += n,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => return Err(error.to_string()),
                    }
                }
                if length == 0 {
                    break;
                }
                let result = self.append_data(&buffer[..length]);
                buffer[..length].zeroize();
                let block = result?;
                let item = self.index.items.get_mut(&id).unwrap();
                item.blocks.push(block);
                item.size += length as u64;
                if length < capacity {
                    break;
                }
            }
            if self.item(id)?.size != meta.len() {
                return Err("Source file changed during encrypted import".into());
            }
            Ok(1)
        } else {
            Err("Unsupported source file type".into())
        }
    }
    pub fn import_one(
        &mut self,
        to: i64,
        path: &Path,
        name: &str,
        replace: bool,
    ) -> Result<usize, String> {
        valid_name(name)?;
        self.folder(to)?;
        let own = fs::canonicalize(&self.file).map_err(|e| e.to_string())?;
        let source = fs::canonicalize(path).map_err(|e| e.to_string())?;
        if own.starts_with(&source) {
            return Err("Cannot import encrypted container or its parent folder".into());
        }
        self.transaction(|this| {
            this.replace(to, name, replace)?;
            this.import_tree(to, path, name, 0, &mut Zeroizing::new(Vec::new()))
        })
    }
    pub fn import_paths(&mut self, parent: i64, sources: &[PathBuf]) -> Result<usize, String> {
        if sources.is_empty() {
            return Ok(0);
        }
        self.folder(parent)?;
        let own = fs::canonicalize(&self.file).map_err(|e| e.to_string())?;
        for path in sources {
            let full = fs::canonicalize(path).map_err(|e| e.to_string())?;
            if own.starts_with(&full) {
                return Err("Cannot import encrypted container or parent".into());
            }
        }
        self.transaction(|this| {
            let mut count = 0;
            let mut buffer = Zeroizing::new(Vec::new());
            for path in sources {
                let name = path
                    .file_name()
                    .ok_or("Import source lacks filename")?
                    .to_string_lossy()
                    .into_owned();
                count += this.import_tree(parent, path, &name, 0, &mut buffer)?;
            }
            Ok(count)
        })
    }
    // Build an operation-scoped adjacency table only for folder exports.
    // Borrow authenticated entries, never duplicate decrypted names.
    fn export_children(&self) -> HashMap<i64, Vec<&Item>> {
        let mut children = HashMap::<i64, Vec<&Item>>::new();
        for item in self.index.items.values() {
            children.entry(item.parent).or_default().push(item);
        }
        children
    }
    fn export_tree(
        &self,
        id: i64,
        name: &str,
        target: &Path,
        created: &mut Vec<PathBuf>,
        depth: usize,
        reader: &mut RecordReader<'_>,
        children: &HashMap<i64, Vec<&Item>>,
    ) -> Result<usize, String> {
        if depth > 64 {
            return Err("Encrypted folder depth exceeded".into());
        }
        valid_name(name)?;
        if reserved(name) {
            return Err("Reserved Windows export name".into());
        }
        let item = self.item(id)?;
        let path = target.join(name);
        if fs::symlink_metadata(&path).is_ok() {
            return Err(format!("Export target already exists: {}", path.display()));
        }
        if item.folder {
            fs::create_dir(&path).map_err(|e| e.to_string())?;
            created.push(path.clone());
            let mut count = 1;
            for child in children.get(&id).into_iter().flatten() {
                count += self.export_tree(
                    child.id,
                    &child.name,
                    &path,
                    created,
                    depth + 1,
                    reader,
                    children,
                )?;
            }
            Ok(count)
        } else {
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|e| e.to_string())?;
            created.push(path);
            for block in &item.blocks {
                let data = reader.read(block, KIND_DATA)?;
                output.write_all(data).map_err(|e| e.to_string())?;
            }
            output.flush().map_err(|e| e.to_string())?;
            Ok(1)
        }
    }
    pub fn export_items(
        &mut self,
        parent: i64,
        names: &[String],
        destination: &Path,
    ) -> Result<usize, String> {
        self.folder(parent)?;
        ensure_real_dir(destination)?;
        let selected = self.index.select_children(parent, names, |_| {
            "Encrypted source item does not exist".into()
        })?;
        let children = if selected.iter().any(|item| item.folder) {
            self.export_children()
        } else {
            HashMap::new()
        };
        let mut reader = RecordReader::new(&self.read_handle, &self.key)?;
        let mut created = Vec::new();
        let result = (|| {
            let mut count = 0;
            for (item, name) in selected.iter().zip(names) {
                count += self.export_tree(
                    item.id,
                    name,
                    destination,
                    &mut created,
                    0,
                    &mut reader,
                    &children,
                )?;
            }
            Ok(count)
        })();
        if result.is_err() {
            cleanup(&created);
        }
        result
    }
    pub fn export_one(
        &mut self,
        from: i64,
        name: &str,
        destination: &Path,
        target_name: &str,
        replace: bool,
    ) -> Result<usize, String> {
        valid_name(target_name)?;
        if reserved(target_name) {
            return Err("Reserved Windows export name".into());
        }
        ensure_real_dir(destination)?;
        self.folder(from)?;
        let item = self
            .child(from, name)
            .ok_or("Encrypted source item does not exist")?;
        let id = item.id;
        let children = if item.folder {
            self.export_children()
        } else {
            HashMap::new()
        };
        let mut reader = RecordReader::new(&self.read_handle, &self.key)?;
        let final_path = destination.join(target_name);
        let mut backup = None;
        if let Ok(meta) = fs::symlink_metadata(&final_path) {
            if !replace {
                return Err("Export destination already exists".into());
            }
            if is_reparse(&meta) {
                return Err("Cannot replace symbolic link or junction".into());
            }
            let mut spare = final_path.clone();
            let mut salt = [0u8; 8];
            rand_bytes(&mut salt).map_err(|e| e.to_string())?;
            spare.set_extension(format!("ndr-recovery-{}", u64::from_le_bytes(salt)));
            if spare.exists() {
                return Err("Recovery filename collision".into());
            }
            fs::rename(&final_path, &spare).map_err(|e| e.to_string())?;
            backup = Some(spare);
        }
        let mut created = Vec::new();
        let result = self.export_tree(
            id,
            target_name,
            destination,
            &mut created,
            0,
            &mut reader,
            &children,
        );
        if result.is_err() {
            cleanup(&created);
            if let Some(spare) = &backup {
                fs::rename(spare, &final_path)
                    .map_err(|e| format!("Export failed and recovery restore failed: {e}"))?;
            }
        }
        if result.is_ok()
            && let Some(spare) = backup
        {
            if spare.is_dir() {
                fs::remove_dir_all(spare)
            } else {
                fs::remove_file(spare)
            }
            .map_err(|e| e.to_string())?;
        }
        result
    }
    pub fn read_file(&mut self, id: i64) -> Result<Vec<u8>, String> {
        let size = self.stream_file_size(id)?;
        if size > MAX_FILE_SIZE as u64 {
            return Err("File too large for in-memory editing; export to edit".into());
        }
        let mut result = Zeroizing::new(Vec::with_capacity(size as usize));
        let mut reader = RecordReader::new(&self.read_handle, &self.key)?;
        for block in &self.item(id)?.blocks {
            let plain = reader.read(block, KIND_DATA)?;
            result.extend_from_slice(plain);
        }
        Ok(std::mem::take(&mut *result))
    }
    pub fn update_file(&mut self, id: i64, data: &[u8]) -> Result<(), String> {
        if data.len() > MAX_FILE_SIZE {
            return Err("File exceeds in-memory editing safety limit".into());
        }
        if self.item(id)?.folder {
            return Err("Encrypted item is a folder".into());
        }
        self.transaction(|this| {
            let blocks = this.append_blocks(data)?;
            let item = this.index.items.get_mut(&id).unwrap();
            item.size = data.len() as u64;
            item.blocks = blocks;
            Ok(())
        })
    }
    pub fn rename(&mut self, id: i64, name: &str) -> Result<(), String> {
        if id == 1 {
            return Err("Root folder cannot be renamed".into());
        }
        valid_name(name)?;
        let parent = self.item(id)?.parent;
        if self.child(parent, name).is_some_and(|item| item.id != id) {
            return Err("Destination name already exists".into());
        }
        self.transaction(|this| {
            this.index.items.get_mut(&id).unwrap().name = name.into();
            Ok(())
        })
    }
    pub fn remove(&mut self, id: i64) -> Result<(), String> {
        self.remove_many(&[id])
    }
    pub fn remove_many(&mut self, ids: &[i64]) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        if ids.iter().copied().collect::<HashSet<_>>().len() != ids.len() {
            return Err("Duplicate delete selection".into());
        }
        self.transaction(|this| this.erase(ids))
    }
    /// Crash-safe, encrypted-only compaction. The fast delete path is unchanged;
    /// this explicit maintenance operation removes unreachable old ciphertext
    /// and historical metadata snapshots from the CURRENT .ndr file. It does
    /// not promise physical SSD erasure, nor delete external file backups.
    /// Never claim to remove old data while another NTFS hardlink still
    /// references the old container inode. Also reject EFS protected files:
    /// replacing those with a new inode could silently remove OS encryption.
    fn check_compaction_file_safety(&self) -> Result<(), String> {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_ENCRYPTED, FILE_ATTRIBUTE_REPARSE_POINT,
                GetFileInformationByHandle,
            };
            let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
            if unsafe { GetFileInformationByHandle(self.handle.as_raw_handle(), &mut info) } == 0 {
                return Err(format!(
                    "Cannot inspect encrypted container file identity: {}",
                    std::io::Error::last_os_error()
                ));
            }
            if info.nNumberOfLinks > 1 {
                return Err("Cannot compact hard-linked encrypted container: another link retains old deleted data".into());
            }
            if info.dwFileAttributes & FILE_ATTRIBUTE_ENCRYPTED != 0 {
                return Err("Cannot compact Windows EFS-encrypted container without preserving EFS attributes".into());
            }
            if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err("Cannot compact reparse-point encrypted container".into());
            }
        }
        Ok(())
    }
    pub fn compact(self) -> Result<Self, String> {
        self.compact_impl(|_| Ok(()))
    }
    fn compact_impl(
        self,
        before_replace: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<Self, String> {
        self.compact_impl_using::<false>(before_replace)
    }
    fn compact_impl_using<const PREVERIFY: bool>(
        mut self,
        before_replace: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<Self, String> {
        if self.pending.is_some() {
            return Err("Finish or cancel encrypted transfers before secure compaction".into());
        }
        // A stopped WinFsp writer may have committed after the pane's last
        // refresh. Reauthenticate its latest index before choosing live blocks.
        self.reload_after_mount()?;
        // Validate the logical index before creating any stage. The
        // re-encryption loop authenticates every distinct live source
        // record before using its plaintext; no record is copied blindly.
        // A second full source read before that loop is redundant.
        // Keep complete verification of the rebuilt container before
        // replacement, and the original file untouched on any error.
        if PREVERIFY {
            self.verify_integrity()?;
        } else {
            self.index.check()?;
        }
        self.check_compaction_file_safety()?;
        let original = self.file.clone();
        let name_guard = protect_backing_name(&self.handle, &original)?;
        let parent = original
            .parent()
            .ok_or("Encrypted container has no parent folder")?;
        let mut random = [0u8; 16];
        rand_bytes(&mut random).map_err(|e| e.to_string())?;
        let suffix = random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let stage = parent.join(format!(".ndr-compaction-{suffix}.tmp"));
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        // Keep the verified temp file open and deny any other writer until
        // after the atomic rename. Windows requires FILE_SHARE_DELETE for
        // replacing an open file, but not FILE_SHARE_WRITE.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0x1 | 0x4);
        }
        let mut temp = options.open(&stage).map_err(|e| e.to_string())?;
        // Exclusive creation must succeed before cleanup owns this name.
        let _clean = TemporaryEncryptedFile(stage.clone());
        let mut header = [0u8; HEADER_SIZE as usize];
        read_exact_at(&self.read_handle, &mut header, 0)?;
        // Preserve the password-derived key and salt. All new AES-GCM nonces
        // are fresh, independently generated. No plaintext disk staging.
        header[32..].fill(0);
        temp.write_all(&header).map_err(|e| e.to_string())?;
        let stage_read = independent_reader(&temp, &stage)?;
        let mut rebuilt = Self {
            handle: temp,
            read_handle: stage_read,
            file: stage.clone(),
            key: Zeroizing::new(*self.key),
            index: self.index.clone(),
            generation: 0,
            pending: None,
            opened: self.opened,
            last_used: self.last_used,
            gate: None,
            writer_io: Default::default(),
            verified_header: None,
            write_buffer: RecordWriteBuffer::default(),
        };
        // Several internal copies can share the same authenticated ciphertext
        // block. Keep that relationship while re-encrypting each LIVE block once.
        let mut mapping = HashMap::<(u64, u32), Block>::new();
        let mut reader = RecordReader::new(&self.read_handle, &self.key)?;
        for item in rebuilt.index.items.values_mut() {
            if item.folder {
                continue;
            }
            for block in &mut item.blocks {
                let key = (block.offset, block.size);
                let new = if let Some(existing) = mapping.get(&key) {
                    existing.clone()
                } else {
                    let plain = reader.read(block, KIND_DATA)?;
                    let new = rebuilt.write_buffer.put(
                        &mut rebuilt.handle,
                        &rebuilt.key,
                        KIND_DATA,
                        plain,
                    )?;
                    mapping.insert(key, new.clone());
                    new
                };
                *block = new;
            }
        }
        rebuilt.write_buffer.clear();
        rebuilt.commit_index()?;
        rebuilt.verify_integrity()?;
        preserve_original_acl(&original, &stage)?;
        before_replace(&stage)?;
        // The OS semaphore remains owned throughout the brief handle swap.
        let gate = self
            .gate
            .take()
            .ok_or("Encrypted folder session lock is missing")?;
        let key = Zeroizing::new(*self.key);
        // Refuse a removed/replaced name before releasing the guard.
        if self.backing_removed() {
            return Err("Encrypted container file identity changed".into());
        }
        drop(self);
        drop(name_guard);
        atomic_replace_encrypted(&stage, &original)?;
        drop(rebuilt);
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        let mut handle = exclusive(&mut options)
            .open(&original)
            .map_err(|e| e.to_string())?;
        let mut header = [0u8; HEADER_SIZE as usize];
        handle.read_exact(&mut header).map_err(|e| e.to_string())?;
        Self::from_open(handle, original, key, gate, header)
    }
    pub fn verify_integrity(&self) -> Result<(), String> {
        self.index.check()?;
        let mut reader = RecordReader::new(&self.read_handle, &self.key)?;
        // A clone references the same immutable authenticated record.
        // Authenticate an exact (offset, size) once per verification,
        // never across calls or across containers. Bound the optional
        // set; after saturation, new records still get verified normally.
        const MAX_VERIFIED_RECORDS: usize = 65_536;
        let mut verified = HashSet::new();
        for item in self.index.items.values() {
            if item.folder {
                continue;
            }
            let mut sum = 0u64;
            for block in &item.blocks {
                let identity = (block.offset, block.size);
                if !verified.contains(&identity) {
                    reader.read(block, KIND_DATA)?;
                    if verified.len() < MAX_VERIFIED_RECORDS {
                        verified.insert(identity);
                    }
                }
                sum = sum
                    .checked_add(block.size as u64)
                    .ok_or("Encrypted size overflow")?;
            }
            if sum != item.size {
                return Err("Encrypted file length mismatch".into());
            }
        }
        Ok(())
    }
}
/// Atomic same-directory file replacement on Windows. The new encrypted file
/// is fully authenticated and synced before this call. Keep the old container
/// untouched if replacement fails; the temporary file is cleaned by RAII.
// MoveFileEx preserves only the temp file ACL by default. Copy the original
// container DACL onto the fully encrypted staging file before atomic rename,
// or abort: maintenance must never silently widen filesystem access rights.
fn preserve_original_acl(original: &Path, stage: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Security::{
            DACL_SECURITY_INFORMATION, GetFileSecurityW, GetSecurityDescriptorControl,
            SE_DACL_AUTO_INHERIT_REQ, SE_DACL_AUTO_INHERITED, SetFileSecurityW,
            SetSecurityDescriptorControl,
        };
        let source: Vec<u16> = original.as_os_str().encode_wide().chain(Some(0)).collect();
        let target: Vec<u16> = stage.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut required = 0u32;
        unsafe {
            GetFileSecurityW(
                source.as_ptr(),
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                0,
                &mut required,
            );
        }
        if required == 0 || required > 1024 * 1024 {
            return Err("Unable to read original encrypted folder security permissions".into());
        }
        let mut descriptor = vec![0u8; required as usize];
        if unsafe {
            GetFileSecurityW(
                source.as_ptr(),
                DACL_SECURITY_INFORMATION,
                descriptor.as_mut_ptr().cast(),
                required,
                &mut required,
            )
        } == 0
        {
            return Err(format!(
                "Unable to read encrypted container ACL: {}",
                std::io::Error::last_os_error()
            ));
        }
        // Windows retains the auto-inheritance state only if the old
        // auto-inherited DACL is also marked with the set-only INHERIT_REQ
        // control flag while applying it to the replacement file.
        let mut control = 0u16;
        let mut revision = 0u32;
        if unsafe {
            GetSecurityDescriptorControl(
                descriptor.as_mut_ptr().cast(),
                &mut control,
                &mut revision,
            )
        } == 0
        {
            return Err("Cannot inspect original container DACL inheritance".into());
        }
        if control & SE_DACL_AUTO_INHERITED != 0
            && unsafe {
                SetSecurityDescriptorControl(
                    descriptor.as_mut_ptr().cast(),
                    SE_DACL_AUTO_INHERIT_REQ,
                    SE_DACL_AUTO_INHERIT_REQ,
                )
            } == 0
        {
            return Err(format!(
                "Cannot preserve original DACL inheritance flags: {}",
                std::io::Error::last_os_error()
            ));
        }
        if unsafe {
            SetFileSecurityW(
                target.as_ptr(),
                DACL_SECURITY_INFORMATION,
                descriptor.as_mut_ptr().cast(),
            )
        } == 0
        {
            return Err(format!(
                "Unable to preserve encrypted container ACL: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (original, stage);
        Ok(())
    }
}
fn atomic_replace_encrypted(source: &Path, destination: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        let src: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst: Vec<u16> = destination
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        if unsafe {
            MoveFileExW(
                src.as_ptr(),
                dst.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(format!(
                "Cannot atomically replace encrypted container: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::rename(source, destination).map_err(|e| e.to_string())
    }
}
fn cleanup(paths: &[PathBuf]) {
    for path in paths.iter().rev() {
        if path.is_dir() {
            let _ = fs::remove_dir(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
}
fn is_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}
fn ensure_real_dir(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_dir() || is_reparse(&meta) {
        return Err("Destination must be a real directory".into());
    }
    Ok(())
}
impl Drop for Vault {
    fn drop(&mut self) {
        for item in self.index.items.values_mut() {
            item.name.zeroize();
        }
        if let Some(old) = self.pending.as_mut() {
            for item in old.items.values_mut() {
                item.name.zeroize();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "ndr-v2-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }
    #[test]
    fn bounded_batch_selection_matches_linear_and_first_missing() {
        let mut index = Index::empty();
        let names = [
            "Alpha",
            "\u{0130}",
            "\u{039f}\u{03a3}",
            "k",
            "\u{d55c}\u{ae00}",
            "file.txt",
        ];
        for (i, name) in names.iter().enumerate() {
            let id = i as i64 + 2;
            let mut item = index.items[&1].clone();
            item.id = id;
            item.parent = 1;
            item.name = (*name).into();
            item.folder = false;
            index.items.insert(id, item);
        }
        for id in 20..300 {
            let mut item = index.items[&2].clone();
            item.id = id;
            item.parent = 9;
            index.items.insert(id, item);
        }
        // A different directory must not be consulted, even when it
        // contains the same name with a smaller id.
        let mut item = index.items[&2].clone();
        item.id = 0;
        item.parent = 9;
        index.items.insert(0, item);
        let requested: Vec<String> = [
            "ALPHA",
            "i\u{0307}",
            "\u{03bf}\u{03c2}",
            "\u{212a}",
            "\u{d55c}\u{ae00}",
            "FILE.TXT",
        ]
        .iter()
        .cycle()
        .take(8215)
        .map(|name| (*name).into())
        .collect();
        for count in [0, 1, 15, 16, 8192, 8215] {
            let keys = &requested[..count];
            let actual = index.select_children(1, keys, |s| s.to_owned()).unwrap();
            assert!(
                actual
                    .iter()
                    .map(|i| i.id)
                    .eq(keys.iter().map(|s| index.child(1, s).unwrap().id))
            );
        }
        let mut requested = requested;
        requested[13] = "missing-first".into();
        requested[8199] = "missing-later".into();
        assert_eq!(
            index
                .select_children(1, &requested, |s| s.to_owned())
                .unwrap_err(),
            "missing-first"
        );
        requested[13] = "Alpha".into();
        assert_eq!(
            index
                .select_children(1, &requested, |s| s.to_owned())
                .unwrap_err(),
            "missing-later"
        );
    }

    #[test]
    #[ignore = "explicit encrypted container multi-selection lookup A/B"]
    fn batch_selection_real_vault_ab_benchmark() {
        let root = fixture("batch-selection-ab");
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let container = root.join("data.ndr");
        let mut vault = Vault::create(&container, "owned QA password".into()).unwrap();
        let names: Vec<_> = (0..12000)
            .map(|i| {
                if i % 11 == 0 {
                    format!("\u{d55c}\u{ae00}-{i:05}.txt")
                } else {
                    format!("File-{i:05}.txt")
                }
            })
            .collect();
        vault
            .transaction(|v| {
                for name in &names {
                    v.insert_unique_item(1, name, false)?;
                }
                // A selected entry has authenticated nonempty data. The
                // remaining entries model a directory-heavy index.
                let id = v.child(1, names.last().unwrap()).unwrap().id;
                let payload = b"owned batch payload";
                let block = v.append_data(payload)?;
                let item = v.index.items.get_mut(&id).unwrap();
                item.size = payload.len() as u64;
                item.blocks.push(block);
                Ok(())
            })
            .unwrap();
        drop(vault);
        let mut vault = Vault::unlock(&container, "owned QA password".into()).unwrap();
        let requested: Vec<_> = names
            .iter()
            .rev()
            .step_by(7)
            .map(|s| s.to_lowercase())
            .take(1000)
            .collect();
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..7 {
            let mut output = [Vec::new(), Vec::new()];
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let t = Instant::now();
                output[mode] = if mode == 0 {
                    requested
                        .iter()
                        .map(|s| vault.child(1, s).unwrap().id)
                        .collect::<Vec<_>>()
                } else {
                    vault
                        .index
                        .select_children(1, &requested, |s| s.to_owned())
                        .unwrap()
                        .into_iter()
                        .map(|i| i.id)
                        .collect::<Vec<_>>()
                };
                let ms = t.elapsed().as_secs_f64() * 1000.;
                times[mode].push(ms);
                println!(
                    "VAULT_SELECTION_AB round={round} mode={mode} items={} selected={} ms={ms:.3}",
                    names.len(),
                    requested.len()
                );
            }
            assert_eq!(output[0], output[1]);
        }
        for t in &mut times {
            t.sort_by(f64::total_cmp);
        }
        println!(
            "VAULT_SELECTION_MEDIAN items={} selected={} old_ms={:.3} new_ms={:.3}",
            names.len(),
            requested.len(),
            times[0][3],
            times[1][3]
        );
        let target = vault.add_folder(1, "target-folder").unwrap();
        for moving in [false, true] {
            let mut times = [Vec::new(), Vec::new()];
            for round in 0..5 {
                for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let t = Instant::now();
                    let count = if mode == 0 {
                        vault.transfer_items_using::<false>(1, &requested, target, moving)
                    } else {
                        vault.transfer_items(1, &requested, target, moving)
                    }
                    .unwrap();
                    let ms = t.elapsed().as_secs_f64() * 1000.;
                    assert_eq!(count, requested.len());
                    let copied = vault
                        .index
                        .select_children(target, &requested, |s| s.to_owned())
                        .unwrap();
                    let ids: Vec<_> = copied.iter().map(|i| i.id).collect();
                    assert_eq!(vault.read_file(ids[0]).unwrap(), b"owned batch payload");
                    if moving {
                        assert_eq!(
                            vault.transfer_items(target, &requested, 1, true).unwrap(),
                            requested.len()
                        );
                    } else {
                        vault.remove_many(&ids).unwrap();
                    }
                    assert!(vault.directory_is_empty(target).unwrap());
                    times[mode].push(ms);
                    println!(
                        "VAULT_TRANSFER_AB moving={moving} round={round} mode={mode} selected={} ms={ms:.3}",
                        requested.len()
                    );
                }
            }
            for t in &mut times {
                t.sort_by(f64::total_cmp);
            }
            println!(
                "VAULT_TRANSFER_MEDIAN moving={moving} selected={} old_ms={:.3} new_ms={:.3}",
                requested.len(),
                times[0][2],
                times[1][2]
            );
        }
        assert_eq!(
            vault.transfer_items(1, &requested, target, true).unwrap(),
            requested.len()
        );
        drop(vault);
        let mut vault = Vault::unlock(&container, "owned QA password".into()).unwrap();
        assert_eq!(vault.list(target).unwrap().len(), requested.len());
        for name in &requested {
            assert!(vault.child(1, name).is_none());
            assert!(vault.child(target, name).is_some());
        }
        vault.verify_integrity().unwrap();
        drop(vault);
    }

    #[test]
    fn batch_transfer_keeps_transaction_rollback_and_casefolded_conflict_order() {
        let root = fixture("batch-transfer-rollback");
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let path = root.join("owned.ndr");
        let mut v = Vault::create(&path, "owned QA password".into()).unwrap();
        let dest = v.add_folder(1, "destination").unwrap();
        let names: Vec<_> = (0..270).map(|i| format!("item-{i:04}.bin")).collect();
        v.transaction(|v| {
            for name in &names {
                v.insert_unique_item(1, name, false)?;
            }
            v.insert_unique_item(dest, "ITEM-0019.BIN", false)?;
            Ok(())
        })
        .unwrap();
        let selection = &names[..32];
        for moving in [false, true] {
            let generation = v.generation;
            let old = serde_json::to_vec(&v.index).unwrap();
            let legacy = v
                .transfer_items_using::<false>(1, selection, dest, moving)
                .unwrap_err();
            let current = v.transfer_items(1, selection, dest, moving).unwrap_err();
            assert_eq!(legacy, current);
            assert_eq!(current, "Destination already exists: item-0019.bin");
            assert_eq!(generation, v.generation);
            assert_eq!(serde_json::to_vec(&v.index).unwrap(), old);
        }
        let mut duplicate = selection.to_vec();
        duplicate[31] = "ITEM-0000.BIN".into();
        assert_eq!(
            v.transfer_items(1, &duplicate, dest, false).unwrap_err(),
            "Duplicate encrypted selection"
        );
        let export = root.join("export");
        fs::create_dir(&export).unwrap();
        assert_eq!(v.export_items(1, selection, &export).unwrap(), 32);
        assert_eq!(fs::read_dir(&export).unwrap().count(), 32);
        drop(v);
        let mut v = Vault::unlock(&path, "owned QA password".into()).unwrap();
        assert_eq!(v.list(dest).unwrap().len(), 1);
        assert_eq!(v.list(1).unwrap().len(), 271);
        v.verify_integrity().unwrap();
    }

    #[test]
    fn batch661_vault_list_keys_preserve_unicode_order_and_ties() {
        let names = [
            "plain.txt",
            "PLAIN.TXT",
            "\u{d55c}\u{ae00}.txt",
            "\u{130}",
            "\u{39f}\u{3a3}",
            "\u{df}",
            "Stra\u{df}e",
            "\u{212a}",
            "k",
            "",
            "a-2.bin",
            "a-10.bin",
        ];
        for name in names {
            let key = VaultListKey::new(name);
            assert_eq!(key.as_str(), name.to_lowercase());
        }
        let mut old: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(id, s)| (id, Zeroizing::new(s.to_lowercase())))
            .collect();
        let mut new: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(id, s)| (id, VaultListKey::new(s)))
            .collect();
        old.sort_unstable_by(|a, b| a.1.as_str().cmp(b.1.as_str()).then_with(|| a.0.cmp(&b.0)));
        new.sort_unstable_by(|a, b| a.1.as_str().cmp(b.1.as_str()).then_with(|| a.0.cmp(&b.0)));
        assert!(old.iter().map(|v| v.0).eq(new.iter().map(|v| v.0)));
        assert!(matches!(
            VaultListKey::new("file-1.txt"),
            VaultListKey::Borrowed(_)
        ));
        assert!(matches!(
            VaultListKey::new("FILE-1.txt"),
            VaultListKey::Owned(_)
        ));
    }

    #[test]
    #[ignore = "explicit vault name-key sort measurement"]
    fn batch661_vault_list_keys_benchmark() {
        let names: Vec<_> = (0..50_000)
            .rev()
            .map(|i| match i % 10 {
                0 => format!("FILE-{i:05}.TXT"),
                1 => format!("\u{d55c}\u{ae00}-{i:05}.txt"),
                _ => format!("file-{i:05}.txt"),
            })
            .collect();
        for _ in 0..3 {
            let t = Instant::now();
            let mut old: Vec<_> = names
                .iter()
                .enumerate()
                .map(|(id, s)| (id, Zeroizing::new(s.to_lowercase())))
                .collect();
            old.sort_unstable_by(|a, b| a.1.as_str().cmp(b.1.as_str()).then_with(|| a.0.cmp(&b.0)));
            let before = t.elapsed();
            let t = Instant::now();
            let mut new: Vec<_> = names
                .iter()
                .enumerate()
                .map(|(id, s)| (id, VaultListKey::new(s)))
                .collect();
            new.sort_unstable_by(|a, b| a.1.as_str().cmp(b.1.as_str()).then_with(|| a.0.cmp(&b.0)));
            let after = t.elapsed();
            assert!(old.iter().map(|v| v.0).eq(new.iter().map(|v| v.0)));
            let owned = new
                .iter()
                .filter(|v| matches!(&v.1, VaultListKey::Owned(_)))
                .count();
            println!(
                "B661 n={} old_us={} new_us={} old_owned={} new_owned={owned}",
                names.len(),
                before.as_micros(),
                after.as_micros(),
                names.len()
            );
        }
    }

    #[test]
    fn write_buffer_preserves_gcm_wire_format_and_releases_on_stream_end() {
        let root = fixture("buffered-write");
        let mut vault = Vault::create(&root.join("data.ndr"), "test password".into()).unwrap();
        let id = vault.begin_stream_file(1, "file.bin", false).unwrap();
        let page = vec![0x5a; STREAM_CHUNK_SIZE];
        vault.stream_write_chunk(id, 0, &page).unwrap();
        let ptr = vault.write_buffer.bytes.as_ptr();
        vault.stream_write_chunk(id, 1, &page).unwrap();
        assert_eq!(ptr, vault.write_buffer.bytes.as_ptr());
        vault.stream_write_chunk(id, 2, b"tail").unwrap();
        assert_eq!(ptr, vault.write_buffer.bytes.as_ptr());
        let blocks = vault.item(id).unwrap().blocks.clone();
        for (i, block) in blocks.iter().enumerate() {
            let mut raw = vec![0; RECORD_HEADER + block.size as usize];
            read_exact_at(&vault.read_handle, &mut raw, block.offset).unwrap();
            let mut aad = [0u8; 13];
            aad[..5].copy_from_slice(&raw[..5]);
            aad[5..].copy_from_slice(&block.offset.to_le_bytes());
            let plain = if i < 2 { page.as_slice() } else { b"tail" };
            let mut tag = [0; 16];
            let reference = openssl::symm::encrypt_aead(
                Cipher::aes_256_gcm(),
                &vault.key[..],
                Some(&raw[5..17]),
                &aad,
                plain,
                &mut tag,
            )
            .unwrap();
            assert_eq!(&raw[17..RECORD_HEADER], &tag);
            assert_eq!(&raw[RECORD_HEADER..], reference);
        }
        vault.commit_stream_file().unwrap();
        assert_eq!(vault.write_buffer.bytes.capacity(), 0);
        vault.verify_integrity().unwrap();
        let id = vault.begin_stream_file(1, "cancel.bin", false).unwrap();
        vault.stream_write_chunk(id, 0, &page).unwrap();
        vault.rollback_stream_file().unwrap();
        assert_eq!(vault.write_buffer.bytes.capacity(), 0);
        assert!(vault.child(1, "cancel.bin").is_none());
        let staged = vault.stage_chunk(&page).unwrap();
        assert_eq!(staged.len(), page.len());
        assert_eq!(vault.write_buffer.bytes.capacity(), 0);
        vault.add_file(1, "ordinary.bin", &page).unwrap();
        assert_eq!(vault.write_buffer.bytes.capacity(), 0);
        drop(vault);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "owned 128 MiB import, shared-block verify, compact, reopen and export integrity"]
    fn large_vault_shared_block_compaction_contract() {
        let root = fixture("large-contract");
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let path = root.join("large.ndr");
        let source = root.join("source.bin");
        let dest = root.join("out");
        fs::create_dir(&dest).unwrap();
        let mut file = File::create(&source).unwrap();
        let mut page: Vec<u8> = (0..1024 * 1024u32)
            .map(|i| ((i.wrapping_mul(29) ^ (i >> 10)) % 251) as u8)
            .collect();
        for i in 0..128u32 {
            page[..4].copy_from_slice(&i.to_le_bytes());
            file.write_all(&page).unwrap();
        }
        drop(file);
        fn digest(path: &Path) -> Vec<u8> {
            let mut f = File::open(path).unwrap();
            let mut hash = openssl::hash::Hasher::new(MessageDigest::sha256()).unwrap();
            let mut page = vec![0; 1024 * 1024];
            loop {
                let n = f.read(&mut page).unwrap();
                if n == 0 {
                    break;
                }
                hash.update(&page[..n]).unwrap();
            }
            hash.finish().unwrap().to_vec()
        }
        let expected = digest(&source);
        let mut vault = Vault::create(&path, "large fixture password".into()).unwrap();
        let start = Instant::now();
        assert_eq!(vault.import_one(1, &source, "keep.bin", false).unwrap(), 1);
        let import_ms = start.elapsed().as_secs_f64() * 1000.;
        assert_eq!(vault.write_buffer.bytes.capacity(), 0);
        vault
            .transfer_one(1, "keep.bin", 1, "clone.bin", false, false)
            .unwrap();
        let keep = vault.child(1, "keep.bin").unwrap().id;
        let copy = vault.child(1, "clone.bin").unwrap().id;
        assert_eq!(
            vault
                .item(keep)
                .unwrap()
                .blocks
                .iter()
                .map(|b| (b.offset, b.size))
                .collect::<Vec<_>>(),
            vault
                .item(copy)
                .unwrap()
                .blocks
                .iter()
                .map(|b| (b.offset, b.size))
                .collect::<Vec<_>>()
        );
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..3 {
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = Instant::now();
                if mode == 0 {
                    vault.index.check().unwrap();
                    let mut reader = RecordReader::new(&vault.read_handle, &vault.key).unwrap();
                    for item in vault.index.items.values() {
                        let mut sum = 0u64;
                        for block in &item.blocks {
                            reader.read(block, KIND_DATA).unwrap();
                            sum += block.size as u64;
                        }
                        assert_eq!(sum, item.size);
                    }
                } else {
                    vault.verify_integrity().unwrap();
                }
                let ms = start.elapsed().as_secs_f64() * 1000.;
                times[mode].push(ms);
                println!(
                    "VAULT_SHARED_VERIFY round={round} mode={mode} logical_mib=256 physical_mib=128 ms={ms:.3}"
                );
            }
        }
        for group in &mut times {
            group.sort_by(f64::total_cmp);
        }
        // An unpublished data record must be reclaimed; both live
        // references must continue sharing exactly the same blocks.
        vault.stage_chunk(&vec![0x19; STREAM_CHUNK_SIZE]).unwrap();
        let before = fs::metadata(&path).unwrap().len();
        let start = Instant::now();
        vault = vault.compact().unwrap();
        let compact_ms = start.elapsed().as_secs_f64() * 1000.;
        let after = fs::metadata(&path).unwrap().len();
        assert!(before - after >= STREAM_CHUNK_SIZE as u64);
        assert_eq!(
            vault
                .item(keep)
                .unwrap()
                .blocks
                .iter()
                .map(|b| (b.offset, b.size))
                .collect::<Vec<_>>(),
            vault
                .item(copy)
                .unwrap()
                .blocks
                .iter()
                .map(|b| (b.offset, b.size))
                .collect::<Vec<_>>()
        );
        assert_eq!(vault.write_buffer.bytes.capacity(), 0);
        drop(vault);
        let mut vault = Vault::unlock(&path, "large fixture password".into()).unwrap();
        let start = Instant::now();
        vault
            .export_one(1, "keep.bin", &dest, "keep.bin", false)
            .unwrap();
        let export_ms = start.elapsed().as_secs_f64() * 1000.;
        vault
            .export_one(1, "clone.bin", &dest, "clone.bin", false)
            .unwrap();
        assert_eq!(digest(&dest.join("keep.bin")), expected);
        assert_eq!(digest(&dest.join("clone.bin")), expected);
        assert_eq!(digest(&source), expected);
        vault.verify_integrity().unwrap();
        // Even a shared record must reject tampering on every new call.
        let offset = vault.item(keep).unwrap().blocks[0].offset + 17;
        vault.handle.seek(SeekFrom::Start(offset)).unwrap();
        let mut byte = [0u8; 1];
        vault.handle.read_exact(&mut byte).unwrap();
        byte[0] ^= 1;
        vault.handle.seek(SeekFrom::Start(offset)).unwrap();
        vault.handle.write_all(&byte).unwrap();
        vault.handle.sync_all().unwrap();
        assert!(vault.verify_integrity().is_err());
        drop(vault);
        println!(
            "VAULT_LARGE_CONTRACT bytes=134217728 import_ms={import_ms:.3} export_ms={export_ms:.3} compact_ms={compact_ms:.3} reclaimed={} sha256=match tamper=rejected verify_old_ms={:.3} verify_new_ms={:.3}",
            before - after,
            times[0][1],
            times[1][1]
        );
    }

    #[test]
    #[ignore = "owned file 128 MiB write A/B; compares old per-record encryption allocation with reusable ciphertext storage"]
    fn buffered_vault_write_real_ab_benchmark() {
        let root = fixture("buffered-write-bench");
        let page = vec![0x71; STREAM_CHUNK_SIZE];
        let key = [0x59; 32];
        fn reference(file: &mut File, key: &[u8; 32], page: &[u8], offset: u64) {
            let mut nonce = [0; 12];
            rand_bytes(&mut nonce).unwrap();
            let mut aad = [0; 13];
            aad[0] = KIND_DATA;
            aad[1..5].copy_from_slice(&(page.len() as u32).to_le_bytes());
            aad[5..].copy_from_slice(&offset.to_le_bytes());
            let mut tag = [0; 16];
            let cipher = openssl::symm::encrypt_aead(
                Cipher::aes_256_gcm(),
                key,
                Some(&nonce),
                &aad,
                page,
                &mut tag,
            )
            .unwrap();
            let mut header = [0; RECORD_HEADER];
            header[..5].copy_from_slice(&aad[..5]);
            header[5..17].copy_from_slice(&nonce);
            header[17..].copy_from_slice(&tag);
            file.write_all(&header).unwrap();
            file.write_all(&cipher).unwrap();
        }
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..3 {
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let path = root.join(format!("round-{round}-{mode}.ndr"));
                let mut file = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&path)
                    .unwrap();
                file.write_all(&[0; HEADER_SIZE as usize]).unwrap();
                let mut scratch = RecordWriteBuffer::default();
                let start = Instant::now();
                let mut blocks = Vec::new();
                let mut offset = HEADER_SIZE;
                for _ in 0..16 {
                    if mode == 0 {
                        reference(&mut file, &key, &page, offset);
                    } else {
                        scratch
                            .put_at(&mut file, &key, KIND_DATA, &page, offset)
                            .unwrap();
                    }
                    blocks.push(Block {
                        offset,
                        size: page.len() as u32,
                    });
                    offset += record_size(page.len()).unwrap();
                }
                file.sync_all().unwrap();
                let ms = start.elapsed().as_secs_f64() * 1000.;
                assert_eq!(file.metadata().unwrap().len(), offset);
                drop(file);
                let read = File::open(&path).unwrap();
                let mut scratch_read = VaultReadBuffer::default();
                for block in &blocks {
                    assert_eq!(
                        scratch_read
                            .read(&read, &key, offset, block, KIND_DATA)
                            .unwrap(),
                        page
                    );
                }
                drop(read);
                fs::remove_file(path).unwrap();
                times[mode].push(ms);
                println!(
                    "VAULT_WRITE_AB round={round} mode={mode} bytes=134217728 ms={ms:.3} authenticated=all"
                );
            }
        }
        for group in &mut times {
            group.sort_by(f64::total_cmp);
        }
        println!(
            "VAULT_WRITE_MEDIAN old_ms={:.3} buffered_ms={:.3}",
            times[0][1], times[1][1]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn buffered_stream_read_reuses_allocations_and_wipes_on_failure() {
        let root = fixture("buffered-stream");
        let path = root.join("stream.ndr");
        let mut vault = Vault::create(&path, "buffered test password".into()).unwrap();
        let page = vec![0xa7; STREAM_CHUNK_SIZE];
        let id = vault.begin_stream_file(1, "data.bin", false).unwrap();
        vault.stream_write_chunk(id, 0, &page).unwrap();
        vault.stream_write_chunk(id, 1, &page).unwrap();
        vault.stream_write_chunk(id, 2, b"last page").unwrap();
        vault.commit_stream_file().unwrap();
        let mut scratch = VaultReadBuffer::default();
        assert_eq!(
            vault
                .stream_read_chunk_buffered(id, 0, &mut scratch)
                .unwrap()
                .unwrap(),
            &page[..]
        );
        let ptr = scratch.plain.as_ptr();
        let cipher_ptr = scratch.record.as_ptr();
        scratch.wipe_plaintext();
        assert!(scratch.plain.iter().all(|&b| b == 0));
        assert_eq!(
            vault
                .stream_read_chunk_buffered(id, 1, &mut scratch)
                .unwrap()
                .unwrap(),
            &page[..]
        );
        assert_eq!(scratch.plain.as_ptr(), ptr);
        assert_eq!(scratch.record.as_ptr(), cipher_ptr);
        assert_eq!(
            vault
                .stream_read_chunk_buffered(id, 2, &mut scratch)
                .unwrap()
                .unwrap(),
            b"last page"
        );
        assert_eq!(scratch.plain.as_ptr(), ptr);
        assert!(
            vault
                .stream_read_chunk_buffered(id, 3, &mut scratch)
                .unwrap()
                .is_none()
        );
        assert!(scratch.plain.is_empty());
        assert_eq!(
            vault
                .stream_read_chunk_buffered(id, 0, &mut scratch)
                .unwrap()
                .unwrap(),
            &page[..]
        );
        let tag = vault.item(id).unwrap().blocks[1].offset + 17;
        vault.handle.seek(SeekFrom::Start(tag)).unwrap();
        let mut byte = [0u8; 1];
        vault.handle.read_exact(&mut byte).unwrap();
        byte[0] ^= 1;
        vault.handle.seek(SeekFrom::Start(tag)).unwrap();
        vault.handle.write_all(&byte).unwrap();
        vault.handle.sync_all().unwrap();
        assert!(
            vault
                .stream_read_chunk_buffered(id, 1, &mut scratch)
                .is_err()
        );
        assert!(
            scratch.plain.is_empty(),
            "authentication failure must erase plaintext"
        );
        assert!(vault.verify_integrity().is_err());
        drop(vault);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "explicit sequential read throughput comparison"]
    fn batch540_buffered_vault_read_benchmark() {
        let root = fixture("buffered-bench");
        let mut vault =
            Vault::create(&root.join("bench.ndr"), "benchmark password".into()).unwrap();
        let page = vec![0x71; STREAM_CHUNK_SIZE];
        let id = vault.begin_stream_file(1, "file.bin", false).unwrap();
        for i in 0..8 {
            vault.stream_write_chunk(id, i, &page).unwrap();
        }
        vault.commit_stream_file().unwrap();
        let mut old = Vec::new();
        let mut new = Vec::new();
        for round in 0..5 {
            for buffered in [round % 2 == 0, round % 2 != 0] {
                let started = Instant::now();
                let mut scratch = VaultReadBuffer::default();
                for i in 0..8 {
                    if buffered {
                        let data = vault
                            .stream_read_chunk_buffered(id, i, &mut scratch)
                            .unwrap()
                            .unwrap();
                        assert_eq!(data.len(), STREAM_CHUNK_SIZE);
                        std::hint::black_box(data[0]);
                        scratch.wipe_plaintext();
                    } else {
                        let data = vault.stream_read_chunk(id, i).unwrap().unwrap();
                        assert_eq!(data.len(), STREAM_CHUNK_SIZE);
                        std::hint::black_box(data[0]);
                    }
                }
                if buffered {
                    new.push(started.elapsed().as_secs_f64() * 1000.0)
                } else {
                    old.push(started.elapsed().as_secs_f64() * 1000.0)
                }
            }
        }
        old.sort_by(f64::total_cmp);
        new.sort_by(f64::total_cmp);
        eprintln!(
            "BATCH540_VAULT 64MiB unbuffered_ms={:.3} buffered_ms={:.3}",
            old[2], new[2]
        );
        drop(vault);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn batched_vault_records_round_trip_and_authenticate_every_chunk() {
        let root = fixture("batch-records");
        let path = root.join("batch.ndr");
        let mut vault = Vault::create(&path, "batch password".into()).unwrap();
        let data: Vec<u8> = (0..STREAM_CHUNK_SIZE * 2 + 17)
            .map(|i| (i % 251) as u8)
            .collect();
        let id = vault.add_file(1, "batch.bin", &data).unwrap();
        let blocks = &vault.item(id).unwrap().blocks;
        assert_eq!(blocks.len(), 3);
        for pair in blocks.windows(2) {
            assert_eq!(
                pair[0].offset + record_size(pair[0].size as usize).unwrap(),
                pair[1].offset
            );
        }
        assert_eq!(vault.read_file(id).unwrap(), data);
        vault.verify_integrity().unwrap();
        vault.update_file(id, &data[1..]).unwrap();
        assert_eq!(vault.read_file(id).unwrap(), data[1..]);
        vault.verify_integrity().unwrap();
        drop(vault);
        let mut vault = Vault::unlock(&path, "batch password".into()).unwrap();
        assert_eq!(vault.read_file(id).unwrap(), data[1..]);
        let offset = vault.item(id).unwrap().blocks[1].offset + RECORD_HEADER as u64;
        vault.handle.seek(SeekFrom::Start(offset)).unwrap();
        let mut byte = [0u8; 1];
        vault.handle.read_exact(&mut byte).unwrap();
        byte[0] ^= 0x80;
        vault.handle.seek(SeekFrom::Start(offset)).unwrap();
        vault.handle.write_all(&byte).unwrap();
        vault.handle.sync_all().unwrap();
        assert!(vault.read_file(id).is_err());
        assert!(vault.verify_integrity().is_err());
        drop(vault);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn six_character_password_is_allowed_but_five_is_rejected() {
        let root = fixture("password-minimum");
        let path = root.join("minimum.ndr");
        assert!(
            Vault::create(&path, "12345".into())
                .err()
                .unwrap()
                .contains("at least 6")
        );
        assert!(
            !path.exists(),
            "rejected password must not create a container"
        );
        let mut vault = Vault::create(&path, "123456".into()).unwrap();
        let id = vault
            .add_file(1, "secret.txt", b"encrypted payload")
            .unwrap();
        vault.verify_integrity().unwrap();
        drop(vault);
        assert!(Vault::unlock(&path, "12345".into()).is_err());
        let mut unlocked = Vault::unlock(&path, "123456".into()).unwrap();
        assert_eq!(unlocked.read_file(id).unwrap(), b"encrypted payload");
        drop(unlocked);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn winfsp_invalid_attributes_sentinel_keeps_normal_copy_deletable() {
        let root = fixture("winfsp-attribute-sentinel");
        let path = root.join("attributes.ndr");
        let mut vault = Vault::create(&path, "attribute sentinel password 2026".into()).unwrap();
        let file = vault.add_file(1, "copy.txt", b"sample").unwrap();
        let folder = vault.add_folder(1, "directory").unwrap();
        let now = current_filetime();
        vault
            .set_basic_info(file, u32::MAX, 0, 0, now, now)
            .unwrap();
        vault
            .set_basic_info(folder, u32::MAX, 0, 0, now, now)
            .unwrap();
        assert_eq!(
            vault.entry_info(file).unwrap().attributes,
            0x20,
            "timestamp-only copy must not turn a normal file into readonly/system/hidden"
        );
        assert_eq!(vault.entry_info(folder).unwrap().attributes, 0x10);
        vault.set_basic_info(file, 0x23, 0, 0, 0, 0).unwrap();
        assert_eq!(vault.entry_info(file).unwrap().attributes, 0x23);
        vault
            .set_basic_info(file, u32::MAX, 0, 0, now + 100, now + 100)
            .unwrap();
        assert_eq!(
            vault.entry_info(file).unwrap().attributes,
            0x23,
            "timestamp-only write must preserve explicitly selected attributes"
        );
        vault.set_basic_info(file, 0x20, 0, 0, 0, 0).unwrap();
        assert_eq!(vault.entry_info(file).unwrap().attributes, 0x20);
        drop(vault);
        let reopened = Vault::unlock(&path, "attribute sentinel password 2026".into()).unwrap();
        assert_eq!(reopened.entry_info(file).unwrap().attributes, 0x20);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn authenticated_index_reads_older_items_without_metadata_fields() {
        let record: Item = serde_json::from_str(
            r#"{"id":2,"parent":1,"name":"original.txt","folder":false,"size":0,"blocks":[]}"#,
        )
        .unwrap();
        assert_eq!(record.attributes, 0);
        let item = record.public().unwrap();
        assert_eq!(item.attributes, 0x20);
        assert_eq!(item.last_write_time, 0);
        let folder: Item = serde_json::from_str(
            r#"{"id":3,"parent":1,"name":"folder","folder":true,"size":0,"blocks":[]}"#,
        )
        .unwrap();
        assert_eq!(folder.public().unwrap().attributes, 0x10);
    }

    #[test]
    fn authenticated_mount_reader_does_not_move_shared_writer_file_cursor() {
        // Reproduced on Windows: seek_read(3) on a File::try_clone() advances
        // the original synchronous writer cursor to offset 9. A second
        // *independently opened* read-only HANDLE must not do so.
        let root = fixture("independent-mount-reader");
        let path = root.join("cursor.ndr");
        let mut writer = Vault::create(&path, "cursor test password 2026".into()).unwrap();
        let file_id = writer
            .add_file(1, "original.bin", b"authenticated contents")
            .unwrap();
        let mut mount = writer.fork_for_mount().unwrap();
        writer.handle.seek(SeekFrom::Start(19)).unwrap();
        let before = writer.handle.stream_position().unwrap();
        let mut header = [0u8; 16];
        read_exact_at(&mount.read_handle, &mut header, 0).unwrap();
        assert_eq!(
            writer.handle.stream_position().unwrap(),
            before,
            "a read from a WinFsp fork must not move the encrypted writer cursor"
        );
        assert_eq!(&header[..8], MAGIC);
        assert_eq!(mount.read_file(file_id).unwrap(), b"authenticated contents");
        writer
            .add_file(1, "a-second-file.bin", b"second authenticated record")
            .unwrap();
        mount.reload_after_mount().unwrap();
        let second = mount.find_child(1, "a-second-file.bin").unwrap().unwrap();
        assert_eq!(
            mount.read_file(second.id).unwrap(),
            b"second authenticated record"
        );
        writer.verify_integrity().unwrap();
        drop(mount);
        drop(writer);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn create_unlock_and_password_rejection() {
        let root = fixture("auth");
        let path = root.join("auth.ndr");
        let mut v = Vault::create(&path, "correct secret".into()).unwrap();
        let sub = v.add_folder(1, "문서").unwrap();
        let file = v
            .add_file(sub, "hidden-name.txt", b"known secret payload")
            .unwrap();
        assert_eq!(v.read_file(file).unwrap(), b"known secret payload");
        v.verify_integrity().unwrap();
        drop(v);
        assert!(Vault::unlock(&path, "wrong password".into()).is_err());
        let content = fs::read(&path).unwrap();
        assert!(!content.windows(11).any(|part| part == b"hidden-name"));
        assert!(
            !content
                .windows(b"known secret payload".len())
                .any(|part| part == b"known secret payload")
        );
        let mut reopened = Vault::unlock(&path, "correct secret".into()).unwrap();
        assert_eq!(reopened.resolve_folder("문서").unwrap(), sub);
        assert_eq!(reopened.read_file(file).unwrap(), b"known secret payload");
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn copy_move_rename_delete_and_reopen() {
        let root = fixture("ops");
        let path = root.join("data.ndr");
        let mut v = Vault::create(&path, "correct secret".into()).unwrap();
        let a = v.add_folder(1, "A").unwrap();
        let b = v.add_folder(1, "B").unwrap();
        let id = v.add_file(a, "story.txt", b"data").unwrap();
        let bytes = fs::metadata(&path).unwrap().len();
        assert_eq!(
            v.transfer_one(a, "story.txt", b, "copy.txt", false, false)
                .unwrap(),
            1
        );
        assert!(
            fs::metadata(&path).unwrap().len() - bytes < 30_000,
            "copy should share ciphertext, not recopy it"
        );
        let copy = v.find_child(b, "copy.txt").unwrap().unwrap();
        assert_eq!(v.read_file(copy.id).unwrap(), b"data");
        v.rename(copy.id, "Renamed.txt").unwrap();
        v.remove(id).unwrap();
        let moved = v.find_child(b, "renamed.txt").unwrap().unwrap();
        v.update_file(moved.id, b"edited").unwrap();
        assert!(v.list(a).unwrap().is_empty());
        drop(v);
        let mut v = Vault::unlock(&path, "correct secret".into()).unwrap();
        assert_eq!(v.read_file(moved.id).unwrap(), b"edited");
        v.remove_many(&[b]).unwrap();
        assert_eq!(v.list(1).unwrap().len(), 1);
        drop(v);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[ignore = "explicit repeated encrypted commit and compaction soak"]
    fn batch89_repeated_authenticated_commits_and_reopen() {
        repeated_authenticated_commits(32);
    }

    #[test]
    #[ignore = "explicit longer owned encrypted-container soak"]
    fn batch98_longer_authenticated_commits_and_reopen() {
        repeated_authenticated_commits(128);
    }

    fn repeated_authenticated_commits(rounds: u8) {
        let root = fixture("authenticated-soak");
        let path = root.join("data.ndr");
        let password = "correct secret";
        let mut vault = Vault::create(&path, password.into()).unwrap();
        let sentinel = vault.add_file(1, "sentinel.txt", b"must survive").unwrap();
        let a = vault.add_folder(1, "A").unwrap();
        let b = vault.add_folder(1, "B").unwrap();
        let mut data = vec![0u8; 1024 * 1024];
        for round in 0..rounds {
            data.fill(round);
            let id = vault.add_file(a, "payload.bin", &data).unwrap();
            vault
                .transfer_one(a, "payload.bin", b, "copy.bin", false, false)
                .unwrap();
            let copied = vault.find_child(b, "copy.bin").unwrap().unwrap().id;
            assert_eq!(vault.read_file(copied).unwrap(), data);
            vault.remove(id).unwrap();
            vault.rename(copied, "edited.bin").unwrap();
            data[0] = round.wrapping_add(1);
            vault.update_file(copied, &data).unwrap();
            if round % 8 == 7 {
                drop(vault);
                vault = Vault::unlock(&path, password.into()).unwrap();
            }
            assert_eq!(vault.read_file(copied).unwrap(), data);
            assert_eq!(vault.read_file(sentinel).unwrap(), b"must survive");
            vault.remove(copied).unwrap();
            assert!(vault.list(a).unwrap().is_empty() && vault.list(b).unwrap().is_empty());
        }
        vault = vault.compact().unwrap();
        assert_eq!(vault.read_file(sentinel).unwrap(), b"must survive");
        drop(vault);
        let mut vault = Vault::unlock(&path, password.into()).unwrap();
        assert_eq!(vault.read_file(sentinel).unwrap(), b"must survive");
        assert!(vault.list(a).unwrap().is_empty() && vault.list(b).unwrap().is_empty());
        drop(vault);
        eprintln!(
            "VAULT {rounds} rounds, {} reopens, final compaction and authentication: PASS",
            rounds / 8
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unicode_names_share_lookup_collision_and_rename_rules() {
        let root = fixture("unicode-names");
        let path = root.join("names.ndr");
        let mut vault = Vault::create(&path, "correct secret".into()).unwrap();
        let folder = vault.add_folder(1, "PROJETS").unwrap();
        let id = vault.add_file(folder, "Étude.txt", b"original").unwrap();
        assert_eq!(
            vault.find_child(folder, "étude.txt").unwrap().unwrap().id,
            id
        );
        assert_eq!(
            vault
                .add_file(folder, "étude.txt", b"duplicate")
                .unwrap_err(),
            "Destination already exists: étude.txt"
        );
        assert!(
            vault
                .transfer_one(folder, "étude.txt", folder, "Étude.txt", false, true)
                .is_err()
        );
        vault.rename(id, "étude.txt").unwrap();
        let kelvin = vault.add_file(folder, "K.txt", b"kelvin").unwrap();
        assert_eq!(
            vault.find_child(folder, "K.txt").unwrap().unwrap().id,
            kelvin
        );
        drop(vault);

        let mut vault = Vault::unlock(&path, "correct secret".into()).unwrap();
        assert_eq!(
            vault.find_child(folder, "Étude.txt").unwrap().unwrap().name,
            "étude.txt"
        );
        assert_eq!(vault.read_file(id).unwrap(), b"original");
        drop(vault);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recursive_delete_removes_all_descendants_and_preserves_siblings() {
        let root = fixture("recursive-delete");
        let path = root.join("data.ndr");
        let mut vault = Vault::create(&path, "correct secret".into()).unwrap();
        let outer = vault.add_folder(1, "outer").unwrap();
        let inner = vault.add_folder(outer, "inner").unwrap();
        let deep = vault.add_folder(inner, "deep").unwrap();
        let removed = vault.add_file(deep, "removed.txt", b"remove").unwrap();
        let kept = vault.add_file(1, "kept.txt", b"keep").unwrap();

        let error = vault
            .transfer_one(1, "outer", deep, "cycle", true, false)
            .unwrap_err();
        assert_eq!(vault.read_file(removed).unwrap(), b"remove");
        vault.remove_many(&[outer, inner]).unwrap();
        assert_eq!(error, "Cannot transfer a folder into its descendants");
        let replaced = vault.add_folder(1, "replaced").unwrap();
        let nested = vault.add_folder(replaced, "nested").unwrap();
        let replaced_file = vault.add_file(nested, "removed.txt", b"replace").unwrap();
        vault
            .transfer_one(1, "kept.txt", 1, "replaced", false, true)
            .unwrap();
        drop(vault);

        let mut vault = Vault::unlock(&path, "correct secret".into()).unwrap();
        assert!(vault.find_child(1, "outer").unwrap().is_none());
        assert!(vault.entry_info(removed).is_err());
        assert!(vault.entry_info(replaced_file).is_err());
        let replacement = vault.find_child(1, "replaced").unwrap().unwrap();
        assert_eq!(vault.read_file(replacement.id).unwrap(), b"keep");
        assert_eq!(vault.read_file(kept).unwrap(), b"keep");
        drop(vault);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn batch460_verified_header_cache_revalidates_tampering_and_peer_commits() {
        let root = std::env::temp_dir().join(format!(
            "ndr-header-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("test.ndr");
        let mut vault = Vault::create(&file, "header-cache-test-password".into()).unwrap();
        vault.reload_after_mount().unwrap();
        let (header, length) = vault.verified_header.unwrap();
        vault.reload_after_mount().unwrap();
        assert_eq!(vault.verified_header, Some((header, length)));
        // Corrupt a pointer MAC, without changing the file length.
        vault.handle.seek(SeekFrom::Start(127)).unwrap();
        vault.handle.write_all(&[header[127] ^ 1]).unwrap();
        vault.handle.sync_all().unwrap();
        assert!(vault.reload_after_mount().is_err());
        assert!(vault.verified_header.is_none());
        vault.handle.seek(SeekFrom::Start(127)).unwrap();
        vault.handle.write_all(&header[127..]).unwrap();
        vault.handle.sync_all().unwrap();
        vault.reload_after_mount().unwrap();
        let mut peer = vault.fork_for_mount().unwrap();
        let id = peer
            .add_file(1, "added.txt", b"authenticated peer edit")
            .unwrap();
        vault.reload_after_mount().unwrap();
        assert_eq!(vault.read_file(id).unwrap(), b"authenticated peer edit");
        assert_ne!(vault.verified_header.unwrap().0, header);
        drop(peer);
        drop(vault);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn batch381_staged_chunks_are_private_until_commit_and_bound_to_container() {
        let root = fixture("staged-pages");
        let path = root.join("main.ndr");
        let other = root.join("other.ndr");
        let mut vault = Vault::create(&path, "test staged data password".into()).unwrap();
        let mut peer = vault.fork_for_mount().unwrap();
        let different = Vault::create(&other, "test staged data password".into()).unwrap();
        let original = vault.add_file(1, "sample.bin", b"previous").unwrap();
        let staged = peer.stage_chunk(b"new content").unwrap();
        assert!(different.read_staged_chunk(&staged).is_err());
        assert_eq!(&*vault.read_staged_chunk(&staged).unwrap(), b"new content");
        peer.reload_after_mount().unwrap();
        assert_eq!(peer.read_file(original).unwrap(), b"previous");
        let id = peer.begin_stream_file(1, "sample.bin", true).unwrap();
        peer.stream_use_staged_chunk(id, 0, &staged).unwrap();
        peer.rollback_stream_file().unwrap();
        vault.reload_after_mount().unwrap();
        assert_eq!(vault.read_file(original).unwrap(), b"previous");
        let id = peer.begin_stream_file(1, "sample.bin", true).unwrap();
        peer.stream_use_staged_chunk(id, 0, &staged).unwrap();
        peer.commit_stream_file().unwrap();
        vault.reload_after_mount().unwrap();
        assert_eq!(vault.read_file(id).unwrap(), b"new content");
        drop((different, peer, vault));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn batch381_previous_block_reuse_authenticates_and_preserves_ciphertext() {
        let root = fixture("reuse-pages");
        let path = root.join("main.ndr");
        let mut vault = Vault::create(&path, "test unchanged data password".into()).unwrap();
        let data = vec![42u8; STREAM_CHUNK_SIZE];
        let old = vault.add_file(1, "sample.bin", &data).unwrap();
        let before = vault.item(old).unwrap().blocks[0].offset;
        let old_len = std::fs::metadata(&path).unwrap().len();
        let id = vault.begin_stream_file(1, "sample.bin", true).unwrap();
        assert!(
            vault
                .stream_reuse_previous_chunk(id, 0, old, data.len())
                .unwrap()
        );
        vault.commit_stream_file().unwrap();
        assert_eq!(vault.item(id).unwrap().blocks[0].offset, before);
        assert!(std::fs::metadata(&path).unwrap().len() - old_len < 65536);
        assert_eq!(vault.read_file(id).unwrap(), data);
        // Authentication still rejects a damaged unchanged block.
        vault
            .handle
            .seek(SeekFrom::Start(before + RECORD_HEADER as u64))
            .unwrap();
        let mut byte = [0u8; 1];
        vault.handle.read_exact(&mut byte).unwrap();
        byte[0] ^= 1;
        vault
            .handle
            .seek(SeekFrom::Start(before + RECORD_HEADER as u64))
            .unwrap();
        vault.handle.write_all(&byte).unwrap();
        let replaced = vault.begin_stream_file(1, "sample.bin", true).unwrap();
        assert!(
            vault
                .stream_reuse_previous_chunk(replaced, 0, id, data.len())
                .is_err()
        );
        vault.rollback_stream_file().unwrap();
        drop(vault);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn batch381_unpublished_append_and_peer_stream_share_writer_cursor() {
        let root = fixture("shared-writer-io");
        let path = root.join("main.ndr");
        let mut vault = Vault::create(&path, "test cursor lock password".into()).unwrap();
        let mut stage = vault.fork_for_mount().unwrap();
        let worker = std::thread::spawn(move || {
            let mut tokens = Vec::new();
            for i in 0..64u8 {
                tokens.push((i, stage.stage_chunk(&vec![i; 64 * 1024]).unwrap()));
            }
            for (i, token) in tokens {
                assert_eq!(
                    &*stage.read_staged_chunk(&token).unwrap(),
                    &vec![i; 64 * 1024]
                );
            }
        });
        // A separate pending stream may publish its own metadata while the
        // mounted writer appends data-only records.
        let id = vault.begin_stream_file(1, "peer.bin", false).unwrap();
        let page = vec![0x39u8; STREAM_CHUNK_SIZE];
        for i in 0..4 {
            vault.stream_write_chunk(id, i, &page).unwrap();
        }
        vault.commit_stream_file().unwrap();
        worker.join().unwrap();
        vault.verify_integrity().unwrap();
        drop(vault);
        let reopened = Vault::unlock(&path, "test cursor lock password".into()).unwrap();
        assert_eq!(
            reopened.stream_file_size(id).unwrap(),
            4 * STREAM_CHUNK_SIZE as u64
        );
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn streamed_24mib_rollback_and_export() {
        let root = fixture("stream");
        let path = root.join("stream.ndr");
        let mut v = Vault::create(&path, "correct secret".into()).unwrap();
        let id = v.begin_stream_file(1, "test.bin", false).unwrap();
        let data = vec![0x41; STREAM_CHUNK_SIZE];
        v.stream_write_chunk(id, 0, &data).unwrap();
        v.rollback_stream_file().unwrap();
        assert!(v.list(1).unwrap().is_empty());
        let id = v.begin_stream_file(1, "test.bin", false).unwrap();
        for i in 0..3 {
            v.stream_write_chunk(id, i, &data).unwrap();
        }
        v.commit_stream_file().unwrap();
        assert_eq!(
            v.stream_file_size(id).unwrap(),
            (3 * STREAM_CHUNK_SIZE) as u64
        );
        assert_eq!(&v.stream_read_chunk(id, 2).unwrap().unwrap()[..], &data[..]);
        assert!(v.stream_read_chunk(id, 3).unwrap().is_none());
        let out = root.join("out");
        fs::create_dir_all(&out).unwrap();
        v.export_items(1, &["test.bin".into()], &out).unwrap();
        assert_eq!(
            fs::metadata(out.join("test.bin")).unwrap().len(),
            (3 * STREAM_CHUNK_SIZE) as u64
        );
        drop(v);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn batch_import_preserves_page_boundaries_and_empty_files() {
        let root = fixture("batch-page");
        let large = root.join("large.bin");
        let small = root.join("small.bin");
        let empty = root.join("empty.bin");
        let mut payload = vec![0x4a; STREAM_CHUNK_SIZE];
        payload.extend_from_slice(b"last-page");
        fs::write(&large, &payload).unwrap();
        fs::write(&small, b"tiny").unwrap();
        fs::write(&empty, []).unwrap();
        let path = root.join("pages.ndr");
        let mut vault = Vault::create(&path, "batch import password".into()).unwrap();
        assert_eq!(vault.import_paths(1, &[large, small, empty]).unwrap(), 3);
        drop(vault);
        let mut vault = Vault::unlock(&path, "batch import password".into()).unwrap();
        let large = vault.find_child(1, "large.bin").unwrap().unwrap().id;
        assert_eq!(
            &vault.stream_read_chunk(large, 0).unwrap().unwrap()[..],
            &payload[..STREAM_CHUNK_SIZE]
        );
        assert_eq!(
            &vault.stream_read_chunk(large, 1).unwrap().unwrap()[..],
            b"last-page"
        );
        let small = vault.find_child(1, "small.bin").unwrap().unwrap().id;
        assert_eq!(vault.read_file(small).unwrap(), b"tiny");
        let empty = vault.find_child(1, "empty.bin").unwrap().unwrap().id;
        assert!(vault.read_file(empty).unwrap().is_empty());
        drop(vault);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_import_does_not_publish_partial_index() {
        let root = fixture("rollback");
        let path = root.join("files.ndr");
        let mut v = Vault::create(&path, "correct secret".into()).unwrap();
        assert!(
            v.import_one(1, &root.join("not-here.txt"), "missing.txt", false)
                .is_err()
        );
        assert!(v.list(1).unwrap().is_empty());
        drop(v);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn corruption_is_detected() {
        let root = fixture("corruption");
        let path = root.join("corrupt.ndr");
        let mut v = Vault::create(&path, "correct secret".into()).unwrap();
        let id = v.add_file(1, "a.txt", b"secret").unwrap();
        let offset = v.item(id).unwrap().blocks[0].offset + RECORD_HEADER as u64;
        drop(v);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        file.seek(SeekFrom::Start(offset)).unwrap();
        let mut byte = [0u8];
        file.read_exact(&mut byte).unwrap();
        byte[0] ^= 1;
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.write_all(&byte).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let v = Vault::unlock(&path, "correct secret".into()).unwrap();
        assert!(v.verify_integrity().is_err());
        assert!(v.stream_read_chunk(id, 0).is_err());
        drop(v);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn foreign_container_rejected_without_format_migration() {
        let root = fixture("legacy");
        let path = root.join("old.ndr");
        fs::write(&path, b"SQLCipher legacy test bytes").unwrap();
        assert!(
            Vault::unlock(&path, "correct secret".into())
                .err()
                .unwrap()
                .contains("NDR v3")
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn cross_container_copy_reencrypts_and_recursive_roundtrip() {
        let root = fixture("cross");
        let mut a = Vault::create(&root.join("a.ndr"), "alpha secret".into()).unwrap();
        let mut b = Vault::create(&root.join("b.ndr"), "bravo secret".into()).unwrap();
        let folder = a.add_folder(1, "Projects").unwrap();
        let payload = vec![0x71; 1024 * 1024 + 17];
        a.add_file(folder, "report.bin", &payload).unwrap();
        assert_eq!(
            b.copy_from_vault(&mut a, 1, &["Projects".into()], 1)
                .unwrap(),
            2
        );
        let dest = b.resolve_folder("Projects").unwrap();
        let id = b.find_child(dest, "report.bin").unwrap().unwrap().id;
        assert_eq!(b.read_file(id).unwrap(), payload);
        let out = root.join("export");
        fs::create_dir(&out).unwrap();
        b.export_items(1, &["Projects".into()], &out).unwrap();
        assert_eq!(fs::read(out.join("Projects/report.bin")).unwrap(), payload);
        b.verify_integrity().unwrap();
        drop(a);
        drop(b);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn indexed_bulk_folder_copy_import_preserves_content_and_rollback() {
        let root = fixture("indexed-copy");
        let input = root.join("input");
        let subdirs = 24;
        let files = 16;
        for d in 0..subdirs {
            let dir = input.join(format!("dir-{d:02}"));
            fs::create_dir_all(&dir).unwrap();
            for f in 0..files {
                fs::write(
                    dir.join(format!("FiLe-{f:02}.bin")),
                    [d as u8, f as u8, 0x55],
                )
                .unwrap();
            }
        }
        let expected = 1 + subdirs * (1 + files);
        let a_path = root.join("a.ndr");
        let b_path = root.join("b.ndr");
        let mut a = Vault::create(&a_path, "correct secret".into()).unwrap();
        let started = Instant::now();
        assert_eq!(a.import_one(1, &input, "Input", false).unwrap(), expected);
        let import_ms = started.elapsed().as_secs_f64() * 1000.0;
        let source = a.find_child(1, "input").unwrap().unwrap().id;
        let output = a.add_folder(1, "Target").unwrap();
        let started = Instant::now();
        assert_eq!(
            a.transfer_items(1, &["Input".into()], output, false)
                .unwrap(),
            expected
        );
        let clone_ms = started.elapsed().as_secs_f64() * 1000.0;
        let cloned = a.find_child(output, "Input").unwrap().unwrap().id;
        assert_ne!(source, cloned);
        assert_eq!(a.list(cloned).unwrap().len(), subdirs);
        let mut b = Vault::create(&b_path, "another secret".into()).unwrap();
        let started = Instant::now();
        assert_eq!(
            b.copy_from_vault(&mut a, 1, &["Input".into()], 1).unwrap(),
            expected
        );
        let cross_ms = started.elapsed().as_secs_f64() * 1000.0;
        let before = b.list(1).unwrap();
        assert!(
            b.copy_from_vault(&mut a, 1, &["Target".into(), "Input".into()], 1)
                .is_err()
        );
        assert_eq!(
            b.list(1).unwrap(),
            before,
            "later collision rolls back earlier folder"
        );
        assert!(
            a.transfer_one(1, "Input", source, "inside", false, false)
                .is_err()
        );
        a.verify_integrity().unwrap();
        b.verify_integrity().unwrap();
        drop(a);
        drop(b);
        let mut b = Vault::unlock(&b_path, "another secret".into()).unwrap();
        let export = root.join("export");
        fs::create_dir(&export).unwrap();
        assert_eq!(
            b.export_items(1, &["Input".into()], &export).unwrap(),
            expected
        );
        for d in 0..subdirs {
            for f in 0..files {
                let name = format!("dir-{d:02}/FiLe-{f:02}.bin");
                assert_eq!(
                    fs::read(export.join("Input").join(&name)).unwrap(),
                    fs::read(input.join(name)).unwrap()
                );
            }
        }
        println!(
            "VAULT_INDEXED_TREE {expected} nodes import={import_ms:.3}ms clone={clone_ms:.3}ms cross={cross_ms:.3}ms"
        );
        drop(b);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reserved_names_remain_in_vault_but_cannot_be_exported_to_windows() {
        let root = fixture("reserved-export");
        let mut vault = Vault::create(&root.join("data.ndr"), "correct secret".into()).unwrap();
        let out = root.join("export");
        fs::create_dir(&out).unwrap();
        for name in ["COM¹.txt", "LPT².tar.gz", "com³", "NUL .txt"] {
            let id = vault.add_file(1, name, b"encrypted payload").unwrap();
            assert_eq!(vault.read_file(id).unwrap(), b"encrypted payload");
            assert!(
                vault
                    .export_items(1, &[name.into()], &out)
                    .unwrap_err()
                    .contains("Reserved Windows export name")
            );
            assert!(
                vault
                    .export_one(1, name, &out, name, false)
                    .unwrap_err()
                    .contains("Reserved Windows export name")
            );
            assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
        }
        assert_eq!(
            vault
                .export_one(1, "COM¹.txt", &out, "safe.txt", false)
                .unwrap(),
            1
        );
        assert_eq!(
            fs::read(out.join("safe.txt")).unwrap(),
            b"encrypted payload"
        );
        vault.verify_integrity().unwrap();
        drop(vault);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn indexed_folder_export_preserves_nested_payloads_and_rolls_back_conflicts() {
        let root = fixture("indexed-export");
        let mut vault = Vault::create(&root.join("data.ndr"), "correct secret".into()).unwrap();
        let parent = vault.add_folder(1, "selected").unwrap();
        let unrelated = vault.add_folder(1, "unrelated").unwrap();
        vault.add_file(unrelated, "other.txt", b"other").unwrap();
        for n in 0..8 {
            let folder = vault.add_folder(parent, &format!("dir-{n}")).unwrap();
            let nested = vault.add_folder(folder, "nested").unwrap();
            vault
                .add_file(nested, "payload.bin", &[n as u8; 33])
                .unwrap();
        }
        vault.add_file(1, "single.txt", b"single").unwrap();
        let out = root.join("export");
        fs::create_dir(&out).unwrap();
        assert_eq!(
            vault
                .export_items(1, &["selected".into(), "single.txt".into()], &out)
                .unwrap(),
            26
        );
        for n in 0..8 {
            assert_eq!(
                fs::read(out.join(format!("selected/dir-{n}/nested/payload.bin"))).unwrap(),
                [n as u8; 33]
            );
        }
        assert_eq!(fs::read(out.join("single.txt")).unwrap(), b"single");
        assert!(!out.join("unrelated").exists());
        assert!(
            vault
                .export_items(1, &["unrelated".into(), "single.txt".into()], &out)
                .is_err()
        );
        assert!(!out.join("unrelated").exists());
        assert_eq!(fs::read(out.join("single.txt")).unwrap(), b"single");
        assert_eq!(
            vault
                .export_one(1, "selected", &out, "renamed", false)
                .unwrap(),
            25
        );
        assert_eq!(
            fs::read(out.join("renamed/dir-7/nested/payload.bin")).unwrap(),
            [7; 33]
        );
        vault.verify_integrity().unwrap();
        drop(vault);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn substituted_block_from_another_position_fails_authentication() {
        let root = fixture("swap");
        let path = root.join("blocks.ndr");
        let mut vault = Vault::create(&path, "correct secret".into()).unwrap();
        let a = vault.add_file(1, "one.txt", b"123456").unwrap();
        let b = vault.add_file(1, "two.txt", b"abcdef").unwrap();
        let first = vault.item(a).unwrap().blocks[0].offset;
        let second = vault.item(b).unwrap().blocks[0].offset;
        drop(vault);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        file.seek(SeekFrom::Start(second)).unwrap();
        let mut ciphertext = [0u8; RECORD_HEADER + 6];
        file.read_exact(&mut ciphertext).unwrap();
        file.seek(SeekFrom::Start(first)).unwrap();
        file.write_all(&ciphertext).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let mut vault = Vault::unlock(&path, "correct secret".into()).unwrap();
        assert!(
            vault.read_file(a).is_err(),
            "GCM AAD must bind ciphertext to physical record offset"
        );
        assert_eq!(vault.read_file(b).unwrap(), b"abcdef");
        drop(vault);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn corrupted_latest_metadata_pointer_recovers_previous_commit() {
        let root = fixture("recovery");
        let path = root.join("recover.ndr");
        let mut vault = Vault::create(&path, "correct secret".into()).unwrap();
        vault.add_file(1, "older.txt", b"safe").unwrap();
        vault.add_file(1, "newer.txt", b"latest metadata").unwrap();
        let current = vault.generation;
        drop(vault);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let corrupt_at = 32 + (current % 2) * SLOT_SIZE + 24;
        file.seek(SeekFrom::Start(corrupt_at)).unwrap();
        // The authentication tag is random. Writing a fixed 0xff was a
        // no-op whenever that byte already happened to equal 0xff.
        let mut byte = [0u8; 1];
        file.read_exact(&mut byte).unwrap();
        byte[0] ^= 0xff;
        file.seek(SeekFrom::Start(corrupt_at)).unwrap();
        file.write_all(&byte).unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert!(
            Vault::unlock(&path, "correct secret".into())
                .err()
                .unwrap()
                .contains("altered"),
            "tampered latest pointer must fail closed, not resurrect older deleted data"
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn batch373_external_delete_is_allowed_and_detected_on_all_handles() {
        let root = fixture("external-delete");
        let path = root.join("delete.ndr");
        let mut vault = Vault::create(&path, "test delete passphrase".into()).unwrap();
        vault.add_file(1, "secret.txt", b"encrypted").unwrap();
        let mounted = vault.fork_for_mount().unwrap();
        assert!(!vault.backing_removed());
        assert!(Vault::unlock(&path, "test delete passphrase".into()).is_err());
        fs::remove_file(&path).unwrap();
        assert!(vault.backing_removed() && mounted.backing_removed());
        drop(mounted);
        drop(vault);
        assert!(!path.exists());
        fs::remove_dir_all(root).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn batch373_replaced_name_never_reopens_unrelated_file() {
        let root = fixture("external-rename");
        let path = root.join("old.ndr");
        let moved = root.join("moved.ndr");
        let mut vault = Vault::create(&path, "test rename passphrase".into()).unwrap();
        let id = vault.add_file(1, "secret.txt", b"original bytes").unwrap();
        fs::rename(&path, &moved).unwrap();
        fs::write(&path, b"unrelated replacement").unwrap();
        assert!(vault.backing_removed());
        if let Ok(mut snapshot) = vault.fork_for_mount() {
            assert_eq!(snapshot.read_file(id).unwrap(), b"original bytes");
        }
        assert_eq!(fs::read(&path).unwrap(), b"unrelated replacement");
        drop(vault);
        let mut reopened = Vault::unlock(&moved, "test rename passphrase".into()).unwrap();
        assert_eq!(reopened.read_file(id).unwrap(), b"original bytes");
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_second_writer_is_rejected_until_the_first_closes() {
        let root = fixture("writer-lock");
        let path = root.join("locked.ndr");
        let mut first = Vault::create(&path, "correct secret".into()).unwrap();
        let first_id = first.add_file(1, "first.txt", b"first").unwrap();
        assert!(Vault::unlock(&path, "correct secret".into()).is_err());
        drop(first);
        let mut next = Vault::unlock(&path, "correct secret".into()).unwrap();
        assert_eq!(next.read_file(first_id).unwrap(), b"first");
        next.add_file(1, "second.txt", b"second").unwrap();
        drop(next);
        let mut reopened = Vault::unlock(&path, "correct secret".into()).unwrap();
        assert_eq!(reopened.list(1).unwrap().len(), 2);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn encrypted_compaction_reclaims_unreferenced_records_and_preserves_shared_blocks() {
        let root = fixture("compact");
        let path = root.join("single.ndr");
        let mut vault = Vault::create(&path, "long passphrase for test".into()).unwrap();
        let folder = vault.add_folder(1, "private").unwrap();
        let removed_data = vec![0x6c; 16 * 1024 * 1024];
        let keep_data = vec![0x78; 3 * 1024 * 1024];
        let removed = vault
            .add_file(folder, "deleted.bin", &removed_data)
            .unwrap();
        let keep = vault.add_file(folder, "keep.bin", &keep_data).unwrap();
        vault
            .transfer_one(folder, "keep.bin", folder, "copy.bin", false, false)
            .unwrap();
        vault.remove(removed).unwrap();
        let before = fs::metadata(&path).unwrap().len();
        assert!(before > 18 * 1024 * 1024);
        vault = vault.compact().unwrap();
        let after = fs::metadata(&path).unwrap().len();
        assert!(
            after < before / 2,
            "dead bytes should be removed: {before} -> {after}"
        );
        assert_eq!(vault.read_file(keep).unwrap(), keep_data);
        let copied = vault.find_child(folder, "copy.bin").unwrap().unwrap();
        assert_eq!(vault.read_file(copied.id).unwrap(), keep_data);
        assert_eq!(
            vault.item(keep).unwrap().blocks[0].offset,
            vault.item(copied.id).unwrap().blocks[0].offset
        );
        assert!(vault.find_child(folder, "deleted.bin").unwrap().is_none());
        vault.verify_integrity().unwrap();
        assert!(
            Vault::unlock(&path, "long passphrase for test".into()).is_err(),
            "compaction must preserve its process-wide writer lock"
        );
        drop(vault);
        let mut unlocked = Vault::unlock(&path, "long passphrase for test".into()).unwrap();
        assert_eq!(unlocked.read_file(keep).unwrap(), keep_data);
        drop(unlocked);
        assert_eq!(
            fs::read_dir(&root).unwrap().count(),
            1,
            "only one .ndr must remain after compaction"
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn compaction_preserves_latest_mount_commit_even_with_stale_pane_index() {
        let root = fixture("compact-mount-commit");
        let path = root.join("mounted.ndr");
        let mut vault = Vault::create(&path, "long passphrase for test".into()).unwrap();
        let removed = vault
            .add_file(1, "deleted.bin", &vec![7; 2 * 1024 * 1024])
            .unwrap();
        let mut mount = vault.fork_for_mount().unwrap();
        let latest = mount
            .add_file(1, "latest.txt", b"latest authenticated mount write")
            .unwrap();
        mount.remove(removed).unwrap();
        drop(mount);
        assert!(vault.find_child(1, "latest.txt").unwrap().is_none());
        let before = fs::metadata(&path).unwrap().len();
        let mut rebuilt = vault.compact().unwrap();
        assert!(rebuilt.find_child(1, "deleted.bin").unwrap().is_none());
        assert_eq!(
            rebuilt.read_file(latest).unwrap(),
            b"latest authenticated mount write"
        );
        assert!(fs::metadata(&path).unwrap().len() < before / 2);
        rebuilt.verify_integrity().unwrap();
        drop(rebuilt);
        let mut reopened = Vault::unlock(&path, "long passphrase for test".into()).unwrap();
        assert_eq!(
            reopened.read_file(latest).unwrap(),
            b"latest authenticated mount write"
        );
        assert!(reopened.find_child(1, "deleted.bin").unwrap().is_none());
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn compaction_rejects_late_corrupt_source_and_preserves_original() {
        let root = fixture("compact-corrupt-source");
        let path = root.join("single.ndr");
        let password = "long passphrase for test";
        let mut vault = Vault::create(&path, password.into()).unwrap();
        vault
            .add_file(1, "first.bin", b"valid first block")
            .unwrap();
        let id = vault
            .add_file(1, "last.bin", b"corrupt last block")
            .unwrap();
        let offset = vault.item(id).unwrap().blocks[0].offset + 17;
        vault.handle.seek(SeekFrom::Start(offset)).unwrap();
        let mut tag = [0u8; 1];
        vault.handle.read_exact(&mut tag).unwrap();
        tag[0] ^= 1;
        vault.handle.seek(SeekFrom::Start(offset)).unwrap();
        vault.handle.write_all(&tag).unwrap();
        vault.handle.sync_all().unwrap();
        let before = fs::read(&path).unwrap();
        let result = vault.compact_impl(|_| panic!("corrupt source must never reach replacement"));
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        let mut reopened = Vault::unlock(&path, password.into()).unwrap();
        let first = reopened.child(1, "first.bin").unwrap().id;
        assert_eq!(reopened.read_file(first).unwrap(), b"valid first block");
        assert!(reopened.read_file(id).is_err());
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "owned actual 64 MiB shared-block compaction A/B"]
    fn compact_authenticated_source_pass_ab_benchmark() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = fixture("compact-source-pass-ab");
        let _cleanup = Cleanup(root.clone());
        let original = root.join("original.ndr");
        let password = "owned benchmark password";
        let mut vault = Vault::create(&original, password.into()).unwrap();
        let payload: Vec<u8> = (0..64 * 1024 * 1024u32)
            .map(|i| ((i.wrapping_mul(29) ^ (i >> 10)) % 251) as u8)
            .collect();
        let id = vault.add_file(1, "payload.bin", &payload).unwrap();
        vault
            .transfer_one(1, "payload.bin", 1, "clone.bin", false, false)
            .unwrap();
        let clone_id = vault.child(1, "clone.bin").unwrap().id;
        vault.stage_chunk(&vec![0x7a; STREAM_CHUNK_SIZE]).unwrap();
        drop(vault);
        let original_sha = openssl::sha::sha256(&fs::read(&original).unwrap());
        let mut samples = [Vec::new(), Vec::new()];
        for round in 0..5 {
            for mode in [round % 2, (round + 1) % 2] {
                let path = root.join(format!("trial-{round}-{mode}.ndr"));
                fs::copy(&original, &path).unwrap();
                let initial_size = fs::metadata(&path).unwrap().len();
                let vault = Vault::unlock(&path, password.into()).unwrap();
                let start = Instant::now();
                let mut compacted = if mode == 0 {
                    vault.compact_impl_using::<true>(|_| Ok(())).unwrap()
                } else {
                    vault.compact().unwrap()
                };
                let ms = start.elapsed().as_secs_f64() * 1000.;
                assert!(
                    initial_size - fs::metadata(&path).unwrap().len() >= STREAM_CHUNK_SIZE as u64
                );
                let blocks = |id| {
                    compacted
                        .item(id)
                        .unwrap()
                        .blocks
                        .iter()
                        .map(|b| (b.offset, b.size))
                        .collect::<Vec<_>>()
                };
                assert_eq!(blocks(id), blocks(clone_id));
                assert_eq!(compacted.read_file(id).unwrap(), payload);
                assert_eq!(compacted.read_file(clone_id).unwrap(), payload);
                compacted.verify_integrity().unwrap();
                drop(compacted);
                fs::remove_file(&path).unwrap();
                assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
                samples[mode].push(ms);
                println!(
                    "COMPACT_SOURCE_AB round={round} mode={mode} physical_mib=64 logical_mib=128 ms={ms:.3}"
                );
            }
        }
        for group in &mut samples {
            group.sort_by(f64::total_cmp);
        }
        assert_eq!(
            openssl::sha::sha256(&fs::read(&original).unwrap()),
            original_sha
        );
        println!(
            "COMPACT_SOURCE_MEDIAN prior_ms={:.3} new_ms={:.3} samples={samples:?}",
            samples[0][2], samples[1][2]
        );
    }

    #[test]
    fn interrupted_compaction_keeps_original_and_cleans_encrypted_temp() {
        let root = fixture("compact-failure");
        let path = root.join("single.ndr");
        let mut vault = Vault::create(&path, "long passphrase for test".into()).unwrap();
        let id = vault
            .add_file(1, "important.txt", b"important encrypted content")
            .unwrap();
        let before = fs::read(&path).unwrap();
        let outcome = vault.compact_impl(|temp| {
            assert!(
                temp.is_file(),
                "a fully encrypted temporary rewrite must exist before replacement"
            );
            Err("fault-injected before atomic replacement".into())
        });
        assert!(outcome.err().unwrap().contains("fault-injected"));
        assert_eq!(
            fs::read(&path).unwrap(),
            before,
            "failure must not change original container"
        );
        let mut vault = Vault::unlock(&path, "long passphrase for test".into()).unwrap();
        assert_eq!(vault.read_file(id).unwrap(), b"important encrypted content");
        drop(vault);
        assert_eq!(
            fs::read_dir(&root).unwrap().count(),
            1,
            "failed rewrite must clean temp"
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn compaction_preserves_original_windows_acl_bytes() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, GetFileSecurityW};
        fn read_dacl(path: &Path) -> Vec<u8> {
            let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            let mut required = 0u32;
            unsafe {
                GetFileSecurityW(
                    name.as_ptr(),
                    DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    0,
                    &mut required,
                );
            }
            assert!(required > 0 && required < 1024 * 1024);
            let mut result = vec![0u8; required as usize];
            assert_ne!(
                unsafe {
                    GetFileSecurityW(
                        name.as_ptr(),
                        DACL_SECURITY_INFORMATION,
                        result.as_mut_ptr().cast(),
                        required,
                        &mut required,
                    )
                },
                0
            );
            result
        }
        let root = fixture("acl");
        let path = root.join("permissions.ndr");
        let mut vault = Vault::create(&path, "long passphrase for test".into()).unwrap();
        vault.add_file(1, "secret.txt", b"secret content").unwrap();
        let before = read_dacl(&path);
        vault = vault.compact().unwrap();
        assert_eq!(
            before,
            read_dacl(&path),
            "compaction must not change container DACL"
        );
        drop(vault);
        fs::remove_dir_all(root).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn hard_linked_container_is_never_compacted_behind_an_old_link() {
        let root = fixture("hard-links");
        let path = root.join("primary.ndr");
        let secondary = root.join("historical-hardlink.ndr");
        let mut vault = Vault::create(&path, "long passphrase for test".into()).unwrap();
        vault
            .add_file(1, "history.txt", b"historical content")
            .unwrap();
        drop(vault);
        fs::hard_link(&path, &secondary).unwrap();
        let vault = Vault::unlock(&path, "long passphrase for test".into()).unwrap();
        let error = vault.compact().err().unwrap();
        assert!(
            error.contains("hard-linked"),
            "unexpected hard-link result: {error}"
        );
        assert!(path.is_file() && secondary.is_file());
        let vault = Vault::unlock(&path, "long passphrase for test".into()).unwrap();
        assert!(vault.find_child(1, "history.txt").unwrap().is_some());
        drop(vault);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn compaction_keeps_the_cross_process_writer_gate_during_rewrite() {
        let root = fixture("gate-through-replace");
        let path = root.join("locked.ndr");
        let mut vault = Vault::create(&path, "long passphrase for test".into()).unwrap();
        vault.add_file(1, "data.txt", b"kept").unwrap();
        let runner = std::env::current_exe().unwrap();
        let vault = vault
            .compact_impl(|_| {
                let output = std::process::Command::new(&runner)
                    .arg("--exact")
                    .arg("vault::tests::second_process_writer_probe")
                    .arg("--nocapture")
                    .env("NDR_SECURITY_WRITER_PROBE", &path)
                    .output()
                    .map_err(|e| e.to_string())?;
                if !output.status.success() {
                    return Err("Cross-process writer opened during compaction".into());
                }
                Ok(())
            })
            .unwrap();
        assert!(Vault::unlock(&path, "long passphrase for test".into()).is_err());
        drop(vault);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn a_separate_process_cannot_unlock_a_live_writer() {
        let root = fixture("cross-process-writer-lock");
        let path = root.join("locked.ndr");
        let first = Vault::create(&path, "correct secret".into()).unwrap();
        let runner = std::env::current_exe().unwrap();
        let output = std::process::Command::new(runner)
            .arg("--exact")
            .arg("vault::tests::second_process_writer_probe")
            .arg("--nocapture")
            .env("NDR_SECURITY_WRITER_PROBE", &path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "second process unexpectedly opened live vault: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        drop(first);
        assert!(Vault::unlock(&path, "correct secret".into()).is_ok());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn second_process_writer_probe() {
        let Some(path) = std::env::var_os("NDR_SECURITY_WRITER_PROBE") else {
            return;
        };
        assert!(
            Vault::unlock(Path::new(&path), "correct secret".into()).is_err(),
            "another process must not open a container locked by a live writer"
        );
    }
    #[test]
    fn deleted_file_cannot_resurrect_from_corrupted_latest_slot() {
        let root = fixture("deleted-rollback");
        let path = root.join("deleted.ndr");
        let mut vault = Vault::create(&path, "correct secret".into()).unwrap();
        let id = vault
            .add_file(1, "deleted.txt", b"deleted content")
            .unwrap();
        vault.remove(id).unwrap();
        drop(vault);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut header = [0u8; HEADER_SIZE as usize];
        file.read_exact(&mut header).unwrap();
        let a = u64::from_le_bytes(header[32..40].try_into().unwrap());
        let b = u64::from_le_bytes(
            header[32 + SLOT_SIZE as usize..40 + SLOT_SIZE as usize]
                .try_into()
                .unwrap(),
        );
        let latest = if a > b { 0 } else { 1 };
        let corrupt_at = 32 + latest as u64 * SLOT_SIZE + 24;
        // Flip a bit in the authenticated slot tag. A fixed replacement
        // byte can equal the original tag and leave the fixture unchanged.
        let byte = header[corrupt_at as usize] ^ 0x80;
        file.seek(SeekFrom::Start(corrupt_at)).unwrap();
        file.write_all(&[byte]).unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert!(Vault::unlock(&path, "correct secret".into()).is_err());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[ignore = "Explicit single-file encrypted transfer and delete performance benchmark"]
    fn bench_single_file_copy_move_delete_64mib() {
        let root = fixture("perf");
        let path = root.join("bench.ndr");
        let mut vault = Vault::create(&path, "benchmark password".into()).unwrap();
        let payload = vec![0x5a; STREAM_CHUNK_SIZE];
        let start = Instant::now();
        let id = vault.begin_stream_file(1, "original.bin", false).unwrap();
        for ordinal in 0..8 {
            vault.stream_write_chunk(id, ordinal, &payload).unwrap();
        }
        vault.commit_stream_file().unwrap();
        let encrypted_import = start.elapsed();
        let start = Instant::now();
        vault
            .transfer_one(1, "original.bin", 1, "copy.bin", false, false)
            .unwrap();
        let same_container_copy = start.elapsed();
        let start = Instant::now();
        vault.remove_many(&[id]).unwrap();
        let delete_64mib = start.elapsed();
        let remaining = vault.find_child(1, "copy.bin").unwrap().unwrap();
        assert_eq!(
            vault.stream_file_size(remaining.id).unwrap(),
            64 * 1024 * 1024
        );
        eprintln!(
            "NDR_V2_PERF import64mib={encrypted_import:?}, in_container_copy64mib={same_container_copy:?}, delete64mib={delete_64mib:?}"
        );
        drop(vault);
        fs::remove_dir_all(root).unwrap();
    }
}
