//! Read-only NTFS change-journal checkpoints for persisted folder observations.
//!
//! A caller must capture the first cursor BEFORE enumerating its directories.
//! Replaying that cursor may conservatively repeat observations and avoids
//! an enumeration-to-save cursor gap. Errors are an explicit
//! request to audit cached branches; they never mean that a tree is unchanged.
//! No journal is created, configured or deleted, and no elevation is requested.
//!
//! Win32 contracts: https://learn.microsoft.com/windows/win32/fileio/walking-a-buffer-of-change-journal-records
//! https://learn.microsoft.com/windows/win32/api/winioctl/ns-winioctl-usn_journal_data_v0
//! Unprivileged directory-handle mode follows Microsoft's BuildXL implementation:
//! https://github.com/microsoft/BuildXL/blob/main/Public/Src/Utilities/Storage/ChangeJournalService/InProcChangeJournalAccessor.cs
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    mem::size_of,
    os::windows::ffi::OsStrExt,
    path::{Component, Path, PathBuf, Prefix},
    ptr,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use serde::{Deserialize, Serialize};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_HANDLE_EOF, ERROR_PRIVILEGE_NOT_HELD, GENERIC_READ, GetLastError, HANDLE, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, GetDriveTypeW, GetVolumeInformationW,
        GetVolumeNameForVolumeMountPointW, GetVolumePathNameW, OPEN_EXISTING,
    },
    System::{IO::DeviceIoControl, Ioctl::{
        FSCTL_ENUM_USN_DATA, MFT_ENUM_DATA_V0, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, READ_USN_JOURNAL_DATA_V1,
        USN_JOURNAL_DATA_V0, USN_REASON_BASIC_INFO_CHANGE, USN_REASON_FILE_CREATE,
        USN_REASON_FILE_DELETE, USN_REASON_HARD_LINK_CHANGE, USN_REASON_RENAME_NEW_NAME,
        USN_REASON_RENAME_OLD_NAME, USN_REASON_REPARSE_POINT_CHANGE, USN_REASON_SECURITY_CHANGE,
    }},
};

pub type Identity = (u32, u64, u64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub volume: String,
    pub volume_serial: u32,
    pub journal_id: u64,
    pub next_usn: i64,
    pub root_identity: Identity,
}

#[derive(Debug)]
pub struct Changes {
    /// Known cached paths only, sorted ancestors first. Re-enumerate these
    /// paths before advancing the saved cursor; never apply journal names as
    /// filesystem data without a normal checked directory read.
    pub dirty_paths: Vec<PathBuf>,
    pub cursor: Cursor,
    pub records: usize,
    pub unprivileged: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unavailable {
    UnsupportedPath,
    UnsupportedVolume,
    Io(u32),
    RootChanged,
    JournalDiscontinuity,
    InvalidKnownDirectories,
    MalformedRecords,
    BudgetExceeded,
    Cancelled,
}

const REASONS: u32 = USN_REASON_FILE_CREATE | USN_REASON_FILE_DELETE
    | USN_REASON_RENAME_OLD_NAME | USN_REASON_RENAME_NEW_NAME
    | USN_REASON_BASIC_INFO_CHANGE | USN_REASON_SECURITY_CHANGE
    | USN_REASON_REPARSE_POINT_CHANGE | USN_REASON_HARD_LINK_CHANGE;
const MAX_KNOWN: usize = 200_000;
const MAX_KNOWN_PATH_BYTES: usize = 64 * 1024 * 1024;
const READ_BYTES: usize = 64 * 1024;
const MAX_READ_BYTES: usize = 16 * 1024 * 1024;
const MAX_RECORDS: usize = 262_144;
const REPLAY_BUDGET: Duration = Duration::from_secs(2);

fn wide(value: &OsStr) -> Vec<u16> { value.encode_wide().chain(Some(0)).collect() }
fn cancelled(cancel: &AtomicBool) -> Result<(), Unavailable> {
    if cancel.load(Ordering::Relaxed) { Err(Unavailable::Cancelled) } else { Ok(()) }
}
fn last_error() -> Unavailable { Unavailable::Io(unsafe { GetLastError() }) }

struct Volume {
    handle: HANDLE,
    name: String,
    serial: u32,
    root_identity: Identity,
    unprivileged: bool,
}
impl Drop for Volume {
    fn drop(&mut self) { unsafe { CloseHandle(self.handle); } }
}

fn disk_root(path: &Path) -> Option<[u16; 4]> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let Component::Prefix(prefix) = path.components().next()? else { return None; };
    let letter = match prefix.kind() { Prefix::Disk(c) | Prefix::VerbatimDisk(c) => c, _ => return None };
    Some([letter as u16, b':' as u16, b'\\' as u16, 0])
}

