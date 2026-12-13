//! Visible detail-row indexing. An ordinary list is an identity range;
//! grouped lists store only headers, not a duplicate index for every item.
use std::sync::Arc;

#[cfg(test)]
#[derive(Clone)]
pub(crate) enum DetailRow {
    Header(String),
    Item(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DetailRowRef<'a> {
    Header(&'a str),
    Item(usize),
}

#[derive(Clone)]
pub(crate) enum DetailRows {
    Identity(usize),
    Explicit(Arc<GroupedRows>),
}
#[derive(Clone, Default)]
pub(crate) struct GroupedRows {
    items: usize,
    headers: Vec<GroupHeader>,
}
#[derive(Clone)]
struct GroupHeader {
    // The item index is line minus the header's index in this vector.
    // Storing it again costs eight bytes for every group.
    line: usize,
    label: Box<str>,
}
impl GroupedRows {
    fn len(&self) -> usize {
        self.items + self.headers.len()
    }
    fn headers_before_item(&self, item: usize) -> usize {
        // The derived item index is monotone, including consecutive
        // headers before the same item. Search without a duplicate field.
        let (mut lo, mut hi) = (0, self.headers.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.headers[mid].line - mid <= item {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }
    #[cfg(test)]
    fn get(&self, line: usize) -> Option<DetailRowRef<'_>> {
        if line >= self.len() {
            return None;
        }
        let i = self.headers.partition_point(|h| h.line < line);
        match self.headers.get(i) {
            Some(h) if h.line == line => Some(DetailRowRef::Header(&h.label)),
            _ => Some(DetailRowRef::Item(line - i)),
        }
    }
}
impl Default for DetailRows {
    fn default() -> Self {
        Self::Identity(0)
    }
}
impl DetailRows {
    pub(crate) fn reset(&mut self, count: usize, grouped: bool) {
        if !grouped {
            *self = Self::Identity(count);
        } else if let Self::Explicit(rows) = self {
            if let Some(rows) = Arc::get_mut(rows) {
                if rows.headers.capacity() > count.saturating_mul(2).max(1024) {
                    rows.headers = Vec::new();
                } else {
                    rows.headers.clear();
                }
                rows.items = 0;
            } else {
                *rows = Arc::new(GroupedRows::default());
            }
        } else {
            *self = Self::Explicit(Arc::new(GroupedRows::default()));
        }
    }
    #[cfg(test)]
    pub(crate) fn push(&mut self, row: DetailRow) {
        // Only the grouped builder may push. Ordinary rows are already
        // represented by the full identity range.
        let Self::Explicit(rows) = self else {
            unreachable!("explicit detail rows required")
        };
        let rows = Arc::make_mut(rows);
        match row {
            DetailRow::Item(i) => {
                // The view builder enumerates each item exactly once, in order.
                assert_eq!(i, rows.items, "grouped items must be sequential");
                rows.items += 1;
            }
            DetailRow::Header(label) => rows.headers.push(GroupHeader {
                line: rows.len(),
                label: label.into_boxed_str(),
            }),
        }
    }
    /// Header-only construction: item positions are implicit. No
    /// per-item Arc::make_mut or sequential Item push is necessary.
    pub(crate) fn reset_headers(&mut self, count: usize, grouped: bool) {
        self.reset(count, grouped);
        if let Self::Explicit(rows) = self {
            Arc::make_mut(rows).items = count;
        }
    }
    pub(crate) fn push_header_at(&mut self, before: usize, label: String) {
        let Self::Explicit(rows) = self else {
            unreachable!("group header requires explicit rows")
        };
        let rows = Arc::make_mut(rows);
        debug_assert!(
            before < rows.items
                && rows
                    .headers
                    .last()
                    .is_none_or(|h| h.line - (rows.headers.len() - 1) <= before)
        );
        rows.headers.push(GroupHeader {
            line: before + rows.headers.len(),
            label: label.into_boxed_str(),
        });
    }
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Identity(n) => *n,
            Self::Explicit(rows) => rows.len(),
        }
    }
    /// Drives have no group headers and always form a suffix.
    /// Resize that suffix without rebuilding ordinary file rows.
    pub(crate) fn replace_headerless_suffix(
        &mut self,
        old: usize,
        prefix: usize,
        new: usize,
    ) -> bool {
        if prefix > old || prefix > new {
            return false;
        }
        match self {
            Self::Identity(n) if *n == old => {
                *n = new;
                true
            }
            Self::Explicit(rows)
                if rows.items == old
                    && rows
                        .headers
                        .last()
                        .is_none_or(|h| h.line - (rows.headers.len() - 1) < prefix) =>
            {
                Arc::make_mut(rows).items = new;
                true
            }
            _ => false,
        }
    }
    #[cfg(test)]
    pub(crate) fn get(&self, line: usize) -> Option<DetailRowRef<'_>> {
        match self {
            Self::Identity(n) => (line < *n).then_some(DetailRowRef::Item(line)),
            Self::Explicit(rows) => rows.get(line),
        }
    }
    /// Return the exact item interval and a display iterator sharing its
    /// initial header position. Group headers do not consume item cells.
    pub(crate) fn visible_span(
        &self,
        range: std::ops::Range<usize>,
    ) -> (
        std::ops::Range<usize>,
        impl Iterator<Item = (usize, DetailRowRef<'_>)>,
    ) {
        let headers: &[GroupHeader] = match self {
            Self::Identity(_) => &[],
            Self::Explicit(rows) => &rows.headers,
        };
        let end = range.end.min(self.len());
        let start = range.start.min(end);
        let mut cursor = headers.partition_point(|h| h.line < start);
        // Reuse the first partition for iteration; the full end search
        // avoids the measured dense-header regression of a sliced search.
        let through = headers.partition_point(|h| h.line < end);
        let items = (start - cursor)..(end - through);
        let visible = (start..end).map(move |line| {
            let row = if let Some(h) = headers.get(cursor).filter(|h| h.line == line) {
                cursor += 1;
                DetailRowRef::Header(&h.label)
            } else {
                DetailRowRef::Item(line - cursor)
            };
            (line, row)
        });
        (items, visible)
    }
    pub(crate) fn visible(
        &self,
        range: std::ops::Range<usize>,
    ) -> impl Iterator<Item = (usize, DetailRowRef<'_>)> {
        self.visible_span(range).1
    }
    #[cfg(test)]
    pub(crate) fn visible_items(&self, range: std::ops::Range<usize>) -> std::ops::Range<usize> {
        self.visible_span(range).0
    }
    pub(crate) fn line_for_item(&self, item: usize) -> Option<usize> {
        match self {
            Self::Identity(n) => (item < *n).then_some(item),
            Self::Explicit(rows) => {
                (item < rows.items).then(|| item + rows.headers_before_item(item))
            }
        }
    }
    pub(crate) fn first_item_from(&self, line: usize) -> Option<usize> {
        match self {
            Self::Identity(n) => (line < *n).then_some(line),
            Self::Explicit(rows) => {
                if line >= rows.len() {
                    return None;
                }
                let i = rows.headers.partition_point(|h| h.line < line);
                let item = line - i;
                (item < rows.items).then_some(item)
            }
        }
    }
    pub(crate) fn last_item_through(&self, line: usize) -> Option<usize> {
        match self {
            Self::Identity(n) => n.checked_sub(1).map(|last| last.min(line)),
            Self::Explicit(rows) => {
                let line = line.min(rows.len().checked_sub(1)?);
                let i = rows.headers.partition_point(|h| h.line < line);
                let item = line - i;
                if rows.headers.get(i).is_some_and(|h| h.line == line) {
                    item.checked_sub(1)
                } else {
                    Some(item)
                }
            }
        }
    }
    /// The prepared sparse group header positions, without walking every
    /// file row. A caller must also validate its grouping and row revision.
    pub(crate) fn prepared_headers(
        &self,
        count: usize,
    ) -> Option<impl Iterator<Item = (usize, &str)>> {
        let Self::Explicit(rows) = self else {
            return None;
        };
        if rows.items != count {
            return None;
        }
        Some(
            rows.headers
                .iter()
                .enumerate()
                .map(|(i, h)| (h.line - i, h.label.as_ref())),
        )
    }
    pub(crate) fn is_identity(&self, len: usize) -> bool {
        match self {
            Self::Identity(n) => *n == len,
            Self::Explicit(rows) => rows.items == len && rows.headers.is_empty(),
        }
    }
    pub(crate) fn for_each_header_mut(&mut self, mut f: impl FnMut(&mut String)) {
        if let Self::Explicit(rows) = self {
            for header in &mut Arc::make_mut(rows).headers {
                // Recover the owned buffer without copying. Vault teardown
                // still zeroizes the exact label allocation before release.
                let mut label = String::from(std::mem::take(&mut header.label));
                f(&mut label);
                header.label = label.into_boxed_str();
            }
        }
    }
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        match self {
            Self::Identity(_) => 0,
            Self::Explicit(rows) => rows.headers.capacity(),
        }
    }
    #[cfg(test)]
    pub(crate) fn explicit_ptr(&self) -> Option<*const ()> {
        match self {
            Self::Identity(_) => None,
            Self::Explicit(rows) => Some(Arc::as_ptr(rows).cast()),
        }
    }
    #[cfg(test)]
    pub(crate) fn headers(&self) -> impl Iterator<Item = &str> {
        let headers: &[GroupHeader] = match self {
            Self::Identity(_) => &[],
            Self::Explicit(rows) => &rows.headers,
        };
        headers.iter().map(|h| h.label.as_ref())
    }
}
#[cfg(test)]
fn item_index(row: &DetailRow) -> Option<usize> {
    match row {
        DetailRow::Item(i) => Some(*i),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch2740_compact_group_index_matches_explicit_rows() {
        assert_eq!(
            std::mem::size_of::<GroupHeader>(),
            std::mem::size_of::<Box<str>>() + std::mem::size_of::<usize>()
        );
        let mut rows = DetailRows::default();
        rows.reset_headers(10000, true);
        let mut reference = Vec::new();
        let mut item_lines = Vec::new();
        for i in 0..10000 {
            for _ in 0..if i % 11 == 0 {
                3
            } else if i % 3 == 0 {
                1
            } else {
                0
            } {
                rows.push_header_at(i, "header".into());
                reference.push(DetailRowRef::Header("header"));
            }
            item_lines.push(reference.len());
            reference.push(DetailRowRef::Item(i));
        }
        for (i, line) in item_lines.into_iter().enumerate() {
            assert_eq!(rows.line_for_item(i), Some(line));
        }
        let mut prior = None;
        let mut upcoming = 0;
        for (line, &row) in reference.iter().enumerate() {
            if let DetailRowRef::Item(i) = row {
                prior = Some(i);
                upcoming = i;
            }
            assert_eq!(rows.get(line), Some(row));
            assert_eq!(rows.first_item_from(line), Some(upcoming));
            assert_eq!(rows.last_item_through(line), prior);
            if matches!(row, DetailRowRef::Item(_)) {
                upcoming += 1;
            }
        }
        assert!(rows.replace_headerless_suffix(10000, 10000, 10003));
        assert_eq!(rows.get(rows.len() - 1), Some(DetailRowRef::Item(10002)));
    }

    #[test]
    fn million_identity_rows_allocate_no_vector_and_index_in_constant_time() {
        let mut rows = DetailRows::default();
        rows.reset(1_000_001, false);
        assert_eq!(rows.capacity(), 0);
        assert_eq!(rows.len(), 1_000_001);
        for i in [0, 1, 499_999, 1_000_000] {
            assert_eq!(rows.get(i), Some(DetailRowRef::Item(i)));
            assert_eq!(rows.line_for_item(i), Some(i));
            assert_eq!(rows.first_item_from(i), Some(i));
            assert_eq!(rows.last_item_through(i), Some(i));
        }
        assert_eq!(rows.get(1_000_001), None);
        assert_eq!(rows.line_for_item(usize::MAX), None);
        assert_eq!(rows.first_item_from(usize::MAX), None);
        assert_eq!(rows.last_item_through(usize::MAX), Some(1_000_000));
        assert!(rows.is_identity(1_000_001));
        rows.reset(0, false);
        assert_eq!(rows.last_item_through(usize::MAX), None);
    }

    #[test]
    fn grouped_rows_match_reference_across_headers_and_out_of_range_positions() {
        let old = [
            DetailRow::Header("A".into()),
            DetailRow::Item(0),
            DetailRow::Item(1),
            DetailRow::Header("B".into()),
            DetailRow::Item(2),
            DetailRow::Header("C".into()),
            DetailRow::Item(3),
            DetailRow::Item(4),
        ];
        let mut rows = DetailRows::default();
        rows.reset(5, true);
        for row in old.iter().cloned() {
            rows.push(row);
        }
        assert_eq!(rows.len(), old.len());
        assert_eq!(rows.headers().collect::<Vec<_>>(), ["A", "B", "C"]);
        for line in 0..=old.len() + 2 {
            assert_eq!(
                rows.first_item_from(line),
                old.iter().skip(line).find_map(item_index)
            );
            assert_eq!(
                rows.last_item_through(line),
                old.iter().take(line + 1).rev().find_map(item_index)
            );
            let expected = old.get(line).map(|r| match r {
                DetailRow::Header(label) => DetailRowRef::Header(label),
                DetailRow::Item(i) => DetailRowRef::Item(*i),
            });
            assert_eq!(rows.get(line), expected);
        }
        for item in 0..7 {
            assert_eq!(
                rows.line_for_item(item),
                old.iter().position(|r| item_index(r) == Some(item))
            );
        }
        assert!(!rows.is_identity(5));
    }

    #[test]
    fn batch601_sparse_group_headers_match_dense_selection_and_scroll() {
        let mut dense = Vec::new();
        let mut sparse = DetailRows::default();
        sparse.reset(10_000, true);
        for i in 0..10_000 {
            if i % 37 == 0 {
                for label in ["group", "second"] {
                    let row = DetailRow::Header(label.into());
                    dense.push(row.clone());
                    sparse.push(row);
                }
            }
            dense.push(DetailRow::Item(i));
            sparse.push(DetailRow::Item(i));
        }
        sparse.push(DetailRow::Header("trailing".into()));
        dense.push(DetailRow::Header("trailing".into()));
        for (line, row) in dense.iter().enumerate() {
            let expected = match row {
                DetailRow::Header(s) => DetailRowRef::Header(s),
                DetailRow::Item(i) => DetailRowRef::Item(*i),
            };
            assert_eq!(sparse.get(line), Some(expected));
            assert_eq!(
                sparse.first_item_from(line),
                dense[line..].iter().find_map(item_index)
            );
            assert_eq!(
                sparse.last_item_through(line),
                dense[..=line].iter().rev().find_map(item_index)
            );
            if let Some(i) = item_index(row) {
                assert_eq!(sparse.line_for_item(i), Some(line));
            }
        }
        assert_eq!(sparse.get(dense.len()), None);
        assert_eq!(sparse.first_item_from(usize::MAX), None);
        assert_eq!(sparse.last_item_through(usize::MAX), Some(9999));
        assert_eq!(sparse.line_for_item(10_000), None);
        assert!(sparse.capacity() < 2048);
    }

    #[test]
    #[ignore = "explicit large-list measurement"]
    fn batch601_grouped_index_benchmark() {
        use std::{hint::black_box, time::Instant};
        for n in [10_000usize, 100_000, 1_000_000] {
            for _ in 0..3 {
                let t = Instant::now();
                let mut dense = Vec::with_capacity(n);
                for i in 0..n {
                    if i % 500 == 0 {
                        dense.push(DetailRow::Header("group".into()));
                    }
                    dense.push(DetailRow::Item(i));
                }
                let dense_build = t.elapsed();
                let t = Instant::now();
                let mut sparse = DetailRows::default();
                sparse.reset(n, true);
                for i in 0..n {
                    if i % 500 == 0 {
                        sparse.push(DetailRow::Header("group".into()));
                    }
                    sparse.push(DetailRow::Item(i));
                }
                let sparse_build = t.elapsed();
                let mut answers = Vec::new();
                let t = Instant::now();
                for k in 0..128usize {
                    let i = black_box(k.wrapping_mul(7919) % n);
                    answers.push(dense.iter().position(|r| item_index(r) == Some(i)));
                }
                let dense_lookup = t.elapsed();
                let t = Instant::now();
                for (k, expected) in answers.into_iter().enumerate() {
                    let i = black_box(k.wrapping_mul(7919) % n);
                    assert_eq!(sparse.line_for_item(i), expected);
                }
                let sparse_lookup = t.elapsed();
                assert_eq!(sparse.len(), dense.len());
                let dense_bytes = dense.capacity() * std::mem::size_of::<DetailRow>();
                let sparse_bytes = sparse.capacity() * std::mem::size_of::<GroupHeader>();
                println!(
                    "B601 n={n} dense_build_us={} sparse_build_us={} dense_lookup_us={} sparse_lookup_us={} dense_index_bytes={dense_bytes} sparse_index_bytes={sparse_bytes}",
                    dense_build.as_micros(),
                    sparse_build.as_micros(),
                    dense_lookup.as_micros(),
                    sparse_lookup.as_micros()
                );
            }
        }
    }

    #[test]
    fn batch631_visible_ranges_match_random_lookup() {
        for stride in [1, 37, 500] {
            let mut rows = DetailRows::default();
            rows.reset(10_000, true);
            for i in 0..10_000 {
                if i % stride == 0 {
                    rows.push(DetailRow::Header("one".into()));
                    rows.push(DetailRow::Header("two".into()));
                }
                rows.push(DetailRow::Item(i));
            }
            rows.push(DetailRow::Header("end".into()));
            for start in (0..rows.len() + 100).step_by(17) {
                let end = start + 83;
                assert!(
                    rows.visible(start..end)
                        .eq((start..end).filter_map(|line| rows.get(line).map(|row| (line, row))))
                );
                let items: Vec<_> = rows
                    .visible(start..end)
                    .filter_map(|(_, row)| match row {
                        DetailRowRef::Item(i) => Some(i),
                        _ => None,
                    })
                    .collect();
                assert!(rows.visible_items(start..end).eq(items));
            }
        }
        let rows = DetailRows::Identity(3);
        assert_eq!(
            rows.visible(1..usize::MAX).collect::<Vec<_>>(),
            [(1, DetailRowRef::Item(1)), (2, DetailRowRef::Item(2))]
        );
        assert_eq!(rows.visible(5..7).count(), 0);
    }

    #[test]
    #[ignore = "explicit visible-range performance measurement"]
    fn batch631_visible_range_benchmark() {
        use std::{hint::black_box, time::Instant};
        for stride in [1, 500] {
            let mut rows = DetailRows::default();
            rows.reset(100_000, true);
            for i in 0..100_000 {
                if i % stride == 0 {
                    rows.push(DetailRow::Header("group".into()));
                }
                rows.push(DetailRow::Item(i));
            }
            for _ in 0..3 {
                let mut old = 0usize;
                let t = Instant::now();
                for k in 0..1000 {
                    let start = black_box(k * 79 % rows.len());
                    for line in start..start + 80 {
                        if let Some(DetailRowRef::Item(i)) = rows.get(line) {
                            old = old.wrapping_add(i);
                        }
                    }
                }
                let before = t.elapsed();
                let mut new = 0usize;
                let t = Instant::now();
                for k in 0..1000 {
                    let start = black_box(k * 79 % rows.len());
                    for (_, row) in rows.visible(start..start + 80) {
                        if let DetailRowRef::Item(i) = row {
                            new = new.wrapping_add(i);
                        }
                    }
                }
                let after = t.elapsed();
                assert_eq!(black_box(old), black_box(new));
                println!(
                    "B631 stride={stride} old_us={} new_us={} checksum={new}",
                    before.as_micros(),
                    after.as_micros()
                );
            }
        }
    }

    #[test]
    fn batch3443_compact_headers_store_no_string_capacity() {
        assert_eq!(
            std::mem::size_of::<GroupHeader>(),
            std::mem::size_of::<usize>() + std::mem::size_of::<Box<str>>()
        );
        assert!(
            std::mem::size_of::<GroupHeader>()
                < std::mem::size_of::<usize>() + std::mem::size_of::<String>()
        );
        let mut rows = DetailRows::default();
        rows.reset_headers(10000, true);
        for i in (0..10000).step_by(2) {
            let mut label = String::with_capacity(256);
            label.push_str("test");
            rows.push_header_at(i, label);
        }
        assert_eq!(rows.headers().count(), 5000);
        assert!(rows.headers().all(|h| h == "test"));
        let mut clone = rows.clone();
        clone.for_each_header_mut(|s| s.clear());
        assert!(clone.headers().all(str::is_empty));
        assert!(rows.headers().all(|h| h == "test"));
    }

    #[test]
    fn explicit_shared_rows_detach_and_release_on_identity_navigation() {
        let mut a = DetailRows::default();
        a.reset(100_000, true);
        a.push(DetailRow::Header("private label".into()));
        for i in 0..100_000 {
            a.push(DetailRow::Item(i));
        }
        let mut b = a.clone();
        assert_eq!(a.explicit_ptr(), b.explicit_ptr());
        b.for_each_header_mut(|s| s.clear());
        assert_ne!(a.explicit_ptr(), b.explicit_ptr());
        assert_eq!(a.headers().collect::<Vec<_>>(), ["private label"]);
        assert_eq!(b.headers().collect::<Vec<_>>(), [""]);
        b.reset(3, false);
        assert_eq!(b.capacity(), 0);
        assert_eq!(b.len(), 3);
        assert_eq!(a.len(), 100_001);
        a.reset(1, true);
        assert!(a.capacity() <= 1024);
        assert_eq!(a.len(), 0);
    }
}
