//! Optional bounded substring candidate index. Exact matching remains the
//! caller's existing Unicode-aware search; hash collisions only add work.
use super::{Tree, item_pages::PAGE};
use std::{
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};
const BUCKETS: usize = 4096;
const MIN_NODES: usize = 8192;
const MAX_NODES: usize = 2_000_000;
const MAX_BYTES: usize = 24 * 1024 * 1024;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
#[derive(Debug)]
pub struct NameIndex {
    items: Weak<()>,
    root: Option<usize>,
    removed: Weak<Vec<bool>>,
    pages: Vec<Weak<()>>,
    live: Vec<u8>,
    updates: u8,
    // None means deliberately omitted: never interpret a saturated gram as empty.
    buckets: Vec<Option<Arc<Vec<u32>>>>,
}
fn bucket(bytes: &[u8]) -> usize {
    ((u32::from(bytes[0]) * 0x9e37)
        ^ (u32::from(bytes[1]) * 0x85eb)
        ^ (u32::from(bytes[2]) * 0xc2b2)) as usize
        & (BUCKETS - 1)
}
#[inline]
fn bucket_fixed([a, b, c]: [u8; 3]) -> usize {
    // Only the low 12 bits are used; wrapping u16 products preserve them.
    ((a as u16).wrapping_mul(0x9e37)
        ^ (b as u16).wrapping_mul(0x85eb)
        ^ (c as u16).wrapping_mul(0xc2b2)) as usize
        & (BUCKETS - 1)
}
fn is_marked(bits: &[u8], id: usize) -> bool {
    bits.get(id / 8).is_some_and(|b| b & (1 << (id % 8)) != 0)
}
fn mark(bits: &mut [u8], id: usize) {
    bits[id / 8] |= 1 << (id % 8);
}
// Construction uses unique Vecs; immutable finished postings are shared
// between incremental generations. A saturated bucket is always absent.
const POSTING_HEADER: usize = std::mem::size_of::<Vec<u32>>() + 2 * std::mem::size_of::<usize>();
struct Postings {
    buckets: Vec<Option<Vec<u32>>>,
    bytes: usize,
    limit: usize,
    // Leading grams already omitted for saturation can never become
    // useful again in this build. Adjacent sorted names often share them.
    saturated_prefix: [u8; 32],
    prefix_len: usize,
}
impl Postings {
    fn new(bytes: usize, len: usize) -> Self {
        Self {
            buckets: (0..BUCKETS).map(|_| Some(Vec::new())).collect(),
            bytes,
            limit: (len / 8).clamp(4096, 32768),
            saturated_prefix: [0; 32],
            prefix_len: 0,
        }
    }
    fn add(&mut self, tree: &Tree, i: usize, lower: &mut String) -> Option<()> {
        self.add_text(tree.items[i].name.as_ref(), u32::try_from(i).ok()?, lower)
    }
    fn add_text(&mut self, name: &str, id: u32, lower: &mut String) -> Option<()> {
        self.add_text_using::<false>(name, id, lower)
    }
    fn add_text_using<const LEGACY: bool>(
        &mut self,
        name: &str,
        id: u32,
        lower: &mut String,
    ) -> Option<()> {
        let unicode;
        let name = match name_case_using::<LEGACY>(name) {
            NameCase::LowerAscii => name,
            NameCase::UpperAscii => {
                lower.clear();
                lower.push_str(name);
                lower.make_ascii_lowercase();
                lower.as_str()
            }
            NameCase::Unicode => {
                unicode = name.to_lowercase();
                unicode.as_str()
            }
        };
        self.add_name_using::<LEGACY>(name.as_bytes(), id)
    }

    /// Return whether this bucket has been deliberately omitted. Neither
    /// collisions nor saturation may remove an ID from a retained list.
    #[inline]
    fn append_bucket(&mut self, b: usize, id: u32) -> Option<bool> {
        let slot = &mut self.buckets[b];
        let Some(list) = slot.as_mut() else {
            return Some(true);
        };
        if list.last() == Some(&id) {
            return Some(false);
        }
        let old = list.capacity();
        // Once the next distinct ID would saturate this posting, it is
        // discarded anyway. Do not double its allocation just to drop it.
        if list.len() >= self.limit {
            self.bytes = self.bytes.saturating_sub(old * std::mem::size_of::<u32>());
            *slot = None;
            return Some(true);
        }
        list.push(id);
        if list.capacity() != old {
            self.bytes = self
                .bytes
                .checked_add((list.capacity() - old) * std::mem::size_of::<u32>())?;
        }
        if self.bytes > MAX_BYTES {
            self.bytes = self
                .bytes
                .saturating_sub(list.capacity() * std::mem::size_of::<u32>());
            *slot = None;
            return Some(true);
        }
        Some(false)
    }

