//! Content-defined binary chunks with an atomic generation manifest.
//! A small insertion resynchronizes the rolling boundary after a short
//! window instead of shifting every subsequent fixed-size disk block.
//! Existing v4 payloads and all identity/coverage checks are unchanged.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    io::{self, Write},
    os::windows::fs::OpenOptionsExt,
    time::Duration,
};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

pub(super) const MIN_TREE_NODES: usize = 16_384;
const MIN_PART: usize = 64 * 1024;
const MAX_PART: usize = 512 * 1024;
const MASK: u64 = (1 << 17) - 1;
const MAX_PARTS: usize = MAX_BYTES / MIN_PART + 1;
const MAX_MANIFEST: usize = 8 + 8 + 4 + MAX_PARTS * 36 + 4;
const MAGIC: &[u8; 8] = b"NDRFTS5\0";
const LOCK_NAME: &str = ".ndr-coverage-v5.lock";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Part {
    len: u32,
    digest: [u8; 32],
}
#[derive(Debug, PartialEq, Eq)]
struct Manifest {
    len: usize,
    parts: Vec<Part>,
}
fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid segmented folder coverage",
    )
}
fn err(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}
fn exists(path: &Path) -> bool {
    !matches!(fs::symlink_metadata(path),Err(e) if e.kind()==io::ErrorKind::NotFound)
}
fn plain(path: &Path) -> io::Result<()> {
    crate::fsops::ensure_plain_path(path).map_err(err)
}
// MoveFileExW in the shared atomic writer needs a verbatim path when
// the per-root key and SHA256 part name push an absolute path past MAX_PATH.
fn atomic_part(path: &Path, bytes: &[u8]) -> Result<(), String> {
    crate::fsops::ensure_plain_path(path)?;
    let parent = path.parent().ok_or("missing coverage parent")?;
    let canonical = fs::canonicalize(parent).map_err(|e| e.to_string())?;
    crate::fsops::ensure_plain_path(&canonical)?;
    let dest = canonical.join(path.file_name().ok_or("missing coverage name")?);
    crate::settings::atomic_write(&dest, bytes)
}
fn parts_dir(path: &Path) -> PathBuf {
    path.with_extension("coverage-v5.parts")
}
pub(super) fn is_manifest(path: &Path) -> bool {
    path.extension().is_some_and(|s| s == "coverage-v5")
}
pub(super) fn has_store(folder: &Path) -> bool {
    exists(&folder.join(LOCK_NAME))
}

// One bounded cross-process lock protects publication, reading and collection.
// A sharing violation is not permission to use an older cached generation.
pub(super) fn lock(folder: &Path, cancel: &AtomicBool) -> io::Result<fs::File> {
    plain(folder)?;
    let path = folder.join(LOCK_NAME);
    plain(&path)?;
    for i in 0..=20 {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "coverage cancelled",
            ));
        }
        match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
        {
            Ok(file) => {
                let m = file.metadata()?;
                if !m.is_file() || m.file_attributes() & 0x400 != 0 {
                    return Err(invalid());
                }
                return Ok(file);
            }
            Err(e) if matches!(e.raw_os_error(), Some(32 | 33)) && i < 20 => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}
