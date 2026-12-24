//! Original NexusFile folder tree data (Nxfoldertreeview: TNXTreeItem, TNXTreeItems, scanning and tree files of TNXFolderTreeView).
//!
//! Item (TNXTreeItem): name (+8), expanded (+0xc, initially 1), parent (+0x10), first child (+0x14), next sibling (+0x18), level (+0x1c, root 0), row (+0x20).
//! Siblings are inserted in name order (lstrcmpiW) and duplicate names are not inserted (FUN_007e48a0, FUN_007e47d4).
//! Row numbers (ItemsChanged 0x7e8fcc): walking visible items in preorder, a new row starts only when the level is not deeper than the previous item, so the first child is drawn
//! on the parent's row in the cell to the right.
use std::{
    fs,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

mod item_pages;
mod name_index;
pub use item_pages::ItemPages;
pub use name_index::{NameIndex, NameIndexJob};

/// FILE_ATTRIBUTE_HIDDEN (`local_290 & 2` of ScanDir).
fn hidden(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & crate::listing::FILE_ATTRIBUTE_HIDDEN != 0
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    // Share immutable folder names across background scan snapshots.
    pub name: Arc<str>,
    pub level: usize,
    pub expanded: bool,
    pub parent: Option<usize>,
    pub child: Option<usize>,
    pub next: Option<usize>,
    pub row: usize,
}

/// A cheap immutable worker snapshot with copy-on-write mutation.
/// The live UI and its refresh worker share row geometry and node storage
/// until either side genuinely edits it. No unsafe aliases or new dependency.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedVec<T: Clone>(Arc<Vec<T>>);
impl<T: Clone> Default for SharedVec<T> {
    fn default() -> Self {
        Self(Arc::new(Vec::new()))
    }
}
impl<T: Clone> std::ops::Deref for SharedVec<T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl<T: Clone> std::ops::DerefMut for SharedVec<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.0)
    }
}
impl<'a, T: Clone> IntoIterator for &'a SharedVec<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<'a, T: Clone> IntoIterator for &'a mut SharedVec<T> {
    type Item = &'a mut T;
    type IntoIter = std::slice::IterMut<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}
impl<T: Clone> SharedVec<T> {
    fn shares(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Tree {
    pub items: ItemPages,
    pub root: Option<usize>,
    /// Deepest visible level counted by ItemsChanged (+0x300).
    pub max_level: usize,
    /// Last visible item (+0x338).
    pub last: Option<usize>,
    /// Per row the leftmost (first in preorder) item of that row. Drawing and clicking follow the first-child chain from this item.
    pub row_starts: SharedVec<usize>,
    // Maximum visible level for each 256-row block. A suffix rebuild can
    // preserve complete prefix blocks without visiting their nodes.
    row_depth_blocks: SharedVec<usize>,
    /// Deleted items (their slots remain).
    removed: SharedVec<bool>,
}

/// Exact immutable membership identity, without retaining old tree pages.
/// Geometry and expanded flags do not affect serialization ordinals.
pub(crate) struct MembershipVersion {
    root: Option<usize>,
    topology: std::sync::Weak<()>,
    removed: std::sync::Weak<Vec<bool>>,
}
impl MembershipVersion {
    pub(crate) fn matches(&self, tree: &Tree) -> bool {
        self.root == tree.root
            && self.topology.as_ptr() == Arc::as_ptr(&tree.items.topology)
            && self.removed.as_ptr() == Arc::as_ptr(&tree.removed.0)
    }
}

/// One tree file line (ScanDir 0x7e9634, FUN_007e5330 "%d%2d%s"): (expanded, level, name).
pub type Line = (bool, usize, String);

/// FUN_007e3e38: path level = number of '\' excluding the last character (0 for 3 characters or fewer). Paths starting with "\\" (UNC) subtract 3.
pub fn path_level(path: &str) -> usize {
    let chars: Vec<char> = path.chars().collect();
    if chars.len() <= 3 {
        return 0;
    }
    let count = chars[..chars.len() - 1]
        .iter()
        .filter(|c| **c == '\\')
        .count() as isize;
    let count = if chars[0] == '\\' { count - 3 } else { count };
    count.max(0) as usize
}

/// Line read by FUN_007e4ba4: first character = expanded (StrToIntExW), next two = level ("%2d"), name from the fourth character. None when not numeric.
pub fn parse_line(text: &str) -> Option<Line> {
    let expanded: u8 = text.get(..1)?.parse().ok()?;
    let level: usize = text.get(1..3)?.trim().parse().ok()?;
    let name = text.get(3..)?;
    if name.is_empty() {
        return None;
    }
    Some((expanded != 0, level, name.to_owned()))
}

/// One line of FUN_007e5330: "%d%2d%s" and a line break.
pub fn format_line(expanded: bool, level: usize, name: &str) -> String {
    format!("{}{:>2}{}\r\n", u8::from(expanded), level, name)
}

fn same_name(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        a.to_lowercase() == b.to_lowercase()
    }
}

/// lstrcmpiW order (case-insensitive).
fn name_order(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        ascii_name_order(a.as_bytes(), b.as_bytes())
    } else {
        a.to_lowercase().cmp(&b.to_lowercase())
    }
}

/// Case-insensitive order with an exact-case tie-break. Windows names are
/// normally case-insensitive, but a directory can opt into case sensitivity;
/// two valid siblings such as `Foo` and `foo` still need a stable total order.
fn name_order_total(a: &str, b: &str) -> std::cmp::Ordering {
    name_order(a, b).then_with(|| a.cmp(b))
}

fn ascii_name_order(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    for (&x, &y) in a.iter().zip(b) {
        if x == y {
            continue;
        }
        let order = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
        if order != Ordering::Equal {
            return order;
        }
    }
    a.len().cmp(&b.len())
}

impl Tree {
    /// A single root (Refresh 0x7e9d94: level 0, expanded, name = drive root path).
    pub fn with_root(name: &str) -> Self {
        let mut tree = Tree::default();
        let root = tree.push(name, 0, true);
        tree.root = Some(root);
        tree
    }

    fn push(&mut self, name: &str, level: usize, expanded: bool) -> usize {
        self.push_owned(name.to_owned(), level, expanded)
    }

    fn push_owned(&mut self, name: String, level: usize, expanded: bool) -> usize {
        self.items.push(Item {
            name: name.into(),
            level,
            expanded,
            parent: None,
            child: None,
            next: None,
            row: 0,
        });
        self.removed.push(false);
        self.items.len() - 1
    }

    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    pub(crate) fn membership_version(&self) -> MembershipVersion {
        MembershipVersion {
            root: self.root,
            topology: Arc::downgrade(&self.items.topology),
            removed: Arc::downgrade(&self.removed.0),
        }
    }

    /// IDs and topology must match exactly before attaching coverage from
    /// a worker to a displayed tree. Expansion/row geometry is UI-owned.
    pub fn same_membership(&self, other: &Self) -> bool {
        self.root == other.root
            && (self.removed.shares(&other.removed) || self.removed == other.removed)
            && (self.items.same_topology(&other.items)
                || (self.items.len() == other.items.len()
                    && self.items.iter().zip(&other.items).all(|(a, b)| {
                        a.name == b.name
                            && a.level == b.level
                            && a.parent == b.parent
                            && a.child == b.child
                            && a.next == b.next
                    })))
    }

    /// Number of live items (TNXTreeItems +8).
    pub fn count(&self) -> usize {
        self.removed.iter().filter(|r| !**r).count()
    }

    /// FUN_007e47d4: inserts under `sibling`'s parent in name order (even when the same name exists; the caller filters).
    fn insert_beside(&mut self, sibling: usize, item: usize) -> Option<usize> {
        let parent = self.items[sibling].parent?;
        let first = self.items[parent].child?;
        self.items[item].level = self.items[sibling].level;
        self.items[item].parent = Some(parent);
        let mut before = None;
        let mut cursor = Some(first);
        while let Some(at) = cursor {
            if name_order_total(&self.items[item].name, &self.items[at].name)
                != std::cmp::Ordering::Greater
            {
                break;
            }
            before = Some(at);
            cursor = self.items[at].next;
        }
        match before {
            None => {
                self.items[item].next = Some(first);
                self.items[parent].child = Some(item);
            }
            Some(at) => {
                self.items[item].next = self.items[at].next;
                self.items[at].next = Some(item);
            }
        }
        Some(item)
    }

    /// FUN_007e48a0: as the first child when there are no children, otherwise in name order only when the name does not exist yet.
    fn insert_child(&mut self, parent: usize, item: usize) -> Option<usize> {
        match self.items[parent].child {
            None => {
                self.items[item].parent = Some(parent);
                self.items[item].level = self.items[parent].level + 1;
                self.items[parent].child = Some(item);
                Some(item)
            }
            Some(first) => self.insert_beside(first, item),
        }
    }

    /// FUN_007e4904: inserts a new name under `parent` (level = parent + 1). None when the name exists.
    pub fn add_child(&mut self, parent: usize, name: &str) -> Option<usize> {
        // Reject duplicate membership before allocating a node or copying
        // its name. No caller has received an ID for a rejected insertion.
        // Exact duplicates are rejected; case-distinct siblings are valid in
        // a directory with per-directory case sensitivity enabled.
        if self
            .children(parent)
            .any(|c| self.items[c].name.as_ref() == name)
        {
            return None;
        }
        let level = self.items[parent].level + 1;
        let item = self.push(name, level, true);
        let added = self.insert_child(parent, item);
        if added.is_none() {
            let _ = self.items.pop();
            let _ = self.removed.pop();
        }
        added
    }