    #[cfg(test)]
    fn add_name(&mut self, bytes: &[u8], id: u32) -> Option<()> {
        self.add_name_using::<false>(bytes, id)
    }
    fn add_name_using<const LEGACY: bool>(&mut self, bytes: &[u8], id: u32) -> Option<()> {
        // A cached prefix is used ONLY for an exact byte match.
        // Preserve the two-byte overlap at its boundary.
        let skip = if self.prefix_len >= 3
            && bytes.starts_with(&self.saturated_prefix[..self.prefix_len])
        {
            self.prefix_len - 2
        } else {
            0
        };
        if !LEGACY {
            let mut grams = bytes[skip..].array_windows::<3>();
            let mut omitted = skip;
            for gram in grams.by_ref() {
                if !self.append_bucket(bucket_fixed(*gram), id)? {
                    break;
                }
                omitted += 1;
            }
            if omitted > 0 {
                let len = (omitted + 2)
                    .min(self.saturated_prefix.len())
                    .min(bytes.len());
                if len > skip + 2 {
                    self.saturated_prefix[..len].copy_from_slice(&bytes[..len]);
                    self.prefix_len = len;
                }
            }
            for gram in grams {
                self.append_bucket(bucket_fixed(*gram), id)?;
            }
            return Some(());
        }
        let mut grams = bytes[skip..].windows(3);
        let mut omitted = skip;
        for gram in grams.by_ref() {
            if !self.append_bucket(bucket(gram), id)? {
                break;
            }
            omitted += 1;
        }
        if omitted > 0 {
            let len = (omitted + 2)
                .min(self.saturated_prefix.len())
                .min(bytes.len());
            if len > skip + 2 {
                self.saturated_prefix[..len].copy_from_slice(&bytes[..len]);
                self.prefix_len = len;
            }
        }
        for gram in grams {
            self.append_bucket(bucket(gram), id)?;
        }
        Some(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NameCase {
    LowerAscii,
    UpperAscii,
    Unicode,
}

/// Classify eight ASCII bytes at once. Each lane has its high bit
/// clear, so adding either constant cannot carry into the next lane.
/// The difference between >= 'A' and >= '[' detects uppercase only.
/// Non-ASCII takes the unchanged full Unicode lowercase path.
#[cfg(test)]
fn name_case(name: &str) -> NameCase {
    name_case_using::<false>(name)
}
#[inline]
fn name_case_using<const LEGACY: bool>(name: &str) -> NameCase {
    const HIGH: u64 = 0x8080_8080_8080_8080;
    const A: u64 = 0x3f3f_3f3f_3f3f_3f3f;
    const AFTER_Z: u64 = 0x2525_2525_2525_2525;
    let bytes = name.as_bytes();
    if !LEGACY && (8..=16).contains(&bytes.len()) {
        // Two possibly overlapping full words cover every byte. Avoid
        // copying and zero-padding the tail of common short names.
        let a = u64::from_ne_bytes(*bytes.first_chunk::<8>().unwrap());
        let b = u64::from_ne_bytes(*bytes.last_chunk::<8>().unwrap());
        if (a | b) & HIGH != 0 {
            return NameCase::Unicode;
        }
        let upper = ((a + A) & !(a + AFTER_Z)) | ((b + A) & !(b + AFTER_Z));
        return if upper & HIGH != 0 {
            NameCase::UpperAscii
        } else {
            NameCase::LowerAscii
        };
    }
    let (words, tail) = bytes.as_chunks::<8>();
    let mut upper = 0;
    for word in words {
        let n = u64::from_ne_bytes(*word);
        if n & HIGH != 0 {
            return NameCase::Unicode;
        }
        upper |= (n + A) & !(n + AFTER_Z) & HIGH;
    }
    let mut last = [0; 8];
    last[..tail.len()].copy_from_slice(tail);
    let n = u64::from_ne_bytes(last);
    if n & HIGH != 0 {
        return NameCase::Unicode;
    }
    upper |= (n + A) & !(n + AFTER_Z) & HIGH;
    if upper != 0 {
        NameCase::UpperAscii
    } else {
        NameCase::LowerAscii
    }
}

impl NameIndex {
    fn empty(tree: &Tree, updates: u8) -> Self {
        Self {
            items: Arc::downgrade(&tree.items.topology),
            root: tree.root,
            removed: Arc::downgrade(&tree.removed.0),
            pages: tree
                .items
                .page_versions()
                .iter()
                .map(Arc::downgrade)
                .collect(),
            live: vec![0; tree.items.len().div_ceil(8)],
            updates,
            buckets: Vec::with_capacity(BUCKETS),
        }
    }
    fn base_bytes(&self) -> usize {
        self.buckets.capacity() * std::mem::size_of::<Option<Arc<Vec<u32>>>>()
            + BUCKETS * POSTING_HEADER
            + self.pages.capacity() * std::mem::size_of::<Weak<()>>()
            + self.live.capacity()
    }
    fn bytes(&self) -> usize {
        self.base_bytes()
            + self
                .buckets
                .iter()
                .flatten()
                .map(|v| v.capacity() * std::mem::size_of::<u32>())
                .sum::<usize>()
    }
    fn build(tree: &Tree, cancel: &AtomicBool) -> Option<Self> {
        Self::build_using::<false>(tree, cancel)
    }
    fn build_using<const LEGACY: bool>(tree: &Tree, cancel: &AtomicBool) -> Option<Self> {
        if tree.items.len() > MAX_NODES {
            return None;
        }
        let mut index = Self::empty(tree, 0);
        let mut postings = Postings::new(index.base_bytes(), tree.items.len());
        let mut lower = String::new();
        let mut at = tree.root;
        let mut seen = 0usize;
        let mut cached_page = usize::MAX;
        let mut page: &[super::Item] = &[];
        while let Some(i) = at {
            if seen % 128 == 0 && cancel.load(Ordering::Relaxed) {
                return None;
            }
            seen += 1;
            let item = if LEGACY {
                &tree.items[i]
            } else {
                let p = i / PAGE;
                if p != cached_page {
                    page = tree.items.wire_page_at(p)?.as_slice();
                    cached_page = p;
                }
                &page[i % PAGE]
            };
            at = item.child.or(item.next).or_else(|| tree.next_any(i));
            mark(&mut index.live, i);
            postings.add_text_using::<LEGACY>(
                item.name.as_ref(),
                u32::try_from(i).ok()?,
                &mut lower,
            )?;
        }
        index
            .buckets
            .extend(postings.buckets.into_iter().map(|v| v.map(Arc::new)));
        debug_assert!(index.bytes() <= MAX_BYTES);
        (!cancel.load(Ordering::Relaxed)).then_some(index)
    }
    // Reuse postings of unchanged name pages, rehash only changed/new
    // pages, and rank every candidate in CURRENT preorder. An omitted
    // bucket remains omitted, so partial reuse can never hide a match.
    // Rebuild periodically and on broad replacement to recover saturated
    // buckets and bound the cost of incremental preparation.
    fn update(tree: &Tree, old: &Self, cancel: &AtomicBool) -> Option<Self> {
        if tree.items.len() > MAX_NODES || old.root != tree.root || old.updates >= 8 {
            return None;
        }
        let versions = tree.items.page_versions();
        let changed: Vec<bool> = versions
            .iter()
            .enumerate()
            .map(|(i, v)| {
                old.pages
                    .get(i)
                    .is_none_or(|old| old.as_ptr() != Arc::as_ptr(v))
            })
            .collect();
        if changed.iter().filter(|&&v| v).count() > versions.len().div_ceil(4).max(2) {
            return None;
        }
        const DIRTY: u32 = 1 << 31;
        let mut next = Self::empty(tree, old.updates + 1);
        let mut rank = vec![u32::MAX; tree.items.len()];
        let mut added = Vec::new();
        let mut at = tree.root;
        let mut seen = 0u32;
        while let Some(i) = at {
            if seen % 128 == 0 && cancel.load(Ordering::Relaxed) {
                return None;
            }
            let dirty = changed[i / PAGE] || !is_marked(&old.live, i);
            rank[i] = seen | if dirty { DIRTY } else { 0 };
            seen += 1;
            mark(&mut next.live, i);
            if dirty {
                added.push(i);
            }
            at = tree.next_any(i);
        }
        if added.len() > tree.items.len().div_ceil(3).max(1024) {
            return None;
        }
        let mut delta = Postings::new(next.base_bytes(), tree.items.len());
        for (b, slot) in old.buckets.iter().enumerate() {
            if slot.is_none() {
                delta.buckets[b] = None;
            }
        }
        let mut lower = String::new();
        for (i, id) in added.into_iter().enumerate() {
            if i % 128 == 0 && cancel.load(Ordering::Relaxed) {
                return None;
            }
            delta.add(tree, id, &mut lower)?;
        }
        let mut bytes = next.base_bytes();
        let limit = delta.limit;
        for (prior, changes) in old.buckets.iter().zip(delta.buckets) {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let (Some(prior), Some(changes)) = (prior, changes) else {
                next.buckets.push(None);
                continue;
            };
            // A single rank check proves every retained ID is unchanged and
            // remains ordered. Share those immutable posting lists directly.
            let mut prev = None;
            let keep_all = changes.is_empty()
                && prior.len() <= limit
                && prior.iter().all(|&id| {
                    let r = rank.get(id as usize).copied().unwrap_or(u32::MAX);
                    let ok = r < DIRTY && prev.is_none_or(|p| p < r);
                    prev = Some(r);
                    ok
                });
            let list = if keep_all {
                prior.clone()
            } else {
                let mut retained = Vec::with_capacity(prior.len());
                let mut previous = None;
                let mut ordered = true;
                for &id in prior.iter() {
                    let r = rank.get(id as usize).copied().unwrap_or(u32::MAX);
                    if r < DIRTY {
                        ordered &= previous.is_none_or(|p| p < r);
                        previous = Some(r);
                        retained.push(id);
                    }
                }
                if retained.len() + changes.len() > limit {
                    next.buckets.push(None);
                    continue;
                }
                if !ordered {
                    retained.sort_unstable_by_key(|&id| rank[id as usize]);
                }
                if changes.is_empty() {
                    Arc::new(retained)
                } else if retained.is_empty() {
                    Arc::new(changes)
                } else {
                    // Both streams are now in the current preorder. Merge
                    // linearly instead of sorting every retained posting.
                    let mut ids = Vec::with_capacity(retained.len() + changes.len());
                    let (mut a, mut b) = (0, 0);
                    while a < retained.len() && b < changes.len() {
                        if rank[retained[a] as usize] < (rank[changes[b] as usize] & !DIRTY) {
                            ids.push(retained[a]);
                            a += 1;
                        } else {
                            ids.push(changes[b]);
                            b += 1;
                        }
                    }
                    ids.extend_from_slice(&retained[a..]);
                    ids.extend_from_slice(&changes[b..]);
                    Arc::new(ids)
                }
            };
            let size = list.capacity() * std::mem::size_of::<u32>();
            if bytes + size > MAX_BYTES {
                next.buckets.push(None);
            } else {
                bytes += size;
                next.buckets.push(Some(list));
            }
        }
        debug_assert!(next.bytes() <= MAX_BYTES);
        (!cancel.load(Ordering::Relaxed)).then_some(next)
    }
    #[cfg(test)]
    pub(crate) fn benchmark_cold_build_ab(tree: &Tree) {
        let cancel = AtomicBool::new(false);
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..7 {
            let mut indexes = [None, None];
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = std::time::Instant::now();
                let index = match mode {
                    0 => Self::build_using::<true>(tree, &cancel),
                    _ => Self::build(tree, &cancel),
                }
                .unwrap();
                let ms = start.elapsed().as_secs_f64() * 1000.;
                println!(
                    "COLD_INDEX_AB nodes={} mode={mode} round={round} ms={ms:.3} bytes={}",
                    tree.count(),
                    index.bytes()
                );
                times[mode].push(ms);
                indexes[mode] = Some(index);
            }
            let prior = indexes[0].take().unwrap();
            for candidate in indexes.into_iter().flatten() {
                assert_eq!(prior.buckets, candidate.buckets);
                assert_eq!(prior.live, candidate.live);
                assert_eq!(prior.bytes(), candidate.bytes());
                assert!(candidate.matches_model(tree));
            }
        }
        for t in &mut times {
            t.sort_by(f64::total_cmp);
        }
        println!(
            "COLD_INDEX_MEDIAN nodes={} prior_ms={:.3} new_ms={:.3}",
            tree.count(),
            times[0][3],
            times[1][3]
        );
    }
    pub fn matches_model(&self, tree: &Tree) -> bool {
        self.root == tree.root
            && self.items.as_ptr() == Arc::as_ptr(&tree.items.topology)
            && self.removed.as_ptr() == Arc::as_ptr(&tree.removed.0)
            && self.items.strong_count() > 0
            && self.removed.strong_count() > 0
    }
    pub fn candidate_bucket(&self, query: &str) -> Option<usize> {
        query
            .as_bytes()
            .windows(3)
            .map(bucket)
            .filter(|&b| self.buckets[b].is_some())
            .min_by_key(|&b| self.buckets[b].as_ref().map_or(usize::MAX, |v| v.len()))
    }
    pub fn candidate(&self, bucket: usize, next: usize) -> Option<usize> {
        Some(*self.buckets.get(bucket)?.as_ref()?.get(next)? as usize)
    }
    pub fn candidate_count(&self, bucket: usize) -> usize {
        self.buckets
            .get(bucket)
            .and_then(Option::as_ref)
            .map_or(0, |v| v.len())
    }
}
#[derive(Debug)]
pub struct NameIndexJob {
    cancel: Arc<AtomicBool>,
    result: Arc<Mutex<Option<Arc<NameIndex>>>>,
    items: Weak<()>,
    root: Option<usize>,
    removed: Weak<Vec<bool>>,
}
impl Drop for NameIndexJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
impl NameIndexJob {
    pub fn start_reusing(tree: &Tree, previous: Option<&Self>) -> Option<Arc<Self>> {
        if !(MIN_NODES..=MAX_NODES).contains(&tree.items.len()) {
            return None;
        }
        if ACTIVE
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let result = Arc::new(Mutex::new(None));
        let job = Arc::new(Self {
            cancel: cancel.clone(),
            result: result.clone(),
            items: Arc::downgrade(&tree.items.topology),
            root: tree.root,
            removed: Arc::downgrade(&tree.removed.0),
        });
        let snapshot = tree.clone();
        let previous = previous.and_then(|job| job.result.try_lock().ok()?.clone());
        struct Slot;
        impl Drop for Slot {
            fn drop(&mut self) {
                ACTIVE.store(0, Ordering::Release);
            }
        }
        if thread::Builder::new()
            .name("ndr-f10-name-index".into())
            .spawn(move || {
                let _slot = Slot;
                let updated = previous
                    .as_ref()
                    .and_then(|old| NameIndex::update(&snapshot, old, &cancel));
                // Release obsolete postings before a fallback full build.
                drop(previous);
                if let Some(index) = updated.or_else(|| {
                    (!cancel.load(Ordering::Relaxed))
                        .then(|| NameIndex::build(&snapshot, &cancel))
                        .flatten()
                }) {
                    if let Ok(mut slot) = result.lock() {
                        *slot = Some(Arc::new(index));
                    }
                }
            })
            .is_err()
        {
            ACTIVE.store(0, Ordering::Release);
            return None;
        }
        Some(job)
    }
    pub fn matches_model(&self, tree: &Tree) -> bool {
        self.root == tree.root
            && self.items.as_ptr() == Arc::as_ptr(&tree.items.topology)
            && self.removed.as_ptr() == Arc::as_ptr(&tree.removed.0)
    }
    pub fn ready(&self, tree: &Tree) -> Option<Arc<NameIndex>> {
        let index = self.result.try_lock().ok()?.clone()?;
        index.matches_model(tree).then_some(index)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "explicit million-node fixed-gram, short-name and page traversal A/B"]
    fn million_fixed_gram_ab_benchmark() {
        let mut lines = Vec::with_capacity(1_000_001);
        lines.push((true, 0, "D:\\".into()));
        for i in 0..1_000_000 {
            lines.push((
                true,
                1,
                format!(
                    "{}-{i:07}",
                    if i % 1009 == 0 {
                        "unusual-needle"
                    } else {
                        "folder"
                    }
                ),
            ));
        }
        let tree = Tree::from_owned_lines(lines).unwrap();
        NameIndex::benchmark_cold_build_ab(&tree);
        let cancel = AtomicBool::new(false);
        let index = NameIndex::build(&tree, &cancel).unwrap();
        for query in ["unusual-needle", "folder", "0000", "999999", "not-found"] {
            assert_eq!(
                exact_matches(&index, &tree, query),
                reference_matches(&tree, query)
            );
        }
    }
    #[test]
    fn fixed_gram_hash_matches_reference_and_edited_tree() {
        for a in 0..=255u8 {
            for b in 0..=255u8 {
                for c in [0, 1, 31, 65, 97, 127, 128, 255] {
                    assert_eq!(bucket_fixed([a, b, c]), bucket(&[a, b, c]));
                }
            }
        }
        let mut tree = update_fixture(80, 128);
        edit_fixture(&mut tree, 15, 128);
        let cancel = AtomicBool::new(false);
        let old = NameIndex::build_using::<true>(&tree, &cancel).unwrap();
        let new = NameIndex::build(&tree, &cancel).unwrap();
        assert_eq!(old.buckets, new.buckets);
        assert_eq!(old.live, new.live);
        assert_eq!(old.bytes(), new.bytes());
        for query in ["needle", "folder", "a-new", "\u{d55c}\u{ae00}", "missing"] {
            assert_eq!(
                exact_matches(&new, &tree, query),
                reference_matches(&tree, query)
            );
        }
        cancel.store(true, Ordering::Relaxed);
        assert!(NameIndex::build(&tree, &cancel).is_none());
    }
    #[test]
    fn saturated_prefix_reuse_matches_unoptimized_postings() {
        let mut optimized = Postings::new(0, 8192);
        let mut reference = Postings::new(0, 8192);
        optimized.limit = 17;
        reference.limit = 17;
        for id in 0..4000u32 {
            // Repeated prefixes, suffix boundary, Unicode and very short names.
            let name = match id % 11 {
                0 => format!("unrelated-{id:08}"),
                1 => format!("folder-{}-suffix", id % 300),
                2 => format!("folder-long-shared-prefix-{:08}", id),
                3 => format!("folder-\u{d55c}\u{ae00}-{id}"),
                4 => String::from(""),
                5 => String::from("ab"),
                _ => format!("folder-00000{:03}", id % 300),
            };
            optimized.add_name(name.as_bytes(), id).unwrap();
            for gram in name.as_bytes().windows(3) {
                reference.append_bucket(bucket(gram), id).unwrap();
            }
        }
        assert_eq!(optimized.buckets, reference.buckets);
        assert_eq!(optimized.bytes, reference.bytes);
        assert!(optimized.prefix_len >= 3);
    }

    #[test]
    fn packed_ascii_case_matches_scalar_and_unicode_reference() {
        fn reference(s: &str) -> NameCase {
            if !s.is_ascii() {
                NameCase::Unicode
            } else if s.bytes().any(|b| b.is_ascii_uppercase()) {
                NameCase::UpperAscii
            } else {
                NameCase::LowerAscii
            }
        }
        for len in 0usize..=40 {
            let mut bytes = vec![b'x'; len];
            assert_eq!(
                name_case(std::str::from_utf8(&bytes).unwrap()),
                NameCase::LowerAscii
            );
            for i in 0..len {
                for byte in 0..=127u8 {
                    bytes[i] = byte;
                    let name = std::str::from_utf8(&bytes).unwrap();
                    assert_eq!(name_case(name), reference(name));
                }
                bytes[i] = b'x';
                for word in ["\u{ac00}", "\u{0130}", "\u{039f}\u{03a3}", "\u{1f600}"] {
                    let name = format!("{}{word}{}", "x".repeat(i), "y".repeat(len - i));
                    assert_eq!(name_case(&name), reference(&name));
                }
            }
        }
        let mut optimized = Postings::new(0, 8192);
        let mut exact = Postings::new(0, 8192);
        optimized.limit = 5;
        exact.limit = 5;
        let mut lower = String::new();
        for id in 0..20000u32 {
            let name = match id % 17 {
                0 => format!("Prefix-{:08}-\u{d55c}\u{ae00}", id),
                1 => format!("OTHER-{id:08}"),
                2 => format!("folder-{}", id % 3),
                _ => format!("folder-common-{:08}", id % 10000),
            };
            optimized.add_text(&name, id, &mut lower).unwrap();
            for gram in name.to_lowercase().as_bytes().windows(3) {
                exact.append_bucket(bucket(gram), id).unwrap();
            }
        }
        assert_eq!(optimized.buckets, exact.buckets);
        assert_eq!(optimized.bytes, exact.bytes);
    }

    #[test]
    #[ignore = "million-node same-model A/B for cold name index construction"]
    fn million_name_build_ab_benchmark() {
        // Previous append/growth, prefix and scalar casing rules.
        fn old_append(postings: &mut Postings, b: usize, id: u32) -> bool {
            let slot = &mut postings.buckets[b];
            let Some(list) = slot.as_mut() else {
                return true;
            };
            if list.last() == Some(&id) {
                return false;
            }
            let old = list.capacity();
            list.push(id);
            postings.bytes = postings
                .bytes
                .checked_add((list.capacity() - old) * 4)
                .unwrap();
            if list.len() > postings.limit || postings.bytes > MAX_BYTES {
                postings.bytes = postings.bytes.saturating_sub(list.capacity() * 4);
                *slot = None;
                true
            } else {
                false
            }
        }
        fn prior(postings: &mut Postings, bytes: &[u8], id: u32) {
            let skip = if postings.prefix_len >= 3
                && bytes.starts_with(&postings.saturated_prefix[..postings.prefix_len])
            {
                postings.prefix_len - 2
            } else {
                0
            };
            let mut grams = bytes[skip..].windows(3);
            let mut omitted = skip;
            for gram in grams.by_ref() {
                if !old_append(postings, bucket(gram), id) {
                    break;
                }
                omitted += 1;
            }
            if omitted > 0 {
                let len = (omitted + 2)
                    .min(postings.saturated_prefix.len())
                    .min(bytes.len());
                if len > skip + 2 {
                    postings.saturated_prefix[..len].copy_from_slice(&bytes[..len]);
                    postings.prefix_len = len;
                }
            }
            for gram in grams {
                old_append(postings, bucket(gram), id);
            }
        }
        let mut lines = Vec::with_capacity(1_000_001);
        lines.push((true, 0, "D:\\".into()));
        for i in 0..1_000_000 {
            lines.push((
                true,
                1,
                format!(
                    "{}-{i:07}",
                    if i % 1009 == 0 {
                        "unusual-needle"
                    } else {
                        "folder"
                    }
                ),
            ));
        }
        let tree = Tree::from_owned_lines(lines).unwrap();
        let cancel = AtomicBool::new(false);
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..3 {
            let mut indexes = [None, None];
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = std::time::Instant::now();
                let index = if mode == 0 {
                    let mut index = NameIndex::empty(&tree, 0);
                    let mut postings = Postings::new(index.base_bytes(), tree.items.len());
                    let mut at = tree.root;
                    let mut seen = 0usize;
                    let mut lower = String::new();
                    while let Some(i) = at {
                        if seen % 128 == 0 {
                            assert!(!cancel.load(Ordering::Relaxed));
                        }
                        seen += 1;
                        at = tree.next_any(i);
                        mark(&mut index.live, i);
                        let name = tree.items[i].name.as_ref();
                        let unicode;
                        let name = if name.is_ascii() {
                            if name.bytes().any(|b| b.is_ascii_uppercase()) {
                                lower.clear();
                                lower.push_str(name);
                                lower.make_ascii_lowercase();
                                lower.as_str()
                            } else {
                                name
                            }
                        } else {
                            unicode = name.to_lowercase();
                            unicode.as_str()
                        };
                        prior(&mut postings, name.as_bytes(), i as u32);
                    }
                    index
                        .buckets
                        .extend(postings.buckets.into_iter().map(|v| v.map(Arc::new)));
                    index
                } else {
                    NameIndex::build(&tree, &cancel).unwrap()
                };
                let ms = start.elapsed().as_secs_f64() * 1000.;
                println!(
                    "F10_BUILD_AB round={round} mode={mode} nodes={} ms={ms:.3} bytes={}",
                    tree.count(),
                    index.bytes()
                );
                times[mode].push(ms);
                indexes[mode] = Some(index);
            }
            let a = indexes[0].take().unwrap();
            let b = indexes[1].take().unwrap();
            assert_eq!(a.buckets, b.buckets);
            assert_eq!(a.live, b.live);
            assert_eq!(a.bytes(), b.bytes());
            assert_eq!(
                exact_matches(&a, &tree, "unusual-needle"),
                exact_matches(&b, &tree, "unusual-needle")
            );
        }
        for group in &mut times {
            group.sort_by(f64::total_cmp);
        }
        println!(
            "F10_BUILD_MEDIAN old_ms={:.3} new_ms={:.3}",
            times[0][1], times[1][1]
        );
    }

    #[test]
    #[ignore = "explicit million-folder index benchmark"]
    fn million_folder_index_candidate_benchmark() {
        let mut lines = Vec::with_capacity(1_000_002);
        lines.push((true, 0, "D:\\".into()));
        for i in 0..1_000_000 {
            lines.push((
                true,
                1,
                format!(
                    "{}-{i:07}",
                    if i % 1009 == 0 {
                        "unusual-needle"
                    } else {
                        "folder"
                    }
                ),
            ));
        }
        let tree = Tree::from_owned_lines(lines).unwrap();
        let cancel = AtomicBool::new(false);
        let start = std::time::Instant::now();
        let index = NameIndex::build(&tree, &cancel).unwrap();
        let build_ms = start.elapsed().as_secs_f64() * 1000.;
        let query = "unusual-needle";
        let start = std::time::Instant::now();
        let bucket = index.candidate_bucket(query).unwrap();
        let candidates = index.candidate_count(bucket);
        let found = (0..candidates)
            .filter_map(|n| index.candidate(bucket, n))
            .filter(|&i| tree.items[i].name.contains(query))
            .collect::<Vec<_>>();
        let indexed_ms = start.elapsed().as_secs_f64() * 1000.;
        let start = std::time::Instant::now();
        let mut expected = Vec::new();
        let mut at = tree.root;
        while let Some(i) = at {
            if tree.items[i].name.contains(query) {
                expected.push(i);
            }
            at = tree.next_any(i);
        }
        let full_ms = start.elapsed().as_secs_f64() * 1000.;
        assert_eq!(found, expected);
        assert_eq!(found.len(), 992);
        assert!(candidates < tree.count() / 5);
        let bytes = index
            .buckets
            .iter()
            .flatten()
            .map(|v| v.capacity() * std::mem::size_of::<u32>())
            .sum::<usize>()
            + index.buckets.capacity() * std::mem::size_of::<Option<Vec<u32>>>();
        assert!(bytes <= MAX_BYTES);
        eprintln!(
            "F10_MILLION_INDEX nodes={} candidates={candidates} matches={} postings_bytes={bytes} build_ms={build_ms:.3} reference_ms={full_ms:.3} indexed_ms={indexed_ms:.3}",
            tree.count(),
            found.len()
        );
    }

    fn exact_matches(index: &NameIndex, tree: &Tree, query: &str) -> Vec<usize> {
        let exact = |i: usize| tree.items[i].name.to_lowercase().contains(query);
        if let Some(b) = index.candidate_bucket(query) {
            (0..index.candidate_count(b))
                .filter_map(|i| index.candidate(b, i))
                .filter(|&i| exact(i))
                .collect()
        } else {
            let mut result = Vec::new();
            let mut at = tree.root;
            while let Some(i) = at {
                if exact(i) {
                    result.push(i);
                }
                at = tree.next_any(i);
            }
            result
        }
    }
    fn reference_matches(tree: &Tree, query: &str) -> Vec<usize> {
        let mut at = tree.root;
        let mut out = Vec::new();
        while let Some(i) = at {
            if tree.items[i].name.to_lowercase().contains(query) {
                out.push(i);
            }
            at = tree.next_any(i);
        }
        out
    }
    fn update_fixture(branches: usize, children: usize) -> Tree {
        let mut lines = vec![(true, 0, "D:\\".into())];
        for b in 0..branches {
            lines.push((true, 1, format!("branch-{b:05}")));
            for i in 0..children {
                lines.push((
                    true,
                    2,
                    format!("{}-{i:04}", if i % 37 == 0 { "needle" } else { "folder" }),
                ));
            }
        }
        Tree::from_owned_lines(lines).unwrap()
    }
    fn edit_fixture(tree: &mut Tree, branch: usize, children: usize) {
        let parent = tree.find_path(&format!("D:\\branch-{branch:05}")).unwrap();
        let mut names = (0..children)
            .filter(|&i| i != 0)
            .map(|i| format!("{}-{i:04}", if i % 37 == 0 { "needle" } else { "folder" }))
            .collect::<Vec<_>>();
        names.push("a-new-needle".into());
        names.push("\u{d55c}\u{ae00}-NEEDLE".into());
        names.sort_by_key(|s| s.to_lowercase());
        assert!(tree.reconcile_children(parent, names).unwrap());
        tree.assign_rows();
    }
    #[test]
    fn incremental_index_preserves_exact_matches_preorder_and_coverage() {
        let cancel = AtomicBool::new(false);
        let mut tree = update_fixture(80, 128);
        let old = NameIndex::build(&tree, &cancel).unwrap();
        let snapshot = tree.clone();
        let prior = exact_matches(&old, &snapshot, "needle");
        edit_fixture(&mut tree, 15, 128);
        assert!(!old.matches_model(&tree));
        let revised = NameIndex::update(&tree, &old, &cancel).unwrap();
        assert_eq!(revised.updates, 1);
        assert!(revised.matches_model(&tree));
        assert!(revised.bytes() <= MAX_BYTES);
        assert!(
            old.buckets
                .iter()
                .zip(&revised.buckets)
                .any(|(a, b)| matches!((a,b),(Some(a),Some(b)) if !a.is_empty()&&Arc::ptr_eq(a,b))),
            "unchanged postings must remain shared"
        );
        for q in [
            "needle",
            "a-new",
            "folder",
            "\u{d55c}\u{ae00}",
            "branch-000",
            "missing",
        ] {
            assert_eq!(
                exact_matches(&revised, &tree, q),
                reference_matches(&tree, q),
                "{q}"
            );
        }
        assert_eq!(exact_matches(&old, &snapshot, "needle"), prior);
        assert_eq!(reference_matches(&tree, "needle").len(), prior.len() + 1);
        // Equal-name geometry-only pages retain their versions after a
        // suffix rebuild. Actual names must invalidate the corresponding page.
        let mut versions = tree
            .items
            .page_versions()
            .iter()
            .map(Arc::downgrade)
            .collect::<Vec<_>>();
        let root = tree.root.unwrap();
        tree.set_expanded(root, false, false);
        assert!(revised.matches_model(&tree));
        assert!(
            versions
                .iter()
                .zip(tree.items.page_versions())
                .all(|(a, b)| a.as_ptr() == Arc::as_ptr(b))
        );
        tree.set_expanded(root, true, false);
        let id = tree.find_path("D:\\branch-00015\\a-new-needle").unwrap();
        tree.items[id].name = "a-renamed".into();
        assert!(!revised.matches_model(&tree));
        assert_ne!(
            versions[id / PAGE].as_ptr(),
            Arc::as_ptr(&tree.items.page_versions()[id / PAGE])
        );
        versions.clear();
        let twice = NameIndex::update(&tree, &revised, &cancel).unwrap();
        assert_eq!(
            exact_matches(&twice, &tree, "needle"),
            reference_matches(&tree, "needle")
        );
        cancel.store(true, Ordering::Relaxed);
        assert!(NameIndex::update(&tree, &twice, &cancel).is_none());
    }
    #[test]
    fn incremental_index_handles_reordered_subtree_and_periodic_full_rebuild() {
        let cancel = AtomicBool::new(false);
        let mut tree = update_fixture(100, 128);
        let mut index = NameIndex::build(&tree, &cancel).unwrap();
        let root = tree.root.unwrap();
        // Reorder a whole subtree by changing only its root's name and
        // links. Descendant pages may be unchanged, but their old posting
        // order is not. Public reconciliation preserves unaffected IDs.
        let first = tree.items[root].child.unwrap();
        let second = tree.items[first].next.unwrap();
        let third = tree.items[second].next.unwrap();
        tree.items[root].child = Some(second);
        tree.items[second].next = Some(first);
        tree.items[first].next = Some(third);
        let revised = NameIndex::update(&tree, &index, &cancel).unwrap();
        for q in ["needle", "folder", "branch-000"] {
            assert_eq!(
                exact_matches(&revised, &tree, q),
                reference_matches(&tree, q)
            );
        }
        index = revised;
        // Restore the original sibling ordering before ordinary edits.
        tree.items[root].child = Some(first);
        tree.items[first].next = Some(second);
        tree.items[second].next = Some(third);
        index = NameIndex::update(&tree, &index, &cancel).unwrap();
        for b in 10..16 {
            edit_fixture(&mut tree, b, 128);
            index = NameIndex::update(&tree, &index, &cancel).unwrap();
            assert_eq!(
                exact_matches(&index, &tree, "needle"),
                reference_matches(&tree, "needle")
            );
            assert!(index.bytes() <= MAX_BYTES);
        }
        assert_eq!(index.updates, 8);
        edit_fixture(&mut tree, 17, 128);
        assert!(NameIndex::update(&tree, &index, &cancel).is_none());
        let fresh = NameIndex::build(&tree, &cancel).unwrap();
        assert_eq!(fresh.updates, 0);
        assert_eq!(
            exact_matches(&fresh, &tree, "needle"),
            reference_matches(&tree, "needle")
        );
    }
    #[test]
    #[ignore = "explicit incremental index benchmark"]
    fn incremental_index_benchmark() {
        let cancel = AtomicBool::new(false);
        let mut tree = update_fixture(1000, 128);
        let old = NameIndex::build(&tree, &cancel).unwrap();
        edit_fixture(&mut tree, 499, 128);
        let mut full = Vec::new();
        let mut delta = Vec::new();
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let fresh = NameIndex::build(&tree, &cancel).unwrap();
            full.push(t.elapsed().as_secs_f64() * 1000.);
            let t = std::time::Instant::now();
            let updated = NameIndex::update(&tree, &old, &cancel).unwrap();
            delta.push(t.elapsed().as_secs_f64() * 1000.);
            for q in ["needle", "a-new", "folder", "\u{d55c}\u{ae00}", "missing"] {
                assert_eq!(
                    exact_matches(&updated, &tree, q),
                    exact_matches(&fresh, &tree, q)
                );
            }
            assert!(updated.bytes() <= MAX_BYTES);
        }
        full.sort_by(f64::total_cmp);
        delta.sort_by(f64::total_cmp);
        eprintln!(
            "F10_INDEX_DELTA nodes={} full_median_ms={:.3} delta_median_ms={:.3}",
            tree.count(),
            full[1],
            delta[1]
        );
    }

