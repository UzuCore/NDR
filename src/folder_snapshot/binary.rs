//! Bounded binary coverage envelope. The logical v3 coverage schema and
//! all filesystem admission rules remain in the parent module. Counts are
//! validated before allocation, and the complete envelope has a CRC32.
use super::*;
use std::io::{self, Write};

pub(super) const MAGIC: &[u8; 8] = b"NDRFTV4\0";
const MAX_STRING: usize = 256 * 1024;

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid folder coverage encoding",
    )
}

// Checksum buffered blocks rather than every one-byte flag or integer.
// The checksum still covers the exact original v4 body and no footer.
struct ChecksumWriter<W> {
    inner: W,
    crc: crc32fast::Hasher,
}
impl<W: Write> Write for ChecksumWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(bytes)?;
        self.crc.update(&bytes[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
struct Encoder<W: Write> {
    writer: io::BufWriter<ChecksumWriter<W>>,
    position: usize,
}
impl<W: Write> Encoder<W> {
    fn bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.writer.write_all(bytes)?;
        self.position = self.position.checked_add(bytes.len()).ok_or_else(invalid)?;
        Ok(())
    }
    fn byte(&mut self, value: u8) -> io::Result<()> {
        self.bytes(&[value])
    }
    fn u32(&mut self, value: u32) -> io::Result<()> {
        self.bytes(&value.to_le_bytes())
    }
    fn u64(&mut self, value: u64) -> io::Result<()> {
        self.bytes(&value.to_le_bytes())
    }
    fn count(&mut self, value: usize, max: usize) -> io::Result<()> {
        if value > max {
            return Err(invalid());
        }
        self.u32(u32::try_from(value).map_err(|_| invalid())?)
    }
    fn text(&mut self, text: &str) -> io::Result<()> {
        self.count(text.len(), MAX_STRING)?;
        self.bytes(text.as_bytes())
    }
    fn path(&mut self, path: &Path) -> io::Result<()> {
        self.text(path.to_str().ok_or_else(invalid)?)
    }
    fn optional<T>(
        &mut self,
        value: Option<T>,
        write: impl FnOnce(&mut Self, T) -> io::Result<()>,
    ) -> io::Result<()> {
        self.byte(u8::from(value.is_some()))?;
        if let Some(value) = value {
            write(self, value)?;
        }
        Ok(())
    }
    fn identity(&mut self, id: folder_journal::Identity) -> io::Result<()> {
        self.u32(id.0)?;
        self.u64(id.1)?;
        self.u64(id.2)
    }
    fn finish(self) -> io::Result<()> {
        let mut checked = self.writer.into_inner().map_err(|e| e.into_error())?;
        checked
            .inner
            .write_all(&checked.crc.finalize().to_le_bytes())?;
        checked.inner.flush()
    }
}

#[cfg(test)]
pub(super) fn write(writer: impl Write, data: &DiskView<'_>, limit: usize) -> io::Result<()> {
    write_iter(
        writer,
        data,
        data.lines.len(),
        data.lines.iter().copied(),
        limit,
        None,
    )
}

/// Stream the immutable preorder from existing copy-on-write pages.
/// Retain the exact v4 byte format so unchanged v5 chunks remain reusable.
pub(super) fn write_tree(
    writer: impl Write,
    data: &DiskView<'_>,
    tree: &Tree,
    count: usize,
    limit: usize,
) -> io::Result<()> {
    let lines = std::iter::successors(tree.root, |&id| tree.next_any(id)).map(|id| {
        let item = &tree.items[id];
        (item.expanded, item.level, item.name.as_ref())
    });
    write_iter(writer, data, count, lines, limit, None)
}

/// Memoize only exact immutable item pages. A weak page reference never
/// keeps an old tree alive, and expansion changes detach the actual page.
/// The long-lived writer owns one bounded cache; no global retention.
const MAX_WIRE_CACHE: usize = 4 * 1024 * 1024;
struct WireData {
    bytes: Vec<u8>,
    offsets: Vec<u32>,
    hashes: Vec<u32>,
}
impl WireData {
    fn cost(&self) -> usize {
        self.bytes.capacity() + (self.offsets.capacity() + self.hashes.capacity()) * 4
    }
    fn build(items: &[folder_tree::Item], budget: usize) -> Option<Self> {
        let total = items.iter().try_fold(0usize, |total, item| {
            if item.level > 99 || item.name.len() > MAX_STRING {
                return None;
            }
            total.checked_add(5 + item.name.len())
        })?;
        let overhead = items.len().checked_mul(8)?.checked_add(4)?;
        if total.checked_add(overhead)? > budget || total > 512 * 1024 {
            return None;
        }
        let mut bytes = Vec::with_capacity(total);
        let mut offsets = Vec::with_capacity(items.len() + 1);
        let mut hashes = Vec::with_capacity(items.len());
        for item in items {
            offsets.push(bytes.len() as u32);
            bytes.push(item.level as u8 | if item.expanded { 0x80 } else { 0 });
            bytes.extend_from_slice(&(item.name.len() as u32).to_le_bytes());
            bytes.extend_from_slice(item.name.as_bytes());
            hashes.push(projection::name_hash(&item.name));
        }
        offsets.push(bytes.len() as u32);
        let data = Self {
            bytes,
            offsets,
            hashes,
        };
        (data.cost() <= budget).then_some(data)
    }
    fn record(&self, slot: usize) -> Option<(&[u8], u32)> {
        let a = *self.offsets.get(slot)? as usize;
        let b = *self.offsets.get(slot + 1)? as usize;
        Some((self.bytes.get(a..b)?, *self.hashes.get(slot)?))
    }
}
struct WireEntry {
    source: std::sync::Weak<Vec<folder_tree::Item>>,
    data: Option<WireData>,
}
#[derive(Default)]
pub(super) struct PageWireCache {
    root: PathBuf,
    entries: Vec<Option<WireEntry>>,
    bytes: usize,
    #[cfg(test)]
    built_pages: usize,
    #[cfg(test)]
    reused_records: usize,
}
impl PageWireCache {
    fn begin(&mut self, root: &Path, tree: &Tree) {
        if self.root != root {
            self.entries.clear();
            self.root = root.to_owned();
        }
        for (page, entry) in self.entries.iter_mut().enumerate() {
            if entry.as_ref().is_some_and(|e| {
                // Skipped pages may now fit after old entries were retired.
                e.data.is_none()
                    || tree
                        .items
                        .wire_page_at(page)
                        .is_none_or(|current| e.source.as_ptr() != Arc::as_ptr(current))
            }) {
                *entry = None;
            }
        }
        self.bytes = self
            .entries
            .iter()
            .flatten()
            .filter_map(|e| e.data.as_ref())
            .map(WireData::cost)
            .sum();
        #[cfg(test)]
        {
            self.built_pages = 0;
            self.reused_records = 0;
        }
    }
    fn record(&mut self, tree: &Tree, id: usize) -> Option<(&[u8], u32)> {
        let (page, slot, current) = tree.items.wire_page(id)?;
        if page >= self.entries.len() {
            self.entries.resize_with(page + 1, || None);
        }
        let entry = &mut self.entries[page];
        if entry
            .as_ref()
            .is_none_or(|e| e.source.as_ptr() != Arc::as_ptr(current))
        {
            if let Some(old) = entry.take().and_then(|e| e.data) {
                self.bytes = self.bytes.saturating_sub(old.cost());
            }
            let data = WireData::build(current, MAX_WIRE_CACHE.saturating_sub(self.bytes));
            if let Some(data) = &data {
                self.bytes += data.cost();
                #[cfg(test)]
                {
                    self.built_pages += 1;
                }
            }
            *entry = Some(WireEntry {
                source: Arc::downgrade(current),
                data,
            });
        } else {
            #[cfg(test)]
            {
                if entry.as_ref().is_some_and(|e| e.data.is_some()) {
                    self.reused_records += 1;
                }
            }
        }
        entry.as_ref()?.data.as_ref()?.record(slot)
    }
}

// Cache the stable child-membership body, not the changing preorder ID
// or parent metadata. Small/empty lists use the packed streaming path.
// Weak identities prevent address reuse and do not retain old child lists.
const MAX_PROOF_WIRE: usize = 2 * 1024 * 1024;
const MAX_PROOF_WIRE_ENTRIES: usize = 4096;
struct ProofWireEntry {
    source: std::sync::Weak<Vec<(String, u32)>>,
    bytes: Vec<u8>,
}
#[derive(Default)]
pub(super) struct ProofWireCache {
    root: PathBuf,
    entries: HashMap<usize, ProofWireEntry>,
    bytes: usize,
    #[cfg(test)]
    built: usize,
    #[cfg(test)]
    reused: usize,
}
impl ProofWireCache {
    fn begin(&mut self, root: &Path) {
        if self.root != root {
            self.entries.clear();
            self.root = root.to_owned();
        } else {
            self.entries
                .retain(|_, entry| entry.source.strong_count() != 0);
        }
        self.bytes = self
            .entries
            .values()
            .map(|entry| entry.bytes.capacity())
            .sum();
        #[cfg(test)]
        {
            self.built = 0;
            self.reused = 0;
        }
    }

    fn child_bytes(&mut self, children: &Arc<Vec<(String, u32)>>) -> Option<&[u8]> {
        if children.len() < 4 || children.len() > MAX_NODES {
            return None;
        }
        let key = Arc::as_ptr(children) as usize;
        if self.entries.contains_key(&key) {
            // A matching allocation is immutable while a weak identity
            // exists: Arc::make_mut must detach before any mutation.
            #[cfg(test)]
            {
                self.reused += 1;
            }
            return self.entries.get(&key).map(|entry| entry.bytes.as_slice());
        }
        if self.entries.len() >= MAX_PROOF_WIRE_ENTRIES || self.bytes >= MAX_PROOF_WIRE {
            return None;
        }
        let len = children.iter().try_fold(0usize, |sum, (name, _)| {
            if name.len() > MAX_STRING {
                return None;
            }
            sum.checked_add(8 + name.len())
        })?;
        if len > 256 * 1024 || len > MAX_PROOF_WIRE.saturating_sub(self.bytes) {
            return None;
        }
        let mut bytes = Vec::with_capacity(len);
        for (name, attrs) in children.iter() {
            bytes.extend_from_slice(&(name.len() as u32).to_le_bytes());
            bytes.extend_from_slice(name.as_bytes());
            bytes.extend_from_slice(&attrs.to_le_bytes());
        }
        if bytes.capacity() > MAX_PROOF_WIRE.saturating_sub(self.bytes) {
            return None;
        }
        self.bytes += bytes.capacity();
        #[cfg(test)]
        {
            self.built += 1;
        }
        Some(
            self.entries
                .entry(key)
                .or_insert_with(|| ProofWireEntry {
                    source: Arc::downgrade(children),
                    bytes,
                })
                .bytes
                .as_slice(),
        )
    }
}

pub(super) fn write_tree_indexed(
    writer: impl Write,
    data: &DiskView<'_>,
    tree: &Tree,
    count: usize,
    limit: usize,
    cache: Option<&mut PageWireCache>,
    mut proofs: Option<&mut ProofWireCache>,
) -> io::Result<Option<projection::Index>> {
    let mut index = (count >= projection::MIN_NODES).then(|| projection::Builder::new(count));
    if let Some(proofs) = proofs.as_deref_mut() {
        proofs.begin(data.root);
    }
    if let Some(cache) = cache {
        cache.begin(data.root, tree);
        write_payload(writer, data, count, limit, proofs, |out| {
            let mut written = 0;
            let mut at = tree.root;
            while let Some(id) = at {
                let item = &tree.items[id];
                if item.level > 99 || written >= count {
                    return Err(invalid());
                }
                if let Some((bytes, hash)) = cache.record(tree, id) {
                    if let Some(index) = index.as_mut() {
                        index.record_hash(item.level, hash, out.position);
                    }
                    out.bytes(bytes)?;
                } else {
                    if let Some(index) = index.as_mut() {
                        index.record(item.level, &item.name, out.position);
                    }
                    out.byte(item.level as u8 | if item.expanded { 0x80 } else { 0 })?;
                    out.text(&item.name)?;
                }
                written += 1;
                at = tree.next_any(id);
            }
            if written != count {
                return Err(invalid());
            }
            Ok(())
        })?;
    } else {
        let lines = std::iter::successors(tree.root, |&id| tree.next_any(id)).map(|id| {
            let item = &tree.items[id];
            (item.expanded, item.level, item.name.as_ref())
        });
        write_iter_with_proofs(writer, data, count, lines, limit, index.as_mut(), proofs)?;
    }
    Ok(index.map(projection::Builder::finish))
}

fn write_iter<'a>(
    writer: impl Write,
    data: &DiskView<'_>,
    line_count: usize,
    lines: impl Iterator<Item = (bool, usize, &'a str)>,
    limit: usize,
    index: Option<&mut projection::Builder>,
) -> io::Result<()> {
    write_iter_with_proofs(writer, data, line_count, lines, limit, index, None)
}

fn write_iter_with_proofs<'a>(
    writer: impl Write,
    data: &DiskView<'_>,
    line_count: usize,
    lines: impl Iterator<Item = (bool, usize, &'a str)>,
    limit: usize,
    mut index: Option<&mut projection::Builder>,
    proofs: Option<&mut ProofWireCache>,
) -> io::Result<()> {
    write_payload(writer, data, line_count, limit, proofs, |out| {
        let mut written = 0;
        for (expanded, level, name) in lines {
            if level > 99 || written >= line_count {
                return Err(invalid());
            }
            if let Some(index) = index.as_deref_mut() {
                index.record(level, name, out.position);
            }
            out.byte(level as u8 | if expanded { 0x80 } else { 0 })?;
            out.text(name)?;
            written += 1;
        }
        if written != line_count {
            return Err(invalid());
        }
        Ok(())
    })
}

fn write_payload<W: Write>(
    writer: W,
    data: &DiskView<'_>,
    line_count: usize,
    limit: usize,
    mut proofs: Option<&mut ProofWireCache>,
    records: impl FnOnce(&mut Encoder<LimitedWrite<W>>) -> io::Result<()>,
) -> io::Result<()> {
    let mut out = Encoder {
        position: 0,
        writer: io::BufWriter::with_capacity(
            64 * 1024,
            ChecksumWriter {
                inner: LimitedWrite {
                    inner: writer,
                    remaining: limit.min(MAX_BYTES),
                },
                crc: crc32fast::Hasher::new(),
            },
        ),
    };
    out.bytes(MAGIC)?;
    out.u32(data.version)?;
    out.path(data.root)?;
    out.optional(data.serial, Encoder::u32)?;
    out.byte(u8::from(data.show_hidden))?;
    out.count(data.excluded.len(), MAX_NODES)?;
    for rule in &data.excluded {
        out.text(rule)?;
    }
    out.optional(data.max_level, |out, n| out.u64(n as u64))?;
    out.optional(data.root_identity, Encoder::identity)?;
    out.optional(data.cursor, |out, cursor| {
        out.text(&cursor.volume)?;
        out.u32(cursor.volume_serial)?;
        out.u64(cursor.journal_id)?;
        out.bytes(&cursor.next_usn.to_le_bytes())?;
        out.identity(cursor.root_identity)
    })?;
    out.byte(u8::from(data.complete))?;
    out.byte(u8::from(data.legacy_privileged_index))?;
    // The topology, coverage and proof sections are independently bounded.
    out.count(line_count, MAX_NODES)?;
    records(&mut out)?;
    out.count(data.known.len(), MAX_COVERED_PARENTS)?;
    // One buffered write per block instead of per scalar ID.
    let mut block = [0u8; 4096];
    for ids in data.known.chunks(block.len() / 4) {
        for (&id, bytes) in ids.iter().zip(block.chunks_exact_mut(4)) {
            if id > MAX_NODES {
                return Err(invalid());
            }
            bytes.copy_from_slice(&(id as u32).to_le_bytes());
        }
        out.bytes(&block[..ids.len() * 4])?;
    }
    out.count(data.stamps.len(), MAX_PARENTS)?;
    for &(id, stamp) in &data.stamps {
        out.bytes(&proof_header(id, stamp)?)?;
        if let Some(bytes) = proofs
            .as_deref_mut()
            .and_then(|cache| cache.child_bytes(&stamp.children))
        {
            out.bytes(bytes)?;
        } else {
            for (name, attrs) in stamp.children.iter() {
                out.text(name)?;
                out.u32(*attrs)?;
            }
        }
    }
    out.finish()
}

// Exact legacy v4 proof prefix: ID, volume/file/creation identity,
// modification time, attributes, and child count (40 bytes total).
fn proof_header(id: usize, stamp: &Stamp) -> io::Result<[u8; 40]> {
    if id > MAX_NODES || stamp.children.len() > MAX_NODES {
        return Err(invalid());
    }
    let parent = &stamp.parent;
    let mut bytes = [0; 40];
    bytes[0..4].copy_from_slice(&(id as u32).to_le_bytes());
    bytes[4..8].copy_from_slice(&parent.identity.0.to_le_bytes());
    bytes[8..16].copy_from_slice(&parent.identity.1.to_le_bytes());
    bytes[16..24].copy_from_slice(&parent.identity.2.to_le_bytes());
    bytes[24..32].copy_from_slice(&parent.modified.to_le_bytes());
    bytes[32..36].copy_from_slice(&parent.attributes.to_le_bytes());
    bytes[36..40].copy_from_slice(&(stamp.children.len() as u32).to_le_bytes());
    Ok(bytes)
}

enum Source<'a> {
    Slice(&'a [u8]),
    Segmented(chunks::PayloadReader<'a>),
}
struct Decoder<'a> {
    source: Source<'a>,
    remaining: usize,
    cancel: &'a AtomicBool,
}
impl<'a> Decoder<'a> {
    fn read_exact(&mut self, buf: &mut [u8]) -> Option<()> {
        self.remaining = self.remaining.checked_sub(buf.len())?;
        match &mut self.source {
            Source::Slice(bytes) => {
                let (head, tail) = bytes.split_at_checked(buf.len())?;
                buf.copy_from_slice(head);
                *bytes = tail;
            }
            Source::Segmented(reader) => reader.read_exact(buf).ok()?,
        }
        Some(())
    }
    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        let mut buf = [0; N];
        self.read_exact(&mut buf)?;
        Some(buf)
    }
    fn byte(&mut self) -> Option<u8> {
        Some(self.array::<1>()?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.array()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.array()?))
    }
    fn flag(&mut self) -> Option<bool> {
        match self.byte()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
    fn count(&mut self, max: usize, min_bytes: usize) -> Option<usize> {
        let n = self.u32()? as usize;
        (n <= max && n.checked_mul(min_bytes)? <= self.remaining).then_some(n)
    }
    fn text(&mut self) -> Option<String> {
        let len = self.count(MAX_STRING, 1)?;
        match &mut self.source {
            Source::Slice(bytes) => {
                let (head, tail) = bytes.split_at_checked(len)?;
                self.remaining = self.remaining.checked_sub(len)?;
                *bytes = tail;
                Some(std::str::from_utf8(head).ok()?.to_owned())
            }
            Source::Segmented(_) => {
                let mut bytes = vec![0; len];
                self.read_exact(&mut bytes)?;
                String::from_utf8(bytes).ok()
            }
        }
    }
    fn name(&mut self) -> Option<Arc<str>> {
        let len = self.count(MAX_STRING, 1)?;
        self.remaining = self.remaining.checked_sub(len)?;
        match &mut self.source {
            Source::Slice(bytes) => {
                let (head, tail) = bytes.split_at_checked(len)?;
                *bytes = tail;
                Some(Arc::from(std::str::from_utf8(head).ok()?))
            }
            Source::Segmented(reader) => reader.read_name(len),
        }
    }
    fn path(&mut self) -> Option<PathBuf> {
        Some(PathBuf::from(self.text()?))
    }
    fn optional<T>(&mut self, read: impl FnOnce(&mut Self) -> Option<T>) -> Option<Option<T>> {
        if self.flag()? {
            Some(Some(read(self)?))
        } else {
            Some(None)
        }
    }
    fn identity(&mut self) -> Option<folder_journal::Identity> {
        Some((self.u32()?, self.u64()?, self.u64()?))
    }
    fn vector<T>(
        &mut self,
        max: usize,
        min_bytes: usize,
        mut read: impl FnMut(&mut Self) -> Option<T>,
    ) -> Option<Vec<T>> {
        let len = self.count(max, min_bytes)?;
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            if i & 255 == 0 && self.cancel.load(Ordering::Relaxed) {
                return None;
            }
            out.push(read(self)?);
        }
        Some(out)
    }
}