impl Volume {
    fn open(root: &Path, cancel: &AtomicBool) -> Result<Self, Unavailable> {
        cancelled(cancel)?;
        let drive = disk_root(root).ok_or(Unavailable::UnsupportedPath)?;
        // Do not issue device or metadata operations to UNC, WSL or mapped
        // network providers. Removable/non-NTFS volumes use the same fallback.
        if unsafe { GetDriveTypeW(drive.as_ptr()) } != 3 { return Err(Unavailable::UnsupportedVolume); }
        if crate::fsops::ensure_plain_path(root).is_err() { return Err(Unavailable::RootChanged); }
        let identity = crate::native::folder_size_identity(root).ok_or(Unavailable::RootChanged)?;
        let path = wide(root.as_os_str());
        let mut mount = vec![0u16; 32_768];
        if unsafe { GetVolumePathNameW(path.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) } == 0 {
            return Err(last_error());
        }
        if unsafe { GetDriveTypeW(mount.as_ptr()) } != 3 { return Err(Unavailable::UnsupportedVolume); }
        let mut serial = 0;
        let mut filesystem = [0u16; 32];
        if unsafe { GetVolumeInformationW(mount.as_ptr(), ptr::null_mut(), 0, &mut serial,
            ptr::null_mut(), ptr::null_mut(), filesystem.as_mut_ptr(), filesystem.len() as u32) } == 0 {
            return Err(last_error());
        }
        let fs_len = filesystem.iter().position(|&c| c == 0).ok_or(Unavailable::UnsupportedVolume)?;
        if !String::from_utf16_lossy(&filesystem[..fs_len]).eq_ignore_ascii_case("NTFS") {
            return Err(Unavailable::UnsupportedVolume);
        }
        if identity.0 != serial { return Err(Unavailable::RootChanged); }
        let mut guid = [0u16; 128];
        if unsafe { GetVolumeNameForVolumeMountPointW(mount.as_ptr(), guid.as_mut_ptr(), guid.len() as u32) } == 0 {
            return Err(last_error());
        }
        let guid_len = guid.iter().position(|&c| c == 0).ok_or(Unavailable::UnsupportedVolume)?;
        let name = String::from_utf16(&guid[..guid_len]).map_err(|_| Unavailable::UnsupportedVolume)?;
        let name = name.trim_end_matches('\\').to_owned();
        if !name.starts_with(r"\\?\Volume{") || !name.ends_with('}') {
            return Err(Unavailable::UnsupportedVolume);
        }
        cancelled(cancel)?;
        let device = wide(OsStr::new(&name));
        // Raw volume reads may require elevation. The supported non-admin
        // journal operation instead uses a volume-root DIRECTORY handle
        // (trailing slash) and redacts names. Stable file/parent IDs suffice
        // for our known-directory mapping; no privilege is enabled or asked.
        let mut handle = unsafe { CreateFileW(device.as_ptr(), GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, ptr::null(), OPEN_EXISTING, 0, ptr::null_mut()) };
        let mut unprivileged=false;
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            let error=unsafe{GetLastError()};
            if error!=ERROR_ACCESS_DENIED&&error!=ERROR_PRIVILEGE_NOT_HELD{return Err(Unavailable::Io(error));}
            cancelled(cancel)?;
            let directory=wide(OsStr::new(&format!("{name}\\")));
            handle=unsafe{CreateFileW(directory.as_ptr(),0,FILE_SHARE_READ|FILE_SHARE_WRITE|FILE_SHARE_DELETE,
                ptr::null(),OPEN_EXISTING,FILE_FLAG_BACKUP_SEMANTICS,ptr::null_mut())};
            if handle.is_null()||handle==INVALID_HANDLE_VALUE{return Err(last_error());}
            unprivileged=true;
        }
        Ok(Self { handle, name, serial, root_identity: identity, unprivileged })
    }

    fn query(&self) -> Result<USN_JOURNAL_DATA_V0, Unavailable> {
        let mut state = USN_JOURNAL_DATA_V0::default();
        let mut returned = 0;
        let ok = unsafe { DeviceIoControl(self.handle, FSCTL_QUERY_USN_JOURNAL,
            ptr::null(), 0, (&mut state as *mut USN_JOURNAL_DATA_V0).cast(),
            size_of::<USN_JOURNAL_DATA_V0>() as u32, &mut returned, ptr::null_mut()) };
        if ok == 0 { return Err(last_error()); }
        if returned as usize != size_of::<USN_JOURNAL_DATA_V0>() || !valid_state(&state) {
            return Err(Unavailable::JournalDiscontinuity);
        }
        Ok(state)
    }

    fn verify_root(&self, root: &Path, cancel: &AtomicBool) -> Result<(), Unavailable> {
        cancelled(cancel)?;
        if crate::fsops::ensure_plain_path(root).is_err()
            || crate::native::folder_size_identity(root) != Some(self.root_identity) {
            Err(Unavailable::RootChanged)
        } else { Ok(()) }
    }

    fn cursor(&self, state: &USN_JOURNAL_DATA_V0, next_usn: i64) -> Cursor {
        Cursor { volume: self.name.clone(), volume_serial: self.serial,
            journal_id: state.UsnJournalID, next_usn, root_identity: self.root_identity }
    }
}