    /// Children (from the first child along the sibling chain).
    pub fn children(&self, parent: usize) -> impl Iterator<Item = usize> + '_ {
        std::iter::successors(self.items[parent].child, move |&c| self.items[c].next)
    }

    /// FUN_007e4d30/FUN_007e4ba4: builds the tree from lines. The first line is the root. The same level makes a sibling of the previous item, deeper a child of it,
    /// shallower climbs that many parents and makes a sibling. On a bad line or failed insert it stops there with None (the original shows an error box).
    pub fn from_lines(lines: &[Line]) -> Option<Tree> {
        Self::from_owned_lines(lines.to_vec())
    }

    pub fn from_owned_lines(lines: Vec<Line>) -> Option<Tree> {
        Self::build_owned_lines(lines, false)
    }

    /// Reject duplicate cache siblings while linking/sorting, without a
    /// second comparison pass on the common sorted input.
    pub(crate) fn from_cache_lines(lines: Vec<Line>) -> Option<Tree> {
        Self::build_owned_lines(lines, true)
    }

    fn build_owned_lines(lines: Vec<Line>, reject_duplicates: bool) -> Option<Tree> {
        let count = lines.len();
        Self::build_line_iter(
            lines
                .into_iter()
                .map(|(expanded, level, name)| Some((expanded, level, Arc::from(name)))),
            count,
            reject_duplicates,
        )
    }
    /// Consume verified binary records directly into shared pages. The
    /// decoder can cancel or reject a malformed record without retaining
    /// a second Vec of owned names and levels.
    pub(crate) fn from_cache_iter(
        lines: impl Iterator<Item = Option<(bool, usize, Arc<str>)>>,
        count: usize,
    ) -> Option<Tree> {
        Self::build_line_iter(lines, count, true)
    }
    #[cfg(test)]
    pub(crate) fn from_cache_iter_shared_for_test(
        lines: impl Iterator<Item = Option<(bool, usize, Arc<str>)>>,
        count: usize,
    ) -> Option<Tree> {
        Self::build_line_iter_using::<ItemPages>(lines, count, true)
    }
    fn build_line_iter(
        lines: impl Iterator<Item = Option<(bool, usize, Arc<str>)>>,
        count: usize,
        reject_duplicates: bool,
    ) -> Option<Tree> {
        Self::build_line_iter_using::<item_pages::FreshPages>(lines, count, reject_duplicates)
    }
    fn build_line_iter_using<P: item_pages::RestorePages>(
        mut lines: impl Iterator<Item = Option<(bool, usize, Arc<str>)>>,
        count: usize,
        reject_duplicates: bool,
    ) -> Option<Tree> {
        let first = lines.next()??;
        let base = first.1;
        // Record unsorted sibling sets during linking, so the usual
        // preorder cache never needs a second full order-check pass.
        let mut parents: Vec<(usize, Option<usize>, bool)> = Vec::new();
        let mut unsorted = Vec::new();
        let mut items = P::with_count(count);
        let mut root = None;
        for record in std::iter::once(Some(first)).chain(lines) {
            let (expanded, level, name) = record?;
            let relative = level.checked_sub(base)?;
            if relative > parents.len() || (relative == 0 && root.is_some()) || items.len() >= count
            {
                return None;
            }
            let item = items.len();
            let parent = if relative == 0 {
                None
            } else {
                Some(parents[relative - 1].0)
            };
            items.push(Item {
                name,
                level,
                expanded,
                parent,
                child: None,
                next: None,
                row: 0,
            });
            if relative == 0 {
                root = Some(item);
            } else {
                let (parent, tail, needs_sort) = &mut parents[relative - 1];
                if let Some(t) = *tail {
                    if !*needs_sort && !name_order_total(&items[t].name, &items[item].name).is_lt()
                    {
                        *needs_sort = true;
                        unsorted.push(*parent);
                    }
                    items[t].next = Some(item);
                } else {
                    items[*parent].child = Some(item);
                }
                *tail = Some(item);
            }
            parents.truncate(relative);
            parents.push((item, None, false));
        }
        if items.len() != count {
            return None;
        }
        let mut tree = Tree {
            items: items.finish(),
            root,
            removed: SharedVec(Arc::new(vec![false; count])),
            ..Tree::default()
        };
        for parent in unsorted {
            let mut children: Vec<_> = tree.children(parent).collect();
            children.sort_by(|&a, &b| {
                name_order_total(&tree.items[a].name, &tree.items[b].name).then_with(|| a.cmp(&b))
            });
            if reject_duplicates
                && children
                    .windows(2)
                    .any(|w| tree.items[w[0]].name == tree.items[w[1]].name)
            {
                return None;
            }
            tree.items[parent].child = children.first().copied();
            for (n, &i) in children.iter().enumerate() {
                tree.items[i].next = children.get(n + 1).copied();
            }
        }
        tree.root?;
        tree.assign_rows();
        Some(tree)
    }

    /// FUN_007e5330 and FUN_007e5230: all items in preorder (regardless of visibility) as lines.
    pub fn to_lines(&self) -> Vec<Line> {
        let mut out = vec![];
        let mut at = self.root;
        while let Some(i) = at {
            let item = &self.items[i];
            out.push((item.expanded, item.level, item.name.to_string()));
            at = self.next_any(i);
        }
        out
    }

    /// FUN_007e5230: next item in preorder (first child, next sibling, an ancestor's next sibling).
    pub fn next_any(&self, i: usize) -> Option<usize> {
        let item = &self.items[i];
        if let Some(next) = item.child.or(item.next) {
            return Some(next);
        }
        let mut at = item.parent;
        while let Some(p) = at {
            let parent = &self.items[p];
            if parent.next.is_some() {
                return parent.next;
            }
            at = parent.parent;
        }
        None
    }

    /// FUN_007e4466: visible when all ancestors are expanded.
    pub fn is_visible(&self, i: usize) -> bool {
        let mut at = self.items[i].parent;
        while let Some(p) = at {
            if !self.items[p].expanded {
                return false;
            }
            at = self.items[p].parent;
        }
        true
    }

    /// FUN_007e5264: next visible item.
    pub fn next_visible(&self, i: usize) -> Option<usize> {
        let mut top = i;
        let mut parent = self.items[i].parent;
        while let Some(p) = parent {
            if !self.items[p].expanded {
                top = p;
            }
            parent = self.items[p].parent;
        }
        self.next_from_visible(top)
    }

    /// Preorder successor of an already visible node.
    pub fn next_from_visible(&self, top: usize) -> Option<usize> {
        if self.items[top].expanded
            && let Some(c) = self.items[top].child
        {
            return Some(c);
        }
        let mut at = Some(top);
        while let Some(c) = at {
            if let Some(n) = self.items[c].next {
                return Some(n);
            }
            at = self.items[c].parent;
        }
        None
    }

    /// FUN_007e52a0: previous item in preorder (the parent for a first child, otherwise the last descendant of the previous sibling).
    fn prev_any(&self, i: usize) -> Option<usize> {
        let parent = self.items[i].parent?;
        if self.items[parent].child == Some(i) {
            return Some(parent);
        }
        let mut at = self.before(i)?;
        while let Some(mut c) = self.items[at].child {
            while let Some(n) = self.items[c].next {
                c = n;
            }
            at = c;
        }
        Some(at)
    }

    /// FUN_007e52e4: previous visible item.
    pub fn prev_visible(&self, i: usize) -> Option<usize> {
        let mut at = self.prev_any(i);
        while let Some(c) = at {
            if self.is_visible(c) {
                return Some(c);
            }
            at = match self.items[c].parent {
                Some(p) => Some(p),
                None => self.prev_any(c),
            };
        }
        None
    }

    /// GetBefore 0x7e43d8: previous sibling.
    pub fn before(&self, i: usize) -> Option<usize> {
        let parent = self.items[i].parent?;
        let mut at = self.items[parent].child?;
        if at == i {
            return None;
        }
        while let Some(n) = self.items[at].next {
            if n == i {
                return Some(at);
            }
            at = n;
        }
        None
    }

    /// IsFirstChild 0x7e4410.
    pub fn is_first_child(&self, i: usize) -> bool {
        self.items[i]
            .parent
            .is_some_and(|p| self.items[p].child == Some(i))
    }

    /// HasAsParent 0x7e4644: whether `ancestor` is an ancestor of `i`.
    pub fn has_as_parent(&self, i: usize, ancestor: usize) -> bool {
        let mut at = self.items[i].parent;
        while let Some(p) = at {
            if p == ancestor {
                return true;
            }
            at = self.items[p].parent;
        }
        false
    }

    /// ItemsChanged 0x7e8fcc: the root on row 0. Walks visible items from the root's first child; a level at or below the previous item's level starts the next row.
    pub fn assign_rows(&mut self) {
        self.assign_rows_from(0);
    }

    /// Rebuild geometry from the block containing the first changed row.
    /// Callers must guarantee that rows before that row are unchanged.
    /// The block boundary also preserves the exact maximum visible depth.
    pub fn assign_rows_from(&mut self, first_changed_row: usize) {
        const BLOCK: usize = 256;
        let Some(root) = self.root else {
            self.row_starts.clear();
            self.row_depth_blocks.clear();
            self.max_level = 0;
            self.last = None;
            return;
        };
        let mut row = (first_changed_row / BLOCK) * BLOCK;
        let mut start = self.row_starts.get(row).copied();
        if row == 0
            || self.row_starts.first().copied() != Some(root)
            || self.row_depth_blocks.len() != self.row_starts.len().div_ceil(BLOCK)
            || start
                .is_none_or(|i| !self.is_live(i) || !self.is_visible(i) || self.items[i].row != row)
        {
            row = 0;
            start = Some(root);
        }
        self.row_starts.truncate(row);
        self.row_depth_blocks.truncate(row / BLOCK);
        let mut at = start;
        let mut previous_level = None;
        let mut last = root;
        let mut block_depth = 0usize;
        while let Some(i) = at {
            let level = self.items[i].level;
            if previous_level.is_none() || previous_level.is_some_and(|old| level <= old) {
                if previous_level.is_some() {
                    row += 1;
                }
                self.row_starts.push(i);
                if row % BLOCK == 0 && previous_level.is_some() {
                    self.row_depth_blocks.push(block_depth);
                    block_depth = 0;
                }
            }
            self.items.set_row(i, row);
            if i != root {
                block_depth = block_depth.max(level);
            }
            previous_level = Some(level);
            last = i;
            at = self.next_from_visible(i);
        }
        self.row_depth_blocks.push(block_depth);
        self.last = Some(last);
        self.max_level = self.row_depth_blocks.iter().copied().max().unwrap_or(0);
    }

    /// GetFullPath 0x7e42bc: the root is its name (with a trailing '\' when it has ':' or starts with '/' or '\'), otherwise PathCombine of the ancestor names.
    pub fn full_path(&self, i: usize) -> String {
        let item = &self.items[i];
        if item.level == 0 && item.parent.is_none() {
            let mut name = item.name.to_string();
            if !name.is_empty()
                && (name.contains(':') || name.starts_with(['/', '\\']))
                && !name.ends_with('\\')
            {
                name.push('\\');
            }
            return name;
        }
        let mut path = PathBuf::new();
        let mut ancestors = Vec::new();
        self.write_full_path(i, &mut path, &mut ancestors);
        path.into_os_string()
            .into_string()
            .unwrap_or_else(|s| s.to_string_lossy().into_owned())
    }

    /// Reuse the path and ancestor buffers during a full-tree search. Keep
    /// Windows PathBuf joining semantics, including UNC and verbatim roots.
    pub fn write_full_path(&self, i: usize, path: &mut PathBuf, ancestors: &mut Vec<usize>) {
        path.clear();
        ancestors.clear();
        let mut at = i;
        while let Some(parent) = self.items[at].parent {
            ancestors.push(at);
            at = parent;
        }
        let root = &self.items[at];
        path.as_mut_os_string().push(root.name.as_ref());
        if root.level == 0
            && !root.name.is_empty()
            && (root.name.contains(':') || root.name.starts_with(['/', '\\']))
            && !root.name.ends_with('\\')
        {
            path.as_mut_os_string().push("\\");
        }
        for &part in ancestors.iter().rev() {
            path.push(self.items[part].name.as_ref());
        }
    }

    /// Walk valid directory components in subtree preorder, reusing their
    /// parent prefix instead of rebuilding each full path from the root.
    pub(crate) fn visit_paths(&self, start: usize, mut visit: impl FnMut(usize, &Path) -> bool) {
        let mut path = PathBuf::new();
        let mut ancestors = Vec::new();
        self.write_full_path(start, &mut path, &mut ancestors);
        let base = self.items[start].level;
        let mut i = start;
        loop {
            if !visit(i, &path) {
                return;
            }
            let Some(next) = self.next_any(i).filter(|&n| self.items[n].level > base) else {
                return;
            };
            let old_level = self.items[i].level;
            let new_level = self.items[next].level;
            let mut reusable = true;
            if new_level <= old_level {
                for _ in 0..=old_level - new_level {
                    reusable &= path.pop();
                }
            }
            if reusable {
                path.push(self.items[next].name.as_ref());
            } else {
                self.write_full_path(next, &mut path, &mut ancestors);
            }
            i = next;
        }
    }

    /// FUN_007e5594: the item for a path. The root when the path is not longer than the root. Names are case-insensitive.
    pub fn find_path(&self, path: &str) -> Option<usize> {
        let root = self.root?;
        let path = if path.contains('/') {
            std::borrow::Cow::Owned(path.replace('/', "\\"))
        } else {
            std::borrow::Cow::Borrowed(path)
        };
        let trimmed = path.trim_end_matches('\\');
        // The synthesized root trailing separator is trimmed here anyway.
        // Avoid allocating a root string for every path lookup.
        let root_trim = self.items[root].name.trim_end_matches('\\');
        if same_name(trimmed, root_trim) {
            return Some(root);
        }
        if !trimmed
            .get(..root_trim.len())
            .is_some_and(|p| same_name(p, root_trim))
        {
            return None;
        }
        let rest = &trimmed[root_trim.len()..];
        if !rest.starts_with('\\') {
            return None;
        }
        let mut at = root;
        for part in rest.split('\\').filter(|p| !p.is_empty()) {
            // Exact-case names win. A case-insensitive fallback is safe only
            // when it is unambiguous, so a case-sensitive directory holding
            // both `Foo` and `foo` never resolves either through the other.
            let mut folded = None;
            let mut ambiguous = false;
            for c in self.children(at) {
                let name = self.items[c].name.as_ref();
                if name == part {
                    folded = Some(c);
                    ambiguous = false;
                    break;
                }
                if same_name(name, part) {
                    if folded.is_some() {
                        ambiguous = true;
                    } else {
                        folded = Some(c);
                    }
                }
            }
            if ambiguous {
                return None;
            }
            at = folded?;
        }
        Some(at)
    }

    /// Expand 0x7e4544 / Collapse 0x7e4498 (all descendants too with recurse). Recounts rows.
    pub fn set_expanded(&mut self, i: usize, expanded: bool, recurse: bool) {
        let geometry = self.is_visible(i) && self.items[i].child.is_some();
        let changed = self.set_expanded_inner(i, expanded, recurse);
        if (geometry && changed) || self.row_starts.first().copied() != self.root {
            self.assign_rows_from(self.items[i].row);
        }
    }

    fn set_expanded_inner(&mut self, i: usize, expanded: bool, recurse: bool) -> bool {
        let mut changed = self.items[i].expanded != expanded;
        if changed {
            self.items.set_expanded(i, expanded);
        }
        if recurse {
            let level = self.items[i].level;
            let mut at = self.items[i].child;
            while let Some(c) = at {
                if self.items[c].expanded != expanded {
                    self.items.set_expanded(c, expanded);
                    changed = true;
                }
                at = self.next_any(c).filter(|&n| self.items[n].level > level);
            }
        }
        changed
    }

    /// Expand the entire connected tree without a temporary DFS stack.
    /// The caller must have current row geometry before this operation.
    /// Reopening Find Folder on an already expanded tree does not recount rows.
    pub fn expand_all(&mut self) -> bool {
        let Some(root) = self.root else {
            return false;
        };
        let changed = self
            .items
            .iter()
            .zip(&self.removed)
            .any(|(item, removed)| !removed && !item.expanded);
        if changed {
            for i in 0..self.items.len() {
                if !self.removed[i] {
                    self.items.set_expanded(i, true);
                }
            }
        }
        if changed || self.row_starts.first() != Some(&root) {
            self.assign_rows();
        }
        changed
    }

    pub fn set_children_expanded(&mut self, parent: usize, expanded: bool) {
        let mut child = self.items[parent].child;
        let mut changed = false;
        while let Some(i) = child {
            child = self.items[i].next;
            changed |= self.set_expanded_inner(i, expanded, true);
        }
        if (changed && self.items[parent].expanded && self.is_visible(parent))
            || self.row_starts.first().copied() != self.root
        {
            self.assign_rows_from(self.items[parent].row);
        }
    }

    /// MakeVisible 0x7e45c8: expands all ancestors.
    pub fn make_visible(&mut self, i: usize) {
        let mut at = self.items[i].parent;
        let mut changed = false;
        while let Some(p) = at {
            if !self.items[p].expanded {
                changed = true;
                self.items.set_expanded(p, true);
            }
            at = self.items[p].parent;
        }
        if changed {
            self.assign_rows();
        }
    }

    /// Copy expansion state only for common nodes of a partial and a
    /// complete tree. Linear sibling merges avoid constructing full paths
    /// or repeating wide sibling searches when the cold scan finishes.
    pub fn inherit_expansion(&mut self, previous: &Tree) {
        let (Some(root), Some(old_root)) = (self.root, previous.root) else {
            return;
        };
        if !same_name(&self.items[root].name, &previous.items[old_root].name) {
            return;
        }
        let mut changed = self.items[root].expanded != previous.items[old_root].expanded;
        self.items
            .set_expanded(root, previous.items[old_root].expanded);
        // Retain only the two sibling cursors per ancestor. A directory
        // with 100k children no longer queues 100k matched pairs at once.
        let mut stack = vec![(self.items[root].child, previous.items[old_root].child)];
        while let Some((child, old)) = stack.last_mut() {
            let (Some(c), Some(o)) = (*child, *old) else {
                stack.pop();
                continue;
            };
            match name_order_total(&self.items[c].name, &previous.items[o].name) {
                std::cmp::Ordering::Less => *child = self.items[c].next,
                std::cmp::Ordering::Greater => *old = previous.items[o].next,
                std::cmp::Ordering::Equal => {
                    *child = self.items[c].next;
                    *old = previous.items[o].next;
                    changed |= self.items[c].expanded != previous.items[o].expanded;
                    self.items.set_expanded(c, previous.items[o].expanded);
                    let children = (self.items[c].child, previous.items[o].child);
                    if children.0.is_some() && children.1.is_some() {
                        stack.push(children);
                    }
                }
            }
        }
        if changed {
            self.assign_rows();
        }
    }

    /// Bounded estimate including tombstones, for the warm cache.
    pub fn estimated_bytes(&self) -> usize {
        self.items
            .estimated_bytes()
            // Count shared string payloads conservatively, including the
            // allocation header of nonempty names, in each warm snapshot.
            .saturating_add(
                self.items
                    .iter()
                    .filter(|i| !i.name.is_empty())
                    .map(|i| i.name.len() + 2 * std::mem::size_of::<usize>())
                    .sum::<usize>(),
            )
            .saturating_add(
                self.row_starts
                    .capacity()
                    .saturating_mul(std::mem::size_of::<usize>()),
            )
            .saturating_add(
                self.row_depth_blocks
                    .capacity()
                    .saturating_mul(std::mem::size_of::<usize>()),
            )
            .saturating_add(
                self.removed
                    .capacity()
                    .saturating_mul(std::mem::size_of::<bool>()),
            )
    }

    /// Reconcile only the directly enumerated children. Never erase cached
    /// subtrees on a failed/incomplete enumeration.
    pub fn refresh_children(
        &mut self,
        parent: usize,
        path: &Path,
        options: &ScanOptions,
    ) -> Option<bool> {
        let names = checked_child_folder_names(path, options)?;
        self.reconcile_children(parent, names)
    }

    /// A worker provides a complete sorted direct-child snapshot. Preserve
    /// IDs of surviving nodes and never follow reparse points from cached data.
    pub fn reconcile_children(&mut self, parent: usize, names: Vec<String>) -> Option<bool> {
        self.reconcile_children_with_renames(parent, names)
            .map(|(changed, _)| changed)
    }
    /// Also report exact-spelling edits of retained IDs. New and retired
    /// nodes do not change any other live item's full path.
    pub(crate) fn reconcile_children_with_renames(
        &mut self,
        parent: usize,
        names: Vec<String>,
    ) -> Option<(bool, bool)> {
        use std::collections::HashMap;
        if !self.is_live(parent) || self.items[parent].level >= 99 {
            return None;
        }
        // Most observations are identical. Avoid the temporary index,
        // cloned lowercase names and relinking work on a clean refresh.
        // The exact-case tie-break keeps valid `Foo`/`foo` siblings distinct.
        let names_ordered = names
            .windows(2)
            .all(|pair| name_order_total(&pair[0], &pair[1]).is_lt());
        if names_ordered
            && self
                .children(parent)
                .map(|i| self.items[i].name.as_ref())
                .eq(names.iter().map(String::as_str))
        {
            return Some((false, false));
        }
        let existing: Vec<_> = self.children(parent).collect();
        let existing_ordered = existing.windows(2).all(|pair| {
            name_order_total(&self.items[pair[0]].name, &self.items[pair[1]].name).is_lt()
        });
        if names_ordered && existing_ordered && !self.casefold_rename_between(&existing, &names) {
            return self.merge_children(parent, existing, names);
        }

        let mut seen = std::collections::HashSet::with_capacity(names.len());
        if names.iter().any(|name| !seen.insert(name.as_str())) {
            return None;
        }
        let mut by_name: HashMap<String, usize> = HashMap::with_capacity(existing.len());
        let mut by_fold: HashMap<String, Vec<usize>> = HashMap::new();
        for &i in &existing {
            let name = self.items[i].name.to_string();
            if by_name.insert(name.clone(), i).is_some() {
                return None;
            }
            by_fold.entry(name.to_lowercase()).or_default().push(i);
        }
        let mut used = std::collections::HashSet::with_capacity(existing.len());
        let mut assigned: Vec<Option<usize>> = vec![None; names.len()];
        for (index, name) in names.iter().enumerate() {
            if let Some(i) = by_name.remove(name) {
                assigned[index] = Some(i);
                used.insert(i);
            }
        }
        let mut unmatched: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, name) in names.iter().enumerate() {
            if assigned[index].is_none() {
                unmatched
                    .entry(name.to_lowercase())
                    .or_default()
                    .push(index);
            }
        }
        for (fold, indexes) in unmatched {
            let Some(old) = by_fold.get(&fold) else {
                continue;
            };
            let old: Vec<_> = old
                .iter()
                .copied()
                .filter(|id| !used.contains(id))
                .collect();
            // A one-to-one case-fold match is the existing case-only rename
            // behavior. Larger groups are ambiguous on a case-sensitive
            // directory: never guess which exact node a new spelling means.
            if old.len() == 1 && indexes.len() == 1 {
                assigned[indexes[0]] = Some(old[0]);
                used.insert(old[0]);
            }
        }
        let retired: Vec<_> = existing
            .iter()
            .copied()
            .filter(|id| !used.contains(id))
            .collect();
        let mut ordered = Vec::with_capacity(names.len());
        let mut changed = false;
        let mut renamed = false;
        for (index, name) in names.iter().enumerate() {
            let i = if let Some(i) = assigned[index] {
                if self.items[i].name.as_ref() != name {
                    self.items[i].name = Arc::from(name.as_str());
                    changed = true;
                    renamed = true;
                }
                i
            } else {
                changed = true;
                let i = self.push_owned(name.clone(), self.items[parent].level + 1, true);
                self.items[i].parent = Some(parent);
                i
            };
            ordered.push(i);
        }
        if !retired.is_empty() || existing != ordered {
            changed = true;
            self.retire_subtrees(retired);
            let first = ordered.first().copied();
            if self.items[parent].child != first {
                self.items[parent].child = first;
            }
            for (n, &i) in ordered.iter().enumerate() {
                let next = ordered.get(n + 1).copied();
                if self.items[i].next != next {
                    self.items[i].next = next;
                }
            }
        }
        Some((changed, renamed))
    }

    /// Detect a case-fold-equal old/new pair whose spellings differ. The two
    /// streams must already be ordered by `name_order_total`.
    fn casefold_rename_between(&self, existing: &[usize], names: &[String]) -> bool {
        let mut old = 0;
        let mut new = 0;
        while old < existing.len() && new < names.len() {
            let old_name = self.items[existing[old]].name.as_ref();
            let new_name = names[new].as_str();
            match name_order(old_name, new_name) {
                std::cmp::Ordering::Less => old += 1,
                std::cmp::Ordering::Greater => new += 1,
                std::cmp::Ordering::Equal => {
                    if old_name != new_name {
                        return true;
                    }
                    old += 1;
                    new += 1;
                }
            }
        }
        false
    }

    /// Sorted physical names and existing links form two monotonic streams.
    /// A real update needs no per-sibling hash keys or retained-ID set.
    fn merge_children(
        &mut self,
        parent: usize,
        existing: Vec<usize>,
        names: Vec<String>,
    ) -> Option<(bool, bool)> {
        use std::cmp::Ordering::{Equal, Greater, Less};
        let mut old = existing.iter().copied().peekable();
        let mut ordered = Vec::with_capacity(names.len());
        let mut retired = Vec::new();
        let mut changed = false;
        let mut renamed = false;
        for name in names {
            while let Some(i) = old.peek().copied() {
                if name_order_total(&self.items[i].name, &name) != Less {
                    break;
                }
                retired.push(old.next().unwrap());
            }
            let i = match old
                .peek()
                .copied()
                .map(|i| name_order_total(&self.items[i].name, &name))
            {
                Some(Equal) => {
                    let i = old.next().unwrap();
                    if self.items[i].name.as_ref() != name {
                        self.items[i].name = name.into();
                        changed = true;
                        renamed = true;
                    }
                    i
                }
                Some(Greater) | None => {
                    changed = true;
                    let i = self.push_owned(name, self.items[parent].level + 1, true);
                    self.items[i].parent = Some(parent);
                    i
                }
                Some(Less) => unreachable!(),
            };
            ordered.push(i);
        }
        retired.extend(old);
        if !retired.is_empty() || existing != ordered {
            changed = true;
            self.retire_subtrees(retired);
            let first = ordered.first().copied();
            if self.items[parent].child != first {
                self.items[parent].child = first;
            }
            for (n, &i) in ordered.iter().enumerate() {
                let next = ordered.get(n + 1).copied();
                if self.items[i].next != next {
                    self.items[i].next = next;
                }
            }
        }
        Some((changed, renamed))
    }

    /// A warm open revalidates only the chosen ancestor chain and direct
    /// children. Other branches remain a snapshot until explicitly refreshed.
    pub fn refresh_path(
        &mut self,
        root: &Path,
        target: &Path,
        options: &ScanOptions,
        cancel: &AtomicBool,
    ) -> bool {
        self.refresh_path_with_cache(root, target, options, cancel, None)
    }

    pub fn refresh_path_with_cache(
        &mut self,
        root: &Path,
        target: &Path,
        options: &ScanOptions,
        cancel: &AtomicBool,
        cache: Option<&crate::listing_cache::ListingCache>,
    ) -> bool {
        let root_text = root.to_string_lossy();
        let mut chain = Vec::new();
        let mut reached = false;
        for p in target.ancestors() {
            chain.push(p);
            if same_name(
                p.to_string_lossy().trim_end_matches('\\'),
                root_text.trim_end_matches('\\'),
            ) {
                reached = true;
                break;
            }
        }
        if !reached {
            return false;
        }
        let mut changed = false;
        for p in chain.into_iter().rev() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let text = p.to_string_lossy();
            let Some(i) = self.find_path(&text).filter(|&i| {
                same_name(
                    self.full_path(i).trim_end_matches('\\'),
                    text.trim_end_matches('\\'),
                )
            }) else {
                break;
            };
            if self.items[i].level >= 99 {
                break;
            }
            match read_child_names(p, options, cancel, cache)
                .and_then(|names| self.reconcile_children(i, names))
            {
                Some(updated) => changed |= updated,
                None => break,
            }
        }
        if changed {
            self.assign_rows();
        }
        changed
    }

    pub fn is_live(&self, i: usize) -> bool {
        self.removed.get(i).is_some_and(|removed| !removed)
    }

    /// Reclaim deleted slots only after ownership leaves the UI; no live
    /// row indices are invalidated. Avoid a second representation for the
    /// common case where the tree has no substantial fragmentation.
    pub fn compact_retired(&mut self) {
        let dead = self.removed.iter().filter(|r| **r).count();
        if dead < 256 || dead < self.items.len() / 4 {
            return;
        }
        if let Some(compact) = Self::from_owned_lines(self.to_lines()) {
            *self = compact;
        }
    }

    // Surviving IDs remain stable, but deleted names and links are never
    // needed by a tombstone. Share this release path with reconciliation.
    fn retire_subtrees(&mut self, mut pending: Vec<usize>) {
        while let Some(i) = pending.pop() {
            pending.extend(self.children(i));
            self.removed[i] = true;
            static EMPTY: std::sync::OnceLock<Arc<str>> = std::sync::OnceLock::new();
            self.items[i].name = EMPTY.get_or_init(|| Arc::from("")).clone();
            self.items[i].child = None;
            self.items[i].next = None;
        }
    }

    /// FUN_007e4a24 (focus handling is the caller's): removes it from the sibling chain and deletes its descendants.
    pub fn remove(&mut self, i: usize) {
        if let Some(parent) = self.items[i].parent {
            if self.items[parent].child == Some(i) {
                self.items[parent].child = self.items[i].next;
            } else if let Some(before) = self.before(i) {
                self.items[before].next = self.items[i].next;
            }
        } else if self.root == Some(i) {
            self.root = None;
        }
        self.retire_subtrees(vec![i]);
        self.assign_rows();
    }

    /// FUN_007e5754: attaches the root of `other` (another tree) under `parent` with its name as is and moves its descendants (FUN_007e57fc).
    pub fn graft(&mut self, parent: usize, other: &Tree) -> Option<usize> {
        let other_root = other.root?;
        let top = self.add_child(parent, &other.items[other_root].name)?;
        self.items
            .set_expanded(top, other.items[other_root].expanded);
        let mut stack = vec![(other_root, top)];
        while let Some((from, to)) = stack.pop() {
            let mut tail: Option<usize> = None;
            for c in other.children(from) {
                // The incoming tree's children are already sorted.
                let added = self.push(
                    &other.items[c].name,
                    self.items[to].level + 1,
                    other.items[c].expanded,
                );
                self.items[added].parent = Some(to);
                if let Some(tail) = tail {
                    self.items[tail].next = Some(added);
                } else {
                    self.items[to].child = Some(added);
                }
                tail = Some(added);
                stack.push((c, added));
            }
        }
        self.assign_rows();
        Some(top)
    }

    /// QuickSearch 0x7e885c: the item after `from` (or `from` itself with `include_from`) whose name starts with `prefix` (StrCmpNIW). When none to the end,
    /// continues from the root's first item up to before `from`. With `all` collapsed items are checked too (+0x34c).
    pub fn quick_search(
        &self,
        from: usize,
        prefix: &str,
        include_from: bool,
        all: bool,
    ) -> Option<usize> {
        let root = self.root?;
        let step = |i: usize| {
            if all {
                self.next_any(i)
            } else {
                self.next_visible(i)
            }
        };
        let prefix_lower = prefix.to_lowercase();
        let matches = |i: usize| {
            let name = &self.items[i].name;
            if name.is_ascii() && prefix.is_ascii() {
                name.get(..prefix.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
            } else {
                name.to_lowercase().starts_with(&prefix_lower)
            }
        };
        let mut at = if include_from {
            Some(from)
        } else if self.last == Some(from) && !all {
            Some(root)
        } else {
            step(from)
        };
        while let Some(i) = at {
            if i != root && matches(i) {
                return Some(i);
            }
            at = step(i);
        }
        let mut at = Some(root);
        while let Some(i) = at {
            if i == from {
                break;
            }
            if i != root && matches(i) {
                return Some(i);
            }
            at = step(i);
        }
        None
    }
}

