//! Bounded seek index for the initial, unverified F10 path preview.
//! The authoritative v5 payload, coverage and proof checks are unchanged.
//! A missing, stale or damaged index is only a missed optimization.
use super::*;
use sha2::{Digest, Sha256};
const MAGIC: &[u8; 8] = b"NDRFIP2\0";
pub(super) const MIN_NODES: usize = 65_536;
pub(super) const MAX_INDEX: usize = 8 + 4 + MAX_NODES * 12 + 4;
pub(super) const MAX_PREVIEW_NODES: usize = 2048;
pub(super) const MAX_PREVIEW_IO: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Row {
    pub offset: u32,
    pub end: u32,
    pub name_hash: u32,
}

/// Hash is only a candidate filter. Names read from authenticated payload
/// chunks must still compare equal, including for a Unicode hash collision.
pub(super) fn name_hash(name: &str) -> u32 {
    let mut hash = 2166136261u32;
    if name.is_ascii() {
        for b in name.bytes() {
            hash = (hash ^ u32::from(b.to_ascii_lowercase())).wrapping_mul(16777619);
        }
    } else {
        for b in name.to_lowercase().bytes() {
            hash = (hash ^ u32::from(b)).wrapping_mul(16777619);
        }
    }
    hash
}

pub(super) struct Builder {
    // Build the final little-endian wire table in place. Only the end
    // ordinal of each open ancestor needs patching before publication.
    bytes: Vec<u8>,
    count: usize,
    ancestors: Vec<(usize, usize)>,
}
impl Builder {
    pub(super) fn new(count: usize) -> Self {
        let mut bytes = Vec::with_capacity(16 + count * 12);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&0u32.to_le_bytes());
        Self {
            bytes,
            count: 0,
            ancestors: Vec::new(),
        }
    }
    pub(super) fn record(&mut self, level: usize, name: &str, offset: usize) {
        self.record_hash(level, name_hash(name), offset);
    }
    pub(super) fn record_hash(&mut self, level: usize, hash: u32, offset: usize) {
        let id = self.count;
        while self
            .ancestors
            .last()
            .is_some_and(|&(depth, _)| depth >= level)
        {
            let (_, parent) = self.ancestors.pop().unwrap();
            let at = 12 + parent * 12 + 4;
            self.bytes[at..at + 4].copy_from_slice(&(id as u32).to_le_bytes());
        }
        self.bytes.extend_from_slice(&(offset as u32).to_le_bytes());
        self.bytes.extend_from_slice(&0u32.to_le_bytes());
        self.bytes.extend_from_slice(&hash.to_le_bytes());
        self.count += 1;
        self.ancestors.push((level, id));
    }
    pub(super) fn finish(mut self) -> Index {
        let end = self.count;
        for (_, id) in self.ancestors {
            let at = 12 + id * 12 + 4;
            self.bytes[at..at + 4].copy_from_slice(&(end as u32).to_le_bytes());
        }
        self.bytes[8..12].copy_from_slice(&(end as u32).to_le_bytes());
        let crc = crc32fast::hash(&self.bytes);
        self.bytes.extend_from_slice(&crc.to_le_bytes());
        let digest = Sha256::digest(&self.bytes).into();
        Index {
            bytes: Arc::new(self.bytes),
            count: end,
            digest,
        }
    }
}

#[derive(Clone)]
pub(super) struct Index {
    bytes: Arc<Vec<u8>>,
    count: usize,
    digest: [u8; 32],
}
impl Index {
    /// Reuse the immutable final wire bytes AND their SHA-256 across
    /// proof/expansion generations. Do not retain a second row table.
    pub(super) fn as_bytes(&self) -> &[u8] {
        self.bytes.as_slice()
    }
    pub(super) fn digest(&self) -> &[u8; 32] {
        &self.digest
    }
    pub(super) fn count(&self) -> usize {
        self.count
    }
    pub(super) fn retained_bytes(&self) -> usize {
        self.bytes.capacity()
    }
    #[cfg(test)]
    pub(super) fn shares(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.bytes, &other.bytes)
    }
    #[cfg(test)]
    pub(super) fn first_offset(&self) -> u32 {
        u32::from_le_bytes(self.bytes[12..16].try_into().unwrap())
    }
}