fn valid_state(state: &USN_JOURNAL_DATA_V0) -> bool {
    state.FirstUsn >= 0 && state.LowestValidUsn >= 0
        && state.NextUsn >= state.FirstUsn.max(state.LowestValidUsn)
        && state.MaxUsn >= state.NextUsn
}

fn continuous(previous: &Cursor, state: &USN_JOURNAL_DATA_V0) -> bool {
    valid_state(state) && previous.journal_id == state.UsnJournalID
        && previous.next_usn >= state.FirstUsn.max(state.LowestValidUsn)
        && previous.next_usn <= state.NextUsn
}

/// Capture on a worker before reading directory contents. A successful query
/// does not imply that future reads will be permitted or the journal retained.
pub fn snapshot(root: &Path, cancel: &AtomicBool) -> Result<Cursor, Unavailable> {
    let volume = Volume::open(root, cancel)?;
    let state = volume.query()?;
    volume.verify_root(root, cancel)?;
    Ok(volume.cursor(&state, state.NextUsn))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Record { file: u64, parent: u64, usn: i64, reason: u32, attributes: u32 }

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> { Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?)) }
fn u32_at(bytes: &[u8], at: usize) -> Option<u32> { Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?)) }
fn u64_at(bytes: &[u8], at: usize) -> Option<u64> { Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?)) }
fn i64_at(bytes: &[u8], at: usize) -> Option<i64> { Some(i64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?)) }

/// Parse bytes, not borrowed C records: variable record lengths and unaligned
/// input must never cause an out-of-bounds or unaligned native dereference.
fn parse_records(bytes: &[u8], start: i64) -> Result<(i64, Vec<Record>), Unavailable> {
    let bad = Unavailable::MalformedRecords;
    let next = i64_at(bytes, 0).ok_or(bad)?;
    if start < 0 || next < start { return Err(bad); }
    let mut offset = 8usize;
    let mut records = Vec::new();
    let mut last_usn = None;
    while offset < bytes.len() {
        let rest = &bytes[offset..];
        let length = u32_at(rest, 0).ok_or(bad)? as usize;
        if length < 60 || length % 8 != 0 { return Err(bad); }
        let row = rest.get(..length).ok_or(bad)?;
        // NTFS V2 uses 64-bit references matching BY_HANDLE_FILE_INFORMATION.
        // Unknown versions fail closed instead of truncating 128-bit IDs.
        if u16_at(row, 4) != Some(2) { return Err(bad); }
        let name_length = u16_at(row, 56).ok_or(bad)? as usize;
        let name_offset = u16_at(row, 58).ok_or(bad)? as usize;
        if name_offset < 60 || name_offset % 2 != 0 || name_length % 2 != 0
            || name_offset.checked_add(name_length).is_none_or(|end| end > length) {
            return Err(bad);
        }
        let record = Record { file: u64_at(row, 8).ok_or(bad)?, parent: u64_at(row, 16).ok_or(bad)?,
            usn: i64_at(row, 24).ok_or(bad)?, reason: u32_at(row, 40).ok_or(bad)?, attributes: u32_at(row, 52).ok_or(bad)? };
        if record.attributes&FILE_ATTRIBUTE_DIRECTORY!=0&&record.reason&REASONS!=0
            &&(record.file==0||record.parent==0){return Err(bad);}
        if record.usn < start || record.usn >= next || last_usn.is_some_and(|last| record.usn <= last) {
            return Err(bad);
        }
        last_usn = Some(record.usn);
        records.push(record);
        offset = offset.checked_add(length).ok_or(bad)?;
    }
    Ok((next, records))
}

/// Experimental raw-volume reader. This index is private worker data,
/// never a public search hint or a substitute for normal directory access.
#[derive(Debug,Clone)]
pub(crate) struct MftDirectory{
    pub id:u64,pub parent:u64,pub attributes:u32,pub name:String,
}
#[derive(Debug)]
pub(crate) struct MftIndex{
    pub root:u64,pub children:HashMap<u64,Vec<MftDirectory>>,pub cursor:Cursor,
}
const MFT_BUFFER:usize=1024*1024;
const MFT_MAX_BYTES:usize=768*1024*1024;
const MFT_MAX_DIRS:usize=500_000;
const MFT_MAX_NAME_BYTES:usize=96*1024*1024;
const MFT_BUDGET:Duration=Duration::from_secs(15);