pub(super) fn read_compatible(bytes: &[u8], cancel: &AtomicBool) -> Option<Disk> {
    if bytes.len() > MAX_BYTES || cancel.load(Ordering::Relaxed) {
        return None;
    }
    if !bytes.starts_with(MAGIC) {
        // v3 JSON compatibility, including the original retired-MFT flag.
        // A partially written binary envelope never becomes a JSON cache.
        if bytes.iter().copied().find(|b| !b.is_ascii_whitespace())? != b'{' {
            return None;
        }
        return serde_json::from_slice(bytes).ok();
    }
    let (body, checksum) = bytes.split_at_checked(bytes.len().checked_sub(4)?)?;
    if crc32fast::hash(body) != u32::from_le_bytes(checksum.try_into().ok()?) {
        return None;
    }
    let body = body.strip_prefix(MAGIC)?;
    let mut input = Decoder {
        source: Source::Slice(body),
        remaining: body.len(),
        cancel,
    };
    let mut disk = prefix(&mut input)?;
    let proofs = read_proofs(&mut input)?;
    if input.remaining != 0 || cancel.load(Ordering::Relaxed) {
        return None;
    }
    disk.stamps = paths_for_proofs(&disk.lines, &disk.known, proofs, cancel)?;
    Some(disk)
}

