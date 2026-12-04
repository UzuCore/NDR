//! Stable node IDs with copy-on-write pages. A background scan shares
//! all pages; a small edit detaches just the affected pages and directory.
use super::Item;
use std::{
    ops::{Index, IndexMut},
    sync::Arc,
};
pub(super) const PAGE: usize = 512;
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ItemPages {
    pages: Arc<Vec<Arc<Vec<Item>>>>,
    // Separate per-page topology identities survive geometry-only edits.
    // Weak versions let an index reuse names without holding old pages alive.
    versions: Arc<Vec<Arc<()>>>,
    len: usize,
    // A separate identity for names, links and membership. Layout-only
    // edits do not invalidate a name index or membership proof.
    pub(super) topology: Arc<()>,
}
type PageIter<'a> = std::iter::FlatMap<
    std::slice::Iter<'a, Arc<Vec<Item>>>,
    std::slice::Iter<'a, Item>,
    fn(&'a Arc<Vec<Item>>) -> std::slice::Iter<'a, Item>,
>;
/// Unpublished page storage for restoring a complete tree. There can be no
/// readers or weak version tokens until finish(), so linking records does
/// not need the per-node COW checks used by edits of a live tree.
pub(super) trait RestorePages: Index<usize, Output = Item> + IndexMut<usize> {
    fn with_count(count: usize) -> Self;
    fn len(&self) -> usize;
    fn push(&mut self, item: Item);
    fn finish(self) -> ItemPages;
}

pub(super) struct FreshPages {
    pages: Vec<Vec<Item>>,
    len: usize,
}
impl RestorePages for FreshPages {
    fn with_count(count: usize) -> Self {
        Self {
            pages: Vec::with_capacity(count.div_ceil(PAGE)),
            len: 0,
        }
    }
    fn len(&self) -> usize {
        self.len
    }
    fn push(&mut self, item: Item) {
        if self.len % PAGE == 0 {
            self.pages
                .push(Vec::with_capacity(if self.len == 0 { 16 } else { PAGE }));
        }
        self.pages.last_mut().expect("page allocated").push(item);
        self.len += 1;
    }
    fn finish(self) -> ItemPages {
        let versions = (0..self.pages.len()).map(|_| Arc::new(())).collect();
        // Do not reuse the Vec<Vec<Item>> allocation for smaller Arc
        // handles: in-place collect may retain triple the needed capacity.
        let mut pages = Vec::with_capacity(self.pages.len());
        pages.extend(self.pages.into_iter().map(Arc::new));
        ItemPages {
            pages: Arc::new(pages),
            versions: Arc::new(versions),
            len: self.len,
            topology: Arc::new(()),
        }
    }
}
impl Index<usize> for FreshPages {
    type Output = Item;
    fn index(&self, i: usize) -> &Item {
        &self.pages[i / PAGE][i % PAGE]
    }
}
impl IndexMut<usize> for FreshPages {
    fn index_mut(&mut self, i: usize) -> &mut Item {
        &mut self.pages[i / PAGE][i % PAGE]
    }
}

// Keep the previous shared-page insertion path as a same-model A/B control.
#[cfg(test)]
impl RestorePages for ItemPages {
    fn with_count(count: usize) -> Self {
        let mut pages = Self::default();
        pages.reserve(count);
        pages
    }
    fn len(&self) -> usize {
        self.len()
    }
    fn push(&mut self, item: Item) {
        self.push(item);
    }
    fn finish(self) -> ItemPages {
        self
    }
}
impl ItemPages {
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn capacity(&self) -> usize {
        self.pages.iter().map(|page| page.capacity()).sum()
    }
    pub fn iter(&self) -> PageIter<'_> {
        self.pages.iter().flat_map(|page| page.iter())
    }
    pub fn get(&self, i: usize) -> Option<&Item> {
        if i < self.len { Some(&self[i]) } else { None }
    }
    #[cfg(test)]
    pub(super) fn reserve(&mut self, n: usize) {
        let needed = self.len.saturating_add(n).div_ceil(PAGE);
        let current = self.pages.len();
        Arc::make_mut(&mut self.pages).reserve(needed.saturating_sub(current));
        Arc::make_mut(&mut self.versions).reserve(needed.saturating_sub(current));
    }
    pub(super) fn push(&mut self, item: Item) {
        Arc::make_mut(&mut self.topology);
        let pages = Arc::make_mut(&mut self.pages);
        let versions = Arc::make_mut(&mut self.versions);
        if self.len % PAGE == 0 {
            versions.push(Arc::new(()));
            // Do not reserve a full page for single-folder pickers.
            pages.push(Arc::new(Vec::with_capacity(if self.len == 0 {
                16
            } else {
                PAGE
            })));
        }
        Arc::make_mut(versions.last_mut().expect("version allocated"));
        Arc::make_mut(pages.last_mut().expect("page allocated")).push(item);
        self.len += 1;
    }
    pub(super) fn pop(&mut self) -> Option<Item> {
        if self.len == 0 {
            return None;
        }
        Arc::make_mut(&mut self.topology);
        let pages = Arc::make_mut(&mut self.pages);
        let versions = Arc::make_mut(&mut self.versions);
        let page = Arc::make_mut(pages.last_mut()?);
        Arc::make_mut(versions.last_mut()?);
        let item = page.pop()?;
        self.len -= 1;
        if page.is_empty() {
            pages.pop();
            versions.pop();
        }
        Some(item)
    }
    fn edit(&mut self, i: usize) -> &mut Item {
        assert!(i < self.len);
        &mut Arc::make_mut(&mut Arc::make_mut(&mut self.pages)[i / PAGE])[i % PAGE]
    }
    pub fn set_expanded(&mut self, i: usize, value: bool) -> bool {
        if self[i].expanded == value {
            return false;
        }
        self.edit(i).expanded = value;
        true
    }
    pub(super) fn set_row(&mut self, i: usize, value: usize) {
        if self[i].row != value {
            self.edit(i).row = value;
        }
    }
    pub(super) fn page_versions(&self) -> &[Arc<()>] {
        &self.versions
    }
    /// Read-only page identity for the bounded persistence encoder.
    pub(crate) fn wire_page_at(&self, page: usize) -> Option<&Arc<Vec<Item>>> {
        self.pages.get(page)
    }
    pub(crate) fn wire_page(&self, id: usize) -> Option<(usize, usize, &Arc<Vec<Item>>)> {
        if id >= self.len {
            return None;
        }
        let page = id / PAGE;
        Some((page, id % PAGE, self.pages.get(page)?))
    }
    pub(super) fn estimated_bytes(&self) -> usize {
        self.capacity()
            .saturating_mul(std::mem::size_of::<Item>())
            .saturating_add(
                self.pages
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Arc<Vec<Item>>>()),
            )
            .saturating_add(self.pages.len().saturating_mul(
                std::mem::size_of::<Vec<Item>>() + 2 * std::mem::size_of::<usize>(),
            ))
            .saturating_add(
                self.versions
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Arc<()>>()),
            )
            .saturating_add(
                self.versions
                    .len()
                    .saturating_mul(2 * std::mem::size_of::<usize>()),
            )
    }
    #[cfg(test)]
    pub(super) fn shares(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.pages, &other.pages)
    }
    pub(super) fn same_topology(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.topology, &other.topology)
    }
    // This is an identity for test diagnostics, not a contiguous item pointer.
    pub fn storage_id(&self) -> *const () {
        Arc::as_ptr(&self.pages).cast()
    }
    #[cfg(test)]
    pub(super) fn detach_pages(&mut self) {
        for page in Arc::make_mut(&mut self.pages) {
            let _ = Arc::make_mut(page);
        }
    }
    #[cfg(test)]
    pub(super) fn shared_pages(&self, other: &Self) -> usize {
        self.pages
            .iter()
            .zip(other.pages.iter())
            .filter(|(a, b)| Arc::ptr_eq(a, b))
            .count()
    }
    #[cfg(test)]
    pub(super) fn page_count(&self) -> usize {
        self.pages.len()
    }
}
impl Index<usize> for ItemPages {
    type Output = Item;
    fn index(&self, i: usize) -> &Item {
        &self.pages[i / PAGE][i % PAGE]
    }
}
impl IndexMut<usize> for ItemPages {
    fn index_mut(&mut self, i: usize) -> &mut Item {
        Arc::make_mut(&mut self.topology);
        Arc::make_mut(&mut Arc::make_mut(&mut self.versions)[i / PAGE]);
        self.edit(i)
    }
}
impl<'a> IntoIterator for &'a ItemPages {
    type Item = &'a Item;
    type IntoIter = PageIter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
