//! Common isolated UI test roots. Never reuse an existing directory.
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

pub(super) fn owned_root(prefix: &str, label: &str) -> PathBuf {
    assert!(!prefix.is_empty() && !label.is_empty());
    assert!(!prefix.contains(['\\', '/', ':', '\0']) && !label.contains(['\\', '/', ':', '\0']));
    let base = std::env::temp_dir();
    let stamp = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    loop {
        let serial = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!(
            "ndr-{prefix}-{}-{stamp}-{serial}-{label}",
            std::process::id()
        ));
        match std::fs::create_dir(&root) {
            Ok(()) => return root,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("cannot reserve isolated UI fixture {root:?}: {e}"),
        }
    }
}

#[test]
fn parallel_fixture_roots_are_distinct_and_reserved() {
    let roots: Vec<_> = std::thread::scope(|scope| {
        (0..32)
            .map(|_| scope.spawn(|| owned_root("fixture", "parallel")))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect()
    });
    let unique: std::collections::HashSet<_> = roots.iter().collect();
    let all_reserved = roots.iter().all(|p| p.is_dir());
    for root in &roots {
        std::fs::remove_dir(root).unwrap();
    }
    assert_eq!(unique.len(), 32);
    assert!(all_reserved);
}
