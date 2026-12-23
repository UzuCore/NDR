use super::*;
use std::{
    sync::atomic::AtomicU64,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    base: PathBuf,
    root: PathBuf,
    legacy: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let base = std::env::temp_dir().join(format!(
            "ndr-folder-snapshot-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let legacy = folder_tree::cache_file(
            &base.join("cache"),
            &root,
            crate::native::volume_serial(&root),
            &ScanOptions::default(),
        );
        Self { base, root, legacy }
    }
    fn seed(&self) -> (Tree, CoverageSet, State) {
        let cancel = AtomicBool::new(false);
        let options = ScanOptions::default();
        let mut state = State::begin(&self.root, &cancel);
        let (tree, known) = preview(&self.root, &self.root, &options, &cancel, &mut state).unwrap();
        (tree, known, state)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        folder_index::shared().invalidate(&self.base);
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[test]
fn borrowed_retired_proof_cleanup_preserves_outside_scope_and_accounting() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let cancel = AtomicBool::new(false);
    let a = root.join("a");
    let b = root.join("b");
    fs::create_dir_all(a.join("old")).unwrap();
    fs::create_dir_all(b.join("old")).unwrap();
    let (mut tree, mut state) =
        build_fresh(root, &ScanOptions::default(), &cancel, &mut |_| {}).unwrap();
    for path in [a.join("old"), b.join("old")] {
        let i = tree.find_path(&path.to_string_lossy()).unwrap();
        tree.remove(i);
    }
    let scope = tree.find_path(&a.to_string_lossy()).unwrap();
    let before = state.estimated_bytes();
    let stopped = AtomicBool::new(true);
    assert!(prune_retired_stamps(&tree, &mut state, Some(scope), Some(&a), &stopped).is_none());
    assert_eq!(state.estimated_bytes(), before);
    prune_retired_stamps(&tree, &mut state, Some(scope), Some(&a), &cancel).unwrap();
    assert!(!state.stamps.contains_key(&a.join("old")));
    assert!(state.stamps.contains_key(&b.join("old")));
    assert!(
        state.stamps.contains_key(root)
            && state.stamps.contains_key(&a)
            && state.stamps.contains_key(&b)
    );
    assert_eq!(
        state.estimated_bytes(),
        state
            .stamps
            .iter()
            .map(|(p, s)| stamp_bytes(p, s))
            .sum::<usize>()
    );
    prune_retired_stamps(&tree, &mut state, None, None, &cancel).unwrap();
    assert!(!state.stamps.contains_key(&b.join("old")));
    assert_eq!(state.stamps.len(), 3);
    assert_eq!(
        state.estimated_bytes(),
        state
            .stamps
            .iter()
            .map(|(p, s)| stamp_bytes(p, s))
            .sum::<usize>()
    );
}

#[test]
fn bounded_stamp_workers_match_serial_results_and_cancel() {
    let fixture = Fixture::new();
    let mut paths = Vec::new();
    for i in 0..513 {
        let path = fixture.root.join(format!("branch-{i}"));
        fs::create_dir(&path).unwrap();
        paths.push(path);
    }
    paths.push(fixture.root.join("missing"));
    let borrowed: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
    let cancel = AtomicBool::new(false);
    let serial = read_current_stamps(&borrowed, &cancel, 1).unwrap();
    let parallel = read_current_stamps(&borrowed, &cancel, 3).unwrap();
    assert_eq!(serial, parallel);
    assert_eq!(parallel.len(), paths.len());
    assert_eq!(parallel.get(paths.last().unwrap().as_path()), Some(&None));
    let mut wide = Vec::new();
    for path in &paths[..3] {
        assert_eq!(
            MetadataStamp::read_with_buffer(path, &mut wide),
            MetadataStamp::read(path)
        );
    }
    cancel.store(true, Ordering::Relaxed);
    assert!(read_current_stamps(&borrowed, &cancel, 3).is_none());
}

#[test]
fn directory_stamp_matches_forced_fallback_and_native_volume_identity() {
    let fixture = Fixture::new();
    let child = fixture.root.join("unicode-한글-🌲");
    fs::create_dir(&child).unwrap();
    for path in [&fixture.root, &child] {
        let fallback = MetadataStamp::read_fallback(path).unwrap();
        assert_eq!(
            fallback.identity,
            crate::native::folder_size_identity(path).unwrap()
        );
        let volume_root = path.ancestors().last().unwrap();
        assert_eq!(
            Some(fallback.identity.0),
            crate::native::volume_serial(volume_root)
        );
        assert_eq!(MetadataStamp::read(path), Some(fallback.clone()));
        let fast = fast_directory_stamp(path);
        if let Some(ref fast) = fast {
            assert_eq!(fast, &fallback);
        }
        eprintln!(
            "NDR directory stamp probe: volume={:08X}, fast_available={}, native_identity_match=true",
            fallback.identity.0,
            fast.is_some()
        );
    }
}

#[test]
fn directory_stamp_rejects_reparse_leaf_and_replaced_ancestor() {
    let fixture = Fixture::new();
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    let branch = fixture.root.join("branch");
    let leaf = branch.join("child");
    fs::create_dir_all(&leaf).unwrap();
    let proof = Stamp {
        parent: MetadataStamp::read(&leaf).unwrap(),
        children: Arc::new(Vec::new()),
    };
    let relocated = fixture.base.join("relocated");
    fs::rename(&branch, &relocated).unwrap();
    fs::write(
        relocated.join("untouched.txt"),
        b"owned target stays intact",
    )
    .unwrap();
    let junction = std::process::Command::new("cmd")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(&branch)
        .arg(&relocated)
        .output()
        .unwrap();
    assert!(junction.status.success(), "owned junction fixture failed");
    for path in [&branch, &leaf] {
        assert!(fast_directory_stamp(path).is_none());
        assert!(MetadataStamp::read_fallback(path).is_none());
        assert!(MetadataStamp::read(path).is_none());
        assert!(
            branch_stamp(path, false).is_none(),
            "provider guard followed a junction"
        );
        assert!(read_branch(path, &options, &cancel, true).is_none());
    }
    assert!(!proof.unchanged(&leaf, &cancel, true, &mut 0, None));
    fs::remove_dir(&branch).unwrap();
    match std::os::windows::fs::symlink_dir(&relocated, &branch) {
        Ok(()) => {
            for path in [&branch, &leaf] {
                assert!(fast_directory_stamp(path).is_none());
                assert!(MetadataStamp::read_fallback(path).is_none());
                assert!(MetadataStamp::read(path).is_none());
                assert!(read_branch(path, &options, &cancel, true).is_none());
            }
            fs::remove_dir(&branch).unwrap();
        }
        Err(error) if error.raw_os_error() == Some(1314) => eprintln!(
            "owned symlink fixture unavailable without privilege; junction guards verified"
        ),
        Err(error) => panic!("owned symlink fixture failed: {error}"),
    }
    assert_eq!(
        fs::read(relocated.join("untouched.txt")).unwrap(),
        b"owned target stays intact"
    );
}

#[test]
fn changed_branch_is_retried_and_never_published_as_a_stable_partial_list() {
    use std::cell::Cell;

    let fixture = Fixture::new();
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    let started = SystemTime::now();

    // Change the directory after the first enumeration. The first attempt
    // must be discarded, and the retry must read a complete stable list.
    let changed = Cell::new(false);
    let mut once = |path: &Path| {
        if !changed.replace(true) {
            fs::create_dir(path.join("created-during-read")).unwrap();
            set_directory_modified(path, started + std::time::Duration::from_secs(60));
        }
    };
    let result = read_branch_with_hook(&fixture.root, &options, &cancel, true, &mut once).unwrap();
    let BranchRead::Stable((names, _)) = result else {
        panic!("a one-shot change must be retried to a stable observation");
    };
    assert!(names.iter().any(|name| name == "created-during-read"));

    // Keep changing the directory on every attempt. No partial name list or
    // stable result may escape after the retry budget is exhausted.
    let sequence = Cell::new(0usize);
    let mut every = |path: &Path| {
        let next = sequence.get();
        sequence.set(next + 1);
        fs::create_dir(path.join(format!("race-{next}"))).unwrap();
        set_directory_modified(
            path,
            started + std::time::Duration::from_secs(60 * (next as u64 + 2)),
        );
    };
    let result = read_branch_with_hook(&fixture.root, &options, &cancel, true, &mut every).unwrap();
    assert!(
        matches!(result, BranchRead::Retry),
        "unstable observation leaked as {result:?}"
    );
    assert_eq!(sequence.get(), BRANCH_READ_ATTEMPTS);
}

#[test]
fn parallel_cached_audit_matches_serial_with_dirty_missing_and_cancelled_proofs() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let options = ScanOptions::default();
    let stop = AtomicBool::new(false);
    for n in 0..12 {
        fs::create_dir_all(root.join(format!("p{n:02}/child"))).unwrap();
    }
    let (tree, mut state) = build_fresh(root, &options, &stop, &mut |_| {}).unwrap();
    let mut paths = Vec::new();
    let mut at = tree.root;
    while let Some(i) = at {
        paths.push((i, PathBuf::from(tree.full_path(i))));
        at = tree.next_any(i);
    }
    let dirty = HashSet::from([root.join("p03")]);
    state.forget(&root.join("p04"));
    fs::remove_dir(root.join("p05/child")).unwrap();
    let selected: Vec<&Path> = paths
        .iter()
        .filter_map(|(_, p)| state.stamps.contains_key(p).then_some(p.as_path()))
        .collect();
    let observed = read_current_stamps(&selected, &stop, 3).unwrap();
    let sequential =
        audit_cached_stamps(&paths, &state, &dirty, &stop, false, &observed, 1).unwrap();
    let parallel = audit_cached_stamps(&paths, &state, &dirty, &stop, false, &observed, 3).unwrap();
    assert_eq!(sequential, parallel);
    for name in ["p03", "p04", "p05"] {
        let index = paths
            .iter()
            .position(|(_, p)| *p == root.join(name))
            .unwrap();
        assert!(!parallel[index].0);
    }
    stop.store(true, Ordering::Relaxed);
    assert!(audit_cached_stamps(&paths, &state, &dirty, &stop, false, &observed, 3).is_none());
}

#[test]
fn nt_name_encoding_preserves_unicode_and_rejects_ambiguous_namespaces() {
    let path = Path::new("C:\\한글\\🌲");
    let encoded = nt_directory_name(path).unwrap();
    assert_eq!(
        String::from_utf16(&encoded[..encoded.len() - 1]).unwrap(),
        "\\??\\C:\\한글\\🌲"
    );
    assert_eq!(encoded.last(), Some(&0));
    for path in [
        r"relative\child",
        r"C:relative",
        r"C:\first\..\second",
        r"\\server\share\child",
        r"\\?\UNC\server\share\child",
        r"\\.\C:\child",
        r"C:\trailing.",
        "C:\\bad\0name",
        r"C:\stream:other",
        r"C:\CON",
        r"C:\NUL",
        r"C:\con.txt",
        r"C:\COM1",
        r"C:\COM1.log",
        r"C:\CON .txt",
        r"C:\COM1 .log",
        r"C:\LPT¹.txt",
        r"C:\CLOCK$",
        r"C:\CONIN$ .log",
        r"C:\CONOUT$",
    ] {
        assert!(
            nt_directory_name(Path::new(path)).is_none(),
            "accepted unsupported fast pathname {path:?}"
        );
    }
    for path in [
        r"C:\CONSOLE.txt",
        r"C:\COM10.log",
        r"C:\LPT0",
        r"\\?\C:\CON .txt",
    ] {
        assert!(
            nt_directory_name(Path::new(path)).is_some(),
            "rejected unambiguous pathname {path:?}"
        );
    }
}

#[test]
fn persistent_partial_restart_enumerates_only_changed_known_parent() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    for path in [
        root.join("changed").join("old"),
        root.join("untouched").join("stable"),
        root.join("unvisited").join("deeper"),
    ] {
        fs::create_dir_all(path).unwrap();
    }
    let (mut tree, mut known, mut state) = fixture.seed();
    for branch in ["changed", "untouched"] {
        extend(
            &mut tree,
            &mut known,
            &mut state,
            &root.join(branch),
            &options,
            &cancel,
            &mut |_| {},
        )
        .unwrap();
    }
    // Exercise the non-admin/no-journal fallback independently of the
    // current test process's volume access or elevation state.
    state.cursor = None;
    let previous_known = known.len();
    save(&tree, Some(&known), &state, &options, &fixture.legacy).unwrap();
    drop((tree, known, state));
    let clean = load(&fixture.legacy, root, &options, &cancel).unwrap();
    assert!(!clean.state.stats.journal);
    assert_eq!(clean.state.stats.enumerated, 0);
    assert_eq!(clean.partial.as_ref().unwrap().len(), previous_known);
    assert!(
        clean
            .tree
            .find_path(&root.join("unvisited").join("deeper").to_string_lossy())
            .is_none()
    );
    fs::create_dir(root.join("changed").join("new")).unwrap();
    let started = Instant::now();
    let changed = load(&fixture.legacy, root, &options, &cancel).unwrap();
    assert_eq!(changed.state.stats.checked, previous_known);
    assert_eq!(changed.state.stats.enumerated, 1);
    assert_eq!(changed.state.stats.changed, 1);
    let new = changed
        .tree
        .find_path(&root.join("changed").join("new").to_string_lossy())
        .unwrap();
    assert!(!changed.partial.as_ref().unwrap().contains(&new));
    assert!(
        changed
            .tree
            .find_path(&root.join("untouched").join("stable").to_string_lossy())
            .is_some()
    );
    eprintln!(
        "NDR persisted partial fallback: {} known parents checked, {} enumerated, {:.3} ms",
        changed.state.stats.checked,
        changed.state.stats.enumerated,
        started.elapsed().as_secs_f64() * 1000.0
    );
}

fn set_directory_modified(path: &Path, modified: std::time::SystemTime) {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_WRITE_ATTRIBUTES,
    };
    let file = fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .unwrap();
    file.set_times(fs::FileTimes::new().set_modified(modified))
        .unwrap();
}

fn restore_directory_modified(path: &Path, modified: std::time::SystemTime) {
    set_directory_modified(path, modified);
}