    #[test]
    fn frequent_grams_are_omitted_without_losing_rare_matches() {
        let mut lines = vec![(true, 0, "D:\\".into())];
        for i in 0..100_000 {
            lines.push((true, 1, format!("common-folder-{i:06}")));
        }
        lines.push((true, 1, "common-folder-unusual-needle".into()));
        let tree = Tree::from_owned_lines(lines).unwrap();
        let index = NameIndex::build(&tree, &AtomicBool::new(false)).unwrap();
        assert!(
            index.candidate_bucket("common-folder").is_none(),
            "saturated query must fall back"
        );
        let bucket = index.candidate_bucket("unusual-needle").unwrap();
        let hits = (0..index.candidate_count(bucket))
            .filter_map(|i| index.candidate(bucket, i))
            .filter(|&i| tree.items[i].name.contains("unusual-needle"))
            .count();
        assert_eq!(hits, 1);
        let used = index
            .buckets
            .iter()
            .flatten()
            .map(|v| v.capacity() * std::mem::size_of::<u32>())
            .sum::<usize>()
            + index.buckets.capacity() * std::mem::size_of::<Option<Vec<u32>>>();
        assert!(used <= MAX_BYTES);
    }

    #[test]
    fn indexed_candidates_preserve_preorder_unicode_and_invalidate_on_cow() {
        let mut lines = vec![(true, 0, "C:\\".into())];
        for i in 0..12_000 {
            lines.push((true, 1, format!("Folder{i:05}")));
        }
        lines.extend([
            (true, 1, "Alpha-NEEDLE".into()),
            (true, 1, "x-\u{d55c}\u{ae00}-needle".into()),
            (true, 1, "\u{039f}\u{03a3}".into()),
            (true, 1, "\u{0130}Test".into()),
        ]);
        let mut tree = Tree::from_owned_lines(lines).unwrap();
        let cancel = AtomicBool::new(false);
        let index = NameIndex::build(&tree, &cancel).unwrap();
        assert!(index.matches_model(&tree));
        for query in [
            "needle",
            "folder099",
            "\u{d55c}\u{ae00}",
            "\u{03bf}\u{03c2}",
            "i\u{307}",
            "nonexistent",
        ] {
            let b = index.candidate_bucket(query).unwrap();
            let mut found = Vec::new();
            for n in 0..index.candidate_count(b) {
                let i = index.candidate(b, n).unwrap();
                if tree.items[i].name.to_lowercase().contains(query) {
                    found.push(i);
                }
            }
            let mut expected = Vec::new();
            let mut at = tree.root;
            while let Some(i) = at {
                if tree.items[i].name.to_lowercase().contains(query) {
                    expected.push(i);
                }
                at = tree.next_any(i);
            }
            assert_eq!(found, expected, "{query}");
        }
        let root = tree.root.unwrap();
        let snapshot = tree.clone();
        tree.set_expanded(root, false, false);
        assert!(index.matches_model(&tree));
        assert!(tree.same_membership(&snapshot));
        tree.set_expanded(root, true, false);
        assert!(index.matches_model(&tree));
        tree.add_child(root, "new needle");
        assert!(!index.matches_model(&tree));
        cancel.store(true, Ordering::Relaxed);
        assert!(NameIndex::build(&tree, &cancel).is_none());
    }
}