/// Read-side view: validate the envelope, then decode only visited rows.
/// All accessed offsets and subtree ends are bounded. The full cache
/// admission never relies on these optional pointers.
pub(super) struct View {
    data: Vec<u8>,
    pub count: usize,
    payload_len: usize,
}
impl View {
    pub(super) fn open(data: Vec<u8>, payload_len: usize, cancel: &AtomicBool) -> Option<Self> {
        if cancel.load(Ordering::Relaxed)
            || data.len() < 28
            || data.len() > MAX_INDEX
            || !data.starts_with(MAGIC)
        {
            return None;
        }
        let (body, crc) = data.split_at(data.len() - 4);
        if crc32fast::hash(body) != u32::from_le_bytes(crc.try_into().ok()?) {
            return None;
        }
        let count = u32::from_le_bytes(body[8..12].try_into().ok()?) as usize;
        if count == 0 || count > MAX_NODES || body.len() != 12 + count * 12 {
            return None;
        }
        let view = Self {
            data,
            count,
            payload_len,
        };
        if view.row(0)?.end as usize != count {
            return None;
        }
        Some(view)
    }

    pub(super) fn row(&self, id: usize) -> Option<Row> {
        if id >= self.count {
            return None;
        }
        let start = 12 + id * 12;
        let bytes = self.data.get(start..start + 12)?;
        let offset = u32::from_le_bytes(bytes[..4].try_into().ok()?);
        let end = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
        let name_hash = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
        if offset == 0
            || (offset as usize).checked_add(5)? > self.payload_len.checked_sub(4)?
            || end as usize <= id
            || end as usize > self.count
        {
            return None;
        }
        Some(Row {
            offset,
            end,
            name_hash,
        })
    }
}

