//! Bounded seek index for the initial, unverified F10 path preview.
//! The authoritative v5 payload, coverage and proof checks are unchanged.
//! A missing, stale or damaged index is only a missed optimization.
use super::*;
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
    rows: Vec<Row>,
    ancestors: Vec<(usize, usize)>,
}
impl Builder {
    pub(super) fn new(count: usize) -> Self {
        Self {
            rows: Vec::with_capacity(count),
            ancestors: Vec::new(),
        }
    }
    pub(super) fn record(&mut self, level: usize, name: &str, offset: usize) {
        self.record_hash(level, name_hash(name), offset);
    }
    pub(super) fn record_hash(&mut self, level: usize, hash: u32, offset: usize) {
        let id = self.rows.len();
        while self
            .ancestors
            .last()
            .is_some_and(|&(depth, _)| depth >= level)
        {
            let (_, parent) = self.ancestors.pop().unwrap();
            self.rows[parent].end = id as u32;
        }
        self.rows.push(Row {
            offset: offset as u32,
            end: 0,
            name_hash: hash,
        });
        self.ancestors.push((level, id));
    }
    pub(super) fn finish(mut self) -> Index {
        let end = self.rows.len();
        for (_, id) in self.ancestors {
            self.rows[id].end = end as u32;
        }
        Index {
            rows: Arc::new(self.rows),
        }
    }
}

#[derive(Clone)]
pub(super) struct Index {
    pub rows: Arc<Vec<Row>>,
}
impl Index {
    /// Keep the immutable offset table independent of proof/expansion
    /// generations. A separate small reference binds it to the manifest.
    pub(super) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + self.rows.len() * 12);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(self.rows.len() as u32).to_le_bytes());
        for row in self.rows.iter() {
            out.extend_from_slice(&row.offset.to_le_bytes());
            out.extend_from_slice(&row.end.to_le_bytes());
            out.extend_from_slice(&row.name_hash.to_le_bytes());
        }
        let crc = crc32fast::hash(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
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
