//! Protected-item pre-delete scan (no-follow attribute walk).
use super::*;

/// Result of the pre-delete protected-item scan. `complete` distinguishes a
/// completed traversal with an intentionally unknown total (for example an
/// overlapping selection) from a scan that missed a subtree because of an I/O
/// error, a depth limit, or a path-key collision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtectedDeleteScan {
    pub items: Vec<(PathBuf, u32)>,
    pub total_items: Option<u64>,
    pub complete: bool,
}

/// The same no-follow traversal can supply an advisory progress count for
/// one completely enumerated root. Never use this count to authorize deletion.
/// Callers that gate permanent deletion must also require `complete`.
pub fn inspect_protected_delete_scan(
    paths: &[PathBuf],
    cancel: &AtomicBool,
) -> Option<ProtectedDeleteScan> {
    inspect_protected_delete_scan_using(paths, cancel, true)
}

/// Compatibility wrapper for callers that only use the items and advisory count.
pub fn inspect_protected_delete_items(
    paths: &[PathBuf],
    cancel: &AtomicBool,
) -> Option<(Vec<(PathBuf, u32)>, Option<u64>)> {
    inspect_protected_delete_scan(paths, cancel).map(|scan| (scan.items, scan.total_items))
}
#[cfg(all(windows, test))]
thread_local! {
    pub(crate) static PROTECTED_SCAN_SHARDS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
}
#[cfg(test)]
pub(crate) fn inspect_protected_delete_items_using(
    paths: &[PathBuf],
    cancel: &AtomicBool,
    parallel: bool,
) -> Option<(Vec<(PathBuf, u32)>, Option<u64>)> {
    inspect_protected_delete_scan_using(paths, cancel, parallel)
        .map(|scan| (scan.items, scan.total_items))
}
fn inspect_protected_delete_scan_using(
    paths: &[PathBuf],
    cancel: &AtomicBool,
    parallel: bool,
) -> Option<ProtectedDeleteScan> {
    #[cfg(windows)]
    use std::os::windows::fs::MetadataExt;
    const PROTECTED: u32 = 0x1 | 0x2 | 0x4;
    #[cfg(all(windows, test))]
    PROTECTED_SCAN_SHARDS.with(|n| n.set(0));
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    // A normal multi-selection contains distinct siblings. Their traversals
    // are disjoint, so the same scan can also supply the progress denominator.
    // Arbitrary overlapping selections still use an unknown total.
    let disjoint = paths.len() == 1
        || paths
            .first()
            .and_then(|p| p.parent())
            .is_some_and(|parent| {
                let parent = operation_path_key(parent);
                let mut roots = std::collections::HashSet::with_capacity(paths.len());
                paths.iter().all(|p| {
                    !cancel.load(Ordering::Relaxed)
                        && p.parent().is_some_and(|p| operation_path_key(p) == parent)
                        && roots.insert(operation_path_key(p))
                })
            });
    fn walk(
        path: &Path,
        listed: Option<fs::Metadata>,
        result: &mut Vec<(PathBuf, u32)>,
        visited: &mut std::collections::HashSet<String>,
        depth: usize,
        cancel: &AtomicBool,
        wsl: bool,
        count: &mut Option<u64>,
        complete: &mut bool,
    ) {
        if depth > 256 {
            *count = None;
            *complete = false;
            return;
        }
        if cancel.load(Ordering::Relaxed) {
            *count = None;
            return;
        }
        let Ok(full) = delete_absolute(path) else {
            *count = None;
            *complete = false;
            return;
        };
        // Windows DirEntry metadata comes from directory enumeration. Ordinary
        // leaves do not require an additional SMB/9P attribute round trip.
        let m = match listed.filter(|m| !m.is_dir()) {
            Some(m) => m,
            None => match fs::symlink_metadata(&full) {
                Ok(m) => m,
                Err(_) => {
                    *count = None;
                    *complete = false;
                    return;
                }
            },
        };
        #[cfg(windows)]
        let attributes = m.file_attributes();
        #[cfg(not(windows))]
        let attributes = 0u32;
        let important = attributes & PROTECTED;
        // Keep the observed spelling: a case-sensitive NTFS directory can
        // contain distinct siblings such as `Foo` and `foo`. Collapsing them
        // with to_lowercase() would reject a complete scan as a key collision.
        if (m.is_dir() || important != 0) && !visited.insert(full.to_string_lossy().into_owned()) {
            *count = None;
            *complete = false;
            return;
        }
        *count = count.and_then(|n| n.checked_add(1));
        if important != 0 {
            result.push((full.clone(), important));
        }
        if !m.is_dir() || is_reparse(&m) {
            return;
        }
        match fs::read_dir(&full) {
            Ok(children) => {
                for child in children {
                    if cancel.load(Ordering::Relaxed) {
                        *count = None;
                        return;
                    }
                    let Ok(child) = child else {
                        *count = None;
                        *complete = false;
                        continue;
                    };
                    // On non-WSL retain the existing fresh-attribute behavior.
                    let listed = if wsl { child.metadata().ok() } else { None };
                    walk(
                        &child.path(),
                        listed,
                        result,
                        visited,
                        depth + 1,
                        cancel,
                        wsl,
                        count,
                        complete,
                    );
                }
            }
            Err(_) => {
                *count = None;
                *complete = false;
            }
        }
    }
    struct Scan {
        items: Vec<(PathBuf, u32)>,
        visited: std::collections::HashSet<String>,
        count: Option<u64>,
        complete: bool,
    }
    fn scan(paths: &[PathBuf], cancel: &AtomicBool, disjoint: bool) -> Option<Scan> {
        let mut result = Scan {
            items: Vec::new(),
            visited: Default::default(),
            count: disjoint.then_some(0),
            complete: true,
        };
        for path in paths {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            walk(
                path,
                None,
                &mut result.items,
                &mut result.visited,
                0,
                cancel,
                is_wsl_unc(path),
                &mut result.count,
                &mut result.complete,
            );
        }
        (!cancel.load(Ordering::Relaxed)).then_some(result)
    }
    // Workers only inspect independent selected siblings on confirmed
    // fast local media. Each root keeps the original fresh metadata and
    // depth-first walk, including reparse and protection checks. Preserve
    // selection order by merging contiguous shards in their original order.
    // An ambiguous alias, duplicate visited key or worker failure falls
    // back to the original single walk. Nothing here mutates the files.
    #[cfg(windows)]
    {
        static ACTIVE: AtomicBool = AtomicBool::new(false);
        struct Lease;
        impl Drop for Lease {
            fn drop(&mut self) {
                ACTIVE.store(false, Ordering::Release);
            }
        }
        let parent = paths.first().and_then(|p| p.parent());
        if parallel
            && disjoint
            && paths.len() >= 64
            && !cancel.load(Ordering::Relaxed)
            && let Some(parent) = parent.filter(|p| p.is_absolute())
            && paths
                .iter()
                .all(|p| p.is_absolute() && p.parent() == Some(parent))
            && crate::native::direct_disk_hint(parent)
            && crate::native::folder_size_media(parent) == crate::native::FolderSizeMedia::Fast
            && ACTIVE
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            let _lease = Lease;
            let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
            if workers >= 2 {
                let result = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers);
                    let mut complete = true;
                    for group in paths.chunks(paths.len().div_ceil(workers)) {
                        match std::thread::Builder::new()
                            .spawn_scoped(scope, move || scan(group, cancel, true))
                        {
                            Ok(handle) => handles.push(handle),
                            Err(_) => complete = false,
                        }
                    }
                    let mut combined: Option<Scan> = None;
                    for handle in handles {
                        let Ok(Some(mut part)) = handle.join() else {
                            complete = false;
                            continue;
                        };
                        if let Some(result) = combined.as_mut() {
                            for key in part.visited.drain() {
                                if !result.visited.insert(key) {
                                    complete = false;
                                }
                            }
                            result.items.append(&mut part.items);
                            result.count = result
                                .count
                                .zip(part.count)
                                .and_then(|(a, b)| a.checked_add(b));
                            result.complete &= part.complete;
                        } else {
                            combined = Some(part);
                        }
                    }
                    if complete { combined } else { None }
                });
                if let Some(result) = result
                    && !cancel.load(Ordering::Relaxed)
                {
                    #[cfg(test)]
                    PROTECTED_SCAN_SHARDS
                        .with(|n| n.set(paths.len().div_ceil(paths.len().div_ceil(workers))));
                    return Some(ProtectedDeleteScan {
                        items: result.items,
                        total_items: result.count,
                        complete: result.complete,
                    });
                }
            }
        }
    }
    #[cfg(not(windows))]
    let _ = parallel;
    scan(paths, cancel, disjoint).map(|result| ProtectedDeleteScan {
        items: result.items,
        total_items: result.count,
        complete: result.complete,
    })
}