fn read_bounded(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    read_bounded_into(path, limit, &mut data)?;
    Ok(data)
}
/// Reuse a bounded buffer across chunks while retaining the same no-follow
/// open, size checks, and full read. Never trust a filename hash alone.
fn read_bounded_into(path: &Path, limit: usize, data: &mut Vec<u8>) -> io::Result<()> {
    plain(path)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    let len = usize::try_from(meta.len()).map_err(err)?;
    if !meta.is_file() || meta.file_attributes() & 0x400 != 0 || len > limit {
        return Err(invalid());
    }
    data.clear();
    data.reserve(len);
    file.take((limit + 1) as u64).read_to_end(data)?;
    if data.len() != len {
        return Err(invalid());
    }
    Ok(())
}
impl Manifest {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + self.parts.len() * 36);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(self.len as u64).to_le_bytes());
        out.extend_from_slice(&(self.parts.len() as u32).to_le_bytes());
        for part in &self.parts {
            out.extend_from_slice(&part.len.to_le_bytes());
            out.extend_from_slice(&part.digest);
        }
        let crc = crc32fast::hash(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }
    fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 24 || data.len() > MAX_MANIFEST || !data.starts_with(MAGIC) {
            return None;
        }
        let (body, crc) = data.split_at(data.len() - 4);
        if crc32fast::hash(body) != u32::from_le_bytes(crc.try_into().ok()?) {
            return None;
        }
        let len = usize::try_from(u64::from_le_bytes(body[8..16].try_into().ok()?)).ok()?;
        let count = u32::from_le_bytes(body[16..20].try_into().ok()?) as usize;
        if len == 0
            || len > MAX_BYTES
            || count == 0
            || count > MAX_PARTS
            || body.len() != 20 + 36 * count
        {
            return None;
        }
        let mut parts = Vec::with_capacity(count);
        let mut sum = 0usize;
        for (i, row) in body[20..].chunks_exact(36).enumerate() {
            let n = u32::from_le_bytes(row[..4].try_into().ok()?);
            if n == 0 || n as usize > MAX_PART || (i + 1 < count && (n as usize) < MIN_PART) {
                return None;
            }
            sum = sum.checked_add(n as usize)?;
            if sum > len {
                return None;
            }
            parts.push(Part {
                len: n,
                digest: row[4..].try_into().ok()?,
            });
        }
        (sum == len).then_some(Self { len, parts })
    }
}
fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}
fn hex_name(d: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(69);
    for b in d {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 15) as usize] as char);
    }
    s.push_str(".part");
    s
}
fn is_part(name: &str) -> bool {
    name.strip_suffix(".part").is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    })
}
// Fixed gear table: left-shift means earlier bytes disappear after 64 bytes.
const fn gear() -> [u64; 256] {
    let mut a = [0; 256];
    let mut i = 0;
    let mut x = 0xC0FFEE1234567890u64;
    while i < 256 {
        x = x.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        a[i] = z ^ (z >> 31);
        i += 1;
    }
    a
}
const GEAR: [u64; 256] = gear();
#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct Written {
    pub(super) bytes: usize,
    pub(super) reused: usize,
    pub(super) parts: usize,
    pub(super) manifest_changed: bool,
    #[cfg(test)]
    pub(super) direct_reused: usize,
}
/// A save may consume an unchanged, authenticated prior part directly.
/// The incoming bytes must compare exactly, not just share a filename
/// or metadata stamp. Only non-final parts can be reused this way: the
/// final part may have ended at EOF rather than a rolling boundary.
struct PriorChunks {
    parts: Vec<Part>,
    next: Option<usize>,
    bytes: Vec<u8>,
    matched: usize,
    loaded: bool,
}
impl PriorChunks {
    fn new(manifest: Manifest) -> Option<Self> {
        (manifest.parts.len() > 1).then(|| Self {
            parts: manifest.parts,
            next: Some(0),
            bytes: Vec::new(),
            matched: 0,
            loaded: false,
        })
    }
    fn advance(&mut self, id: usize) {
        self.next = (id + 2 < self.parts.len()).then_some(id + 1);
        self.matched = 0;
        self.loaded = false;
    }
    fn resume_after(&mut self, part: Part) {
        // Bounded by MAX_PARTS. This search is needed only after the
        // regular chunker sealed a part, not on the direct-reuse path.
        if let Some(id) = self.parts.iter().position(|p| *p == part) {
            self.advance(id);
        } else {
            self.next = None;
        }
    }
    fn compare(&mut self, dir: &Path, data: &[u8]) -> Option<(usize, Option<Part>)> {
        let id = self.next?;
        let part = *self.parts.get(id)?;
        if !self.loaded {
            read_bounded_into(
                &dir.join(hex_name(&part.digest)),
                part.len as usize,
                &mut self.bytes,
            )
            .ok()?;
            if self.bytes.len() != part.len as usize || digest(&self.bytes) != part.digest {
                return None;
            }
            self.loaded = true;
        }
        let n = data.len().min(self.bytes.len() - self.matched);
        if data[..n] != self.bytes[self.matched..self.matched + n] {
            return None;
        }
        self.matched += n;
        if self.matched == self.bytes.len() {
            self.advance(id);
            Some((n, Some(part)))
        } else {
            Some((n, None))
        }
    }
}
struct Writer<'a> {
    dir: &'a Path,
    buffer: Vec<u8>,
    scratch: Vec<u8>,
    hash: u64,
    len: usize,
    parts: Vec<Part>,
    written: Written,
    prior: Option<PriorChunks>,
}
impl Writer<'_> {
    fn seal(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        if self.parts.len() == MAX_PARTS {
            return Err(invalid());
        }
        let d = digest(&self.buffer);
        let target = self.dir.join(hex_name(&d));
        let same = match read_bounded_into(&target, MAX_PART, &mut self.scratch) {
            Ok(()) => self.scratch == self.buffer,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                plain(&target)?;
                false
            }
            Err(e) => return Err(e),
        };
        if same {
            self.written.reused += 1;
        } else {
            plain(&target)?;
            atomic_part(&target, &self.buffer).map_err(err)?;
            self.written.bytes += self.buffer.len();
        }
        let part = Part {
            len: self.buffer.len() as u32,
            digest: d,
        };
        self.parts.push(part);
        if let Some(prior) = &mut self.prior {
            prior.resume_after(part);
        }
        self.buffer.clear();
        self.hash = 0;
        Ok(())
    }
    /// Consume up to the next content-defined boundary. The caller can
    /// resume a prior sequence immediately after the regular part seals.
    fn append_regular(&mut self, mut remaining: &[u8]) -> io::Result<usize> {
        let original = remaining.len();
        // No boundary can be selected before MIN_PART. The gear hash
        // forgets every earlier byte after 64 shifts, so the prefix
        // before the final 64 bytes of that minimum is irrelevant.
        let skip = (MIN_PART - 64)
            .saturating_sub(self.buffer.len())
            .min(remaining.len());
        if skip != 0 {
            self.buffer.extend_from_slice(&remaining[..skip]);
            remaining = &remaining[skip..];
            self.hash = 0;
            if remaining.is_empty() {
                return Ok(original);
            }
        }
        let start = self.buffer.len();
        let available = (MAX_PART - start).min(remaining.len());
        let mut take = available;
        let mut boundary = false;
        for (offset, &byte) in remaining[..available].iter().enumerate() {
            self.hash = (self.hash << 1).wrapping_add(GEAR[byte as usize]);
            let len = start + offset + 1;
            if len == MAX_PART || (len >= MIN_PART && self.hash & MASK == 0) {
                take = offset + 1;
                boundary = true;
                break;
            }
        }
        self.buffer.extend_from_slice(&remaining[..take]);
        if boundary {
            self.seal()?;
        }
        Ok(skip + take)
    }
    /// A later write can invalidate a match begun by an earlier write.
    /// Replay exactly the consumed prefix through the regular chunker.
    /// This also handles EOF before the predicted prior boundary.
    fn abandon_match(&mut self) -> io::Result<()> {
        let Some(prior) = &mut self.prior else {
            return Ok(());
        };
        prior.next = None;
        prior.loaded = false;
        let matched = std::mem::take(&mut prior.matched);
        if matched != 0 {
            let bytes = std::mem::take(&mut prior.bytes);
            let mut prefix = &bytes[..matched];
            while !prefix.is_empty() {
                let n = self.append_regular(prefix)?;
                prefix = &prefix[n..];
            }
            self.prior.as_mut().expect("prior plan").bytes = bytes;
        }
        Ok(())
    }
    fn finish(&mut self) -> io::Result<()> {
        self.abandon_match()?;
        self.seal()
    }
}
impl Write for Writer<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self
            .len
            .checked_add(data.len())
            .is_none_or(|n| n > MAX_BYTES)
        {
            return Err(invalid());
        }
        let mut remaining = data;
        while !remaining.is_empty() {
            if self.buffer.is_empty()
                && let Some(prior) = &mut self.prior
            {
                if let Some((n, part)) = prior.compare(self.dir, remaining) {
                    if let Some(part) = part {
                        if self.parts.len() == MAX_PARTS {
                            return Err(invalid());
                        }
                        self.parts.push(part);
                        self.written.reused += 1;
                        #[cfg(test)]
                        {
                            self.written.direct_reused += 1;
                        }
                    }
                    remaining = &remaining[n..];
                    continue;
                }
                self.abandon_match()?;
            }
            let n = self.append_regular(remaining)?;
            remaining = &remaining[n..];
        }
        self.len += data.len();
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn remove_unused(dir: &Path, keep: &HashSet<String>) {
    if plain(dir).is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_part(name) || keep.contains(name) {
            continue;
        }
        let p = e.path();
        if fs::symlink_metadata(&p).is_ok_and(|m| m.is_file() && m.file_attributes() & 0x400 == 0)
            && plain(&p).is_ok()
        {
            let _ = fs::remove_file(p);
        }
    }
}
#[cfg(test)]
pub(super) fn save(
    path: &Path,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> Result<Written, String> {
    save_indexed(path, |writer| {
        write(writer)?;
        Ok(None)
    })
}

pub(super) fn save_indexed(
    path: &Path,
    write: impl FnOnce(&mut dyn Write) -> io::Result<Option<projection::Index>>,
) -> Result<Written, String> {
    save_indexed_using(path, write, true)
}

pub(super) fn save_indexed_using(
    path: &Path,
    write: impl FnOnce(&mut dyn Write) -> io::Result<Option<projection::Index>>,
    reuse: bool,
) -> Result<Written, String> {
    let parent = path.parent().ok_or("invalid manifest parent")?;
    let dir = parts_dir(path);
    let cancel = AtomicBool::new(false);
    let _guard = lock(parent, &cancel).map_err(|e| e.to_string())?;
    plain(path).map_err(|e| e.to_string())?;
    crate::cache::prepare(&dir)?;
    let prior = if reuse {
        read_bounded(path, MAX_MANIFEST)
            .ok()
            .as_deref()
            .and_then(Manifest::decode)
            .and_then(PriorChunks::new)
    } else {
        None
    };
    let mut writer = Writer {
        dir: &dir,
        buffer: Vec::with_capacity(MAX_PART),
        scratch: Vec::new(),
        hash: 0,
        len: 0,
        parts: Vec::new(),
        written: Written::default(),
        prior,
    };
    let index = write(&mut writer).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())?;
    if writer.len == 0 {
        return Err("empty folder coverage".into());
    }
    let manifest = Manifest {
        len: writer.len,
        parts: writer.parts,
    };
    let bytes = manifest.encode();
    // Do not modify the manifest timestamp or perform fsync for a no-op save.
    let changed = read_bounded(path, MAX_MANIFEST).map_or(true, |old| old != bytes);
    if changed {
        atomic_part(path, &bytes)?;
    }
    // Write immutable index bytes only when their topology/offsets change.
    // Publish the small generation reference LAST. An interrupted update
    // merely disables the preview, never the authoritative snapshot.
    if let Some(index) = index {
        let index_path = dir.join("topology.idx");
        let reference_path = dir.join("topology.ref");
        let encoded = index.encode();
        let identical =
            read_bounded(&index_path, projection::MAX_INDEX).is_ok_and(|old| old == encoded);
        if identical || atomic_part(&index_path, &encoded).is_ok() {
            let reference = projection::reference(&digest(&bytes), &digest(&encoded));
            if !read_bounded(&reference_path, projection::REF_BYTES)
                .is_ok_and(|old| old == reference)
            {
                let _ = atomic_part(&reference_path, &reference);
            }
        }
    }
    // Only after the new manifest is durable may old chunks be collected.
    let keep = manifest.parts.iter().map(|p| hex_name(&p.digest)).collect();
    remove_unused(&dir, &keep);
    writer.written.parts = manifest.parts.len();
    writer.written.manifest_changed = changed;
    Ok(writer.written)
}
/// Read a bounded subset of the current generation under the same lock
/// as a full payload reader. Every touched part must pass its SHA-256.
pub(super) struct ProjectionReader<'a> {
    _guard: fs::File,
    dir: PathBuf,
    manifest: Manifest,
    starts: Vec<usize>,
    loaded: Option<usize>,
    bytes: Vec<u8>,
    budget: usize,
    cancel: &'a AtomicBool,
}
impl<'a> ProjectionReader<'a> {
    pub(super) fn open(path: &Path, cancel: &'a AtomicBool) -> Option<(projection::View, Self)> {
        let guard = lock(path.parent()?, cancel).ok()?;
        let dir = parts_dir(path);
        plain(&dir).ok()?;
        let bytes = read_bounded(path, MAX_MANIFEST).ok()?;
        let manifest = Manifest::decode(&bytes)?;
        let reference = read_bounded(&dir.join("topology.ref"), projection::REF_BYTES).ok()?;
        let expected = projection::index_digest(&reference, &digest(&bytes))?;
        let data = read_bounded(&dir.join("topology.idx"), projection::MAX_INDEX).ok()?;
        if digest(&data) != expected {
            return None;
        }
        let index = projection::View::open(data, manifest.len, cancel)?;
        let mut starts = Vec::with_capacity(manifest.parts.len());
        let mut start = 0usize;
        for part in &manifest.parts {
            starts.push(start);
            start = start.checked_add(part.len as usize)?;
        }
        Some((
            index,
            Self {
                _guard: guard,
                dir,
                manifest,
                starts,
                loaded: None,
                bytes: Vec::new(),
                budget: projection::MAX_PREVIEW_IO,
                cancel,
            },
        ))
    }
    fn load_at(&mut self, offset: usize) -> Option<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return None;
        }
        let cached = self.loaded.filter(|&id| {
            let first = self.starts[id];
            offset >= first && offset - first < self.bytes.len()
        });
        let id = if let Some(id) = cached {
            id
        } else {
            let id = self
                .starts
                .partition_point(|&start| start <= offset)
                .checked_sub(1)?;
            let part = *self.manifest.parts.get(id)?;
            self.budget = self.budget.checked_sub(part.len as usize)?;
            self.loaded = None;
            read_bounded_into(
                &self.dir.join(hex_name(&part.digest)),
                part.len as usize,
                &mut self.bytes,
            )
            .ok()?;
            if self.bytes.len() != part.len as usize || digest(&self.bytes) != part.digest {
                return None;
            }
            self.loaded = Some(id);
            id
        };
        offset.checked_sub(self.starts[id])
    }
    pub(super) fn read_at(&mut self, mut offset: usize, mut out: &mut [u8]) -> Option<()> {
        if offset.checked_add(out.len())? > self.manifest.len.checked_sub(4)? {
            return None;
        }
        while !out.is_empty() {
            let start = self.load_at(offset)?;
            let n = out.len().min(self.bytes.len().checked_sub(start)?);
            if n == 0 {
                return None;
            }
            out[..n].copy_from_slice(&self.bytes[start..start + n]);
            offset += n;
            out = &mut out[n..];
        }
        Some(())
    }
    /// The optional preview is still bounded by its generation lock,
    /// I/O budget and verified part digests. Only crossing a chunk
    /// boundary requires a separate scratch buffer.
    pub(super) fn topology_at(
        &mut self,
        offset: usize,
        max_string: usize,
    ) -> Option<(u8, Arc<str>, usize)> {
        let end_body = self.manifest.len.checked_sub(4)?;
        if offset.checked_add(5)? > end_body {
            return None;
        }
        let start = self.load_at(offset)?;
        if let Some(rest) = self.bytes.get(start..) {
            if let Some(prefix) = rest.get(..5) {
                let len = u32::from_le_bytes(prefix[1..5].try_into().ok()?) as usize;
                let end = offset.checked_add(5)?.checked_add(len)?;
                if len == 0 || len > max_string || end > end_body {
                    return None;
                }
                if let Some(name) = rest.get(5..5 + len) {
                    return Some((prefix[0], Arc::from(std::str::from_utf8(name).ok()?), end));
                }
            }
        }
        let mut prefix = [0; 5];
        self.read_at(offset, &mut prefix)?;
        let len = u32::from_le_bytes(prefix[1..5].try_into().ok()?) as usize;
        let end = offset.checked_add(5)?.checked_add(len)?;
        if len == 0 || len > max_string || end > end_body {
            return None;
        }
        let mut bytes = vec![0; len];
        self.read_at(offset + 5, &mut bytes)?;
        Some((prefix[0], Arc::from(std::str::from_utf8(&bytes).ok()?), end))
    }
}

