//! Ordered file-list marks. Keep a sparse tree for ordinary small selections;
//! large dense selections use a bounded bitset rather than one tree key per
//! row. Numeric marks never encode a path or survive a listing replacement.
use std::{
    cell::Cell,
    collections::{BTreeSet, btree_set},
    sync::atomic::{AtomicU64, Ordering},
};

const DENSE_AT: usize = 2048;
const SPARSE_AT: usize = 512;
// A pathological stale index must never allocate an enormous bitset.
const MAX_WORDS: usize = 1 << 18;
const MAX_DENSE: usize = MAX_WORDS * 64;

#[derive(Clone)]
enum Storage {
    Sparse(BTreeSet<usize>),
    Dense {
        words: Vec<u64>,
        count: usize,
        // Entries beyond the bitset, including arbitrary stale marks.
        tail: BTreeSet<usize>,
    },
}

#[derive(Clone)]
pub(super) struct RowMarks(Storage, Cell<u64>);

impl Default for RowMarks {
    fn default() -> Self {
        Self(Storage::Sparse(BTreeSet::new()), Cell::new(0))
    }
}
impl std::fmt::Debug for RowMarks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}
impl PartialEq for RowMarks {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}
impl Eq for RowMarks {}

fn bit_insert(words: &mut [u64], row: usize) -> bool {
    let word = &mut words[row / 64];
    let mask = 1u64 << (row % 64);
    let fresh = *word & mask == 0;
    *word |= mask;
    fresh
}

