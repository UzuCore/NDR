//! Optional bounded substring candidate index. Exact matching remains the
//! caller's existing Unicode-aware search; hash collisions only add work.
use super::Tree;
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
    // None means deliberately omitted: never interpret a saturated gram as empty.
    buckets: Vec<Option<Vec<u32>>>,
}
fn bucket(bytes: &[u8]) -> usize {
    ((u32::from(bytes[0]) * 0x9e37)
        ^ (u32::from(bytes[1]) * 0x85eb)
        ^ (u32::from(bytes[2]) * 0xc2b2)) as usize
        & (BUCKETS - 1)
}
impl NameIndex {
    fn build(tree: &Tree, cancel: &AtomicBool) -> Option<Self> {
        if tree.items.len() > MAX_NODES {
            return None;
        }
        let mut buckets: Vec<Option<Vec<u32>>> = (0..BUCKETS).map(|_| Some(Vec::new())).collect();
        let mut bytes = buckets.capacity() * std::mem::size_of::<Option<Vec<u32>>>();
        // Common trigrams are poor filters. Omit them rather than letting
        // a few high-frequency prefixes exhaust the entire postings budget.
        let per_bucket = (tree.items.len() / 8).clamp(4096, 32768);
        let mut lower = String::new();
        let mut at = tree.root;
        let mut seen = 0usize;
        while let Some(i) = at {
            if seen % 128 == 0 && cancel.load(Ordering::Relaxed) {
                return None;
            }
            seen += 1;
            at = tree.next_any(i);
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
            let id = u32::try_from(i).ok()?;
            for gram in name.as_bytes().windows(3) {
                let slot = &mut buckets[bucket(gram)];
                let Some(list) = slot.as_mut() else {
                    continue;
                };
                if list.last() == Some(&id) {
                    continue;
                }
                let old = list.capacity();
                list.push(id);
                bytes = bytes.checked_add((list.capacity() - old) * std::mem::size_of::<u32>())?;
                if list.len() > per_bucket || bytes > MAX_BYTES {
                    bytes = bytes.saturating_sub(list.capacity() * std::mem::size_of::<u32>());
                    *slot = None;
                }
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        Some(Self {
            items: Arc::downgrade(&tree.items.topology),
            root: tree.root,
            removed: Arc::downgrade(&tree.removed.0),
            buckets,
        })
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
            .min_by_key(|&b| self.buckets[b].as_ref().map_or(usize::MAX, Vec::len))
    }
    pub fn candidate(&self, bucket: usize, next: usize) -> Option<usize> {
        Some(*self.buckets.get(bucket)?.as_ref()?.get(next)? as usize)
    }
    pub fn candidate_count(&self, bucket: usize) -> usize {
        self.buckets
            .get(bucket)
            .and_then(Option::as_ref)
            .map_or(0, Vec::len)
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
    pub fn start(tree: &Tree) -> Option<Arc<Self>> {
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
                if let Some(index) = NameIndex::build(&snapshot, &cancel) {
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
