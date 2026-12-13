//! Cooperative cancellation shared by filesystem, archive, split and comparison operations.
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Cancelled".into())
    } else {
        Ok(())
    }
}

#[test]
fn cancellation_preserves_the_operation_diagnostic() {
    let cancel = AtomicBool::new(false);
    assert_eq!(check_cancel(&cancel), Ok(()));
    cancel.store(true, Ordering::Relaxed);
    assert_eq!(check_cancel(&cancel), Err("Cancelled".into()));
}