impl RowMarks {
    /// Allocate an identity lazily, only when a derived view needs it.
    /// Clones may share an identity until their marks actually diverge.
    /// Replacing a selection or changing any member retires its identity.
    pub(super) fn revision(&self) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let current = self.1.get();
        if current != 0 {
            return current;
        }
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        assert_ne!(next, 0, "selection revision exhausted");
        self.1.set(next);
        next
    }
    pub(super) fn len(&self) -> usize {
        match &self.0 {
            Storage::Sparse(set) => set.len(),
            Storage::Dense { count, tail, .. } => count + tail.len(),
        }
    }
    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }
    pub(super) fn contains(&self, row: &usize) -> bool {
        match &self.0 {
            Storage::Sparse(set) => set.contains(row),
            Storage::Dense { words, tail, .. } => match words.get(*row / 64) {
                Some(bits) => bits & (1u64 << (*row % 64)) != 0,
                None => tail.contains(row),
            },
        }
    }
    pub(super) fn insert(&mut self, row: usize) -> bool {
        let inserted = self.insert_inner(row);
        if inserted {
            self.1.set(0);
        }
        inserted
    }
    fn insert_inner(&mut self, row: usize) -> bool {
        match &mut self.0 {
            Storage::Sparse(set) => {
                if !set.insert(row) {
                    return false;
                }
                // Promotion is amortized; do not repeatedly enumerate a
                // sparse selection with very distant row indices.
                if set.len() >= DENSE_AT
                    && set.len().is_power_of_two()
                    && let Some(&last) = set.last()
                    && last < MAX_DENSE
                    && last / 64 + 1 <= set.len() / 2
                {
                    let mut words = vec![0; last / 64 + 1];
                    for &i in set.iter() {
                        bit_insert(&mut words, i);
                    }
                    self.0 = Storage::Dense {
                        words,
                        count: set.len(),
                        tail: BTreeSet::new(),
                    };
                }
                true
            }
            Storage::Dense { words, count, tail } => {
                let need = row / 64 + 1;
                if need > words.len() {
                    // Grow only within a density and absolute memory
                    // bound. Move old tail rows newly covered by the
                    // prefix into their exact bits.
                    let limit = MAX_WORDS.min(((*count + tail.len()) / 2).max(words.len()));
                    if need > limit {
                        return tail.insert(row);
                    }
                    let new_len = words.len().saturating_mul(2).max(need).min(limit);
                    // Vec's implicit doubling can exceed the dense cap.
                    // Reserve the selected bounded length explicitly.
                    if new_len > words.capacity() {
                        words.reserve_exact(new_len - words.len());
                    }
                    words.resize(new_len, 0);
                    let outside = tail.split_off(&(new_len * 64));
                    for i in std::mem::replace(tail, outside) {
                        *count += usize::from(bit_insert(words, i));
                    }
                }
                let fresh = bit_insert(words, row);
                *count += usize::from(fresh);
                fresh
            }
        }
    }
    pub(super) fn remove(&mut self, row: &usize) -> bool {
        let removed = self.remove_inner(row);
        if removed {
            self.1.set(0);
        }
        removed
    }
    fn remove_inner(&mut self, row: &usize) -> bool {
        let removed = match &mut self.0 {
            Storage::Sparse(set) => return set.remove(row),
            Storage::Dense { words, count, tail } => match words.get_mut(*row / 64) {
                Some(bits) => {
                    let mask = 1u64 << (*row % 64);
                    let present = *bits & mask != 0;
                    *bits &= !mask;
                    *count -= usize::from(present);
                    present
                }
                None => tail.remove(row),
            },
        };
        if removed {
            self.demote();
        }
        removed
    }
    fn demote(&mut self) {
        if let Storage::Dense { words, count, tail } = &self.0 {
            let total = *count + tail.len();
            if total < SPARSE_AT
                || (total.is_power_of_two() && words.capacity() > total.saturating_mul(2))
            {
                self.0 = Storage::Sparse(self.iter().collect());
            }
        }
    }
    /// Drive rows are a sorted suffix. Discard it without constructing a
    /// second selection or changing any mark before the boundary.
    pub(super) fn retain_below(&mut self, limit: usize) {
        let previous_len = self.len();
        match &mut self.0 {
            Storage::Sparse(set) => {
                drop(set.split_off(&limit));
            }
            Storage::Dense { words, count, tail } => {
                drop(tail.split_off(&limit));
                let full = limit / 64;
                if full < words.len() {
                    let partial = limit % 64;
                    words.truncate(full + usize::from(partial != 0));
                    if partial != 0 {
                        words[full] &= (1u64 << partial) - 1;
                    }
                    if words.capacity() > words.len().saturating_mul(2).max(128) {
                        words.shrink_to_fit();
                    }
                    *count = words.iter().map(|b| b.count_ones() as usize).sum();
                }
            }
        }
        self.demote();
        if self.len() != previous_len {
            self.1.set(0);
        }
    }
    pub(super) fn first(&self) -> Option<usize> {
        self.iter().next()
    }
    pub(super) fn last(&self) -> Option<usize> {
        match &self.0 {
            Storage::Sparse(set) => set.last().copied(),
            Storage::Dense { words, tail, .. } => tail.last().copied().or_else(|| {
                let i = words.iter().rposition(|&bits| bits != 0)?;
                Some(i * 64 + (63 - words[i].leading_zeros() as usize))
            }),
        }
    }
    pub(super) fn iter(&self) -> RowIter<'_> {
        let (words, tail) = match &self.0 {
            Storage::Sparse(set) => (&[][..], set.iter()),
            Storage::Dense { words, tail, .. } => (words.as_slice(), tail.iter()),
        };
        RowIter {
            words: words.iter().enumerate(),
            base: 0,
            pending: 0,
            tail,
            remaining: self.len(),
        }
    }
    /// Accept a bulk ordered or unordered sequence. Choose dense storage
    /// using actual distinct mark counts, not iterator length alone.
    pub(super) fn from_rows(rows: Vec<usize>) -> Self {
        if rows.len() >= DENSE_AT {
            let mut max = 0;
            let mut bounded = 0;
            for &row in &rows {
                if row < MAX_DENSE {
                    bounded += 1;
                    max = max.max(row);
                }
            }
            let size = max / 64 + 1;
            if bounded >= DENSE_AT && size <= bounded / 2 {
                let mut words = vec![0; size];
                let mut count = 0;
                let mut tail = BTreeSet::new();
                for &row in &rows {
                    if row < size * 64 {
                        count += usize::from(bit_insert(&mut words, row));
                    } else {
                        tail.insert(row);
                    }
                }
                if count >= DENSE_AT && size <= count / 2 {
                    return Self(Storage::Dense { words, count, tail }, Cell::new(0));
                }
            }
        }
        Self(Storage::Sparse(rows.into_iter().collect()), Cell::new(0))
    }

    /// List operations already know the valid row bound. Build the final
    /// bitset directly rather than materializing a million usize indices
    /// and scanning them twice. Keep exact distinct counts and stale
    /// outliers; a genuinely sparse result still uses the sparse tree.
    pub(super) fn from_bounded_rows(
        bound: usize,
        estimate: usize,
        rows: impl IntoIterator<Item = usize>,
    ) -> Self {
        let size = bound.min(MAX_DENSE).div_ceil(64);
        if estimate >= DENSE_AT && size > 0 && size <= estimate / 2 {
            let mut words = vec![0; size];
            let mut count = 0;
            let mut tail = BTreeSet::new();
            for row in rows {
                if row < size * 64 {
                    count += usize::from(bit_insert(&mut words, row));
                } else {
                    tail.insert(row);
                }
            }
            let dense = Self(Storage::Dense { words, count, tail }, Cell::new(0));
            if count >= DENSE_AT && size <= count / 2 {
                return dense;
            }
            return Self(Storage::Sparse(dense.iter().collect()), Cell::new(0));
        }
        let mut collected = Vec::with_capacity(estimate.min(bound));
        collected.extend(rows);
        Self::from_rows(collected)
    }
}