#[test]
fn independent_reconciliation_batches_preserve_preorder_rename_delete_and_scope() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    for branch in ["a", "b", "c", "d", "gone"] {
        fs::create_dir_all(root.join(branch).join("child")).unwrap();
    }
    let (tree, state) = build_fresh(root, &options, &cancel, &mut |_| {}).unwrap();
    // Case rename via an intermediate name also works on a
    // case-insensitive volume. Retain the original node IDs.
    fs::rename(root.join("a"), root.join("temp-rename")).unwrap();
    fs::rename(root.join("temp-rename"), root.join("A")).unwrap();
    fs::remove_dir_all(root.join("gone")).unwrap();
    fs::create_dir_all(root.join("b/new/sub")).unwrap();
    fs::create_dir_all(root.join("d/extra")).unwrap();
    let mut paths = Vec::new();
    let mut at = tree.root;
    while let Some(i) = at {
        paths.push((i, PathBuf::from(tree.full_path(i))));
        at = tree.next_any(i);
    }
    let dirty: HashSet<_> = paths.iter().map(|(_, p)| p.clone()).collect();
    let run = |width| {
        let mut tree = tree.clone();
        let mut partial = None;
        let mut state = state.clone();
        let mut stats = Revalidation::default();
        let mut reads = Vec::new();
        let failed = reconcile_covered_paths(
            &mut tree,
            &mut partial,
            &mut state,
            &paths,
            &options,
            &cancel,
            &mut |p| reads.push(p.to_owned()),
            &dirty,
            false,
            None,
            None,
            width,
            &mut stats,
        )
        .unwrap();
        assert!(!failed);
        assert!(!reads.iter().any(|p| p.starts_with(root.join("gone"))));
        assert!(reads.contains(&root.join("A").join("child")));
        assert!(!reads.contains(&root.join("a").join("child")));
        assert!(partial.is_some());
        prune_retired_stamps(&tree, &mut state, None, None, &cancel).unwrap();
        assert!(
            !state
                .stamps
                .keys()
                .any(|p| p.starts_with(root.join("gone")))
        );
        tree.assign_rows();
        (
            tree.to_lines(),
            partial,
            stats.checked,
            stats.changed,
            stats.enumerated,
            reads,
        )
    };
    assert_eq!(run(1), run(3));
    cancel.store(true, Ordering::Relaxed);
    let mut copy = tree.clone();
    let mut cached = state;
    let mut coverage = None;
    let mut stats = Revalidation::default();
    assert!(
        reconcile_covered_paths(
            &mut copy,
            &mut coverage,
            &mut cached,
            &paths,
            &options,
            &cancel,
            &mut |_| panic!("cancelled read"),
            &dirty,
            false,
            None,
            None,
            3,
            &mut stats
        )
        .is_none()
    );
    assert_eq!(copy.to_lines(), tree.to_lines());
}

#[test]
fn fallback_reuses_each_current_covered_parent_observation_once() {
    let fixture = Fixture::new();
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    for branch in 0..8 {
        for leaf in 0..3 {
            fs::create_dir_all(
                fixture
                    .root
                    .join(format!("b{branch}"))
                    .join(format!("l{leaf}")),
            )
            .unwrap();
        }
    }
    let (mut tree, mut state) = build_fresh(&fixture.root, &options, &cancel, &mut |_| {}).unwrap();
    state.cursor = None;
    let mut complete = None;
    let count = tree.count();
    let stats = reconcile(
        &mut tree,
        &mut complete,
        &mut state,
        &fixture.root,
        &options,
        &cancel,
    )
    .unwrap();
    assert!(!stats.journal);
    assert_eq!(stats.checked, count);
    assert_eq!(stats.enumerated, 0);
    assert_eq!(
        stats.metadata_checks, count,
        "covered child metadata was read again from its parent"
    );
    assert!(complete.is_none());
    let root = &fixture.root;
    let proof = state.stamps.get(root).unwrap();
    let failed = HashMap::from([(root.as_path(), None)]);
    let mut checks = 0;
    assert!(
        !proof.unchanged(root, &cancel, false, &mut checks, Some(&failed)),
        "failed current access/identity observation reused old proof"
    );
    assert_eq!(
        checks, 0,
        "failed current observation was silently replaced"
    );
}

#[test]
fn fallback_detects_child_attributes_and_identity_with_unchanged_parent_time() {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, SetFileAttributesW};
    let fixture = Fixture::new();
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    let child = fixture.root.join("child");
    fs::create_dir_all(child.join("old")).unwrap();
    let (mut tree, mut state) = build_fresh(&fixture.root, &options, &cancel, &mut |_| {}).unwrap();
    state.cursor = None;
    let mut complete = None;
    let modified = fs::symlink_metadata(&fixture.root)
        .unwrap()
        .modified()
        .unwrap();
    let retired = fixture.base.join("retired");
    fs::rename(&child, &retired).unwrap();
    fs::create_dir_all(child.join("replacement")).unwrap();
    restore_directory_modified(&fixture.root, modified);
    let stats = reconcile(
        &mut tree,
        &mut complete,
        &mut state,
        &fixture.root,
        &options,
        &cancel,
    )
    .unwrap();
    assert_eq!(
        stats.enumerated, 1,
        "identity replacement must refresh the child even when parent time matches"
    );
    assert!(
        tree.find_path(&child.join("old").to_string_lossy())
            .is_none()
    );
    assert!(
        tree.find_path(&child.join("replacement").to_string_lossy())
            .is_some()
    );
    assert!(retired.join("old").is_dir());
    let mut known = complete.take().unwrap();
    extend(
        &mut tree,
        &mut known,
        &mut state,
        &fixture.root,
        &options,
        &cancel,
        &mut |_| {},
    )
    .unwrap();
    state.cursor = None;
    complete = None;
    let modified = fs::symlink_metadata(&fixture.root)
        .unwrap()
        .modified()
        .unwrap();
    let original = fs::symlink_metadata(&child).unwrap().file_attributes();
    let wide: Vec<u16> = child.as_os_str().encode_wide().chain(Some(0)).collect();
    assert_ne!(
        unsafe { SetFileAttributesW(wide.as_ptr(), original | FILE_ATTRIBUTE_HIDDEN) },
        0
    );
    restore_directory_modified(&fixture.root, modified);
    let stats = reconcile(
        &mut tree,
        &mut complete,
        &mut state,
        &fixture.root,
        &options,
        &cancel,
    )
    .unwrap();
    assert_eq!(
        stats.enumerated, 1,
        "parent must be refreshed when its covered child becomes hidden"
    );
    assert!(tree.find_path(&child.to_string_lossy()).is_none());
    assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), original) }, 0);
    assert!(child.join("replacement").is_dir());
}

#[test]
fn fallback_and_parallel_frontier_reject_replaced_reparse_children() {
    let fixture = Fixture::new();
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    let child = fixture.root.join("child");
    let good = fixture.root.join("good");
    fs::create_dir_all(child.join("original")).unwrap();
    fs::create_dir(&good).unwrap();
    let (mut tree, mut state) = build_fresh(&fixture.root, &options, &cancel, &mut |_| {}).unwrap();
    state.cursor = None;
    let mut complete = None;
    let modified = fs::symlink_metadata(&fixture.root)
        .unwrap()
        .modified()
        .unwrap();
    let target = fixture.base.join("retired");
    fs::rename(&child, &target).unwrap();
    fs::write(
        target.join("untouched.txt"),
        b"owned target remains unchanged",
    )
    .unwrap();
    let junction = std::process::Command::new("cmd")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(&child)
        .arg(&target)
        .output()
        .unwrap();
    assert!(junction.status.success());
    restore_directory_modified(&fixture.root, modified);
    let results = read_frontier(&[(0, child.clone()), (1, good)], &options, &cancel, true).unwrap();
    assert!(results[0].is_none());
    assert!(results[1].is_some());
    let stats = reconcile(
        &mut tree,
        &mut complete,
        &mut state,
        &fixture.root,
        &options,
        &cancel,
    )
    .unwrap();
    assert_eq!(stats.enumerated, 1);
    assert!(tree.find_path(&child.to_string_lossy()).is_none());
    fs::remove_dir(&child).unwrap();
    assert_eq!(
        fs::read(target.join("untouched.txt")).unwrap(),
        b"owned target remains unchanged"
    );
    assert!(target.join("original").is_dir());
}

#[test]
fn bounded_frontier_preserves_scope_depth_membership_and_cancellation() {
    let fixture = Fixture::new();
    let options = ScanOptions {
        max_level: Some(3),
        ..Default::default()
    };
    let cancel = AtomicBool::new(false);
    for branch in 0..9 {
        for leaf in 0..3 {
            fs::create_dir_all(
                fixture
                    .root
                    .join("requested")
                    .join(format!("b{branch}"))
                    .join(format!("l{leaf}"))
                    .join("beyond-depth"),
            )
            .unwrap();
        }
    }
    fs::create_dir_all(fixture.root.join("unrequested").join("later")).unwrap();
    let (tree, known, state) = fixture.seed();
    let requested = fixture.root.join("requested");
    let mut expected = tree.clone();
    let mut expected_known = known.clone();
    let mut expected_state = state.clone();
    let mut serial_reads = Vec::new();
    extend_frontier(
        &mut expected,
        &mut expected_known,
        &mut expected_state,
        &requested,
        &options,
        &cancel,
        &mut |p| serial_reads.push(p.to_owned()),
        true,
        1,
    )
    .unwrap();
    let mut parallel = tree.clone();
    let mut parallel_known = known.clone();
    let mut parallel_state = state.clone();
    let mut parallel_reads = Vec::new();
    extend_frontier(
        &mut parallel,
        &mut parallel_known,
        &mut parallel_state,
        &requested,
        &options,
        &cancel,
        &mut |p| parallel_reads.push(p.to_owned()),
        true,
        4,
    )
    .unwrap();
    assert_eq!(parallel.to_lines(), expected.to_lines());
    serial_reads.sort();
    parallel_reads.sort();
    assert_eq!(parallel_reads, serial_reads);
    assert_eq!(parallel_reads.len(), 10);
    assert!(parallel_reads.iter().all(|p| p.starts_with(&requested)));
    assert!(
        parallel
            .find_path(&fixture.root.join("unrequested/later").to_string_lossy())
            .is_none()
    );
    assert!(
        parallel
            .to_lines()
            .iter()
            .all(|(_, _, name)| name != "beyond-depth")
    );
    let coverage = |tree: &Tree, set: &CoverageSet| {
        set.iter()
            .filter(|&i| tree.is_live(i))
            .map(|i| tree.full_path(i))
            .collect::<HashSet<_>>()
    };
    assert_eq!(
        coverage(&parallel, &parallel_known),
        coverage(&expected, &expected_known)
    );
    let mut cancelled_tree = tree;
    let mut cancelled_known = known.clone();
    let mut cancelled_state = state;
    let before = cancelled_tree.to_lines();
    let stamps = cancelled_state.stamps.len();
    assert!(
        extend_frontier(
            &mut cancelled_tree,
            &mut cancelled_known,
            &mut cancelled_state,
            &requested,
            &options,
            &cancel,
            &mut |_| cancel.store(true, Ordering::Relaxed),
            true,
            4
        )
        .is_none()
    );
    assert_eq!(cancelled_tree.to_lines(), before);
    assert_eq!(cancelled_known, known);
    assert_eq!(cancelled_state.stamps.len(), stamps);
}

#[test]
fn persistent_cache_rejects_forged_coverage_root_and_option_mismatches() {
    let fixture = Fixture::new();
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    fs::create_dir_all(fixture.root.join("unknown").join("unvisited")).unwrap();
    let (tree, known, state) = fixture.seed();
    save(&tree, Some(&known), &state, &options, &fixture.legacy).unwrap();
    let cache = file(&fixture.legacy);
    let original = fs::read(&cache).unwrap();
    let mut data: Disk = binary::read_compatible(&original, &cancel).unwrap();
    data.complete = true;
    fs::write(&cache, serde_json::to_vec(&data).unwrap()).unwrap();
    assert!(
        load(&fixture.legacy, &fixture.root, &options, &cancel).is_none(),
        "partial coverage forged as complete"
    );
    let mut data: Disk = binary::read_compatible(&original, &cancel).unwrap();
    data.known.push(data.lines.len());
    fs::write(&cache, serde_json::to_vec(&data).unwrap()).unwrap();
    assert!(
        load(&fixture.legacy, &fixture.root, &options, &cancel).is_none(),
        "out-of-range coverage"
    );
    let mut data: Disk = binary::read_compatible(&original, &cancel).unwrap();
    data.root_identity = Some((u32::MAX, u64::MAX, u64::MAX));
    fs::write(&cache, serde_json::to_vec(&data).unwrap()).unwrap();
    assert!(
        load(&fixture.legacy, &fixture.root, &options, &cancel).is_none(),
        "wrong root identity"
    );
    fs::write(&cache, &original).unwrap();
    let changed = ScanOptions {
        show_hidden: true,
        ..options.clone()
    };
    assert!(
        load(&fixture.legacy, &fixture.root, &changed, &cancel).is_none(),
        "different options"
    );
    assert!(
        load(
            &fixture.legacy,
            &fixture.root.join("unknown"),
            &options,
            &cancel
        )
        .is_none(),
        "different root"
    );
    fs::write(&cache, b"{broken cache").unwrap();
    assert!(
        load(&fixture.legacy, &fixture.root, &options, &cancel).is_none(),
        "malformed file"
    );
}

#[test]
fn binary_snapshot_atomic_limit_and_v3_migration() {
    let fixture = Fixture::new();
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    fs::create_dir_all(fixture.root.join("child/sub")).unwrap();
    let (tree, state) = build_fresh(&fixture.root, &options, &cancel, &mut |_| {}).unwrap();
    save(&tree, None, &state, &options, &fixture.legacy).unwrap();
    let cache = file(&fixture.legacy);
    let original = fs::read(&cache).unwrap();
    let disk: Disk = binary::read_compatible(&original, &cancel).unwrap();
    let view = binary::view(&disk);
    assert!(original.starts_with(binary::MAGIC));
    assert!(
        crate::settings::atomic_write_with(&cache, |w| binary::write(w, &view, original.len() - 1))
            .is_err()
    );
    assert_eq!(fs::read(&cache).unwrap(), original);
    let mut exact = Vec::new();
    binary::write(&mut exact, &view, original.len()).unwrap();
    assert_eq!(exact, original);
    assert!(load(&fixture.legacy, &fixture.root, &options, &cancel).is_some());
    // v3 migration leaves the original cache intact until ordinary
    // pruning. A newer invalid generation never falls back silently.
    let old = legacy_json_file(&fixture.legacy);
    let mut json = Vec::new();
    write_json_disk(&mut json, &disk, MAX_BYTES).unwrap();
    fs::write(&old, &json).unwrap();
    fs::remove_file(&cache).unwrap();
    assert!(has_file(&fixture.legacy));
    let restored = load(&fixture.legacy, &fixture.root, &options, &cancel).unwrap();
    save(
        &restored.tree,
        restored.partial.as_ref(),
        &restored.state,
        &options,
        &fixture.legacy,
    )
    .unwrap();
    assert!(fs::read(&cache).unwrap().starts_with(binary::MAGIC));
    assert_eq!(fs::read(&old).unwrap(), json);
    fs::write(&cache, b"broken v4").unwrap();
    assert!(decode_snapshot(&fixture.legacy, &fixture.root, &options, &cancel).is_none());
}

