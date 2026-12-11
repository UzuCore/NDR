//! Conservative admission for native file operations while an ordinary archive is being
//! created or extracted. This is a scheduling guard for NDR jobs, not a replacement
//! for the engines' fresh no-follow checks, staged writes or conflict handling.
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
    // An existing-folder merge may replace a whole subtree. Keep its
    // peer read sources narrowly limited to regular, single-link files.
    merge: bool,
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
        scope.runtime_folders(resources)?;
        Some(scope)
    }
    fn runtime_folders(&mut self, resources: &Path) -> Option<()> {
        self.add(&std::env::temp_dir())?;
        self.add(archive::seven_zip_path().ok()?.parent()?)?;
        self.add(std::env::current_exe().ok()?.parent()?)?;
        self.add(resources)
    }
    /// Ordinary ZIP/7z extraction. Fresh destinations stage under base.
    /// A merge (including Auto, which can choose either layout) also
    /// stages and journals beside base, so reserve its entire parent.
    /// Keep split inputs, links, virtual paths and uncertain metadata
    /// exclusive. Never create a destination or read archive contents here.
    pub(super) fn for_extract(
        archives: &[PathBuf],
        base: &Path,
        resources: &Path,
        may_merge: bool,
    ) -> Option<Self> {
        let mut scope = Self::default();
        scope.sources(archives)?;
        scope.add(base)?;
        if may_merge {
            // Match archive::stage_parent for existing absolute directories.
            // A drive root has no parent and stages inside itself.
            scope.add(
                base.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(base),
            )?;
            scope.merge = true;
        }
        for path in archives {
            let ext = path.extension()?.to_str()?.to_ascii_lowercase();
            if !matches!(ext.as_str(), "zip" | "7z") {
                return None;
            }
            let mut first_part = path.as_os_str().to_os_string();
            first_part.push(".001");
            if !absent(Path::new(&first_part))
                || ext == "zip" && !absent(&path.with_extension("z01"))
            {
                return None;
            }
            let identity = single_link_file(path)?;
            let parent = scope
                .folders
                .iter()
                .find(|f| Some(f.path.as_path()) == path.parent())?;
            if identity.0 != parent.ancestors[0].0 {
                return None;
            }
        }
        scope.runtime_folders(resources)?;
        Some(scope)
    }
    fn disjoint(&self, requested: &Self) -> bool {
        requested.folders.iter().all(|folder| {
            self.folders
                .iter()
                .all(|reserved| !reserved.overlaps(folder))
        })
    }
    /// Capture on the native worker before it writes any targets.
    /// Copy-first admission is limited to fresh ordinary-file transfers.
    pub(super) fn for_native_copy(operation: &Operation, use_descriptions: bool) -> Option<Self> {
        let Operation::Copy {
            sources,
            destination,
            move_files: false,
        } = operation
        else {
            return None;
        };
        let guard = Self {
            merge: true,
            ..Self::default()
        };
        guard.transfer_scope(sources, destination, false, use_descriptions)
    }
    pub(super) fn shares_with(&self, peer: &Self) -> bool {
        self.disjoint(peer)
            && self.folders.iter().all(DirectoryScope::still_current)
            && peer.folders.iter().all(DirectoryScope::still_current)
    }
    /// Admit only one independent peer. Copy to new names preserves the
    /// existing directory-copy contract. Move/delete are deliberately
    /// narrower: regular single-link files only, no existing sidecar
    /// metadata changes, no shell recycling or cross-volume move.
    pub(super) fn allows_operation(&self, operation: &Operation, use_descriptions: bool) -> bool {
        match operation {
            Operation::Copy {
                sources,
                destination,
                move_files,
            } => self.allows_transfer(sources, destination, *move_files, use_descriptions),
            Operation::Delete {
                sources,
                recycle: false,
            }
            | Operation::DeleteSkipping { sources, .. } => {
                self.allows_delete(sources, use_descriptions)
            }
            _ => false,
        }
    }
    #[cfg(test)]
    pub(super) fn allows_copy(&self, operation: &Operation, use_descriptions: bool) -> bool {
        matches!(
            operation,
            Operation::Copy {
                move_files: false,
                ..
            }
        ) && self.allows_operation(operation, use_descriptions)
    }
    pub(super) fn allows_delete(&self, sources: &[PathBuf], use_descriptions: bool) -> bool {
        let mut requested = Self::default();
        requested.sources(sources).is_some()
            && self.disjoint(&requested)
            && requested.mutation_files(sources, None, use_descriptions)
            && self.folders.iter().all(DirectoryScope::still_current)
            && requested.folders.iter().all(DirectoryScope::still_current)
    }
    fn mutation_files(
        &self,
        sources: &[PathBuf],
        destination_volume: Option<u32>,
        use_descriptions: bool,
    ) -> bool {
        // A destructive job must not mutate metadata through an alias of
        // an archive input. The metadata-only handle supplies the actual
        // link count and file identity, not advisory directory attributes.
        if use_descriptions
            && self.folders.iter().any(|folder| {
                ["descript.dat", "descript.ion"]
                    .into_iter()
                    .any(|name| !absent(&folder.path.join(name)))
            })
        {
            return false;
        }
        let mut seen = std::collections::HashSet::with_capacity(sources.len());
        sources.iter().all(|path| {
            let Some(folder) = self
                .folders
                .iter()
                .find(|folder| Some(folder.path.as_path()) == path.parent())
            else {
                return false;
            };
            let Some(identity) = single_link_file(path) else {
                return false;
            };
            identity.0 == folder.ancestors[0].0
                && destination_volume.is_none_or(|volume| volume == identity.0)
                && seen.insert(identity)
        })
    }
    fn allows_transfer(
        &self,
        sources: &[PathBuf],
        destination: &Path,
        moving: bool,
        use_descriptions: bool,
    ) -> bool {
        self.transfer_scope(sources, destination, moving, use_descriptions)
            .is_some()
    }
    fn transfer_scope(
        &self,
        sources: &[PathBuf],
        destination: &Path,
        moving: bool,
        use_descriptions: bool,
    ) -> Option<Self> {
        if !ordinary_local(destination) || sources.is_empty() || sources.len() > MAX_SELECTION {
            return None;
        }
        let mut requested = Self::default();
        requested.add(destination)?;
        // Reject overlapping folders before probing individual files.
        if !self.disjoint(&requested) {
            return None;
        }
        if use_descriptions
            && (!absent(&destination.join("descript.dat"))
                || moving && !absent(&destination.join("descript.ion")))
        {
            return None;
        }
        requested.sources(sources)?;
        if !self.disjoint(&requested) {
            return None;
        }
        if self.merge && !moving && !requested.mutation_files(sources, None, use_descriptions) {
            return None;
        }
        if moving
            && !requested.mutation_files(
                sources,
                Some(requested.folders[0].ancestors[0].0),
                use_descriptions,
            )
        {
            return None;
        }
        let mut names: Vec<&str> = Vec::with_capacity(sources.len());
        for source in sources {
            let name = source.file_name()?.to_str()?;
            if names
                .iter()
                .any(|previous| ndr::names::equals_ignore_case(previous, name))
                || !absent(&destination.join(name))
            {
                return None;
            }
            names.push(name);
        }
        // Engines still recheck paths at use time; no path validation
        // result becomes an I/O cache.
        self.shares_with(&requested).then_some(requested)
    }
}
fn single_link_file(path: &Path) -> Option<DirectoryId> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, GetFileInformationByHandle,
    };
    if !ndr::listing_cache::supported_local_path(path) {
        return None;
    }
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the file handle and output structure are valid for this call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
        || info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0
        || info.nNumberOfLinks != 1
    {
        return None;
    }
    let id = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    (id != 0).then_some((info.dwVolumeSerialNumber, id))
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