/// ENUM pages are ordered by file-reference cursor, not by the record's
/// last USN. In particular, do not use the journal replay's USN ordering.
fn parse_mft_page(bytes:&[u8],start:u64,mut directory:impl FnMut(MftDirectory)->Result<(),Unavailable>)->Result<u64,Unavailable>{
    let bad=Unavailable::MalformedRecords;
    let next=u64_at(bytes,0).ok_or(bad)?;
    if next<=start||bytes.len()<=8{return Err(bad);}
    let mut offset=8usize;
    while offset<bytes.len(){
        let rest=&bytes[offset..];
        let length=u32_at(rest,0).ok_or(bad)? as usize;
        if length<60||length%8!=0{return Err(bad);}
        let row=rest.get(..length).ok_or(bad)?;
        if u16_at(row,4)!=Some(2){return Err(bad);}
        let name_bytes=u16_at(row,56).ok_or(bad)? as usize;
        let name_at=u16_at(row,58).ok_or(bad)? as usize;
        if name_at<60||name_at%2!=0||name_bytes%2!=0
            ||name_at.checked_add(name_bytes).is_none_or(|end|end>length){return Err(bad);}
        let attributes=u32_at(row,52).ok_or(bad)?;
        if attributes&FILE_ATTRIBUTE_DIRECTORY!=0{
            let id=u64_at(row,8).ok_or(bad)?;let parent=u64_at(row,16).ok_or(bad)?;
            if id==0||parent==0||name_bytes==0||name_bytes>510{return Err(bad);}
            let wide:Vec<_>=row[name_at..name_at+name_bytes].chunks_exact(2).map(|pair|u16::from_le_bytes([pair[0],pair[1]])).collect();
            let name=String::from_utf16(&wide).map_err(|_|bad)?;
            // Raw NTFS names must not be reinterpreted as DOS paths,
            // streams, aliases or parent traversal by the normal UI.
            if name!="."&&(name==".."||name.ends_with(['.',' '])||name.chars().any(|c|c<' '||matches!(c,'\\'|'/'|':'|'*'|'?'|'"'|'<'|'>'|'|'))){return Err(bad);}
            directory(MftDirectory{id,parent,attributes,name})?;
        }
        offset=offset.checked_add(length).ok_or(bad)?;
    }
    Ok(next)
}

/// Read-only documented FSCTL; no raw volume writes, no privilege enable,
/// no UAC, no service install, no journal creation. Unsupported, inaccessible
/// or unstable volumes return an error and use the existing F10 engine.
pub(crate) fn mft_cache_access(root:&Path,cancel:&AtomicBool)->bool{
    root.components().count()==2&&Volume::open(root,cancel).is_ok_and(|v|!v.unprivileged&&v.query().is_ok())
}
pub(crate) fn mft_directories(root:&Path,cancel:&AtomicBool)->Result<MftIndex,Unavailable>{
    if root.components().count()!=2{return Err(Unavailable::UnsupportedPath);}
    let volume=Volume::open(root,cancel)?;
    if volume.unprivileged{return Err(Unavailable::Io(ERROR_ACCESS_DENIED));}
    let initial=volume.query()?;
    let cursor=volume.cursor(&initial,initial.NextUsn);
    let root_id=volume.root_identity.1;
    let mut buffer=vec![0u8;MFT_BUFFER];let mut start=0u64;
    let mut seen=HashSet::new();let mut children:HashMap<u64,Vec<MftDirectory>>=HashMap::new();
    let mut total=0usize;let mut names=0usize;let mut root_seen=false;
    let began=Instant::now();
    loop{
        cancelled(cancel)?;
        if began.elapsed()>=MFT_BUDGET||total>=MFT_MAX_BYTES{return Err(Unavailable::BudgetExceeded);}
        let request=MFT_ENUM_DATA_V0{StartFileReferenceNumber:start,LowUsn:0,HighUsn:i64::MAX};
        let mut returned=0u32;
        let ok=unsafe{DeviceIoControl(volume.handle,FSCTL_ENUM_USN_DATA,
            (&request as *const MFT_ENUM_DATA_V0).cast(),size_of::<MFT_ENUM_DATA_V0>() as u32,
            buffer.as_mut_ptr().cast(),buffer.len() as u32,&mut returned,ptr::null_mut())};
        if ok==0{
            let error=unsafe{GetLastError()};
            if error==ERROR_HANDLE_EOF&&returned==0{break;}
            return Err(Unavailable::Io(error));
        }
        total=total.saturating_add(returned as usize);
        if total>MFT_MAX_BYTES{return Err(Unavailable::BudgetExceeded);}
        let bytes=buffer.get(..returned as usize).ok_or(Unavailable::MalformedRecords)?;
        start=parse_mft_page(bytes,start,|entry|{
            cancelled(cancel)?;
            if entry.id==root_id{
                if root_seen{return Err(Unavailable::MalformedRecords);}
                root_seen=true;return Ok(());
            }
            // Reserved NTFS metadata records (including $Extend) are not
            // entries returned by ordinary directory enumeration.
            if entry.id&0x0000_ffff_ffff_ffff<16{return Ok(());}
            if entry.name=="."||entry.id==entry.parent||!seen.insert(entry.id){return Err(Unavailable::MalformedRecords);}
            names=names.saturating_add(entry.name.capacity());
            if seen.len()>MFT_MAX_DIRS||names>MFT_MAX_NAME_BYTES{return Err(Unavailable::BudgetExceeded);}
            children.entry(entry.parent).or_default().push(entry);Ok(())
        })?;
    }
    if !root_seen||!continuous(&cursor,&volume.query()?){return Err(Unavailable::JournalDiscontinuity);}
    volume.verify_root(root,cancel)?;
    Ok(MftIndex{root:root_id,children,cursor})
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

struct Known<'a,P> {
    paths: &'a [(P, Identity)],
    // Most NTFS identities have exactly one cached path. A compact head
    // index and contiguous alias links avoid a heap allocation per ID.
    by_id: HashMap<u64, usize>,
    aliases: Vec<usize>,
    direct: HashSet<usize>,
    subtrees: HashSet<usize>,
}
impl<'a,P:AsRef<Path>> Known<'a,P> {
    fn new(root: &Path, identity: Identity, paths: &'a [(P, Identity)],cancel:&AtomicBool,started:Instant) -> Result<Self, Unavailable> {
        if paths.is_empty() || paths.len() > MAX_KNOWN { return Err(Unavailable::InvalidKnownDirectories); }
        let mut by_id: HashMap<u64, usize> = HashMap::with_capacity(paths.len());
        let mut aliases=Vec::with_capacity(paths.len());
        let mut path_bytes = 0usize;
        let root_depth = root.components().count();
        let mut includes_root = false;
        for (index, (path, id)) in paths.iter().enumerate() {
            if index%128==0{check_budget(cancel,started)?;}
            let path=path.as_ref();
            path_bytes = path_bytes.saturating_add(path.as_os_str().len());
            if path_bytes > MAX_KNOWN_PATH_BYTES || id.0 != identity.0 || id.1 == 0
                || disk_root(path).is_none() || path.components().count() < root_depth
                || !crate::native::folder_paths_related(root, path) {
                return Err(Unavailable::InvalidKnownDirectories);
            }
            if path.components().count() == root_depth {
                if *id != identity { return Err(Unavailable::InvalidKnownDirectories); }
                includes_root = true;
            }
            aliases.push(by_id.insert(id.1,index).unwrap_or(usize::MAX));
        }
        if !includes_root { return Err(Unavailable::InvalidKnownDirectories); }
        check_budget(cancel,started)?;
        Ok(Self { paths, by_id, aliases, direct: HashSet::new(), subtrees: HashSet::new() })
    }