/// A resumable, allocation-bounded preorder prefix lookup. The caller
/// must discard it when the tree is replaced or its membership changes.
/// This preserves the all-items QuickSearch order, including wraparound,
/// without copying the tree or blocking a UI frame on a million entries.
pub struct PrefixSearch {
    origin: usize,
    next: Option<usize>,
    wrapped: bool,
    prefix: String,
    lower: String,
    ascii: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrefixResult {
    Pending,
    Found(usize),
    Missing,
}

impl PrefixSearch {
    pub fn new(tree: &Tree, from: usize, prefix: &str, include_from: bool) -> Self {
        let next = if tree.is_live(from) {
            if include_from {
                Some(from)
            } else {
                tree.next_any(from)
            }
        } else {
            None
        };
        Self {
            origin: from,
            next,
            wrapped: false,
            prefix: prefix.to_owned(),
            lower: prefix.to_lowercase(),
            ascii: prefix.is_ascii(),
        }
    }
    fn matches(&self, name: &str) -> bool {
        // Only examine the relevant prefix bytes on the common ASCII
        // path; preserve Unicode lowercase semantics for other names.
        if self.ascii {
            if let Some(head) = name.get(..self.prefix.len()).filter(|h| h.is_ascii()) {
                return head.eq_ignore_ascii_case(&self.prefix);
            }
            if name.is_ascii() {
                return false;
            }
        }
        name.to_lowercase().starts_with(&self.lower)
    }
    pub fn advance(
        &mut self,
        tree: &Tree,
        limit: usize,
        budget: std::time::Duration,
    ) -> PrefixResult {
        let started = std::time::Instant::now();
        for visited in 0..limit {
            if self.next.is_none() && !self.wrapped {
                self.wrapped = true;
                self.next = tree.root;
            }
            let Some(i) = self.next else {
                return PrefixResult::Missing;
            };
            if self.wrapped && i == self.origin {
                return PrefixResult::Missing;
            }
            self.next = tree.next_any(i);
            if Some(i) != tree.root && self.matches(&tree.items[i].name) {
                return PrefixResult::Found(i);
            }
            if visited % 64 == 63 && started.elapsed() >= budget {
                return PrefixResult::Pending;
            }
        }
        PrefixResult::Pending
    }
}

/// TNXFolderTreeView scan settings.
#[derive(Clone, Debug, Default)]
pub struct ScanOptions {
    /// Hidden folders too (+0x355 ShowHiddenFolder).
    pub show_hidden: bool,
    /// Paths to skip (+0x35c, case-insensitive).
    pub excluded: Vec<String>,
    /// Depth limit (+0x360 on, +0x394 level). None = no limit (PartRefresh).
    pub max_level: Option<usize>,
}

/// FindFirstFileW(path\*) of RefreshFirstLevel 0x7e99e0: folder names directly below (without "." and "..", hidden ones only with show_hidden).
/// Same filter as scan (reparse points and excluded paths are left out).
pub fn child_folder_names(folder: &Path, options: &ScanOptions) -> Vec<String> {
    let Ok(read) = fs::read_dir(folder) else {
        return vec![];
    };
    let excluded = excluded_keys(options);
    read.flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            if !meta.is_dir()
                || meta.file_attributes() & 0x400 != 0
                || (!options.show_hidden && hidden(&meta))
            {
                return None;
            }
            // No path allocation or case folding when no exclusion is configured.
            if !excluded.is_empty()
                && excluded.contains(&entry.path().to_string_lossy().to_lowercase())
            {
                return None;
            }
            Some(entry.file_name().to_string_lossy().into_owned())
        })
        .collect()
}