#[test]
fn disk_proof_path_consumption_rejects_duplicates_and_outside_coverage() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    fs::create_dir(root.join("child")).unwrap();
    let (tree, state) = build_fresh(root, &options, &cancel, &mut |_| {}).unwrap();
    save(&tree, None, &state, &options, &fixture.legacy).unwrap();
    let cache = file(&fixture.legacy);
    let original = fs::read(&cache).unwrap();
    let mut data: Disk = binary::read_compatible(&original, &cancel).unwrap();
    let duplicate = data.stamps.first().unwrap().clone();
    data.stamps.push(duplicate);
    fs::write(&cache, serde_json::to_vec(&data).unwrap()).unwrap();
    assert!(decode_snapshot(&fixture.legacy, root, &options, &cancel).is_none());
    let mut data: Disk = binary::read_compatible(&original, &cancel).unwrap();
    data.stamps[0].0 = root.join("not-covered");
    fs::write(&cache, serde_json::to_vec(&data).unwrap()).unwrap();
    assert!(decode_snapshot(&fixture.legacy, root, &options, &cancel).is_none());
    fs::write(&cache, original).unwrap();
    assert!(decode_snapshot(&fixture.legacy, root, &options, &cancel).is_some());
}

#[test]
fn replaced_root_cannot_reuse_same_path_persistent_membership() {
    let fixture = Fixture::new();
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    fs::create_dir(fixture.root.join("original")).unwrap();
    let (tree, known, state) = fixture.seed();
    save(&tree, Some(&known), &state, &options, &fixture.legacy).unwrap();
    fs::rename(&fixture.root, fixture.base.join("retired-root")).unwrap();
    fs::create_dir(&fixture.root).unwrap();
    fs::create_dir(fixture.root.join("replacement")).unwrap();
    assert!(load(&fixture.legacy, &fixture.root, &options, &cancel).is_none());
    assert!(fixture.base.join("retired-root").join("original").is_dir());
}

#[test]
fn failed_read_preserves_visible_tree_but_revokes_verified_coverage() {
    let fixture = Fixture::new();
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    fs::create_dir(fixture.root.join("retained")).unwrap();
    let (mut tree, mut known, mut state) = fixture.seed();
    extend(
        &mut tree,
        &mut known,
        &mut state,
        &fixture.root,
        &options,
        &cancel,
        &mut |_| {},
    )
    .unwrap();
    let lines = tree.to_lines();
    let before_cursor = state.cursor.clone();
    let mut complete = None;
    // A restart has no process-local index handles. Retire our own
    // descendant watches before simulating a disappeared directory.
    folder_index::shared().invalidate(&fixture.root);
    let moved = fixture.base.join("temporarily-unavailable");
    fs::rename(&fixture.root, &moved).unwrap();
    let stats = reconcile(
        &mut tree,
        &mut complete,
        &mut state,
        &fixture.root,
        &options,
        &cancel,
    )
    .unwrap();
    assert!(stats.enumerated > 0);
    assert_eq!(stats.unreadable, stats.enumerated);
    assert_eq!(
        tree.to_lines(),
        lines,
        "failed observation erased retained data"
    );
    assert!(
        complete.as_ref().unwrap().is_empty(),
        "failed branches still marked verified"
    );
    assert_eq!(
        state.cursor, before_cursor,
        "failed reconciliation advanced journal cursor"
    );
    fs::rename(&moved, &fixture.root).unwrap();
    let mut retried = Vec::new();
    extend(
        &mut tree,
        complete.as_mut().unwrap(),
        &mut state,
        &fixture.root,
        &options,
        &cancel,
        &mut |p| retried.push(p.to_owned()),
    )
    .unwrap();
    assert!(retried.contains(&fixture.root));
    assert!(complete.as_ref().unwrap().contains(&tree.root.unwrap()));
    assert_eq!(tree.to_lines(), lines);
}

#[test]
fn failed_discovery_is_reported_and_keeps_unverified_membership() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    let missing = root.join("unavailable");
    fs::create_dir(&missing).unwrap();
    let (mut tree, mut known, mut state) = fixture.seed();
    let child = tree.find_path(&missing.to_string_lossy()).unwrap();
    let mut stats = Revalidation::default();
    extend_frontier_mode(
        &mut tree,
        &mut known,
        &mut state,
        root,
        &options,
        &cancel,
        &mut |path| {
            if path == missing {
                fs::remove_dir(&missing).unwrap();
            }
        },
        true,
        3,
        Some(&mut stats),
    )
    .unwrap();
    assert_eq!(
        (stats.checked, stats.enumerated, stats.unreadable),
        (1, 1, 1)
    );
    assert!(
        tree.is_live(child),
        "failed refresh erased displayed membership"
    );
    assert!(
        !known.contains(&child),
        "failed discovery was marked verified"
    );
    assert!(!state.stamps.contains_key(&missing));
}

#[test]
fn skipped_child_invalidates_parent_proof_and_can_be_rediscovered() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    let child = root.join("recoverable");
    fs::create_dir(&child).unwrap();
    let modified = fs::metadata(root).unwrap().modified().unwrap();
    let (mut tree, mut state) = build_fresh(root, &options, &cancel, &mut |path| {
        if path == child {
            fs::remove_dir(&child).unwrap();
        }
    })
    .unwrap();
    assert!(tree.find_path(&child.to_string_lossy()).is_none());
    assert!(
        !state.stamps.contains_key(root),
        "pruned membership retained its old proof"
    );
    // Model access returning without a parent timestamp change. The
    // ordinary metadata fallback must rediscover the omitted branch.
    fs::create_dir_all(child.join("now-readable")).unwrap();
    restore_directory_modified(root, modified);
    state.cursor = None;
    let mut partial = None;
    let stats = refresh(
        &mut tree,
        &mut partial,
        &mut state,
        root,
        &options,
        &cancel,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(stats.unreadable, 0);
    assert!(partial.is_none());
    assert!(
        tree.find_path(&child.join("now-readable").to_string_lossy())
            .is_some()
    );
}

#[test]
fn failed_cold_preview_cannot_replace_a_verified_persistent_cache() {
    let fixture = Fixture::new();
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    fs::create_dir(fixture.root.join("retained")).unwrap();
    let (tree, known, state) = fixture.seed();
    save(&tree, Some(&known), &state, &options, &fixture.legacy).unwrap();
    let original = fs::read(file(&fixture.legacy)).unwrap();
    folder_index::shared().invalidate(&fixture.root);
    let moved = fixture.base.join("temporarily-unavailable");
    fs::rename(&fixture.root, &moved).unwrap();
    let mut failed_state = State::begin(&fixture.root, &cancel);
    assert!(
        preview(
            &fixture.root,
            &fixture.root,
            &options,
            &cancel,
            &mut failed_state
        )
        .is_none()
    );
    let fallback = Tree::with_root(&fixture.root.to_string_lossy());
    assert!(
        save(
            &fallback,
            Some(&CoverageSet::new()),
            &failed_state,
            &options,
            &fixture.legacy
        )
        .is_err()
    );
    assert_eq!(fs::read(file(&fixture.legacy)).unwrap(), original);
    fs::rename(&moved, &fixture.root).unwrap();
    assert!(load(&fixture.legacy, &fixture.root, &options, &cancel).is_some());
}

#[test]
fn cancelled_revalidation_preserves_cursor_and_previous_coverage() {
    let fixture = Fixture::new();
    let options = ScanOptions::default();
    fs::create_dir(fixture.root.join("retained")).unwrap();
    let (mut tree, known, mut state) = fixture.seed();
    let old_cursor = state.cursor.clone();
    let old_lines = tree.to_lines();
    let old_stamps = state.stamps.len();
    let mut partial = Some(known.clone());
    let cancel = AtomicBool::new(true);
    assert!(
        reconcile(
            &mut tree,
            &mut partial,
            &mut state,
            &fixture.root,
            &options,
            &cancel
        )
        .is_none()
    );
    assert_eq!(partial, Some(known));
    assert_eq!(state.cursor, old_cursor);
    assert_eq!(tree.to_lines(), old_lines);
    assert_eq!(state.stamps.len(), old_stamps);
    assert!(
        extend(
            &mut tree,
            partial.as_mut().unwrap(),
            &mut state,
            &fixture.root,
            &options,
            &cancel,
            &mut |_| panic!("cancelled work enumerated a directory")
        )
        .is_none()
    );
}

#[test]
fn scoped_extension_reads_only_unknown_requested_descendants() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    fs::create_dir_all(root.join("requested").join("one").join("two")).unwrap();
    fs::create_dir_all(root.join("unrequested").join("later")).unwrap();
    let (mut tree, mut known, mut state) = fixture.seed();
    let mut reads = Vec::new();
    extend(
        &mut tree,
        &mut known,
        &mut state,
        &root.join("requested"),
        &options,
        &cancel,
        &mut |p| reads.push(p.to_owned()),
    )
    .unwrap();
    assert_eq!(reads.len(), 3);
    assert!(reads.iter().all(|p| p.starts_with(root.join("requested"))));
    assert!(
        tree.find_path(&root.join("unrequested").join("later").to_string_lossy())
            .is_none()
    );
    let unrequested = tree
        .find_path(&root.join("unrequested").to_string_lossy())
        .unwrap();
    assert!(!known.contains(&unrequested));
    reads.clear();
    extend(
        &mut tree,
        &mut known,
        &mut state,
        root,
        &options,
        &cancel,
        &mut |p| reads.push(p.to_owned()),
    )
    .unwrap();
    assert_eq!(reads.len(), 2);
    assert!(
        reads
            .iter()
            .all(|p| p.starts_with(root.join("unrequested")))
    );
}

fn mapping_fixture(count: usize) -> (Tree, State) {
    let root = PathBuf::from(r"D:\ndr-owned-mapping");
    let mut lines = Vec::with_capacity(count + 1);
    lines.push((true, 0, root.to_string_lossy().into_owned()));
    for i in 0..count {
        lines.push((true, 1, format!("folder-{i:07}")));
    }
    let tree = Tree::from_cache_lines(lines).unwrap();
    let mut state = State::default();
    for i in 0..count {
        if i % 3 == 0 {
            continue;
        }
        state.record(
            root.join(format!("folder-{i:07}")),
            Some(Stamp {
                parent: MetadataStamp {
                    identity: (1, i as u64, 2),
                    modified: 3,
                    attributes: 16,
                },
                children: shared_children::owned(vec![("child".into(), 16)]),
            }),
        );
    }
    (tree, state)
}
fn compare_save_records(a: &SaveRecords<'_>, b: &SaveRecords<'_>) {
    assert_eq!(a.line_count, b.line_count);
    assert_eq!(a.known, b.known);
    assert_eq!(a.stamps, b.stamps);
}
#[test]
fn save_mapping_reuses_exact_topology_and_latest_proof_values() {
    let (mut tree, mut state) = mapping_fixture(18000);
    let root = PathBuf::from(tree.items[tree.root.unwrap()].name.as_ref());
    let mut mapping = None;
    let options = ScanOptions::default();
    let check = |tree: &Tree,
                 state: &State,
                 partial: Option<&CoverageSet>,
                 options: &ScanOptions,
                 mapping: &mut Option<SaveMapping>| {
        let old = collect_save_records(tree, partial, state, options, None);
        let new = collect_save_records(tree, partial, state, options, Some(mapping));
        compare_save_records(&old, &new);
        assert!(
            mapping.as_ref().unwrap().rows.capacity() * std::mem::size_of::<MappedProof>()
                <= MAX_SAVE_MAPPING_BYTES
        );
    };
    check(&tree, &state, None, &options, &mut mapping);
    let original_tree = tree.clone();
    let original_state = state.clone();
    let previous = mapping.as_ref().unwrap().rows.as_ptr();
    assert!(tree.items.set_expanded(700, false));
    let path = root.join("folder-0000001");
    let mut stamp = state.stamps.get(&path).unwrap().clone();
    stamp.parent.modified += 100;
    let key_version = state.stamps.key_version();
    let before = state.estimated_bytes();
    assert!(state.record(path.clone(), Some(stamp.clone())));
    assert_eq!(state.estimated_bytes(), before);
    assert!(state.stamps.matches_keys(&key_version));
    assert_ne!(original_state.stamps.get(&path), Some(&stamp));
    assert_eq!(state.stamps.get(&path), Some(&stamp));
    assert!(
        mapping
            .as_ref()
            .unwrap()
            .reuse(&tree, None, &state, &options)
            .is_some()
    );
    check(&tree, &state, None, &options, &mut mapping);
    assert_eq!(mapping.as_ref().unwrap().rows.as_ptr(), previous);
    let partial: CoverageSet = (0..tree.items.len()).filter(|i| i % 7 == 0).collect();
    check(&tree, &state, Some(&partial), &options, &mut mapping);
    let shallow = ScanOptions {
        max_level: Some(1),
        ..options.clone()
    };
    check(&tree, &state, None, &shallow, &mut mapping);
    // Value-only mutation did not invalidate the original snapshot
    // or a changed coverage selection.
    check(
        &original_tree,
        &original_state,
        None,
        &options,
        &mut mapping,
    );
    assert_eq!(mapping.as_ref().unwrap().rows.as_ptr(), previous);
    // Add/remove a proof, change topology, then return to a prior
    // snapshot. None of these may reuse stale ordinals or locators.
    assert!(state.record(root.join("folder-0000000"), Some(stamp.clone())));
    assert!(
        mapping
            .as_ref()
            .unwrap()
            .reuse(&tree, None, &state, &options)
            .is_none()
    );
    check(&tree, &state, None, &options, &mut mapping);
    assert!(state.record(path.clone(), None));
    assert!(
        mapping
            .as_ref()
            .unwrap()
            .reuse(&tree, None, &state, &options)
            .is_none()
    );
    check(&tree, &state, None, &options, &mut mapping);
    tree.remove(701);
    tree.add_child(tree.root.unwrap(), "A-inserted").unwrap();
    assert!(
        mapping
            .as_ref()
            .unwrap()
            .reuse(&tree, None, &state, &options)
            .is_none()
    );
    check(&tree, &state, Some(&partial), &options, &mut mapping);
    assert!(
        mapping
            .as_ref()
            .unwrap()
            .reuse(&original_tree, None, &original_state, &options)
            .is_none()
    );
    check(
        &original_tree,
        &original_state,
        None,
        &options,
        &mut mapping,
    );
    let separate = Tree::from_cache_lines(original_tree.to_lines()).unwrap();
    assert!(
        mapping
            .as_ref()
            .unwrap()
            .reuse(&separate, None, &original_state, &options)
            .is_none()
    );
    check(&separate, &original_state, None, &options, &mut mapping);
}