/// A generation-pinned reader verifies only the parts it consumes. The
/// topology can be decoded before reading the (usually much larger) proofs.
/// Keep the folder lock until the payload is fully decoded or abandoned.
pub(super) struct PayloadReader<'a> {
    _guard: fs::File,
    dir: PathBuf,
    parts: std::vec::IntoIter<Part>,
    current: io::Cursor<Vec<u8>>,
    len: usize,
    loaded: usize,
    failed: bool,
    crc: crc32fast::Hasher,
    cancel: &'a AtomicBool,
}
impl<'a> PayloadReader<'a> {
    pub(super) fn open(path: &Path, cancel: &'a AtomicBool) -> Option<Self> {
        let guard = lock(path.parent()?, cancel).ok()?;
        let manifest = Manifest::decode(&read_bounded(path, MAX_MANIFEST).ok()?)?;
        let dir = parts_dir(path);
        plain(&dir).ok()?;
        Some(Self {
            _guard: guard,
            dir,
            parts: manifest.parts.into_iter(),
            current: io::Cursor::new(Vec::new()),
            len: manifest.len,
            loaded: 0,
            failed: false,
            crc: crc32fast::Hasher::new(),
            cancel,
        })
    }
    pub(super) fn len(&self) -> usize {
        self.len
    }
    /// Most topology records fit in a verified chunk. Read their flag,
    /// length and name in one visit, without separate Read calls for
    /// the flag/length. Cross-chunk records use the original reader.
    pub(super) fn read_topology_record(
        &mut self,
        remaining: usize,
        max_string: usize,
    ) -> Option<(u8, Arc<str>, usize)> {
        if self.failed || remaining < 5 {
            return None;
        }
        if self.current.position() == self.current.get_ref().len() as u64
            && !self.load_next().ok()?
        {
            return None;
        }
        let start = usize::try_from(self.current.position()).ok()?;
        let rest = self.current.get_ref().get(start..)?;
        if let Some(header) = rest.get(..5) {
            let flags = header[0];
            let len = u32::from_le_bytes(header[1..5].try_into().ok()?) as usize;
            let consumed = 5usize.checked_add(len)?;
            if len > max_string || consumed > remaining {
                return None;
            }
            if let Some(name) = rest.get(5..consumed) {
                let name = Arc::from(std::str::from_utf8(name).ok()?);
                self.current.set_position((start + consumed) as u64);
                return Some((flags, name, consumed));
            }
        }
        let mut header = [0u8; 5];
        self.read_exact(&mut header).ok()?;
        let flags = header[0];
        let len = u32::from_le_bytes(header[1..5].try_into().ok()?) as usize;
        let consumed = 5usize.checked_add(len)?;
        if len > max_string || consumed > remaining {
            return None;
        }
        Some((flags, self.read_name(len)?, consumed))
    }
    /// Read a proof child from a SHA256-verified part. Keep the old
    /// cross-boundary read path; check the entire length and its remaining
    /// proof allocation budget before allocating the name.
    pub(super) fn read_proof_child(
        &mut self,
        remaining: usize,
        max_string: usize,
    ) -> Option<(String, u32, usize)> {
        if self.failed || remaining < 8 {
            return None;
        }
        if self.current.position() == self.current.get_ref().len() as u64
            && !self.load_next().ok()?
        {
            return None;
        }
        let start = usize::try_from(self.current.position()).ok()?;
        let rest = self.current.get_ref().get(start..)?;
        if let Some(header) = rest.get(..4) {
            let len = u32::from_le_bytes(header.try_into().ok()?) as usize;
            let consumed = len.checked_add(8)?;
            if len > max_string || consumed > remaining {
                return None;
            }
            if let Some(record) = rest.get(..consumed) {
                let name = std::str::from_utf8(&record[4..4 + len]).ok()?.to_owned();
                let attrs = u32::from_le_bytes(record[4 + len..].try_into().ok()?);
                self.current.set_position((start + consumed) as u64);
                return Some((name, attrs, consumed));
            }
        }
        let mut header = [0u8; 4];
        self.read_exact(&mut header).ok()?;
        let len = u32::from_le_bytes(header) as usize;
        let consumed = len.checked_add(8)?;
        if len > max_string || consumed > remaining {
            return None;
        }
        let mut bytes = vec![0; len];
        self.read_exact(&mut bytes).ok()?;
        let name = String::from_utf8(bytes).ok()?;
        self.read_exact(&mut header).ok()?;
        Some((name, u32::from_le_bytes(header), consumed))
    }
    pub(super) fn read_name(&mut self, len: usize) -> Option<Arc<str>> {
        if self.failed {
            return None;
        }
        // A name starting exactly on a chunk boundary is still contiguous
        // in the next chunk. Avoid a temporary allocation in that case.
        if len != 0 && self.current.position() == self.current.get_ref().len() as u64 {
            self.load_next().ok()?;
        }
        let start = usize::try_from(self.current.position()).ok()?;
        let end = start.checked_add(len)?;
        if let Some(bytes) = self.current.get_ref().get(start..end) {
            let name: Arc<str> = Arc::from(std::str::from_utf8(bytes).ok()?);
            self.current.set_position(end as u64);
            return Some(name);
        }
        // Only a name crossing a chunk boundary needs a temporary buffer.
        let mut bytes = vec![0; len];
        self.read_exact(&mut bytes).ok()?;
        Some(Arc::from(std::str::from_utf8(&bytes).ok()?))
    }
    pub(super) fn finish_crc(mut self) -> Option<()> {
        let mut expected = [0; 4];
        self.read_exact(&mut expected).ok()?;
        if self.failed
            || self.loaded != self.len
            || self.current.position() != self.current.get_ref().len() as u64
            || self.parts.len() != 0
            || self.cancel.load(Ordering::Relaxed)
        {
            return None;
        }
        (self.crc.finalize() == u32::from_le_bytes(expected)).then_some(())
    }
}
impl PayloadReader<'_> {
    fn load_next(&mut self) -> io::Result<bool> {
        if self.failed {
            return Err(invalid());
        }
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("coverage cancelled"));
        }
        let Some(p) = self.parts.next() else {
            return Ok(false);
        };
        self.failed = true;
        let chunk = self.current.get_mut();
        read_bounded_into(&self.dir.join(hex_name(&p.digest)), p.len as usize, chunk)?;
        if chunk.len() != p.len as usize || digest(chunk) != p.digest {
            return Err(invalid());
        }
        self.failed = false;
        let body = self
            .len
            .saturating_sub(4)
            .saturating_sub(self.loaded)
            .min(chunk.len());
        self.crc.update(&chunk[..body]);
        self.loaded += chunk.len();
        self.current.set_position(0);
        Ok(true)
    }
}
impl io::Read for PayloadReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.failed {
            return Err(invalid());
        }
        if self.current.position() == self.current.get_ref().len() as u64 && !self.load_next()? {
            return Ok(0);
        }
        self.current.read(buf)
    }
}