fn prefix_header(input: &mut Decoder<'_>) -> Option<Disk> {
    let version = input.u32()?;
    if version != VERSION {
        return None;
    }
    let root = input.path()?;
    let serial = input.optional(Decoder::u32)?;
    let show_hidden = input.flag()?;
    let excluded = input.vector(MAX_NODES, 4, Decoder::text)?;
    let max_level = input.optional(|input| usize::try_from(input.u64()?).ok())?;
    let root_identity = input.optional(Decoder::identity)?;
    let cursor = input.optional(|input| {
        Some(folder_journal::Cursor {
            volume: input.text()?,
            volume_serial: input.u32()?,
            journal_id: input.u64()?,
            next_usn: i64::from_le_bytes(input.array()?),
            root_identity: input.identity()?,
        })
    })?;
    let complete = input.flag()?;
    let legacy_privileged_index = input.flag()?;
    Some(Disk {
        version,
        root,
        serial,
        show_hidden,
        excluded,
        max_level,
        root_identity,
        cursor,
        lines: Vec::new(),
        known: Vec::new(),
        complete,
        stamps: Vec::new(),
        legacy_privileged_index,
    })
}
fn prefix(input: &mut Decoder<'_>) -> Option<Disk> {
    let mut data = prefix_header(input)?;
    let lines = input.vector(MAX_NODES, 5, |input| {
        let flags = input.byte()?;
        let level = usize::from(flags & 0x7f);
        if level > 99 {
            return None;
        }
        Some((flags & 0x80 != 0, level, input.text()?))
    })?;
    let known = read_known(input)?;
    data.lines = lines;
    data.known = known;
    Some(data)
}
fn read_known(input: &mut Decoder<'_>) -> Option<Vec<usize>> {
    let count = input.count(MAX_COVERED_PARENTS, 4)?;
    let mut known = Vec::with_capacity(count);
    let mut bytes = [0u8; 4096];
    while known.len() < count {
        if input.cancel.load(Ordering::Relaxed) {
            return None;
        }
        let n = (count - known.len()).min(bytes.len() / 4) * 4;
        input.read_exact(&mut bytes[..n])?;
        known.extend(
            bytes[..n]
                .chunks_exact(4)
                .map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize),
        );
    }
    Some(known)
}