#[test]
fn independent_known_cache_tracks_coverage_topology_and_proof_key_changes() {
    let (mut tree, mut state) = mapping_fixture(18000);
    let root = PathBuf::from(tree.items[tree.root.unwrap()].name.as_ref());
    let options = ScanOptions::default();
    let mut partial: CoverageSet = (0..tree.items.len()).filter(|i| i % 3 != 0).collect();
    let mut mapping = None;
    let mut known = None;
    let check = |tree: &Tree,
                 state: &State,
                 partial: Option<&CoverageSet>,
                 options: &ScanOptions,
                 mapping: &mut Option<SaveMapping>,
                 known: &mut Option<CachedKnown>| {
        let expected = collect_save_records(tree, partial, state, options, None);
        let got = collect_save_records_with_known(
            tree,
            partial,
            state,
            options,
            Some(mapping),
            Some(known),
        );
        compare_save_records(&expected, &got);
        got.known
    };
    let sparse = |known: SaveKnown| match known {
        SaveKnown::Sparse(ids) => ids,
        _ => panic!("expected sparse coverage"),
    };
    let before = sparse(check(
        &tree,
        &state,
        Some(&partial),
        &options,
        &mut mapping,
        &mut known,
    ));
    assert!(before.capacity() * 4 <= MAX_KNOWN_CACHE);
    tree.items.set_expanded(700, false);
    let path = root.join("folder-0000001");
    let stamp = state.stamps.get(&path).unwrap().clone();
    assert!(state.record(root.join("folder-0000000"), Some(stamp)));
    assert!(state.record(path, None));
    let same = sparse(check(
        &tree,
        &state,
        Some(&partial),
        &options,
        &mut mapping,
        &mut known,
    ));
    assert!(
        Arc::ptr_eq(&before, &same),
        "proof keys and expansion are independent of coverage ordinals"
    );
    let old_partial = partial.clone();
    partial.insert(0);
    partial.remove(&1);
    let changed = sparse(check(
        &tree,
        &state,
        Some(&partial),
        &options,
        &mut mapping,
        &mut known,
    ));
    assert_ne!(same, changed);
    assert!(!Arc::ptr_eq(&same, &changed));
    let restored = sparse(check(
        &tree,
        &state,
        Some(&old_partial),
        &options,
        &mut mapping,
        &mut known,
    ));
    assert_eq!(restored, before);
    tree.remove(701);
    tree.add_child(tree.root.unwrap(), "A inserted").unwrap();
    let edited = sparse(check(
        &tree,
        &state,
        Some(&partial),
        &options,
        &mut mapping,
        &mut known,
    ));
    assert!(!Arc::ptr_eq(&restored, &edited));
    let shallow = ScanOptions {
        max_level: Some(1),
        ..options.clone()
    };
    let shallow_ids = sparse(check(
        &tree,
        &state,
        None,
        &shallow,
        &mut mapping,
        &mut known,
    ));
    assert_eq!(shallow_ids.as_slice(), &[0]);
    assert!(matches!(
        check(&tree, &state, None, &options, &mut mapping, &mut known),
        SaveKnown::All(_)
    ));
    assert!(known.is_none());
}

#[test]
#[ignore = "owned actual cache copy; compare previous warm writer with independent ordinal and projection reuse"]
fn actual_save_independent_reuse_ab_benchmark() {
    let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
    let cancel = AtomicBool::new(false);
    let bytes = fs::read(&old).unwrap();
    let data = binary::read_compatible(&bytes, &cancel).unwrap();
    let options = ScanOptions {
        show_hidden: data.show_hidden,
        excluded: data.excluded.clone(),
        max_level: data.max_level,
    };
    let root = data.root.clone();
    drop(data);
    let mut restored = decode_payload(bytes, &root, &options, &cancel).unwrap();
    let mut encoders = [SaveEncoder::default(), SaveEncoder::default()];
    encoders[0].pages.disable_projection_reuse = true;
    let mut times = [[Vec::new(), Vec::new()], [Vec::new(), Vec::new()]];
    for round in 0..8 {
        restored.tree.items.set_expanded(700, round % 2 == 0);
        let mut output = [Vec::new(), Vec::new()];
        let mut indexes = [None, None];
        for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            let e = &mut encoders[mode];
            let t = Instant::now();
            let records = collect_save_records_with_known(
                &restored.tree,
                restored.partial.as_ref(),
                &restored.state,
                &options,
                Some(&mut e.mapping),
                (mode == 1).then_some(&mut e.coverage),
            );
            let prepare = t.elapsed().as_secs_f64() * 1000.;
            let data = DiskView {
                version: VERSION,
                root: &root,
                serial: None,
                show_hidden: options.show_hidden,
                excluded: rules(&options),
                max_level: options.max_level,
                root_identity: restored.state.root_identity,
                cursor: restored.state.cursor.as_ref(),
                lines: vec![],
                known: records.known,
                complete: restored.partial.is_none(),
                stamps: records.stamps,
                legacy_privileged_index: false,
            };
            let t = Instant::now();
            let index = binary::write_tree_indexed(
                &mut output[mode],
                &data,
                &restored.tree,
                records.line_count,
                MAX_BYTES,
                Some(&mut e.pages),
                Some(&mut e.children),
            )
            .unwrap();
            let encoded = index.clone();
            let serialize = t.elapsed().as_secs_f64() * 1000.;
            let index_bytes = index.as_ref().map_or(0, |i| i.retained_bytes());
            let known_bytes = match &data.known {
                SaveKnown::Sparse(ids) => ids.capacity() * 4,
                _ => 0,
            };
            println!(
                "F10_INDEPENDENT_AB nodes={} round={round} mode={mode} prepare_ms={prepare:.3} serialize_ms={serialize:.3} known_bytes={known_bytes} index_bytes={index_bytes}",
                restored.tree.count()
            );
            if round != 0 {
                times[mode][0].push(prepare);
                times[mode][1].push(serialize);
            }
            indexes[mode] = encoded;
        }
        assert_eq!(output[0], output[1]);
        assert_eq!(
            indexes[0].as_ref().map(|i| i.as_bytes()),
            indexes[1].as_ref().map(|i| i.as_bytes())
        );
    }
    for group in &mut times {
        for metric in group {
            metric.sort_by(f64::total_cmp);
        }
    }
    println!(
        "F10_INDEPENDENT_MEDIAN nodes={} prior_prepare_ms={:.3} new_prepare_ms={:.3} prior_serialize_ms={:.3} new_serialize_ms={:.3}",
        restored.tree.count(),
        times[0][0][3],
        times[1][0][3],
        times[0][1][3],
        times[1][1][3]
    );
}

#[test]
#[ignore = "owned actual cache copy; exact warm proof coverage ordinal merge A/B"]
fn actual_proof_ordinal_merge_ab_benchmark() {
    let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
    let cancel = AtomicBool::new(false);
    let bytes = fs::read(&old).unwrap();
    let data = binary::read_compatible(&bytes, &cancel).unwrap();
    let options = ScanOptions {
        show_hidden: data.show_hidden,
        excluded: data.excluded.clone(),
        max_level: data.max_level,
    };
    let root = data.root.clone();
    drop(data);
    let restored = decode_payload(bytes, &root, &options, &cancel).unwrap();
    let mut mapping = None;
    let mut coverage = None;
    let reference = collect_save_records_with_known(
        &restored.tree,
        restored.partial.as_ref(),
        &restored.state,
        &options,
        Some(&mut mapping),
        Some(&mut coverage),
    );
    let mapping = mapping.expect("actual proof mapping budget");
    let known = reference.known.clone();
    let mut times = [Vec::new(), Vec::new()];
    for round in 0..7 {
        for mode in [round % 2, (round + 1) % 2] {
            let start = Instant::now();
            let result = if mode == 0 {
                mapping.reuse_with_known_using::<false>(
                    &restored.tree,
                    restored.partial.as_ref(),
                    &restored.state,
                    &options,
                    Some(&known),
                )
            } else {
                mapping.reuse_with_known_using::<true>(
                    &restored.tree,
                    restored.partial.as_ref(),
                    &restored.state,
                    &options,
                    Some(&known),
                )
            }
            .unwrap();
            let ms = start.elapsed().as_secs_f64() * 1000.;
            assert_eq!(result.line_count, reference.line_count);
            assert_eq!(result.known.len(), reference.known.len());
            assert_eq!(result.stamps.len(), reference.stamps.len());
            for ((id, stamp), (expected_id, expected_stamp)) in
                result.stamps.iter().zip(&reference.stamps)
            {
                assert_eq!(id, expected_id);
                assert!(std::ptr::eq(*stamp, *expected_stamp));
            }
            times[mode].push(ms);
            println!(
                "PROOF_ORDINAL_AB nodes={} stamps={} round={round} mode={mode} ms={ms:.3}",
                restored.tree.count(),
                reference.stamps.len()
            );
        }
    }
    for group in &mut times {
        group.sort_by(f64::total_cmp);
    }
    println!(
        "PROOF_ORDINAL_MEDIAN nodes={} prior_ms={:.3} merge_ms={:.3} samples={times:?}",
        restored.tree.count(),
        times[0][3],
        times[1][3]
    );
}

#[test]
#[ignore = "actual installed cache copy; compare previous cached writer with bounded proof mapping"]
fn actual_save_mapping_ab_benchmark() {
    let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
    let cancel = AtomicBool::new(false);
    let bytes = fs::read(&old).unwrap();
    let data = binary::read_compatible(&bytes, &cancel).unwrap();
    let options = ScanOptions {
        show_hidden: data.show_hidden,
        excluded: data.excluded.clone(),
        max_level: data.max_level,
    };
    let root = data.root.clone();
    drop(data);
    let mut restored = decode_payload(bytes, &root, &options, &cancel).unwrap();
    let nodes = restored.tree.count();
    let proofs = restored.state.stamps.len();
    let mut mapping = None;
    let start = Instant::now();
    let reference = collect_save_records(
        &restored.tree,
        restored.partial.as_ref(),
        &restored.state,
        &options,
        None,
    );
    let prior_cold_ms = start.elapsed().as_secs_f64() * 1000.;
    let start = Instant::now();
    let warm = collect_save_records(
        &restored.tree,
        restored.partial.as_ref(),
        &restored.state,
        &options,
        Some(&mut mapping),
    );
    let cold_mapping_ms = start.elapsed().as_secs_f64() * 1000.;
    compare_save_records(&reference, &warm);
    println!(
        "F10_MAPPING_COLD prior_ms={prior_cold_ms:.3} mapping_ms={cold_mapping_ms:.3} known_ids={} full_range={} avoided_known_vec_bytes={}",
        reference.known.len(),
        matches!(reference.known, SaveKnown::All(_)),
        if matches!(reference.known, SaveKnown::All(_)) {
            reference.known.len() * std::mem::size_of::<usize>()
        } else {
            0
        }
    );
    drop((reference, warm));
    let cached = mapping.as_ref().unwrap();
    let mapping_bytes = cached.rows.capacity() * std::mem::size_of::<MappedProof>();
    let mut times = [Vec::new(), Vec::new()];
    for round in 0..5 {
        let mut results = [None, None];
        for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            let t = Instant::now();
            results[mode] = Some(collect_save_records(
                &restored.tree,
                restored.partial.as_ref(),
                &restored.state,
                &options,
                if mode == 1 { Some(&mut mapping) } else { None },
            ));
            let ms = t.elapsed().as_secs_f64() * 1000.;
            times[mode].push(ms);
            println!(
                "F10_MAPPING_AB round={round} mode={mode} nodes={nodes} proofs={proofs} map_bytes={mapping_bytes} ms={ms:.3}"
            );
        }
        compare_save_records(results[0].as_ref().unwrap(), results[1].as_ref().unwrap());
    }
    for group in &mut times {
        group.sort_by(f64::total_cmp);
    }
    println!(
        "F10_MAPPING_MEDIAN prior_ms={:.3} reused_ms={:.3}",
        times[0][2], times[1][2]
    );
    // Full disk save, same previous wire page/proof-body caches.
    // Warm both writers first, then change expansion and a proof value
    // each round, without changing its stored key.
    let mut encoders = [
        SaveEncoder {
            disable_mapping: true,
            ..Default::default()
        },
        SaveEncoder::default(),
    ];
    let paths = [
        old.with_extension("baseline.xcd"),
        old.with_extension("mapped.xcd"),
    ];
    let files = paths.each_ref().map(|p| segmented_file(p));
    for mode in 0..2 {
        assert!(!has_snapshot(&paths[mode]));
        save_reusing(
            &restored.tree,
            restored.partial.as_ref(),
            &restored.state,
            &options,
            &paths[mode],
            &mut encoders[mode],
        )
        .unwrap();
    }
    assert_eq!(
        chunks::read(&files[0], &cancel),
        chunks::read(&files[1], &cancel)
    );
    let key_path = restored.state.stamps.keys().next().unwrap().to_path_buf();
    let mut save_times = [Vec::new(), Vec::new()];
    for round in 0..5 {
        restored.tree.items.set_expanded(701 + round, false);
        let mut stamp = restored.state.stamps.get(&key_path).unwrap().clone();
        stamp.parent.modified ^= 1;
        assert!(restored.state.record(key_path.clone(), Some(stamp)));
        let mut payloads = [None, None];
        for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            let t = Instant::now();
            save_reusing(
                &restored.tree,
                restored.partial.as_ref(),
                &restored.state,
                &options,
                &paths[mode],
                &mut encoders[mode],
            )
            .unwrap();
            let ms = t.elapsed().as_secs_f64() * 1000.;
            save_times[mode].push(ms);
            payloads[mode] = Some(chunks::read(&files[mode], &cancel).unwrap());
            println!("F10_MAPPING_SAVE_AB round={round} mode={mode} ms={ms:.3}");
        }
        assert_eq!(payloads[0], payloads[1]);
    }
    for group in &mut save_times {
        group.sort_by(f64::total_cmp);
    }
    println!(
        "F10_MAPPING_SAVE_MEDIAN prior_ms={:.3} reused_ms={:.3}",
        save_times[0][2], save_times[1][2]
    );
    for file in files {
        fs::remove_file(&file).unwrap();
        chunks::remove_parts(&file);
    }
}

#[test]
fn equal_proof_observation_keeps_shared_payload_and_budget() {
    let mut state = State::default();
    let path = PathBuf::from(r"C:\fixture");
    let proof = || Stamp {
        parent: MetadataStamp {
            identity: (1, 2, 3),
            modified: 4,
            attributes: 16,
        },
        children: shared_children::owned(vec![("child".into(), 16)]),
    };
    assert!(state.record(path.clone(), Some(proof())));
    let snapshot = state.clone();
    let bytes = state.estimated_bytes();
    assert!(!state.record(path.clone(), Some(proof())));
    assert!(Arc::ptr_eq(
        &state.stamps.get(&path).unwrap().children,
        &snapshot.stamps.get(&path).unwrap().children
    ));
    assert_eq!(state.estimated_bytes(), bytes);
    assert!(state.record(path.clone(), None));
    assert!(!state.record(path.clone(), None));
    assert_eq!(state.estimated_bytes(), 0);
}

