//! Empty Recycle Bin (miEmptyRecycleBinClick 0x433094).
//! Emptying the Recycle Bin goes through `App::shell_recycle_emptier` (tests never touch the real Recycle Bin).
//! Disk Cleanup (TfCleanup, miCleanupDisk) was removed per user request.
use super::*;

impl App {
    /// Original miEmptyRecycleBinClick (0x433094): SHEmptyRecycleBinW(window, NULL, 0); confirmation and progress are shell windows, no NDR text.
    pub(super) fn empty_recycle_command(&mut self) {
        let emptier = self.shell_recycle_emptier;
        thread::spawn(move || {
            let _ = emptier();
        });
    }
}