fn read_proof(input: &mut Decoder<'_>, proof_budget: &mut usize) -> Option<(usize, Stamp)> {
    let header = input.array::<40>()?;
    let u32_at = |start: usize| u32::from_le_bytes(header[start..start + 4].try_into().unwrap());
    let u64_at = |start: usize| u64::from_le_bytes(header[start..start + 8].try_into().unwrap());
    let id = u32_at(0) as usize;
    if id > MAX_NODES {
        return None;
    }
    let parent = MetadataStamp {
        identity: (u32_at(4), u64_at(8), u64_at(16)),
        modified: u64_at(24),
        attributes: u32_at(32),
    };
    let allowance = MAX_STAMP_BYTES.min(*proof_budget);
    let mut child_budget = allowance;
    let max_children = child_budget / std::mem::size_of::<(String, u32)>();
    let count = u32_at(36) as usize;
    if count > max_children || count.checked_mul(8)? > input.remaining {
        return None;
    }
    let mut children = Vec::with_capacity(count);
    for i in 0..count {
        if i & 255 == 0 && input.cancel.load(Ordering::Relaxed) {
            return None;
        }
        let name = input.text()?;
        child_budget =
            child_budget.checked_sub(std::mem::size_of::<(String, u32)>() + name.len())?;
        children.push((name, input.u32()?));
    }
    *proof_budget = proof_budget.checked_sub(allowance - child_budget + 128)?;
    Some((
        id,
        Stamp {
            parent,
            children: shared_children::owned(children),
        },
    ))
}