#[test]
fn proof_memory_caps_drop_old_proof_and_recover_accounting_on_removal() {
    let proof = |capacity| {
        let mut name = String::with_capacity(capacity);
        name.push('x');
        Stamp {
            parent: MetadataStamp {
                identity: (1, 2, 3),
                modified: 4,
                attributes: 0x10,
            },
            children: Arc::new(vec![(name, 0x10)]),
        }
    };
    let mut state = State::default();
    let max = MAX_PROOF_BYTES / (7 * 1024 * 1024);
    let paths: Vec<_> = (0..=max)
        .map(|i| PathBuf::from(format!(r"C:\owned-proof-{i}")))
        .collect();
    for path in &paths {
        state.record(path.clone(), Some(proof(7 * 1024 * 1024)));
    }
    assert_eq!(state.stamps.len(), max);
    assert!(state.estimated_bytes() <= MAX_PROOF_BYTES);
    assert!(!state.stamps.contains_key(&paths[max]));
    state.record(paths[0].clone(), None);
    state.record(paths[max].clone(), Some(proof(7 * 1024 * 1024)));
    assert!(state.stamps.contains_key(&paths[max]));
    state.record(paths[max].clone(), Some(proof(MAX_STAMP_BYTES + 1)));
    assert!(
        !state.stamps.contains_key(&paths[max]),
        "oversize replacement retained an obsolete proof"
    );
    let clone = state.clone();
    assert_eq!(
        clone.estimated_bytes(),
        clone
            .stamps
            .iter()
            .map(|(p, s)| stamp_bytes(p, s))
            .sum::<usize>()
    );
    assert_eq!(clone.estimated_bytes(), state.estimated_bytes());
    for (path, stamp) in state.stamps.iter() {
        assert!(Arc::ptr_eq(
            &stamp.children,
            &clone.stamps.get(path).unwrap().children
        ));
    }
    for path in &paths {
        state.record(path.clone(), None);
    }
    assert_eq!(state.estimated_bytes(), 0);
}

#[test]
fn seekable_preview_reads_selected_branch_and_rejects_stale_or_corrupt_index() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    let mut lines = vec![(true, 0, root.to_string_lossy().into_owned())];
    for branch in 0..96 {
        lines.push((true, 1, format!("branch-{branch:04}")));
        for i in 0..700 {
            lines.push((false, 2, format!("folder-{i:05}-{}", "x".repeat(24))));
        }
    }
    lines.push((true, 1, "z-target".into()));
    lines.push((true, 2, "nested".into()));
    lines.push((true, 3, "alpha".into()));
    lines.push((false, 3, "beta".into()));
    let tree = Tree::from_cache_lines(lines).unwrap();
    let state = State::begin(root, &cancel);
    assert!(state.root_identity.is_some());
    save(&tree, None, &state, &options, &fixture.legacy).unwrap();
    let manifest = file(&fixture.legacy);
    let index_path = manifest
        .with_extension("coverage-v5.parts")
        .join("topology.idx");
    let reference_path = index_path.with_file_name("topology.ref");
    let before = fs::read(&index_path).unwrap();
    let old_reference = fs::read(&reference_path).unwrap();
    let target = root.join("z-target").join("nested");
    let preview = cached_path_preview(&fixture.legacy, root, &target, &options, &cancel).unwrap();
    assert_eq!(preview.count(), 5);
    let selected = preview.find_path(&target.to_string_lossy()).unwrap();
    assert_eq!(
        preview
            .children(selected)
            .map(|id| preview.items[id].name.as_ref())
            .collect::<Vec<_>>(),
        ["alpha", "beta"]
    );
    assert!(
        preview
            .find_path(&root.join("branch-0095").to_string_lossy())
            .is_none()
    );
    let full = decode_snapshot(&fixture.legacy, root, &options, &cancel).unwrap();
    assert_eq!(full.tree.to_lines(), tree.to_lines());
    let modified = fs::metadata(&index_path).unwrap().modified().unwrap();
    save(&tree, None, &state, &options, &fixture.legacy).unwrap();
    assert_eq!(fs::read(&index_path).unwrap(), before);
    assert_eq!(
        fs::metadata(&index_path).unwrap().modified().unwrap(),
        modified
    );
    let mut changed = tree.clone();
    changed.items.set_expanded(changed.root.unwrap(), false);
    save(&changed, None, &state, &options, &fixture.legacy).unwrap();
    let current = fs::read(&index_path).unwrap();
    let current_reference = fs::read(&reference_path).unwrap();
    // Expansion-only changes preserve every topology record offset.
    // Only the small generation reference is rewritten.
    assert_eq!(current, before);
    assert_eq!(
        fs::metadata(&index_path).unwrap().modified().unwrap(),
        modified
    );
    assert_ne!(old_reference, current_reference);
    fs::write(&reference_path, old_reference).unwrap();
    assert!(cached_path_preview(&fixture.legacy, root, &target, &options, &cancel).is_none());
    assert!(decode_snapshot(&fixture.legacy, root, &options, &cancel).is_some());
    fs::write(&reference_path, current_reference).unwrap();
    let mut corrupt = current.clone();
    corrupt[60] ^= 1;
    fs::write(&index_path, &corrupt).unwrap();
    assert!(cached_path_preview(&fixture.legacy, root, &target, &options, &cancel).is_none());
    fs::write(&index_path, current).unwrap();
    cancel.store(true, Ordering::Relaxed);
    assert!(cached_path_preview(&fixture.legacy, root, &target, &options, &cancel).is_none());
    cancel.store(false, Ordering::Relaxed);
    let bytes = fs::read(&manifest).unwrap();
    let first_part = bytes[24..56]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
        + ".part";
    let first_path = manifest
        .with_extension("coverage-v5.parts")
        .join(first_part);
    let mut bad_part = fs::read(&first_path).unwrap();
    bad_part[0] ^= 1;
    fs::write(first_path, bad_part).unwrap();
    assert!(cached_path_preview(&fixture.legacy, root, &target, &options, &cancel).is_none());
    assert!(decode_snapshot(&fixture.legacy, root, &options, &cancel).is_none());
}

#[test]
#[ignore = "actual cache copy: compare old two-hash and new prehashed proof work lists"]
fn actual_cache_prehashed_audit_ab_benchmark() {
    use std::hash::BuildHasher;
    let file = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
    let cancel = AtomicBool::new(false);
    let bytes = fs::read(&file).unwrap();
    let validated = bytes.starts_with(binary::MAGIC);
    let mut data = binary::read_compatible(&bytes, &cancel).unwrap();
    drop(bytes);
    let root = data.root.clone();
    let options = ScanOptions {
        show_hidden: data.show_hidden,
        excluded: data.excluded.clone(),
        max_level: data.max_level,
    };
    let (tree, identity) = validate_topology(&mut data, &root, &options, &cancel).unwrap();
    let restored = finish_decoded(data, tree, identity, &root, validated, &cancel).unwrap();
    let tree = &restored.tree;
    let state = &restored.state;
    let partial = restored.partial.as_ref();
    // Recreate the previous standard-library COW table with its
    // independent per-shard hasher, sharing the exact same keys.
    let hash = std::collections::hash_map::RandomState::new();
    let mut old: Vec<std::collections::HashMap<Arc<Path>, Stamp>> =
        (0..128).map(|_| std::collections::HashMap::new()).collect();
    for (path, stamp) in state.stamps.iter() {
        let (key, known) = state.stamps.audit_key(path);
        assert!(known);
        old[hash.hash_one(path) as usize & 127].insert(key, stamp.clone());
    }
    let reference = || {
        let mut paths = Vec::new();
        tree.visit_paths(tree.root.unwrap(), |i, path| {
            if tree.items[i].level < 99
                && partial.map_or_else(
                    || {
                        options
                            .max_level
                            .is_none_or(|d| d == 0 || tree.items[i].level < d)
                    },
                    |known| known.contains(&i),
                )
            {
                let (key, has_proof) = match old[hash.hash_one(path) as usize & 127]
                    .get_key_value(path)
                {
                    Some((key, _)) if key.as_os_str() == path.as_os_str() => (key.clone(), true),
                    Some(_) => (Arc::from(path), true),
                    None => (Arc::from(path), false),
                };
                paths.push((
                    i,
                    AuditPath {
                        path: key,
                        has_proof,
                    },
                ));
            }
            true
        });
        paths
    };
    let optimized =
        || collect_covered_paths(tree, partial, state, &options, None, &cancel).unwrap();
    let mut old_times = Vec::new();
    let mut new_times = Vec::new();
    for round in 0..5 {
        let measure = |f: &dyn Fn() -> Vec<(usize, AuditPath)>| {
            let start = Instant::now();
            let result = f();
            (result, start.elapsed().as_secs_f64() * 1000.)
        };
        let ((a, ams), (b, bms)) = if round % 2 == 0 {
            (measure(&reference), measure(&optimized))
        } else {
            let b = measure(&optimized);
            (measure(&reference), b)
        };
        assert_eq!(a.len(), b.len());
        for ((ai, ap), (bi, bp)) in a.iter().zip(&b) {
            assert_eq!(ai, bi);
            assert_eq!(ap.path.as_os_str(), bp.path.as_os_str());
            assert_eq!(ap.has_proof, bp.has_proof);
            if ap.has_proof {
                assert!(Arc::ptr_eq(&ap.path, &bp.path));
            }
        }
        old_times.push(ams);
        new_times.push(bms);
        eprintln!(
            "F10_PREHASH_AB round={round} paths={} old_ms={ams:.3} new_ms={bms:.3}",
            a.len()
        );
    }
    old_times.sort_by(f64::total_cmp);
    new_times.sort_by(f64::total_cmp);
    eprintln!(
        "F10_PREHASH_MEDIAN old_ms={:.3} new_ms={:.3}",
        old_times[2], new_times[2]
    );
}

#[test]
#[ignore = "isolated actual-cache audit work-list allocation measurement"]
fn actual_cache_audit_path_allocation_benchmark() {
    let file = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
    let cancel = AtomicBool::new(false);
    let bytes = fs::read(&file).unwrap();
    let validated = bytes.starts_with(binary::MAGIC);
    let mut data = binary::read_compatible(&bytes, &cancel).unwrap();
    drop(bytes);
    let root = data.root.clone();
    let options = ScanOptions {
        show_hidden: data.show_hidden,
        excluded: data.excluded.clone(),
        max_level: data.max_level,
    };
    let (tree, identity) = validate_topology(&mut data, &root, &options, &cancel).unwrap();
    let restored = finish_decoded(data, tree, identity, &root, validated, &cancel).unwrap();
    let tree = &restored.tree;
    let state = &restored.state;
    let partial = restored.partial.as_ref();
    let mode = std::env::var("NDR_F10_AUDIT_MODE").unwrap();
    let memory = || {
        use windows_sys::Win32::System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
            Threading::GetCurrentProcess,
        };
        let mut m = PROCESS_MEMORY_COUNTERS_EX::default();
        m.cb = std::mem::size_of_val(&m) as u32;
        assert_ne!(
            unsafe {
                K32GetProcessMemoryInfo(
                    GetCurrentProcess(),
                    (&mut m as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
                    m.cb,
                )
            },
            0
        );
        (m.PrivateUsage, m.WorkingSetSize)
    };
    let before = memory();
    let started = Instant::now();
    if mode == "copy" {
        let mut paths = Vec::new();
        tree.visit_paths(tree.root.unwrap(), |i, path| {
            if tree.items[i].level < 99
                && partial.map_or_else(
                    || {
                        options
                            .max_level
                            .is_none_or(|d| d == 0 || tree.items[i].level < d)
                    },
                    |known| known.contains(&i),
                )
            {
                paths.push((i, path.to_owned()));
            }
            true
        });
        let proofs = paths
            .iter()
            .filter(|(_, p)| state.stamps.contains_key(p))
            .count();
        let ms = started.elapsed().as_secs_f64() * 1000.;
        let retained = paths.capacity() * std::mem::size_of::<(usize, PathBuf)>()
            + paths.iter().map(|(_, p)| p.capacity()).sum::<usize>();
        let after = memory();
        eprintln!(
            "F10_AUDIT_ALLOC mode=copy paths={} proofs={proofs} list_bytes={retained} private_delta={} working_delta={} elapsed_ms={ms:.3}",
            paths.len(),
            after.0 as i64 - before.0 as i64,
            after.1 as i64 - before.1 as i64
        );
        std::hint::black_box(paths);
    } else {
        assert_eq!(mode, "shared");
        let paths = collect_covered_paths(tree, partial, state, &options, None, &cancel).unwrap();
        let proofs = paths.iter().filter(|(_, p)| p.has_proof).count();
        let ms = started.elapsed().as_secs_f64() * 1000.;
        let reused = paths
            .iter()
            .filter(|(_, p)| Arc::strong_count(&p.path) > 1)
            .count();
        let retained = paths.capacity() * std::mem::size_of::<(usize, AuditPath)>()
            + paths
                .iter()
                .filter(|(_, p)| Arc::strong_count(&p.path) == 1)
                .map(|(_, p)| p.path.as_os_str().len() + 2 * std::mem::size_of::<usize>())
                .sum::<usize>();
        let after = memory();
        eprintln!(
            "F10_AUDIT_ALLOC mode=shared paths={} proofs={proofs} reused={reused} list_bytes={retained} private_delta={} working_delta={} elapsed_ms={ms:.3}",
            paths.len(),
            after.0 as i64 - before.0 as i64,
            after.1 as i64 - before.1 as i64
        );
        std::hint::black_box(paths);
    }
}

