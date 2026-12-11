//! Conservative admission for a copy while an ordinary archive is being
//! created. This is a scheduling guard for NDR jobs, not a replacement for
//! the engines' fresh no-follow checks, staged writes or conflict handling.
use super::*;
use ndr::archive;
use std::path::{Component, Prefix};

// Admission is done once on an explicit user action, never during paint.
// Large/ambiguous selections retain the original exclusive scheduling.
const MAX_SELECTION: usize = 128;
const MAX_FOLDERS: usize = 16;
const MAX_ANCESTORS: usize = 64;
type DirectoryId = (u32, u64);

#[derive(Debug)]
struct DirectoryScope {
    path: PathBuf,
    // Actual no-follow directory identities, leaf to volume root. This
    // also recognizes short names, case aliases and different drive
    // letters for the same ordinary volume. No string-prefix heuristic.
    ancestors: Vec<DirectoryId>,
}
fn ordinary_local(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return false;
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        || components.next() != Some(Component::RootDir)
    {
        return false;
    }
    components.all(|component| match component {
        Component::Normal(name) => name
            .to_str()
            .is_some_and(|s| !s.contains([':', '\0']) && !s.ends_with(['.', ' '])),
        _ => false,
    })
}
impl DirectoryScope {
    fn capture(path: &Path) -> Option<Self> {
        if !ordinary_local(path) || !native::direct_disk_hint(path) {
            return None;
        }
        let mut ancestors = Vec::new();
        for folder in path.ancestors().take_while(|p| p.is_absolute()) {
            if ancestors.len() == MAX_ANCESTORS {
                return None;
            }
            let (volume, id, _) = native::folder_size_identity(folder)?;
            if id == 0 || ancestors.first().is_some_and(|&(first, _)| first != volume) {
                return None;
            }
            ancestors.push((volume, id));
        }
        if ancestors.is_empty() {
            return None;
        }
        Some(Self {
            path: path.to_owned(),
            ancestors,
        })
    }
    fn overlaps(&self, other: &Self) -> bool {
        self.ancestors.contains(&other.ancestors[0]) || other.ancestors.contains(&self.ancestors[0])
    }
    fn still_current(&self) -> bool {
        Self::capture(&self.path).is_some_and(|now| now.ancestors == self.ancestors)
    }
}

#[derive(Debug, Default)]
pub(super) struct ArchiveCopyScope {
    folders: Vec<DirectoryScope>,
}
impl ArchiveCopyScope {
    fn add(&mut self, folder: &Path) -> Option<()> {
        if self.folders.iter().any(|scope| scope.path == folder) {
            return Some(());
        }
        if self.folders.len() >= MAX_FOLDERS {
            return None;
        }
        self.folders.push(DirectoryScope::capture(folder)?);
        Some(())
    }
    fn sources(&mut self, sources: &[PathBuf]) -> Option<()> {
        if sources.is_empty() || sources.len() > MAX_SELECTION {
            return None;
        }
        for source in sources {
            if !ordinary_local(source) {
                return None;
            }
            self.add(source.parent()?)?;
            let meta = std::fs::symlink_metadata(source).ok()?;
            if fsops::is_reparse(&meta) || !(meta.is_file() || meta.is_dir()) {
                return None;
            }
        }
        Some(())
    }
    /// New, ordinary, unsplit archive only. Callers explicitly exclude
    /// existing families, append/move/rebuild and virtual/network paths.
    /// Reserve whole parents: stages and volume-family siblings have
    /// dynamic names. Also protect the bundled engine and temp directory.
    pub(super) fn for_create(sources: &[PathBuf], output: &Path, resources: &Path) -> Option<Self> {
        if !ordinary_local(output) || !native::direct_disk_hint(output) || !absent(output) {
            return None;
        }
        let mut scope = Self::default();
        scope.sources(sources)?;
        scope.add(output.parent()?)?;
        scope.add(&std::env::temp_dir())?;
        scope.add(archive::seven_zip_path().ok()?.parent()?)?;
        scope.add(std::env::current_exe().ok()?.parent()?)?;
        scope.add(resources)?;
        Some(scope)
    }
    /// Admit a single independent native copy to fresh names. In
    /// particular, do not admit moving/deleting, existing target trees,
    /// or changes to pre-existing description metadata (hardlink aliases).
    /// No existing operation option or conflict policy is altered.
    pub(super) fn allows_copy(&self, operation: &Operation, use_descriptions: bool) -> bool {
        let Operation::Copy {
            sources,
            destination,
            move_files: false,
        } = operation
        else {
            return false;
        };
        if !ordinary_local(destination) || sources.is_empty() || sources.len() > MAX_SELECTION {
            return false;
        }
        let mut requested = Self::default();
        if requested.add(destination).is_none() {
            return false;
        }
        // Reject overlapping folders before probing individual files.
        if requested.folders.iter().any(|folder| {
            self.folders
                .iter()
                .any(|reserved| reserved.overlaps(folder))
        }) {
            return false;
        }
        if use_descriptions && !absent(&destination.join("descript.dat")) {
            return false;
        }
        if requested.sources(sources).is_none() {
            return false;
        }
        if requested.folders.iter().any(|folder| {
            self.folders
                .iter()
                .any(|reserved| reserved.overlaps(folder))
        }) {
            return false;
        }
        let mut names: Vec<&str> = Vec::with_capacity(sources.len());
        for source in sources {
            let Some(name) = source.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            if names
                .iter()
                .any(|previous| ndr::names::equals_ignore_case(previous, name))
                || !absent(&destination.join(name))
            {
                return false;
            }
            names.push(name);
        }
        // Fail closed if an outside process replaced or moved any folder
        // after the archive was admitted. The engines still recheck paths
        // at use time; no path validation result becomes an I/O cache.
        self.folders.iter().all(DirectoryScope::still_current)
            && requested.folders.iter().all(DirectoryScope::still_current)
    }
}
fn absent(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archive_copy_scope_detects_actual_ancestry_and_rejects_ambiguous_shapes() {
        let directory = |ids: Vec<DirectoryId>| DirectoryScope {
            path: PathBuf::new(),
            ancestors: ids,
        };
        let a = directory(vec![(1, 10), (1, 5)]);
        assert!(a.overlaps(&directory(vec![(1, 10), (1, 5)])));
        assert!(a.overlaps(&directory(vec![(1, 11), (1, 10), (1, 5)])));
        assert!(a.overlaps(&directory(vec![(1, 5)])));
        assert!(!a.overlaps(&directory(vec![(1, 12), (1, 5)])));
        assert!(!a.overlaps(&directory(vec![(2, 10), (2, 5)])));
        assert!(ordinary_local(Path::new(r"C:\normal\folder")));
        for bad in [
            r"C:relative",
            r"C:\normal\..\other",
            r"C:\normal\data:stream",
            r"C:\normal\folder.",
            r"\\server\share\folder",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1",
        ] {
            assert!(!ordinary_local(Path::new(bad)), "{bad}");
        }
    }
}
