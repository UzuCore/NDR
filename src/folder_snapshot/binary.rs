//! Bounded binary coverage envelope. The logical v3 coverage schema and
//! all filesystem admission rules remain in the parent module. Counts are
//! validated before allocation, and the complete envelope has a CRC32.
use super::*;
use std::io::{self, Write};

pub(super) const MAGIC: &[u8; 8] = b"NDRFTV4\0";
const MAX_STRING: usize = 256 * 1024;
#[cfg(test)]
thread_local! {
    static LEGACY_PROOF_RESTORE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static RECHECK_PROOF_PATH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
#[inline]
fn legacy_proof_restore() -> bool {
    #[cfg(test)]
    {
        return LEGACY_PROOF_RESTORE.with(|flag| flag.get());
    }
    #[cfg(not(test))]
    {
        false
    }
}
#[cfg(test)]
pub(super) fn with_legacy_proof_restore<T>(legacy: bool, run: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            LEGACY_PROOF_RESTORE.with(|f| f.set(self.0));
        }
    }
    let _restore = Restore(LEGACY_PROOF_RESTORE.with(|f| f.replace(legacy)));
    run()
}

#[inline]
fn recheck_proof_path() -> bool {
    #[cfg(test)]
    {
        return RECHECK_PROOF_PATH.with(|flag| flag.get()) || legacy_proof_restore();
    }
    #[cfg(not(test))]
    false
}
#[cfg(test)]
pub(super) fn with_rechecked_proof_path<T>(recheck: bool, run: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            RECHECK_PROOF_PATH.with(|f| f.set(self.0));
        }
    }
    let _restore = Restore(RECHECK_PROOF_PATH.with(|f| f.replace(recheck)));
    run()
}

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
// Projection offsets and subtree ends depend on membership and the exact
// header length, not on expansion flags, coverage, or changed proofs.
// Bound the additional retained immutable index independently of pages.
const MAX_PROJECTION_CACHE: usize = 4 * 1024 * 1024;
struct CachedProjection {
    membership: folder_tree::MembershipVersion,
    start: usize,
    index: projection::Index,
}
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
    fn run(&self, start: usize, end: usize) -> Option<(&[u8], &[u32], &[u32])> {
        if start >= end {
            return None;
        }
        let a = *self.offsets.get(start)? as usize;
        let b = *self.offsets.get(end)? as usize;
        Some((
            self.bytes.get(a..b)?,
            self.offsets.get(start..end)?,
            self.hashes.get(start..end)?,
        ))
    }
    #[cfg(test)]
    fn record(&self, slot: usize) -> Option<(&[u8], u32)> {
        let (bytes, _, hashes) = self.run(slot, slot.checked_add(1)?)?;
        Some((bytes, hashes[0]))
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
    projection: Option<CachedProjection>,
    #[cfg(test)]
    pub(super) disable_projection_reuse: bool,
    #[cfg(test)]
    built_pages: usize,
    #[cfg(test)]
    reused_records: usize,
}
impl PageWireCache {
    fn begin(&mut self, root: &Path, tree: &Tree) {
        if self.root != root {
            self.entries.clear();
            self.projection = None;
            self.root = root.to_owned();
        }
        if self
            .projection
            .as_ref()
            .is_some_and(|p| !p.membership.matches(tree))
        {
            self.projection = None;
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
    fn page(
        &mut self,
        page: usize,
        current: &Arc<Vec<folder_tree::Item>>,
        count: usize,
    ) -> Option<&WireData> {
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
                    self.reused_records += count.saturating_sub(1);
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
                    self.reused_records += count;
                }
            }
        }
        #[cfg(not(test))]
        let _ = count;
        entry.as_ref()?.data.as_ref()
    }
    #[cfg(test)]
    fn record(&mut self, tree: &Tree, id: usize) -> Option<(&[u8], u32)> {
        let (page, slot, current) = tree.items.wire_page(id)?;
        self.page(page, current, 1)?.record(slot)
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
    if let Some(proofs) = proofs.as_deref_mut() {
        proofs.begin(data.root);
    }
    if let Some(cache) = cache {
        cache.begin(data.root, tree);
        let mut result = None;
        write_payload(writer, data, count, limit, proofs, |out| {
            let start = out.position;
            if count >= projection::MIN_NODES {
                #[cfg(test)]
                let reuse = !cache.disable_projection_reuse;
                #[cfg(not(test))]
                let reuse = true;
                if reuse
                    && let Some(saved) = cache
                        .projection
                        .as_ref()
                        .filter(|p| p.start == start && p.index.count() == count)
                {
                    result = Some(saved.index.clone());
                    return write_cached_preorder(out, tree, count, cache, None);
                }
                // Retire the old allocation before constructing its replacement.
                cache.projection = None;
                let mut builder = projection::Builder::new(count);
                write_cached_preorder(out, tree, count, cache, Some(&mut builder))?;
                let index = builder.finish();
                if reuse && index.retained_bytes() <= MAX_PROJECTION_CACHE {
                    cache.projection = Some(CachedProjection {
                        membership: tree.membership_version(),
                        start,
                        index: index.clone(),
                    });
                }
                result = Some(index);
                Ok(())
            } else {
                cache.projection = None;
                write_cached_preorder(out, tree, count, cache, None)
            }
        })?;
        Ok(result)
    } else {
        let mut index = (count >= projection::MIN_NODES).then(|| projection::Builder::new(count));
        let lines = std::iter::successors(tree.root, |&id| tree.next_any(id)).map(|id| {
            let item = &tree.items[id];
            (item.expanded, item.level, item.name.as_ref())
        });
        write_iter_with_proofs(writer, data, count, lines, limit, index.as_mut(), proofs)?;
        Ok(index.map(projection::Builder::finish))
    }
}