#[test]
#[ignore = "owned copy of an actual v3/v4 cache; NDR_F10_QA_COVERAGE points to the copy"]
fn selected_path_projection_actual_cache_benchmark() {
    let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("cache copy"));
    let cancel = AtomicBool::new(false);
    let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
    let options = ScanOptions {
        show_hidden: data.show_hidden,
        excluded: data.excluded.clone(),
        max_level: data.max_level,
    };
    let root = data.root.clone();
    let restored = decode_payload(fs::read(&old).unwrap(), &root, &options, &cancel).unwrap();
    let file = old.with_extension("coverage-v5");
    assert!(!file.exists());
    let started = Instant::now();
    save(
        &restored.tree,
        restored.partial.as_ref(),
        &restored.state,
        &options,
        &old,
    )
    .unwrap();
    let save_ms = started.elapsed().as_secs_f64() * 1000.0;
    let mut encoder = SaveEncoder::default();
    save_reusing(
        &restored.tree,
        restored.partial.as_ref(),
        &restored.state,
        &options,
        &old,
        &mut encoder,
    )
    .unwrap();
    let manifest_before = fs::read(&file).unwrap();
    for round in 0..3 {
        let plain = || {
            let t = Instant::now();
            save(
                &restored.tree,
                restored.partial.as_ref(),
                &restored.state,
                &options,
                &old,
            )
            .unwrap();
            t.elapsed().as_secs_f64() * 1000.
        };
        let mut memo = || {
            let t = Instant::now();
            save_reusing(
                &restored.tree,
                restored.partial.as_ref(),
                &restored.state,
                &options,
                &old,
                &mut encoder,
            )
            .unwrap();
            t.elapsed().as_secs_f64() * 1000.
        };
        let (plain_ms, memo_ms) = if round % 2 == 0 {
            (plain(), memo())
        } else {
            let m = memo();
            (plain(), m)
        };
        assert_eq!(fs::read(&file).unwrap(), manifest_before);
        eprintln!(
            "F10_WIRE_SAVE_AB round={round} reference_ms={plain_ms:.3} cached_ms={memo_ms:.3}"
        );
    }
    let nodes = restored.tree.count();
    let candidate = (0..restored.tree.items.len())
        .rev()
        .find(|&id| {
            let item = &restored.tree.items[id];
            item.level >= 2
                && item.child.is_some()
                && restored.tree.children(id).take(32).count() < 32
        })
        .unwrap();
    let target = PathBuf::from(restored.tree.full_path(candidate));
    let expected = restored
        .tree
        .children(candidate)
        .map(|id| restored.tree.items[id].name.clone())
        .collect::<Vec<_>>();
    for _ in 0..3 {
        let start = Instant::now();
        let preview = cached_path_preview(&old, &root, &target, &options, &cancel).unwrap();
        let partial_ms = start.elapsed().as_secs_f64() * 1000.;
        let selected = preview.find_path(&target.to_string_lossy()).unwrap();
        assert_eq!(
            preview
                .children(selected)
                .map(|id| preview.items[id].name.clone())
                .collect::<Vec<_>>(),
            expected
        );
        let start = Instant::now();
        let mut hint_ms = 0.;
        let full = binary::read_segmented(
            &file,
            &root,
            &options,
            &cancel,
            Some(&mut |hint| {
                hint_ms = start.elapsed().as_secs_f64() * 1000.;
                assert_eq!(hint.count(), nodes);
            }),
        )
        .unwrap();
        assert_eq!(full.tree.count(), nodes);
        eprintln!(
            "F10_PATH_PROJECTION nodes={nodes} preview_nodes={} partial_ms={partial_ms:.3} full_hint_ms={hint_ms:.3} full_decode_ms={:.3} indexed_save_ms={save_ms:.3} index_bytes={}",
            preview.count(),
            start.elapsed().as_secs_f64() * 1000.,
            fs::metadata(
                file.with_extension("coverage-v5.parts")
                    .join("topology.idx")
            )
            .unwrap()
            .len()
        );
    }
    fs::remove_file(&file).unwrap();
    chunks::remove_parts(&file);
}

#[test]
fn segmented_stream_hint_is_unverified_until_complete_tail_admission() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let cancel = AtomicBool::new(false);
    let options = ScanOptions::default();
    let mut lines = vec![(true, 0, root.to_string_lossy().into_owned())];
    for i in 0..17_000 {
        lines.push((true, 1, format!("folder-{i:06}")));
    }
    let tree = Tree::from_owned_lines(lines).unwrap();
    let mut state = State::begin(root, &cancel);
    assert!(state.root_identity.is_some());
    // A large proof tail makes this a true split read, without creating
    // thousands of physical directories. This is an admission-only test.
    for i in 0..16_000 {
        state.record(
            root.join(format!("folder-{i:06}")),
            Some(Stamp {
                parent: MetadataStamp {
                    identity: (1, i, 3),
                    modified: 4,
                    attributes: 16,
                },
                children: shared_children::owned(vec![(
                    format!("child-{i:06}-{}", "x".repeat(96)),
                    16,
                )]),
            }),
        );
    }
    save(&tree, None, &state, &options, &fixture.legacy).unwrap();
    let file = file(&fixture.legacy);
    assert!(chunks::is_manifest(&file));
    let mut hinted = 0;
    let restored = binary::read_segmented(
        &file,
        root,
        &options,
        &cancel,
        Some(&mut |hint| {
            hinted += 1;
            assert_eq!(hint.count(), 17_001);
        }),
    )
    .unwrap();
    assert_eq!(hinted, 1);
    assert_eq!(restored.tree.to_lines(), tree.to_lines());
    assert_eq!(restored.state.stamps.len(), state.stamps.len());
    let mut part_paths = fs::read_dir(file.with_extension("coverage-v5.parts"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "part"))
        .collect::<Vec<_>>();
    assert!(part_paths.len() > 2);
    // Corrupt the final manifest-listed part, not an arbitrary chunk.
    let manifest = fs::read(&file).unwrap();
    let last = manifest.len() - 4 - 32;
    let name = manifest[last..last + 32]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
        + ".part";
    let tail = file.with_extension("coverage-v5.parts").join(name);
    assert!(part_paths.contains(&tail));
    let mut bytes = fs::read(&tail).unwrap();
    bytes[0] ^= 1;
    fs::write(&tail, bytes).unwrap();
    hinted = 0;
    assert!(
        binary::read_segmented(
            &file,
            root,
            &options,
            &cancel,
            Some(&mut |_| { hinted += 1 })
        )
        .is_none()
    );
    assert_eq!(hinted, 1, "valid topology must precede damaged proof tail");
    assert!(decode_snapshot(&fixture.legacy, root, &options, &cancel).is_none());
    part_paths.clear();
}

#[test]
#[ignore = "owned actual cache copy; dense coverage restore, clone and save compatibility"]
fn actual_partial_coverage_storage_contract() {
    let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
    let cancel = AtomicBool::new(false);
    let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
    let source_complete = data.complete;
    let options = ScanOptions {
        show_hidden: data.show_hidden,
        excluded: data.excluded.clone(),
        max_level: data.max_level,
    };
    let root = data.root.clone();
    let expected: HashSet<_> = data.known.iter().copied().collect();
    let file = old.with_extension("coverage-v5");
    assert!(!file.exists());
    chunks::save(&file, |out| {
        binary::write(out, &binary::view(&data), MAX_BYTES)
    })
    .unwrap();
    let before = chunks::read(&file, &cancel).unwrap();
    drop(data);
    let restored = binary::read_segmented(&file, &root, &options, &cancel, None).unwrap();
    if source_complete {
        // A complete depth-bounded or unlimited source deliberately
        // has no retained partial set. Do not manufacture a claimed
        // memory saving for that case.
        assert!(restored.partial.is_none());
        save(&restored.tree, None, &restored.state, &options, &old).unwrap();
        assert_eq!(chunks::read(&file, &cancel).unwrap(), before);
        let reload = binary::read_segmented(&file, &root, &options, &cancel, None).unwrap();
        assert_eq!(reload.tree.to_lines(), restored.tree.to_lines());
        assert!(reload.partial.is_none());
        assert_eq!(reload.state.stamps.len(), restored.state.stamps.len());
        for (p, stamp) in restored.state.stamps.iter() {
            assert_eq!(reload.state.stamps.get(p), Some(stamp));
        }
        println!(
            "ACTUAL_COVERAGE_COMPLETE nodes={} known={} retained_partial_bytes=0 payload_equal=true",
            restored.tree.count(),
            expected.len()
        );
        fs::remove_file(&file).unwrap();
        chunks::remove_parts(&file);
        return;
    }
    let known = restored.partial.as_ref().unwrap();
    assert_eq!(known.len(), expected.len());
    assert_eq!(known.iter().collect::<HashSet<_>>(), expected);
    let reference_budget = expected.capacity() * 2 * std::mem::size_of::<usize>();
    let compact_budget = known.estimated_bytes();
    let mut clone_times = [Vec::new(), Vec::new()];
    let mut lookup_times = [Vec::new(), Vec::new()];
    for round in 0..5 {
        for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            let start = Instant::now();
            if mode == 0 {
                let snapshots: Vec<_> = (0..16).map(|_| expected.clone()).collect();
                assert!(snapshots.iter().all(|s| s.len() == known.len()));
                std::hint::black_box(&snapshots);
            } else {
                let snapshots: Vec<_> = (0..16).map(|_| known.clone()).collect();
                assert!(snapshots.iter().all(|s| s.len() == known.len()));
                std::hint::black_box(&snapshots);
            }
            clone_times[mode].push(start.elapsed().as_secs_f64() * 1000.);
            let start = Instant::now();
            let count = (0..restored.tree.items.len())
                .filter(|i| {
                    if mode == 0 {
                        expected.contains(i)
                    } else {
                        known.contains(i)
                    }
                })
                .count();
            lookup_times[mode].push(start.elapsed().as_secs_f64() * 1000.);
            assert_eq!(count, expected.len());
        }
    }
    for group in clone_times.iter_mut().chain(lookup_times.iter_mut()) {
        group.sort_by(f64::total_cmp);
    }
    let snapshot = known.clone();
    let mut changed = snapshot.clone();
    let existing = changed.iter().next().unwrap();
    assert!(changed.remove(&existing));
    assert!(snapshot.contains(&existing));
    assert!(changed.insert(existing));
    assert_eq!(changed, snapshot);
    // Persist the actual restored model through the same production
    // save path and require the exact logical v4 payload bytes. No
    // live filesystem enumeration or proof policy changes.
    save(
        &restored.tree,
        restored.partial.as_ref(),
        &restored.state,
        &options,
        &old,
    )
    .unwrap();
    let after = chunks::read(&file, &cancel).unwrap();
    assert_eq!(after, before);
    let reload = binary::read_segmented(&file, &root, &options, &cancel, None).unwrap();
    assert_eq!(reload.tree.to_lines(), restored.tree.to_lines());
    assert_eq!(reload.partial, restored.partial);
    assert_eq!(reload.state.stamps.len(), restored.state.stamps.len());
    for (p, stamp) in restored.state.stamps.iter() {
        assert_eq!(reload.state.stamps.get(p), Some(stamp));
    }
    println!(
        "ACTUAL_COVERAGE nodes={} known={} prior_budget={reference_budget} compact_budget={compact_budget} clone16_prior_ms={:.3} clone16_compact_ms={:.3} lookup_prior_ms={:.3} lookup_compact_ms={:.3} payload_equal=true",
        restored.tree.count(),
        known.len(),
        clone_times[0][2],
        clone_times[1][2],
        lookup_times[0][2],
        lookup_times[1][2]
    );
    fs::remove_file(&file).unwrap();
    chunks::remove_parts(&file);
}

#[test]
#[ignore = "owned actual cache copy; cold name index variants with identical ordered postings"]
fn actual_cache_cold_name_index_ab_benchmark() {
    let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
    let cancel = AtomicBool::new(false);
    let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
    let tree = Tree::from_cache_lines(data.lines).unwrap();
    folder_tree::NameIndex::benchmark_cold_build_ab(&tree);
}

#[test]
#[ignore = "owned actual cache copy; same decoded records for fresh page restoration A/B"]
fn actual_cache_fresh_page_restore_ab_benchmark() {
    let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
    let cancel = AtomicBool::new(false);
    let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
    let records: Vec<(bool, usize, Arc<str>)> = data
        .lines
        .into_iter()
        .map(|(expanded, level, name)| (expanded, level, Arc::from(name)))
        .collect();
    let nodes = records.len();
    let mut times = [Vec::new(), Vec::new()];
    for round in 0..5 {
        let mut trees = [None, None];
        for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            let start = Instant::now();
            let records = records.iter().cloned().map(Some);
            let tree = if mode == 0 {
                Tree::from_cache_iter_shared_for_test(records, nodes)
            } else {
                Tree::from_cache_iter(records, nodes)
            }
            .unwrap();
            let ms = start.elapsed().as_secs_f64() * 1000.;
            times[mode].push(ms);
            println!(
                "ACTUAL_FRESH_RESTORE nodes={nodes} mode={mode} round={round} ms={ms:.3} resident={}",
                tree.estimated_bytes()
            );
            trees[mode] = Some(tree);
        }
        let a = trees[0].as_ref().unwrap();
        let b = trees[1].as_ref().unwrap();
        assert!(a.same_membership(b));
        assert_eq!(a.items, b.items);
        assert_eq!(a.row_starts, b.row_starts);
        assert_eq!(a.last, b.last);
        assert_eq!(a.max_level, b.max_level);
        assert!(b.estimated_bytes() <= a.estimated_bytes());
    }
    for group in &mut times {
        group.sort_by(f64::total_cmp);
    }
    println!(
        "ACTUAL_FRESH_RESTORE_MEDIAN nodes={nodes} shared_ms={:.3} fresh_ms={:.3}",
        times[0][2], times[1][2]
    );
}

#[test]
#[ignore = "owned actual cache copy; prior versus optimized segmented proof restoration"]
fn segmented_proof_restore_actual_ab_benchmark() {
    segmented_proof_restore_actual_ab(false);
}

#[test]
#[ignore = "owned actual cache copy; redundant proof path validation A/B"]
fn segmented_admitted_path_restore_actual_ab_benchmark() {
    segmented_proof_restore_actual_ab(true);
}

fn segmented_proof_restore_actual_ab(admitted: bool) {
    let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
    let cancel = AtomicBool::new(false);
    let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
    let options = ScanOptions {
        show_hidden: data.show_hidden,
        excluded: data.excluded.clone(),
        max_level: data.max_level,
    };
    let root = data.root.clone();
    let nodes = data.lines.len();
    let proofs = data.stamps.len();
    let known = data.known.len();
    let file = old.with_extension("coverage-v5");
    assert!(!file.exists());
    chunks::save(&file, |w| binary::write(w, &binary::view(&data), MAX_BYTES)).unwrap();
    drop(data);
    let mut times = [Vec::new(), Vec::new()];
    let mut hints = [Vec::new(), Vec::new()];
    for round in 0..5 {
        let mut results = [None, None];
        for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            let t = Instant::now();
            let mut hint_ms = 0.;
            results[mode] = binary::with_legacy_proof_restore(!admitted && mode == 0, || {
                binary::with_rechecked_proof_path(admitted && mode == 0, || {
                    binary::read_segmented(
                        &file,
                        &root,
                        &options,
                        &cancel,
                        Some(&mut |tree| {
                            hint_ms = t.elapsed().as_secs_f64() * 1000.;
                            assert_eq!(tree.count(), nodes);
                        }),
                    )
                })
            });
            let ms = t.elapsed().as_secs_f64() * 1000.;
            times[mode].push(ms);
            hints[mode].push(hint_ms);
            let restored = results[mode].as_ref().unwrap();
            assert_eq!(restored.tree.count(), nodes);
            assert_eq!(restored.state.stamps.len(), proofs);
            println!(
                "F10_PROOF_RESTORE_AB admitted={admitted} round={round} mode={mode} nodes={nodes} proofs={proofs} known={known} hint_ms={hint_ms:.3} total_ms={ms:.3} retained_proof_budget={} table_capacity={}",
                restored.state.estimated_bytes(),
                restored.state.stamps.capacity()
            );
        }
        let a = results[0].take().unwrap();
        let b = results[1].take().unwrap();
        assert_eq!(a.tree.to_lines(), b.tree.to_lines());
        assert_eq!(a.partial, b.partial);
        assert_eq!(a.state.root_identity, b.state.root_identity);
        assert_eq!(a.state.cursor, b.state.cursor);
        assert_eq!(a.state.estimated_bytes(), b.state.estimated_bytes());
        for (path, stamp) in a.state.stamps.iter() {
            assert_eq!(b.state.stamps.get(path), Some(stamp));
        }
    }
    for group in times.iter_mut().chain(hints.iter_mut()) {
        group.sort_by(f64::total_cmp);
    }
    println!(
        "F10_PROOF_RESTORE_MEDIAN admitted={admitted} prior_ms={:.3} optimized_ms={:.3} prior_hint_ms={:.3} optimized_hint_ms={:.3} prior_coverage_bytes={} compact_coverage_bytes={}",
        times[0][2],
        times[1][2],
        hints[0][2],
        hints[1][2],
        known * std::mem::size_of::<usize>(),
        nodes.div_ceil(64) * 8
    );
    fs::remove_file(&file).unwrap();
    chunks::remove_parts(&file);
}