pub(super) struct RowIter<'a> {
    words: std::iter::Enumerate<std::slice::Iter<'a, u64>>,
    base: usize,
    pending: u64,
    tail: btree_set::Iter<'a, usize>,
    remaining: usize,
}
impl Iterator for RowIter<'_> {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        if self.remaining == 0 {
            return None;
        }
        while self.pending == 0 {
            if let Some((i, &bits)) = self.words.next() {
                self.base = i * 64;
                self.pending = bits;
            } else {
                let row = self.tail.next().copied()?;
                self.remaining -= 1;
                return Some(row);
            }
        }
        let row = self.base + self.pending.trailing_zeros() as usize;
        self.pending &= self.pending - 1;
        self.remaining -= 1;
        Some(row)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}
impl ExactSizeIterator for RowIter<'_> {}
impl std::iter::FusedIterator for RowIter<'_> {}
impl<'a> IntoIterator for &'a RowMarks {
    type Item = usize;
    type IntoIter = RowIter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl FromIterator<usize> for RowMarks {
    fn from_iter<T: IntoIterator<Item = usize>>(iter: T) -> Self {
        let iter = iter.into_iter();
        if iter.size_hint().1.is_some_and(|n| n < DENSE_AT) {
            Self(Storage::Sparse(iter.collect()), Cell::new(0))
        } else {
            Self::from_rows(iter.collect())
        }
    }
}
impl Extend<usize> for RowMarks {
    fn extend<T: IntoIterator<Item = usize>>(&mut self, iter: T) {
        if self.is_empty() {
            *self = iter.into_iter().collect();
        } else {
            for row in iter {
                self.insert(row);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_bulk_marks_match_previous_with_duplicates_and_stale_tails() {
        for bound in [0, 1, 63, 64, 65, 2048, 4096, 100000, MAX_DENSE + 7] {
            for (rows, estimate) in [
                (vec![], bound),
                (vec![0, 1, 1, 64, usize::MAX], bound),
                (
                    (0..bound.min(200000))
                        .step_by(2)
                        .chain([usize::MAX, bound])
                        .collect(),
                    bound,
                ),
                ((0..bound.min(200000)).step_by(191).collect(), 1),
            ] {
                let old = RowMarks::from_rows(rows.clone());
                let actual = RowMarks::from_bounded_rows(bound, estimate, rows);
                assert_eq!(old, actual);
            }
        }
    }
    #[test]
    fn selection_revision_tracks_membership_not_representation_or_noops() {
        let mut marks: RowMarks = (0..10_000).step_by(2).collect();
        let original = marks.revision();
        assert_eq!(marks.revision(), original);
        assert!(!marks.insert(0));
        assert!(!marks.remove(&usize::MAX));
        marks.retain_below(20_000);
        assert_eq!(marks.revision(), original);
        let mut copy = marks.clone();
        assert_eq!(copy.revision(), original);
        assert!(copy.remove(&2));
        assert_ne!(copy.revision(), original);
        assert_eq!(marks.revision(), original);
        let before = marks.revision();
        marks.retain_below(8000);
        assert_ne!(marks.revision(), before);
        let before = marks.revision();
        assert!(marks.insert(9));
        assert_ne!(marks.revision(), before);
        let before = marks.revision();
        marks.clear();
        assert_ne!(marks.revision(), before);
        let before = marks.revision();
        marks.extend([2, 4, 6]);
        assert_ne!(marks.revision(), before);
        let before = marks.revision();
        marks = vec![2, 4, 6].into_iter().collect();
        assert_ne!(marks.revision(), before);
    }
    fn equal(marks: &RowMarks, reference: &BTreeSet<usize>) {
        assert_eq!(marks.len(), reference.len());
        assert_eq!(marks.first(), reference.first().copied());
        assert_eq!(marks.last(), reference.last().copied());
        assert!(marks.iter().eq(reference.iter().copied()));
        assert_eq!(marks.iter().len(), reference.len());
    }
    #[test]
    fn adaptive_marks_preserve_order_duplicates_boundaries_and_sparse_outliers() {
        for rows in [
            vec![],
            vec![0, 1, 1, 63, 64, usize::MAX],
            (0..10000)
                .step_by(2)
                .chain([usize::MAX, MAX_DENSE, 9999])
                .collect(),
            (0..5000).map(|i| i * 65537).collect(),
            vec![100; 100000],
        ] {
            let mut reference: BTreeSet<_> = rows.iter().copied().collect();
            let mut marks: RowMarks = rows.into_iter().collect();
            equal(&marks, &reference);
            for i in (0..18000).map(|i| (i * 7919) % 30001).chain([
                0,
                63,
                64,
                MAX_DENSE - 1,
                MAX_DENSE,
                usize::MAX,
            ]) {
                assert_eq!(marks.insert(i), reference.insert(i));
                assert_eq!(marks.contains(&i), reference.contains(&i));
                if i % 3 == 0 {
                    assert_eq!(marks.remove(&i), reference.remove(&i));
                }
            }
            equal(&marks, &reference);
            for limit in [usize::MAX, MAX_DENSE + 3, 17000, 65, 1, 0] {
                marks.retain_below(limit);
                drop(reference.split_off(&limit));
                equal(&marks, &reference);
            }
            marks.clear();
            assert!(marks.is_empty());
        }
        let mut marks = RowMarks::default();
        let mut reference = BTreeSet::new();
        for i in 0..20000 {
            assert_eq!(marks.insert(i), reference.insert(i));
        }
        assert!(matches!(marks.0, Storage::Dense { .. }));
        for i in (0..20000).rev() {
            assert_eq!(marks.remove(&i), reference.remove(&i));
        }
        equal(&marks, &reference);
        assert!(matches!(marks.0, Storage::Sparse(_)));
    }
    #[test]
    #[ignore = "controlled million-row ordered-mark allocation and remapping A/B"]
    fn adaptive_row_marks_actual_ab() {
        use std::time::Instant;
        for (kind, step) in [("all", 1), ("half", 2), ("sparse", 512)] {
            let n = 1_000_000;
            let ids: Vec<_> = (0..n).step_by(step).collect();
            let mut samples = [Vec::new(), Vec::new()];
            for round in 0..7 {
                for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let t = Instant::now();
                    let (build, remap, toggle, bytes, final_rows) = if mode == 0 {
                        let marks: BTreeSet<_> = ids.iter().copied().collect();
                        let build = t.elapsed().as_secs_f64() * 1000.0;
                        let t = Instant::now();
                        let mut mapped: BTreeSet<_> =
                            marks.iter().map(|&i| (i * 7919) % n).collect();
                        let remap = t.elapsed().as_secs_f64() * 1000.0;
                        let t = Instant::now();
                        for i in (0..n).step_by(137) {
                            if !mapped.insert(i) {
                                mapped.remove(&i);
                            }
                        }
                        let toggle = t.elapsed().as_secs_f64() * 1000.0;
                        (
                            build,
                            remap,
                            toggle,
                            marks.len() * std::mem::size_of::<usize>(),
                            mapped.into_iter().collect::<Vec<_>>(),
                        )
                    } else {
                        let marks: RowMarks = ids.iter().copied().collect();
                        let build = t.elapsed().as_secs_f64() * 1000.0;
                        let t = Instant::now();
                        let mut mapped: RowMarks = marks.iter().map(|i| (i * 7919) % n).collect();
                        let remap = t.elapsed().as_secs_f64() * 1000.0;
                        let t = Instant::now();
                        for i in (0..n).step_by(137) {
                            if !mapped.insert(i) {
                                mapped.remove(&i);
                            }
                        }
                        let toggle = t.elapsed().as_secs_f64() * 1000.0;
                        let bytes = match &marks.0 {
                            Storage::Sparse(s) => s.len() * std::mem::size_of::<usize>(),
                            Storage::Dense { words, tail, .. } => {
                                words.capacity() * 8 + tail.len() * std::mem::size_of::<usize>()
                            }
                        };
                        (build, remap, toggle, bytes, mapped.iter().collect())
                    };
                    let expected: BTreeSet<_> = ids.iter().map(|&i| (i * 7919) % n).collect();
                    let mut expected = expected;
                    for i in (0..n).step_by(137) {
                        if !expected.insert(i) {
                            expected.remove(&i);
                        }
                    }
                    assert!(final_rows.into_iter().eq(expected.into_iter()));
                    if round > 0 {
                        samples[mode].push([build, remap, toggle]);
                    }
                    eprintln!(
                        "MARKS_AB kind={kind} mode={mode} round={round} build_ms={build:.3} remap_ms={remap:.3} toggle_ms={toggle:.3} key_payload_bytes={bytes}"
                    );
                }
            }
            for (mode, s) in samples.iter().enumerate() {
                let mut median = [0.; 3];
                for k in 0..3 {
                    let mut v: Vec<_> = s.iter().map(|x| x[k]).collect();
                    v.sort_by(f64::total_cmp);
                    median[k] = (v[2] + v[3]) / 2.0;
                }
                eprintln!(
                    "MARKS_MEDIAN kind={kind} mode={mode} build_ms={:.3} remap_ms={:.3} toggle_ms={:.3}",
                    median[0], median[1], median[2]
                );
            }
        }
    }
}