/// Write consecutive live preorder records in a page as a single
/// encoded range. Storage order alone is not evidence of membership:
/// stop on each actual child/sibling/ancestor transition that skips a
/// slot or leaves the page. The v4 wire bytes and projection offsets
/// are identical to the per-record writer even after insertion/removal.
fn write_cached_preorder<W: Write>(
    out: &mut Encoder<W>,
    tree: &Tree,
    count: usize,
    cache: &mut PageWireCache,
    mut index: Option<&mut projection::Builder>,
) -> io::Result<()> {
    let mut written = 0usize;
    let mut at = tree.root;
    // No unbounded temporary topology buffer: uncached pages stream
    // through the existing 64 KiB checksummed encoder.
    while let Some(id) = at {
        let (page, slot, items) = tree.items.wire_page(id).ok_or_else(invalid)?;
        let mut end = slot + 1;
        let mut next = items[slot]
            .child
            .or(items[slot].next)
            .or_else(|| tree.next_any(id));
        while end < items.len() && next == Some(id + (end - slot)) {
            let item = &items[end];
            let item_id = id + (end - slot);
            next = item.child.or(item.next).or_else(|| tree.next_any(item_id));
            end += 1;
        }
        let len = end - slot;
        written = written
            .checked_add(len)
            .filter(|n| *n <= count)
            .ok_or_else(invalid)?;
        if let Some(data) = cache.page(page, items, len) {
            let (bytes, offsets, hashes) = data.run(slot, end).ok_or_else(invalid)?;
            if let Some(index) = index.as_deref_mut() {
                let base = offsets[0] as usize;
                for ((item, &offset), &hash) in items[slot..end].iter().zip(offsets).zip(hashes) {
                    index.record_hash(item.level, hash, out.position + (offset as usize - base));
                }
            }
            out.bytes(bytes)?;
        } else {
            for item in &items[slot..end] {
                if item.level > 99 {
                    return Err(invalid());
                }
                if let Some(index) = index.as_deref_mut() {
                    index.record(item.level, &item.name, out.position);
                }
                out.byte(item.level as u8 | if item.expanded { 0x80 } else { 0 })?;
                out.text(&item.name)?;
            }
        }
        at = next;
    }
    if written != count {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
fn write_tree_indexed_per_record(
    writer: impl Write,
    data: &DiskView<'_>,
    tree: &Tree,
    count: usize,
    limit: usize,
    cache: &mut PageWireCache,
) -> io::Result<Option<projection::Index>> {
    let mut index = (count >= projection::MIN_NODES).then(|| projection::Builder::new(count));
    cache.begin(data.root, tree);
    write_payload(writer, data, count, limit, None, |out| {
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
    match &data.known {
        SaveKnown::All(count) => {
            let per_block = block.len() / 4;
            for first in (0..*count).step_by(per_block) {
                let n = (*count - first).min(per_block);
                for (id, bytes) in (first..first + n).zip(block.chunks_exact_mut(4)) {
                    bytes.copy_from_slice(&(id as u32).to_le_bytes());
                }
                out.bytes(&block[..n * 4])?;
            }
        }
        SaveKnown::Sparse(known) => {
            for ids in known.chunks(block.len() / 4) {
                for (&id, bytes) in ids.iter().zip(block.chunks_exact_mut(4)) {
                    if id as usize > MAX_NODES {
                        return Err(invalid());
                    }
                    bytes.copy_from_slice(&id.to_le_bytes());
                }
                out.bytes(&block[..ids.len() * 4])?;
            }
        }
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
    fn topology_record(&mut self) -> Option<(u8, Arc<str>)> {
        if let Source::Segmented(reader) = &mut self.source {
            let (flags, name, consumed) =
                reader.read_topology_record(self.remaining, MAX_STRING)?;
            self.remaining = self.remaining.checked_sub(consumed)?;
            Some((flags, name))
        } else {
            Some((self.byte()?, self.name()?))
        }
    }
    fn proof_child(&mut self, max_name: usize) -> Option<(String, u32)> {
        let max_name = max_name.min(MAX_STRING);
        if let Source::Segmented(reader) = &mut self.source {
            let (name, attrs, consumed) = reader.read_proof_child(self.remaining, max_name)?;
            self.remaining = self.remaining.checked_sub(consumed)?;
            Some((name, attrs))
        } else {
            // Slice decoder can check the complete record and borrow the
            // name before the only owned String allocation.
            let Source::Slice(bytes) = &mut self.source else {
                return None;
            };
            let len = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
            let consumed = len.checked_add(8)?;
            if len > max_name || consumed > self.remaining {
                return None;
            }
            let (record, tail) = bytes.split_at_checked(consumed)?;
            let name = std::str::from_utf8(&record[4..4 + len]).ok()?.to_owned();
            let attrs = u32::from_le_bytes(record[4 + len..].try_into().ok()?);
            *bytes = tail;
            self.remaining -= consumed;
            Some((name, attrs))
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

struct CompactCoverage {
    words: Vec<u64>,
    count: usize,
}
impl CompactCoverage {
    fn read(
        input: &mut Decoder<'_>,
        tree: &Tree,
        complete: bool,
        options: &ScanOptions,
    ) -> Option<Self> {
        let count = input.count(MAX_COVERED_PARENTS, 4)?;
        let len = tree.items.len();
        if count > len {
            return None;
        }
        let mut words = vec![0u64; len.div_ceil(64)];
        let mut bytes = [0u8; 4096];
        let mut previous = None;
        let mut remaining = count;
        let mut expected = (0..len).filter(|&id| {
            tree.is_live(id)
                && options
                    .max_level
                    .is_none_or(|d| d == 0 || tree.items[id].level < d)
        });
        while remaining != 0 {
            if input.cancel.load(Ordering::Relaxed) {
                return None;
            }
            let n = remaining.min(bytes.len() / 4);
            input.read_exact(&mut bytes[..n * 4])?;
            for raw in bytes[..n * 4].chunks_exact(4) {
                let id = u32::from_le_bytes(raw.try_into().ok()?) as usize;
                if id >= len
                    || previous.is_some_and(|old| id <= old)
                    || (complete && expected.next() != Some(id))
                {
                    return None;
                }
                words[id / 64] |= 1u64 << (id % 64);
                previous = Some(id);
            }
            remaining -= n;
        }
        if complete && expected.next().is_some() {
            return None;
        }
        if input.cancel.load(Ordering::Relaxed) {
            return None;
        }
        Some(Self { words, count })
    }
    fn contains(&self, id: usize) -> bool {
        self.words
            .get(id / 64)
            .is_some_and(|word| word & (1u64 << (id % 64)) != 0)
    }
    fn into_set(self) -> CoverageSet {
        CoverageSet::from_words(self.words, self.count)
    }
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
        let entry = std::mem::size_of::<(String, u32)>();
        if legacy_proof_restore() {
            let name = input.text()?;
            child_budget = child_budget.checked_sub(entry + name.len())?;
            children.push((name, input.u32()?));
        } else {
            let (name, attrs) = input.proof_child(child_budget.checked_sub(entry)?)?;
            child_budget = child_budget.checked_sub(entry + name.len())?;
            children.push((name, attrs));
        }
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
    mut covered: impl FnMut(usize) -> bool,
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
    let initial_capacity = if legacy_proof_restore() {
        0
    } else {
        Proofs::load_capacity(count)
    };
    let mut proof_budget = MAX_PROOF_BYTES;
    let mut path_budget = MAX_PROOF_BYTES;
    let mut items = tree.items.iter().enumerate();
    let mut cursor = ProofPath::default();
    let mut previous = None;
    // read_segmented constructs this tree from individually admitted
    // topology names. Its builder preserves the original record order,
    // levels and names; only the sibling links may be sorted. This
    // decoder must still check structure, path length and proof children.
    let recheck = recheck_proof_path();
    let mut conventional_root_admitted = false;
    for n in 0..count {
        if n & 255 == 0 && cancel.load(Ordering::Relaxed) {
            return None;
        }
        let (id, stamp) = read_proof(input, &mut proof_budget)?;
        if previous.is_some_and(|old| id <= old) || id >= tree.items.len() {
            return None;
        }
        previous = Some(id);
        if !covered(id) {
            return None;
        }
        loop {
            let (node, item) = items.next()?;
            if node & 255 == 0 && cancel.load(Ordering::Relaxed) {
                return None;
            }
            cursor.advance_using(node, item.level, &item.name, recheck)?;
            if node == 0 && !recheck {
                // Only a conventional drive root and validated single
                // components can use this proof. Other root syntaxes
                // keep the original containment check for every path.
                conventional_root_admitted =
                    cursor.drive.is_some() && cursor.path().starts_with(root);
            }
            if node == id {
                break;
            }
            if node > id {
                return None;
            }
        }
        if (!conventional_root_admitted && !cursor.path().starts_with(root))
            || stamp
                .children
                .iter()
                .any(|(name, _)| !valid_child_name(name))
        {
            return None;
        }
        let cost = stamp_bytes(cursor.path(), &stamp);
        if cost > MAX_STAMP_BYTES {
            return None;
        }
        path_budget = path_budget.checked_sub(cost)?;
        if !state.record_new_with_cost(cursor.path(), stamp, cost, initial_capacity) {
            return None;
        }
    }
    // Preserve the original decoder's full path length/structure admission
    // even when no proof is attached to the final topology records.
    for (node, item) in items {
        if node & 255 == 0 && cancel.load(Ordering::Relaxed) {
            return None;
        }
        cursor.advance_using(node, item.level, &item.name, recheck)?;
    }
    (!cancel.load(Ordering::Relaxed)).then_some(state)
}

fn valid_child_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['\\', '/', ':', '\0'])
}
#[derive(Default)]
struct ProofPath {
    path: PathBuf,
    drive: Option<DriveProofPath>,
    previous_level: usize,
}
/// A conventional absolute drive root with validated single-component
/// child names can preserve its exact UTF-8 spelling without reparsing
/// the Windows path for every sibling. Other roots retain PathBuf.
struct DriveProofPath {
    text: String,
    ends: Vec<usize>,
}
impl DriveProofPath {
    fn new(name: &str) -> Option<Self> {
        let bytes = name.as_bytes();
        if bytes.len() != 3 || !bytes[0].is_ascii_alphabetic() || &bytes[1..] != b":\\" {
            return None;
        }
        let mut ends = Vec::with_capacity(100);
        ends.push(3);
        Some(Self {
            text: name.to_owned(),
            ends,
        })
    }
    fn advance(&mut self, level: usize, name: &str) -> Option<()> {
        let parent = *self.ends.get(level.checked_sub(1)?)?;
        let separator = usize::from(parent != 3);
        let end = parent.checked_add(separator)?.checked_add(name.len())?;
        if end > MAX_STRING || level > 99 {
            return None;
        }
        self.text.truncate(parent);
        if separator != 0 {
            self.text.push('\\');
        }
        self.text.push_str(name);
        self.ends.truncate(level);
        self.ends.push(end);
        Some(())
    }
}
impl ProofPath {
    fn path(&self) -> &Path {
        self.drive
            .as_ref()
            .map_or(self.path.as_path(), |path| Path::new(&path.text))
    }
    fn advance(&mut self, id: usize, level: usize, name: &str) -> Option<()> {
        self.advance_using(id, level, name, true)
    }
    fn advance_using(
        &mut self,
        id: usize,
        level: usize,
        name: &str,
        check_names: bool,
    ) -> Option<()> {
        if id == 0 {
            if level != 0 || name.is_empty() {
                return None;
            }
            if !legacy_proof_restore() {
                self.drive = DriveProofPath::new(name);
                if self.drive.is_some() {
                    self.previous_level = 0;
                    return Some(());
                }
            }
            self.path = PathBuf::from(name);
            if (name.contains(':') || name.starts_with(['/', '\\'])) && !name.ends_with('\\') {
                self.path.as_mut_os_string().push("\\");
            }
        } else {
            if level == 0
                || level > self.previous_level + 1
                || (check_names && !valid_child_name(name))
            {
                return None;
            }
            if let Some(drive) = self.drive.as_mut() {
                drive.advance(level, name)?;
                self.previous_level = level;
                return Some(());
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
        let folded = (!name.is_ascii()).then(|| name.to_lowercase());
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
                let equal = if record.2.is_ascii() && name.is_ascii() {
                    record.2.eq_ignore_ascii_case(name)
                } else {
                    let lhs = record.2.to_lowercase();
                    folded
                        .as_ref()
                        .map_or_else(|| lhs == name.to_ascii_lowercase(), |rhs| lhs == *rhs)
                };
                if equal {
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
    let offset = row.offset as usize;
    let (flags, name, end) = reader.topology_at(offset, MAX_STRING)?;
    let level = usize::from(flags & 0x7f);
    if level != depth || (id + 1 < index.count && index.row(id + 1)?.offset as usize != end) {
        return None;
    }
    if !valid_cache_name(root, id, level, &name) || projection::name_hash(&name) != row.name_hash {
        return None;
    }
    Some((flags & 0x80 != 0, level, name))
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
        let (flags, name) = input.topology_record()?;
        let level = usize::from(flags & 0x7f);
        if !valid_cache_name(root, i, level, &name) {
            return None;
        }
        Some((flags & 0x80 != 0, level, name))
    });
    let tree = Tree::from_cache_iter(records, count)?;
    // The old reader materialized one usize per covered node.
    // A bounded bitset preserves the same sorted-ID/coverage admission
    // and supplies O(1) proof membership without a second ID vector.
    let coverage = if legacy_proof_restore() {
        data.known = read_known(&mut input)?;
        validate_coverage(&data, &tree, options, cancel)?;
        None
    } else {
        Some(CompactCoverage::read(
            &mut input,
            &tree,
            data.complete,
            options,
        )?)
    };
    let can_hint = data.root_identity.is_some() && crate::native::direct_disk_hint(root);
    if can_hint {
        if let Some(hint) = hint.as_mut() {
            hint(&tree);
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let mut prior_covered = data.known.iter().copied().peekable();
    let state = read_proof_state(&mut input, &data, &tree, identity, root, cancel, |id| {
        if let Some(coverage) = &coverage {
            coverage.contains(id)
        } else {
            while prior_covered
                .peek()
                .is_some_and(|&candidate| candidate < id)
            {
                prior_covered.next();
            }
            prior_covered.next() == Some(id)
        }
    })?;
    if input.remaining != 0 {
        return None;
    }
    let Source::Segmented(reader) = input.source else {
        return None;
    };
    reader.finish_crc()?;
    let partial = (!data.complete).then(|| match coverage {
        Some(coverage) => coverage.into_set(),
        None => data.known.into_iter().collect(),
    });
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
            let cost = stamp_bytes(cursor.path(), &stamp);
            if cost > MAX_STAMP_BYTES {
                return None;
            }
            remaining = remaining.checked_sub(cost)?;
            stamps.push((cursor.path().to_path_buf(), stamp));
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
        known: SaveKnown::Sparse(Arc::new(d.known.iter().map(|&id| id as u32).collect())),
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
    fn full_known_range_preserves_exact_wire_bytes_and_bounds() {
        let root = PathBuf::from("D:\\");
        let mut lines = vec![(true, 0, root.to_string_lossy().into_owned())];
        for i in 0..5000 {
            lines.push((true, 1, format!("folder-{i:05}")));
        }
        let tree = Tree::from_cache_lines(lines).unwrap();
        let mut data = DiskView {
            version: VERSION,
            root: &root,
            serial: None,
            show_hidden: false,
            excluded: vec![],
            max_level: None,
            root_identity: None,
            cursor: None,
            lines: vec![],
            known: SaveKnown::All(tree.count()),
            complete: true,
            stamps: vec![],
            legacy_privileged_index: false,
        };
        let mut compact = Vec::new();
        write_tree(&mut compact, &data, &tree, tree.count(), MAX_BYTES).unwrap();
        data.known = SaveKnown::Sparse(Arc::new((0..tree.count() as u32).collect()));
        let mut prior = Vec::new();
        write_tree(&mut prior, &data, &tree, tree.count(), MAX_BYTES).unwrap();
        assert_eq!(compact, prior);
        data.known = SaveKnown::All(MAX_COVERED_PARENTS + 1);
        assert!(write_tree(Vec::new(), &data, &tree, tree.count(), MAX_BYTES).is_err());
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
            known: SaveKnown::All(tree.count()),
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

    // These streams are deliberately built independently from Tree
    // admission, to test raw records crossing arbitrary chunk boundaries.
    fn topology_stream(count: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for i in 0..count {
            let name = if i % 997 == 0 {
                "long-".repeat(20000)
            } else if i % 7 == 0 {
                format!("\u{d55c}\u{ae00}-folder-{i:07}")
            } else {
                format!("folder-{i:07}")
            };
            out.push(if i % 2 == 0 { 0x81 } else { 2 });
            out.extend_from_slice(&(name.len() as u32).to_le_bytes());
            out.extend_from_slice(name.as_bytes());
        }
        let crc = crc32fast::hash(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }
    fn topology_fixture() -> PathBuf {
        loop {
            let path = std::env::temp_dir().join(format!(
                "ndr-topology-wire-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return path,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("{e}"),
            }
        }
    }
    fn read_topology_stream(path: &Path, count: usize, bulk: bool) -> Option<Vec<(u8, Arc<str>)>> {
        let cancel = AtomicBool::new(false);
        let reader = chunks::PayloadReader::open(path, &cancel)?;
        let mut input = Decoder {
            remaining: reader.len().checked_sub(4)?,
            source: Source::Segmented(reader),
            cancel: &cancel,
        };
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let (flags, name) = if bulk {
                input.topology_record()?
            } else {
                (input.byte()?, input.name()?)
            };
            out.push((flags, name));
        }
        if input.remaining != 0 {
            return None;
        }
        let Source::Segmented(reader) = input.source else {
            return None;
        };
        reader.finish_crc()?;
        Some(out)
    }
    #[test]
    fn drive_proof_cursor_exact_paths_and_bounds_match_legacy() {
        let mut old = ProofPath::default();
        let mut new = ProofPath::default();
        let mut admitted = ProofPath::default();
        let root = Path::new(r"D:\");
        let mut records = vec![(0, r"D:\".to_owned())];
        for i in 0..1000 {
            records.push((1, format!("folder-{i:05}-\u{d55c}\u{ae00}")));
            records.push((2, "child".into()));
            records.push((3, "trailing dot. ".into()));
            records.push((2, "CON".into()));
            records.push((3, "emoji-\u{1f680}".into()));
        }
        for (id, (level, name)) in records.iter().enumerate() {
            assert_eq!(
                with_legacy_proof_restore(true, || old.advance(id, *level, name)),
                new.advance(id, *level, name)
            );
            assert_eq!(old.path().as_os_str(), new.path().as_os_str());
            assert!(valid_cache_name(root, id, *level, name));
            admitted.advance_using(id, *level, name, false).unwrap();
            assert_eq!(admitted.path().as_os_str(), new.path().as_os_str());
            assert!(admitted.path().starts_with(root));
        }
        assert!(new.drive.is_some());
        for name in ["", ".", "..", "a/b", r"a\b", "d:x", "a\0b"] {
            assert!(new.advance(records.len(), 1, name).is_none());
            assert!(!valid_cache_name(root, records.len(), 1, name));
        }
        assert!(
            admitted
                .advance_using(records.len(), 0, "invalid-level", false)
                .is_none()
        );
        assert!(
            admitted
                .advance_using(records.len(), 5, "skipped-level", false)
                .is_none()
        );
        let huge = "x".repeat(MAX_STRING);
        assert!(new.advance(records.len(), 1, &huge).is_none());
        assert!(
            admitted
                .advance_using(records.len(), 1, &huge, false)
                .is_none()
        );
        let mut unc = ProofPath::default();
        assert!(unc.advance(0, 0, r"\\server\share").is_some());
        assert!(unc.drive.is_none());
        assert!(unc.advance(1, 1, "child").is_some());
    }

    #[test]
    fn admitted_proof_paths_keep_non_drive_and_proof_child_checks() {
        // For a UNC, verbatim or subdirectory root, both paths must still
        // agree and the caller cannot infer containment from a drive root.
        for root in [r"\\server\share", r"\\?\D:\", r"D:\folder"] {
            let mut checked = ProofPath::default();
            let mut admitted = ProofPath::default();
            for (id, (level, name)) in [(0, root), (1, "child"), (2, "nested"), (1, "other")]
                .into_iter()
                .enumerate()
            {
                assert!(valid_cache_name(Path::new(root), id, level, name));
                checked.advance(id, level, name).unwrap();
                admitted.advance_using(id, level, name, false).unwrap();
                assert_eq!(checked.path().as_os_str(), admitted.path().as_os_str());
                assert_eq!(
                    checked.path().starts_with(root),
                    admitted.path().starts_with(root)
                );
            }
            assert!(admitted.drive.is_none());
        }
        // Proof children are independent of the topology records. A
        // correctly encoded proof may still contain an invalid name.
        let mut disk = sample();
        let tree = Tree::from_cache_lines(disk.lines.clone()).unwrap();
        let root = disk.root.clone();
        disk.stamps.truncate(1);
        for invalid in ["", ".", "..", "a/b", r"a\b", "d:x", "a\0b"] {
            let stamp = &mut disk.stamps[0].1;
            stamp.children = shared_children::owned(vec![(invalid.into(), 16)]);
            let mut wire = 1u32.to_le_bytes().to_vec();
            wire.extend_from_slice(&proof_header(0, stamp).unwrap());
            wire.extend_from_slice(&(invalid.len() as u32).to_le_bytes());
            wire.extend_from_slice(invalid.as_bytes());
            wire.extend_from_slice(&16u32.to_le_bytes());
            let cancel = AtomicBool::new(false);
            for recheck in [true, false] {
                let mut input = Decoder {
                    source: Source::Slice(&wire),
                    remaining: wire.len(),
                    cancel: &cancel,
                };
                assert!(
                    with_rechecked_proof_path(recheck, || read_proof_state(
                        &mut input,
                        &disk,
                        &tree,
                        disk.root_identity,
                        &root,
                        &cancel,
                        |id| id == 0
                    ))
                    .is_none()
                );
            }
        }
    }

    #[test]
    fn compact_coverage_matches_existing_admission_and_bounds() {
        let root = PathBuf::from(r"D:\");
        let mut lines = vec![(true, 0, root.to_string_lossy().into_owned())];
        for i in 0..2048 {
            lines.push((true, 1, format!("branch-{i:04}")));
        }
        let tree = Tree::from_cache_lines(lines).unwrap();
        let cancel = AtomicBool::new(false);
        let encode = |ids: &[usize]| {
            let mut bytes = (ids.len() as u32).to_le_bytes().to_vec();
            for &id in ids {
                bytes.extend_from_slice(&(id as u32).to_le_bytes());
            }
            bytes
        };
        for (ids, complete, max_level) in [
            ((0..tree.count()).collect::<Vec<_>>(), true, None),
            (vec![0], true, Some(1)),
            (vec![0, 63, 64, 1024, 2048], false, None),
            (vec![0, 1, 1], false, None),
            (vec![0, 64, 1], false, None),
            (vec![tree.count()], false, None),
            (vec![0, 1], true, None),
            (vec![0, 2], true, Some(1)),
            (vec![], false, None),
        ] {
            let options = ScanOptions {
                max_level,
                ..Default::default()
            };
            let bytes = encode(&ids);
            let mut input = Decoder {
                source: Source::Slice(&bytes),
                remaining: bytes.len(),
                cancel: &cancel,
            };
            let got = CompactCoverage::read(&mut input, &tree, complete, &options);
            let mut data = sample();
            data.known = ids.clone();
            data.complete = complete;
            assert_eq!(
                got.is_some(),
                validate_coverage(&data, &tree, &options, &cancel).is_some()
            );
            if let Some(got) = got {
                assert_eq!(got.words.len(), tree.count().div_ceil(64));
                assert_eq!(got.into_set(), ids.into_iter().collect());
                assert_eq!(input.remaining, 0);
            }
        }
    }

    #[test]
    fn proof_child_decode_matches_legacy_across_parts_and_rejects_malformed_lengths() {
        let root = topology_fixture();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let path = root.join("proof.coverage-v5");
        let cancel = AtomicBool::new(false);
        let names = (0..15000)
            .map(|i| {
                if i % 997 == 0 {
                    "long-".repeat(20000)
                } else {
                    format!("child-{i}-\u{d55c}\u{ae00}")
                }
            })
            .collect::<Vec<_>>();
        let mut bytes = Vec::new();
        for (i, name) in names.iter().enumerate() {
            bytes.extend_from_slice(&(name.len() as u32).to_le_bytes());
            bytes.extend_from_slice(name.as_bytes());
            bytes.extend_from_slice(&(i as u32).to_le_bytes());
        }
        let crc = crc32fast::hash(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        chunks::save(&path, |w| w.write_all(&bytes)).unwrap();
        for bulk in [false, true] {
            let reader = chunks::PayloadReader::open(&path, &cancel).unwrap();
            let mut input = Decoder {
                remaining: reader.len() - 4,
                source: Source::Segmented(reader),
                cancel: &cancel,
            };
            for (i, name) in names.iter().enumerate() {
                let got = if bulk {
                    input.proof_child(MAX_STRING)
                } else {
                    Some((input.text().unwrap(), input.u32().unwrap()))
                };
                assert_eq!(got, Some((name.clone(), i as u32)));
            }
            assert_eq!(input.remaining, 0);
            let Source::Segmented(reader) = input.source else {
                panic!("segmented");
            };
            reader.finish_crc().unwrap();
        }
        for body in [
            vec![255, 255, 255, 255, 0, 0, 0, 0],
            vec![1, 0, 0, 0, 255, 0, 0, 0, 0],
            vec![5, 0, 0, 0, b'x', 0, 0, 0, 0],
        ] {
            let mut input = Decoder {
                source: Source::Slice(&body),
                remaining: body.len(),
                cancel: &cancel,
            };
            assert!(input.proof_child(MAX_STRING).is_none());
        }
        let small = [1, 0, 0, 0, b'x', 1, 0, 0, 0];
        let mut input = Decoder {
            source: Source::Slice(&small),
            remaining: small.len(),
            cancel: &cancel,
        };
        assert!(input.proof_child(0).is_none());
    }

    #[test]
    fn projected_record_reads_crossing_parts_preserve_names_and_bounds() {
        let root = topology_fixture();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let path = root.join("projected.coverage-v5");
        let cancel = AtomicBool::new(false);
        // Force records across content-defined part boundaries with
        // long names and mixed Unicode, while retaining the I/O budget.
        let mut bytes = b"NDR-owned-test".to_vec();
        let mut builder = projection::Builder::new(1200);
        let mut offsets = Vec::new();
        let mut names = Vec::new();
        for i in 0..1200 {
            let name = if i % 211 == 0 {
                format!("{}-{i}", "x".repeat(190000))
            } else {
                format!("folder-{i:06}-\u{d55c}\u{ae00}")
            };
            let level = usize::from(i != 0);
            let flags = level as u8 | 0x80;
            builder.record(level, &name, bytes.len());
            offsets.push(bytes.len());
            bytes.push(flags);
            bytes.extend_from_slice(&(name.len() as u32).to_le_bytes());
            bytes.extend_from_slice(name.as_bytes());
            names.push(name);
        }
        let crc = crc32fast::hash(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        let written = chunks::save_indexed(&path, |out| {
            out.write_all(&bytes)?;
            Ok(Some(builder.finish()))
        })
        .unwrap();
        assert!(written.parts > 1);
        let (index, mut reader) = chunks::ProjectionReader::open(&path, &cancel).unwrap();
        for (id, &offset) in offsets.iter().enumerate() {
            assert_eq!(index.row(id).unwrap().offset as usize, offset);
            let (flags, name, end) = reader.topology_at(offset, MAX_STRING).unwrap();
            assert_eq!(flags, usize::from(id != 0) as u8 | 0x80);
            assert_eq!(name.as_ref(), names[id]);
            assert_eq!(end, offset + 5 + name.len());
            assert_eq!(end, offsets.get(id + 1).copied().unwrap_or(bytes.len() - 4));
        }
        assert!(reader.topology_at(bytes.len() - 4, MAX_STRING).is_none());
        assert!(reader.topology_at(offsets[1199], 1).is_none());
        cancel.store(true, Ordering::Relaxed);
        assert!(reader.topology_at(offsets[1199], MAX_STRING).is_none());
    }

    #[test]
    #[ignore = "actual projected record read A/B on owned indexed cache"]
    fn projected_record_read_ab_benchmark() {
        let root = topology_fixture();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let path = root.join("projected.coverage-v5");
        let cancel = AtomicBool::new(false);
        let count = 40000usize;
        let mut bytes = b"NDR-owned-test".to_vec();
        let mut builder = projection::Builder::new(count);
        let mut offsets = Vec::new();
        for i in 0..count {
            let name = format!("folder-{i:07}-\u{d55c}\u{ae00}");
            let level = usize::from(i != 0);
            builder.record(level, &name, bytes.len());
            offsets.push(bytes.len());
            bytes.push(level as u8 | 0x80);
            bytes.extend_from_slice(&(name.len() as u32).to_le_bytes());
            bytes.extend_from_slice(name.as_bytes());
        }
        let crc = crc32fast::hash(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        chunks::save_indexed(&path, |out| {
            out.write_all(&bytes)?;
            Ok(Some(builder.finish()))
        })
        .unwrap();
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..5 {
            let mut results = [None, None];
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = std::time::Instant::now();
                let (_, mut reader) = chunks::ProjectionReader::open(&path, &cancel).unwrap();
                let mut records = Vec::with_capacity(count);
                for &offset in &offsets {
                    let record = if mode == 0 {
                        let mut prefix = [0u8; 5];
                        reader.read_at(offset, &mut prefix).unwrap();
                        let len = u32::from_le_bytes(prefix[1..].try_into().unwrap()) as usize;
                        let mut scratch = vec![0; len];
                        reader.read_at(offset + 5, &mut scratch).unwrap();
                        (
                            prefix[0],
                            Arc::<str>::from(std::str::from_utf8(&scratch).unwrap()),
                            offset + 5 + len,
                        )
                    } else {
                        reader.topology_at(offset, MAX_STRING).unwrap()
                    };
                    records.push(record);
                }
                let ms = start.elapsed().as_secs_f64() * 1000.;
                println!(
                    "F10_PROJECT_RECORD_AB round={round} mode={mode} records={count} ms={ms:.3}"
                );
                times[mode].push(ms);
                results[mode] = Some(records);
            }
            assert_eq!(results[0], results[1]);
        }
        for group in &mut times {
            group.sort_by(f64::total_cmp);
        }
        println!(
            "F10_PROJECT_RECORD_MEDIAN copy_ms={:.3} direct_ms={:.3}",
            times[0][2], times[1][2]
        );
    }

    #[test]
    fn topology_record_fast_decode_matches_scalar_and_rejects_corruption() {
        let root = topology_fixture();
        let path = root.join("test.coverage-v5");
        let bytes = topology_stream(5000);
        chunks::save(&path, |w| w.write_all(&bytes)).unwrap();
        assert_eq!(
            read_topology_stream(&path, 5000, true).unwrap(),
            read_topology_stream(&path, 5000, false).unwrap()
        );
        // Same body with an intentionally invalid length, invalid UTF8
        // and a valid checksum: parser must reject, not just the CRC.
        for mode in 0..3 {
            let mut damaged = bytes.clone();
            match mode {
                0 => damaged[1..5].copy_from_slice(&((MAX_STRING + 1) as u32).to_le_bytes()),
                1 => damaged[5] = 0xff,
                _ => {
                    damaged.truncate(20);
                    damaged.extend_from_slice(&[0; 4]);
                }
            }
            let len = damaged.len() - 4;
            let crc = crc32fast::hash(&damaged[..len]);
            damaged[len..].copy_from_slice(&crc.to_le_bytes());
            chunks::save(&path, |w| w.write_all(&damaged)).unwrap();
            assert!(read_topology_stream(&path, 5000, true).is_none());
            assert!(read_topology_stream(&path, 5000, false).is_none());
        }
        chunks::save(&path, |w| w.write_all(&bytes)).unwrap();
        let part = fs::read_dir(path.with_extension("coverage-v5.parts"))
            .unwrap()
            .flatten()
            .find(|e| e.path().extension().is_some_and(|x| x == "part"))
            .unwrap()
            .path();
        let mut damaged = fs::read(&part).unwrap();
        damaged[0] ^= 1;
        fs::write(part, damaged).unwrap();
        assert!(read_topology_stream(&path, 5000, true).is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "actual segmented cache read A/B of 100k records including boundary crossing"]
    fn topology_record_decode_ab_benchmark() {
        let root = topology_fixture();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let path = root.join("test.coverage-v5");
        let bytes = topology_stream(100000);
        let initial = chunks::save(&path, |w| w.write_all(&bytes)).unwrap();
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..5 {
            let mut results = [None, None];
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = std::time::Instant::now();
                results[mode] = read_topology_stream(&path, 100000, mode != 0);
                let ms = start.elapsed().as_secs_f64() * 1000.;
                assert_eq!(results[mode].as_ref().unwrap().len(), 100000);
                times[mode].push(ms);
                println!(
                    "F10_RECORD_DECODE_AB round={round} mode={mode} records=100000 bytes={} parts={} ms={ms:.3}",
                    bytes.len(),
                    initial.parts
                );
            }
            assert_eq!(results[0], results[1]);
        }
        for group in &mut times {
            group.sort_by(f64::total_cmp);
        }
        println!(
            "F10_RECORD_DECODE_MEDIAN scalar_ms={:.3} bulk_ms={:.3}",
            times[0][2], times[1][2]
        );
    }

    #[test]
    fn bulk_page_runs_preserve_projection_and_payload_after_sparse_edits() {
        let root = PathBuf::from("D:\\");
        let mut lines = vec![(true, 0, root.to_string_lossy().into_owned())];
        for i in 0..66000 {
            lines.push((true, 1, format!("folder-{i:06}")));
            if i % 1000 == 0 {
                lines.push((false, 2, "\u{d55c}\u{ae00}".into()));
            }
        }
        let mut tree = Tree::from_cache_lines(lines).unwrap();
        let mut prior = PageWireCache::default();
        let mut bulk = PageWireCache::default();
        let check = |tree: &Tree, prior: &mut PageWireCache, bulk: &mut PageWireCache| {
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
                known: SaveKnown::All(tree.count()),
                complete: true,
                stamps: vec![],
                legacy_privileged_index: false,
            };
            let mut a = Vec::new();
            let mut b = Vec::new();
            let x =
                write_tree_indexed_per_record(&mut a, &data, tree, tree.count(), MAX_BYTES, prior)
                    .unwrap()
                    .unwrap();
            let y = write_tree_indexed(
                &mut b,
                &data,
                tree,
                tree.count(),
                MAX_BYTES,
                Some(bulk),
                None,
            )
            .unwrap()
            .unwrap();
            assert_eq!(a, b);
            assert_eq!(x.as_bytes(), y.as_bytes());
            assert!(bulk.bytes <= MAX_WIRE_CACHE);
        };
        check(&tree, &mut prior, &mut bulk);
        check(&tree, &mut prior, &mut bulk);
        assert_eq!(bulk.built_pages, 0);
        let old = tree.clone();
        tree.remove(700);
        tree.add_child(tree.root.unwrap(), "A newly inserted folder")
            .unwrap();
        tree.add_child(tree.root.unwrap(), "zzzz-last").unwrap();
        tree.items.set_expanded(1400, false);
        check(&tree, &mut prior, &mut bulk);
        check(&old, &mut prior, &mut bulk);
    }

    #[test]
    fn projection_reuse_matches_fresh_index_and_invalidates_on_offset_or_membership_change() {
        let root = PathBuf::from("D:\\");
        let mut lines = vec![(true, 0, root.to_string_lossy().into_owned())];
        for i in 0..66000 {
            lines.push((true, 1, format!("folder-{i:06}")));
            if i % 200 == 0 {
                lines.push((false, 2, "\u{d55c}\u{ae00}".into()));
            }
        }
        let mut tree = Tree::from_cache_lines(lines).unwrap();
        let mut cache = PageWireCache::default();
        let mut reference = PageWireCache::default();
        reference.disable_projection_reuse = true;
        let check = |tree: &Tree,
                     rules: &[&str],
                     cache: &mut PageWireCache,
                     reference: &mut PageWireCache| {
            let data = DiskView {
                version: VERSION,
                root: &root,
                serial: None,
                show_hidden: false,
                excluded: rules.iter().map(|s| s.to_string()).collect(),
                max_level: None,
                root_identity: None,
                cursor: None,
                lines: vec![],
                known: SaveKnown::All(tree.count()),
                complete: true,
                stamps: vec![],
                legacy_privileged_index: false,
            };
            let mut prior = Vec::new();
            let mut next = Vec::new();
            let a = write_tree_indexed(
                &mut prior,
                &data,
                tree,
                tree.count(),
                MAX_BYTES,
                Some(reference),
                None,
            )
            .unwrap()
            .unwrap();
            let b = write_tree_indexed(
                &mut next,
                &data,
                tree,
                tree.count(),
                MAX_BYTES,
                Some(cache),
                None,
            )
            .unwrap()
            .unwrap();
            assert_eq!(prior, next);
            assert_eq!(a.as_bytes(), b.as_bytes());
            assert_eq!(a.digest(), b.digest());
            assert!(b.retained_bytes() <= MAX_PROJECTION_CACHE);
            b
        };
        let old = check(&tree, &["skip-a"], &mut cache, &mut reference);
        tree.items.set_expanded(700, false);
        let same = check(&tree, &["skip-b"], &mut cache, &mut reference);
        assert!(
            old.shares(&same),
            "equal header length and unchanged membership"
        );
        let shifted = check(&tree, &["longer-rule"], &mut cache, &mut reference);
        assert!(!same.shares(&shifted));
        assert_ne!(same.first_offset(), shifted.first_offset());
        tree.remove(701);
        tree.add_child(tree.root.unwrap(), "A inserted").unwrap();
        let edited = check(&tree, &["longer-rule"], &mut cache, &mut reference);
        assert!(!shifted.shares(&edited));
        assert_ne!(shifted.as_bytes(), edited.as_bytes());
    }

    #[test]
    #[ignore = "owned 100k node cache disk generations with page and proof edits"]
    fn cached_page_run_disk_delta_contract() {
        let owned = topology_fixture();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(owned.clone());
        let root = PathBuf::from("D:\\");
        let path = owned.join("test.coverage-v5");
        let mut lines = vec![(true, 0, root.to_string_lossy().into_owned())];
        for i in 0..100000 {
            lines.push((true, 1, format!("folder-{i:07}")));
        }
        let mut tree = Tree::from_cache_lines(lines).unwrap();
        let cancel = AtomicBool::new(false);
        let mut pages = PageWireCache::default();
        let mut proofs = ProofWireCache::default();
        let base = sample().stamps.remove(0).1;
        let mut stamps: Vec<_> = (0..20000)
            .map(|i| {
                let mut stamp = base.clone();
                stamp.parent.identity.1 = i as u64;
                stamp.children = Arc::new(
                    (0..4)
                        .map(|j| (format!("child-{i:05}-{j}"), 0x10))
                        .collect(),
                );
                stamp
            })
            .collect();
        let mut initial_bytes = 0usize;
        let mut initial_parts = 0usize;
        for generation in 0..4 {
            if generation == 2 {
                tree.items.set_expanded(701, false);
                stamps[12345].parent.modified += 1;
            }
            if generation == 3 {
                tree.items.set_expanded(1401, false);
                Arc::make_mut(&mut stamps[5432].children).push(("new".into(), 0x10));
            }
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
                known: SaveKnown::All(tree.count()),
                complete: true,
                stamps: stamps.iter().enumerate().collect(),
                legacy_privileged_index: false,
            };
            let start = std::time::Instant::now();
            let result = chunks::save_indexed(&path, |w| {
                write_tree_indexed(
                    w,
                    &data,
                    &tree,
                    tree.count(),
                    MAX_BYTES,
                    Some(&mut pages),
                    Some(&mut proofs),
                )
            })
            .unwrap();
            let ms = start.elapsed().as_secs_f64() * 1000.;
            let mut expected = Vec::new();
            write_tree(&mut expected, &data, &tree, tree.count(), MAX_BYTES).unwrap();
            let actual = chunks::read(&path, &cancel).unwrap();
            assert_eq!(actual, expected);
            let decoded = read_compatible(&actual, &cancel).unwrap();
            assert_eq!(decoded.lines, tree.to_lines());
            assert_eq!(decoded.stamps.len(), stamps.len());
            match generation {
                0 => {
                    initial_bytes = result.bytes;
                    initial_parts = result.parts;
                    assert!(initial_bytes > 1024 * 1024);
                }
                1 => {
                    assert_eq!(result.bytes, 0);
                    assert_eq!(result.reused, initial_parts);
                    assert!(!result.manifest_changed);
                }
                _ => {
                    assert!(result.bytes > 0 && result.bytes < initial_bytes / 2);
                    assert!(result.reused > 0);
                    assert!(result.manifest_changed);
                }
            }
            assert!(pages.bytes <= MAX_WIRE_CACHE);
            assert!(proofs.bytes <= MAX_PROOF_WIRE);
            println!(
                "F10_DISK_GENERATION generation={generation} nodes={} proofs={} payload_bytes={} new_bytes={} reused={}/{} ms={ms:.3}",
                tree.count(),
                stamps.len(),
                actual.len(),
                result.bytes,
                result.reused,
                result.parts
            );
        }
    }

    #[test]
    #[ignore = "explicit 100k topology serialization A/B with warm COW pages and exact projection bytes"]
    fn cached_page_run_encoding_ab_benchmark() {
        use std::time::Instant;
        let root = PathBuf::from("D:\\");
        let mut lines = vec![(true, 0, root.to_string_lossy().into_owned())];
        for i in 0..100000 {
            lines.push((true, 1, format!("folder-{i:07}")));
            if i % 500 == 0 {
                lines.push((false, 2, "\u{d55c}\u{ae00}".into()));
            }
        }
        let mut tree = Tree::from_cache_lines(lines).unwrap();
        let mut a = PageWireCache::default();
        let mut b = PageWireCache::default();
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..6 {
            if round > 0 {
                tree.items.set_expanded(701 + round, false);
            }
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
                known: SaveKnown::All(tree.count()),
                complete: true,
                stamps: vec![],
                legacy_privileged_index: false,
            };
            let mut output = [Vec::new(), Vec::new()];
            let mut indexes = [None, None];
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = Instant::now();
                indexes[mode] = if mode == 0 {
                    write_tree_indexed_per_record(
                        &mut output[mode],
                        &data,
                        &tree,
                        tree.count(),
                        MAX_BYTES,
                        &mut a,
                    )
                    .unwrap()
                } else {
                    write_tree_indexed(
                        &mut output[mode],
                        &data,
                        &tree,
                        tree.count(),
                        MAX_BYTES,
                        Some(&mut b),
                        None,
                    )
                    .unwrap()
                };
                let ms = start.elapsed().as_secs_f64() * 1000.;
                if round > 0 {
                    times[mode].push(ms);
                }
                println!(
                    "F10_PAGE_RUN_AB round={round} mode={mode} nodes={} bytes={} cache_bytes={} ms={ms:.3}",
                    tree.count(),
                    output[mode].len(),
                    if mode == 0 { a.bytes } else { b.bytes }
                );
            }
            assert_eq!(output[0], output[1]);
            assert_eq!(
                indexes[0].as_ref().unwrap().as_bytes(),
                indexes[1].as_ref().unwrap().as_bytes()
            );
            assert_eq!(a.bytes, b.bytes);
        }
        for group in &mut times {
            group.sort_by(f64::total_cmp);
        }
        println!(
            "F10_PAGE_RUN_MEDIAN per_record_ms={:.3} bulk_ms={:.3}",
            times[0][2], times[1][2]
        );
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
        let SaveKnown::Sparse(known) = &mut bad.known else {
            panic!("raw test view");
        };
        Arc::make_mut(known).retain(|i| *i != 1);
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
        known: SaveKnown::Sparse(Arc::new(vec![0, 1, 3])),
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