fn read_proofs(input: &mut Decoder<'_>) -> Option<Vec<(usize, Stamp)>> {
    let mut proof_budget = MAX_PROOF_BYTES;
    input.vector(MAX_PARENTS, 40, |input| {
        read_proof(input, &mut proof_budget)
    })
}

/// The v5 decoder already owns validated topology records. Reconstruct
/// each proof path and insert into its final shard as the proof arrives,
/// instead of retaining two proof vectors and hashing paths in a third pass.
fn read_proof_state(
    input: &mut Decoder<'_>,
    data: &Disk,
    tree: &Tree,
    identity: Option<folder_journal::Identity>,
    root: &Path,
    cancel: &AtomicBool,
) -> Option<State> {
    let count = input.count(MAX_PARENTS, 40)?;
    let mut state = State {
        root_identity: identity,
        cursor: data.cursor.clone(),
        ..Default::default()
    };
    if count == 0 {
        return Some(state);
    }
    let mut proof_budget = MAX_PROOF_BYTES;
    let mut path_budget = MAX_PROOF_BYTES;
    let mut covered = data.known.iter().copied().peekable();
    let mut items = tree.items.iter().enumerate();
    let mut cursor = ProofPath::default();
    let mut previous = None;
    for n in 0..count {
        if n & 255 == 0 && cancel.load(Ordering::Relaxed) {
            return None;
        }
        let (id, stamp) = read_proof(input, &mut proof_budget)?;
        if previous.is_some_and(|old| id <= old) || id >= tree.items.len() {
            return None;
        }
        previous = Some(id);
        while covered.peek().is_some_and(|&candidate| candidate < id) {
            covered.next();
        }
        if covered.next() != Some(id) {
            return None;
        }
        loop {
            let (node, item) = items.next()?;
            if node & 255 == 0 && cancel.load(Ordering::Relaxed) {
                return None;
            }
            cursor.advance(node, item.level, &item.name)?;
            if node == id {
                break;
            }
            if node > id {
                return None;
            }
        }
        if !cursor.path.starts_with(root)
            || stamp
                .children
                .iter()
                .any(|(name, _)| !valid_child_name(name))
        {
            return None;
        }
        let cost = stamp_bytes(&cursor.path, &stamp);
        if cost > MAX_STAMP_BYTES {
            return None;
        }
        path_budget = path_budget.checked_sub(cost)?;
        if !state.record_new_with_cost(cursor.path.clone(), stamp, cost) {
            return None;
        }
    }
    // Preserve the original decoder's full path length/structure admission
    // even when no proof is attached to the final topology records.
    for (node, item) in items {
        if node & 255 == 0 && cancel.load(Ordering::Relaxed) {
            return None;
        }
        cursor.advance(node, item.level, &item.name)?;
    }
    (!cancel.load(Ordering::Relaxed)).then_some(state)
}

fn valid_child_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['\\', '/', ':', '\0'])
}
#[derive(Default)]
struct ProofPath {
    path: PathBuf,
    previous_level: usize,
}
impl ProofPath {
    fn advance(&mut self, id: usize, level: usize, name: &str) -> Option<()> {
        if id == 0 {
            if level != 0 || name.is_empty() {
                return None;
            }
            self.path = PathBuf::from(name);
            if (name.contains(':') || name.starts_with(['/', '\\'])) && !name.ends_with('\\') {
                self.path.as_mut_os_string().push("\\");
            }
        } else {
            if level == 0 || level > self.previous_level + 1 || !valid_child_name(name) {
                return None;
            }
            if level <= self.previous_level {
                for _ in level..=self.previous_level {
                    if !self.path.pop() {
                        return None;
                    }
                }
            }
            self.path.push(name);
            if self.path.as_os_str().len() > MAX_STRING {
                return None;
            }
            self.previous_level = level;
        }
        Some(())
    }
}