#[test]
#[ignore = "owned copy of an actual v3/v4 cache; NDR_F10_QA_COVERAGE points to the copy"]
fn segmented_stream_actual_cache_benchmark() {
    let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("cache copy"));
    let cancel = AtomicBool::new(false);
    let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
    let options = ScanOptions {
        show_hidden: data.show_hidden,
        excluded: data.excluded.clone(),
        max_level: data.max_level,
    };
    let root = data.root.clone();
    let nodes = data.lines.len();
    let proofs = data.stamps.len();
    let file = old.with_extension("coverage-v5");
    assert!(!file.exists());
    chunks::save(&file, |w| binary::write(w, &binary::view(&data), MAX_BYTES)).unwrap();
    drop(data);
    for i in 0..3 {
        let reference = || {
            let t = Instant::now();
            let data = decode_payload(
                chunks::read(&file, &cancel).unwrap(),
                &root,
                &options,
                &cancel,
            )
            .unwrap();
            (data, t.elapsed().as_secs_f64() * 1000.)
        };
        let streaming = || {
            let t = Instant::now();
            let mut hint_ms = 0.;
            let data = binary::read_segmented(
                &file,
                &root,
                &options,
                &cancel,
                Some(&mut |hint| {
                    hint_ms = t.elapsed().as_secs_f64() * 1000.;
                    assert_eq!(hint.count(), nodes);
                }),
            )
            .unwrap();
            (data, t.elapsed().as_secs_f64() * 1000., hint_ms)
        };
        let (a, b) = if i % 2 == 0 {
            (reference(), streaming())
        } else {
            let b = streaming();
            (reference(), b)
        };
        assert_eq!(a.0.tree.to_lines(), b.0.tree.to_lines());
        assert_eq!(a.0.partial, b.0.partial);
        assert_eq!(a.0.state.stamps.len(), proofs);
        assert_eq!(b.0.state.stamps.len(), proofs);
        eprintln!(
            "F10_STREAM_AB nodes={nodes} proofs={proofs} reference_ms={:.3} stream_total_ms={:.3} hint_ms={:.3}",
            a.1, b.1, b.2
        );
    }
    fs::remove_file(&file).unwrap();
    chunks::remove_parts(&file);
}

#[test]
#[ignore = "owned actual cache copy; compare native row table encoding with final projection wire reuse"]
fn actual_projection_wire_reuse_ab_benchmark() {
    let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
    let cancel = AtomicBool::new(false);
    let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
    projection::benchmark_wire_reuse(&data.lines);
}

#[test]
#[ignore = "owned actual cache copy; compare regular chunking with authenticated prior-part reuse"]
fn actual_direct_part_reuse_ab_benchmark() {
    let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("owned cache copy"));
    let cancel = AtomicBool::new(false);
    let mut data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
    let nodes = data.lines.len();
    let proof_count = data.stamps.len();
    let paths = [
        old.with_extension("prior.coverage-v5"),
        old.with_extension("direct.coverage-v5"),
    ];
    assert!(paths.iter().all(|p| !p.exists()));
    let mut times: [[Vec<f64>; 2]; 2] =
        std::array::from_fn(|_| std::array::from_fn(|_| Vec::new()));
    // Initial generation, then alternating proof-only changes and no-op
    // saves. Generate the exact logical bytes outside the timed region.
    for round in 0..15 {
        if round > 0 && round % 2 == 0 {
            let middle = proof_count / 2;
            data.stamps[middle].1.parent.modified ^= 1;
        }
        let mut payload = Vec::new();
        binary::write(&mut payload, &binary::view(&data), MAX_BYTES).unwrap();
        let mut results = [None, None];
        for mode in if (round / 2) % 2 == 0 { [0, 1] } else { [1, 0] } {
            let t = Instant::now();
            let written = chunks::save_indexed_using(
                &paths[mode],
                |w| {
                    for part in payload.chunks(64 * 1024) {
                        w.write_all(part)?;
                    }
                    Ok(None)
                },
                mode == 1,
            )
            .unwrap();
            let ms = t.elapsed().as_secs_f64() * 1000.;
            if round != 0 {
                times[mode][round % 2].push(ms);
            }
            println!(
                "F10_DIRECT_PART_AB nodes={nodes} round={round} mode={mode} ms={ms:.3} new_bytes={} reused={}/{} direct={}",
                written.bytes, written.reused, written.parts, written.direct_reused
            );
            assert_eq!(chunks::read(&paths[mode], &cancel).unwrap(), payload);
            results[mode] = Some(written);
        }
        let a = results[0].as_ref().unwrap();
        let b = results[1].as_ref().unwrap();
        assert_eq!(
            (a.bytes, a.reused, a.parts, a.manifest_changed),
            (b.bytes, b.reused, b.parts, b.manifest_changed)
        );
        assert_eq!(fs::read(&paths[0]).unwrap(), fs::read(&paths[1]).unwrap());
        if round > 0 && round % 2 != 0 {
            assert_eq!(b.direct_reused, b.parts - 1);
            assert_eq!(b.bytes, 0);
        }
    }
    for metrics in &mut times {
        for values in metrics {
            values.sort_by(f64::total_cmp);
        }
    }
    println!(
        "F10_DIRECT_PART_MEDIAN nodes={nodes} proofs={proof_count} prior_delta_ms={:.3} new_delta_ms={:.3} prior_noop_ms={:.3} new_noop_ms={:.3}",
        times[0][0][3], times[1][0][3], times[0][1][3], times[1][1][3]
    );
    for path in paths {
        fs::remove_file(&path).unwrap();
        chunks::remove_parts(&path);
    }
}

#[test]
#[ignore = "owned copy of an actual v3/v4 cache; NDR_F10_QA_COVERAGE points to the copy"]
fn segmented_actual_cache_delta_benchmark() {
    let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("cache copy"));
    let cancel = AtomicBool::new(false);
    let data = binary::read_compatible(&fs::read(&old).unwrap(), &cancel).unwrap();
    let options = ScanOptions {
        show_hidden: data.show_hidden,
        excluded: data.excluded.clone(),
        max_level: data.max_level,
    };
    let root = data.root.clone();
    let nodes = data.lines.len();
    let proofs = data.stamps.len();
    let mut view = binary::view(&data);
    let path = old.with_extension("coverage-v5");
    assert!(!path.exists());
    let t = Instant::now();
    let first = chunks::save(&path, |w| binary::write(w, &view, MAX_BYTES)).unwrap();
    let first_ms = t.elapsed().as_secs_f64() * 1000.;
    let bytes = chunks::read(&path, &cancel).unwrap();
    let decoded = decode_payload(bytes.clone(), &root, &options, &cancel).unwrap();
    assert_eq!(decoded.tree.count(), nodes);
    assert_eq!(decoded.state.stamps.len(), proofs);
    let t = Instant::now();
    let noop = chunks::save(&path, |w| binary::write(w, &view, MAX_BYTES)).unwrap();
    let noop_ms = t.elapsed().as_secs_f64() * 1000.;
    assert_eq!(noop.bytes, 0);
    assert!(!noop.manifest_changed);
    assert_eq!(noop.reused, first.parts);
    let middle = view.lines.len() / 2;
    view.lines[middle].0 = !view.lines[middle].0;
    let t = Instant::now();
    let delta = chunks::save(&path, |w| binary::write(w, &view, MAX_BYTES)).unwrap();
    let delta_ms = t.elapsed().as_secs_f64() * 1000.;
    assert!(delta.bytes < first.bytes / 3, "{delta:?}");
    let payload = chunks::read(&path, &cancel).unwrap();
    let mut expected = Vec::new();
    binary::write(&mut expected, &view, MAX_BYTES).unwrap();
    assert_eq!(payload, expected);
    let t = Instant::now();
    for _ in 0..1000 {
        std::hint::black_box(decoded.tree.clone());
    }
    let tree_us = t.elapsed().as_secs_f64() * 1000.;
    let t = Instant::now();
    for _ in 0..1000 {
        std::hint::black_box(decoded.state.clone());
    }
    let proof_us = t.elapsed().as_secs_f64() * 1000.;
    eprintln!(
        "F10_SEGMENT_AB nodes={nodes} proofs={proofs} bytes={} first_ms={first_ms:.3} noop_ms={noop_ms:.3} delta_ms={delta_ms:.3} changed_bytes={} reused={}/{} tree_clone_us={tree_us:.3} proof_clone_us={proof_us:.3}",
        first.bytes, delta.bytes, delta.reused, delta.parts
    );
    // All writes and cleanup stay under the explicitly supplied owned copy.
    fs::remove_file(&path).unwrap();
    chunks::remove_parts(&path);
}

#[test]
#[ignore = "owned copy of an actual v3 cache; NDR_F10_QA_COVERAGE points to the copy"]
fn binary_vs_json_actual_cache_benchmark() {
    let old = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("cache copy"));
    assert_eq!(old.extension().unwrap(), "coverage-v3");
    let old_bytes = fs::read(&old).unwrap();
    let cancel = AtomicBool::new(false);
    let data = binary::read_compatible(&old_bytes, &cancel).unwrap();
    let root = data.root.clone();
    let options = ScanOptions {
        show_hidden: data.show_hidden,
        excluded: data.excluded.clone(),
        max_level: data.max_level,
    };
    let nodes = data.lines.len();
    let proofs = data.stamps.len();
    let legacy = old.with_extension("xcd");
    let new = file(&legacy);
    assert!(!new.exists());
    let started = Instant::now();
    let mut bytes = Vec::new();
    binary::write(&mut bytes, &binary::view(&data), MAX_BYTES).unwrap();
    let binary_bytes = bytes.len();
    fs::write(&new, &bytes).unwrap();
    let encode_ms = started.elapsed().as_secs_f64() * 1000.;
    let parsed = binary::read_compatible(&bytes, &cancel).unwrap();
    assert_eq!(
        serde_json::to_vec(&parsed).unwrap(),
        serde_json::to_vec(&data).unwrap()
    );
    drop((bytes, parsed, data));
    let old_only = old.with_file_name(format!(
        "legacy-only-{}",
        old.file_name().unwrap().to_string_lossy()
    ));
    fs::copy(&old, &old_only).unwrap();
    let old_base = old_only.with_extension("xcd");
    let mut times = Vec::new();
    for trial in 0..3 {
        let decode = |path: &Path| {
            let t = Instant::now();
            let result = decode_snapshot(path, &root, &options, &cancel).unwrap();
            (result, t.elapsed().as_secs_f64() * 1000.)
        };
        let (a, b) = if trial % 2 == 0 {
            (decode(&old_base), decode(&legacy))
        } else {
            let b = decode(&legacy);
            (decode(&old_base), b)
        };
        assert_eq!(a.0.tree.to_lines(), b.0.tree.to_lines());
        assert_eq!(a.0.partial, b.0.partial);
        assert_eq!(a.0.state.cursor, b.0.state.cursor);
        assert_eq!(a.0.state.stamps.len(), b.0.state.stamps.len());
        let start = Instant::now();
        let cloned = b.0.tree.clone();
        let tree_clone = start.elapsed().as_secs_f64() * 1000.;
        let start = Instant::now();
        let state_clone = b.0.state.clone();
        let proof_clone = start.elapsed().as_secs_f64() * 1000.;
        assert!(cloned.same_membership(&b.0.tree));
        assert_eq!(state_clone.stamps.len(), b.0.state.stamps.len());
        eprintln!(
            "F10_BINARY_AB nodes={nodes} proofs={proofs} json_bytes={} binary_bytes={binary_bytes} json_ms={:.3} binary_ms={:.3} tree_clone_ms={tree_clone:.3} proof_clone_ms={proof_clone:.3} encode_ms={encode_ms:.3}",
            old_bytes.len(),
            a.1,
            b.1
        );
        times.push((a.1, b.1));
    }
    fs::remove_file(old_only).unwrap();
    fs::remove_file(new).unwrap();
}

#[test]
#[ignore = "read-only user-authorized existing cache benchmark; NDR_F10_QA_COVERAGE points to a copy"]
fn actual_large_cache_hint_and_validation_benchmark() {
    let file = PathBuf::from(std::env::var_os("NDR_F10_QA_COVERAGE").expect("cache copy"));
    let data: Disk =
        binary::read_compatible(&fs::read(&file).unwrap(), &AtomicBool::new(false)).unwrap();
    let root = data.root.clone();
    let options = ScanOptions {
        show_hidden: data.show_hidden,
        excluded: data.excluded.clone(),
        max_level: data.max_level,
    };
    let total = data.lines.len();
    let proofs = data.stamps.len();
    drop(data);
    assert!(
        file.extension()
            .is_some_and(|ext| ext == "coverage-v3" || ext == "coverage-v4")
    );
    let legacy = file.with_extension("xcd");
    let cancel = AtomicBool::new(false);
    let start = Instant::now();
    let mut hint_ms = 0.;
    let mut hint_nodes = 0;
    let restored = load_with_hint(&legacy, &root, &options, &cancel, &mut |tree| {
        hint_ms = start.elapsed().as_secs_f64() * 1000.;
        hint_nodes = tree.count();
        eprintln!("F10_ACTUAL_HINT nodes={hint_nodes} elapsed_ms={hint_ms:.3}");
    })
    .expect("valid cache");
    assert_eq!(hint_nodes, total);
    eprintln!(
        "F10_ACTUAL_CACHE nodes={total} proofs={proofs} hint_ms={hint_ms:.3} validate_total_ms={:.3} checked={} enumerated={} metadata={} complete={}",
        start.elapsed().as_secs_f64() * 1000.,
        restored.state.stats.checked,
        restored.state.stats.enumerated,
        restored.state.stats.metadata_checks,
        restored.partial.is_none()
    );
}