fn checked_child_folder_names(folder: &Path, options: &ScanOptions) -> Option<Vec<String>> {
    read_child_names(folder, options, &AtomicBool::new(false), None)
}

/// Strict direct enumeration for warm F10 validation and live refresh.
/// Fall back to fresh filesystem data when a pane snapshot is unavailable.
pub fn read_child_names(
    folder: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    cache: Option<&crate::listing_cache::ListingCache>,
) -> Option<Vec<String>> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let excluded = excluded_keys(options);
    let mut names = if let Some(names) =
        cache.and_then(|c| c.current_folder_names(folder, options.show_hidden, cancel))
    {
        // The listing cache already checks current access, plain path,
        // volume identity and notification revision. Avoid a second
        // metadata walk on a proven cache hit.
        names
    } else {
        let meta = crate::fsops::plain_metadata(folder).ok()??;
        if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
            return None;
        }
        let rows = crate::folder_index::shared()
            .read(folder, cancel, cache.is_none())
            .ok()?;
        if cancel.load(Ordering::Relaxed) || crate::fsops::ensure_plain_path(folder).is_err() {
            return None;
        }
        return names_from_directories(folder, options, &rows);
    };
    if !excluded.is_empty() {
        names.retain(|n| !excluded.contains(&folder.join(n).to_string_lossy().to_lowercase()));
    }
    if !sort_unique_child_names(&mut names) {
        return None;
    }
    (!cancel.load(Ordering::Relaxed)).then_some(names)
}

/// Provider-independent filtering over the shared raw physical index.
pub(crate) fn names_from_directories(
    folder: &Path,
    options: &ScanOptions,
    rows: &[crate::folder_index::Directory],
) -> Option<Vec<String>> {
    let excluded = excluded_keys(options);
    let mut names: Vec<_> = rows
        .iter()
        .filter(|row| row.physical() && row.visible(options.show_hidden))
        .filter(|row| {
            excluded.is_empty()
                || !excluded.contains(&folder.join(&row.name).to_string_lossy().to_lowercase())
        })
        .map(|row| row.name.to_string_lossy().into_owned())
        .collect();
    sort_unique_child_names(&mut names).then_some(names)
}

// NTFS and a warm sorted listing often already return names in order. Avoid
// allocating a lowercase sort key for every entry in that common ASCII case.
// Case-fold-equal names use an exact-case tie-break so they can coexist on a
// case-sensitive directory.
fn sort_unique_child_names(names: &mut [String]) -> bool {
    if names.iter().all(|s| s.is_ascii())
        && names
            .windows(2)
            .all(|w| ascii_name_order(w[0].as_bytes(), w[1].as_bytes()) == std::cmp::Ordering::Less)
    {
        return true;
    }
    names.sort_by(|a, b| name_order_total(a, b));
    // Exact duplicates are corrupt input. Case-distinct names are valid in a
    // directory with per-directory case sensitivity enabled.
    !names.windows(2).any(|w| w[0] == w[1])
}

#[test]
fn sorted_child_names_keep_case_distinct_names_and_reject_exact_duplicates() {
    for input in [
        vec![],
        vec!["a"],
        vec!["A", "b", "C"],
        vec!["Z", "b", "a"],
        vec!["a", "A"],
        vec!["Foo", "foo"],
        vec!["a", "a"],
        vec!["\u{212a}", "k"],
        vec!["\u{ac00}", "Z", "\u{0130}", "i"],
    ] {
        let mut names: Vec<_> = input.into_iter().map(str::to_owned).collect();
        let mut expected = names.clone();
        expected.sort_by(|a, b| name_order_total(a, b));
        let unique = !expected.windows(2).any(|w| w[0] == w[1]);
        assert_eq!(sort_unique_child_names(&mut names), unique);
        assert_eq!(names, expected);
    }
}

/// Watch one selected local physical directory, not the whole drive.
/// Blocking metadata and notification waits stay on the owning worker.
pub fn watch_child_names(
    folder: &Path,
    options: &ScanOptions,
    stop: &AtomicBool,
    cache: Option<&crate::listing_cache::ListingCache>,
    mut publish: impl FnMut(Vec<String>),
) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::{INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Storage::FileSystem::{
            FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME,
            FILE_NOTIFY_CHANGE_SECURITY, FindCloseChangeNotification, FindFirstChangeNotificationW,
            FindNextChangeNotification,
        },
        System::Threading::WaitForSingleObject,
    };
    if !crate::listing_cache::supported_local_path(folder)
        || crate::fsops::ensure_plain_path(folder).is_err()
    {
        return;
    }
    let Some(identity) = crate::native::folder_size_identity(folder) else {
        return;
    };
    let wide: Vec<u16> = folder.as_os_str().encode_wide().chain(Some(0)).collect();
    let handle = unsafe {
        FindFirstChangeNotificationW(
            wide.as_ptr(),
            0,
            FILE_NOTIFY_CHANGE_DIR_NAME
                | FILE_NOTIFY_CHANGE_ATTRIBUTES
                | FILE_NOTIFY_CHANGE_SECURITY,
        )
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return;
    }
    struct Watch(windows_sys::Win32::Foundation::HANDLE);
    impl Drop for Watch {
        fn drop(&mut self) {
            unsafe {
                FindCloseChangeNotification(self.0);
            }
        }
    }
    let _watch = Watch(handle);
    let mut previous: Option<Vec<String>> = None;
    loop {
        if stop.load(Ordering::Relaxed)
            || crate::native::folder_size_identity(folder) != Some(identity)
        {
            break;
        }
        if let Some(names) = read_child_names(folder, options, stop, cache)
            && !stop.load(Ordering::Relaxed)
            && crate::native::folder_size_identity(folder) == Some(identity)
            && previous.as_ref() != Some(&names)
        {
            previous = Some(names.clone());
            publish(names);
        }
        loop {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            match unsafe { WaitForSingleObject(handle, 200) } {
                WAIT_TIMEOUT => continue,
                WAIT_OBJECT_0 => {
                    if unsafe { FindNextChangeNotification(handle) } == 0 {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(80));
                    break;
                }
                _ => return,
            }
        }
    }
}

/// SetShowHiddenFolder 0x7ea8b0: GetFileAttributesW(path) & FILE_ATTRIBUTE_HIDDEN.
pub fn is_hidden_folder(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| hidden(&m))
}