/// Read only the selected path and its immediate children from the current
/// generation. This is a UI hint, never verified membership or coverage.
/// The normal full decoder must still validate every part, CRC and proof.
pub(super) fn preview_segmented(
    path: &Path,
    root: &Path,
    target: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
) -> Option<Tree> {
    let (index, mut reader) = chunks::ProjectionReader::open(path, cancel)?;
    let first = index.row(0)?.offset as usize;
    // Limit even pathological settings headers. Fall back to full decoding.
    if first > 1024 * 1024 {
        return None;
    }
    let mut header = vec![0; first];
    reader.read_at(0, &mut header)?;
    let bytes = header.strip_prefix(MAGIC)?;
    let mut input = Decoder {
        source: Source::Slice(bytes),
        remaining: bytes.len(),
        cancel,
    };
    let data = prefix_header(&mut input)?;
    let identity = validate_header(&data, root, options, cancel)?;
    if identity.is_none()
        || data.root_identity != identity
        || !crate::native::direct_disk_hint(root)
    {
        return None;
    }
    let count = input.u32()? as usize;
    if count != index.count || input.remaining != 0 {
        return None;
    }
    let mut records = Vec::new();
    let mut parent = 0usize;
    let root_record = projection_record(&index, &mut reader, root, 0, 0)?;
    records.push((true, 0, root_record.2));
    let components = target.strip_prefix(root).ok()?.components();
    for component in components {
        let std::path::Component::Normal(component) = component else {
            return None;
        };
        let name = component.to_str()?;
        let hash = projection::name_hash(name);
        let depth = records.len();
        let parent_row = index.row(parent)?;
        let end = parent_row.end as usize;
        let mut child = parent + 1;
        let mut found = None;
        let mut previous_offset = parent_row.offset;
        while child < end {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let row = index.row(child)?;
            if row.end as usize > end || row.offset <= previous_offset {
                return None;
            }
            previous_offset = row.offset;
            if row.name_hash == hash {
                let record = projection_record(&index, &mut reader, root, child, depth)?;
                if record.2.to_lowercase() == name.to_lowercase() {
                    if found.is_some() {
                        return None;
                    }
                    found = Some((child, record.2));
                }
            }
            child = row.end as usize;
        }
        let (id, name) = found?;
        records.push((true, depth, name));
        parent = id;
    }
    let depth = records.len();
    let parent_row = index.row(parent)?;
    let end = parent_row.end as usize;
    let mut child = parent + 1;
    let mut previous_offset = parent_row.offset;
    while child < end {
        let row = index.row(child)?;
        if row.end as usize > end || row.offset <= previous_offset {
            return None;
        }
        previous_offset = row.offset;
        if records.len() >= projection::MAX_PREVIEW_NODES {
            return None;
        }
        let record = projection_record(&index, &mut reader, root, child, depth)?;
        records.push(record);
        child = row.end as usize;
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let count = records.len();
    Tree::from_cache_iter(records.into_iter().map(Some), count)
}
fn projection_record(
    index: &projection::View,
    reader: &mut chunks::ProjectionReader<'_>,
    root: &Path,
    id: usize,
    depth: usize,
) -> Option<(bool, usize, Arc<str>)> {
    let row = index.row(id)?;
    let mut prefix = [0u8; 5];
    let offset = row.offset as usize;
    reader.read_at(offset, &mut prefix)?;
    let level = usize::from(prefix[0] & 0x7f);
    let len = u32::from_le_bytes(prefix[1..].try_into().ok()?) as usize;
    if len == 0 || len > MAX_STRING || level != depth {
        return None;
    }
    let end = offset.checked_add(5)?.checked_add(len)?;
    if id + 1 < index.count && index.row(id + 1)?.offset as usize != end {
        return None;
    }
    let mut bytes = vec![0; len];
    reader.read_at(offset + 5, &mut bytes)?;
    let name = std::str::from_utf8(&bytes).ok()?;
    if !valid_cache_name(root, id, level, name) || projection::name_hash(name) != row.name_hash {
        return None;
    }
    Some((prefix[0] & 0x80 != 0, level, Arc::from(name)))
}

/// Read and validate topology before allocating the proof table. The hint
/// is UI-only and must never authorize I/O. Tail corruption still rejects
/// the entire persisted generation and forces the ordinary fresh scan.
pub(super) fn read_segmented(
    path: &Path,
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    mut hint: Option<&mut dyn FnMut(&Tree)>,
) -> Option<Restored> {
    let reader = chunks::PayloadReader::open(path, cancel)?;
    let remaining = reader.len().checked_sub(4)?;
    let mut input = Decoder {
        source: Source::Segmented(reader),
        remaining,
        cancel,
    };
    if input.array::<8>()? != *MAGIC {
        return None;
    }
    let mut data = prefix_header(&mut input)?;
    let identity = validate_header(&data, root, options, cancel)?;
    let count = input.count(MAX_NODES, 5)?;
    let records = (0..count).map(|i| {
        if i & 255 == 0 && cancel.load(Ordering::Relaxed) {
            return None;
        }
        let flags = input.byte()?;
        let level = usize::from(flags & 0x7f);
        let name = input.name()?;
        if !valid_cache_name(root, i, level, &name) {
            return None;
        }
        Some((flags & 0x80 != 0, level, name))
    });
    let tree = Tree::from_cache_iter(records, count)?;
    data.known = read_known(&mut input)?;
    validate_coverage(&data, &tree, options, cancel)?;
    let can_hint = data.root_identity.is_some() && crate::native::direct_disk_hint(root);
    if can_hint {
        if let Some(hint) = hint.as_mut() {
            hint(&tree);
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let state = read_proof_state(&mut input, &data, &tree, identity, root, cancel)?;
    if input.remaining != 0 {
        return None;
    }
    let Source::Segmented(reader) = input.source else {
        return None;
    };
    reader.finish_crc()?;
    let partial = (!data.complete).then(|| data.known.into_iter().collect());
    let restored = Restored {
        tree,
        partial,
        state,
    };
    if !can_hint {
        if let Some(hint) = hint.as_mut() {
            hint(&restored.tree);
        }
    }
    Some(restored)
}

// Proof keys are encoded as topology IDs rather than repeating every
// absolute path in the file. Validate the order and known-parent membership
// before rebuilding the paths used by the existing identity audit.
fn paths_for_proofs(
    lines: &[folder_tree::Line],
    known: &[usize],
    proofs: Vec<(usize, Stamp)>,
    cancel: &AtomicBool,
) -> Option<Vec<(PathBuf, Stamp)>> {
    paths_for_proof_names(
        lines.len(),
        lines.iter().map(|(_, level, name)| (*level, name.as_str())),
        known,
        proofs,
        cancel,
    )
}
fn paths_for_proof_names<'a>(
    line_count: usize,
    lines: impl Iterator<Item = (usize, &'a str)>,
    known: &[usize],
    proofs: Vec<(usize, Stamp)>,
    cancel: &AtomicBool,
) -> Option<Vec<(PathBuf, Stamp)>> {
    if proofs.is_empty() {
        return Some(Vec::new());
    }
    if !known.windows(2).all(|pair| pair[0] < pair[1])
        || !proofs.windows(2).all(|pair| pair[0].0 < pair[1].0)
    {
        return None;
    }
    let mut covered = known.iter().peekable();
    for (id, _) in &proofs {
        while covered.peek().is_some_and(|&&candidate| candidate < *id) {
            covered.next();
        }
        if *id >= line_count || covered.next().copied() != Some(*id) {
            return None;
        }
    }
    let mut cursor = ProofPath::default();
    let mut proofs = proofs.into_iter().peekable();
    let mut stamps = Vec::with_capacity(proofs.len());
    let mut remaining = MAX_PROOF_BYTES;
    for (id, (level, name)) in lines.enumerate() {
        if id & 255 == 0 && cancel.load(Ordering::Relaxed) {
            return None;
        }
        cursor.advance(id, level, name)?;
        if proofs.peek().is_some_and(|(next, _)| *next == id) {
            let (_, stamp) = proofs.next()?;
            let cost = stamp_bytes(&cursor.path, &stamp);
            if cost > MAX_STAMP_BYTES {
                return None;
            }
            remaining = remaining.checked_sub(cost)?;
            stamps.push((cursor.path.clone(), stamp));
            if proofs.peek().is_none() {
                break;
            }
        }
    }
    (proofs.peek().is_none() && !cancel.load(Ordering::Relaxed)).then_some(stamps)
}

#[cfg(test)]
pub(super) fn view(d: &Disk) -> DiskView<'_> {
    let tree = Tree::from_cache_lines(d.lines.clone()).expect("valid test topology");
    let proofs: HashMap<&Path, &Stamp> = d.stamps.iter().map(|(p, s)| (p.as_path(), s)).collect();
    let mut stamps = Vec::with_capacity(proofs.len());
    // Item IDs match line order, even if the legacy sibling order differed.
    tree.visit_paths(tree.root.unwrap(), |i, p| {
        if let Some(stamp) = proofs.get(p) {
            stamps.push((i, *stamp));
        }
        true
    });
    stamps.sort_unstable_by_key(|(id, _)| *id);
    assert_eq!(stamps.len(), d.stamps.len());
    DiskView {
        version: d.version,
        root: &d.root,
        serial: d.serial,
        show_hidden: d.show_hidden,
        excluded: d.excluded.clone(),
        max_level: d.max_level,
        root_identity: d.root_identity,
        cursor: d.cursor.as_ref(),
        lines: d
            .lines
            .iter()
            .map(|(expanded, level, name)| (*expanded, *level, name.as_str()))
            .collect(),
        known: d.known.clone(),
        complete: d.complete,
        stamps,
        legacy_privileged_index: d.legacy_privileged_index,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Disk {
        let root = PathBuf::from(r"C:\");
        let lines = vec![
            (true, 0, r"C:\".into()),
            (true, 1, "Alpha".into()),
            (false, 2, "\u{d55c}\u{ae00}".into()),
            (false, 1, "Beta".into()),
        ];
        let make = |index| Stamp {
            parent: MetadataStamp {
                identity: (7, index, 11),
                modified: 12,
                attributes: 0x10,
            },
            children: shared_children::owned(vec![("\u{d55c}\u{ae00}".into(), 0x10)]),
        };
        Disk {
            version: VERSION,
            root: root.clone(),
            serial: Some(7),
            show_hidden: false,
            excluded: vec![r"c:\skip".into()],
            max_level: Some(10),
            root_identity: Some((7, 1, 11)),
            cursor: Some(folder_journal::Cursor {
                volume: "sample".into(),
                volume_serial: 7,
                journal_id: 19,
                next_usn: -123,
                root_identity: (7, 1, 11),
            }),
            lines,
            known: vec![0, 1, 2, 3],
            complete: true,
            stamps: vec![
                (root.clone(), make(1)),
                (root.join("Alpha"), make(2)),
                (root.join("Alpha").join("\u{d55c}\u{ae00}"), make(3)),
            ],
            legacy_privileged_index: false,
        }
    }

    #[test]
    fn proof_wire_header_and_shared_child_body_match_legacy_bytes() {
        let mut stamp = sample().stamps.remove(0).1;
        stamp.children = Arc::new((0..16).map(|i| (format!("child-{i:03}"), i)).collect());
        let mut cache = ProofWireCache::default();
        cache.begin(Path::new("D:\\"));
        let id = 1234usize;
        let mut legacy = Vec::new();
        legacy.extend_from_slice(&(id as u32).to_le_bytes());
        let parent = &stamp.parent;
        legacy.extend_from_slice(&parent.identity.0.to_le_bytes());
        legacy.extend_from_slice(&parent.identity.1.to_le_bytes());
        legacy.extend_from_slice(&parent.identity.2.to_le_bytes());
        legacy.extend_from_slice(&parent.modified.to_le_bytes());
        legacy.extend_from_slice(&parent.attributes.to_le_bytes());
        legacy.extend_from_slice(&(stamp.children.len() as u32).to_le_bytes());
        for (name, attrs) in stamp.children.iter() {
            legacy.extend_from_slice(&(name.len() as u32).to_le_bytes());
            legacy.extend_from_slice(name.as_bytes());
            legacy.extend_from_slice(&attrs.to_le_bytes());
        }
        let mut encoded = proof_header(id, &stamp).unwrap().to_vec();
        encoded.extend_from_slice(cache.child_bytes(&stamp.children).unwrap());
        assert_eq!(encoded, legacy);
        assert_eq!(cache.built, 1);
        let stable = stamp.clone();
        stamp.parent.modified += 1;
        let mut updated = proof_header(id + 1, &stamp).unwrap().to_vec();
        updated.extend_from_slice(cache.child_bytes(&stamp.children).unwrap());
        assert_eq!(&updated[40..], &legacy[40..]);
        assert_ne!(&updated[..40], &legacy[..40]);
        assert_eq!(cache.reused, 1);
        let stop = AtomicBool::new(false);
        let mut input = Decoder {
            source: Source::Slice(&updated),
            remaining: updated.len(),
            cancel: &stop,
        };
        let (decoded_id, decoded) = read_proof(&mut input, &mut MAX_PROOF_BYTES.clone()).unwrap();
        assert_eq!(decoded_id, id + 1);
        assert_eq!(decoded, stamp);
        Arc::make_mut(&mut stamp.children)[2].0.push_str("-changed");
        assert_ne!(cache.child_bytes(&stamp.children).unwrap(), &legacy[40..]);
        assert_eq!(cache.built, 2);
        assert_eq!(cache.child_bytes(&stable.children).unwrap(), &legacy[40..]);
        assert!(cache.bytes <= MAX_PROOF_WIRE);
        drop(stable);
        cache.begin(Path::new("D:\\"));
        assert_eq!(cache.entries.len(), 1);
        cache.begin(Path::new("C:\\"));
        assert_eq!(cache.bytes, 0);
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn cached_wire_pages_reuse_only_unchanged_item_storage() {
        let root = PathBuf::from("D:\\");
        let mut lines = vec![(true, 0, root.to_string_lossy().into_owned())];
        for i in 0..4096 {
            lines.push((true, 1, format!("folder-{i:06}")));
        }
        let mut tree = Tree::from_cache_lines(lines).unwrap();
        let data = DiskView {
            version: VERSION,
            root: &root,
            serial: None,
            show_hidden: false,
            excluded: vec![],
            max_level: None,
            root_identity: None,
            cursor: None,
            lines: vec![],
            known: (0..tree.count()).collect(),
            complete: true,
            stamps: vec![],
            legacy_privileged_index: false,
        };
        let mut cache = PageWireCache::default();
        let check = |tree: &Tree, cache: &mut PageWireCache| {
            let mut reference = Vec::new();
            write_tree(&mut reference, &data, tree, tree.count(), MAX_BYTES).unwrap();
            let mut actual = Vec::new();
            write_tree_indexed(
                &mut actual,
                &data,
                tree,
                tree.count(),
                MAX_BYTES,
                Some(cache),
                None,
            )
            .unwrap();
            assert_eq!(actual, reference);
            assert!(cache.bytes <= MAX_WIRE_CACHE);
        };
        check(&tree, &mut cache);
        assert!(cache.built_pages > 1);
        check(&tree, &mut cache);
        assert_eq!(cache.built_pages, 0);
        assert_eq!(cache.reused_records, tree.count());
        let previous = tree.clone();
        assert!(tree.items.set_expanded(700, false));
        check(&tree, &mut cache);
        assert_eq!(cache.built_pages, 1);
        check(&previous, &mut cache);
        assert_eq!(
            cache.built_pages, 1,
            "old COW snapshot must not reuse changed bytes"
        );
        // A different tree with identical path and names still has its
        // own exact page identity; no stale page survives replacement.
        let rebuilt = Tree::from_cache_lines(tree.to_lines()).unwrap();
        check(&rebuilt, &mut cache);
        assert!(cache.built_pages > 1);
    }

    #[test]
    fn binary_roundtrip_checksums_lengths_bounds_and_proof_ids() {
        let cancel = AtomicBool::new(false);
        let disk = sample();
        let mut encoded = Vec::new();
        write(&mut encoded, &view(&disk), MAX_BYTES).unwrap();
        let read = read_compatible(&encoded, &cancel).unwrap();
        assert_eq!(
            serde_json::to_vec(&read).unwrap(),
            serde_json::to_vec(&disk).unwrap()
        );
        assert!(encoded.len() < serde_json::to_vec(&disk).unwrap().len());
        for len in [0, 1, 7, 8, 12, encoded.len() - 1] {
            assert!(read_compatible(&encoded[..len], &cancel).is_none());
        }
        let mut corrupt = encoded.clone();
        corrupt[20] ^= 1;
        assert!(read_compatible(&corrupt, &cancel).is_none());
        // Recompute the CRC after a malicious length, so this exercises the
        // allocation limit rather than merely the checksum rejection.
        let mut malformed = encoded.clone();
        malformed[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        let end = malformed.len() - 4;
        let crc = crc32fast::hash(&malformed[..end]);
        malformed[end..].copy_from_slice(&crc.to_le_bytes());
        assert!(read_compatible(&malformed, &cancel).is_none());
        let mut bad = view(&disk);
        bad.stamps[1].0 = bad.stamps[0].0;
        let mut bytes = Vec::new();
        write(&mut bytes, &bad, MAX_BYTES).unwrap();
        assert!(read_compatible(&bytes, &cancel).is_none());
        let mut bad = view(&disk);
        bad.known.retain(|i| *i != 1);
        bytes.clear();
        write(&mut bytes, &bad, MAX_BYTES).unwrap();
        assert!(read_compatible(&bytes, &cancel).is_none());
        let mut bad = view(&disk);
        bad.lines[1].2 = "..";
        bytes.clear();
        write(&mut bytes, &bad, MAX_BYTES).unwrap();
        assert!(read_compatible(&bytes, &cancel).is_none());
        cancel.store(true, Ordering::Relaxed);
        assert!(read_compatible(&encoded, &cancel).is_none());
    }

    #[test]
    fn proof_id_reconstruction_rejects_amplified_path_budget() {
        let cancel = AtomicBool::new(false);
        let disk = sample();
        let mut lines = vec![(true, 0, r"C:\".to_owned()), (true, 1, "x".repeat(200_000))];
        for i in 0..300 {
            lines.push((true, 2, format!("child{i:04}")));
        }
        let known: Vec<_> = (2..lines.len()).collect();
        let proofs = known
            .iter()
            .map(|&id| (id, disk.stamps[0].1.clone()))
            .collect();
        assert!(paths_for_proofs(&lines, &known, proofs, &cancel).is_none());
    }
}

#[test]
fn streaming_topology_is_byte_identical_to_materialized_view() {
    let root = PathBuf::from("D:\\");
    let tree = Tree::from_owned_lines(vec![
        (true, 0, root.to_string_lossy().into_owned()),
        (true, 1, "alpha".into()),
        (false, 2, "\u{d55c}\u{ae00}".into()),
        (true, 1, "zulu".into()),
    ])
    .unwrap();
    let lines = std::iter::successors(tree.root, |&id| tree.next_any(id))
        .map(|id| {
            let item = &tree.items[id];
            (item.expanded, item.level, item.name.as_ref())
        })
        .collect::<Vec<_>>();
    let count = lines.len();
    let data = DiskView {
        version: VERSION,
        root: &root,
        serial: None,
        show_hidden: false,
        excluded: vec![],
        max_level: None,
        root_identity: None,
        cursor: None,
        lines,
        known: vec![0, 1, 3],
        complete: false,
        stamps: vec![],
        legacy_privileged_index: false,
    };
    let mut reference = Vec::new();
    write(&mut reference, &data, MAX_BYTES).unwrap();
    let mut streamed = Vec::new();
    write_tree(&mut streamed, &data, &tree, count, MAX_BYTES).unwrap();
    assert_eq!(streamed, reference);
    assert!(write_tree(Vec::new(), &data, &tree, count - 1, MAX_BYTES).is_err());
    assert!(write_tree(Vec::new(), &data, &tree, count + 1, MAX_BYTES).is_err());
}
