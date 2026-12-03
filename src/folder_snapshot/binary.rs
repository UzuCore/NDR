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
}
impl<W: Write> Encoder<W> {
    fn bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.writer.write_all(bytes)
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
    write_iter(writer, data, count, lines, limit)
}

fn write_iter<'a>(
    writer: impl Write,
    data: &DiskView<'_>,
    line_count: usize,
    lines: impl Iterator<Item = (bool, usize, &'a str)>,
    limit: usize,
) -> io::Result<()> {
    let mut out = Encoder {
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
    let mut written = 0;
    for (expanded, level, name) in lines {
        if level > 99 || written >= line_count {
            return Err(invalid());
        }
        out.byte(level as u8 | if expanded { 0x80 } else { 0 })?;
        out.text(name)?;
        written += 1;
    }
    if written != line_count {
        return Err(invalid());
    }
    out.count(data.known.len(), MAX_COVERED_PARENTS)?;
    for &id in &data.known {
        out.count(id, MAX_NODES)?;
    }
    out.count(data.stamps.len(), MAX_PARENTS)?;
    for &(id, stamp) in &data.stamps {
        out.count(id, MAX_NODES)?;
        out.identity(stamp.parent.identity)?;
        out.u64(stamp.parent.modified)?;
        out.u32(stamp.parent.attributes)?;
        out.count(stamp.children.len(), MAX_NODES)?;
        for (name, attrs) in stamp.children.iter() {
            out.text(name)?;
            out.u32(*attrs)?;
        }
    }
    out.finish()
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
    let known = input.vector(MAX_COVERED_PARENTS, 4, |input| Some(input.u32()? as usize))?;
    data.lines = lines;
    data.known = known;
    Some(data)
}
fn read_proofs(input: &mut Decoder<'_>) -> Option<Vec<(usize, Stamp)>> {
    let mut proof_budget = MAX_PROOF_BYTES;
    input.vector(MAX_PARENTS, 40, |input| {
        let id = input.count(MAX_NODES, 0)?;
        let parent = MetadataStamp {
            identity: input.identity()?,
            modified: input.u64()?,
            attributes: input.u32()?,
        };
        let mut child_budget = MAX_STAMP_BYTES.min(proof_budget);
        let max_children = child_budget / std::mem::size_of::<(String, u32)>();
        let children = input.vector(max_children, 8, |input| {
            let name = input.text()?;
            child_budget =
                child_budget.checked_sub(std::mem::size_of::<(String, u32)>() + name.len())?;
            Some((name, input.u32()?))
        })?;
        proof_budget =
            proof_budget.checked_sub(MAX_STAMP_BYTES.min(proof_budget) - child_budget + 128)?;
        Some((
            id,
            Stamp {
                parent,
                children: shared_children::owned(children),
            },
        ))
    })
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
    data.known = input.vector(MAX_COVERED_PARENTS, 4, |input| Some(input.u32()? as usize))?;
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
    let proofs = read_proofs(&mut input)?;
    if input.remaining != 0 {
        return None;
    }
    let Source::Segmented(reader) = input.source else {
        return None;
    };
    reader.finish_crc()?;
    data.stamps = paths_for_proof_names(
        tree.items.len(),
        tree.items
            .iter()
            .map(|item| (item.level, item.name.as_ref())),
        &data.known,
        proofs,
        cancel,
    )?;
    let restored = finish_decoded(data, tree, identity, root, true, cancel)?;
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
    mut lines: impl Iterator<Item = (usize, &'a str)>,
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
    let (level, name) = lines.next()?;
    if level != 0 || name.is_empty() {
        return None;
    }
    let mut path = PathBuf::from(name);
    if (name.contains(':') || name.starts_with(['/', '\\'])) && !name.ends_with('\\') {
        path.as_mut_os_string().push("\\");
    }
    let mut previous_level = 0;
    let mut proofs = proofs.into_iter().peekable();
    let mut stamps = Vec::with_capacity(proofs.len());
    let mut remaining = MAX_PROOF_BYTES;
    for (id, (level, name)) in std::iter::once((level, name)).chain(lines).enumerate() {
        if id & 255 == 0 && cancel.load(Ordering::Relaxed) {
            return None;
        }
        if id != 0 {
            if level == 0
                || level > previous_level + 1
                || name.is_empty()
                || name == "."
                || name == ".."
                || name.contains(['\\', '/', ':', '\0'])
            {
                return None;
            }
            if level <= previous_level {
                for _ in level..=previous_level {
                    if !path.pop() {
                        return None;
                    }
                }
            }
            path.push(name);
            if path.as_os_str().len() > MAX_STRING {
                return None;
            }
            previous_level = level;
        }
        if proofs.peek().is_some_and(|(next, _)| *next == id) {
            let (_, stamp) = proofs.next()?;
            let cost = stamp_bytes(&path, &stamp);
            if cost > MAX_STAMP_BYTES {
                return None;
            }
            remaining = remaining.checked_sub(cost)?;
            stamps.push((path.clone(), stamp));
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
