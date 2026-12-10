//! Compact copy-on-write membership for verified folder IDs.
//! Coverage is separate from topology and native identity proofs. These
//! bits cannot authorize filesystem I/O or replace a fresh observation.
use std::{collections::HashSet, sync::Arc};

// A live tree can grow beyond the disk-cache limit. Bound dense storage
// even for a sparse high ID and retain exact membership in an overflow set.
const DENSE_IDS: usize = 2 * 1024 * 1024;
#[derive(Clone, Debug, Default)]
struct Bits {
    words: Vec<u64>,
    overflow: HashSet<usize>,
    len: usize,
}
#[derive(Clone, Debug, Default)]
pub struct CoverageSet(Arc<Bits>);
/// Exact immutable coverage identity; a weak reference does not retain
/// the old bitmap and forces COW on a later mutation.
pub(super) struct CoverageVersion(std::sync::Weak<Bits>);
impl CoverageVersion {
    pub(super) fn matches(&self, set: &CoverageSet) -> bool {
        self.0.as_ptr() == Arc::as_ptr(&set.0)
    }
}
impl CoverageSet {
    pub(super) fn version(&self) -> CoverageVersion {
        CoverageVersion(Arc::downgrade(&self.0))
    }
    pub fn new() -> Self {
        Self::default()
    }
    pub fn len(&self) -> usize {
        self.0.len
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn contains(&self, id: &usize) -> bool {
        if *id < DENSE_IDS {
            self.0
                .words
                .get(*id / 64)
                .is_some_and(|word| word & (1u64 << (*id % 64)) != 0)
        } else {
            self.0.overflow.contains(id)
        }
    }
    pub fn insert(&mut self, id: usize) -> bool {
        if self.contains(&id) {
            return false;
        }
        let bits = Arc::make_mut(&mut self.0);
        if id < DENSE_IDS {
            let word = id / 64;
            if bits.words.len() <= word {
                if bits.words.capacity() > DENSE_IDS / 128 {
                    bits.words.reserve_exact(word + 1 - bits.words.len());
                }
                bits.words.resize(word + 1, 0);
            }
            bits.words[word] |= 1u64 << (id % 64);
        } else {
            bits.overflow.insert(id);
        }
        bits.len += 1;
        true
    }
    pub fn remove(&mut self, id: &usize) -> bool {
        if !self.contains(id) {
            return false;
        }
        let bits = Arc::make_mut(&mut self.0);
        if *id < DENSE_IDS {
            bits.words[*id / 64] &= !(1u64 << (*id % 64));
        } else {
            bits.overflow.remove(id);
        }
        bits.len -= 1;
        true
    }
    pub fn retain(&mut self, mut keep: impl FnMut(&usize) -> bool) {
        // A refresh frequently removes no live IDs. Do not detach a
        // shared worker snapshot just to discover that nothing changed.
        for index in 0..self.0.words.len() {
            let old = self.0.words[index];
            let mut remaining = old;
            let mut next = old;
            while remaining != 0 {
                let bit = remaining.trailing_zeros() as usize;
                if !keep(&(index * 64 + bit)) {
                    next &= !(1u64 << bit);
                }
                remaining &= remaining - 1;
            }
            if next != old {
                let bits = Arc::make_mut(&mut self.0);
                bits.words[index] = next;
                bits.len -= (old ^ next).count_ones() as usize;
            }
        }
        if !self.0.overflow.is_empty() {
            let removed: Vec<_> = self
                .0
                .overflow
                .iter()
                .copied()
                .filter(|id| !keep(id))
                .collect();
            if !removed.is_empty() {
                let bits = Arc::make_mut(&mut self.0);
                for id in removed {
                    if bits.overflow.remove(&id) {
                        bits.len -= 1;
                    }
                }
            }
        }
        if self.0.len == 0 && (!self.0.words.is_empty() || self.0.overflow.capacity() != 0) {
            self.0 = Arc::new(Bits::default());
        }
    }
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0
            .words
            .iter()
            .copied()
            .enumerate()
            .flat_map(|(index, mut word)| {
                std::iter::from_fn(move || {
                    if word == 0 {
                        return None;
                    }
                    let bit = word.trailing_zeros() as usize;
                    word &= word - 1;
                    Some(index * 64 + bit)
                })
            })
            .chain(self.0.overflow.iter().copied())
    }
    /// Take ownership of the validated v5 bitmap, without hashing each ID.
    pub(super) fn from_words(words: Vec<u64>, count: usize) -> Self {
        debug_assert!(words.len() <= DENSE_IDS / 64);
        debug_assert_eq!(
            words.iter().map(|w| w.count_ones() as usize).sum::<usize>(),
            count
        );
        Self(Arc::new(Bits {
            words,
            overflow: HashSet::new(),
            len: count,
        }))
    }
    /// Conservative per-snapshot budget. The backing allocation is shared
    /// while tree/save/audit workers hold immutable copies.
    pub fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Bits>()
            + 2 * std::mem::size_of::<usize>()
            + self.0.words.capacity() * std::mem::size_of::<u64>()
            + self.0.overflow.capacity() * 2 * std::mem::size_of::<usize>()
    }
}
impl PartialEq for CoverageSet {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
            || (self.len() == other.len()
                && self.0.overflow == other.0.overflow
                && self
                    .0
                    .words
                    .iter()
                    .copied()
                    .chain(std::iter::repeat(0))
                    .zip(other.0.words.iter().copied().chain(std::iter::repeat(0)))
                    .take(self.0.words.len().max(other.0.words.len()))
                    .all(|(a, b)| a == b))
    }
}
impl Eq for CoverageSet {}
impl FromIterator<usize> for CoverageSet {
    fn from_iter<T: IntoIterator<Item = usize>>(iter: T) -> Self {
        let mut result = Self::new();
        result.extend(iter);
        result
    }
}
impl Extend<usize> for CoverageSet {
    fn extend<T: IntoIterator<Item = usize>>(&mut self, iter: T) {
        for id in iter {
            self.insert(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coverage_membership_cow_sparse_high_ids_and_retention() {
        let mut exact = HashSet::new();
        let mut got = CoverageSet::new();
        let mut seed = 12345678u64;
        for _ in 0..15000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let id = match seed % 19 {
                0 => usize::MAX - (seed as usize % 31),
                1 => DENSE_IDS + (seed as usize % 10000),
                _ => ((seed >> 32) as usize) % 180000,
            };
            if seed % 5 == 0 {
                assert_eq!(got.remove(&id), exact.remove(&id));
            } else {
                assert_eq!(got.insert(id), exact.insert(id));
            }
            assert_eq!(got.contains(&id), exact.contains(&id));
        }
        assert_eq!(got.len(), exact.len());
        assert_eq!(got.iter().collect::<HashSet<_>>(), exact);
        let snapshot = got.clone();
        assert!(Arc::ptr_eq(&snapshot.0, &got.0));
        let bytes = got.estimated_bytes();
        // Idempotent insert/removal must not detach a shared generation.
        let existing = got.iter().next().unwrap();
        assert!(!got.insert(existing));
        assert!(!got.remove(&(DENSE_IDS + 20000)));
        assert!(Arc::ptr_eq(&snapshot.0, &got.0));
        got.retain(|_| true);
        assert!(Arc::ptr_eq(&snapshot.0, &got.0));
        got.retain(|id| id % 7 == 0);
        exact.retain(|id| id % 7 == 0);
        assert_eq!(got.len(), exact.len());
        assert_eq!(got.iter().collect::<HashSet<_>>(), exact);
        assert_ne!(got, snapshot);
        assert!(!Arc::ptr_eq(&snapshot.0, &got.0));
        assert_eq!(snapshot.estimated_bytes(), bytes);
        let reconstructed: CoverageSet = got.iter().collect();
        assert_eq!(got, reconstructed);
        got.retain(|_| false);
        assert_eq!(got, CoverageSet::new());
        assert!(got.is_empty());
        assert!(got.estimated_bytes() < 256);
    }
    #[test]
    fn direct_bitmap_admission_and_sparse_overflow_match_set() {
        let words = vec![0x8000000000000001, 1, 0, 2];
        let mut coverage = CoverageSet::from_words(words, 4);
        assert_eq!(coverage.iter().collect::<Vec<_>>(), vec![0, 63, 64, 193]);
        assert!(coverage.insert(usize::MAX));
        assert!(coverage.remove(&64));
        assert_eq!(coverage.len(), 4);
        assert!(coverage.estimated_bytes() < 1024);
        assert!(coverage.contains(&usize::MAX));
    }

    #[test]
    #[ignore = "controlled dense coverage membership and shared snapshot A/B"]
    fn large_coverage_snapshot_ab_benchmark() {
        let ids: Vec<_> = (0..500000).filter(|i| i % 7 != 0).collect();
        let prior: HashSet<_> = ids.iter().copied().collect();
        let compact: CoverageSet = ids.iter().copied().collect();
        let prior_budget = prior.capacity() * 2 * std::mem::size_of::<usize>();
        let compact_budget = compact.estimated_bytes();
        let mut clone_times = [Vec::new(), Vec::new()];
        let mut lookup_times = [Vec::new(), Vec::new()];
        for round in 0..5 {
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = std::time::Instant::now();
                if mode == 0 {
                    let snapshots: Vec<_> = (0..16).map(|_| prior.clone()).collect();
                    for snapshot in &snapshots {
                        assert_eq!(snapshot.len(), ids.len());
                    }
                    std::hint::black_box(&snapshots);
                } else {
                    let snapshots: Vec<_> = (0..16).map(|_| compact.clone()).collect();
                    for snapshot in &snapshots {
                        assert_eq!(snapshot.len(), ids.len());
                        assert!(Arc::ptr_eq(&snapshot.0, &compact.0));
                    }
                    std::hint::black_box(&snapshots);
                }
                let ms = start.elapsed().as_secs_f64() * 1000.;
                clone_times[mode].push(ms);
                let start = std::time::Instant::now();
                let matches = (0..500000)
                    .filter(|id| {
                        if mode == 0 {
                            prior.contains(id)
                        } else {
                            compact.contains(id)
                        }
                    })
                    .count();
                let lookup = start.elapsed().as_secs_f64() * 1000.;
                assert_eq!(matches, ids.len());
                lookup_times[mode].push(lookup);
                println!(
                    "COVERAGE_AB round={round} mode={mode} ids={} clone16_ms={ms:.3} lookup_ms={lookup:.3}",
                    ids.len()
                );
            }
        }
        for a in clone_times.iter_mut().chain(lookup_times.iter_mut()) {
            a.sort_by(f64::total_cmp);
        }
        println!(
            "COVERAGE_MEDIAN prior_budget={prior_budget} compact_budget={compact_budget} clone16_prior_ms={:.3} clone16_compact_ms={:.3} lookup_prior_ms={:.3} lookup_compact_ms={:.3}",
            clone_times[0][2], clone_times[1][2], lookup_times[0][2], lookup_times[1][2]
        );
    }
}