/// ScanDirectory 0x7e988c + ScanDir 0x7e9634: folders only, from `path`, as lines. First line = `path` (the root path at level 0, otherwise the name, expanded 1).
/// Child line expanded = (level - (start level + 1) < 2). Stops when `cancel` is set (+0x390). `progress` fires for each folder entered (OnScan).
fn scan_root_line(path: &Path) -> Line {
    let text = path.to_string_lossy();
    let level = path_level(&text);
    let name = if level == 0 {
        root_of(&text)
    } else {
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    (true, level, name)
}

pub fn scan(
    path: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> Vec<Line> {
    let mut lines = vec![scan_root_line(path)];
    let base = lines[0].1 + 1;
    if let Ok(read) = fs::read_dir(path) {
        scan_dir(
            read,
            base,
            base,
            options,
            &excluded_keys(options),
            cancel,
            progress,
            &mut lines,
            false,
        );
    }
    lines
}

fn root_of(path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    if chars.len() >= 2 && chars[1] == ':' {
        return format!("{}:\\", chars[0]);
    }
    path.to_owned()
}

fn excluded_keys(options: &ScanOptions) -> std::collections::HashSet<String> {
    options
        .excluded
        .iter()
        .map(|s| s.trim_end_matches('\\').to_lowercase())
        .collect()
}

/// A complete result can be published or saved. In checked mode an
/// interrupted provider enumeration must not masquerade as an empty tree.
/// Access-denied and concurrently removed children keep the legacy skip
/// semantics; other errors preserve the preceding valid snapshot.
fn scan_dir(
    read: fs::ReadDir,
    level: usize,
    base: usize,
    options: &ScanOptions,
    excluded: &std::collections::HashSet<String>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
    out: &mut Vec<Line>,
    checked: bool,
) -> bool {
    let skippable = |e: &std::io::Error| {
        matches!(
            e.kind(),
            std::io::ErrorKind::PermissionDenied
                | std::io::ErrorKind::NotFound
                | std::io::ErrorKind::NotADirectory
        )
    };
    let mut names: Vec<(String, PathBuf)> = vec![];
    for entry in read {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_error) if !checked => continue,
            Err(_) => return false,
        };
        // DirEntry already knows the type on Windows. Do not request
        // metadata for ordinary files while building a directory-only tree.
        match entry.file_type() {
            Ok(kind) if !kind.is_dir() || kind.is_symlink() => continue,
            Ok(_) => {}
            Err(error) if !checked || skippable(&error) => continue,
            Err(_) => return false,
        }
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(error) if !checked || skippable(&error) => continue,
            Err(_) => return false,
        };
        if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
            continue;
        }
        if !options.show_hidden && hidden(&meta) {
            continue;
        }
        let path = entry.path();
        if !excluded.is_empty() && excluded.contains(&path.to_string_lossy().to_lowercase()) {
            continue;
        }
        names.push((entry.file_name().to_string_lossy().into_owned(), path));
    }
    for (name, path) in names {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let children = match fs::read_dir(&path) {
            Ok(children) => children,
            Err(error) if !checked || skippable(&error) => continue,
            Err(_) => return false,
        };
        progress(&path);
        out.push((level.saturating_sub(base) < 2, level, name));
        if options.max_level.is_none_or(|max| max == 0 || level < max)
            && !scan_dir(
                children,
                level + 1,
                base,
                options,
                excluded,
                cancel,
                progress,
                out,
                checked,
            )
        {
            return false;
        }
    }
    !cancel.load(Ordering::Relaxed)
}

fn build_from_read(
    root: &Path,
    read: fs::ReadDir,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
    checked: bool,
) -> Option<Tree> {
    let mut lines = vec![(true, 0, root.to_string_lossy().into_owned())];
    let complete = scan_dir(
        read,
        1,
        2,
        options,
        &excluded_keys(options),
        cancel,
        progress,
        &mut lines,
        checked,
    );
    if checked && !complete {
        return None;
    }
    Tree::from_owned_lines(lines)
}

/// First useful cold view: the root, target's ancestor chain and direct
/// children. The complete configured-depth scan continues separately.
pub fn preview_path(
    root: &Path,
    target: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    cache: Option<&crate::listing_cache::ListingCache>,
) -> Option<Tree> {
    preview_path_coverage(root, target, options, cancel, cache).map(|(tree, _)| tree)
}
/// A partial model is distinct from a complete configured-depth scan:
/// only parents whose entire direct child list was verified are known.
pub fn preview_path_coverage(
    root: &Path,
    target: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    cache: Option<&crate::listing_cache::ListingCache>,
) -> Option<(Tree, std::collections::HashSet<usize>)> {
    preview_with_reader(root, target, options, cancel, |path| {
        read_child_names(path, options, cancel, cache)
    })
}

