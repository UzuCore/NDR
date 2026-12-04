//! Copy-on-write proof shards. A worker snapshot copies 128 Arc handles,
//! not every absolute path and hash bucket in a large drive's proof table.
use super::Stamp;
use hashbrown::{HashMap, hash_map::RawEntryMut};
use std::{collections::hash_map::RandomState, hash::BuildHasher, path::Path, sync::Arc};
const SHARDS: usize = 128;
// A retained path is immutable. Sharing it across the revalidation work
// list and copy-on-write shards avoids allocating long absolute names twice.
type Shard = HashMap<Arc<Path>, Stamp, RandomState>;
#[derive(Clone, Debug)]
pub struct Proofs {
    shards: [Option<Arc<Shard>>; SHARDS],
    hash: RandomState,
    len: usize,
    // Changed only when a key is inserted or removed. Replacing a stamp
    // in an occupied slot preserves the immutable key allocation.
    keys: Arc<()>,
}
#[derive(Clone, Copy)]
pub(super) struct Locator {
    hash: u64,
    address: usize,
}
impl Default for Proofs {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| None),
            hash: RandomState::new(),
            len: 0,
            keys: Arc::new(()),
        }
    }
}
impl Proofs {
    // Keep shard bits separate from the low table index and high
    // fingerprint bits. One salted hash serves both lookups.
    fn shard_index(hash: u64) -> usize {
        (hash >> 32) as usize & (SHARDS - 1)
    }
    #[cfg(test)]
    pub(super) fn capacity(&self) -> usize {
        self.shards
            .iter()
            .flatten()
            .map(|shard| shard.capacity())
            .sum()
    }
    #[cfg(test)]
    fn index(&self, path: &Path) -> usize {
        Self::shard_index(self.hash.hash_one(path))
    }
    pub(super) fn entry(&self, path: &Path) -> Option<(&Arc<Path>, &Stamp)> {
        if self.len == 0 {
            return None;
        }
        let hash = self.hash.hash_one(path);
        self.shards[Self::shard_index(hash)]
            .as_deref()?
            .raw_entry()
            .from_hash(hash, |key| key.as_ref() == path)
    }
    pub(super) fn key_version(&self) -> std::sync::Weak<()> {
        Arc::downgrade(&self.keys)
    }
    pub(super) fn matches_keys(&self, version: &std::sync::Weak<()>) -> bool {
        version.as_ptr() == Arc::as_ptr(&self.keys)
    }
    pub(super) fn locate(&self, path: &Path) -> Option<(Locator, &Stamp)> {
        if self.len == 0 {
            return None;
        }
        let hash = self.hash.hash_one(path);
        let (key, stamp) = self.shards[Self::shard_index(hash)]
            .as_deref()?
            .raw_entry()
            .from_hash(hash, |key| key.as_ref() == path)?;
        Some((
            Locator {
                hash,
                address: Arc::as_ptr(key) as *const () as usize,
            },
            stamp,
        ))
    }
    // Callers must first match the key version. The address is compared,
    // never dereferenced. Hash collisions still require exact key identity.
    pub(super) fn located(&self, location: Locator) -> Option<&Stamp> {
        self.shards[Self::shard_index(location.hash)]
            .as_deref()?
            .raw_entry()
            .from_hash(location.hash, |key| {
                Arc::as_ptr(key) as *const () as usize == location.address
            })
            .map(|(_, stamp)| stamp)
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn get(&self, path: &Path) -> Option<&Stamp> {
        self.entry(path).map(|(_, stamp)| stamp)
    }
    /// Sharing is only a storage optimization; exact tree spelling must
    /// not be replaced by an equivalent cached path representation.
    pub(super) fn audit_key(&self, path: &Path) -> (Arc<Path>, bool) {
        if let Some((key, _)) = self.entry(path) {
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
        self.insert_with_capacity(path, stamp, 0);
    }
    // The decoder knows an upper bound on its final population. Start
    // each salted shard lazily at a conservative capacity, rather than
    // repeatedly rehashing long paths while the table grows. Leave
    // ordinary mutations and small snapshots on the previous path.
    pub(super) fn load_capacity(count: usize) -> usize {
        if count < 8192 {
            return 0;
        }
        let average = count / SHARDS;
        // Stay below the expected population to avoid reserving the
        // next power-of-two table for a lightly populated shard.
        average.saturating_sub(average / 8).min(896)
    }
    pub(super) fn insert_with_capacity(
        &mut self,
        path: impl Into<Arc<Path>>,
        stamp: Stamp,
        initial: usize,
    ) {
        let path = path.into();
        let hash = self.hash.hash_one(path.as_ref());
        let i = Self::shard_index(hash);
        let shard = self.shards[i].get_or_insert_with(|| {
            Arc::new(HashMap::with_capacity_and_hasher(
                initial,
                self.hash.clone(),
            ))
        });
        match Arc::make_mut(shard)
            .raw_entry_mut()
            .from_hash(hash, |key| key == &path)
        {
            RawEntryMut::Occupied(mut entry) => {
                *entry.get_mut() = stamp;
            }
            RawEntryMut::Vacant(entry) => {
                entry.insert_hashed_nocheck(hash, path, stamp);
                self.len += 1;
                Arc::make_mut(&mut self.keys);
            }
        }
    }
    pub(super) fn remove_entry(&mut self, path: &Path) -> Option<(Arc<Path>, Stamp)> {
        let hash = self.hash.hash_one(path);
        let i = Self::shard_index(hash);
        let shard = self.shards[i].as_mut()?;
        // A missing path must never trigger a COW of a whole shard.
        shard
            .raw_entry()
            .from_hash(hash, |key| key.as_ref() == path)?;
        let RawEntryMut::Occupied(entry) = Arc::make_mut(shard)
            .raw_entry_mut()
            .from_hash(hash, |key| key.as_ref() == path)
        else {
            return None;
        };
        let old = entry.remove_entry();
        self.len -= 1;
        Arc::make_mut(&mut self.keys);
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
        hashbrown::hash_map::IntoIter<Arc<Path>, Stamp>,
        fn(Arc<Shard>) -> hashbrown::hash_map::IntoIter<Arc<Path>, Stamp>,
    >;
    fn into_iter(self) -> Self::IntoIter {
        fn owned(s: Arc<Shard>) -> hashbrown::hash_map::IntoIter<Arc<Path>, Stamp> {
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
    fn prehashed_shards_match_standard_path_map_across_growth_and_cow() {
        let mut actual = Proofs::default();
        let mut reference = std::collections::HashMap::new();
        for i in 0..16384 {
            let path = PathBuf::from(format!(r"C:\folder-{}\deep\name-{i}", i % 71));
            actual.insert(path.clone(), sample(i));
            reference.insert(path, sample(i));
        }
        let before = actual.clone();
        for (path, stamp) in &reference {
            assert_eq!(actual.get(path), Some(stamp));
            let alternate = path
                .parent()
                .unwrap()
                .join(".")
                .join(path.file_name().unwrap());
            assert_eq!(actual.get(&alternate), reference.get(&alternate));
        }
        for (n, (path, stamp)) in reference.iter().enumerate() {
            if n % 3 == 0 {
                assert_eq!(actual.remove_entry(path).unwrap().1, *stamp);
                assert!(actual.get(path).is_none());
            } else {
                actual.insert(path.clone(), sample(n as u64));
                assert_eq!(actual.get(path), Some(&sample(n as u64)));
            }
            assert_eq!(before.get(path), Some(stamp));
        }
        assert_eq!(actual.len(), actual.iter().count());
        assert_eq!(before.into_iter().count(), reference.len());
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