    fn observe(&mut self, record: Record) {
        if record.attributes & FILE_ATTRIBUTE_DIRECTORY == 0 || record.reason & REASONS == 0 { return; }
        let mut at=self.by_id.get(&record.parent).copied().unwrap_or(usize::MAX);
        while at!=usize::MAX{self.direct.insert(at);at=self.aliases[at];}
        // All aliases and their descendants must be audited, not merely
        // the most recently inserted path for a directory identity.
        let mut at=self.by_id.get(&record.file).copied().unwrap_or(usize::MAX);
        while at!=usize::MAX{
            self.direct.insert(at);self.subtrees.insert(at);at=self.aliases[at];
        }
    }

    fn finish(mut self, cancel: &AtomicBool, started: Instant) -> Result<Vec<PathBuf>, Unavailable> {
        let roots: HashSet<String> = self.subtrees.iter().map(|&i| path_key(self.paths[i].0.as_ref())).collect();
        if !roots.is_empty() {
            for (index, (path, _)) in self.paths.iter().enumerate() {
                if index % 128 == 0 { check_budget(cancel, started)?; }
                let key = path_key(path.as_ref());
                let mut end = key.len();
                loop {
                    if roots.contains(&key[..end]) { self.direct.insert(index); break; }
                    let Some(at) = key[..end].rfind('\\') else { break; };
                    end = at;
                }
            }
        }
        check_budget(cancel, started)?;
        let mut indices: Vec<_> = self.direct.into_iter().collect();
        indices.sort_unstable_by_key(|&i| (self.paths[i].0.as_ref().components().count(), i));
        Ok(indices.into_iter().map(|i| self.paths[i].0.as_ref().to_owned()).collect())
    }
}

fn check_budget(cancel: &AtomicBool, started: Instant) -> Result<(), Unavailable> {
    cancelled(cancel)?;
    if started.elapsed() >= REPLAY_BUDGET { Err(Unavailable::BudgetExceeded) } else { Ok(()) }
}