pub fn preview_with_reader(
    root: &Path,
    target: &Path,
    _options: &ScanOptions,
    cancel: &AtomicBool,
    mut read: impl FnMut(&Path) -> Option<Vec<String>>,
) -> Option<(Tree, std::collections::HashSet<usize>)> {
    let mut tree = Tree::with_root(&root.to_string_lossy());
    let mut known = std::collections::HashSet::new();
    let names = read(root)?;
    let parent = tree.root?;
    tree.reconcile_children(parent, names)?;
    known.insert(parent);
    let mut chain = Vec::new();
    let mut reached = false;
    for path in target.ancestors() {
        if same_name(
            path.to_string_lossy().trim_end_matches('\\'),
            root.to_string_lossy().trim_end_matches('\\'),
        ) {
            reached = true;
            break;
        }
        chain.push(path);
    }
    if reached {
        for path in chain.into_iter().rev() {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let Some(i) = tree.find_path(&path.to_string_lossy()) else {
                break;
            };
            let Some(names) = read(path) else {
                break;
            };
            if tree.reconcile_children(i, names).is_none() {
                break;
            }
            known.insert(i);
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    for i in 0..tree.items.len() {
        let expanded = known.contains(&i) && tree.items[i].level <= 3;
        tree.items.set_expanded(i, expanded);
    }
    tree.assign_rows();
    Some((tree, known))
}

/// Explicit full refresh retains the original configured depth.
pub fn build(
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> Tree {
    fs::read_dir(root)
        .ok()
        .and_then(|read| build_from_read(root, read, options, cancel, progress, false))
        .unwrap_or_else(|| Tree::with_root(&root.to_string_lossy()))
}
pub fn build_checked(
    root: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> Option<Tree> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    build_from_read(
        root,
        fs::read_dir(root).ok()?,
        options,
        cancel,
        progress,
        true,
    )
}
pub fn scan_checked(
    path: &Path,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Path),
) -> Option<Tree> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let read = fs::read_dir(path).ok()?;
    let mut lines = vec![scan_root_line(path)];
    let base = lines[0].1 + 1;
    if !scan_dir(
        read,
        base,
        base,
        options,
        &excluded_keys(options),
        cancel,
        progress,
        &mut lines,
        true,
    ) {
        return None;
    }
    Tree::from_owned_lines(lines)
}

/// FUN_007e3e7c: the tree file. With tfileinroot and not CD or removable, "root\treeinfo.xcd", otherwise `folder`\<volume serial>.xcd.
pub fn tree_file_name(
    root: &Path,
    in_root: bool,
    removable_or_cd: bool,
    serial: &str,
    folder: &Path,
) -> PathBuf {
    // Compatibility helper: the legacy root-write flag is deliberately
    // ignored. New F10 caches use cache_file below.
    let _ = (root, in_root, removable_or_cd);
    folder.join(format!("{serial}.xcd"))
}

/// Separate roots/volumes, visibility, exclusion rules and scan depth.
/// A legacy XCD has no such provenance, so never import it as a verified
/// new cache. Leave legacy files untouched and rebuild on first use.
pub fn cache_file(
    folder: &Path,
    root: &Path,
    serial: Option<u32>,
    options: &ScanOptions,
) -> PathBuf {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let mut excluded: Vec<_> = excluded_keys(options).into_iter().collect();
    excluded.sort_unstable();
    let key = (
        root.to_string_lossy().to_lowercase(),
        serial,
        options.show_hidden,
        options.max_level,
        excluded,
    );
    hash.update(serde_json::to_vec(&key).expect("serializable cache key"));
    folder.join(format!("tree-v2-{:x}.xcd", hash.finalize()))
}

const MAX_TREE_CACHE_BYTES: u64 = 64 * 1024 * 1024;

/// FUN_007e4f64: reads a tree file (UTF-16LE, no BOM). None when a line is invalid.
pub fn load_file(path: &Path) -> Option<Tree> {
    use std::io::Read;
    crate::fsops::ensure_plain_path(path).ok()?;
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_TREE_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_TREE_CACHE_BYTES || bytes.len() % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let text = String::from_utf16(&units).ok()?;
    let mut lines = vec![];
    for line in text.split(['\r', '\n']).filter(|l| !l.is_empty()) {
        let parsed = parse_line(line)?;
        if !lines.is_empty()
            && (parsed.2 == "." || parsed.2 == ".." || parsed.2.contains(['\\', '/', ':', '\0']))
        {
            return None;
        }
        lines.push(parsed);
    }
    Tree::from_owned_lines(lines)
}

/// FUN_007e5330: writes a tree file (UTF-16LE, no BOM, "%d%2d%s\r\n" per line).
pub fn save_file(tree: &Tree, path: &Path) -> Result<(), String> {
    let parent = path.parent().ok_or("invalid tree cache directory")?;
    crate::cache::prepare(parent)?;
    crate::fsops::ensure_plain_path(path)?;
    let mut bytes = vec![];
    let mut at = tree.root;
    while let Some(i) = at {
        let item = &tree.items[i];
        if item.level > 99 || item.name.contains(['\r', '\n', '\0']) {
            return Err("unrepresentable tree record".into());
        }
        for unit in format_line(item.expanded, item.level, &item.name).encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        if bytes.len() as u64 > MAX_TREE_CACHE_BYTES {
            return Err("tree cache exceeds limit".into());
        }
        at = tree.next_any(i);
    }
    crate::settings::atomic_write(path, &bytes)
}

/// Soft disk quota, only versioned files owned by this cache, never the
/// current file or unknown legacy files. Refuse reparse paths.
pub fn prune_cache(folder: &Path, keep: &Path) {
    use std::os::windows::fs::OpenOptionsExt;
    if crate::fsops::ensure_plain_path(folder).is_err() {
        return;
    }
    let Ok(read) = fs::read_dir(folder) else {
        return;
    };
    let mut files = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(key) = name
            .strip_prefix("tree-v2-")
            .and_then(|s| s.strip_suffix(".xcd"))
        else {
            continue;
        };
        if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_file() || meta.file_attributes() & 0x400 != 0 {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        files.push((modified, meta.len(), entry.path()));
    }
    files.sort_by_key(|f| f.0);
    let mut total = files.iter().map(|f| f.1).sum::<u64>();
    let mut count = files.len();
    for (_, bytes, path) in files {
        if total <= 128 * 1024 * 1024 && count <= 8 {
            break;
        }
        if path == keep || crate::fsops::ensure_plain_path(&path).is_err() {
            continue;
        }
        let Ok(guard) = fs::OpenOptions::new().read(true).share_mode(0).open(&path) else {
            continue;
        };
        // Only own disposable files; never truncate any hardlinked data.
        drop(guard);
        if fs::remove_file(path).is_ok() {
            total = total.saturating_sub(bytes);
            count -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Tree {
        let lines: Vec<Line> = [
            (true, 0, "C:\\"),
            (true, 1, "b"),
            (true, 2, "b1"),
            (true, 2, "b2"),
            (true, 1, "a"),
            (false, 1, "c"),
            (true, 2, "c1"),
        ]
        .iter()
        .map(|(e, l, n)| (*e, *l, n.to_string()))
        .collect();
        Tree::from_lines(&lines).unwrap()
    }

    fn names(tree: &Tree, ids: impl Iterator<Item = usize>) -> Vec<String> {
        ids.map(|i| tree.items[i].name.to_string()).collect()
    }

    #[test]
    fn batch1111_selected_branch_watch_create_rename_delete_and_stop() {
        let root = std::env::temp_dir().join(format!(
            "ndr-tree-watch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("a")).unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let path = root.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            watch_child_names(&path, &ScanOptions::default(), &flag, None, |names| {
                let _ = tx.send(names);
            })
        });
        struct Stop(std::sync::Arc<AtomicBool>);
        impl Drop for Stop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let guard = Stop(stop.clone());
        let wait = |expected: &[&str]| {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let names = rx
                    .recv_timeout(until.saturating_duration_since(std::time::Instant::now()))
                    .expect("watch did not publish");
                if names == expected {
                    break;
                }
            }
        };
        wait(&["a"]);
        fs::create_dir(root.join("b")).unwrap();
        wait(&["a", "b"]);
        fs::rename(root.join("b"), root.join("c")).unwrap();
        wait(&["a", "c"]);
        fs::remove_dir(root.join("a")).unwrap();
        wait(&["c"]);
        drop(guard);
        worker.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn batch1161_bulk_expansion_matches_repeated_recounts() {
        let mut lines = vec![(true, 0, "C:\\".to_owned())];
        for i in 0..1024 {
            lines.push((i % 2 == 0, 1, format!("folder-{i:04}")));
            lines.push((true, 2, "child".into()));
            lines.push((false, 3, "deep".into()));
        }
        let mut old = Tree::from_lines(&lines).unwrap();
        let mut new = old.clone();
        for expanded in [false, true, false, true] {
            let root = old.root.unwrap();
            let children: Vec<_> = old.children(root).collect();
            let at = std::time::Instant::now();
            for child in children {
                old.set_expanded(child, expanded, true);
            }
            let old_ms = at.elapsed().as_secs_f64() * 1000.;
            let at = std::time::Instant::now();
            new.set_children_expanded(new.root.unwrap(), expanded);
            let new_ms = at.elapsed().as_secs_f64() * 1000.;
            assert_eq!(old.to_lines(), new.to_lines());
            assert_eq!(old.row_starts, new.row_starts);
            assert_eq!(old.max_level, new.max_level);
            assert_eq!(old.last, new.last);
            for (i, (a, b)) in old.items.iter().zip(&new.items).enumerate() {
                if old.is_visible(i) {
                    assert_eq!(a.row, b.row);
                }
            }
            println!(
                "B1161 expanded={expanded} nodes={} repeated_ms={old_ms:.3} single_ms={new_ms:.3}",
                new.count()
            );
        }
    }

    #[test]
    fn batch1221_sorted_reconciliation_preserves_live_nodes_and_renames() {
        let lines = vec![
            (true, 0, "C:\\".into()),
            (true, 1, "Alpha".into()),
            (false, 2, "child".into()),
            (true, 1, "Beta".into()),
            (false, 2, "retired".into()),
            (true, 1, "Delta".into()),
            (true, 1, "Omega".into()),
        ];
        let mut tree = Tree::from_lines(&lines).unwrap();
        let parent = tree.root.unwrap();
        let alpha = tree.find_path("C:\\Alpha").unwrap();
        let child = tree.find_path("C:\\Alpha\\child").unwrap();
        let beta = tree.find_path("C:\\Beta").unwrap();
        let retired = tree.find_path("C:\\Beta\\retired").unwrap();
        let delta = tree.find_path("C:\\Delta").unwrap();
        let before = tree.to_lines();
        assert_eq!(
            tree.reconcile_children_with_renames(
                parent,
                ["Alpha", "Beta", "Delta", "Omega"]
                    .map(str::to_owned)
                    .to_vec()
            ),
            Some((false, false))
        );
        assert_eq!(tree.to_lines(), before);
        assert_eq!(
            tree.reconcile_children_with_renames(
                parent,
                ["Alpha", "Charlie", "Delta", "Omega"]
                    .map(str::to_owned)
                    .to_vec()
            ),
            Some((true, false))
        );
        assert_eq!(
            tree.reconcile_children_with_renames(
                parent,
                ["alpha", "Charlie", "Delta", "Omega", "Zulu"]
                    .map(str::to_owned)
                    .to_vec()
            ),
            Some((true, true))
        );
        tree.assign_rows();
        assert_eq!(tree.find_path("C:\\alpha"), Some(alpha));
        assert_eq!(tree.find_path("C:\\alpha\\child"), Some(child));
        assert_eq!(tree.find_path("C:\\Delta"), Some(delta));
        assert!(!tree.is_live(beta) && !tree.is_live(retired));
        assert_eq!(
            tree.children(parent)
                .map(|i| tree.items[i].name.as_ref())
                .collect::<Vec<_>>(),
            vec!["alpha", "Charlie", "Delta", "Omega", "Zulu"]
        );
        assert!(tree.find_path("C:\\Beta").is_none());
        let saved = tree.to_lines();
        assert_eq!(Tree::from_lines(&saved).unwrap().to_lines(), saved);
    }

    #[test]
    fn case_distinct_siblings_reconcile_and_lookup_by_exact_case() {
        let mut inserted = Tree::with_root("C:\\");
        let inserted_root = inserted.root.unwrap();
        let inserted_upper = inserted.add_child(inserted_root, "Foo").unwrap();
        let inserted_lower = inserted.add_child(inserted_root, "foo").unwrap();
        assert_ne!(inserted_upper, inserted_lower);
        assert!(inserted.add_child(inserted_root, "foo").is_none());
        assert_eq!(
            names(&inserted, inserted.children(inserted_root)),
            vec!["Foo", "foo"]
        );

        let mut tree = Tree::with_root("C:\\");
        let root = tree.root.unwrap();
        assert_eq!(
            tree.reconcile_children_with_renames(root, vec!["Foo".into(), "foo".into()]),
            Some((true, false))
        );
        let foo = tree.find_path("C:\\Foo").unwrap();
        let lower = tree.find_path("C:\\foo").unwrap();
        assert_ne!(foo, lower);
        assert!(tree.find_path("C:\\FOO").is_none());
        assert_eq!(names(&tree, tree.children(root)), vec!["Foo", "foo"]);

        // A one-to-one case-only rename still retains its ID, while the
        // other exact-case sibling remains a distinct live node.
        assert_eq!(
            tree.reconcile_children_with_renames(root, vec!["Foo".into(), "fOo".into()]),
            Some((true, true))
        );
        assert_eq!(tree.find_path("C:\\fOo"), Some(lower));
        assert!(tree.find_path("C:\\foo").is_none());
        assert_eq!(tree.find_path("C:\\Foo"), Some(foo));
        assert_eq!(names(&tree, tree.children(root)), vec!["Foo", "fOo"]);

        let lines = tree.to_lines();
        let restored = Tree::from_cache_lines(lines.clone()).unwrap();
        assert_eq!(restored.to_lines(), lines);
    }

    #[test]
    fn case_sensitive_directory_children_are_read_and_restored() {
        use std::{os::windows::fs::OpenOptionsExt, os::windows::io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES,
            SetFileInformationByHandle,
        };

        let base = std::env::temp_dir().join(format!(
            "ndr-case-sensitive-tree-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&base).unwrap();
        let enabled = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&base)
            .is_ok_and(|handle| {
                let info: u32 = 1;
                unsafe {
                    SetFileInformationByHandle(
                        handle.as_raw_handle(),
                        23, // FileCaseSensitiveInfo
                        (&info as *const u32).cast(),
                        std::mem::size_of::<u32>() as u32,
                    ) != 0
                }
            });
        if !enabled
            || fs::create_dir(base.join("Foo")).is_err()
            || fs::create_dir(base.join("foo")).is_err()
        {
            eprintln!(
                "per-directory case-sensitive fixture unavailable; helper assertions still ran"
            );
            let _ = fs::remove_dir_all(&base);
            return;
        }

        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        let names = read_child_names(&base, &options, &cancel, None).unwrap();
        assert_eq!(names, vec!["Foo", "foo"]);
        let (tree, _) = preview_path_coverage(&base, &base, &options, &cancel, None).unwrap();
        assert!(
            tree.find_path(&base.join("Foo").to_string_lossy())
                .is_some()
        );
        assert!(
            tree.find_path(&base.join("foo").to_string_lossy())
                .is_some()
        );
        assert!(
            tree.find_path(&base.join("FOO").to_string_lossy())
                .is_none()
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn repeated_duplicate_insertion_preserves_storage_links_and_ids() {
        let mut tree = Tree::with_root("C:\\");
        let root = tree.root.unwrap();
        let beta = tree.add_child(root, "Beta").unwrap();
        let alpha = tree.add_child(root, "Alpha").unwrap();
        let unicode = tree.add_child(root, "Ärger").unwrap();
        tree.add_child(beta, "child").unwrap();
        tree.assign_rows();
        let items = tree.items.clone();
        let removed = tree.removed.clone();
        let rows = tree.row_starts.clone();
        let bytes = tree.estimated_bytes();
        let count = tree.count();
        for _ in 0..512 {
            for name in ["Alpha", "Beta", "Ärger"] {
                assert!(tree.add_child(root, name).is_none());
            }
        }
        assert_eq!(tree.count(), count);
        assert_eq!(tree.estimated_bytes(), bytes);
        assert_eq!(tree.items, items);
        assert_eq!(tree.removed, removed);
        assert_eq!(tree.row_starts, rows);
        assert_eq!(tree.find_path("C:\\Alpha"), Some(alpha));
        assert_eq!(tree.find_path("C:\\Beta"), Some(beta));
        assert_eq!(tree.find_path("C:\\Ärger"), Some(unicode));
        let next = tree.items.len();
        assert_eq!(tree.add_child(root, "Delta"), Some(next));
        assert_eq!(
            tree.children(root).collect::<Vec<_>>(),
            vec![alpha, beta, next, unicode]
        );
    }

    #[test]
    fn subtree_retirement_releases_names_and_preserves_surviving_ids() {
        let lines = vec![
            (true, 0, "C:\\".into()),
            (true, 1, format!("Alpha{}", "x".repeat(4096))),
            (true, 2, "child".into()),
            (true, 3, "leaf".into()),
            (true, 1, "Beta".into()),
        ];
        let original = Tree::from_owned_lines(lines).unwrap();
        let root = original.root.unwrap();
        let removed = original.items[root].child.unwrap();
        let kept = original.items[removed].next.unwrap();
        for mode in 0..3 {
            let mut tree = original.clone();
            if mode == 2 {
                let mut renamed = tree.items[removed].name.to_string();
                renamed.replace_range(..5, "Zulu_");
                tree.items[removed].name = renamed.into();
            }
            let before = tree.estimated_bytes();
            if mode == 0 {
                tree.remove(removed);
            } else {
                assert_eq!(
                    tree.reconcile_children(root, vec!["Beta".into()]),
                    Some(true)
                );
                tree.assign_rows();
            }
            assert!(tree.is_live(kept));
            assert_eq!(tree.items[root].child, Some(kept));
            assert_eq!(tree.count(), 2);
            assert!(tree.estimated_bytes() + 4096 < before);
            for i in [removed, removed + 1, removed + 2] {
                assert!(!tree.is_live(i));
                assert_eq!(tree.items[i].name.len(), 0);
                assert!(tree.items[i].child.is_none() && tree.items[i].next.is_none());
            }
            assert_eq!(
                tree.to_lines(),
                vec![(true, 0, "C:\\".into()), (true, 1, "Beta".into())]
            );
        }
    }

    #[test]
    fn batch1141_compact_retired_tree_preserves_live_paths_and_expansion() {
        let mut lines = vec![(true, 0, "C:\\".to_owned())];
        lines.extend((0..1024).map(|i| (i % 2 == 0, 1, format!("folder-{i:04}"))));
        let mut tree = Tree::from_lines(&lines).unwrap();
        let names: Vec<_> = (512..1024).map(|i| format!("folder-{i:04}")).collect();
        assert_eq!(
            tree.reconcile_children(tree.root.unwrap(), names),
            Some(true)
        );
        tree.assign_rows();
        let before = tree.estimated_bytes();
        let expected = tree.to_lines();
        tree.compact_retired();
        assert_eq!(tree.to_lines(), expected);
        assert_eq!(tree.items.len(), 513);
        assert!(tree.estimated_bytes() < before);
    }

    #[test]
    fn batch1001_bulk_restore_preserves_order_and_rejects_bad_records() {
        let mut lines = vec![(true, 0, "C:\\".to_owned())];
        for i in (0..4096).rev() {
            lines.push((i % 2 == 0, 1, format!("folder-{i:05}")));
            if i % 8 == 0 {
                lines.push((true, 2, format!("child-{i:05}")));
            }
        }
        let tree = Tree::from_lines(&lines).unwrap();
        let names: Vec<_> = tree
            .children(tree.root.unwrap())
            .map(|i| tree.items[i].name.as_ref())
            .collect();
        assert_eq!(names.len(), 4096);
        assert!(names.windows(2).all(|p| p[0] < p[1]));
        let saved = tree.to_lines();
        assert_eq!(Tree::from_lines(&saved).unwrap().to_lines(), saved);
        assert_eq!(
            tree.find_path("C:\\folder-00008\\child-00008")
                .map(|i| tree.items[i].name.as_ref()),
            Some("child-00008")
        );
        assert!(tree.find_path("D:\\folder-00008").is_none());
        assert!(Tree::from_lines(&[(true, 0, "C:\\".into()), (true, 2, "bad".into())]).is_none());
        assert!(Tree::from_lines(&[(true, 0, "C:\\".into()), (true, 0, "D:\\".into())]).is_none());
    }

    #[test]
    fn batch1055_cache_identity_corruption_and_bounded_storage() {
        let root = std::env::temp_dir().join(format!(
            "ndr-tree-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cache = root.join("cache/folder_tree");
        let drive = root.join("drive");
        fs::create_dir_all(&drive).unwrap();
        let options = ScanOptions::default();
        let file = cache_file(&cache, &drive, Some(1), &options);
        assert_eq!(file.parent(), Some(cache.as_path()));
        assert_ne!(file, cache_file(&cache, &drive, Some(2), &options));
        assert_ne!(
            file,
            cache_file(
                &cache,
                &drive,
                Some(1),
                &ScanOptions {
                    show_hidden: true,
                    ..options.clone()
                }
            )
        );
        assert_ne!(
            file,
            cache_file(
                &cache,
                &drive,
                Some(1),
                &ScanOptions {
                    max_level: Some(2),
                    ..options.clone()
                }
            )
        );
        assert_ne!(
            file,
            cache_file(&cache, &root.join("other"), Some(1), &options)
        );
        let tree = sample();
        save_file(&tree, &file).unwrap();
        assert_eq!(load_file(&file).unwrap().to_lines(), tree.to_lines());
        assert!(!drive.join("treeinfo.xcd").exists());
        let original = fs::read(&file).unwrap();
        let bad = cache.join("corrupt.xcd");
        fs::write(&bad, [1, 2, 3]).unwrap();
        assert!(load_file(&bad).is_none());
        let bytes: Vec<_> = "1 0C:\\\r\n1 1..\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        fs::write(&bad, bytes).unwrap();
        assert!(load_file(&bad).is_none());
        let unknown = cache.join("preserve.txt");
        fs::write(&unknown, b"untouched").unwrap();
        for serial in 10..22 {
            let f = cache_file(&cache, &drive, Some(serial), &options);
            save_file(&tree, &f).unwrap();
        }
        prune_cache(&cache, &file);
        let count = fs::read_dir(&cache)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("tree-v2-"))
            .count();
        assert!(count <= 8);
        assert_eq!(fs::read(&file).unwrap(), original);
        assert_eq!(fs::read(&unknown).unwrap(), b"untouched");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn batch1066_warm_path_refresh_keeps_subtrees_and_observes_changes() {
        let root = std::env::temp_dir().join(format!(
            "ndr-tree-refresh-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for d in ["a/keep/deep", "a/remove", "b/untouched/child"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let options = ScanOptions::default();
        let mut tree = build(&root, &options, &AtomicBool::new(false), &mut |_| {});
        let target = root.join("a");
        let keep = tree
            .find_path(&root.join("a/keep/deep").to_string_lossy())
            .unwrap();
        let other = tree
            .find_path(&root.join("b/untouched/child").to_string_lossy())
            .unwrap();
        fs::remove_dir(root.join("a/remove")).unwrap();
        fs::create_dir(root.join("a/added")).unwrap();
        assert!(tree.refresh_path(&root, &target, &options, &AtomicBool::new(false)));
        assert!(
            tree.find_path(&root.join("a/added").to_string_lossy())
                .is_some()
        );
        assert!(
            tree.find_path(&root.join("a/remove").to_string_lossy())
                .is_none()
        );
        assert_eq!(
            tree.find_path(&root.join("a/keep/deep").to_string_lossy()),
            Some(keep)
        );
        assert_eq!(
            tree.find_path(&root.join("b/untouched/child").to_string_lossy()),
            Some(other)
        );
        let snapshot = tree.to_lines();
        let a = tree.find_path(&target.to_string_lossy()).unwrap();
        assert!(
            tree.refresh_children(a, &root.join("missing"), &options)
                .is_none()
        );
        assert_eq!(tree.to_lines(), snapshot);
        assert!(!tree.refresh_path(&root, &target, &options, &AtomicBool::new(true)));
        assert_eq!(tree.to_lines(), snapshot);
        fs::remove_dir_all(root).unwrap();
    }

    fn restore_records(lines: &[(bool, usize, Arc<str>)], fresh: bool) -> Option<Tree> {
        let records = lines.iter().cloned().map(Some);
        if fresh {
            Tree::build_line_iter_using::<item_pages::FreshPages>(records, lines.len(), true)
        } else {
            Tree::build_line_iter_using::<ItemPages>(records, lines.len(), true)
        }
    }

    fn assert_restore_equal(a: &Tree, b: &Tree) {
        assert_eq!(a.items, b.items);
        assert_eq!(a.root, b.root);
        assert_eq!(a.removed, b.removed);
        assert_eq!(a.row_starts, b.row_starts);
        assert_eq!(a.row_depth_blocks, b.row_depth_blocks);
        assert_eq!(a.max_level, b.max_level);
        assert_eq!(a.last, b.last);
        assert_eq!(a.items.capacity(), b.items.capacity());
        // Exact-capacity page directories may use fewer bytes than the
        // legacy Vec minimum-growth allocation on small trees.
        assert!(b.items.estimated_bytes() <= a.items.estimated_bytes());
    }

    #[test]
    fn fresh_page_restore_matches_shared_pages_and_preserves_cow() {
        let mut records = vec![(true, 0, Arc::from("C:\\"))];
        for branch in (0..20).rev() {
            records.push((branch % 2 == 0, 1, Arc::from(format!("Branch-{branch:03}"))));
            for child in (0..60).rev() {
                records.push((
                    child % 3 == 0,
                    2,
                    Arc::from(format!("\u{d55c}\u{ae00}-{child:03}")),
                ));
            }
        }
        let baseline = restore_records(&records, false).unwrap();
        let mut fresh = restore_records(&records, true).unwrap();
        assert_restore_equal(&baseline, &fresh);
        let previous = fresh.clone();
        assert!(fresh.same_membership(&previous));
        assert!(fresh.items.shares(&previous.items));
        fresh.add_child(fresh.root.unwrap(), "Extra").unwrap();
        assert!(!fresh.same_membership(&previous));
        assert_restore_equal(&baseline, &previous);
        records.push((true, 1, Arc::from("Branch-000")));
        assert!(restore_records(&records, true).is_none());
        assert!(restore_records(&records, false).is_none());
        for records in [
            vec![Some((true, 0, Arc::from("C:\\"))), None],
            vec![
                Some((true, 0, Arc::from("C:\\"))),
                Some((true, 2, Arc::from("bad"))),
            ],
            vec![Some((true, 0, Arc::from("C:\\")))],
        ] {
            assert!(Tree::from_cache_iter(records.into_iter(), 2).is_none());
        }
    }

    #[test]
    #[ignore = "explicit 100k/1m fresh page restore A/B; prebuilt verified name records"]
    fn fresh_page_restore_ab_benchmark() {
        for branches in [1000, 10000] {
            let mut records = Vec::with_capacity(1 + branches * 100);
            records.push((true, 0, Arc::from("C:\\")));
            for branch in 0..branches {
                records.push((branch % 4 != 0, 1, Arc::from(format!("Branch-{branch:05}"))));
                for child in 0..99 {
                    records.push((true, 2, Arc::from(format!("Folder-{child:03}"))));
                }
            }
            let mut times = [Vec::new(), Vec::new()];
            for round in 0..5 {
                let mut trees = [None, None];
                for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let start = std::time::Instant::now();
                    let tree = restore_records(&records, mode == 1).unwrap();
                    let ms = start.elapsed().as_secs_f64() * 1000.0;
                    println!(
                        "FRESH_RESTORE nodes={} mode={mode} round={round} ms={ms:.3} resident={}",
                        records.len(),
                        tree.estimated_bytes()
                    );
                    times[mode].push(ms);
                    trees[mode] = Some(tree);
                }
                assert_restore_equal(trees[0].as_ref().unwrap(), trees[1].as_ref().unwrap());
            }
            for group in &mut times {
                group.sort_by(f64::total_cmp);
            }
            println!(
                "FRESH_RESTORE_MEDIAN nodes={} shared_ms={:.3} fresh_ms={:.3}",
                records.len(),
                times[0][2],
                times[1][2]
            );
        }
    }

    #[test]
    #[ignore = "explicit wide-tree performance benchmark"]
    fn batch1025_wide_tree_restore_benchmark() {
        let rows = 4096usize;
        let mut lines = vec![(true, 0, "C:\\".into())];
        lines.extend((0..rows).map(|i| (true, 1, format!("folder-{i:05}"))));
        let mut old_times = vec![];
        let mut new_times = vec![];
        for _ in 0..3 {
            let at = std::time::Instant::now();
            let mut old = Tree::with_root("C:\\");
            let r = old.root.unwrap();
            for l in &lines[1..] {
                old.add_child(r, &l.2);
            }
            old.assign_rows();
            old_times.push(at.elapsed().as_secs_f64() * 1000.);
            let at = std::time::Instant::now();
            let new = Tree::from_lines(&lines).unwrap();
            new_times.push(at.elapsed().as_secs_f64() * 1000.);
            assert_eq!(old.to_lines(), new.to_lines());
        }
        let mut large = vec![(true, 0, "C:\\".into())];
        large.extend((0..100000).map(|i| (true, 1, format!("folder-{i:06}"))));
        let at = std::time::Instant::now();
        let tree = Tree::from_lines(&large).unwrap();
        println!(
            "B1025 rows={rows} old_ms={old_times:?} new_ms={new_times:?} rows100k_ms={:.3} resident_bytes={}",
            at.elapsed().as_secs_f64() * 1000.,
            tree.estimated_bytes()
        );
        assert_eq!(tree.count(), 100001);
    }

    #[test]
    fn full_expansion_and_reusable_paths_preserve_tree_geometry() {
        for root in [
            "C:\\",
            "D:",
            "\\\\server\\share",
            "\\\\?\\C:\\long",
            "relative",
            "\u{d55c}\u{ae00}",
        ] {
            let mut t = Tree::from_owned_lines(vec![
                (true, 0, root.into()),
                (false, 1, "Alpha".into()),
                (false, 2, "\u{03a3}\u{d55c}".into()),
                (false, 1, "Beta".into()),
                (false, 2, "leaf".into()),
                (false, 1, "Retired".into()),
            ])
            .unwrap();
            let dead = t.children(t.root.unwrap()).last().unwrap();
            t.remove(dead);
            let mut reference = t.clone();
            let r = reference.root.unwrap();
            reference.set_expanded(r, true, true);
            assert!(t.expand_all());
            assert_eq!(t.items, reference.items);
            assert_eq!(t.row_starts, reference.row_starts);
            assert_eq!(t.max_level, reference.max_level);
            assert_eq!(t.last, reference.last);
            assert!(!t.expand_all());
            assert!(!t.is_live(dead));
            assert!(!t.items[dead].expanded);
            let mut buffer = PathBuf::new();
            let mut ancestors = Vec::new();
            let mut at = t.root;
            while let Some(i) = at {
                let mut parts = vec![];
                let mut n = i;
                while let Some(parent) = t.items[n].parent {
                    parts.push(t.items[n].name.as_ref());
                    n = parent;
                }
                let mut root = t.items[n].name.to_string();
                if !root.is_empty()
                    && (root.contains(':') || root.starts_with(['/', '\\']))
                    && !root.ends_with('\\')
                {
                    root.push('\\');
                }
                let mut expected = PathBuf::from(root);
                for part in parts.into_iter().rev() {
                    expected.push(part);
                }
                t.write_full_path(i, &mut buffer, &mut ancestors);
                assert_eq!(buffer.as_os_str(), expected.as_os_str());
                assert_eq!(t.full_path(i), expected.to_string_lossy());
                at = t.next_any(i);
            }
            let mut visited = Vec::new();
            t.visit_paths(t.root.unwrap(), |i, path| {
                assert_eq!(path.as_os_str(), Path::new(&t.full_path(i)).as_os_str());
                visited.push(i);
                true
            });
            assert_eq!(visited.len(), t.count());
            assert!(!visited.contains(&dead));
            let a = t.children(t.root.unwrap()).next().unwrap();
            let b = t.items[a].next.unwrap();
            t.visit_paths(a, |i, path| {
                assert!(i == a || t.has_as_parent(i, a));
                assert_eq!(path.as_os_str(), Path::new(&t.full_path(i)).as_os_str());
                true
            });
            t.set_expanded(a, false, true);
            assert!(!t.items[a].expanded && t.items[b].expanded);
            assert!(t.expand_all());
        }
    }

    #[test]
    #[ignore = "explicit synthetic traversal benchmark"]
    fn benchmark_reused_preorder_paths_100k() {
        use std::{hint::black_box, time::Instant};
        let mut lines = vec![(true, 0, "C:\\".into())];
        for i in 0..100 {
            lines.push((true, 1, format!("group-{i:03}")));
            for j in 0..10 {
                lines.push((true, 2, format!("branch-{j:02}")));
                for k in 0..100 {
                    lines.push((true, 3, format!("folder-{k:03}")));
                }
            }
        }
        let tree = Tree::from_cache_lines(lines).unwrap();
        for trial in 0..5 {
            let reference = || {
                let mut path = PathBuf::new();
                let mut ancestors = Vec::new();
                let mut at = tree.root;
                let mut total = 0usize;
                while let Some(i) = at {
                    tree.write_full_path(i, &mut path, &mut ancestors);
                    total += black_box(path.as_os_str().len());
                    at = tree.next_any(i);
                }
                total
            };
            let candidate = || {
                let mut total = 0usize;
                tree.visit_paths(tree.root.unwrap(), |_, path| {
                    total += black_box(path.as_os_str().len());
                    true
                });
                total
            };
            let measure = |f: &dyn Fn() -> usize| {
                let start = Instant::now();
                (f(), start.elapsed().as_secs_f64() * 1000.)
            };
            let (before, after) = if trial % 2 == 0 {
                (measure(&reference), measure(&candidate))
            } else {
                let after = measure(&candidate);
                (measure(&reference), after)
            };
            assert_eq!(before.0, after.0);
            println!(
                "F10_PATH_WALK nodes={} before_ms={:.3} after_ms={:.3}",
                tree.count(),
                before.1,
                after.1
            );
        }
    }

    #[test]
    #[ignore = "explicit visible-row suffix performance comparison"]
    fn row_suffix_geometry_benchmark() {
        let mut lines = vec![(true, 0, "D:\\".into())];
        for i in 0..100_000 {
            lines.push((true, 1, format!("branch-{i:06}")));
            lines.push((true, 2, "child-a".into()));
            lines.push((true, 2, "child-b".into()));
        }
        let mut a = Tree::from_owned_lines(lines).unwrap();
        let mut b = a.clone();
        let target = a.find_path("D:\\branch-099000").unwrap();
        let row = a.items[target].row;
        // Detach both before timing so this compares geometry, not COW.
        a.items.detach_pages();
        let _ = std::ops::DerefMut::deref_mut(&mut a.row_starts);
        let _ = std::ops::DerefMut::deref_mut(&mut a.row_depth_blocks);
        b.items.detach_pages();
        let _ = std::ops::DerefMut::deref_mut(&mut b.row_starts);
        let _ = std::ops::DerefMut::deref_mut(&mut b.row_depth_blocks);
        let mut full = std::time::Duration::ZERO;
        let mut suffix = std::time::Duration::ZERO;
        for i in 0..10 {
            let expanded = i % 2 == 1;
            let t = std::time::Instant::now();
            a.set_expanded_inner(target, expanded, false);
            a.assign_rows();
            full += t.elapsed();
            let t = std::time::Instant::now();
            b.set_expanded(target, expanded, false);
            suffix += t.elapsed();
            assert_eq!(a.row_starts, b.row_starts);
            assert_eq!(a.max_level, b.max_level);
            assert_eq!(a.last, b.last);
        }
        eprintln!(
            "F10_ROW_SUFFIX nodes={} initial_row={row} full_mean_ms={:.3} suffix_mean_ms={:.3}",
            a.count(),
            full.as_secs_f64() * 100.,
            suffix.as_secs_f64() * 100.
        );
    }

    #[test]
    fn row_suffix_rebuild_matches_full_geometry_for_expansion_and_membership() {
        let mut lines = vec![(true, 0, "C:\\".into())];
        for i in 0..1600 {
            lines.push((true, 1, format!("branch-{i:04}")));
            lines.push((true, 2, "child".into()));
            if i == 1300 {
                lines.push((true, 3, "deep".into()));
            }
        }
        let mut tree = Tree::from_owned_lines(lines).unwrap();
        let assert_geometry = |t: &Tree| {
            let mut full = t.clone();
            full.assign_rows();
            assert_eq!(t.row_starts, full.row_starts);
            assert_eq!(t.last, full.last);
            assert_eq!(t.max_level, full.max_level);
            for &i in t.row_starts.iter() {
                let mut next = Some(i);
                while let Some(n) = next {
                    if !t.is_visible(n) || t.items[n].row != t.items[i].row {
                        break;
                    }
                    assert_eq!(t.items[n].row, full.items[n].row);
                    next = t.next_from_visible(n);
                }
            }
        };
        let branch = tree.find_path("C:\\branch-1300").unwrap();
        let prefix = tree.row_starts[..1024].to_vec();
        tree.set_expanded(branch, false, false);
        assert_geometry(&tree);
        assert_eq!(tree.max_level, 2);
        assert_eq!(&tree.row_starts[..1024], prefix.as_slice());
        tree.set_expanded(branch, true, false);
        assert_geometry(&tree);
        assert_eq!(tree.max_level, 3);
        let row = tree.items[branch].row;
        tree.reconcile_children(branch, vec!["added".into(), "child".into()])
            .unwrap();
        tree.assign_rows_from(row);
        assert_geometry(&tree);
        tree.reconcile_children(branch, vec!["added".into()])
            .unwrap();
        tree.assign_rows_from(row);
        assert_geometry(&tree);
        assert_eq!(tree.max_level, 2);
        let mut reference = tree.clone();
        reference.assign_rows();
        assert_eq!(tree.row_starts, reference.row_starts);
    }

    #[test]
    fn page_cow_reconciles_large_sibling_set_without_detaching_unrelated_pages() {
        let mut lines = vec![(true, 0, "D:\\".into())];
        for i in 0..40_000 {
            lines.push((true, 1, format!("branch-{i:05}")));
        }
        let mut tree = Tree::from_owned_lines(lines).unwrap();
        let original = tree.clone();
        let root = tree.root.unwrap();
        let target = tree.find_path("D:\\branch-20000").unwrap();
        tree.items.set_expanded(target, false);
        assert!(tree.same_membership(&original));
        assert!(tree.items.same_topology(&original.items));
        assert_eq!(
            tree.items.shared_pages(&original.items) + 1,
            tree.items.page_count()
        );
        let mut names = (0..40_000)
            .filter(|&i| i != 20000)
            .map(|i| format!("branch-{i:05}"))
            .collect::<Vec<_>>();
        names.insert(20000, "branch-20000-new".into());
        assert!(tree.reconcile_children(root, names).unwrap());
        assert!(!tree.same_membership(&original));
        assert!(tree.items.shared_pages(&original.items) >= original.items.page_count() - 4);
        assert!(original.is_live(target));
        assert!(!tree.is_live(target));
        assert!(tree.find_path("D:\\branch-20000-new").is_some());
        assert!(original.find_path("D:\\branch-20000-new").is_none());
    }

    #[test]
    fn shared_names_keep_snapshot_isolated_after_mutation() {
        let mut tree = Tree::from_owned_lines(vec![
            (true, 0, "C:\\".into()),
            (true, 1, "Alpha".into()),
            (true, 2, "Child".into()),
            (true, 1, "Beta".into()),
        ])
        .unwrap();
        let previous = tree.clone();
        assert!(tree.items.shares(&previous.items));
        assert!(tree.row_starts.shares(&previous.row_starts));
        assert!(tree.removed.shares(&previous.removed));
        tree.set_expanded(tree.root.unwrap(), true, false);
        assert!(tree.items.shares(&previous.items));
        assert!(tree.row_starts.shares(&previous.row_starts));
        for (a, b) in tree.items.iter().zip(&previous.items) {
            assert!(Arc::ptr_eq(&a.name, &b.name));
        }
        tree.reconcile_children(tree.root.unwrap(), vec!["ALPHA".into(), "New".into()])
            .unwrap();
        assert!(previous.find_path("C:\\Beta").is_some());
        assert!(tree.find_path("C:\\Beta").is_none());
        assert_eq!(previous.items[1].name.as_ref(), "Alpha");
        assert_eq!(tree.items[1].name.as_ref(), "ALPHA");
        assert!(Arc::ptr_eq(&tree.items[2].name, &previous.items[2].name));
    }

    #[test]
    fn cache_linking_rejects_exact_duplicates_and_keeps_case_distinct_names() {
        let lines = vec![
            (true, 0, "C:\\".into()),
            (true, 1, "Zulu".into()),
            (true, 2, "deep".into()),
            (true, 1, "Alpha".into()),
        ];
        let mut tree = Tree::from_cache_lines(lines.clone()).unwrap();
        assert_eq!(tree.find_path("C:\\Alpha"), Some(3));
        assert_eq!(tree.find_path("C:\\Zulu\\deep"), Some(2));
        assert_eq!(
            tree.to_lines(),
            Tree::from_owned_lines(lines.clone()).unwrap().to_lines()
        );
        let previous = tree.clone();
        tree.set_expanded(1, false, true);
        assert!(tree.same_membership(&previous));
        tree.remove(2);
        assert!(!tree.same_membership(&previous));
        let mut case_distinct = lines.clone();
        case_distinct.push((false, 1, "ALPHA".into()));
        let tree = Tree::from_cache_lines(case_distinct).unwrap();
        assert!(tree.find_path("C:\\Alpha").is_some());
        assert!(tree.find_path("C:\\ALPHA").is_some());
        assert!(tree.find_path("C:\\alpha").is_none());
        let mut duplicate = lines;
        duplicate.push((false, 1, "Alpha".into()));
        assert!(Tree::from_cache_lines(duplicate).is_none());
    }

    #[test]
    fn lines_round_trip_and_siblings_are_sorted() {
        assert_eq!(
            parse_line("1 2Program Files"),
            Some((true, 2, "Program Files".into()))
        );
        assert_eq!(parse_line("012x"), Some((false, 12, "x".into())));
        assert_eq!(parse_line("x 1a"), None);
        assert_eq!(format_line(true, 3, "a b"), "1 3a b\r\n");
        let tree = sample();
        let root = tree.root.unwrap();
        assert_eq!(
            names(&tree, tree.children(root)),
            ["a", "b", "c"],
            "lstrcmpiW order"
        );
        let lines = tree.to_lines();
        assert_eq!(
            lines.iter().map(|l| l.2.as_str()).collect::<Vec<_>>(),
            ["C:\\", "a", "b", "b1", "b2", "c", "c1"]
        );
        let again = Tree::from_lines(&lines).unwrap();
        assert_eq!(again.to_lines(), lines);
    }

    #[test]
    fn rows_put_the_first_child_on_its_parent_row() {
        let tree = sample();
        let id = |name: &str| {
            tree.items
                .iter()
                .position(|i| i.name.as_ref() == name)
                .unwrap()
        };
        // C:\ a        (row 0: root, first child a)
        //     b  b1    (row 1)
        //        b2    (row 2)
        //     c        (row 3, collapsed: c1 is not visible)
        assert_eq!(
            [0, 0, 1, 1, 2, 3].to_vec(),
            ["C:\\", "a", "b", "b1", "b2", "c"]
                .iter()
                .map(|n| tree.items[id(n)].row)
                .collect::<Vec<_>>()
        );
        assert!(!tree.is_visible(id("c1")));
        assert_eq!(tree.last, Some(id("c")));
        assert_eq!(
            tree.row_starts.as_slice(),
            &[id("C:\\"), id("b"), id("b2"), id("c")]
        );
        assert_eq!(tree.next_visible(id("b2")), Some(id("c")));
        assert_eq!(tree.prev_visible(id("c")), Some(id("b2")));
        assert_eq!(tree.prev_visible(id("b")), Some(id("a")));
        assert_eq!(tree.full_path(id("b2")), "C:\\b\\b2");
        assert_eq!(tree.find_path("c:\\B\\b1"), Some(id("b1")));
        assert_eq!(tree.find_path("C:\\"), tree.root);
        assert_eq!(tree.quick_search(id("a"), "C", false, false), Some(id("c")));
        assert_eq!(
            tree.quick_search(id("c"), "c1", false, true),
            Some(id("c1")),
            "collapsed items with +0x34c"
        );
        assert_eq!(path_level("C:\\"), 0);
        assert_eq!(path_level("C:\\Windows"), 1);
        assert_eq!(path_level("C:\\Windows\\System32\\"), 2);
    }

    #[test]
    fn prefix_search_slices_match_original_preorder_and_unicode() {
        let tree = Tree::from_owned_lines(vec![
            (true, 0, "D:\\".into()),
            (false, 1, "alpha".into()),
            (false, 2, "Alpha-child".into()),
            (false, 1, "Beta".into()),
            (false, 1, "\u{212a}elvin".into()),
            (false, 1, "\u{d55c}\u{ae00}".into()),
            (false, 1, "zeta".into()),
        ])
        .unwrap();
        for from in 0..tree.items.len() {
            for prefix in [
                "a",
                "ALPHA",
                "beta",
                "kel",
                "\u{212a}",
                "\u{d55c}",
                "zeta",
                "unmatched",
                "",
            ] {
                for include in [true, false] {
                    let expected = tree.quick_search(from, prefix, include, true);
                    let mut cursor = PrefixSearch::new(&tree, from, prefix, include);
                    let mut actual = None;
                    for _ in 0..tree.items.len() + 2 {
                        match cursor.advance(&tree, 1, std::time::Duration::ZERO) {
                            PrefixResult::Pending => {}
                            PrefixResult::Found(i) => {
                                actual = Some(i);
                                break;
                            }
                            PrefixResult::Missing => break,
                        }
                    }
                    assert_eq!(actual, expected, "{from}: {prefix} {include}");
                }
            }
        }
    }

    #[test]
    #[ignore = "synthetic million-node quick-prefix latency comparison"]
    fn batch45584_prefix_search_bounded_million_node_benchmark() {
        use std::time::{Duration, Instant};
        let mut lines = Vec::with_capacity(1_000_002);
        lines.push((true, 0, "D:\\".to_owned()));
        lines.extend((0..1_000_000).map(|i| (false, 1, format!("folder-{i:07}"))));
        lines.push((false, 1, "zzz-target".to_owned()));
        let tree = Tree::from_owned_lines(lines).unwrap();
        let root = tree.root.unwrap();
        for query in ["zzz-target", "missing"] {
            let start = Instant::now();
            let expected = tree.quick_search(root, query, true, true);
            let old = start.elapsed();
            let mut cursor = PrefixSearch::new(&tree, root, query, true);
            let start = Instant::now();
            let mut slices = 0;
            let mut max = Duration::ZERO;
            let actual = loop {
                let began = Instant::now();
                let result = cursor.advance(&tree, 4096, Duration::from_millis(3));
                max = max.max(began.elapsed());
                slices += 1;
                match result {
                    PrefixResult::Pending => {}
                    PrefixResult::Found(i) => break Some(i),
                    PrefixResult::Missing => break None,
                }
            };
            assert_eq!(actual, expected);
            assert!(slices > 200);
            assert!(slices < 20000);
            eprintln!(
                "PREFIX_BENCH nodes={} query={} old_ms={:.3} sliced_total_ms={:.3} slices={} max_slice_ms={:.3}",
                tree.items.len(),
                query,
                old.as_secs_f64() * 1000.,
                start.elapsed().as_secs_f64() * 1000.,
                slices,
                max.as_secs_f64() * 1000.
            );
        }
    }

    #[test]
    fn scanning_builds_the_tree_and_the_file_round_trips() {
        let root = std::env::temp_dir().join(format!(
            "ndr-tree-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for dir in ["a/a1/a2/a3", "b", "B2"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("a/file.txt"), b"x").unwrap();
        let mut seen = 0;
        let lines = scan(
            &root,
            &ScanOptions::default(),
            &AtomicBool::new(false),
            &mut |_| seen += 1,
        );
        assert_eq!(seen, 6, "every folder entered");
        let level = path_level(&root.to_string_lossy());
        let base = level + 1;
        let find = |name: &str| {
            lines
                .iter()
                .find(|l| l.2 == name)
                .map(|l| (l.0, l.1))
                .unwrap()
        };
        assert_eq!(
            [find("a"), find("a1"), find("a2"), find("a3")],
            [
                (true, base),
                (true, base + 1),
                (false, base + 2),
                (false, base + 3)
            ],
            "expanded only within two levels of the scan"
        );
        let tree = Tree::from_lines(&lines).unwrap();
        let file = root.join("tree.xcd");
        save_file(&tree, &file).unwrap();
        let loaded = load_file(&file).unwrap();
        assert_eq!(loaded.to_lines(), tree.to_lines());
        let limited = scan(
            &root,
            &ScanOptions {
                max_level: Some(base + 1),
                ..Default::default()
            },
            &AtomicBool::new(false),
            &mut |_| {},
        );
        assert!(limited.iter().all(|l| l.1 <= base + 1), "{limited:?}");
        fs::remove_dir_all(root).unwrap();
    }
}