const REF_MAGIC: &[u8; 8] = b"NDRFIR2\0";
pub(super) const REF_BYTES: usize = 76;
pub(super) fn reference(manifest: &[u8; 32], index: &[u8; 32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(REF_BYTES);
    bytes.extend_from_slice(REF_MAGIC);
    bytes.extend_from_slice(manifest);
    bytes.extend_from_slice(index);
    let crc = crc32fast::hash(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    bytes
}
pub(super) fn index_digest(reference: &[u8], manifest: &[u8; 32]) -> Option<[u8; 32]> {
    if reference.len() != REF_BYTES
        || !reference.starts_with(REF_MAGIC)
        || reference.get(8..40)? != manifest
        || crc32fast::hash(&reference[..72]) != u32::from_le_bytes(reference[72..].try_into().ok()?)
    {
        return None;
    }
    reference[40..72].try_into().ok()
}

#[cfg(test)]
fn reference_rows(lines: &[folder_tree::Line]) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::with_capacity(lines.len());
    let mut ancestors: Vec<(usize, usize)> = Vec::new();
    let mut offset = 128usize;
    for (_, level, name) in lines {
        let id = rows.len();
        while ancestors.last().is_some_and(|(depth, _)| depth >= level) {
            let (_, parent) = ancestors.pop().unwrap();
            rows[parent].end = id as u32;
        }
        rows.push(Row {
            offset: offset as u32,
            end: 0,
            name_hash: name_hash(name),
        });
        ancestors.push((*level, id));
        offset += 5 + name.len();
    }
    let count = rows.len() as u32;
    for (_, id) in ancestors {
        rows[id].end = count;
    }
    rows
}
#[cfg(test)]
fn reference_encode(rows: &[Row]) -> (Vec<u8>, [u8; 32]) {
    let mut out = Vec::with_capacity(16 + rows.len() * 12);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    for row in rows {
        out.extend_from_slice(&row.offset.to_le_bytes());
        out.extend_from_slice(&row.end.to_le_bytes());
        out.extend_from_slice(&row.name_hash.to_le_bytes());
    }
    let crc = crc32fast::hash(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    let digest = Sha256::digest(&out).into();
    (out, digest)
}
#[cfg(test)]
fn wire_index(lines: &[folder_tree::Line]) -> Index {
    let mut builder = Builder::new(lines.len());
    let mut offset = 128usize;
    for (_, level, name) in lines {
        builder.record(*level, name, offset);
        offset += 5 + name.len();
    }
    builder.finish()
}
#[test]
fn direct_wire_table_preserves_legacy_subtree_ends_and_digest() {
    let lines = vec![
        (true, 0, "D:\\".into()),
        (true, 1, "alpha".into()),
        (false, 2, "\u{d55c}\u{ae00}".into()),
        (true, 3, "child".into()),
        (true, 1, "zeta".into()),
        (false, 2, "\u{0130}".into()),
    ];
    let rows = reference_rows(&lines);
    let (expected, digest) = reference_encode(&rows);
    let index = wire_index(&lines);
    assert_eq!(index.as_bytes(), expected);
    assert_eq!(*index.digest(), digest);
    assert_eq!(index.count(), lines.len());
    let cancel = AtomicBool::new(false);
    let view = View::open(expected, 1024, &cancel).unwrap();
    for (id, row) in rows.iter().enumerate() {
        assert_eq!(view.row(id), Some(*row));
    }
    assert_eq!(
        rows.iter().map(|r| r.end).collect::<Vec<_>>(),
        [6, 4, 4, 4, 6, 6]
    );
    assert!(index.shares(&index.clone()));
}
#[cfg(test)]
pub(super) fn benchmark_wire_reuse(lines: &[folder_tree::Line]) {
    let mut cold = [Vec::new(), Vec::new()];
    let mut warm = [Vec::new(), Vec::new()];
    let mut retained = [0, 0];
    for round in 0..7 {
        let mut reference = None;
        let mut current = None;
        for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            let t = std::time::Instant::now();
            if mode == 0 {
                let rows = reference_rows(lines);
                let (bytes, digest) = reference_encode(&rows);
                cold[0].push(t.elapsed().as_secs_f64() * 1000.);
                retained[0] = rows.capacity() * std::mem::size_of::<Row>();
                reference = Some((rows, bytes, digest));
            } else {
                let index = wire_index(lines);
                cold[1].push(t.elapsed().as_secs_f64() * 1000.);
                retained[1] = index.retained_bytes();
                current = Some(index);
            }
        }
        let (rows, expected, digest) = reference.unwrap();
        let index = current.unwrap();
        assert_eq!(index.as_bytes(), expected);
        assert_eq!(*index.digest(), digest);
        for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            let t = std::time::Instant::now();
            if mode == 0 {
                for _ in 0..3 {
                    std::hint::black_box(reference_encode(std::hint::black_box(&rows)));
                }
            } else {
                for _ in 0..3 {
                    let cloned = std::hint::black_box(&index).clone();
                    std::hint::black_box((cloned.as_bytes(), cloned.digest()));
                }
            }
            warm[mode].push(t.elapsed().as_secs_f64() * 1000. / 3.);
        }
    }
    for times in [&mut cold, &mut warm] {
        for group in times {
            group.sort_by(f64::total_cmp);
        }
    }
    println!(
        "F10_PROJECTION_WIRE_AB nodes={} cold_old_ms={:.3} cold_new_ms={:.3} warm_old_ms={:.3} warm_new_ms={:.6} retained_old={} retained_new={}",
        lines.len(),
        cold[0][3],
        cold[1][3],
        warm[0][3],
        warm[1][3],
        retained[0],
        retained[1]
    );
}