/// Recover changes to previously enumerated directories. This function never
/// enumerates a directory or accepts a journal filename as a trusted path.
/// Bounds limit user-space work; a synchronous local device call itself is not
/// forcibly interrupted. Always call from the existing bounded worker lane.
pub fn changes<P:AsRef<Path>>(root: &Path, previous: &Cursor, known: &[(P, Identity)], cancel: &AtomicBool) -> Result<Changes, Unavailable> {
    let started = Instant::now();
    let volume = Volume::open(root, cancel)?;
    if !previous.volume.eq_ignore_ascii_case(&volume.name) || previous.volume_serial != volume.serial
        || previous.root_identity != volume.root_identity { return Err(Unavailable::RootChanged); }
    let state = volume.query()?;
    if !continuous(previous, &state) { return Err(Unavailable::JournalDiscontinuity); }
    let mut known = Known::new(root, volume.root_identity, known,cancel,started)?;
    let mut next = previous.next_usn;
    let mut total_bytes = 0usize;
    let mut total_records = 0usize;
    let mut buffer = vec![0u8; READ_BYTES];
    while next < state.NextUsn {
        check_budget(cancel, started)?;
        if total_bytes >= MAX_READ_BYTES || total_records >= MAX_RECORDS { return Err(Unavailable::BudgetExceeded); }
        let request = READ_USN_JOURNAL_DATA_V1 { StartUsn: next, ReasonMask: REASONS,
            ReturnOnlyOnClose: 0, Timeout: 0, BytesToWaitFor: 0, UsnJournalID: previous.journal_id,
            MinMajorVersion:2,MaxMajorVersion:2 };
        let mut returned = 0u32;
        let control=if volume.unprivileged{FSCTL_READ_UNPRIVILEGED_USN_JOURNAL}else{FSCTL_READ_USN_JOURNAL};
        let ok = unsafe { DeviceIoControl(volume.handle, control,
            (&request as *const READ_USN_JOURNAL_DATA_V1).cast(), size_of::<READ_USN_JOURNAL_DATA_V1>() as u32,
            buffer.as_mut_ptr().cast(), buffer.len() as u32, &mut returned, ptr::null_mut()) };
        if ok == 0 { return Err(last_error()); }
        let bytes = buffer.get(..returned as usize).ok_or(Unavailable::MalformedRecords)?;
        let (after, records) = parse_records(bytes, next)?;
        // An empty tail before our initially queried endpoint is uncertain.
        // Do not spin on it or report an unchanged tree.
        if after <= next { return Err(Unavailable::JournalDiscontinuity); }
        total_bytes = total_bytes.saturating_add(bytes.len());
        total_records = total_records.saturating_add(records.len());
        if total_bytes > MAX_READ_BYTES || total_records > MAX_RECORDS { return Err(Unavailable::BudgetExceeded); }
        for record in records { known.observe(record); }
        next = after;
    }
    check_budget(cancel, started)?;
    let final_state = volume.query()?;
    if !continuous(previous, &final_state) || next > final_state.NextUsn {
        return Err(Unavailable::JournalDiscontinuity);
    }
    volume.verify_root(root, cancel)?;
    let dirty_paths = known.finish(cancel, started)?;
    Ok(Changes { dirty_paths, cursor: volume.cursor(&final_state, next), records: total_records,unprivileged:volume.unprivileged })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mft_pages_use_reference_cursor_and_validate_record_boundaries(){
        let rows=[Record{file:30,parent:5,usn:200,reason:0,attributes:FILE_ATTRIBUTE_DIRECTORY},
                  Record{file:31,parent:5,usn:100,reason:0,attributes:FILE_ATTRIBUTE_DIRECTORY},
                  Record{file:32,parent:5,usn:0,reason:0,attributes:0}];
        let bytes=packet(100,&rows);let mut dirs=Vec::new();
        assert_eq!(parse_mft_page(&bytes,0,|r|{dirs.push(r);Ok(())}).unwrap(),100);
        assert_eq!(dirs.iter().map(|r|r.id).collect::<Vec<_>>(),[30,31]);
        assert_eq!(dirs[0].name,"x");
        assert!(parse_mft_page(&bytes,100,|_|Ok(())).is_err());
        assert!(parse_mft_page(&bytes[..bytes.len()-1],0,|_|Ok(())).is_err());
        let mut malformed=bytes.clone();malformed[12..14].copy_from_slice(&3u16.to_le_bytes());
        assert!(parse_mft_page(&malformed,0,|_|Ok(())).is_err());
        let mut malformed=bytes.clone();malformed[66..68].copy_from_slice(&58u16.to_le_bytes());
        assert!(parse_mft_page(&malformed,0,|_|Ok(())).is_err());
        let mut unsafe_name=bytes.clone();unsafe_name[68..70].copy_from_slice(&(b'/' as u16).to_le_bytes());
        assert!(parse_mft_page(&unsafe_name,0,|_|Ok(())).is_err());
    }

    #[test]
    #[ignore="explicit read-only NTFS probe, no elevation or journal changes"]
    fn mft_live_volume_capability_probe(){
        let root=PathBuf::from(std::env::var_os("NDR_MFT_QA_ROOT").expect("explicit drive"));
        match mft_directories(&root,&AtomicBool::new(false)){
            Ok(index)=>println!("MFT_READ_AVAILABLE directories={}",index.children.values().map(Vec::len).sum::<usize>()),
            Err(e)=>println!("MFT_FALLBACK {:?}",e),
        }
    }

    fn cursor() -> Cursor {
        Cursor { volume: "volume".into(), volume_serial: 1, journal_id: 42, next_usn: 100, root_identity: (1, 10, 30) }
    }
    fn journal() -> USN_JOURNAL_DATA_V0 {
        USN_JOURNAL_DATA_V0 { UsnJournalID: 42, FirstUsn: 20, NextUsn: 400,
            LowestValidUsn: 10, MaxUsn: i64::MAX, ..Default::default() }
    }
    fn packet(next: i64, rows: &[Record]) -> Vec<u8> {
        let mut bytes = next.to_le_bytes().to_vec();
        for row in rows {
            let mut raw = [0u8; 64];
            raw[0..4].copy_from_slice(&64u32.to_le_bytes());
            raw[4..6].copy_from_slice(&2u16.to_le_bytes());
            raw[8..16].copy_from_slice(&row.file.to_le_bytes());
            raw[16..24].copy_from_slice(&row.parent.to_le_bytes());
            raw[24..32].copy_from_slice(&row.usn.to_le_bytes());
            raw[40..44].copy_from_slice(&row.reason.to_le_bytes());
            raw[52..56].copy_from_slice(&row.attributes.to_le_bytes());
            raw[56..58].copy_from_slice(&2u16.to_le_bytes());
            raw[58..60].copy_from_slice(&60u16.to_le_bytes());
            raw[60..62].copy_from_slice(&(b'x' as u16).to_le_bytes());
            bytes.extend_from_slice(&raw);
        }
        bytes
    }
    fn record(file: u64, parent: u64, usn: i64) -> Record {
        Record { file, parent, usn, reason: USN_REASON_RENAME_OLD_NAME, attributes: FILE_ATTRIBUTE_DIRECTORY }
    }

    #[test]
    fn journal_continuity_rejects_reset_wrap_and_future_cursor() {
        let before = cursor();
        let mut state = journal();
        assert!(continuous(&before, &state));
        state.FirstUsn = 101; assert!(!continuous(&before, &state));
        state = journal(); state.LowestValidUsn = 101; assert!(!continuous(&before, &state));
        state = journal(); state.UsnJournalID += 1; assert!(!continuous(&before, &state));
        state = journal(); state.NextUsn = 99; assert!(!continuous(&before, &state));
        state = journal(); state.FirstUsn = -1; assert!(!continuous(&before, &state));
        state = journal(); state.MaxUsn = 399; assert!(!continuous(&before, &state));
        state = journal(); state.NextUsn = 100; assert!(continuous(&before, &state));
    }

    #[test]
    fn journal_parser_rejects_corrupt_bounds_versions_and_order() {
        let rows = [record(20, 10, 100), record(20, 30, 164)];
        let valid = packet(228, &rows);
        assert_eq!(parse_records(&valid, 100).unwrap(), (228, rows.to_vec()));
        assert_eq!(parse_records(&228i64.to_le_bytes(), 100).unwrap(), (228, vec![]));
        for end in 0..valid.len() {
            if end == 8 || end == 72 { continue; }
            assert!(parse_records(&valid[..end], 100).is_err(), "truncation {end}");
        }
        for (offset, replacement) in [(8, 0u32.to_le_bytes().to_vec()), (8, 63u32.to_le_bytes().to_vec()),
            (12, 3u16.to_le_bytes().to_vec()), (64, 3u16.to_le_bytes().to_vec()),
            (66, 58u16.to_le_bytes().to_vec()), (66, 64u16.to_le_bytes().to_vec())] {
            let mut bad = valid.clone(); bad[offset..offset + replacement.len()].copy_from_slice(&replacement);
            assert!(parse_records(&bad, 100).is_err());
        }
        assert!(parse_records(&packet(228, &[record(20, 10, 99)]), 100).is_err());
        assert!(parse_records(&packet(228, &[record(20, 10, 228)]), 100).is_err());
        assert!(parse_records(&packet(228, &[record(20, 10, 164), record(20, 10, 100)]), 100).is_err());
        assert!(parse_records(&99i64.to_le_bytes(), 100).is_err());
    }

    #[test]
    fn journal_redacted_records_preserve_ids_without_accepting_bad_name_offsets() {
        let row=record(20,10,100);
        let mut bytes=packet(164,&[row]);
        bytes[64..66].copy_from_slice(&0u16.to_le_bytes());
        bytes[68..72].fill(0);
        assert_eq!(parse_records(&bytes,100).unwrap(),(164,vec![row]));
        for offset in [16usize,24]{
            let mut missing_id=bytes.clone();missing_id[offset..offset+8].fill(0);
            assert!(parse_records(&missing_id,100).is_err(),"redacted directory identity must trigger audit fallback");
        }
        // Redaction removes the name, not the standard fixed V2 header.
        bytes[66..68].copy_from_slice(&0u16.to_le_bytes());
        assert!(parse_records(&bytes,100).is_err());
    }

    #[test]
    fn journal_moves_invalidate_both_parents_and_cached_descendants() {
        let root = Path::new(r"D:\owned");
        let paths = vec![(root.to_path_buf(), (1, 10, 30)),
            (root.join("old"), (1, 20, 31)), (root.join("old").join("child"), (1, 21, 32)),
            (root.join("destination"), (1, 30, 33)), (root.join("old-but-unrelated"), (1, 40, 34))];
        let mut known = Known::new(root, (1, 10, 30), &paths,&AtomicBool::new(false),Instant::now()).unwrap();
        known.observe(record(20, 10, 100));
        known.observe(Record { reason: USN_REASON_RENAME_NEW_NAME, ..record(20, 30, 164) });
        known.observe(Record { attributes: 0, ..record(123, 40, 228) });
        let changed = known.finish(&AtomicBool::new(false), Instant::now()).unwrap();
        assert_eq!(changed, [0, 1, 3, 2].into_iter().map(|i| paths[i].0.clone()).collect::<Vec<_>>());
    }

    #[test]
    fn journal_borrowed_known_paths_preserve_all_identity_aliases_and_cancel(){
        let root=Path::new(r"D:\owned");
        let paths=[(root.to_owned(),(1,10,30)),(root.join("one"),(1,20,31)),
            (root.join("two"),(1,20,31)),(root.join("one/child"),(1,21,32)),
            (root.join("two/child"),(1,22,33)),(root.join("unrelated"),(1,30,34))];
        let borrowed:Vec<_>=paths.iter().map(|(p,id)|(p.as_path(),*id)).collect();
        let cancel=AtomicBool::new(false);
        let mut known=Known::new(root,(1,10,30),&borrowed,&cancel,Instant::now()).unwrap();
        known.observe(record(20,10,100));
        assert_eq!(known.finish(&cancel,Instant::now()).unwrap(),paths[..5].iter().map(|(p,_)|p.clone()).collect::<Vec<_>>());
        cancel.store(true,Ordering::Relaxed);
        assert!(matches!(Known::new(root,(1,10,30),&borrowed,&cancel,Instant::now()),Err(Unavailable::Cancelled)));
    }

    #[test]
    fn journal_known_set_rejects_cross_volume_outside_root_and_unknown_root() {
        let root = Path::new(r"D:\owned");
        let id = (1, 10, 30);
        for paths in [vec![], vec![(root.join("child"), (1, 20, 30))],
            vec![(root.to_path_buf(), (2, 10, 30))],
            vec![(root.to_path_buf(), id), (PathBuf::from(r"D:\owned-other"), (1, 20, 30))],
            vec![(root.to_path_buf(), id), (root.join("..\\escape"), (1, 20, 30))]] {
            assert!(Known::new(root, id, &paths,&AtomicBool::new(false),Instant::now()).is_err());
        }
        for path in [r"\\server\share", r"\\wsl.localhost\Ubuntu\tmp", r"relative", r"\\.\D:"] {
            assert_eq!(snapshot(Path::new(path), &AtomicBool::new(false)), Err(Unavailable::UnsupportedPath));
        }
        assert_eq!(snapshot(root, &AtomicBool::new(true)), Err(Unavailable::Cancelled));
    }

    #[test]
    #[ignore = "Actual read-only NTFS journal access and owned directory rename/delete fixture"]
    fn journal_owned_directory_roundtrip_or_explicit_fallback() {
        let root = std::env::temp_dir().join(format!("ndr-journal-owned-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let branch = root.join("before");
        std::fs::create_dir_all(branch.join("child")).unwrap();
        let outcome = (|| -> Result<(), String> {
            let cancel = AtomicBool::new(false);
            let before = match snapshot(&root, &cancel) {
                Ok(cursor) => cursor,
                Err(reason) => { eprintln!("NDR USN probe: explicit metadata fallback {reason:?}; no journal modified"); return Ok(()); }
            };
            let known: Vec<_> = [&root, &branch, &branch.join("child")].into_iter()
                .map(|path| (path.clone(), crate::native::folder_size_identity(path).unwrap())).collect();
            std::fs::rename(&branch, root.join("after")).map_err(|e| e.to_string())?;
            std::fs::remove_dir(root.join("after").join("child")).map_err(|e| e.to_string())?;
            std::fs::create_dir(root.join("new")).map_err(|e| e.to_string())?;
            let started = Instant::now();
            let delta = changes(&root, &before, &known, &cancel).map_err(|e| format!("replay: {e:?}"))?;
            assert!(delta.dirty_paths.contains(&root));
            assert!(delta.dirty_paths.contains(&branch));
            assert!(delta.dirty_paths.contains(&branch.join("child")));
            assert!(delta.cursor.next_usn > before.next_usn);
            eprintln!("NDR USN probe: {} records, {} changed known directories, {:.3} ms, unprivileged={}",
                delta.records, delta.dirty_paths.len(), started.elapsed().as_secs_f64() * 1000.0,delta.unprivileged);
            Ok(())
        })();
        std::fs::remove_dir_all(&root).unwrap();
        outcome.unwrap();
    }
}