#[test]
fn retired_privileged_cache_rejected_without_exposing_hint_and_normal_cache_survives() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    fs::create_dir(root.join("folder")).unwrap();
    let (tree, state) = build_fresh(root, &options, &cancel, &mut |_| {}).unwrap();
    save(&tree, None, &state, &options, &fixture.legacy).unwrap();
    let cache = file(&fixture.legacy);
    let original = fs::read(&cache).unwrap();
    let mut disk: Disk = binary::read_compatible(&original, &cancel).unwrap();
    assert!(!disk.legacy_privileged_index);
    disk.legacy_privileged_index = true;
    let retired = serde_json::to_vec(&disk).unwrap();
    fs::write(&cache, &retired).unwrap();
    assert!(
        load_with_hint(&fixture.legacy, root, &options, &cancel, &mut |_| panic!(
            "privileged hint leaked"
        ))
        .is_none()
    );
    assert_eq!(fs::read(&cache).unwrap(), retired);
    // A newly verified ordinary tree can replace the retired snapshot.
    save(&tree, None, &state, &options, &fixture.legacy).unwrap();
    let restored = load(&fixture.legacy, root, &options, &cancel).unwrap();
    assert_eq!(restored.tree.to_lines(), tree.to_lines());
    let mut old =
        serde_json::to_value(binary::read_compatible(&original, &cancel).unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("mft");
    fs::write(&cache, serde_json::to_vec(&old).unwrap()).unwrap();
    assert!(load(&fixture.legacy, root, &options, &cancel).is_some());
}

#[test]
fn large_coverage_is_independent_of_native_proof_limit() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let options = ScanOptions::default();
    let mut lines = vec![(true, 0, root.to_string_lossy().into_owned())];
    lines.extend((0..70_000).map(|n| (true, 1, format!("folder-{n:06}"))));
    let tree = Tree::from_owned_lines(lines).unwrap();
    save(&tree, None, &State::default(), &options, &fixture.legacy).unwrap();
    let parsed: Disk = binary::read_compatible(
        &read_payload(&file(&fixture.legacy), &AtomicBool::new(false)).unwrap(),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(chunks::is_manifest(&file(&fixture.legacy)));
    assert!(parsed.complete);
    assert_eq!(parsed.lines.len(), 70_001);
    assert_eq!(parsed.known.len(), 70_001);
    assert!(parsed.stamps.is_empty());
}

#[test]
fn cached_search_hint_precedes_reconciliation_and_never_authorizes_stale_membership() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    let old = root.join("old-needle");
    fs::create_dir(&old).unwrap();
    let (tree, state) = build_fresh(root, &options, &cancel, &mut |_| {}).unwrap();
    save(&tree, None, &state, &options, &fixture.legacy).unwrap();
    fs::remove_dir(&old).unwrap();
    fs::create_dir(root.join("new-needle")).unwrap();
    let mut hinted = false;
    let restored = load_with_hint(&fixture.legacy, root, &options, &cancel, &mut |cached| {
        hinted = true;
        assert!(cached.find_path(&old.to_string_lossy()).is_some());
    })
    .unwrap();
    assert!(hinted);
    assert!(restored.tree.find_path(&old.to_string_lossy()).is_none());
    assert!(
        restored
            .tree
            .find_path(&root.join("new-needle").to_string_lossy())
            .is_some()
    );
}

#[test]
fn completed_preview_does_not_repeat_its_verified_parents() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    fs::create_dir_all(root.join("a").join("child")).unwrap();
    fs::create_dir_all(root.join("b").join("leaf")).unwrap();
    let (mut tree, mut known, mut state) = fixture.seed();
    let initial = known.len();
    let mut reads = Vec::new();
    complete_coverage(
        &mut tree,
        &mut known,
        &mut state,
        root,
        &options,
        &cancel,
        &mut |p| reads.push(p.to_owned()),
    )
    .unwrap();
    assert_eq!(initial, 1);
    assert_eq!(known.len(), 5);
    assert_eq!(reads.len(), 4);
    assert!(!reads.iter().any(|p| p == root));
    assert_eq!(tree.count(), 5);
}

#[test]
fn fresh_build_records_full_coverage_in_one_walk_and_roundtrips() {
    let fixture = Fixture::new();
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    fs::create_dir_all(
        fixture
            .root
            .join("one")
            .join("two")
            .join("three")
            .join("four"),
    )
    .unwrap();
    let mut visited = Vec::new();
    let (tree, state) = build_fresh(&fixture.root, &options, &cancel, &mut |p| {
        visited.push(p.to_owned())
    })
    .unwrap();
    assert_eq!(visited.len(), 5);
    assert_eq!(state.stamps.len(), 5);
    assert!(
        tree.items
            .iter()
            .all(|item| item.expanded == (item.level <= 3))
    );
    save(&tree, None, &state, &options, &fixture.legacy).unwrap();
    let restored = load(&fixture.legacy, &fixture.root, &options, &cancel).unwrap();
    assert!(restored.partial.is_none());
    assert_eq!(restored.tree.to_lines(), tree.to_lines());
    assert_eq!(restored.state.stats.enumerated, 0);
}

#[test]
#[ignore = "Owned 10101 physical directories: full proof build, cache storage/parse costs, exact changed-branch fallback and fresh-reference comparison"]
fn persistent_ten_thousand_directory_scale_and_storage() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    for branch in 0..100 {
        for leaf in 0..100 {
            fs::create_dir_all(
                root.join(format!("branch-{branch:03}"))
                    .join(format!("leaf-{leaf:03}")),
            )
            .unwrap();
        }
    }
    let mut reads = 0usize;
    let started = Instant::now();
    let (tree, mut state) = build_fresh(root, &options, &cancel, &mut |_| reads += 1).unwrap();
    let build_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(tree.count(), 10_101);
    assert_eq!(reads, 10_101);
    assert_eq!(state.stamps.len(), 10_101);
    let proof_bytes = state.estimated_bytes();
    assert!(proof_bytes <= MAX_PROOF_BYTES);
    // Deliberately exercise the standard-user/no-journal fallback on any
    // local test volume. No journal or volume configuration is modified.
    state.cursor = None;
    let started = Instant::now();
    save(&tree, None, &state, &options, &fixture.legacy).unwrap();
    let save_ms = started.elapsed().as_secs_f64() * 1000.0;
    drop((tree, state));
    let bytes = fs::read(file(&fixture.legacy)).unwrap();
    let serialized_bytes = bytes.len();
    assert!(serialized_bytes <= MAX_BYTES);
    let started = Instant::now();
    let parsed: Disk = binary::read_compatible(&bytes, &cancel).unwrap();
    let parse_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(parsed.lines.len(), 10_101);
    assert_eq!(parsed.known.len(), 10_101);
    assert_eq!(parsed.stamps.len(), 10_101);
    drop((parsed, bytes));
    for branch in (0..100).step_by(10) {
        fs::create_dir(root.join(format!("branch-{branch:03}")).join("new-child")).unwrap();
    }
    let started = Instant::now();
    let restored = load(&fixture.legacy, root, &options, &cancel).unwrap();
    let restart_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert!(!restored.state.stats.journal);
    assert_eq!(restored.state.stats.checked, 10_101);
    if restored.state.stats.enumerated != 10 {
        // Preserve reasons before the fixture is dropped. An unexpected
        // read count alone cannot distinguish changed metadata, missing
        // access proofs and a reconciliation defect. Collect diagnostics
        // only on failure so the normal benchmark adds no extra reads.
        let saved: Disk =
            binary::read_compatible(&fs::read(file(&fixture.legacy)).unwrap(), &cancel).unwrap();
        let mut mismatches = std::collections::BTreeMap::<&str, usize>::new();
        let mut samples = Vec::new();
        for (path, stamp) in saved.stamps {
            let current = MetadataStamp::read(&path);
            let reason = match current.as_ref() {
                None => Some("current_proof_unavailable"),
                Some(now) if now.identity != stamp.parent.identity => Some("identity_changed"),
                Some(now) if now.attributes != stamp.parent.attributes => {
                    Some("attributes_changed")
                }
                Some(now) if now.modified != stamp.parent.modified => Some("modified_changed"),
                _ => None,
            };
            if let Some(reason) = reason {
                *mismatches.entry(reason).or_default() += 1;
                if samples.len() < 12 {
                    samples.push(serde_json::json!({"path":path.strip_prefix(root).unwrap_or(&path),"reason":reason,"before":stamp.parent,"after":current}));
                }
            }
        }
        eprintln!(
            "NDR unexpected fallback enumeration diagnostics: {}",
            serde_json::json!({"enumerated":restored.state.stats.enumerated,"changed":restored.state.stats.changed,"unreadable":restored.state.stats.unreadable,"post_refresh_stamp_mismatches":mismatches,"samples":samples})
        );
    }
    assert_eq!(restored.tree.count(), 10_111);
    assert!(restored.partial.is_some());
    let mut reference_reads = 1usize;
    let started = Instant::now();
    let reference =
        folder_tree::build_checked(root, &options, &cancel, &mut |_| reference_reads += 1).unwrap();
    let reference_ms = started.elapsed().as_secs_f64() * 1000.0;
    let membership = |tree: &Tree| {
        tree.to_lines()
            .into_iter()
            .map(|(_, level, name)| (level, name))
            .collect::<Vec<_>>()
    };
    assert_eq!(membership(&restored.tree), membership(&reference));
    assert_eq!(reference_reads, 10_111);
    eprintln!(
        "NDR 10101-directory physical scale/storage: {}",
        serde_json::json!({
            "initial_directories":reads,"full_proof_build_ms":build_ms,"proof_memory_estimate_bytes":proof_bytes,
            "serialized_bytes":serialized_bytes,"save_ms":save_ms,"parse_only_ms":parse_ms,
            "fallback_restart_ms":restart_ms,"metadata_observations":restored.state.stats.metadata_checks,
            "changed_parent_enumerations":restored.state.stats.enumerated,"final_directories":restored.tree.count(),
            "reference_reads":reference_reads,"reference_ms":reference_ms,"exact_membership_match":true,
            "note":"Single owned debug fixture; parse measurement warms the cache file. Explicit full reference omits durable proof collection."})
    );
    // Establish exact membership and retain its evidence even when a
    // performance assertion fails. Do not silently weaken the target.
    assert_eq!(restored.state.stats.enumerated, 10);
    assert_eq!(restored.state.stats.changed, 10);
    assert_eq!(restored.state.stats.metadata_checks, 10_101);
}

#[test]
#[ignore = "Owned 1153-directory journal and fallback restart benchmark; records metadata checks separately from enumeration"]
fn persistent_fallback_restart_benchmark() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let options = ScanOptions::default();
    let cancel = AtomicBool::new(false);
    for branch in 0..128 {
        for child in 0..8 {
            fs::create_dir_all(
                root.join(format!("branch-{branch:03}"))
                    .join(format!("leaf-{child:02}")),
            )
            .unwrap();
        }
    }
    let mut build_reads = 0usize;
    let build_started = Instant::now();
    let (tree, mut state) =
        build_fresh(root, &options, &cancel, &mut |_| build_reads += 1).unwrap();
    let build_ms = build_started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(tree.count(), 1153);
    assert_eq!(build_reads, 1153);
    let journal_legacy = fixture.legacy.with_file_name("journal-restart.cache");
    let saved_journal_cursor = state.cursor.is_some();
    save(&tree, None, &state, &options, &journal_legacy).unwrap();
    state.cursor = None;
    save(&tree, None, &state, &options, &fixture.legacy).unwrap();
    let proof_bytes = state.estimated_bytes();
    drop((tree, state));
    for branch in (0..128).step_by(32) {
        fs::create_dir(root.join(format!("branch-{branch:03}")).join("new")).unwrap();
    }
    let journal_restarted = Instant::now();
    let journal_restored = load(&journal_legacy, root, &options, &cancel).unwrap();
    let journal_restart_ms = journal_restarted.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(journal_restored.state.stats.checked, 1153);
    assert_eq!(journal_restored.state.stats.enumerated, 4);
    assert_eq!(journal_restored.state.stats.changed, 4);
    assert_eq!(journal_restored.tree.count(), 1157);
    assert!(journal_restored.partial.is_some());
    let restarted = Instant::now();
    let restored = load(&fixture.legacy, root, &options, &cancel).unwrap();
    let restart_ms = restarted.elapsed().as_secs_f64() * 1000.0;
    assert!(!restored.state.stats.journal);
    assert_eq!(restored.state.stats.checked, 1153);
    assert_eq!(restored.state.stats.enumerated, 4);
    assert_eq!(restored.state.stats.changed, 4);
    assert_eq!(restored.tree.count(), 1157);
    assert!(restored.partial.is_some());
    let mut full_reads = 1usize;
    let full_started = Instant::now();
    let full =
        folder_tree::build_checked(root, &options, &cancel, &mut |_| full_reads += 1).unwrap();
    let full_ms = full_started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(full.count(), restored.tree.count());
    let membership = |tree: &Tree| {
        tree.to_lines()
            .into_iter()
            .map(|(_, level, name)| (level, name))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        membership(&restored.tree),
        membership(&full),
        "incremental restart changed directory names or hierarchy"
    );
    assert_eq!(
        membership(&journal_restored.tree),
        membership(&full),
        "journal restart changed directory names or hierarchy"
    );
    eprintln!(
        "NDR restart journal benchmark: cursor_available={}, journal={}, cached parents {}, metadata observations {}, enumerated {}, changed {}, restart {:.3} ms; fresh reference {} reads / {:.3} ms. Sequential single debug fixture; journal replay still validates cached parents.",
        saved_journal_cursor,
        journal_restored.state.stats.journal,
        journal_restored.state.stats.checked,
        journal_restored.state.stats.metadata_checks,
        journal_restored.state.stats.enumerated,
        journal_restored.state.stats.changed,
        journal_restart_ms,
        full_reads,
        full_ms
    );
    eprintln!(
        "NDR restart fallback benchmark: initial {} dirs / {:.3} ms; cached parents {}, metadata observations {}, enumerated {}, changed {}, restart {:.3} ms; fresh reference {} reads / {:.3} ms; retained proof {} bytes. Single debug fixture; metadata checks remain O(cached directories/children).",
        build_reads,
        build_ms,
        restored.state.stats.checked,
        restored.state.stats.metadata_checks,
        restored.state.stats.enumerated,
        restored.state.stats.changed,
        restart_ms,
        full_reads,
        full_ms,
        proof_bytes
    );
}