pub(super) fn read(path: &Path, cancel: &AtomicBool) -> Option<Vec<u8>> {
    let _guard = lock(path.parent()?, cancel).ok()?;
    let manifest = Manifest::decode(&read_bounded(path, MAX_MANIFEST).ok()?)?;
    let dir = parts_dir(path);
    plain(&dir).ok()?;
    let mut bytes = Vec::with_capacity(manifest.len);
    let mut chunk = Vec::new();
    for p in manifest.parts {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        read_bounded_into(&dir.join(hex_name(&p.digest)), p.len as usize, &mut chunk).ok()?;
        if chunk.len() != p.len as usize || digest(&chunk) != p.digest {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    (bytes.len() == manifest.len && !cancel.load(Ordering::Relaxed)).then_some(bytes)
}
// Called only under the folder lock. Count actual disk bytes, including
// orphan parts from an interrupted write, rather than the manifest size.
pub(super) fn disk_bytes(path: &Path) -> u64 {
    let dir = parts_dir(path);
    if plain(&dir).is_err() {
        return 0;
    }
    fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let name = name.to_str()?;
            if !is_part(name) && !matches!(name, "topology.idx" | "topology.ref") {
                return None;
            }
            let m = fs::symlink_metadata(e.path()).ok()?;
            (m.is_file() && m.file_attributes() & 0x400 == 0).then_some(m.len())
        })
        .fold(0, u64::saturating_add)
}
pub(super) fn remove_parts(path: &Path) {
    let dir = parts_dir(path);
    remove_unused(&dir, &HashSet::new());
    if plain(&dir).is_ok() {
        for name in ["topology.idx", "topology.ref"] {
            let index = dir.join(name);
            if fs::symlink_metadata(&index)
                .is_ok_and(|m| m.is_file() && m.file_attributes() & 0x400 == 0)
                && plain(&index).is_ok()
            {
                let _ = fs::remove_file(index);
            }
        }
        let _ = fs::remove_dir(dir);
    }
}
pub(super) fn clean_orphans(folder: &Path) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(key) = name
            .to_str()
            .and_then(|s| s.strip_prefix("tree-v2-"))
            .and_then(|s| s.strip_suffix(".coverage-v5.parts"))
        else {
            continue;
        };
        if key.len() != 64 || !key.bytes().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let path = e.path().with_extension("");
        if !exists(&path) {
            remove_parts(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    fn fixture() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "ndr-segments-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&p).unwrap();
        p
    }
    #[test]
    fn collection_preserves_live_generations_and_unknown_files() {
        let dir = fixture();
        let file = dir.join(format!("tree-v2-{}.coverage-v5", "a".repeat(64)));
        let orphan = dir.join(format!("tree-v2-{}.coverage-v5", "b".repeat(64)));
        let data = vec![3u8; MIN_PART + 9];
        save(&file, |w| w.write_all(&data)).unwrap();
        save(&orphan, |w| w.write_all(&data)).unwrap();
        let unknown = parts_dir(&orphan).join("unrelated.txt");
        fs::write(&unknown, b"keep").unwrap();
        fs::remove_file(&orphan).unwrap();
        let guard = lock(&dir, &AtomicBool::new(false)).unwrap();
        clean_orphans(&dir);
        assert_eq!(disk_bytes(&orphan), 0);
        assert!(unknown.exists());
        assert!(file.exists());
        assert!(disk_bytes(&file) > 0);
        drop(guard);
        assert_eq!(read(&file, &AtomicBool::new(false)).unwrap(), data);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bulk_chunking_preserves_every_legacy_boundary_across_write_splits() {
        let owned = fixture();
        let file = owned.join("tree.coverage-v5");
        let cancel = AtomicBool::new(false);
        // Reference exactly reproduces the old bytewise boundary logic.
        fn reference(bytes: &[u8]) -> Manifest {
            let mut parts = Vec::new();
            let mut hash = 0u64;
            let mut start = 0;
            for (i, &b) in bytes.iter().enumerate() {
                hash = (hash << 1).wrapping_add(GEAR[b as usize]);
                let len = i + 1 - start;
                if len == MAX_PART || (len >= MIN_PART && hash & MASK == 0) {
                    parts.push(Part {
                        len: len as u32,
                        digest: digest(&bytes[start..i + 1]),
                    });
                    start = i + 1;
                    hash = 0;
                }
            }
            if start < bytes.len() {
                parts.push(Part {
                    len: (bytes.len() - start) as u32,
                    digest: digest(&bytes[start..]),
                });
            }
            Manifest {
                len: bytes.len(),
                parts,
            }
        }
        let mut x = 0x1289abcd_u64;
        let mut data = vec![0; MAX_PART * 5 + MIN_PART + 17];
        for b in &mut data {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        for bytes in [
            &data[..],
            &data[..MIN_PART - 1],
            &data[..MIN_PART],
            &data[..MAX_PART + 1],
        ] {
            let expected = reference(bytes);
            for size in [17, 63, 64, MIN_PART - 1, 64 * 1024, MAX_PART + 9] {
                save(&file, |w| {
                    for part in bytes.chunks(size) {
                        w.write_all(part)?;
                    }
                    Ok(())
                })
                .unwrap();
                assert_eq!(
                    Manifest::decode(&fs::read(&file).unwrap()).unwrap(),
                    expected,
                    "write size {size}"
                );
                assert_eq!(read(&file, &cancel).unwrap(), bytes);
            }
        }
        fs::remove_dir_all(owned).unwrap();
    }
    #[test]
    fn streaming_reader_reuses_buffer_and_poisoned_parts_cannot_be_skipped() {
        let owned = fixture();
        let file = owned.join("tree.coverage-v5");
        let cancel = AtomicBool::new(false);
        // Repeated bytes form equal-size chunks. Supply a valid payload CRC.
        let mut data = vec![b'a'; MAX_PART * 3];
        let crc = crc32fast::hash(&data);
        data.extend_from_slice(&crc.to_le_bytes());
        save(&file, |w| w.write_all(&data)).unwrap();
        let manifest = Manifest::decode(&fs::read(&file).unwrap()).unwrap();
        assert!(manifest.parts.len() >= 2);
        {
            let mut reader = PayloadReader::open(&file, &cancel).unwrap();
            let first = manifest.parts[0].len as usize;
            let mut bytes = vec![0u8; first];
            reader.read_exact(&mut bytes).unwrap();
            assert_eq!(bytes, data[..first]);
            let buffer = reader.current.get_ref().as_ptr();
            let capacity = reader.current.get_ref().capacity();
            // Name starts at the chunk boundary; decode directly into Arc.
            let name = reader.read_name(8).unwrap();
            assert_eq!(&*name, "aaaaaaaa");
            if manifest.parts[1].len as usize <= capacity {
                assert_eq!(reader.current.get_ref().as_ptr(), buffer);
            }
            let mut rest = vec![0u8; data.len() - 4 - first - 8];
            reader.read_exact(&mut rest).unwrap();
            assert_eq!(rest, data[first + 8..data.len() - 4]);
            reader.finish_crc().unwrap();
        }
        // Corruption must not advance to later parts even if the caller
        // retries a read or asks for a directly borrowed name.
        let part = &manifest.parts[0];
        let path = parts_dir(&file).join(hex_name(&part.digest));
        let mut corrupt = fs::read(&path).unwrap();
        corrupt[0] ^= 1;
        fs::write(&path, corrupt).unwrap();
        {
            let mut reader = PayloadReader::open(&file, &cancel).unwrap();
            assert!(reader.read(&mut [0; 1]).is_err());
            assert!(reader.read(&mut [0; 1]).is_err());
            assert!(reader.read_name(1).is_none());
            assert!(reader.finish_crc().is_none());
        }
        fs::remove_dir_all(owned).unwrap();
    }

    #[test]
    fn direct_prior_parts_match_regular_chunker_through_edits_and_eof() {
        let owned = fixture();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(owned.clone());
        let paths = [
            owned.join("regular.coverage-v5"),
            owned.join("direct.coverage-v5"),
        ];
        let cancel = AtomicBool::new(false);
        let mut x = 0x12345678u64;
        let mut data = vec![0; 4 * 1024 * 1024 + 121];
        for b in &mut data {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        let write = |bytes: &[u8], split: usize| {
            let mut result = Vec::new();
            for (mode, path) in paths.iter().enumerate() {
                result.push(
                    save_indexed_using(
                        path,
                        |w| {
                            for piece in bytes.chunks(split) {
                                w.write_all(piece)?;
                            }
                            Ok(None)
                        },
                        mode == 1,
                    )
                    .unwrap(),
                );
                assert_eq!(read(path, &cancel).unwrap(), bytes);
            }
            assert_eq!(fs::read(&paths[0]).unwrap(), fs::read(&paths[1]).unwrap());
            assert_eq!(result[0].bytes, result[1].bytes);
            assert_eq!(result[0].reused, result[1].reused);
            assert_eq!(result[0].manifest_changed, result[1].manifest_changed);
            result.pop().unwrap()
        };
        let initial = write(&data, 64 * 1024);
        let noop = write(&data, 173);
        assert_eq!(noop.direct_reused, initial.parts - 1);
        let manifest = Manifest::decode(&fs::read(&paths[1]).unwrap()).unwrap();
        let boundary = manifest.parts[0].len as usize;
        // A mismatch after several previously consumed writes must replay
        // their matching prefix, then resume at a later matching part.
        data[boundary + 70_000] ^= 7;
        let edited = write(&data, 4093);
        assert!(edited.direct_reused > 1, "{edited:?}");
        data.splice(boundary / 2..boundary / 2, b"insertion".iter().copied());
        assert!(write(&data, 65537).direct_reused > 0);
        data.drain(110_000..110_037);
        write(&data, 17_003);
        // EOF inside a candidate, then extension of the short final part.
        let prior = Manifest::decode(&fs::read(&paths[1]).unwrap()).unwrap();
        data.truncate(prior.parts[0].len as usize / 2);
        write(&data, 1021);
        data.resize(2 * MAX_PART + 3, 0x5a);
        write(&data, 701);
        let prior = Manifest::decode(&fs::read(&paths[1]).unwrap()).unwrap();
        let first = prior.parts[0];
        // A poisoned prior chunk cannot be admitted directly. Both modes
        // must regenerate it and recover the exact same manifest/payload.
        for path in &paths {
            let p = parts_dir(path).join(hex_name(&first.digest));
            let mut damaged = fs::read(&p).unwrap();
            damaged[0] ^= 1;
            fs::write(p, damaged).unwrap();
        }
        assert!(write(&data, 503).bytes > 0);
        // Even a poisoned old part that is byte-identical to the new
        // input must not be reused under its now incorrect digest.
        let prior = Manifest::decode(&fs::read(&paths[1]).unwrap()).unwrap();
        let first = prior.parts[0];
        data[0] ^= 3;
        for path in &paths {
            let p = parts_dir(path).join(hex_name(&first.digest));
            fs::write(p, &data[..first.len as usize]).unwrap();
        }
        assert!(write(&data, 4096).bytes > 0);
        let prior = Manifest::decode(&fs::read(&paths[1]).unwrap()).unwrap();
        assert_ne!(prior.parts[0].digest, first.digest);
    }

    #[test]
    fn changed_chunks_only_and_atomic_manifest_on_failed_save() {
        let owned = fixture();
        // Exercise the long part path with the real atomic replacement API.
        let dir = owned.join("nested-".repeat(15)).join("cache");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("tree.coverage-v5");
        let cancel = AtomicBool::new(false);
        let mut x = 1u64;
        let mut old = vec![0; 4 * 1024 * 1024];
        for b in &mut old {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        let first = save(&file, |w| w.write_all(&old)).unwrap();
        assert_eq!(first.bytes, old.len());
        assert!(first.parts > 8);
        let original = fs::read(&file).unwrap();
        assert_eq!(read(&file, &cancel).unwrap(), old);
        let noop = save(&file, |w| w.write_all(&old)).unwrap();
        assert_eq!(noop.bytes, 0);
        assert_eq!(noop.reused, first.parts);
        assert!(!noop.manifest_changed);
        assert!(
            save(&file, |w| {
                w.write_all(&old[..MAX_PART])?;
                Err(invalid())
            })
            .is_err()
        );
        assert_eq!(fs::read(&file).unwrap(), original);
        assert_eq!(read(&file, &cancel).unwrap(), old);
        let mut changed = old.clone();
        changed.splice(200_000..200_000, b"inserted-path".iter().copied());
        let delta = save(&file, |w| w.write_all(&changed)).unwrap();
        assert!(delta.bytes < changed.len() / 3, "{delta:?}");
        assert!(delta.reused > 5);
        assert_eq!(read(&file, &cancel).unwrap(), changed);
        let manifest = Manifest::decode(&fs::read(&file).unwrap()).unwrap();
        let p = parts_dir(&file).join(hex_name(&manifest.parts[0].digest));
        let mut damaged = fs::read(&p).unwrap();
        damaged[0] ^= 1;
        fs::write(&p, damaged).unwrap();
        assert!(read(&file, &cancel).is_none());
        assert!(save(&file, |w| w.write_all(&changed)).unwrap().bytes > 0);
        assert_eq!(read(&file, &cancel).unwrap(), changed);
        cancel.store(true, Ordering::Relaxed);
        assert!(read(&file, &cancel).is_none());
        eprintln!(
            "F10_CHUNK_WRITE total={} changed={} reused={}/{}",
            changed.len(),
            delta.bytes,
            delta.reused,
            delta.parts
        );
        fs::remove_dir_all(owned).unwrap();
    }
}
