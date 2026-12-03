//! Copy-on-write proof shards. A worker snapshot copies 128 Arc handles,
//! not every absolute path and hash bucket in a large drive's proof table.
use super::Stamp;
use std::{
    collections::{HashMap, hash_map::RandomState},
    hash::BuildHasher,
    path::Path,
    sync::Arc,
};
const SHARDS: usize = 128;
// A retained path is immutable. Sharing it across the revalidation work
// list and copy-on-write shards avoids allocating long absolute names twice.
type Shard = HashMap<Arc<Path>, Stamp>;
#[derive(Clone, Debug)]
pub struct Proofs {
    shards: [Option<Arc<Shard>>; SHARDS],
    hash: RandomState,
    len: usize,
}
impl Default for Proofs {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| None),
            hash: RandomState::new(),
            len: 0,
        }
    }
}
impl Proofs {
    fn index(&self, path: &Path) -> usize {
        self.hash.hash_one(path) as usize & (SHARDS - 1)
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn get(&self, path: &Path) -> Option<&Stamp> {
        if self.len == 0 {
            return None;
        }
        self.shards[self.index(path)].as_deref()?.get(path)
    }
    /// Sharing is only a storage optimization; exact tree spelling must
    /// not be replaced by an equivalent cached path representation.
    pub(super) fn audit_key(&self, path: &Path) -> (Arc<Path>, bool) {
        if self.len != 0
            && let Some((key, _)) = self.shards[self.index(path)]
                .as_deref()
                .and_then(|shard| shard.get_key_value(path))
        {
            if key.as_os_str() == path.as_os_str() {
                return (key.clone(), true);
            }
            return (Arc::from(path), true);
        }
        (Arc::from(path), false)
    }
    pub fn contains_key(&self, path: &Path) -> bool {
        self.get(path).is_some()
    }
    pub fn keys(&self) -> impl Iterator<Item = &Path> {
        self.iter().map(|(p, _)| p)
    }
    pub fn iter(&self) -> impl Iterator<Item = (&Path, &Stamp)> {
        self.shards
            .iter()
            .flatten()
            .flat_map(|s| s.iter().map(|(p, stamp)| (p.as_ref(), stamp)))
    }
    pub(super) fn insert(&mut self, path: impl Into<Arc<Path>>, stamp: Stamp) {
        let path = path.into();
        let i = self.index(&path);
        let shard = self.shards[i].get_or_insert_with(|| Arc::new(HashMap::new()));
        if Arc::make_mut(shard).insert(path, stamp).is_none() {
            self.len += 1;
        }
    }
    pub(super) fn remove_entry(&mut self, path: &Path) -> Option<(Arc<Path>, Stamp)> {
        let i = self.index(path);
        let shard = self.shards[i].as_mut()?;
        // A missing path must never trigger a COW of a whole shard.
        if !shard.contains_key(path) {
            return None;
        }
        let old = Arc::make_mut(shard).remove_entry(path)?;
        self.len -= 1;
        if shard.is_empty() {
            self.shards[i] = None;
        }
        Some(old)
    }
}
impl IntoIterator for Proofs {
    type Item = (Arc<Path>, Stamp);
    type IntoIter = std::iter::FlatMap<
        std::iter::Flatten<std::array::IntoIter<Option<Arc<Shard>>, SHARDS>>,
        std::collections::hash_map::IntoIter<Arc<Path>, Stamp>,
        fn(Arc<Shard>) -> std::collections::hash_map::IntoIter<Arc<Path>, Stamp>,
    >;
    fn into_iter(self) -> Self::IntoIter {
        fn owned(s: Arc<Shard>) -> std::collections::hash_map::IntoIter<Arc<Path>, Stamp> {
            Arc::unwrap_or_clone(s).into_iter()
        }
        self.shards.into_iter().flatten().flat_map(owned)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder_snapshot::{MetadataStamp, shared_children};
    use std::path::PathBuf;
    fn sample(id: u64) -> Stamp {
        Stamp {
            parent: MetadataStamp {
                identity: (1, id, 2),
                modified: 3,
                attributes: 16,
            },
            children: shared_children::owned(Vec::new()),
        }
    }
    #[test]
    fn audit_paths_share_immutable_keys_without_changing_spelling() {
        let mut proofs = Proofs::default();
        let path = PathBuf::from(r"C:\fixture\long\directory");
        proofs.insert(path.clone(), sample(1));
        let (first, known) = proofs.audit_key(&path);
        assert!(known);
        let (second, known) = proofs.audit_key(&path);
        assert!(known && Arc::ptr_eq(&first, &second));
        let other = proofs.clone();
        let retired = proofs.remove_entry(&path).unwrap().0;
        assert!(Arc::ptr_eq(&retired, &first));
        let (missing, known) = proofs.audit_key(&path);
        assert!(!known && !Arc::ptr_eq(&missing, &first));
        assert_eq!(missing.as_ref(), path.as_path());
        assert!(Arc::ptr_eq(&other.audit_key(&path).0, &first));
        // Even equivalent component spellings must not rewrite the
        // precise pathname collected from the current tree.
        let alternate = PathBuf::from(r"C:\fixture\long\.\directory");
        let (key, _) = other.audit_key(&alternate);
        assert_eq!(key.as_os_str(), alternate.as_os_str());
        assert!(!Arc::ptr_eq(&key, &first));
    }

    #[test]
    fn clones_share_shards_and_changes_copy_only_the_target_shard() {
        let mut a = Proofs::default();
        for i in 0..4096 {
            a.insert(PathBuf::from(format!("C:\\fixture\\{i}")), sample(i));
        }
        let b = a.clone();
        let path = PathBuf::from(r"C:\fixture\256");
        let changed = a.index(&path);
        for (x, y) in a.shards.iter().zip(&b.shards) {
            assert!(Arc::ptr_eq(x.as_ref().unwrap(), y.as_ref().unwrap()));
        }
        assert!(a.remove_entry(Path::new(r"C:\fixture\missing")).is_none());
        assert!(
            a.shards
                .iter()
                .zip(&b.shards)
                .all(|(x, y)| Arc::ptr_eq(x.as_ref().unwrap(), y.as_ref().unwrap()))
        );
        let old = a.remove_entry(&path).unwrap();
        a.insert(path.clone(), sample(9000));
        assert_eq!(old.1.parent.identity.1, 256);
        assert_eq!(b.get(&path).unwrap().parent.identity.1, 256);
        assert_eq!(a.get(&path).unwrap().parent.identity.1, 9000);
        for (i, (x, y)) in a.shards.iter().zip(&b.shards).enumerate() {
            assert_eq!(
                Arc::ptr_eq(x.as_ref().unwrap(), y.as_ref().unwrap()),
                i != changed
            );
        }
        assert_eq!(a.len(), 4096);
        assert_eq!(b.into_iter().count(), 4096);
        assert_eq!(a.iter().count(), 4096);
    }
}
