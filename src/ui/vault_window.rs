//! In-process encrypted vault browser. Opening in an external application
//! explicitly creates a temporary decrypted copy; passwords are not stored.
use super::*;
use ndr::vault::{SessionPolicy, Vault, VaultItem};
use zeroize::Zeroize;

pub(super) struct PaneVault {
    pub file: PathBuf,
    pub database: Vault,
    pub stack: Vec<(i64, String)>,
}

impl PaneVault {
    fn new(file: PathBuf, database: Vault) -> Self {
        Self {
            file,
            database,
            stack: vec![(1, String::new())],
        }
    }
    pub(super) fn folder(&self) -> i64 {
        self.stack.last().map_or(1, |item| item.0)
    }
    pub(super) fn virtual_path(&self) -> PathBuf {
        let mut result = self.file.clone();
        for (_, name) in self.stack.iter().skip(1) {
            result.push(name);
        }
        result
    }
}

pub(super) struct VaultDialog {
    path: PathBuf,
    creating: bool,
    folder_name: String,
    name_select_pending: bool,
    created_path: Option<PathBuf>,
    password: String,
    confirmation: String,
    vault: Option<Vault>,
    folder: i64,
    folder_stack: Vec<(i64, String)>,
    selected: Option<VaultItem>,
    name: String,
    import_path: String,
    export_path: String,
    text: Option<(i64, String)>,
    error: String,
}

impl App {
    pub(super) fn vault_status(&self, ko: &str, en: &str) -> String {
        self.language_pack.translate_pair(ko, en)
    }

    /// Discard the in-memory connection AND all decrypted pane presentation
    /// buffers, including on tab switches and direct address navigation.
    pub(super) fn discard_vault(&mut self, pane: usize) {
        #[cfg(feature = "winfsp-vault")]
        {
            // Navigating the NDR pane is independent of external editors.
            // Keep busy WinFsp volumes alive in the background so a program
            // can save the document even after the user navigates to "..".
            let current = self.panes[pane].vault.as_ref().map(|v| v.file.clone());
            if let Some(current) = current {
                let mut index = 0;
                while index < self.vault_mounts.len() {
                    if self.vault_mounts[index].vault_path != current {
                        index += 1;
                        continue;
                    }
                    if self.vault_mounts[index].has_open_files() {
                        index += 1;
                        continue;
                    }
                    if let Err(error) = self.vault_mounts[index].finish() {
                        eprintln!("NDR encrypted mount finalization failed: {error}");
                        self.status = self.language_pack.text(
                            "NDR.SEC_ENCRYPTED_FILE_SAVE_FAILED_RETRY_SAVING_IT_FROM",
                            "Encrypted file save failed. Retry saving it from the editor.",
                        );
                        // Never discard credentials on a failed commit.
                        return;
                    }
                    self.vault_mounts.remove(index);
                }
                if let Some(state) = self.panes[pane].vault.as_mut() {
                    if let Err(error) = state.database.reload_after_mount() {
                        eprintln!("NDR encrypted folder refresh failed: {error}");
                        self.status = self.language_pack.text(
                            "NDR.SEC_COULD_NOT_REFRESH_THE_ENCRYPTED_FOLDER_LIST",
                            "Could not refresh the encrypted folder list.",
                        );
                        return;
                    }
                }
            }
        }
        // A file transfer may own an open SQLCipher transaction between UI
        // frames. Roll it back before caching or dropping the unlocked vault.
        if self.vault_transfer.as_ref().is_some_and(|job| {
            job.finished.is_none()
                && job.stream.is_some()
                && (job.source == pane || job.target == pane)
        }) {
            if let Some(job) = self.vault_transfer.as_mut() {
                job.cancelled = true;
            }
            let ctx = self.egui_ctx.clone();
            self.vault_transfer_tick(&ctx);
        }
        self.forget_vault_pane(pane, true);
    }

    /// Wipe the decrypted presentation and optionally retain authentication.
    /// An externally removed container must never enter the session cache.
    fn forget_vault_pane(&mut self, pane: usize, keep_session: bool) {
        self.purge_vault_name_search(pane);
        let Some(mut container) = self.panes[pane].vault.take() else {
            return;
        };
        for (_, name) in &mut container.stack {
            name.zeroize();
        }
        // Keep only the authenticated SQLCipher connection, never the
        // decrypted pane view or editor text. No password is stored on disk.
        let policy = SessionPolicy::from_settings(&self.settings);
        if keep_session
            && !container.database.expired(policy)
            && !container.database.backing_removed()
        {
            let key = std::fs::canonicalize(&container.file).unwrap_or(container.file.clone());
            self.vault_sessions.insert(key, container.database);
        }
        let state = &mut self.panes[pane];
        debug_assert_eq!(
            Arc::strong_count(&state.entries.0),
            1,
            "vault entries must never share"
        );
        for entry in state.entries.iter_mut() {
            entry.name.zeroize();
        }
        state.entries.clear();
        state.selected.clear();
        state.cursor = 0;
        state.summary = None;
        state.view.wipe_sensitive_cells();
        state.view.rows.for_each_header_mut(|label| label.zeroize());
        state.view = PaneView::default();
        state.descriptions.clear();
        state.folder_sizes.clear();
        state.folder_bytes.clear();
        state.folder_hint_bytes.clear();
        if let Some(key) = state.listed.as_mut() {
            key.zeroize();
        }
        state.listed = None;
        state.address.zeroize();
        state.address = state.path.to_string_lossy().into_owned();
        if let Some(name) = self.pending_focus[pane].as_mut() {
            name.zeroize();
        }
        self.pending_focus[pane] = None;
    }

    fn vault_removed_backing_tick(&mut self, ctx: &egui::Context) {
        let mut active =
            !self.vault_sessions.is_empty() || self.panes.iter().any(|p| p.vault.is_some());
        #[cfg(feature = "winfsp-vault")]
        {
            active |= !self.vault_trees.is_empty() || !self.vault_mounts.is_empty();
        }
        if !active {
            self.vault_backing_check_at = None;
            return;
        }
        let interval = Duration::from_millis(500);
        ctx.request_repaint_after(interval);
        if self
            .vault_backing_check_at
            .is_some_and(|at| at.elapsed() < interval)
        {
            return;
        }
        self.vault_backing_check_at = Some(Instant::now());

        // Revoke first so Explorer cannot open new decrypted objects while
        // the pane/clipboard is being purged. Existing editor handles keep
        // the established safe flush/close policy.
        #[cfg(feature = "winfsp-vault")]
        {
            for tree in &self.vault_trees {
                if tree.backing_removed() {
                    tree.revoke();
                }
            }
            for mount in &self.vault_mounts {
                if mount.backing_removed() {
                    mount.revoke();
                }
            }
        }
        let removed: [bool; 2] = std::array::from_fn(|i| {
            self.panes[i]
                .vault
                .as_ref()
                .is_some_and(|v| v.database.backing_removed())
        });
        let mut removed_paths: Vec<PathBuf> = self
            .panes
            .iter()
            .enumerate()
            .filter_map(|(i, p)| removed[i].then(|| p.vault.as_ref().unwrap().file.clone()))
            .collect();
        self.vault_sessions.retain(|_, database| {
            if database.backing_removed() {
                removed_paths.push(database.file.clone());
                false
            } else {
                true
            }
        });
        if !removed_paths.is_empty() {
            if self
                .vault_clipboard
                .as_ref()
                .is_some_and(|(_, path, _, _, _, _)| {
                    removed_paths.iter().any(|p| {
                        ndr::fsops::same_or_inside(path, p) && ndr::fsops::same_or_inside(p, path)
                    })
                })
            {
                if let Some((_, _, _, mut names, _, _)) = self.vault_clipboard.take() {
                    for name in &mut names {
                        name.zeroize();
                    }
                }
            }
            if removed.iter().any(|&v| v) {
                self.file_drag = None;
            }
            // Roll back pending stream work before dropping its authenticated
            // owner; never cancel an unrelated transfer.
            if self.vault_transfer.as_ref().is_some_and(|job| {
                job.finished.is_none() && (removed[job.source] || removed[job.target])
            }) {
                if let Some(job) = self.vault_transfer.as_mut() {
                    job.cancelled = true;
                }
                self.vault_transfer_tick(ctx);
            }
            for pane in 0..2 {
                if !removed[pane] {
                    continue;
                }
                let parent = self.panes[pane]
                    .vault
                    .as_ref()
                    .and_then(|v| v.file.parent())
                    .unwrap_or_else(|| Path::new("."))
                    .to_path_buf();
                self.forget_vault_pane(pane, false);
                let target = parent
                    .ancestors()
                    .find(|p| p.is_dir())
                    .unwrap_or(&parent)
                    .to_path_buf();
                self.navigate(pane, target, false);
            }
            self.status = self.language_pack.text(
                "NDRVault.StatusLocked",
                "Encrypted folder locked. Reopen to authenticate.",
            );
        }
        #[cfg(feature = "winfsp-vault")]
        {
            let mut index = 0;
            while index < self.vault_mounts.len() {
                if !self.vault_mounts[index].is_revoked()
                    || self.vault_mounts[index].has_open_files()
                {
                    index += 1;
                    continue;
                }
                match self.vault_mounts[index].finish() {
                    Ok(()) => {
                        self.vault_mounts.remove(index);
                    }
                    Err(error) => {
                        eprintln!("NDR removed encrypted mount finalization failed: {error}");
                        index += 1;
                    }
                }
            }
        }
    }

    pub(super) fn vault_security_tick(&mut self, ctx: &egui::Context) {
        self.vault_removed_backing_tick(ctx);
        let policy = SessionPolicy::from_settings(&self.settings);
        let minimized = self.settings.flag("VaultLockOnMinimize", false)
            && ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        self.vault_sessions
            .retain(|_, database| !minimized && !database.expired(policy));
        for pane in 0..2 {
            let expired = self.panes[pane]
                .vault
                .as_ref()
                .is_some_and(|state| minimized || state.database.expired(policy));
            if expired {
                // Session expiry/minimize locks the pane, not an external
                // application's still-open WinFsp handle. Its in-process
                // mount stays alive until the file can be disconnected safely.
                self.exit_vault(pane);
                self.status = self.language_pack.text(
                    "NDRVault.StatusLocked",
                    "Encrypted folder locked. Reopen to authenticate.",
                );
            }
        }
        // Even if exiting an active pane temporarily cached its session,
        // minimize-lock must invalidate every retained authentication.
        if minimized {
            self.vault_sessions.clear();
        }
        #[cfg(feature = "winfsp-vault")]
        {
            let mut index = 0;
            while index < self.vault_trees.len() {
                let tree = &self.vault_trees[index];
                let authenticated = self.panes.iter().any(|pane| {
                    pane.vault
                        .as_ref()
                        .is_some_and(|state| state.file == tree.vault_path)
                }) || self.vault_sessions.contains_key(&tree.session_key);
                // Revocation is one-way. Reauthenticating before an old
                // external handle closes creates a NEW drive; the previously
                // revoked volume still needs to be unmounted when idle.
                if authenticated && !self.vault_trees[index].is_revoked() {
                    index += 1;
                    continue;
                }
                // Closing/expiry revokes new file handles, but a previously
                // opened editor may finish its authenticated save.
                self.vault_trees[index].revoke();
                if self.vault_trees[index].has_open_files() {
                    index += 1;
                    continue;
                }
                match self.vault_trees[index].finish() {
                    Ok(()) => {
                        self.vault_trees.remove(index);
                    }
                    Err(error) => {
                        eprintln!("NDR encrypted session unmount failed: {error}");
                        index += 1;
                    }
                }
            }
        }
    }

    fn attach_vault(&mut self, pane: usize, container: PaneVault) {
        // The decrypted container remains in memory, never as a plain folder.
        self.discard_vault(pane);
        self.panes[pane].archive = None;
        self.panes[pane].vault = Some(container);
        #[cfg(feature = "winfsp-vault")]
        self.ensure_vault_tree(pane);
        let ctx = self.egui_ctx.clone();
        self.arm_folder_watch(pane, None, &ctx);
        self.refresh(pane);
    }

    /// Mount the authenticated container *once* as a real read/write Windows
    /// drive so Explorer and external applications can use files and nested
    /// folders normally. No temporary decrypted mirror is ever created.
    #[cfg(feature = "winfsp-vault")]
    fn ensure_vault_tree(&mut self, pane: usize) {
        if cfg!(test) {
            return;
        }
        if !super::vault_winfsp::runtime_available() {
            self.offer_winfsp_installation();
            return;
        }
        let Some(vault) = self.panes[pane].vault.as_ref() else {
            return;
        };
        if vault.database.backing_removed() {
            return;
        }
        if self
            .vault_trees
            .iter()
            .any(|m| m.vault_path == vault.file && !m.is_revoked())
        {
            return;
        }
        let file = vault.file.clone();
        let gate = self
            .vault_mounts
            .iter()
            .find(|m| m.vault_path == file)
            .map(|m| m.writer_gate())
            .or_else(|| {
                self.vault_trees
                    .iter()
                    .find(|m| m.vault_path == file)
                    .map(|m| m.writer_gate())
            })
            .unwrap_or_else(|| std::sync::Arc::new(std::sync::Mutex::new(())));
        let occupied: Vec<char> = self
            .vault_trees
            .iter()
            .filter_map(|m| m.drive_letter())
            .chain(self.vault_mounts.iter().filter_map(|m| m.drive_letter()))
            .collect();
        match super::vault_winfsp::VaultTreeMount::start(
            file.clone(),
            &vault.database,
            gate,
            &occupied,
        ) {
            Ok(tree) => {
                let root = tree.mount_root.display().to_string();
                self.vault_trees.push(tree);
                self.status = self.language_pack.text("NDR.SEC_ENCRYPTED_FOLDER_MOUNTED_AT_ROOT_EXPLORER_AND_OTHER", "Encrypted folder mounted at {root}. Explorer and other applications can use it.").replace("{root}", &root.to_string());
            }
            Err(error) => {
                eprintln!(
                    "NDR full encrypted directory mount failed for {}: {error}",
                    file.display()
                );
                self.status = self.language_pack.text("NDR.SEC_COULD_NOT_MOUNT_ENCRYPTED_FOLDER_AS_A_WINDOWS", "Could not mount encrypted folder as a Windows drive; NDR internal operations remain available.");
            }
        }
    }

    /// External filesystem commands need the authenticated WinFsp path, not
    /// the virtual address under the .ndr container used for pane navigation.
    pub(super) fn command_directory(&self, pane: usize) -> PathBuf {
        #[cfg(feature = "winfsp-vault")]
        if let Some(state) = self.panes[pane].vault.as_ref() {
            if let Some(tree) = self
                .vault_trees
                .iter()
                .find(|tree| tree.vault_path == state.file && !tree.is_revoked())
            {
                if let Ok(relative) = state.database.relative_folder_path(state.folder()) {
                    return tree.mount_root.join(relative);
                }
            }
        }
        self.panes[pane].path.clone()
    }

    pub(super) fn command_targets(&self, pane: usize) -> Vec<PathBuf> {
        if let Some(state) = self.panes[pane].vault.as_ref() {
            #[cfg(feature = "winfsp-vault")]
            if let Some(tree) = self
                .vault_trees
                .iter()
                .find(|tree| tree.vault_path == state.file && !tree.is_revoked())
                && let Ok(relative) = state.database.relative_folder_path(state.folder())
            {
                let directory = tree.mount_root.join(relative);
                return self.panes[pane]
                    .operation_entries()
                    .map(|entry| directory.join(&entry.name))
                    .collect();
            }
            #[cfg(not(feature = "winfsp-vault"))]
            let _ = state;
            // Unmounted virtual rows are not filesystem targets.
            return Vec::new();
        }
        self.panes[pane].targets()
    }

    pub(super) fn vault_has_filesystem(&self, pane: usize) -> bool {
        if self.panes[pane].vault.is_none() {
            return true;
        }
        #[cfg(feature = "winfsp-vault")]
        return self.vault_trees.iter().any(|tree| {
            self.panes[pane]
                .vault
                .as_ref()
                .is_some_and(|state| tree.vault_path == state.file && !tree.is_revoked())
        });
        #[cfg(not(feature = "winfsp-vault"))]
        false
    }

    pub(super) fn refresh_vault(&mut self, pane: usize) {
        self.purge_vault_name_search(pane);
        self.panes[pane]
            .listing_cancel
            .store(true, Ordering::Relaxed);
        self.panes[pane].cancel_manual_folder_jobs();
        self.clear_automatic_folder_sizes(pane);
        let policy = SessionPolicy::from_settings(&self.settings);
        let Some(container) = self.panes[pane].vault.as_mut() else {
            return;
        };
        if container.database.expired(policy)
            || self.settings.flag("VaultLockOnMinimize", false)
                && self
                    .egui_ctx
                    .input(|i| i.viewport().minimized.unwrap_or(false))
        {
            self.exit_vault(pane);
            self.status = self.language_pack.text(
                "NDRVault.StatusLocked",
                "Encrypted folder locked. Reopen to authenticate.",
            );
            return;
        }
        let current = container.virtual_path();
        // All ordinary file operations consume Entry.path. When the session
        // has a whole-directory WinFsp mount, make these paths REAL Windows
        // paths directly. Keep the displayed address and navigation stack
        // anchored to the authenticated vault's virtual address.
        #[cfg(feature = "winfsp-vault")]
        let working = self
            .vault_trees
            .iter()
            .find(|tree| tree.vault_path == container.file && !tree.is_revoked())
            .and_then(|tree| {
                container
                    .database
                    .relative_folder_path(container.folder())
                    .ok()
                    .map(|relative| tree.mount_root.join(relative))
            });
        #[cfg(not(feature = "winfsp-vault"))]
        let working: Option<PathBuf> = None;
        let parent = container
            .file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let listing = container.database.list(container.folder());
        let entries = match listing {
            Ok(items) => {
                let mut rows = vec![Entry::parent_item(parent, None)];
                rows.extend(items.into_iter().map(|item| Entry {
                    path: (working.as_ref().unwrap_or(&current).join(&item.name)).into(),
                    name: item.name.clone(),
                    is_dir: item.folder,
                    size: item.size.max(0) as u64,
                    modified: (item.last_write_time >= 116_444_736_000_000_000).then(|| {
                        std::time::UNIX_EPOCH
                            + std::time::Duration::from_nanos(
                                (item.last_write_time - 116_444_736_000_000_000)
                                    .saturating_mul(100),
                            )
                    }),
                    hidden: item.attributes & 0x2 != 0,
                    attributes: item.attributes,
                    drive: false,
                }));
                rows
            }
            Err(error) => {
                self.status =
                    super::vault_transfer_ui::vault_error_text(&self.language_pack, &error);
                return;
            }
        };
        let same_folder = self.panes[pane].listed.as_deref()
            == Some(format!("vault|{}", current.display()).as_str());
        // An external editor can commit a file and refresh the pane while
        // the user is marking files with Space. Keep all surviving marks
        // (by item name, not old row numbers) across such background refresh.
        let selected_names: std::collections::HashSet<String> = if same_folder {
            self.panes[pane]
                .selected
                .iter()
                .filter_map(|row| self.panes[pane].entries.get(row))
                .filter(|entry| !entry.is_parent())
                .map(|entry| entry.name.clone())
                .collect()
        } else {
            std::collections::HashSet::new()
        };
        let focus = self.pending_focus[pane].take().or_else(|| {
            let old = &self.panes[pane];
            same_folder
                .then(|| old.entries.get(old.cursor).map(|entry| entry.name.clone()))
                .flatten()
        });
        let state = &mut self.panes[pane];
        state.generation = state.generation.wrapping_add(1);
        state.loading = false;
        state.address = current.to_string_lossy().into_owned();
        state.entries = entries.into();
        state.error = None;
        state.cursor = 0;
        state.selected.clear();
        state.search_results = false;
        state.listed = Some(format!("vault|{}", current.display()));
        state.disk = None;
        state.summary = None;
        state.descriptions.clear();
        state.folder_sizes.clear();
        state.folder_bytes.clear();
        state.folder_hint_bytes.clear();
        self.sort_pane(pane);
        self.panes[pane].selected = self.panes[pane]
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| selected_names.contains(&entry.name))
            .map(|(index, _)| index)
            .collect();
        if let Some(name) = focus {
            if let Some(index) = self.panes[pane]
                .entries
                .iter()
                .position(|entry| entry.name == name)
            {
                self.panes[pane].cursor = index;
                self.panes[pane].reveal = true;
            }
        }
    }

    pub(super) fn exit_vault(&mut self, pane: usize) {
        let Some(container) = self.panes[pane].vault.as_ref() else {
            return;
        };
        let parent = container
            .file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let file_name = container
            .file
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned());
        self.discard_vault(pane);
        if self.panes[pane].vault.is_some() {
            return;
        }
        self.pending_focus[pane] = file_name;
        self.navigate(pane, parent, false);
    }

    /// Resolve an address only within the active authenticated container.
    /// A failed lookup must not leave the vault or change its folder stack.
    pub(super) fn navigate_vault_address(&mut self, pane: usize, value: &str) -> bool {
        let Some(state) = self.panes[pane].vault.as_ref() else {
            return false;
        };
        let path = Path::new(value);
        let Ok(rest) = path.strip_prefix(&state.file) else {
            return false;
        };
        let parts: Option<Vec<_>> = rest
            .components()
            .map(|part| match part {
                std::path::Component::Normal(name) => name.to_str(),
                _ => None,
            })
            .collect();
        let policy = SessionPolicy::from_settings(&self.settings);
        if state.database.expired(policy)
            || self.settings.flag("VaultLockOnMinimize", false)
                && self
                    .egui_ctx
                    .input(|i| i.viewport().minimized.unwrap_or(false))
        {
            self.refresh_vault(pane);
            return true;
        }
        let state = self.panes[pane].vault.as_mut().unwrap();
        let mut stack = vec![(1, String::new())];
        let resolved = parts.is_some_and(|parts| {
            parts.into_iter().all(|name| {
                let Some(item) = state
                    .database
                    .find_child(stack.last().unwrap().0, name)
                    .ok()
                    .flatten()
                    .filter(|item| item.folder)
                else {
                    return false;
                };
                stack.push((item.id, item.name.clone()));
                true
            })
        });
        if resolved {
            state.stack = stack;
            state.database.touch();
            self.refresh_vault(pane);
        } else {
            self.status = super::file_commands::operation_format(
                &self.language_pack,
                "NDR.UI_PANE_FOLDER_NOT_FOUND",
                "The folder was not found: {0}",
                &[&value],
            );
        }
        true
    }

    pub(super) fn enter_vault_item(&mut self, pane: usize, entry: &Entry) {
        // Navigating back must remain possible without the former modal
        // Close-and-save button. Leaving the vault finalizes its mounted file.
        if entry.is_parent() {
            let state = self.panes[pane].vault.as_mut().unwrap();
            if state.stack.len() == 1 {
                self.exit_vault(pane);
            } else {
                self.pending_focus[pane] = state.stack.pop().map(|(_, name)| name);
                self.refresh_vault(pane);
            }
            return;
        }
        let Some(state) = self.panes[pane].vault.as_mut() else {
            return;
        };
        if let Ok(found) = state.database.find_child(state.folder(), &entry.name) {
            if let Some(item) = found {
                if item.folder {
                    state.stack.push((item.id, item.name.clone()));
                    self.pending_focus[pane] = None;
                    state.database.touch();
                    self.refresh_vault(pane);
                } else {
                    self.open_vault_item(pane, item);
                }
            }
        }
    }
    /// Open a vault entry through the authenticated WinFsp virtual drive.
    /// No plaintext file is exported to %TEMP% or any physical directory.
    fn open_vault_item(&mut self, pane: usize, item: VaultItem) {
        #[cfg(not(feature = "winfsp-vault"))]
        {
            let _ = (pane, item);
            self.error_notice_operation(
                self.language_pack.text(
                    "NDR.SEC_ENCRYPTED_FILE_OPENING_BLOCKED",
                    "Encrypted file opening blocked",
                ),
                self.language_pack.text(
                    "NDR.SEC_WINFSP_REQUIRED",
                    "WinFsp is required to securely open files inside encrypted folders.",
                ),
            );
        }
        #[cfg(feature = "winfsp-vault")]
        {
            if !super::vault_winfsp::runtime_available() {
                self.offer_winfsp_installation();
                return;
            }
            if self.vault_transfer.is_some() {
                self.status = self.language_pack.text(
                    "NDR.SEC_FINISH_THE_ENCRYPTED_FILE_TRANSFER_BEFORE_OPENING_ANOTHER",
                    "Finish the encrypted file transfer before opening another file.",
                );
                return;
            }
            let Some(state) = self.panes[pane].vault.as_ref() else {
                return;
            };
            // When a whole directory is mounted, every item shares the same
            // real virtual-drive path. Other applications can create sibling
            // files or use atomic rename/save patterns without a new mount.
            if let Some(tree) = self
                .vault_trees
                .iter()
                .find(|m| m.vault_path == state.file && !m.is_revoked())
            {
                let relative = match state.database.relative_folder_path(state.folder()) {
                    Ok(path) => path,
                    Err(error) => {
                        self.status =
                            super::vault_transfer_ui::vault_error_text(&self.language_pack, &error);
                        return;
                    }
                };
                let path = tree.mount_root.join(relative).join(&item.name);
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                let textual = [
                    "txt", "md", "log", "ini", "cfg", "json", "xml", "csv", "yaml", "yml", "toml",
                    "rs", "py", "bat", "ps1",
                ]
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known));
                let opened = if textual {
                    native::shell_open(
                        Path::new("notepad.exe"),
                        Some(&native::quote_arg(&path.to_string_lossy())),
                        "open",
                    )
                } else {
                    native::shell_open(&path, None, "open")
                };
                if let Err(error) = opened {
                    eprintln!("NDR encrypted directory file open failed: {error}");
                    self.error_notice_operation(
                        self.language_pack.text(
                            "NDR.SEC_ENCRYPTED_FILE_OPEN_FAILED",
                            "Encrypted file open failed",
                        ),
                        self.language_pack.text(
                            "NDR.SEC_COULD_NOT_OPEN_THE_ENCRYPTED_FILE",
                            "Could not open the encrypted file.",
                        ),
                    );
                }
                return;
            }
            // Reopening the same item must reuse its active drive: two
            // independent writers to the same file would lose changes.
            if let Some(mount) = self.vault_mounts.iter().find(|mount| {
                mount.vault_path == state.file
                    && mount.parent_id == state.folder()
                    && mount.item_name == item.name
            }) {
                let path = mount.file_path.clone();
                let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
                let textual = [
                    "txt", "md", "log", "ini", "cfg", "json", "xml", "csv", "yaml", "yml", "toml",
                    "rs", "py", "bat", "ps1",
                ]
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known));
                let opened = if textual {
                    native::shell_open(
                        std::path::Path::new("notepad.exe"),
                        Some(&native::quote_arg(&path.to_string_lossy())),
                        "open",
                    )
                } else {
                    native::shell_open(&path, None, "open")
                };
                if let Err(error) = opened {
                    eprintln!("NDR virtual file reopen failed: {error}");
                    self.error_notice_operation(
                        self.language_pack.text(
                            "NDR.SEC_ENCRYPTED_FILE_OPEN_FAILED",
                            "Encrypted file open failed",
                        ),
                        self.language_pack.text(
                            "NDR.SEC_COULD_NOT_REOPEN_THE_FILE",
                            "Could not reopen the file.",
                        ),
                    );
                }
                return;
            }
            let existing = self
                .vault_mounts
                .iter()
                .find(|mount| mount.vault_path == state.file);
            let writer_gate = existing
                .map(|mount| mount.writer_gate())
                .unwrap_or_else(|| std::sync::Arc::new(std::sync::Mutex::new(())));
            let occupied: Vec<char> = self
                .vault_mounts
                .iter()
                .filter_map(|mount| mount.drive_letter())
                .collect();
            let result = super::vault_winfsp::VaultMount::start(
                pane,
                state.file.clone(),
                &state.database,
                state.folder(),
                item,
                writer_gate,
                &occupied,
            );
            match result {
                Ok(mut mount) => {
                    // Plain text must go to a real editor, not a file-type
                    // association that may choose a read-only previewer.
                    let extension = mount
                        .file_path
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .unwrap_or("");
                    let textual = [
                        "txt", "md", "log", "ini", "cfg", "json", "xml", "csv", "yaml", "yml",
                        "toml", "rs", "py", "bat", "ps1",
                    ]
                    .iter()
                    .any(|known| extension.eq_ignore_ascii_case(known));
                    let opened = if textual {
                        native::shell_open(
                            std::path::Path::new("notepad.exe"),
                            Some(&native::quote_arg(&mount.file_path.to_string_lossy())),
                            "open",
                        )
                    } else {
                        native::shell_open(&mount.file_path, None, "open")
                    };
                    if let Err(error) = opened {
                        let _ = mount.finish();
                        eprintln!("NDR encrypted file open failed: {error}");
                        self.error_notice_operation(
                            self.language_pack.text(
                                "NDR.SEC_ENCRYPTED_FILE_OPEN_FAILED",
                                "Encrypted file open failed",
                            ),
                            self.language_pack.text(
                                "NDR.SEC_CANNOT_OPEN_THE_FILE_IN_ITS_EXTERNAL_APPLICATION",
                                "Cannot open the file in its external application.",
                            ),
                        );
                    } else {
                        self.vault_mounts.push(mount);
                    }
                }
                Err(error) => {
                    if error.contains("not installed") {
                        self.offer_winfsp_installation();
                    } else {
                        eprintln!("NDR virtual file mount failed: {error}");
                        self.error_notice_operation(
                            self.language_pack
                                .text("NDR.SEC_WINFSP_MOUNT_FAILED", "WinFsp mount failed"),
                            self.language_pack.text(
                                "NDR.SEC_UNABLE_TO_CONNECT_ENCRYPTED_VIRTUAL_FILE",
                                "Unable to connect encrypted virtual file.",
                            ),
                        );
                    }
                }
            }
        }
    }

    #[cfg(feature = "winfsp-vault")]
    fn offer_winfsp_installation(&mut self) {
        if self.msgboxes.iter().any(|dialog| dialog.title == "WinFsp") {
            return;
        }
        let message = self.language_pack.text("NDR.SEC_WINFSP_MUST_BE_INSTALLED_TO_SECURELY_OPEN_FILES", "WinFsp must be installed to securely open\nfiles inside encrypted folders.\n\nInstall the WinFsp driver included with NDR?\n(Windows administrator approval required)");
        self.system_box(
            "WinFsp",
            &message,
            ndr::msgbox::MB_YESNO | ndr::msgbox::MB_ICONEXCLAMATION,
            |app, answer, _| {
                if answer == ndr::msgbox::IDYES {
                    match super::vault_winfsp::launch_embedded_installer() {
                        Ok(()) => app.status = app.language_pack.text(
                            "NDR.SEC_AFTER_INSTALLATION_COMPLETES_OPEN_THE_ENCRYPTED_FILE_AGAIN",
                            "After installation completes, open the encrypted file again.",
                        ),
                        Err(error) => app.error_notice_operation(
                            app.language_pack.text(
                                "NDR.SEC_WINFSP_INSTALLATION_FAILED",
                                "WinFsp installation failed",
                            ),
                            error,
                        ),
                    }
                }
            },
        );
    }

    #[cfg(feature = "winfsp-vault")]
    pub(super) fn vault_mount_ui(&mut self, _ctx: &egui::Context) {
        // Files save through WinFsp Flush/Close, without a blocking dialog.
        // Each mount owns a separate virtual letter, but commits share a
        // writer gate so their authenticated metadata cannot overwrite peers.
        let mut updated = [false; 2];
        let mut errors = Vec::new();
        for tree in &mut self.vault_trees {
            if tree.take_saved_revision() {
                for pane in 0..2 {
                    if self.panes[pane]
                        .vault
                        .as_ref()
                        .is_some_and(|state| state.file == tree.vault_path)
                    {
                        updated[pane] = true;
                    }
                }
            }
            if let Some(error) = tree.take_save_error() {
                errors.push(format!("{}: {error}", tree.vault_path.display()));
            }
        }
        for mount in &mut self.vault_mounts {
            match mount.take_saved_revision() {
                Ok(true) => {
                    if self.panes[mount.pane]
                        .vault
                        .as_ref()
                        .is_some_and(|vault| vault.file == mount.vault_path)
                    {
                        updated[mount.pane] = true;
                    }
                }
                Ok(false) => {}
                Err(error) => eprintln!("NDR vault revision check: {error}"),
            }
            if mount.take_save_error_notice() {
                errors.push(
                    mount
                        .file_path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        for pane in 0..2 {
            if !updated[pane] {
                continue;
            }
            if let Some(vault) = self.panes[pane].vault.as_mut() {
                match vault.database.reload_after_mount() {
                    Ok(()) => self.refresh_vault(pane),
                    Err(error) => {
                        eprintln!("NDR vault listing refresh failed: {error}");
                        self.error_notice_operation(
                            self.language_pack.text(
                                "NDR.SEC_ENCRYPTED_FOLDER_REFRESH_FAILED_2",
                                "Encrypted folder refresh failed",
                            ),
                            self.language_pack.text(
                                "NDR.SEC_COULD_NOT_REFRESH_THE_ENCRYPTED_FILE_LIST",
                                "Could not refresh the encrypted file list.",
                            ),
                        );
                    }
                }
            }
        }
        for file in errors {
            self.error_notice_operation(
                self.language_pack.text(
                    "NDR.SEC_ENCRYPTED_FILE_SAVE_FAILED",
                    "Encrypted file save failed",
                ),
                self.language_pack
                    .text(
                        "NDR.SEC_FILE_COULD_NOT_ENCRYPT_CHANGES_RETRY_SAVING_FROM",
                        "{file}: Could not encrypt changes. Retry saving from the editor.",
                    )
                    .replace("{file}", &file.to_string()),
            );
        }
    }

    /// Finish idle file volumes before a container metadata mutation.
    /// Active editors are never disconnected, and writable operations are
    /// never allowed against an index that an existing mount can overwrite.
    fn vault_prepare_write(&mut self, pane: usize) -> bool {
        #[cfg(feature = "winfsp-vault")]
        {
            let Some(path) = self.panes[pane].vault.as_ref().map(|v| v.file.clone()) else {
                return false;
            };
            // The whole-directory mount serializes every authenticated edit,
            // so an external program using another file does not block this
            // NDR pane's create/rename/delete operations.
            if self
                .vault_trees
                .iter()
                .any(|tree| tree.vault_path == path && !tree.is_revoked())
            {
                if let Some(vault) = self.panes[pane].vault.as_mut() {
                    if let Err(error) = vault.database.reload_after_mount() {
                        self.status =
                            super::vault_transfer_ui::vault_error_text(&self.language_pack, &error);
                        return false;
                    }
                }
                return true;
            }
            if self
                .vault_mounts
                .iter()
                .any(|m| m.vault_path == path && m.has_open_files())
            {
                self.status = self.language_pack.text(
                    "NDR.SEC_CLOSE_EXTERNALLY_OPENED_ENCRYPTED_FILES_BEFORE_CHANGING_THIS",
                    "Close externally opened encrypted files before changing this container.",
                );
                return false;
            }
            let mut index = 0;
            while index < self.vault_mounts.len() {
                if self.vault_mounts[index].vault_path != path {
                    index += 1;
                    continue;
                }
                if let Err(error) = self.vault_mounts[index].finish() {
                    eprintln!("NDR vault metadata operation: mount finalization error: {error}");
                    self.status = self.language_pack.text(
                        "NDR.SEC_THE_ENCRYPTED_FILE_HAS_NOT_SAVED_OPERATION_CANCELLED",
                        "The encrypted file has not saved; operation cancelled.",
                    );
                    return false;
                }
                self.vault_mounts.remove(index);
            }
            if let Some(vault) = self.panes[pane].vault.as_mut() {
                if let Err(error) = vault.database.reload_after_mount() {
                    eprintln!("NDR vault metadata operation: refresh failed: {error}");
                    self.status = self.language_pack.text(
                        "NDR.SEC_ENCRYPTED_FOLDER_REFRESH_FAILED",
                        "Encrypted folder refresh failed.",
                    );
                    return false;
                }
            }
        }
        true
    }

    /// The NDR panel and the WinFsp driver share a single authenticated
    /// writer lease. Refresh the encrypted index *inside* that lease so a
    /// later Windows file save cannot overwrite a new folder/rename/delete.
    fn vault_modify_metadata<T>(
        &mut self,
        pane: usize,
        operation: impl FnOnce(&mut Vault, i64) -> Result<T, String>,
    ) -> Result<T, String> {
        let path = self.panes[pane]
            .vault
            .as_ref()
            .ok_or("Encrypted folder is closed")?
            .file
            .clone();
        #[cfg(feature = "winfsp-vault")]
        let gate = self
            .vault_trees
            .iter()
            .find(|m| m.vault_path == path && !m.is_revoked())
            .map(|mount| mount.writer_gate());
        #[cfg(feature = "winfsp-vault")]
        let _guard = gate
            .as_ref()
            .map(|g| g.lock().map_err(|e| e.to_string()))
            .transpose()?;
        #[cfg(not(feature = "winfsp-vault"))]
        let _ = path;
        let state = self.panes[pane]
            .vault
            .as_mut()
            .ok_or("Encrypted folder is closed")?;
        state.database.reload_after_mount()?;
        let folder = state.folder();
        operation(&mut state.database, folder)
    }

    /// Clipboard is an in-app virtual reference, not a plaintext temp file
    /// and never the physical .ndr container path. Ctrl+V in another NDR
    /// pane invokes the normal confirmed streaming export.
    pub(super) fn vault_copy_selection(&mut self, moving: bool) {
        let source = self.active;
        let Some(state) = self.panes[source].vault.as_ref() else {
            return;
        };
        let names: Vec<String> = self
            .target_entries(source)
            .into_iter()
            .filter(|e| !e.is_parent())
            .map(|e| e.name)
            .collect();
        if names.is_empty() {
            return;
        }
        let file = state.file.clone();
        let folder = state.folder();
        // Do not leave an old CF_HDROP clipboard entry referencing the
        // physical .ndr behind. Only a harmless explanatory text marker
        // enters the Windows clipboard; actual data stays authenticated in
        // the virtual NDR clipboard until the user confirms Ctrl+V export.
        let marker = self.language_pack.text(
            "NDR.SEC_ENCRYPTED_ENTRIES_CAN_BE_EXPORTED_BY_PRESSING_CTRL",
            "Encrypted entries can be exported by pressing Ctrl+V in a regular NDR folder pane.",
        );
        let _ = (self.clipboard_writer)(&marker);
        let sequence = native::clipboard_sequence_number();
        self.vault_clipboard = Some((source, file, folder, names.clone(), moving, sequence));
        self.status = self.language_pack.text("NDR.SEC_ENCRYPTED_SELECTION_COPIED_WITHIN_NDR_SWITCH_TO_THE", "Encrypted selection copied within NDR. Switch to the regular destination pane and press Ctrl+V.");
    }

    pub(super) fn vault_paste_selection_to_local(&mut self) -> bool {
        let Some((source, path, folder, names, moving, sequence)) = self.vault_clipboard.clone()
        else {
            return false;
        };
        if native::clipboard_sequence_number() != sequence {
            self.vault_clipboard = None;
            return false; // A different application owns the newest clipboard.
        }
        let destination = self.active;
        if source == destination
            || self.panes[source]
                .vault
                .as_ref()
                .is_none_or(|v| v.file != path || v.folder() != folder)
        {
            self.vault_clipboard = None;
            return false; // allow the real Windows clipboard as fallback
        }
        self.vault_export_named_to_other(source, names, moving);
        true
    }

    pub(super) fn vault_new_item(&mut self, folder: bool) {
        if !self.vault_prepare_write(self.active) {
            return;
        }
        let pane = self.active;
        let title = self.language_pack.text(
            if folder {
                "NDRVault.NewFolderTitle"
            } else {
                "NDRVault.NewFileTitle"
            },
            if folder { "New folder" } else { "New file" },
        );
        let message = self.language_pack.text(
            if folder {
                "NDRVault.NewFolderPrompt"
            } else {
                "NDRVault.NewFilePrompt"
            },
            if folder {
                "Enter a folder name inside the encrypted container."
            } else {
                "Enter a file name inside the encrypted container."
            },
        );
        self.prompt_file_name(&title, &message, "", move |app, name, _| {
            let Some(name) = name.filter(|n| !n.is_empty()) else {
                return;
            };
            if !app.vault_prepare_write(pane) {
                return;
            }
            let result = app.vault_modify_metadata(pane, |vault, current| {
                if folder {
                    vault.add_folder(current, &name).map(|_| ())
                } else {
                    vault.add_file(current, &name, b"").map(|_| ())
                }
            });
            match result {
                Ok(()) => {
                    app.pending_focus[pane] = Some(name.clone());
                    app.refresh_vault(pane);
                    let title = if folder {
                        app.language_pack
                            .text("NDR.SEC_FOLDER_CREATED", "Encrypted folder created")
                    } else {
                        app.language_pack
                            .text("NDR.SEC_FILE_CREATED", "Encrypted file created")
                    };
                    app.completion_notice_operation(title, name);
                }
                Err(e) => {
                    app.status = super::remote_window::net_template(
                        app.language_pack.text(
                            "NDR.SEC_MODIFY_ERROR",
                            "Could not modify the encrypted folder: {error}",
                        ),
                        &[(
                            "error",
                            &super::vault_transfer_ui::vault_error_text(&app.language_pack, &e),
                        )],
                    )
                }
            }
        });
    }

    pub(super) fn vault_rename_item(&mut self) {
        if !self.vault_prepare_write(self.active) {
            return;
        }
        let pane = self.active;
        let Some(entry) = self.panes[pane]
            .entries
            .get(self.panes[pane].cursor)
            .cloned()
            .filter(|e| !e.is_parent())
        else {
            return;
        };
        let old = entry.name;
        let title = self.language_pack.text("NDRVault.RenameTitle", "Rename");
        let message = self
            .language_pack
            .text("NDRVault.RenamePrompt", "Enter a new name.");
        self.prompt_file_name(&title, &message, &old.clone(), move |app, new, _| {
            let Some(new) = new.filter(|n| !n.is_empty()) else {
                return;
            };
            if !app.vault_prepare_write(pane) {
                return;
            }
            #[cfg(feature = "winfsp-vault")]
            if app.vault_trees.iter().any(|tree| {
                app.panes[pane].vault.as_ref().is_some_and(|v| {
                    tree.vault_path == v.file && tree.is_open_item(v.folder(), &old)
                })
            }) {
                app.status = app.language_pack.text(
                    "NDR.SEC_CLOSE_THE_EXTERNAL_APPLICATION_BEFORE_RENAMING_THIS_ITEM",
                    "Close the external application before renaming this item.",
                );
                return;
            }
            let result = app.vault_modify_metadata(pane, |database, folder| {
                let items = database.list(folder)?;
                let id = items
                    .iter()
                    .find(|v| v.name == old)
                    .ok_or("Encrypted item was not found")?
                    .id;
                database.rename(id, &new)
            });
            match result {
                Ok(()) => {
                    app.pending_focus[pane] = Some(new.clone());
                    app.refresh_vault(pane);
                    app.completion_notice_operation(
                        app.language_pack
                            .text("NDR.SEC_RENAME_COMPLETED", "Rename completed"),
                        new,
                    );
                }
                Err(e) => {
                    app.status = super::remote_window::net_template(
                        app.language_pack.text(
                            "NDR.SEC_MODIFY_ERROR",
                            "Could not modify the encrypted folder: {error}",
                        ),
                        &[(
                            "error",
                            &super::vault_transfer_ui::vault_error_text(&app.language_pack, &e),
                        )],
                    )
                }
            }
        });
    }

    /// Explicit encrypted-only compaction. The user chooses when to incur
    /// the cost, leaving the normal fast delete and copy path unchanged.
    pub(super) fn vault_compact_confirm(&mut self) {
        let pane = self.active;
        let Some(expected_path) = self.panes[pane].vault.as_ref().map(|v| v.file.clone()) else {
            return;
        };
        #[cfg(feature = "winfsp-vault")]
        if self
            .vault_mounts
            .iter()
            .any(|mount| mount.vault_path == expected_path)
        {
            self.status = self.language_pack.text(
                "NDR.SEC_CLOSE_EXTERNALLY_OPENED_ENCRYPTED_FILES_BEFORE_MODIFYING_THE",
                "Close externally opened encrypted files before modifying the container.",
            );
            return;
        }
        if self.vault_transfer.is_some() {
            self.status = self.language_pack.text(
                "NDR.SEC_FINISH_THE_ENCRYPTED_TRANSFER_BEFORE_COMPACTING",
                "Finish the encrypted transfer before compacting.",
            );
            return;
        }
        let title = self
            .language_pack
            .text("NDRVault.DeleteTitle", "Encrypted folder");
        let prompt=self.language_pack.text("NDR.SEC_REBUILD_THE_CURRENT_NDR_WITHOUT_DELETED_RECORDS_THIS", "Rebuild the current .ndr without deleted records. This may take time; SSD remnants and external backups are not erased. Continue?");
        self.system_box(&title,&prompt,ndr::msgbox::MB_YESNO | ndr::msgbox::MB_ICONEXCLAMATION,
            move |app,confirmed,_|{
                if confirmed!=ndr::msgbox::IDYES { return; }
                // The confirmation belongs to this container, not whichever
                // encrypted folder the pane happens to display later.
                if !app.panes[pane].vault.as_ref().is_some_and(|v| v.file == expected_path) { return; }
                if app.vault_transfer.is_some() {
                    app.status = app.language_pack.text("NDR.SEC_FINISH_THE_ENCRYPTED_TRANSFER_BEFORE_COMPACTING", "Finish the encrypted transfer before compacting.");
                    return;
                }
                #[cfg(feature = "winfsp-vault")]
                {
                    let path = expected_path.clone();
                    if app.vault_mounts.iter().any(|mount| mount.vault_path == path) ||
                        app.vault_trees.iter().any(|tree|
                        tree.vault_path == path && tree.has_open_files()) {
                        app.status = app.language_pack.text("NDR.SEC_CLOSE_EXTERNAL_APPLICATIONS_USING_THIS_ENCRYPTED_DRIVE", "Close external applications using this encrypted drive.");
                        return;
                    }
                    let mut index = 0;
                    while index < app.vault_trees.len() {
                        if app.vault_trees[index].vault_path != path {
                            index += 1;
                            continue;
                        }
                        if let Err(error) = app.vault_trees[index].finish() {
                            app.status = app.language_pack.text("NDR.SEC_CANNOT_COMPACT_AN_ACTIVE_ENCRYPTED_DRIVE_ERROR", "Cannot compact an active encrypted drive: {error}").replace("{error}", &error);
                            return;
                        }
                        app.vault_trees.remove(index);
                    }
                }
                let Some(container)=app.panes[pane].vault.take() else{return;};
                let PaneVault{file,database,stack}=container;
                // The old container remains intact on any pre-swap error.
                // If compacting fails, close this view and allow the user to
                // reauthenticate safely rather than retaining stale handles.
                match database.compact() {
                    Ok(database)=>{
                        app.panes[pane].vault=Some(PaneVault{file,database,stack});
                        #[cfg(feature = "winfsp-vault")]
                        app.ensure_vault_tree(pane);
                        app.refresh_vault(pane);
                        app.status=app.language_pack.text("NDR.SEC_ENCRYPTED_FOLDER_COMPACTION_AND_INTEGRITY_VERIFICATION_COMPLETED", "Encrypted folder compaction and integrity verification completed.");
                        app.play_operation_completion_sound();
                        app.completion_notice_operation(app.language_pack.text("NDR.SEC_ENCRYPTED_FOLDER_COMPACTED", "Encrypted folder compacted"),
                            app.language_pack.text("NDR.SEC_ENCRYPTED_CONTAINER_REBUILT_AND_VERIFIED", "Encrypted container rebuilt and verified"));
                    }
                    Err(error)=>{
                        app.error_notice_operation(app.language_pack.text("NDR.SEC_ENCRYPTED_FOLDER_COMPACTION_FAILED", "Encrypted folder compaction failed"), error.clone());
                        let parent=file.parent().unwrap_or_else(||Path::new(".")).to_path_buf();
                        app.pending_focus[pane]=file.file_stem().map(|n|n.to_string_lossy().into_owned());
                        app.navigate(pane,parent,false);
                        app.status=app.language_pack.text("NDR.SEC_ENCRYPTED_FOLDER_COMPACTION_FAILED_ORIGINAL_RETAINED_IF_REPLACEMENT", "Encrypted folder compaction failed (original retained if replacement did not occur): {error}").replace("{error}", &error);
                    }
                }
            });
    }
    pub(super) fn vault_remove_items(&mut self) {
        let pane = self.active;
        let names: Vec<String> = self
            .target_entries(pane)
            .into_iter()
            .map(|e| e.name)
            .collect();
        if names.is_empty() {
            return;
        }
        let label = self
            .language_pack
            .text(
                "NDRVault.DeleteConfirm",
                "Permanently delete {count} encrypted items?",
            )
            .replace("{count}", &names.len().to_string());
        let title = self
            .language_pack
            .text("NDRVault.DeleteTitle", "Encrypted folder");
        self.system_box(&title, &label,
            ndr::msgbox::MB_YESNO | ndr::msgbox::MB_ICONEXCLAMATION, move |app, confirmed, _| {
                if confirmed != ndr::msgbox::IDYES { return; }
                #[cfg(not(feature = "winfsp-vault"))]
                let has_legacy = false;
                #[cfg(feature = "winfsp-vault")]
                let has_legacy = {
                    let Some(vault) = app.panes[pane].vault.as_ref() else { return };
                    // An in-use source may still be saved by its editor. Reject
                    // deletion of that source or its ancestor directory, while
                    // allowing unrelated files to be deleted immediately.
                    let folder = vault.folder();
                    let selected_mounted = app.vault_mounts.iter().any(|m|
                        m.vault_path == vault.file && m.parent_id == folder &&
                        names.iter().any(|name| ndr::vault::names_equal(name, &m.item_name)))
                        || app.vault_trees.iter().any(|tree|
                            tree.vault_path == vault.file && names.iter().any(|name|
                                tree.is_open_item(folder, name)));
                    if selected_mounted {
                        app.status = app.language_pack.text("NDR.SEC_AN_ENCRYPTED_ITEM_IS_OPEN_IN_AN_EXTERNAL", "An encrypted item is open in an external application.");
                        return;
                    }
                    app.vault_mounts.iter().any(|m| m.vault_path == vault.file)
                };
                let result = app.vault_modify_metadata(pane, |database, current_folder| {
                    let current = database.list(current_folder)?;
                    let chosen: Vec<_> = current.iter().filter(|item|
                        names.iter().any(|name| name == &item.name)).collect();
                    if chosen.len() != names.len() {
                        return Err("Encrypted selection changed before deletion".into());
                    }
                    if has_legacy && chosen.iter().any(|item| item.folder) {
                        return Err("Close connected legacy files before deleting a folder".into());
                    }
                    let ids: Vec<i64> = chosen.iter().map(|item| item.id).collect();
                    database.remove_many(&ids)
                });
                match result {
                    Ok(()) => {
                        app.refresh_vault(pane);
                        app.play_operation_completion_sound();
                        app.completion_notice_operation(app.language_pack.text("NDR.SEC_ENCRYPTED_ITEMS_DELETED", "Encrypted items deleted"),
                            app.language_pack.text("NDR.SEC_ITEMS_DELETED_COUNT", "Items deleted: {count}").replace("{count}", &names.len().to_string()));
                    }
                    Err(e) => {
                        eprintln!("NDR encrypted delete failed: {e}");
                        app.status = app.language_pack.text("NDR.SEC_COULD_NOT_DELETE_ENCRYPTED_ITEMS_CHECK_WHETHER_A", "Could not delete encrypted items. Check whether a file is still in use.");
                    },
                }
            });
    }

    /// Paste source bytes directly into the authenticated container without plaintext staging.
    pub(super) fn vault_paste_files(&mut self) {
        #[cfg(feature = "winfsp-vault")]
        if self
            .vault_mounts
            .iter()
            .any(|mount| mount.pane == self.active)
        {
            self.status = self.language_pack.text(
                "NDR.SEC_CLOSE_EXTERNALLY_OPENED_ENCRYPTED_FILES_BEFORE_MODIFYING_THE",
                "Close externally opened encrypted files before modifying the container.",
            );
            return;
        }
        let pane = self.active;
        let from_system = (self.clipboard_files_reader)()
            .ok()
            .filter(|(paths, _)| !paths.is_empty());
        let from_internal = self
            .clipboard
            .clone()
            .filter(|_| self.clipboard_sequence == Some(native::clipboard_sequence_number()));
        let Some((files, was_cut)) = from_system.or(from_internal) else {
            self.status = self
                .language_pack
                .text("NDRVault.NoPaste", "No files or folders to paste.");
            return;
        };
        // Ctrl+X from Explorer has the same meaning as F4: the original
        // disappears only after a complete authenticated encrypted commit.
        self.vault_transfer_from_local(1 - pane, pane, files, was_cut);
    }

    /// F3/F4 from an unlocked container behave like ordinary folder
    /// operations. Explicitly selecting Copy or Move is the user's consent
    /// to write the destination; only actual name conflicts need a dialog.
    pub(super) fn vault_export_to_other(&mut self, source: usize, moving: bool) {
        let names: Vec<String> = self
            .target_entries(source)
            .into_iter()
            .filter(|e| !e.is_parent())
            .map(|e| e.name)
            .collect();
        self.vault_export_named_to_other(source, names, moving);
    }

    fn vault_export_named_to_other(&mut self, source: usize, names: Vec<String>, moving: bool) {
        let target = 1 - source;
        // Navigation keeps the previous path until its new listing has been
        // accepted. Never capture that old path as an export destination
        // while a requested directory/tab or credential check is pending.
        // A same-folder refresh is already committed and remains usable.
        if self.panes[target].pending_local_navigation.is_some()
            || self
                .navigation_auth_pending
                .iter()
                .any(|(pane, generation, _)| {
                    *pane == target && *generation == self.panes[target].generation
                })
        {
            self.status = self.language_pack.text(
                "NDR.OP_JOB_FINISH_FIRST",
                "Finish the current operation first.",
            );
            return;
        }
        if moving {
            #[cfg(not(feature = "winfsp-vault"))]
            let has_legacy = false;
            #[cfg(feature = "winfsp-vault")]
            let has_legacy = {
                let Some(state) = self.panes[source].vault.as_ref() else {
                    return;
                };
                if self.vault_trees.iter().any(|tree| {
                    tree.vault_path == state.file
                        && names
                            .iter()
                            .any(|name| tree.is_open_item(state.folder(), name))
                }) {
                    self.status = self.language_pack.text(
                        "NDR.SEC_CANNOT_MOVE_A_FILE_OR_FOLDER_USED_BY",
                        "Cannot move a file or folder used by an external application.",
                    );
                    return;
                }
                let folder = state.folder();
                let relevant: Vec<_> = self
                    .vault_mounts
                    .iter()
                    .filter(|mount| mount.vault_path == state.file)
                    .collect();
                if !relevant.is_empty() {
                    // A running editor may still save the same file. Only move
                    // unrelated files; never remove a live file or its parent
                    // directory while a virtual-file writer can update it.
                    let overlaps = relevant.iter().any(|mount| {
                        mount.parent_id == folder
                            && names
                                .iter()
                                .any(|name| ndr::vault::names_equal(name, &mount.item_name))
                    });
                    let includes_folder = names.iter().any(|name| {
                        state
                            .database
                            .find_child(folder, name)
                            .ok()
                            .flatten()
                            .is_some_and(|item| item.folder)
                    });
                    if overlaps || includes_folder {
                        self.status = self.language_pack.text("NDR.SEC_CANNOT_MOVE_A_MOUNTED_FILE_OR_FOLDER_WHILE", "Cannot move a mounted file or folder while an external editor is connected.");
                        return;
                    }
                }
                !relevant.is_empty()
            };
            if !has_legacy && !self.vault_prepare_write(source) {
                return;
            }
        }
        {
            // Observe already committed edits before copying or moving a
            // file. Plaintext is written only to the selected destination.
            if let Some(vault) = self.panes[source].vault.as_mut() {
                if let Err(error) = vault.database.reload_after_mount() {
                    eprintln!("NDR vault export refresh failed: {error}");
                    self.status = self.language_pack.text(
                        "NDR.SEC_COULD_NOT_REFRESH_ENCRYPTED_FILES_FOR_EXPORT",
                        "Could not refresh encrypted files for export.",
                    );
                    return;
                }
            }
        }
        use super::vault_transfer_ui::VaultTransferKind;
        if self.panes[target].vault.is_some()
            || self.panes[target].archive.is_some()
            || self.panes[target].remote.is_some()
            || !self.panes[target].path.is_dir()
        {
            self.status = self.language_pack.text(
                "NDRVault.ExportInvalidTarget",
                "Export destination must be a regular directory.",
            );
            return;
        }
        if names.is_empty() {
            return;
        }
        self.begin_vault_transfer(
            VaultTransferKind::Export,
            source,
            target,
            moving,
            names,
            vec![],
            None,
        );
    }

    /// Import first, then remove local originals. Failure to delete a source
    /// never destroys the successfully encrypted copy; the status reports it.
    pub(super) fn vault_transfer_from_local(
        &mut self,
        source: usize,
        target: usize,
        files: Vec<PathBuf>,
        moving: bool,
    ) {
        #[cfg(feature = "winfsp-vault")]
        if self
            .vault_mounts
            .iter()
            .any(|mount| mount.pane == self.active)
        {
            self.status = self.language_pack.text(
                "NDR.SEC_CLOSE_EXTERNALLY_OPENED_ENCRYPTED_FILES_BEFORE_MODIFYING_THE",
                "Close externally opened encrypted files before modifying the container.",
            );
            return;
        }
        use super::vault_transfer_ui::VaultTransferKind;
        if files.is_empty() {
            return;
        }
        if !moving {
            return self.vault_import_paths(target, files);
        }
        let Some(names) = files
            .iter()
            .map(|file| {
                file.file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
            .collect::<Option<Vec<_>>>()
        else {
            self.status = self.language_pack.text(
                "NDRVault.InvalidImportPath",
                "Cannot transfer a path without a valid Unicode filename.",
            );
            return;
        };
        self.begin_vault_transfer(
            VaultTransferKind::Import,
            source,
            target,
            true,
            names,
            files,
            None,
        );
    }

    /// Explorer/another NDR panel dropped files onto an unlocked vault
    /// folder. Keep the destination as an authenticated item ID, not a
    /// physical container path that Windows might copy next to the vault.
    pub(super) fn vault_import_drop(
        &mut self,
        pane: usize,
        paths: Vec<PathBuf>,
        destination: &Path,
        moving: bool,
    ) {
        let Some(state) = self.panes[pane].vault.as_ref() else {
            return;
        };
        let current = state.virtual_path();
        // Both the displayed vault address and the real mounted drive are
        // accepted. This prevents pane row drops from silently failing when
        // Entry.path points to the authenticated Windows filesystem.
        let mounted = self
            .vault_has_filesystem(pane)
            .then(|| self.command_directory(pane));
        let folder = if destination == current || mounted.as_deref() == Some(destination) {
            state.folder()
        } else if destination.parent() == Some(current.as_path())
            || mounted
                .as_ref()
                .is_some_and(|path| destination.parent() == Some(path.as_path()))
        {
            let Some(name) = destination.file_name().and_then(|n| n.to_str()) else {
                return;
            };
            let Ok(Some(child)) = state.database.find_child(state.folder(), name) else {
                return;
            };
            if !child.folder {
                return;
            }
            child.id
        } else {
            self.status = self.language_pack.text(
                "NDR.SEC_CHOOSE_A_DESTINATION_INSIDE_THE_ENCRYPTED_FOLDER",
                "Choose a destination inside the encrypted folder.",
            );
            return;
        };
        #[cfg(feature = "winfsp-vault")]
        if let Some(tree) = self
            .vault_trees
            .iter()
            .find(|m| m.vault_path == state.file && !m.is_revoked())
        {
            let relative = state
                .database
                .relative_folder_path(folder)
                .unwrap_or_default();
            let target = tree
                .mount_root
                .join(relative)
                .to_string_lossy()
                .trim_end_matches(['\\', '/'])
                .to_lowercase();
            if paths.iter().any(|path| {
                path.is_dir() && {
                    let src = path
                        .to_string_lossy()
                        .trim_end_matches(['\\', '/'])
                        .to_lowercase();
                    target == src || target.starts_with(&(src + "\\"))
                }
            }) {
                self.status = self.language_pack.text(
                    "NDR.SEC_CANNOT_COPY_A_FOLDER_INTO_ITSELF_OR_ONE",
                    "Cannot copy a folder into itself or one of its descendants.",
                );
                return;
            }
        }
        let Some(names) = paths
            .iter()
            .map(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        if paths.is_empty() {
            return;
        }
        self.begin_vault_transfer(
            super::vault_transfer_ui::VaultTransferKind::Import,
            1 - pane,
            pane,
            moving,
            names,
            paths,
            Some(folder),
        );
    }

    pub(super) fn vault_import_paths(&mut self, pane: usize, files: Vec<PathBuf>) {
        #[cfg(feature = "winfsp-vault")]
        if self
            .vault_mounts
            .iter()
            .any(|mount| mount.pane == self.active)
        {
            self.status = self.language_pack.text(
                "NDR.SEC_CLOSE_EXTERNALLY_OPENED_ENCRYPTED_FILES_BEFORE_MODIFYING_THE",
                "Close externally opened encrypted files before modifying the container.",
            );
            return;
        }
        use super::vault_transfer_ui::VaultTransferKind;
        if files.is_empty() {
            return;
        }
        let Some(names) = files
            .iter()
            .map(|file| {
                file.file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
            .collect::<Option<Vec<_>>>()
        else {
            self.status = self.language_pack.text(
                "NDRVault.InvalidImportPath",
                "Cannot transfer a path without a valid Unicode filename.",
            );
            return;
        };
        self.begin_vault_transfer(
            VaultTransferKind::Import,
            1 - pane,
            pane,
            false,
            names,
            files,
            None,
        );
    }
}

impl App {
    /// Move/copy inside a single SQLCipher container; no plaintext staging.
    pub(super) fn vault_transfer_between_panes(
        &mut self,
        source: usize,
        target: usize,
        moving: bool,
    ) {
        #[cfg(feature = "winfsp-vault")]
        if self
            .vault_mounts
            .iter()
            .any(|mount| mount.pane == self.active)
        {
            self.status = self.language_pack.text(
                "NDR.SEC_CLOSE_EXTERNALLY_OPENED_ENCRYPTED_FILES_BEFORE_MODIFYING_THE",
                "Close externally opened encrypted files before modifying the container.",
            );
            return;
        }
        use super::vault_transfer_ui::VaultTransferKind;
        let names: Vec<String> = self
            .target_entries(source)
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        if names.is_empty() {
            return;
        }
        let same_container = {
            let a = self.panes[source].vault.as_ref().unwrap();
            let b = self.panes[target].vault.as_ref().unwrap();
            match (
                std::fs::canonicalize(&a.file),
                std::fs::canonicalize(&b.file),
            ) {
                (Ok(left), Ok(right)) => left == right,
                _ => true,
            }
        };
        if same_container {
            self.status = self.language_pack.text(
                "NDRVault.SameContainer",
                "Open two different encrypted containers for cross-container transfer.",
            );
            return;
        }
        self.begin_vault_transfer(
            VaultTransferKind::Between,
            source,
            target,
            moving,
            names,
            vec![],
            None,
        );
    }

    pub(super) fn vault_transfer_inside(&mut self, moving: bool) {
        #[cfg(feature = "winfsp-vault")]
        if self
            .vault_mounts
            .iter()
            .any(|mount| mount.pane == self.active)
        {
            self.status = self.language_pack.text(
                "NDR.SEC_CLOSE_EXTERNALLY_OPENED_ENCRYPTED_FILES_BEFORE_MODIFYING_THE",
                "Close externally opened encrypted files before modifying the container.",
            );
            return;
        }
        use super::vault_transfer_ui::VaultTransferKind;
        let pane = self.active;
        let names: Vec<String> = self
            .target_entries(pane)
            .into_iter()
            .map(|item| item.name)
            .collect();
        if names.is_empty() {
            return;
        }
        let title = self.language_pack.text(
            if moving {
                "NDRVault.InsideMoveTitle"
            } else {
                "NDRVault.InsideCopyTitle"
            },
            if moving {
                "Move within encrypted container"
            } else {
                "Copy within encrypted container"
            },
        );
        let message = self.language_pack.text(
            "NDRVault.InsidePrompt",
            "Destination path relative to container root (e.g. documents/archive or /)",
        );
        self.prompt(
            &title,
            &message,
            "/",
            None,
            false,
            move |app, destination, _| {
                let Some(destination) = destination else {
                    return;
                };
                let Some(state) = app.panes[pane].vault.as_mut() else {
                    return;
                };
                match state.database.resolve_folder(&destination) {
                    Ok(folder) => app.begin_vault_transfer(
                        VaultTransferKind::Inside,
                        pane,
                        pane,
                        moving,
                        names,
                        vec![],
                        Some(folder),
                    ),
                    Err(error) => {
                        app.status = format!(
                            "{}: {error}",
                            app.language_pack
                                .text("NDRVault.InsideFailed", "Encrypted folder operation failed")
                        )
                    }
                }
            },
        );
    }
}

impl Drop for VaultDialog {
    fn drop(&mut self) {
        self.folder_name.zeroize();
        self.password.zeroize();
        self.confirmation.zeroize();
        if let Some((_, body)) = &mut self.text {
            body.zeroize();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_recursive_name_search_is_scoped_and_purged_on_lock() {
        use super::super::original_dialogs::{DialogKind, DialogResult};
        let (root, ctx, mut app) = super::super::tools_tests::fixture("vault-name-search", "ko");
        let path = root.join("left/private.ndr");
        let mut database = Vault::create(&path, "search fixture password".into()).unwrap();
        let docs = database.add_folder(1, "documents").unwrap();
        let reports = database.add_folder(docs, "reports").unwrap();
        let other = database.add_folder(1, "other").unwrap();
        database.add_file(reports, "hit.txt", b"protected").unwrap();
        let outside = database.add_file(other, "hit.txt", b"outside").unwrap();
        assert!(database.search_name_location(docs, outside).is_err());
        app.attach_vault(0, PaneVault::new(path.clone(), database));
        app.active = 0;
        app.navigate_address(0, &path.join("documents").to_string_lossy());
        app.dispatch("search", &ctx);
        assert!(matches!(
            app.original_dialogs.last().map(|d| &d.kind),
            Some(DialogKind::Prompt { .. })
        ));
        app.answer_dialog(DialogResult::Text(Some("hit.txt".into())), &ctx);
        let Some(DialogKind::Choice(choice)) = app.original_dialogs.last().map(|d| &d.kind) else {
            panic!("missing search results")
        };
        assert_eq!(choice.options.len(), 1);
        assert_eq!(
            Path::new(&choice.options[0]),
            Path::new("documents/reports/hit.txt")
        );
        app.answer_dialog(DialogResult::Choice(Some(0)), &ctx);
        assert_eq!(app.panes[0].vault.as_ref().unwrap().folder(), reports);
        assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, "hit.txt");
        app.dispatch("search", &ctx);
        app.answer_dialog(DialogResult::Text(Some("*".into())), &ctx);
        assert!(matches!(
            app.original_dialogs.last().map(|d| &d.kind),
            Some(DialogKind::Choice(_))
        ));
        app.discard_vault(0);
        assert!(app.panes[0].vault.is_none());
        assert!(
            app.original_dialogs
                .iter()
                .all(|d| d.vault_search_pane != Some(0))
        );
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn batch45083_vault_crumbs_and_address_roundtrip_without_leaving_session() {
        let (root, ctx, mut app) = super::super::tools_tests::fixture("vault-crumbs", "ko");
        let path = root.join("left/private.ndr");
        let mut database = Vault::create(&path, "breadcrumb test password".into()).unwrap();
        let a = database.add_folder(1, "documents").unwrap();
        let b = database.add_folder(a, "reports").unwrap();
        database.add_file(b, "report.txt", b"protected").unwrap();
        app.attach_vault(0, PaneVault::new(path.clone(), database));
        let target = path.join("documents").join("reports");
        app.navigate_address(0, &target.to_string_lossy());
        assert_eq!(app.panes[0].vault.as_ref().unwrap().folder(), b);
        assert_eq!(app.address_text(0), target.to_string_lossy());
        let segments = app.crumb_segments(0);
        let labels: Vec<_> = segments.iter().map(|s| s.label.as_str()).collect();
        assert!(labels.ends_with(&["private.ndr", "documents", "reports"]));
        assert!(
            segments.iter().rev().take(3).all(|s| s.folder.is_none()),
            "virtual folders must not use the shell directory reader"
        );
        app.begin_address_edit(0, &ctx);
        assert_eq!(app.panes[0].address, target.to_string_lossy());
        app.end_address_edit(0);
        app.navigate_address(0, &path.join("missing").to_string_lossy());
        assert_eq!(app.panes[0].vault.as_ref().unwrap().folder(), b);
        let parent = app
            .crumb_segments(0)
            .into_iter()
            .find(|s| s.label == "documents")
            .unwrap();
        app.go_crumb(0, parent.target);
        assert_eq!(app.panes[0].vault.as_ref().unwrap().folder(), a);
        let stale = super::super::pane_chrome::CrumbTarget::Vault {
            file: path.clone(),
            depth: 2,
            folder: b,
        };
        app.go_crumb(0, stale);
        assert_eq!(app.panes[0].vault.as_ref().unwrap().folder(), a);
        app.navigate_address(0, &path.to_string_lossy());
        assert_eq!(app.panes[0].vault.as_ref().unwrap().folder(), 1);
        app.discard_vault(0);
        assert!(app.panes[0].vault.is_none());
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn vault_ctrl_c_and_ctrl_v_export_selected_item_without_copying_ndr_path() {
        let (root, ctx, mut app) =
            super::super::tools_tests::fixture("vault-internal-clipboard", "ko");
        let path = root.join("right/clipboard.ndr");
        let mut database = Vault::create(&path, "clipboard test password".into()).unwrap();
        database
            .add_file(1, "only-this.txt", b"test payload")
            .unwrap();
        database
            .add_file(1, "not-selected.txt", b"other payload")
            .unwrap();
        app.attach_vault(1, PaneVault::new(path.clone(), database));
        app.active = 1;
        app.panes[1].cursor = app.panes[1]
            .entries
            .iter()
            .position(|e| e.name == "only-this.txt")
            .unwrap();
        app.dispatch("copy", &ctx);
        assert_eq!(
            app.archive_menu_state().item("paste"),
            (true, true),
            "the Edit menu must enable Paste after Ctrl+C inside an unlocked vault"
        );
        assert!(
            app.list_menu_items(1)
                .iter()
                .flatten()
                .any(|(_, id, enabled)| *id == "paste" && *enabled),
            "the vault right-click menu must not disable Paste"
        );
        let (pane, file, folder, names, cut, _) = app.vault_clipboard.as_ref().unwrap();
        assert_eq!(*pane, 1);
        assert_eq!(*file, path);
        assert_eq!(*folder, 1);
        assert_eq!(names, &vec!["only-this.txt".to_string()]);
        assert!(!cut);
        assert!(
            app.clipboard.is_none(),
            "no CF_HDROP of the physical .ndr container is allowed"
        );
        app.active = 0;
        app.dispatch("paste", &ctx);
        assert!(
            app.msgboxes.is_empty(),
            "copying from an unlocked vault must not prompt"
        );
        finish_transfer(&mut app);
        assert_eq!(
            std::fs::read(root.join("left/only-this.txt")).unwrap(),
            b"test payload"
        );
        assert!(!root.join("left/not-selected.txt").exists());
        assert!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .find_child(1, "only-this.txt")
                .unwrap()
                .is_some(),
            "Ctrl+C must not delete the encrypted original"
        );
        app.active = 1;
        app.panes[1].cursor = app.panes[1]
            .entries
            .iter()
            .position(|e| e.name == "not-selected.txt")
            .unwrap();
        app.dispatch("cut", &ctx);
        assert!(
            app.vault_clipboard.as_ref().unwrap().4,
            "Ctrl+X marks virtual move"
        );
        app.active = 0;
        app.dispatch("paste", &ctx);
        assert!(
            app.msgboxes.is_empty(),
            "moving from an unlocked vault must not prompt"
        );
        finish_transfer(&mut app);
        assert_eq!(
            std::fs::read(root.join("left/not-selected.txt")).unwrap(),
            b"other payload"
        );
        assert!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .find_child(1, "not-selected.txt")
                .unwrap()
                .is_none(),
            "Ctrl+X removes the original only after export succeeds"
        );
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn explorer_drop_to_unlocked_vault_imports_files_and_folders_without_prompt() {
        let (root, _ctx, mut app) = super::super::tools_tests::fixture("vault-explorer-drop", "ko");
        let encrypted = root.join("right/drop.ndr");
        let mut database = Vault::create(&encrypted, "drop test password 123".into()).unwrap();
        database.add_folder(1, "nested").unwrap();
        app.attach_vault(1, PaneVault::new(encrypted, database));
        let current = app.panes[1].vault.as_ref().unwrap().virtual_path();
        let source_file = root.join("left/alpha.txt");
        app.handle_drop(
            1,
            vec![source_file.clone()],
            current.clone(),
            egui::Modifiers::default(),
        );
        assert!(app.msgboxes.is_empty(), "drop has no security confirmation");
        assert!(source_file.is_file(), "a copy leaves the original intact");
        finish_transfer(&mut app);
        let item = app.panes[1]
            .vault
            .as_mut()
            .unwrap()
            .database
            .find_child(1, "alpha.txt")
            .unwrap()
            .unwrap();
        assert_eq!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .read_file(item.id)
                .unwrap(),
            b"alpha.txt"
        );
        let folder_source = root.join("left/folder1");
        app.handle_drop(
            1,
            vec![folder_source.clone()],
            current.join("nested"),
            egui::Modifiers::default(),
        );
        finish_transfer(&mut app);
        let nested = app.panes[1]
            .vault
            .as_mut()
            .unwrap()
            .database
            .find_child(1, "nested")
            .unwrap()
            .unwrap()
            .id;
        assert!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .find_child(nested, "folder1")
                .unwrap()
                .is_some()
        );
        let moved = root.join("left/move-by-shift.txt");
        std::fs::write(&moved, b"move safely").unwrap();
        let mut shift = egui::Modifiers::default();
        shift.shift = true;
        app.handle_drop(1, vec![moved.clone()], current, shift);
        assert!(
            moved.is_file(),
            "move must not delete before encrypted commit"
        );
        finish_transfer(&mut app);
        assert!(
            !moved.exists(),
            "Shift+drop removes source after verified import"
        );
        let item = app.panes[1]
            .vault
            .as_mut()
            .unwrap()
            .database
            .find_child(1, "move-by-shift.txt")
            .unwrap()
            .unwrap();
        assert_eq!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .read_file(item.id)
                .unwrap(),
            b"move safely"
        );
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unlocked_vault_space_and_other_selection_shortcuts_work() {
        let (root, ctx, mut app) =
            super::super::tools_tests::fixture("vault-keyboard-selection", "ko");
        let path = root.join("right/keys.ndr");
        let mut vault = Vault::create(&path, "keyboard test passphrase".into()).unwrap();
        vault.add_file(1, "first.txt", b"a").unwrap();
        vault.add_file(1, "second.txt", b"b").unwrap();
        vault.add_file(1, "third.txt", b"c").unwrap();
        app.attach_vault(1, PaneVault::new(path, vault));
        app.active = 1;
        let first = app.panes[1]
            .entries
            .iter()
            .position(|e| e.name == "first.txt")
            .unwrap();
        app.panes[1].cursor = first;
        app.dispatch("select", &ctx); // Space
        assert!(
            app.panes[1].selected.contains(&first),
            "Space must mark current file"
        );
        let second = app.panes[1].cursor;
        assert_ne!(second, first, "Space must move cursor to next file");
        app.dispatch("select", &ctx);
        assert!(
            app.panes[1].selected.contains(&second),
            "second Space must mark another file"
        );
        assert_eq!(app.panes[1].selected.len(), 2);
        app.dispatch("invertSelection", &ctx);
        assert!(!app.panes[1].selected.contains(&first));
        app.dispatch("selectAll", &ctx);
        // It may cycle all-file marks or clear depending on earlier marks;
        // exercising it in a vault must never produce a blocked-command error.
        assert!(!app.status.contains("not available"));
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unlocked_vault_space_multiselect_f8_deletes_selected_files() {
        let (root, ctx, mut app) =
            super::super::tools_tests::fixture("vault-space-f8-multidelete", "ko");
        let path = root.join("right/multidelete.ndr");
        let mut vault = Vault::create(&path, "space delete test password".into()).unwrap();
        for name in ["first.txt", "second.txt", "untouched.txt"] {
            vault.add_file(1, name, name.as_bytes()).unwrap();
        }
        app.attach_vault(1, PaneVault::new(path, vault));
        app.active = 1;
        let first = app.panes[1]
            .entries
            .iter()
            .position(|e| e.name == "first.txt")
            .unwrap();
        app.panes[1].cursor = first;
        app.dispatch("select", &ctx);
        app.dispatch("select", &ctx);
        assert_eq!(app.panes[1].selected.len(), 2, "Space must mark two files");
        let selected_names: Vec<_> = app.panes[1]
            .selected
            .iter()
            .map(|i| app.panes[1].entries[i].name.clone())
            .collect();
        // External editor saves should not wipe the user's active marks.
        app.refresh_vault(1);
        assert_eq!(
            app.panes[1].selected.len(),
            2,
            "a background filesystem refresh must preserve selected names"
        );
        app.dispatch("deletePermanent", &ctx);
        assert_eq!(app.msgboxes.len(), 1, "F8 should confirm selected deletion");
        app.answer_message_box(ndr::msgbox::IDYES, &ctx);
        let state = app.panes[1].vault.as_mut().unwrap();
        for name in selected_names {
            assert!(
                state.database.find_child(1, &name).unwrap().is_none(),
                "selected file was not deleted: {name}"
            );
        }
        assert!(
            state
                .database
                .find_child(1, "untouched.txt")
                .unwrap()
                .is_some()
        );
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "winfsp-vault")]
    #[test]
    #[ignore = "requires installed WinFsp driver and a free drive letter; disposable vault only"]
    fn unlocked_vault_advanced_rename_and_archive_extract_update_encrypted_data() {
        use super::super::original_dialogs::DialogKind;
        let (root, ctx, mut app) =
            super::super::tools_tests::fixture("vault-advanced-rename-unzip", "ko");
        let seven = std::env::current_dir()
            .unwrap()
            .join("Resources/Tools/7zip/7za.exe");
        assert!(
            seven.is_file(),
            "bundled 7-Zip required for archive interop test"
        );
        std::fs::write(root.join("left/payload.txt"), b"decompress inside vault").unwrap();
        let local_zip = root.join("left/to-extract.zip");
        let output = std::process::Command::new(&seven)
            .arg("a")
            .arg("-tzip")
            .arg("-y")
            .arg(&local_zip)
            .arg("payload.txt")
            .current_dir(root.join("left"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "7za create fixture: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let encrypted = root.join("right/tools.ndr");
        let mut database = Vault::create(&encrypted, "tools test password 2026".into()).unwrap();
        database.add_file(1, "alpha.txt", b"a").unwrap();
        database.add_file(1, "beta.txt", b"b").unwrap();
        database
            .add_file(1, "to-extract.zip", &std::fs::read(&local_zip).unwrap())
            .unwrap();
        app.attach_vault(1, PaneVault::new(encrypted.clone(), database));
        let tree = super::super::vault_winfsp::VaultTreeMount::start(
            encrypted.clone(),
            &app.panes[1].vault.as_ref().unwrap().database,
            std::sync::Arc::new(std::sync::Mutex::new(())),
            &[],
        )
        .unwrap();
        let drive = tree.mount_root.clone();
        app.vault_trees.push(tree);
        app.active = 1;
        app.panes[1].selected = app.panes[1]
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.name == "alpha.txt" || entry.name == "beta.txt")
            .map(|(row, _)| row)
            .collect();
        app.dispatch("advancedRename", &ctx);
        let form = match &app
            .original_dialogs
            .last()
            .expect("advanced rename dialog")
            .kind
        {
            DialogKind::AdvancedRename(form) => form,
            _ => panic!("vault advanced rename must show the normal rename dialog"),
        };
        assert_eq!(form.paths.len(), 2);
        assert!(form.paths.iter().all(|path| path.starts_with(&drive)));
        app.edit_dialog_kind(|kind| {
            if let DialogKind::AdvancedRename(form) = kind {
                form.editor.action = "Insert".into();
                form.editor.position = "Prefix".into();
                form.editor.text = "new_".into();
            }
        });
        app.add_rename_rule();
        app.commit_advanced_rename();
        assert_eq!(app.msgboxes.len(), 1);
        app.answer_message_box(ndr::msgbox::IDYES, &ctx);
        if !app.original_dialogs.is_empty() {
            eprintln!(
                "ADVANCED RENAME ERROR: {}",
                app.msgboxes
                    .iter()
                    .map(|dialog| dialog.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" | ")
            );
        }
        assert!(
            app.original_dialogs.is_empty(),
            "advanced rename must commit"
        );
        assert!(drive.join("new_alpha.txt").is_file());
        assert!(drive.join("new_beta.txt").is_file());
        assert!(!drive.join("alpha.txt").exists());
        assert!(!drive.join("beta.txt").exists());
        app.refresh_vault(1);
        app.panes[1].selected.clear();
        app.panes[1].cursor = app.panes[1]
            .entries
            .iter()
            .position(|entry| entry.name == "to-extract.zip")
            .unwrap();
        app.dispatch("extractCurrent", &ctx);
        assert!(
            app.job.is_some(),
            "vault extraction did not start: status={} messageboxes={:?}",
            app.status,
            app.msgboxes
                .iter()
                .map(|d| d.text.as_str())
                .collect::<Vec<_>>()
        );
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(40);
        while app.job.as_ref().is_some_and(|job| !job.finished) {
            assert!(
                std::time::Instant::now() < limit,
                "decompression to the mounted encrypted folder timed out"
            );
            app.poll(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        app.poll(&ctx);
        if !drive.join("payload.txt").is_file() {
            let outcome = app.job.as_ref().map(|job| {
                format!(
                    "job finished={} fatal={:?} errors={:?}",
                    job.finished, job.fatal, job.errors
                )
            });
            panic!(
                "vault extraction did not create payload: status={} job={:?} messages={:?}",
                app.status,
                outcome,
                app.msgboxes
                    .iter()
                    .map(|d| d.text.as_str())
                    .collect::<Vec<_>>()
            );
        }
        app.vault_mount_ui(&ctx);
        assert_eq!(
            std::fs::read(drive.join("payload.txt")).unwrap(),
            b"decompress inside vault",
            "decompression must write into the authenticated virtual directory"
        );
        let state = app.panes[1].vault.as_mut().unwrap();
        state.database.reload_after_mount().unwrap();
        let extracted = state
            .database
            .find_child(1, "payload.txt")
            .unwrap()
            .unwrap();
        assert_eq!(
            state.database.read_file(extracted.id).unwrap(),
            b"decompress inside vault"
        );
        let renamed = state
            .database
            .find_child(1, "new_alpha.txt")
            .unwrap()
            .unwrap();
        assert_eq!(state.database.read_file(renamed.id).unwrap(), b"a");
        let zipped = drive.join("from-vault.zip");
        ndr::archive::create(
            &[drive.join("new_alpha.txt"), drive.join("payload.txt")],
            &zipped,
            None,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap_or_else(|error| panic!("create ZIP from encrypted folder: {error}"));
        assert!(
            zipped.is_file(),
            "ZIP output must be written inside the encrypted virtual drive"
        );
        let contents = ndr::archive::list(&zipped, None)
            .unwrap_or_else(|error| panic!("read ZIP created inside encrypted folder: {error}"));
        assert!(contents.iter().any(|entry| entry.key == "payload.txt"));
        assert!(contents.iter().any(|entry| entry.key == "new_alpha.txt"));
        let state = &mut app.panes[1].vault.as_mut().unwrap().database;
        state.reload_after_mount().unwrap();
        assert!(
            state.find_child(1, "from-vault.zip").unwrap().is_some(),
            "new ZIP must be persisted inside authenticated vault index"
        );
        for tree in &mut app.vault_trees {
            tree.finish().unwrap();
        }
        app.vault_trees.clear();
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "winfsp-vault")]
    #[test]
    #[ignore = "requires installed WinFsp driver and a free drive letter; disposable vault only"]
    fn unlocked_vault_attribute_dialog_writes_authenticated_metadata() {
        use super::super::original_dialogs::{AttributeAction, DialogKind};
        use std::os::windows::fs::MetadataExt;
        let (root, ctx, mut app) = super::super::tools_tests::fixture("vault-attributes-app", "ko");
        let encrypted = root.join("right/attr.ndr");
        let mut vault = Vault::create(&encrypted, "attributes app password 2026".into()).unwrap();
        vault.add_file(1, "normal.txt", b"normal content").unwrap();
        app.attach_vault(1, PaneVault::new(encrypted.clone(), vault));
        let tree = super::super::vault_winfsp::VaultTreeMount::start(
            encrypted.clone(),
            &app.panes[1].vault.as_ref().unwrap().database,
            std::sync::Arc::new(std::sync::Mutex::new(())),
            &[],
        )
        .unwrap();
        let working = tree.mount_root.clone();
        app.vault_trees.push(tree);
        app.refresh_vault(1);
        app.active = 1;
        app.panes[1].cursor = app.panes[1]
            .entries
            .iter()
            .position(|entry| entry.name == "normal.txt")
            .unwrap();
        assert_eq!(
            app.panes[1].entries[app.panes[1].cursor].path,
            working.join("normal.txt"),
            "vault list must use the genuine Windows path"
        );
        app.dispatch("attributes", &ctx);
        assert!(
            matches!(
                app.original_dialogs.last().map(|d| &d.kind),
                Some(DialogKind::Attributes(_))
            ),
            "unlocked vault must show the standard NDR attributes dialog"
        );
        app.edit_attribute_form(|form| {
            form.read_only = Some(true);
            form.hidden = Some(true);
            form.change_time = true;
            form.date = chrono::NaiveDate::from_ymd_opt(2020, 1, 2).unwrap();
            form.time = chrono::NaiveTime::from_hms_opt(3, 4, 5).unwrap();
        });
        app.submit_attributes(AttributeAction::Apply, &ctx);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            app.poll(&ctx);
            let metadata = std::fs::metadata(working.join("normal.txt")).unwrap();
            if metadata.file_attributes() & 3 == 3 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "NDR attributes dialog did not apply to the mounted encrypted file"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let expected = chrono::NaiveDate::from_ymd_opt(2020, 1, 2)
            .unwrap()
            .and_hms_opt(3, 4, 5)
            .unwrap()
            .and_local_timezone(chrono::Local)
            .earliest()
            .unwrap();
        let metadata = std::fs::metadata(working.join("normal.txt")).unwrap();
        assert_eq!(
            metadata.modified().unwrap(),
            std::time::SystemTime::from(expected)
        );
        app.vault_mount_ui(&ctx);
        let item = app.panes[1]
            .vault
            .as_mut()
            .unwrap()
            .database
            .find_child(1, "normal.txt")
            .unwrap()
            .unwrap();
        assert_eq!(item.attributes & 3, 3);
        for tree in &mut app.vault_trees {
            tree.finish().unwrap();
        }
        app.vault_trees.clear();
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "winfsp-vault")]
    #[test]
    #[ignore = "requires installed WinFsp driver and a free drive letter; disposable vault only"]
    fn unlocked_vault_delete_via_ndr_toolbar_and_explorer_is_persistent() {
        let (root, ctx, mut app) =
            super::super::tools_tests::fixture("vault-deletion-with-tree", "ko");
        let path = root.join("right/deletion.ndr");
        let mut database = Vault::create(&path, "deletion test password 2026".into()).unwrap();
        database.add_file(1, "keep.txt", b"keep this").unwrap();
        database.add_file(1, "remove.txt", b"remove this").unwrap();
        let sub = database.add_folder(1, "remove-folder").unwrap();
        database.add_file(sub, "inside.txt", b"inside").unwrap();
        app.attach_vault(1, PaneVault::new(path.clone(), database));
        let tree = super::super::vault_winfsp::VaultTreeMount::start(
            path.clone(),
            &app.panes[1].vault.as_ref().unwrap().database,
            std::sync::Arc::new(std::sync::Mutex::new(())),
            &[],
        )
        .unwrap();
        let drive = tree.mount_root.clone();
        app.vault_trees.push(tree);
        app.active = 1;
        for name in ["remove.txt", "remove-folder"] {
            app.panes[1].cursor = app.panes[1]
                .entries
                .iter()
                .position(|entry| entry.name == name)
                .expect("selected item in vault panel");
            app.dispatch("deleteToolbar", &ctx);
            assert_eq!(
                app.msgboxes.len(),
                1,
                "confirmation should appear for {name}"
            );
            app.answer_message_box(ndr::msgbox::IDYES, &ctx);
            let state = app.panes[1].vault.as_mut().unwrap();
            state.database.reload_after_mount().unwrap();
            assert!(
                state.database.find_child(1, name).unwrap().is_none(),
                "NDR toolbar deletion failed for {name}: status={}",
                app.status
            );
            assert!(
                !drive.join(name).exists(),
                "Explorer should no longer see NDR-deleted {name}"
            );
        }
        assert_eq!(std::fs::read(drive.join("keep.txt")).unwrap(), b"keep this");
        std::fs::remove_file(drive.join("keep.txt")).unwrap();
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            app.vault_mount_ui(&ctx);
            let state = app.panes[1].vault.as_mut().unwrap();
            state.database.reload_after_mount().unwrap();
            if state.database.find_child(1, "keep.txt").unwrap().is_none() {
                break;
            }
            assert!(
                std::time::Instant::now() < limit,
                "Explorer deletion did not persist"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        for tree in &mut app.vault_trees {
            tree.finish().unwrap();
        }
        app.vault_trees.clear();
        drop(app);
        let mut reopened = Vault::unlock(&path, "deletion test password 2026".into()).unwrap();
        assert!(
            reopened.list(1).unwrap().is_empty(),
            "all removals must survive vault reopening"
        );
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "winfsp-vault")]
    #[test]
    #[ignore = "requires installed WinFsp driver and a free drive letter; disposable vault only"]
    fn unlocked_vault_full_drive_supports_explorer_and_ndr_transfer_without_warning() {
        use std::io::Write;
        let (root, ctx, mut app) =
            super::super::tools_tests::fixture("full-vault-app-interop", "ko");
        let path = root.join("right/full.ndr");
        let mut database = Vault::create(&path, "interop test passphrase 2026".into()).unwrap();
        database.add_file(1, "secret.txt", b"original").unwrap();
        app.attach_vault(1, PaneVault::new(path.clone(), database));
        let tree = super::super::vault_winfsp::VaultTreeMount::start(
            path.clone(),
            &app.panes[1].vault.as_ref().unwrap().database,
            std::sync::Arc::new(std::sync::Mutex::new(())),
            &[],
        )
        .unwrap();
        let drive = tree.mount_root.clone();
        app.vault_trees.push(tree);
        assert_eq!(
            std::fs::read(drive.join("secret.txt")).unwrap(),
            b"original"
        );
        // File from outside NDR copied onto the connected encrypted drive.
        std::fs::copy(root.join("left/alpha.txt"), drive.join("imported.txt")).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            app.vault_mount_ui(&ctx);
            if app.panes[1]
                .entries
                .iter()
                .any(|e| e.name == "imported.txt")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "NDR did not refresh after Explorer copy"
            );
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        app.active = 1;
        app.panes[1].cursor = app.panes[1]
            .entries
            .iter()
            .position(|e| e.name == "secret.txt")
            .unwrap();
        app.dispatch("copyToOther", &ctx);
        assert!(
            app.msgboxes.is_empty(),
            "explicit F3 needs no plaintext warning"
        );
        finish_transfer(&mut app);
        assert_eq!(
            std::fs::read(root.join("left/secret.txt")).unwrap(),
            b"original"
        );
        app.active = 1;
        app.panes[1].cursor = app.panes[1]
            .entries
            .iter()
            .position(|e| e.name == "secret.txt")
            .unwrap();
        app.dispatch("copy", &ctx);
        assert!(app.vault_clipboard.is_some());
        app.begin_file_drag(1, app.panes[1].cursor, false, egui::Modifiers::default());
        assert!(
            app.file_drag
                .as_ref()
                .is_some_and(|drag| drag.paths.iter().any(|p| p == &drive.join("secret.txt"))),
            "outward drag must advertise a real WinFsp path, never the physical .ndr"
        );
        app.file_drag = None;
        let mut held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(drive.join("secret.txt"))
            .unwrap();
        app.vault_modify_metadata(1, |vault, folder| {
            vault.add_folder(folder, "while-editor-open").map(|_| ())
        })
        .unwrap();
        held.write_all(b"updated").unwrap();
        held.set_len(b"updated".len() as u64).unwrap();
        held.sync_all().unwrap();
        drop(held);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            app.vault_mount_ui(&ctx);
            let state = app.panes[1].vault.as_mut().unwrap();
            state.database.reload_after_mount().unwrap();
            if state
                .database
                .read_file(
                    state
                        .database
                        .find_child(1, "secret.txt")
                        .unwrap()
                        .unwrap()
                        .id,
                )
                .is_ok_and(|content| content == b"updated")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "external edit did not save"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let state = app.panes[1].vault.as_mut().unwrap();
        assert!(
            state
                .database
                .find_child(1, "while-editor-open")
                .unwrap()
                .is_some(),
            "editing a different file must not erase NDR's new directory"
        );
        assert!(
            state
                .database
                .find_child(1, "imported.txt")
                .unwrap()
                .is_some(),
            "editing a different file must not erase Explorer imports"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.vault_trees.iter().any(|tree| tree.has_open_files()) {
            assert!(
                Instant::now() < deadline,
                "WinFsp close callback did not drain"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        for tree in &mut app.vault_trees {
            tree.finish().unwrap();
        }
        app.vault_trees.clear();
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "winfsp-vault")]
    #[test]
    #[ignore = "requires installed WinFsp driver and a free drive letter"]
    fn live_editor_allows_copy_and_delete_of_unrelated_item() {
        let (root, ctx, mut app) =
            super::super::tools_tests::fixture("vault-live-export-delete", "ko");
        let path = root.join("right/test.ndr");
        let mut database = Vault::create(&path, "live test password".into()).unwrap();
        database.add_file(1, "opened.txt", b"keep mounted").unwrap();
        database.add_file(1, "export.txt", b"export me").unwrap();
        database.add_file(1, "delete.txt", b"remove me").unwrap();
        database.add_file(1, "move.txt", b"move me").unwrap();
        let opened = database.find_child(1, "opened.txt").unwrap().unwrap();
        app.attach_vault(1, PaneVault::new(path.clone(), database));
        let mount = super::super::vault_winfsp::VaultMount::start(
            1,
            path.clone(),
            &app.panes[1].vault.as_ref().unwrap().database,
            1,
            opened,
            std::sync::Arc::new(std::sync::Mutex::new(())),
            &[],
        )
        .unwrap();
        let mut held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&mount.file_path)
            .unwrap();
        app.vault_mounts.push(mount);
        app.active = 1;
        app.panes[1].cursor = app.panes[1]
            .entries
            .iter()
            .position(|e| e.name == "export.txt")
            .unwrap();
        app.dispatch("copyToOther", &ctx);
        assert!(
            app.msgboxes.is_empty(),
            "F3 must not prompt while another file is open"
        );
        finish_transfer(&mut app);
        assert_eq!(
            std::fs::read(root.join("left/export.txt")).unwrap(),
            b"export me"
        );
        app.panes[1].cursor = app.panes[1]
            .entries
            .iter()
            .position(|e| e.name == "delete.txt")
            .unwrap();
        app.dispatch("deleteToolbar", &ctx);
        assert_eq!(
            app.msgboxes.len(),
            1,
            "delete confirmation must appear with a live mount"
        );
        app.answer_message_box(ndr::msgbox::IDYES, &ctx);
        assert!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .find_child(1, "delete.txt")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            app.vault_mounts.len(),
            1,
            "editing the other file stays possible"
        );
        app.panes[1].cursor = app.panes[1]
            .entries
            .iter()
            .position(|e| e.name == "move.txt")
            .unwrap();
        app.dispatch("moveToOther", &ctx);
        assert!(
            app.msgboxes.is_empty(),
            "F4 must not prompt for explicit move"
        );
        finish_transfer(&mut app);
        assert_eq!(
            std::fs::read(root.join("left/move.txt")).unwrap(),
            b"move me"
        );
        assert!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .find_child(1, "move.txt")
                .unwrap()
                .is_none()
        );
        use std::io::Write;
        held.write_all(b"edited mount").unwrap();
        held.sync_all().unwrap();
        drop(held);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.vault_mounts[0].has_open_files()
            || app.vault_mounts[0].state_saved_revision_for_test() == 0
        {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let source = app.panes[1].vault.as_mut().unwrap();
        source.database.reload_after_mount().unwrap();
        assert!(
            source
                .database
                .find_child(1, "delete.txt")
                .unwrap()
                .is_none(),
            "later editor commits must preserve an earlier unrelated deletion"
        );
        assert!(
            source.database.find_child(1, "move.txt").unwrap().is_none(),
            "later editor commits must not resurrect moved files"
        );
        let opened = source
            .database
            .find_child(1, "opened.txt")
            .unwrap()
            .unwrap();
        assert!(
            source
                .database
                .read_file(opened.id)
                .unwrap()
                .starts_with(b"edited mount")
        );
        app.exit_vault(1);
        app.vault_sessions.clear();
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "winfsp-vault")]
    #[test]
    #[ignore = "requires installed WinFsp driver and a free drive letter"]
    fn parent_navigation_does_not_disconnect_busy_external_editor() {
        use std::io::Write;
        let (root, _ctx, mut app) = super::super::tools_tests::fixture("winfsp-parent-busy", "ko");
        app.settings
            .values
            .insert("VaultSessionPolicy".into(), serde_json::json!("exit"));
        let path = root.join("left/parent-busy.ndr");
        let mut vault = Vault::create(&path, "test navigation password".into()).unwrap();
        vault.add_file(1, "note.txt", b"before").unwrap();
        let item = vault.find_child(1, "note.txt").unwrap().unwrap();
        app.attach_vault(0, PaneVault::new(path.clone(), vault));
        app.active = 0;
        let mount = {
            let database = &app.panes[0].vault.as_ref().unwrap().database;
            super::super::vault_winfsp::VaultMount::start(
                0,
                path.clone(),
                database,
                1,
                item,
                std::sync::Arc::new(std::sync::Mutex::new(())),
                &[],
            )
            .unwrap()
        };
        let mut editor = std::fs::OpenOptions::new()
            .write(true)
            .open(&mount.file_path)
            .unwrap();
        app.vault_mounts.push(mount);
        app.parent(); // same navigation path as clicking the ".." entry
        assert!(
            app.panes[0].vault.is_none(),
            "parent must be accessible with editor open"
        );
        assert_eq!(
            app.vault_mounts.len(),
            1,
            "external file mount must stay available"
        );
        editor.write_all(b"after!").unwrap();
        editor.sync_all().unwrap();
        drop(editor);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.vault_mounts[0].has_open_files() {
            assert!(
                std::time::Instant::now() < deadline,
                "WinFsp close timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        app.open_vault(path.clone(), false);
        assert!(
            app.vault_dialog.is_none(),
            "session reentry should not demand password"
        );
        let active = app.panes[0].vault.as_mut().unwrap();
        let note = active.database.find_child(1, "note.txt").unwrap().unwrap();
        assert_eq!(active.database.read_file(note.id).unwrap(), b"after!");
        app.exit_vault(0);
        assert!(
            app.vault_mounts.is_empty(),
            "closed background file can unmount safely"
        );
        app.vault_sessions.clear();
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "winfsp-vault")]
    #[test]
    fn winfsp_install_notice_uses_ndr_shared_message_dialog() {
        let (root, ctx, mut app) = super::super::tools_tests::fixture("winfsp-dialog-layout", "ko");
        app.offer_winfsp_installation();
        app.offer_winfsp_installation();
        assert_eq!(
            app.msgboxes.len(),
            1,
            "duplicate file-open attempts must not stack prompts"
        );
        let dialog = &app.msgboxes[0];
        assert_eq!(dialog.title, "WinFsp");
        assert!(dialog.text.contains("보안 문제"));
        assert_eq!(dialog.flags & 0xF, ndr::msgbox::MB_YESNO);
        let _ = ctx.run(egui::RawInput::default(), |ctx| app.msgbox_ui(ctx));
        let layout = app.msgboxes[0].layout.as_ref().expect("NDR message layout");
        assert!(layout.client.x >= ndr::msgbox::minimum_client_width(2));
        assert!(
            !layout.title_shown,
            "no extra WinFsp title strip inside the dialog"
        );
        assert!(
            app.msgboxes[0].system,
            "use NDR's standard system-style message layout"
        );
        assert_eq!(layout.slots.iter().filter(|s| s.is_some()).count(), 2);
        assert!(
            layout
                .slots
                .iter()
                .flatten()
                .all(|rect| rect.height() == 25.0)
        );
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn encrypted_pane_border_is_pink_and_reverts_on_exit_for_each_skin() {
        let (root, _ctx, mut app) = super::super::tools_tests::fixture("vault-pink-frame", "en");
        let container = root.join("left/pink.ndr");
        let mut initial_database =
            Some(Vault::create(&container, "pink frame password".into()).unwrap());
        let expected_pink = egui::Color32::from_rgb(0xFF, 0x69, 0xB4);
        for skin_name in ["Black", "Classic"] {
            app.settings.set_text("Theme", skin_name);
            let skin = app.current_skin().expect("skin should be available");
            app.active = 0;
            let local = app.skin_frame_stroke(&skin, 0);
            assert_ne!(
                local.color, expected_pink,
                "regular folder must use its usual skin color"
            );
            if skin_name == "Black" {
                app.attach_vault(
                    0,
                    PaneVault::new(container.clone(), initial_database.take().unwrap()),
                );
            } else {
                // The authenticated session survives leaving the container,
                // so the same database can be reused without password input.
                let db = app
                    .vault_sessions
                    .remove(&std::fs::canonicalize(&container).unwrap())
                    .unwrap();
                app.attach_vault(0, PaneVault::new(container.clone(), db));
            }
            assert_eq!(
                app.skin_frame_stroke(&skin, 0).color,
                expected_pink,
                "vault root border must be vivid pink with active focus"
            );
            app.active = 1;
            let back =
                super::super::skin_pane::skin_color(&skin, "lback", egui::Color32::from_gray(0x14));
            let channel =
                |bg: u8, pink: u8| ((u32::from(bg) * 40 + u32::from(pink) * 60) / 100) as u8;
            assert_eq!(
                app.skin_frame_stroke(&skin, 0).color,
                egui::Color32::from_rgb(
                    channel(back.r(), 255),
                    channel(back.g(), 105),
                    channel(back.b(), 180)
                ),
                "inactive vault border should keep the existing 40/60% blending"
            );
            app.active = 0;
            app.exit_vault(0);
            assert_eq!(
                app.skin_frame_stroke(&skin, 0),
                local,
                "leaving an encrypted folder must restore the original folder border"
            );
        }
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The same PlayCompletionSound switch and packaged complete.wav must
    /// cover encrypted work; never signal completion on skip/cancel/failure.
    #[test]
    fn vault_completion_sound_respects_setting_and_is_once_per_successful_operation() {
        use super::super::tools_dialog::PLAYED;
        let (root, ctx, mut app) =
            super::super::tools_tests::fixture("vault-operation-sound", "en");
        let encrypted = root.join("right/secure.ndr");
        let database = Vault::create(&encrypted, "test password 123456".into()).unwrap();
        app.attach_vault(1, PaneVault::new(encrypted, database));
        let expected_wave = Some(app.resources.join("complete.wav"));
        PLAYED.with(|p| p.borrow_mut().clear());
        app.settings.set_flag("PlayCompletionSound", true);

        // Import: a single file may take several streaming frames, but its
        // successful job emits the cue exactly once.
        app.vault_import_paths(1, vec![root.join("left/alpha.txt")]);
        finish_transfer(&mut app);
        assert_eq!(
            PLAYED.with(|p| p.borrow().clone()),
            vec![expected_wave.clone()]
        );
        let refresh_ctx = app.egui_ctx.clone();
        app.vault_transfer_tick(&refresh_ctx);
        assert_eq!(
            PLAYED.with(|p| p.borrow().len()),
            1,
            "no repeat on later UI frames"
        );

        // A duplicate skipped by choice is not a completed transfer.
        app.vault_import_paths(1, vec![root.join("left/alpha.txt")]);
        advance_to_conflict(&mut app, &ctx);
        app.answer_dialog(
            super::super::original_dialogs::DialogResult::FileConflict(Some((
                ConflictChoice::Skip,
                false,
            ))),
            &ctx,
        );
        app.vault_transfer_tick(&ctx);
        assert_eq!(
            PLAYED.with(|p| p.borrow().len()),
            1,
            "skipped operation stays silent"
        );
        app.vault_transfer = None;

        // Aborting an attempted overwrite preserves existing vault contents
        // and also does not play the success cue.
        app.vault_import_paths(1, vec![root.join("left/alpha.txt")]);
        advance_to_conflict(&mut app, &ctx);
        app.answer_dialog(
            super::super::original_dialogs::DialogResult::FileConflict(Some((
                ConflictChoice::Cancel,
                false,
            ))),
            &ctx,
        );
        app.vault_transfer_tick(&ctx);
        assert_eq!(
            PLAYED.with(|p| p.borrow().len()),
            1,
            "cancelled operation stays silent"
        );
        app.vault_transfer = None;

        app.settings.set_flag("PlayCompletionSound", false);
        app.vault_import_paths(1, vec![root.join("left/beta.txt")]);
        finish_transfer(&mut app);
        assert_eq!(
            PLAYED.with(|p| p.borrow().len()),
            1,
            "setting off silences vault jobs"
        );

        // Vault delete uses the exact same successful-operation audio hook.
        app.settings.set_flag("PlayCompletionSound", true);
        app.active = 1;
        app.panes[1].cursor = app.panes[1]
            .entries
            .iter()
            .position(|entry| entry.name == "beta.txt")
            .unwrap();
        app.vault_remove_items();
        app.answer_message_box(ndr::msgbox::IDYES, &ctx);
        assert_eq!(
            PLAYED.with(|p| p.borrow().clone()),
            vec![expected_wave.clone(), expected_wave.clone()]
        );

        // Export from .ndr back to an ordinary directory is also a regular
        // successful transfer and should chime once, not for every chunk.
        let exported_folder = root.join("exported-sounds");
        std::fs::create_dir(&exported_folder).unwrap();
        app.navigate(0, exported_folder.clone(), false);
        wait_local_destination(&mut app, &ctx, &exported_folder);
        app.panes[1].cursor = app.panes[1]
            .entries
            .iter()
            .position(|entry| entry.name == "alpha.txt")
            .unwrap();
        app.vault_export_to_other(1, false);
        finish_transfer(&mut app);
        assert_eq!(
            std::fs::read(exported_folder.join("alpha.txt")).unwrap(),
            b"alpha.txt"
        );
        assert_eq!(
            PLAYED.with(|p| p.borrow().len()),
            3,
            "export should sound exactly once"
        );

        // An invalid local source causes an error and must not sound.
        app.vault_import_paths(1, vec![root.join("left/no-such-file.txt")]);
        app.vault_transfer.as_mut().unwrap().started = Instant::now() - Duration::from_millis(250);
        app.vault_transfer_tick(&ctx);
        assert!(app.vault_transfer.as_ref().unwrap().failed.is_some());
        assert_eq!(
            PLAYED.with(|p| p.borrow().len()),
            3,
            "failed operation stays silent"
        );
        app.vault_transfer = None;

        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ui_large_file_updates_bytes_and_cancel_rolls_back_partial_encryption() {
        let (root, ctx, mut app) = super::super::tools_tests::fixture("vault-stream-cancel", "ko");
        let input = root.join("left/stream-24mb.bin");
        let file = std::fs::File::create(&input).unwrap();
        file.set_len(24 * 1024 * 1024 + 7).unwrap();
        drop(file);
        let container = root.join("right/stream.ndr");
        let database = Vault::create(&container, "stream password 123456".into()).unwrap();
        app.attach_vault(1, PaneVault::new(container, database));
        app.active = 0;
        app.vault_import_paths(1, vec![input.clone()]);
        app.vault_transfer.as_mut().unwrap().started = Instant::now() - Duration::from_millis(250);
        app.vault_transfer_tick(&ctx); // create file stream and begin encrypted transaction
        assert!(app.vault_transfer.as_ref().unwrap().stream.is_some());
        app.vault_transfer_tick(&ctx); // one 8 MiB slice
        let stream = app
            .vault_transfer
            .as_ref()
            .unwrap()
            .stream
            .as_ref()
            .unwrap();
        assert_eq!(stream.done, ndr::vault::STREAM_CHUNK_SIZE as u64);
        assert_eq!(stream.total, 24 * 1024 * 1024 + 7);
        app.vault_transfer.as_mut().unwrap().cancelled = true;
        app.vault_transfer_tick(&ctx);
        assert!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .list(1)
                .unwrap()
                .is_empty(),
            "cancel must roll back every previously inserted 8 MiB chunk"
        );
        assert!(
            input.is_file(),
            "cancel must retain the original large file"
        );
        app.vault_transfer = None;

        app.vault_import_paths(1, vec![input.clone()]);
        app.vault_transfer.as_mut().unwrap().started = Instant::now() - Duration::from_millis(250);
        for _ in 0..20 {
            app.vault_transfer_tick(&ctx);
            if app.vault_transfer.as_ref().unwrap().finished.is_some() {
                break;
            }
        }
        let job = app.vault_transfer.as_ref().unwrap();
        assert!(job.finished.is_some() && job.failed.is_none());
        assert_eq!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .list(1)
                .unwrap()[0]
                .size,
            24 * 1024 * 1024 + 7
        );
        app.vault_transfer = None;

        let out = root.join("plain-export");
        std::fs::create_dir(&out).unwrap();
        app.navigate(0, out.clone(), false);
        wait_local_destination(&mut app, &ctx, &out);
        app.active = 1;
        app.panes[1].cursor = app.panes[1]
            .entries
            .iter()
            .position(|entry| entry.name == "stream-24mb.bin")
            .unwrap();
        app.vault_export_to_other(1, false);
        app.vault_transfer.as_mut().unwrap().started = Instant::now() - Duration::from_millis(250);
        app.vault_transfer_tick(&ctx); // stage a unique temporary plaintext export
        app.vault_transfer_tick(&ctx); // write one 8 MiB plaintext chunk
        assert_eq!(
            app.vault_transfer
                .as_ref()
                .unwrap()
                .stream
                .as_ref()
                .unwrap()
                .done,
            ndr::vault::STREAM_CHUNK_SIZE as u64
        );
        app.vault_transfer.as_mut().unwrap().cancelled = true;
        app.vault_transfer_tick(&ctx);
        assert!(!out.join("stream-24mb.bin").exists());
        assert_eq!(
            std::fs::read_dir(&out).unwrap().count(),
            0,
            "cancelling midway must remove temporary plaintext output"
        );
        app.vault_transfer = None;

        app.vault_export_to_other(1, false);
        finish_transfer(&mut app);
        assert_eq!(
            std::fs::metadata(out.join("stream-24mb.bin"))
                .unwrap()
                .len(),
            24 * 1024 * 1024 + 7
        );
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cross_container_and_internal_transfers_each_play_one_completion_sound() {
        use super::super::tools_dialog::PLAYED;
        use super::super::vault_transfer_ui::VaultTransferKind;
        let (root, ctx, mut app) = super::super::tools_tests::fixture("vault-cross-sound", "en");
        let left = root.join("left/audio-source.ndr");
        let right = root.join("right/audio-dest.ndr");
        let mut source = Vault::create(&left, "sound password left".into()).unwrap();
        source.add_file(1, "copy.txt", b"copy payload").unwrap();
        source.add_file(1, "move.txt", b"move payload").unwrap();
        let folder = source.add_folder(1, "subfolder").unwrap();
        let target = Vault::create(&right, "sound password right".into()).unwrap();
        app.attach_vault(0, PaneVault::new(left, source));
        app.attach_vault(1, PaneVault::new(right, target));
        app.active = 0;
        app.settings.set_flag("PlayCompletionSound", true);
        let expected = Some(app.resources.join("complete.wav"));
        PLAYED.with(|record| record.borrow_mut().clear());

        app.panes[0].cursor = app.panes[0]
            .entries
            .iter()
            .position(|entry| entry.name == "copy.txt")
            .unwrap();
        app.dispatch("copyToOther", &ctx);
        app.answer_message_box(ndr::msgbox::IDYES, &ctx);
        finish_transfer(&mut app);
        assert_eq!(PLAYED.with(|record| record.borrow().len()), 1);

        app.panes[0].cursor = app.panes[0]
            .entries
            .iter()
            .position(|entry| entry.name == "move.txt")
            .unwrap();
        app.dispatch("moveToOther", &ctx);
        app.answer_message_box(ndr::msgbox::IDYES, &ctx);
        finish_transfer(&mut app);
        assert!(
            app.panes[0]
                .vault
                .as_mut()
                .unwrap()
                .database
                .list(1)
                .unwrap()
                .iter()
                .all(|entry| entry.name != "move.txt")
        );
        assert_eq!(PLAYED.with(|record| record.borrow().len()), 2);

        app.begin_vault_transfer(
            VaultTransferKind::Inside,
            0,
            0,
            false,
            vec!["copy.txt".into()],
            vec![],
            Some(folder),
        );
        finish_transfer(&mut app);
        assert_eq!(PLAYED.with(|record| record.borrow().len()), 3);

        // Internal MOVE now encounters an occupied target. Skipping it is
        // deliberately silent and retains the original in the source folder.
        app.begin_vault_transfer(
            VaultTransferKind::Inside,
            0,
            0,
            true,
            vec!["copy.txt".into()],
            vec![],
            Some(folder),
        );
        advance_to_conflict(&mut app, &ctx);
        app.answer_dialog(
            super::super::original_dialogs::DialogResult::FileConflict(Some((
                ConflictChoice::Skip,
                false,
            ))),
            &ctx,
        );
        app.vault_transfer_tick(&ctx);
        assert_eq!(PLAYED.with(|record| record.borrow().len()), 3);
        app.vault_transfer = None;
        assert_eq!(
            PLAYED.with(|record| record.borrow().clone()),
            vec![expected.clone(), expected.clone(), expected]
        );
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn wait_local_destination(app: &mut App, ctx: &egui::Context, expected: &Path) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.panes[0].loading || app.panes[0].pending_local_navigation.is_some() {
            assert!(
                Instant::now() < deadline,
                "local destination did not finish navigation"
            );
            app.poll(ctx);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            app.panes[0].path, expected,
            "export must use the committed destination"
        );
        assert!(
            app.panes[0].vault.is_none()
                && app.panes[0].remote.is_none()
                && app.panes[0].archive.is_none()
        );
    }

    fn finish_transfer(app: &mut App) {
        let ctx = app.egui_ctx.clone();
        if let Some(job) = app.vault_transfer.as_mut() {
            job.started = Instant::now() - Duration::from_millis(250);
        }
        for _ in 0..32 {
            app.vault_transfer_tick(&ctx);
            let Some(job) = &app.vault_transfer else {
                return;
            };
            if job.finished.is_some() {
                assert!(
                    job.failed.is_none(),
                    "vault transfer failed: {:?}",
                    job.failed
                );
                assert!(!job.cancelled, "vault transfer was cancelled");
                app.vault_transfer = None;
                return;
            }
            assert!(
                job.waiting_conflict.is_none() && job.waiting_rename.is_none(),
                "unexpected conflict during the normal vault transfer test"
            );
        }
        panic!("vault transfer did not finish");
    }

    fn advance_to_conflict(app: &mut App, ctx: &egui::Context) {
        app.vault_transfer.as_mut().expect("progress job").started =
            Instant::now() - Duration::from_millis(250);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.vault_transfer_progress_ui(ctx)
        });
        app.vault_transfer_tick(ctx);
        assert!(
            app.original_dialogs.last().is_some_and(|dialog| matches!(
                dialog.kind,
                super::super::original_dialogs::DialogKind::FileConflict(_)
            )),
            "encrypted copy must show the existing file-conflict dialog"
        );
    }

    #[test]
    fn cross_vault_duplicate_dialog_skip_overwrite_rename_cancel_and_move() {
        let (root, ctx, mut app) = super::super::tools_tests::fixture("vault-conflict-cross", "ko");
        let left = root.join("left/source.ndr");
        let right = root.join("right/destination.ndr");
        let mut a = Vault::create(&left, "left password 123456".into()).unwrap();
        a.add_file(1, "same.txt", b"new encrypted version").unwrap();
        let mut b = Vault::create(&right, "right password 123456".into()).unwrap();
        b.add_file(1, "same.txt", b"old encrypted version").unwrap();
        b.add_file(1, "occupied.txt", b"keep encrypted version")
            .unwrap();
        app.attach_vault(0, PaneVault::new(left, a));
        app.attach_vault(1, PaneVault::new(right, b));
        app.active = 0;
        app.panes[0].cursor = app.panes[0]
            .entries
            .iter()
            .position(|entry| entry.name == "same.txt")
            .unwrap();
        let target_bytes = |app: &mut App, name: &str| {
            let target = app.panes[1].vault.as_mut().unwrap();
            let id = target
                .database
                .list(1)
                .unwrap()
                .into_iter()
                .find(|entry| entry.name == name)
                .unwrap()
                .id;
            target.database.read_file(id).unwrap()
        };

        app.dispatch("copyToOther", &ctx);
        app.answer_message_box(ndr::msgbox::IDYES, &ctx);
        advance_to_conflict(&mut app, &ctx);
        let form = match &app.original_dialogs.last().unwrap().kind {
            super::super::original_dialogs::DialogKind::FileConflict(form) => form,
            _ => unreachable!(),
        };
        assert_eq!(
            (form.source_size, form.destination_size),
            (Some(21), Some(21))
        );
        app.answer_dialog(
            super::super::original_dialogs::DialogResult::FileConflict(Some((
                ConflictChoice::Skip,
                false,
            ))),
            &ctx,
        );
        app.vault_transfer_tick(&ctx);
        assert_eq!(target_bytes(&mut app, "same.txt"), b"old encrypted version");
        app.vault_transfer = None;

        app.dispatch("copyToOther", &ctx);
        app.answer_message_box(ndr::msgbox::IDYES, &ctx);
        advance_to_conflict(&mut app, &ctx);
        app.answer_dialog(
            super::super::original_dialogs::DialogResult::FileConflict(Some((
                ConflictChoice::Overwrite,
                false,
            ))),
            &ctx,
        );
        finish_transfer(&mut app);
        assert_eq!(target_bytes(&mut app, "same.txt"), b"new encrypted version");

        app.dispatch("copyToOther", &ctx);
        app.answer_message_box(ndr::msgbox::IDYES, &ctx);
        advance_to_conflict(&mut app, &ctx);
        app.answer_dialog(
            super::super::original_dialogs::DialogResult::FileConflict(Some((
                ConflictChoice::Rename,
                false,
            ))),
            &ctx,
        );
        app.vault_transfer_tick(&ctx);
        assert!(app.original_dialogs.last().is_some_and(|dialog| matches!(
            dialog.kind,
            super::super::original_dialogs::DialogKind::Prompt { .. }
        )));
        app.settings.set_flag("ShowCompletionToast", false);
        app.answer_dialog(
            super::super::original_dialogs::DialogResult::Text(Some("occupied.txt".into())),
            &ctx,
        );
        app.vault_transfer_tick(&ctx);
        assert!(app.msgboxes.is_empty());
        assert!(matches!(
            &app.original_dialogs.last().unwrap().kind,
            super::super::original_dialogs::DialogKind::Prompt { value, .. } if value == "same.txt"
        ));
        assert!(
            app.completion_toasts
                .entries
                .last()
                .unwrap()
                .detail
                .contains("occupied.txt")
        );
        assert_eq!(
            target_bytes(&mut app, "occupied.txt"),
            b"keep encrypted version"
        );
        app.answer_dialog(
            super::super::original_dialogs::DialogResult::Text(Some("renamed.txt".into())),
            &ctx,
        );
        finish_transfer(&mut app);
        assert_eq!(
            target_bytes(&mut app, "renamed.txt"),
            b"new encrypted version"
        );

        app.dispatch("moveToOther", &ctx);
        app.answer_message_box(ndr::msgbox::IDYES, &ctx);
        advance_to_conflict(&mut app, &ctx);
        app.answer_dialog(
            super::super::original_dialogs::DialogResult::FileConflict(Some((
                ConflictChoice::Cancel,
                false,
            ))),
            &ctx,
        );
        app.vault_transfer_tick(&ctx);
        assert!(
            app.panes[0]
                .vault
                .as_mut()
                .unwrap()
                .database
                .list(1)
                .unwrap()
                .iter()
                .any(|entry| entry.name == "same.txt")
        );
        app.vault_transfer = None;

        app.dispatch("moveToOther", &ctx);
        app.answer_message_box(ndr::msgbox::IDYES, &ctx);
        advance_to_conflict(&mut app, &ctx);
        app.answer_dialog(
            super::super::original_dialogs::DialogResult::FileConflict(Some((
                ConflictChoice::Overwrite,
                false,
            ))),
            &ctx,
        );
        finish_transfer(&mut app);
        assert!(
            app.panes[0]
                .vault
                .as_mut()
                .unwrap()
                .database
                .list(1)
                .unwrap()
                .is_empty()
        );
        assert_eq!(target_bytes(&mut app, "same.txt"), b"new encrypted version");
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn regular_to_vault_and_vault_to_regular_both_show_duplicate_dialog() {
        let (root, ctx, mut app) =
            super::super::tools_tests::fixture("vault-conflict-regular", "ko");
        let file = root.join("right/safe.ndr");
        let mut vault = Vault::create(&file, "strong test password".into()).unwrap();
        vault.add_file(1, "alpha.txt", b"older secret").unwrap();
        vault
            .add_file(1, "export.txt", b"new plaintext contents")
            .unwrap();
        app.attach_vault(1, PaneVault::new(file, vault));
        app.active = 0;
        app.panes[0].cursor = app.panes[0]
            .entries
            .iter()
            .position(|e| e.name == "alpha.txt")
            .unwrap();
        app.dispatch("copyToOther", &ctx);
        advance_to_conflict(&mut app, &ctx);
        app.answer_dialog(
            super::super::original_dialogs::DialogResult::FileConflict(Some((
                ConflictChoice::Skip,
                false,
            ))),
            &ctx,
        );
        app.vault_transfer_tick(&ctx);
        let items = app.panes[1]
            .vault
            .as_mut()
            .unwrap()
            .database
            .list(1)
            .unwrap();
        let id = items.iter().find(|e| e.name == "alpha.txt").unwrap().id;
        assert_eq!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .read_file(id)
                .unwrap(),
            b"older secret"
        );
        app.vault_transfer = None;

        app.dispatch("copyToOther", &ctx);
        advance_to_conflict(&mut app, &ctx);
        app.answer_dialog(
            super::super::original_dialogs::DialogResult::FileConflict(Some((
                ConflictChoice::Overwrite,
                false,
            ))),
            &ctx,
        );
        finish_transfer(&mut app);
        let items = app.panes[1]
            .vault
            .as_mut()
            .unwrap()
            .database
            .list(1)
            .unwrap();
        let id = items.iter().find(|e| e.name == "alpha.txt").unwrap().id;
        assert_eq!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .read_file(id)
                .unwrap(),
            b"alpha.txt"
        );

        std::fs::write(root.join("left/export.txt"), b"existing plaintext").unwrap();
        app.refresh(0);
        app.active = 1;
        app.panes[1].cursor = app.panes[1]
            .entries
            .iter()
            .position(|e| e.name == "export.txt")
            .unwrap();
        app.dispatch("copyToOther", &ctx);
        app.answer_message_box(ndr::msgbox::IDYES, &ctx);
        advance_to_conflict(&mut app, &ctx);
        app.answer_dialog(
            super::super::original_dialogs::DialogResult::FileConflict(Some((
                ConflictChoice::Overwrite,
                false,
            ))),
            &ctx,
        );
        finish_transfer(&mut app);
        assert_eq!(
            std::fs::read(root.join("left/export.txt")).unwrap(),
            b"new plaintext contents"
        );
        // A typed name is a basename, never a path outside the destination.
        app.dispatch("copyToOther", &ctx);
        app.answer_message_box(ndr::msgbox::IDYES, &ctx);
        advance_to_conflict(&mut app, &ctx);
        app.answer_dialog(
            super::super::original_dialogs::DialogResult::FileConflict(Some((
                ConflictChoice::Rename,
                false,
            ))),
            &ctx,
        );
        app.vault_transfer_tick(&ctx);
        app.answer_dialog(
            super::super::original_dialogs::DialogResult::Text(Some("../escaped.txt".into())),
            &ctx,
        );
        app.vault_transfer_tick(&ctx);
        assert!(app.vault_transfer.as_ref().unwrap().cancelled);
        assert!(!root.join("escaped.txt").exists());
        assert_eq!(
            std::fs::read(root.join("left/export.txt")).unwrap(),
            b"new plaintext contents"
        );
        assert!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .list(1)
                .unwrap()
                .iter()
                .any(|item| item.name == "export.txt")
        );
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn encrypted_dialog_localizes_current_authentication_errors_without_masking_os_errors() {
        let resources = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages");
        let korean = compat::Language::load(&resources, "ko");
        let root = std::env::temp_dir().join(format!("ndr-vault-auth-i18n-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("test.ndr");
        drop(Vault::create(&path, "correct password in test".into()).unwrap());
        let error = Vault::unlock(&path, "incorrect password in test".into())
            .err()
            .unwrap();
        assert_eq!(
            VaultDialog::localized_error(&korean, &error),
            korean.text("NDRVault.WrongPassword", "")
        );
        assert_eq!(
            VaultDialog::localized_error(&korean, "Not an NDR v3 container"),
            korean.text("NDRVault.WrongFormat", "")
        );
        assert_eq!(
            VaultDialog::localized_error(
                &korean,
                "This encrypted folder is already unlocked in another session"
            ),
            "이 암호화 폴더는 이미 다른 세션에서 잠금 해제되어 있습니다."
        );
        assert_eq!(
            VaultDialog::localized_error(&korean, "Access is denied. (os error 5)"),
            "Access is denied. (os error 5)"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn encrypted_dialog_strings_exist_in_every_bundled_language() {
        let resources = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages");
        let languages = [
            "ca", "cs", "de", "en", "es", "fi", "fr", "hu", "it", "ja", "ko", "nl", "pl", "pt-BR",
            "ru", "sk", "sv", "tr", "uk", "zh-CN", "zh-TW",
        ];
        let keyset: Vec<String> = std::fs::read_to_string(resources.join("en.lang"))
            .unwrap()
            .split("[NDRVault]")
            .nth(1)
            .unwrap()
            .lines()
            .take_while(|line| !line.starts_with('['))
            .filter_map(|line| line.split_once('=').map(|(key, _)| key.to_owned()))
            .collect();
        for code in languages {
            let data = std::fs::read_to_string(resources.join(format!("{code}.lang"))).unwrap();
            let section = data
                .split("[NDRVault]")
                .nth(1)
                .unwrap()
                .split("\n[")
                .next()
                .unwrap();
            for key in &keyset {
                assert!(
                    section
                        .lines()
                        .any(|line| line.starts_with(&format!("{key}="))
                            && line.len() > key.len() + 1),
                    "missing NDRVault.{key} in {code}"
                );
            }
            let language = compat::Language::load(&resources, code);
            assert_eq!(language.code, code);
            assert!(!language.text("NDRVault.Password", "").is_empty());
        }
        let korean = compat::Language::load(&resources, "ko");
        assert_eq!(korean.text("NDRVault.Password", ""), "비밀번호");
    }

    #[test]
    fn unlock_dialog_has_password_focus_and_compact_content() {
        let ctx = egui::Context::default();
        let mut dialog = VaultDialog::new(PathBuf::from("C:\\test\\secret.ndr"), false);
        let lang = compat::Language::default();
        let mut width = 0.0;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let before = ui.cursor().min;
                dialog.draw_unlock(ui, &lang);
                width = (ui.min_rect().right() - before.x).max(0.0);
            });
        });
        assert!(
            !dialog.name_select_pending,
            "password focus is requested on first draw"
        );
        assert!(
            width >= 444.0,
            "unlock matches the 444px New Folder dialog content"
        );
    }

    #[test]
    fn cross_vault_f3_f4_copy_move_and_cancel_are_safe() {
        let (root, ctx, mut app) = super::super::tools_tests::fixture("vault-cross-panes", "en");
        let left = root.join("left/left.ndr");
        let right = root.join("right/right.ndr");
        let mut a = Vault::create(&left, "left secure password".into()).unwrap();
        let folder = a.add_folder(1, "documents").unwrap();
        a.add_file(folder, "nested.txt", b"encrypted contents")
            .unwrap();
        a.add_file(1, "moving.txt", b"moving safely").unwrap();
        let b = Vault::create(&right, "right secure password".into()).unwrap();
        app.attach_vault(0, PaneVault::new(left, a));
        app.attach_vault(1, PaneVault::new(right, b));
        app.active = 0;
        app.panes[0].cursor = app.panes[0]
            .entries
            .iter()
            .position(|i| i.name == "documents")
            .unwrap();
        app.dispatch("copyToOther", &ctx);
        assert!(
            app.msgboxes.is_empty(),
            "cross-vault F3 needs no security confirmation"
        );
        finish_transfer(&mut app);
        let copied = app.panes[1]
            .vault
            .as_mut()
            .unwrap()
            .database
            .list(1)
            .unwrap();
        let folder_id = copied.iter().find(|v| v.name == "documents").unwrap().id;
        let file_id = app.panes[1]
            .vault
            .as_mut()
            .unwrap()
            .database
            .list(folder_id)
            .unwrap()[0]
            .id;
        assert_eq!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .read_file(file_id)
                .unwrap(),
            b"encrypted contents"
        );
        assert!(
            app.panes[0]
                .vault
                .as_mut()
                .unwrap()
                .database
                .list(1)
                .unwrap()
                .iter()
                .any(|v| v.name == "documents")
        );
        app.panes[0].cursor = app.panes[0]
            .entries
            .iter()
            .position(|i| i.name == "moving.txt")
            .unwrap();
        app.dispatch("moveToOther", &ctx);
        assert!(
            app.msgboxes.is_empty(),
            "cross-vault F4 needs no security confirmation"
        );
        assert!(
            app.panes[0]
                .vault
                .as_mut()
                .unwrap()
                .database
                .list(1)
                .unwrap()
                .iter()
                .any(|v| v.name == "moving.txt")
        );
        finish_transfer(&mut app);
        assert!(
            !app.panes[0]
                .vault
                .as_mut()
                .unwrap()
                .database
                .list(1)
                .unwrap()
                .iter()
                .any(|v| v.name == "moving.txt")
        );
        assert!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .list(1)
                .unwrap()
                .iter()
                .any(|v| v.name == "moving.txt")
        );
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn f4_moves_local_file_into_vault_only_after_encrypted_commit() {
        let (root, _ctx, mut app) = super::super::tools_tests::fixture("vault-move-in", "ko");
        let container = root.join("right/moving.ndr");
        let database = Vault::create(&container, "strong password 123456".into()).unwrap();
        app.attach_vault(1, PaneVault::new(container, database));
        let source = root.join("left/alpha.txt");
        assert!(source.is_file());
        app.active = 0;
        app.vault_transfer_from_local(0, 1, vec![source.clone()], true);
        assert!(app.msgboxes.is_empty(), "F4 must not prompt for import");
        assert!(
            source.is_file(),
            "move must not delete source before encrypted commit"
        );
        finish_transfer(&mut app);
        assert!(!source.exists());
        let items = app.panes[1]
            .vault
            .as_mut()
            .unwrap()
            .database
            .list(1)
            .unwrap();
        let id = items.iter().find(|i| i.name == "alpha.txt").unwrap().id;
        assert_eq!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .read_file(id)
                .unwrap(),
            b"alpha.txt"
        );
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn f4_moves_vault_file_to_local_only_after_plaintext_commit() {
        let (root, _ctx, mut app) = super::super::tools_tests::fixture("vault-move-out", "ko");
        let container = root.join("right/moving.ndr");
        let mut database = Vault::create(&container, "strong password 123456".into()).unwrap();
        database
            .add_file(1, "private.txt", b"original secret")
            .unwrap();
        app.attach_vault(1, PaneVault::new(container, database));
        let destination = app.panes[0].path.clone();
        app.active = 1;
        let index = app.panes[1]
            .entries
            .iter()
            .position(|i| i.name == "private.txt")
            .unwrap();
        app.panes[1].cursor = index;
        app.vault_export_to_other(1, true);
        assert!(
            app.msgboxes.is_empty(),
            "F4 move requires no security prompt"
        );
        assert!(
            !destination.join("private.txt").exists(),
            "the source is not deleted or copied synchronously"
        );
        finish_transfer(&mut app);
        assert_eq!(
            std::fs::read(destination.join("private.txt")).unwrap(),
            b"original secret"
        );
        assert!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .list(1)
                .unwrap()
                .is_empty()
        );
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn elapsed_session_is_reused_after_leaving_and_reentering_without_password() {
        let (root, _ctx, mut app) = super::super::tools_tests::fixture("vault-session-ten", "ko");
        let file = root.join("left/stay.ndr");
        let database = Vault::create(&file, "passphrase 123456".into()).unwrap();
        assert_eq!(
            SessionPolicy::from_settings(&app.settings),
            SessionPolicy::Elapsed(std::time::Duration::from_secs(600))
        );
        app.attach_vault(0, PaneVault::new(file.clone(), database));
        app.active = 0;
        app.parent();
        assert!(app.panes[0].vault.is_none());
        assert_eq!(
            app.vault_sessions.len(),
            1,
            "leaving the folder caches authenticated SQLCipher"
        );
        app.open_vault(file.clone(), false);
        assert!(
            app.vault_dialog.is_none(),
            "reentry must skip the password dialog"
        );
        assert!(app.panes[0].vault.is_some());
        assert!(
            app.vault_sessions.is_empty(),
            "a reused session is now owned by the pane"
        );
        app.parent();
        assert_eq!(app.vault_sessions.len(), 1);
        app.vault_sessions.clear();
        app.open_vault(file, false);
        assert!(
            app.vault_dialog.is_some(),
            "after the cached session is invalidated a password is required"
        );
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn session_until_exit_keeps_unlock_across_several_visits() {
        let (root, _ctx, mut app) = super::super::tools_tests::fixture("vault-session-exit", "ko");
        app.active = 1;
        app.settings
            .values
            .insert("VaultSessionPolicy".into(), serde_json::json!("exit"));
        assert_eq!(
            SessionPolicy::from_settings(&app.settings),
            SessionPolicy::UntilExit
        );
        let file = root.join("right/remember.ndr");
        let database = Vault::create(&file, "passphrase 123456".into()).unwrap();
        app.attach_vault(1, PaneVault::new(file.clone(), database));
        for _ in 0..3 {
            app.discard_vault(1);
            assert_eq!(app.vault_sessions.len(), 1);
            app.open_vault(file.clone(), false);
            assert!(app.vault_dialog.is_none());
            assert!(app.panes[1].vault.is_some());
        }
        app.discard_vault(1);
        app.vault_sessions.clear(); // Shutdown removes all retained auth.
        app.open_vault(file, false);
        assert!(app.vault_dialog.is_some());
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn f3_copies_regular_files_and_folders_into_vault_without_warning() {
        let (root, ctx, mut app) = super::super::tools_tests::fixture("vault-f5", "ko");
        let vault_file = root.join("right/safe.ndr");
        let database = Vault::create(&vault_file, "strong password 123456".into()).unwrap();
        app.attach_vault(1, PaneVault::new(vault_file.clone(), database));

        app.active = 0;
        let file_index = app.panes[0]
            .entries
            .iter()
            .position(|entry| entry.name == "alpha.txt")
            .unwrap();
        app.panes[0].cursor = file_index;
        app.dispatch("copyToOther", &ctx);
        finish_transfer(&mut app);
        let listing = app.panes[1]
            .vault
            .as_mut()
            .unwrap()
            .database
            .list(1)
            .unwrap();
        let imported = listing
            .iter()
            .find(|item| item.name == "alpha.txt")
            .unwrap();
        assert_eq!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .read_file(imported.id)
                .unwrap(),
            b"alpha.txt"
        );

        let folder_index = app.panes[0]
            .entries
            .iter()
            .position(|entry| entry.name == "folder1")
            .unwrap();
        app.panes[0].cursor = folder_index;
        app.dispatch("copyToOther", &ctx);
        finish_transfer(&mut app);
        let items = app.panes[1]
            .vault
            .as_mut()
            .unwrap()
            .database
            .list(1)
            .unwrap();
        assert!(
            items
                .iter()
                .any(|item| item.name == "folder1" && item.folder)
        );

        // Ctrl+V can paste nested regular folders, not just single files.
        let source_tree = root.join("external_tree");
        std::fs::create_dir_all(source_tree.join("nested")).unwrap();
        std::fs::write(source_tree.join("nested/inside.txt"), b"nested import").unwrap();
        app.active = 1;
        app.clipboard = Some((vec![source_tree.clone()], false));
        app.clipboard_sequence = Some(native::clipboard_sequence_number());
        app.vault_paste_files();
        finish_transfer(&mut app);
        let items = app.panes[1]
            .vault
            .as_mut()
            .unwrap()
            .database
            .list(1)
            .unwrap();
        let imported = items
            .iter()
            .find(|item| item.name == "external_tree")
            .unwrap();
        let nested = app.panes[1]
            .vault
            .as_mut()
            .unwrap()
            .database
            .list(imported.id)
            .unwrap();
        let file = app.panes[1]
            .vault
            .as_mut()
            .unwrap()
            .database
            .list(nested[0].id)
            .unwrap();
        assert_eq!(
            app.panes[1]
                .vault
                .as_mut()
                .unwrap()
                .database
                .read_file(file[0].id)
                .unwrap(),
            b"nested import"
        );
        app.clipboard = None;

        let output = root.join("export");
        std::fs::create_dir_all(&output).unwrap();
        app.navigate(0, output.clone(), false);
        wait_local_destination(&mut app, &ctx, &output);
        app.active = 1;
        let file_index = app.panes[1]
            .entries
            .iter()
            .position(|entry| entry.name == "alpha.txt")
            .unwrap();
        app.panes[1].cursor = file_index;
        app.dispatch("copyToOther", &ctx);
        assert!(
            app.msgboxes.is_empty(),
            "F3 is the user's explicit copy request"
        );
        finish_transfer(&mut app);
        assert_eq!(
            std::fs::read(output.join("alpha.txt")).unwrap(),
            b"alpha.txt"
        );
        assert!(vault_file.is_file());
        app.discard_vault(1);
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn vault_export_waits_for_committed_destination_during_navigation() {
        let (root, ctx, mut app) = super::super::tools_tests::fixture("vault-pending-export", "en");
        let vault_file = root.join("right/navigation.ndr");
        let mut database = Vault::create(&vault_file, "navigation test password".into()).unwrap();
        database
            .add_file(1, "alpha.txt", b"encrypted destination payload")
            .unwrap();
        app.attach_vault(1, PaneVault::new(vault_file, database));
        app.panes[1].cursor = app.panes[1]
            .entries
            .iter()
            .position(|entry| entry.name == "alpha.txt")
            .unwrap();
        let previous = app.panes[0].path.clone();
        let output = root.join("pending-output");
        std::fs::create_dir(&output).unwrap();

        // This starts real asynchronous enumeration without a foreground
        // wait. Even if its worker has finished, the new location cannot be
        // committed until the result is polled on this thread.
        app.defer_test_new_tab(0, output.clone());
        assert!(app.panes[0].loading && app.panes[0].pending_local_navigation.is_some());
        assert_eq!(app.panes[0].path, previous);
        app.active = 1;
        for command in ["copyToOther", "moveToOther"] {
            app.dispatch(command, &ctx);
            assert!(
                app.vault_transfer.is_none(),
                "provisional destination must not export into the previous directory"
            );
            assert_eq!(
                std::fs::read(previous.join("alpha.txt")).unwrap(),
                b"alpha.txt"
            );
            assert!(!output.join("alpha.txt").exists());
            assert!(
                app.panes[1]
                    .vault
                    .as_ref()
                    .unwrap()
                    .database
                    .find_child(1, "alpha.txt")
                    .unwrap()
                    .is_some()
            );
        }

        // A credential prompt temporarily removes the pending request from
        // the pane. It is still an uncommitted destination, with no transfer
        // authorized into the old directory while authentication is pending.
        let request = app.panes[0].pending_local_navigation.take().unwrap();
        let generation = app.panes[0].generation;
        app.panes[0].loading = false;
        app.navigation_auth_pending.push((0, generation, request));
        app.vault_export_to_other(1, false);
        assert!(app.vault_transfer.is_none());
        let (_, _, request) = app.navigation_auth_pending.pop().unwrap();
        app.panes[0].pending_local_navigation = Some(request);
        app.panes[0].loading = true;
        wait_local_destination(&mut app, &ctx, &output);

        // A same-folder refresh is different: its destination is already
        // committed, so it must not unnecessarily block a regular export.
        app.refresh_after_startup(0);
        assert!(app.panes[0].loading && app.panes[0].pending_local_navigation.is_none());
        app.vault_export_to_other(1, false);
        assert!(app.vault_transfer.is_some());
        finish_transfer(&mut app);
        assert_eq!(
            std::fs::read(output.join("alpha.txt")).unwrap(),
            b"encrypted destination payload"
        );
        assert_eq!(
            std::fs::read(previous.join("alpha.txt")).unwrap(),
            b"alpha.txt"
        );
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn batch373_external_delete_logs_out_active_and_cached_vault() {
        let (root, ctx, mut app) =
            super::super::tools_tests::fixture("external-vault-delete", "ko");
        let active = root.join("right/active.ndr");
        let mut db = Vault::create(&active, "external delete fixture".into()).unwrap();
        db.add_file(1, "secret.txt", b"secret").unwrap();
        app.attach_vault(1, PaneVault::new(active.clone(), db));
        std::fs::remove_file(&active).unwrap();
        app.vault_backing_check_at = None;
        app.vault_security_tick(&ctx);
        assert!(app.panes[1].vault.is_none());
        assert!(app.vault_sessions.is_empty());
        assert!(!app.panes[1].entries.iter().any(|e| e.name == "secret.txt"));
        assert!(!active.exists());

        let cached = root.join("right/cached.ndr");
        let db = Vault::create(&cached, "external delete fixture".into()).unwrap();
        app.attach_vault(1, PaneVault::new(cached.clone(), db));
        app.exit_vault(1);
        assert!(app.vault_sessions.values().any(|db| db.file == cached));
        std::fs::remove_file(&cached).unwrap();
        app.vault_backing_check_at = None;
        app.vault_security_tick(&ctx);
        assert!(app.vault_sessions.is_empty());
        assert!(!cached.exists());
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "winfsp-vault")]
    #[test]
    #[ignore = "Real WinFsp driver; disposable encrypted container and unused drive letter"]
    fn batch373_external_delete_revokes_and_unmounts_real_drive() {
        let (root, ctx, mut app) =
            super::super::tools_tests::fixture("external-vault-mount-delete", "ko");
        let path = root.join("right/removed.ndr");
        let mut db = Vault::create(&path, "external mount delete fixture".into()).unwrap();
        db.add_file(1, "secret.txt", b"secret").unwrap();
        app.attach_vault(1, PaneVault::new(path.clone(), db));
        let tree = super::super::vault_winfsp::VaultTreeMount::start(
            path.clone(),
            &app.panes[1].vault.as_ref().unwrap().database,
            std::sync::Arc::new(std::sync::Mutex::new(())),
            &[],
        )
        .unwrap();
        let drive = tree.mount_root.clone();
        app.vault_trees.push(tree);
        let held = std::fs::File::open(drive.join("secret.txt")).unwrap();
        std::fs::remove_file(&path).unwrap();
        app.vault_backing_check_at = None;
        app.vault_security_tick(&ctx);
        assert!(app.panes[1].vault.is_none() && app.vault_sessions.is_empty());
        assert_eq!(
            app.vault_trees.len(),
            1,
            "busy mount must not be forced closed"
        );
        assert!(app.vault_trees[0].is_revoked());
        assert!(std::fs::File::open(drive.join("secret.txt")).is_err());
        drop(held);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !app.vault_trees.is_empty() {
            app.vault_security_tick(&ctx);
            assert!(Instant::now() < deadline, "removed vault failed to unmount");
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!path.exists());
        assert!(!drive.exists());
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn leaving_vault_clears_all_decrypted_pane_buffers() {
        let (root, _ctx, mut app) = super::super::tools_tests::fixture("vault-clear", "ko");
        let file = root.join("right/locked.ndr");
        let mut vault = Vault::create(&file, "strong password 123456".into()).unwrap();
        vault
            .add_file(1, "SECRET_DO_NOT_LEAK.txt", b"confidential")
            .unwrap();
        app.attach_vault(1, PaneVault::new(file, vault));
        assert!(
            app.panes[1]
                .entries
                .iter()
                .any(|entry| entry.name.contains("SECRET"))
        );
        app.discard_vault(1);
        assert!(app.panes[1].entries.is_empty());
        assert!(app.panes[1].view.cells.is_empty());
        assert!(app.panes[1].listed.is_none());
        assert!(!app.panes[1].address.contains("locked.ndr"));
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn creating_encrypted_folder_immediately_enters_unlocked_pane() {
        let (root, ctx, mut app) = super::super::tools_tests::fixture("vault-new-folder", "ko");
        let parent = root.join("left");
        app.open_vault(parent.join("placeholder.ndr"), true);
        let dialog = app.vault_dialog.as_mut().unwrap();
        dialog.folder_name = "티라노사우루스".into();
        dialog.password = "strong password 123456".into();
        dialog.confirmation = dialog.password.clone();
        dialog.authenticate();
        assert!(dialog.error.is_empty(), "{}", dialog.error);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.vault_window_ui(ctx);
        });
        assert!(app.vault_dialog.is_none());
        assert!(app.panes[0].vault.is_some());
        assert!(app.panes[0].entries.iter().any(|e| e.is_parent()));
        assert!(parent.join("티라노사우루스.ndr").is_file());
        assert!(!parent.join("티라노사우루스").exists());
        app.parent();
        assert!(app.panes[0].vault.is_none());
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn encrypted_container_behaves_like_a_folder_in_both_panes() {
        let (root, ctx, mut app) = super::super::tools_tests::fixture("vault-pane", "ko");
        let parent = root.join("left");
        let file = parent.join("스테고사우루스.ndr");
        // Start with a container created by the current SQLCipher backend.
        let mut database = Vault::create(&file, "correct horse battery staple".into()).unwrap();
        database.add_folder(1, "비밀 서류").unwrap();
        database.add_file(1, "notes.txt", b"private text").unwrap();
        drop(database);

        app.refresh(0);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while app.panes[0].loading {
            assert!(std::time::Instant::now() < until, "pane listing timed out");
            app.poll(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let index = app.panes[0]
            .entries
            .iter()
            .position(|entry| entry.name == "스테고사우루스")
            .unwrap();
        assert!(
            app.panes[0].entries[index].is_dir,
            "vault must appear as a folder"
        );
        assert!(
            app.panes[0].entries[index].path.is_file(),
            "container bytes stay in one file"
        );
        app.panes[0].cursor = index;
        app.open_current();
        let dialog = app.vault_dialog.as_mut().unwrap();
        dialog.password = "correct horse battery staple".into();
        dialog.authenticate();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.vault_window_ui(ctx);
        });
        assert!(
            app.vault_dialog.is_none(),
            "no further sign-in modal after successful unlock"
        );
        assert!(
            app.panes[0].vault.is_some(),
            "authentication enters the pane"
        );
        let sub = app.panes[0]
            .entries
            .iter()
            .position(|e| e.name == "비밀 서류")
            .unwrap();
        assert!(app.panes[0].entries[sub].is_dir);
        app.panes[0].cursor = sub;
        app.open_current();
        assert_eq!(app.panes[0].vault.as_ref().unwrap().stack.len(), 2);
        app.parent();
        assert!(
            app.panes[0].vault.is_some(),
            "leaving subfolder does not require reauthentication"
        );
        assert!(app.panes[0].entries.iter().any(|e| e.name == "notes.txt"));
        app.parent();
        assert!(
            app.panes[0].vault.is_none(),
            "leaving the container clears the pane view"
        );
        assert_eq!(
            app.vault_sessions.len(),
            1,
            "a valid login persists across navigation"
        );
        assert!(file.is_file());
        assert!(
            !parent.join("스테고사우루스").exists(),
            "no plaintext folder was created"
        );
        app.vault_sessions.clear();
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn random_dinosaur_name_starts_focused_and_fully_selected() {
        let ctx = egui::Context::default();
        let mut dialog = VaultDialog::new(PathBuf::from("C:\\temp\\new.ndr"), true);
        let length = dialog.folder_name.chars().count();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                dialog.draw_create(ui, &compat::Language::default());
            });
        });
        assert!(
            !dialog.name_select_pending,
            "initial selection must happen once"
        );
        let state =
            egui::TextEdit::load_state(&ctx, egui::Id::new("ndr-vault-folder-name")).unwrap();
        let selection = state.cursor.char_range().unwrap();
        assert_eq!(selection.primary.index.min(selection.secondary.index), 0);
        assert_eq!(
            selection.primary.index.max(selection.secondary.index),
            length
        );
    }

    #[test]
    fn encrypted_folder_dialog_accepts_plain_name_and_keeps_extension_internal() {
        let root = std::env::temp_dir().join(format!(
            "ndr-vault-create-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let mut dialog = VaultDialog::new(root.join("새 암호화 폴더.ndr"), true);
        assert!(!dialog.folder_name.is_empty());
        assert!(dialog.name_select_pending);
        assert!(!dialog.folder_name.ends_with(".ndr"));
        dialog.folder_name = "비밀 문서".into();
        dialog.password = "long secure passphrase 12345!".into();
        dialog.confirmation = dialog.password.clone();
        dialog.authenticate();
        assert!(dialog.error.is_empty(), "{}", dialog.error);
        assert_eq!(
            dialog.created_path.as_deref(),
            Some(root.join("비밀 문서.ndr").as_path())
        );
        assert!(root.join("비밀 문서.ndr").is_file());
        assert!(
            dialog.vault.is_some(),
            "the created folder should stay authenticated for entry"
        );
        // An exclusive authenticated session must end before testing a second unlock.
        drop(dialog);
        assert!(
            Vault::unlock(&root.join("비밀 문서.ndr"), "wrong password 123456".into()).is_err()
        );
        assert!(
            Vault::unlock(
                &root.join("비밀 문서.ndr"),
                "long secure passphrase 12345!".into()
            )
            .is_ok()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn encrypted_folder_name_cannot_escape_parent_or_overwrite() {
        let root = Path::new("C:\\Users\\example");
        for name in [
            "",
            "..",
            "../outside",
            "sub\\outside",
            "CON",
            "COM¹",
            "lpt².ndr",
            "LPT³.NdR",
            "bad:name",
            "trailing.",
        ] {
            assert!(VaultDialog::container_path(root, name).is_err(), "{name}");
        }
        assert_eq!(
            VaultDialog::container_path(root, "자료.ndr").unwrap(),
            root.join("자료.ndr")
        );
        assert_eq!(
            VaultDialog::container_path(root, "자료.NdR").unwrap(),
            root.join("자료.ndr")
        );
    }
}

impl VaultDialog {
    fn new(path: PathBuf, creating: bool) -> Self {
        let folder_name = if creating {
            super::dinosaur_names::suggest(path.parent().unwrap_or_else(|| Path::new("")))
        } else {
            String::new()
        };
        Self {
            path,
            creating,
            folder_name,
            name_select_pending: true,
            created_path: None,
            password: String::new(),
            confirmation: String::new(),
            vault: None,
            folder: 1,
            folder_stack: vec![(1, String::from("/"))],
            selected: None,
            name: String::new(),
            import_path: String::new(),
            export_path: String::new(),
            text: None,
            error: String::new(),
        }
    }

    /// Store .ndr only on disk; the name shown in the creation dialog is
    /// exactly the same kind of plain folder name the New Folder dialog uses.
    fn container_path(parent: &Path, name: &str) -> Result<PathBuf, String> {
        let name = name.trim();
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.len() > 240
            || name.ends_with('.')
            || name.ends_with(' ')
            || name
                .chars()
                .any(|c| c.is_control() || "\\/:*?\"<>|".contains(c))
        {
            return Err("올바른 폴더 이름을 입력해 주세요.".into());
        }
        let base = name
            .rsplit_once('.')
            .filter(|(_, extension)| extension.eq_ignore_ascii_case("ndr"))
            .map_or(name, |(base, _)| base);
        if base.is_empty() || base.ends_with('.') || base.ends_with(' ') {
            return Err("올바른 폴더 이름을 입력해 주세요.".into());
        }
        if ndr::names::is_reserved_device_name(base) {
            return Err("Windows에서 사용할 수 없는 폴더 이름입니다.".into());
        }
        Ok(parent.join(format!("{base}.ndr")))
    }

    fn authenticate(&mut self) {
        if self.creating {
            let parent = self.path.parent().unwrap_or_else(|| Path::new(""));
            match Self::container_path(parent, &self.folder_name) {
                Ok(path) => self.path = path,
                Err(message) => {
                    self.error = message;
                    return;
                }
            }
        }
        if self.creating && self.password != self.confirmation {
            self.error = "비밀번호가 일치하지 않습니다.".into();
            return;
        }
        let secret = std::mem::take(&mut self.password);
        self.confirmation.zeroize();
        self.confirmation.clear();
        let outcome = if self.creating {
            Vault::create(&self.path, secret)
        } else {
            Vault::unlock(&self.path, secret)
        };
        match outcome {
            Ok(vault) => {
                if self.creating {
                    self.created_path = Some(self.path.clone());
                    self.vault = Some(vault);
                    self.password.zeroize();
                    self.confirmation.zeroize();
                    self.error.clear();
                    return;
                }
                self.vault = Some(vault);
                self.creating = false;
                self.folder = 1;
                self.folder_stack = vec![(1, "/".into())];
                self.error.clear();
            }
            Err(message) => self.error = message,
        }
    }

    fn lock(&mut self) {
        self.vault = None;
        self.selected = None;
        if let Some((_, body)) = &mut self.text {
            body.zeroize();
        }
        self.text = None;
        self.folder = 1;
        for (_, name) in &mut self.folder_stack {
            name.zeroize();
        }
        self.folder_stack = vec![(1, "/".into())];
        self.import_path.zeroize();
        self.export_path.zeroize();
        self.name.zeroize();
        self.password.zeroize();
        self.password.clear();
        self.confirmation.zeroize();
        self.confirmation.clear();
    }

    fn localized_error(lang: &compat::Language, message: &str) -> String {
        let key = match message {
            "올바른 폴더 이름을 입력해 주세요." => "InvalidFolderName",
            "Windows에서 사용할 수 없는 폴더 이름입니다." => "ReservedFolderName",
            "비밀번호가 일치하지 않습니다." => "PasswordMismatch",
            "Wrong password, damaged container, or unsupported format"
            | "Wrong password, damaged encrypted container, or authentication failure"
            | "Wrong password or encrypted metadata damaged"
            | "Encrypted container metadata pointer has been altered" => "WrongPassword",
            "Unsupported encrypted container format"
            | "Unsupported NDR encrypted container format"
            | "Not an NDR v3 container" => "WrongFormat",
            "This encrypted folder is already unlocked in another session" => {
                return lang.text("NDR.SEC_ALREADY_UNLOCKED", message);
            }
            "Unsupported encrypted container version" => "WrongVersion",
            "Encrypted container file does not exist" => "MissingContainer",
            "Password must contain at least 6 characters" => "ShortPassword",
            _ => return message.to_owned(),
        };
        lang.text(&format!("NDRVault.{key}"), message)
    }

    /// Same centered movable VCL-style dialog and 444px content width as
    /// New Folder / TfGetText. Only the additional password fields make it
    /// taller. No separate heading, grid, or native egui::Window chrome.
    // Keep the original desktop form where it fits. Narrow logical
    // viewports and long localized captions share the measured footer.
    fn draw_responsive(&mut self, ui: &mut egui::Ui, lang: &compat::Language) -> bool {
        let creating = self.creating;
        let labels = [
            lang.text("NDRVault.OK", "OK"),
            lang.text("NDRVault.Cancel", "Cancel"),
        ];
        let (_, choice) = super::original_dialogs::responsive_scroll_form(
            ui,
            if creating {
                "vault-create-responsive"
            } else {
                "vault-unlock-responsive"
            },
            egui::vec2(444.0, 420.0),
            &labels,
            |ui| {
                if creating {
                    ui.add(
                        egui::Label::new(lang.text(
                            "NDRVault.CreateHint",
                            "Enter the name of the new encrypted folder.",
                        ))
                        .wrap(),
                    );
                    ui.add(
                        egui::Label::new(lang.text("NDRVault.FolderName", "Folder name")).wrap(),
                    );
                    let response = ui.add_sized(
                        [ui.available_width(), 23.0],
                        super::form_widgets::text_edit(&mut self.folder_name)
                            .id(egui::Id::new("ndr-vault-folder-name")),
                    );
                    if ui.is_enabled() && self.name_select_pending {
                        response.request_focus();
                        super::original_dialogs::select_all(
                            ui,
                            response.id,
                            self.folder_name.chars().count(),
                        );
                        self.name_select_pending = false;
                    }
                } else {
                    let name = self.path.file_stem().unwrap_or_default().to_string_lossy();
                    ui.add(egui::Label::new(name.as_ref()).truncate())
                        .on_hover_text(name.as_ref());
                }
                ui.add(egui::Label::new(lang.text("NDRVault.Password", "Password")).wrap());
                let mut password =
                    super::form_widgets::text_edit(&mut self.password).password(true);
                if !creating {
                    password = password.id(egui::Id::new("ndr-vault-unlock-password"));
                }
                let response = ui.add_sized([ui.available_width(), 23.0], password);
                if !creating && ui.is_enabled() && self.name_select_pending {
                    response.request_focus();
                    self.name_select_pending = false;
                }
                if creating {
                    ui.add(
                        egui::Label::new(lang.text("NDRVault.ConfirmPassword", "Confirm password"))
                            .wrap(),
                    );
                    ui.add_sized(
                        [ui.available_width(), 23.0],
                        super::form_widgets::text_edit(&mut self.confirmation).password(true),
                    );
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(lang.text(
                                "NDRVault.CreateNote",
                                "Names and files are encrypted. Password: at least 6 characters.",
                            ))
                            .small()
                            .weak(),
                        )
                        .wrap(),
                    );
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(lang.text(
                                "NDRVault.NoRecovery",
                                "A forgotten password cannot be recovered.",
                            ))
                            .small()
                            .weak(),
                        )
                        .wrap(),
                    );
                } else {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(
                                lang.text(
                                    "NDRVault.PasswordNotStored",
                                    "The password is not saved.",
                                ),
                            )
                            .small()
                            .weak(),
                        )
                        .wrap(),
                    );
                }
                if !self.error.is_empty() {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(Self::localized_error(lang, &self.error))
                                .small()
                                .color(ui.visuals().error_fg_color),
                        )
                        .wrap(),
                    );
                }
            },
        );
        let close = choice == Some(1)
            || (ui.is_enabled()
                && ui.input_mut(|input| {
                    input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                }));
        if ui.is_enabled()
            && !close
            && self.created_path.is_none()
            && (choice == Some(0) || super::dialog_focus::default_enter(ui))
        {
            self.authenticate();
        }
        close || self.created_path.is_some()
    }

    fn responsive_needed(ui: &egui::Ui, lang: &compat::Language, width: f32, height: f32) -> bool {
        let screen = ui.ctx().content_rect();
        width + 40.0 > screen.width()
            || height + 60.0 > screen.height()
            || ["NDRVault.OK", "NDRVault.Cancel"].iter().any(|key| {
                super::original_dialogs::caption_width(
                    ui,
                    &lang.text(
                        key,
                        if *key == "NDRVault.OK" {
                            "OK"
                        } else {
                            "Cancel"
                        },
                    ),
                ) + 2.0 * ui.spacing().button_padding.x
                    + 4.0
                    > 79.0
            })
    }

    fn draw_create(&mut self, ui: &mut egui::Ui, lang: &compat::Language) -> bool {
        let folder = lang.text("NDRVault.FolderName", "Folder name");
        let password = lang.text("NDRVault.Password", "Password");
        let confirm = lang.text("NDRVault.ConfirmPassword", "Confirm password");
        let hint = lang.text(
            "NDRVault.CreateHint",
            "Enter the name of the new encrypted folder.",
        );
        let note = lang.text(
            "NDRVault.CreateNote",
            "Names and files are encrypted. Password: at least 6 characters.",
        );
        let recovery = lang.text(
            "NDRVault.NoRecovery",
            "A forgotten password cannot be recovered.",
        );
        let error = (!self.error.is_empty()).then(|| Self::localized_error(lang, &self.error));
        let label_width = [&folder, &password, &confirm]
            .into_iter()
            .map(|s| super::original_dialogs::caption_width(ui, s) + 8.0)
            .fold(100.0_f32, f32::max);
        let delta = label_width - 100.0;
        let content = 411.0 + delta;
        let small = egui::TextStyle::Small.resolve(ui.style());
        let line_height = |text: &str| {
            ui.painter()
                .layout(text.to_owned(), small.clone(), Color32::WHITE, content)
                .size()
                .y
                .ceil()
                .max(19.0)
        };
        let note_height = line_height(&note);
        let recovery_height = line_height(&recovery);
        let error_height = error.as_deref().map_or(18.0, line_height);
        let extra = note_height - 19.0 + recovery_height - 19.0 + (error_height - 18.0).max(0.0);
        if Self::responsive_needed(ui, lang, 444.0 + delta, 250.0 + extra) {
            return self.draw_responsive(ui, lang);
        }
        let (area, _) = ui.allocate_exact_size(
            egui::vec2(444.0 + delta, 250.0 + extra),
            egui::Sense::hover(),
        );
        let at = |x: f32, y: f32, width: f32, height: f32| {
            egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(width, height))
        };

        super::original_dialogs::put_left(
            ui,
            at(18.0, 8.0, content, 25.0),
            egui::Label::new(hint).wrap(),
        );
        super::original_dialogs::put_left(
            ui,
            at(18.0, 47.0, label_width, 21.0),
            egui::Label::new(folder),
        );
        let response = ui.put(
            at(122.0 + delta, 43.0, 307.0, 23.0),
            super::form_widgets::text_edit(&mut self.folder_name)
                .id(egui::Id::new("ndr-vault-folder-name")),
        );
        if ui.is_enabled() && self.name_select_pending {
            response.request_focus();
            super::original_dialogs::select_all(ui, response.id, self.folder_name.chars().count());
            self.name_select_pending = false;
        }
        super::original_dialogs::put_left(
            ui,
            at(18.0, 80.0, label_width, 21.0),
            egui::Label::new(password),
        );
        ui.put(
            at(122.0 + delta, 76.0, 307.0, 23.0),
            super::form_widgets::text_edit(&mut self.password).password(true),
        );
        super::original_dialogs::put_left(
            ui,
            at(18.0, 113.0, label_width, 21.0),
            egui::Label::new(confirm),
        );
        ui.put(
            at(122.0 + delta, 109.0, 307.0, 23.0),
            super::form_widgets::text_edit(&mut self.confirmation).password(true),
        );

        super::original_dialogs::put_left(
            ui,
            at(18.0, 145.0, content, note_height),
            egui::Label::new(egui::RichText::new(note).small().weak()).wrap(),
        );
        super::original_dialogs::put_left(
            ui,
            at(18.0, 146.0 + note_height, content, recovery_height),
            egui::Label::new(egui::RichText::new(recovery).small().weak()).wrap(),
        );

        // Align exactly with the bottom-right controls of New Folder:
        // x=265 / 351, width=79, height=25; only Y moves for extra fields.
        let mut close = false;
        if ui
            .put(
                at(265.0 + delta, 215.0 + extra, 79.0, 25.0),
                super::dialog_focus::Button::new(lang.text("NDRVault.OK", "OK")),
            )
            .clicked()
        {
            self.authenticate();
        }
        if ui
            .put(
                at(351.0 + delta, 215.0 + extra, 79.0, 25.0),
                super::dialog_focus::Button::new(lang.text("NDRVault.Cancel", "Cancel")),
            )
            .clicked()
        {
            close = true;
        }
        if ui.is_enabled()
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            close = true;
        }
        if ui.is_enabled()
            && super::dialog_focus::default_enter(ui)
            && !close
            && self.created_path.is_none()
        {
            self.authenticate();
        }
        if let Some(error) = error {
            super::original_dialogs::put_left(
                ui,
                at(
                    18.0,
                    151.0 + note_height + recovery_height,
                    content,
                    error_height,
                ),
                egui::Label::new(
                    egui::RichText::new(error)
                        .small()
                        .color(ui.visuals().error_fg_color),
                )
                .wrap(),
            );
        }
        close || self.created_path.is_some()
    }

    /// Matches the centered movable original-dialog chrome and 444 px field
    /// alignment used by New Folder and encrypted-folder creation.
    fn draw_unlock(&mut self, ui: &mut egui::Ui, lang: &compat::Language) -> bool {
        let password = lang.text("NDRVault.Password", "Password");
        let label_width = (super::original_dialogs::caption_width(ui, &password) + 8.0).max(100.0);
        let delta = label_width - 100.0;
        let note = lang.text("NDRVault.PasswordNotStored", "The password is not saved.");
        let error = (!self.error.is_empty()).then(|| Self::localized_error(lang, &self.error));
        let content = 411.0 + delta;
        let small = egui::TextStyle::Small.resolve(ui.style());
        let line_height = |text: &str| {
            ui.painter()
                .layout(text.to_owned(), small.clone(), Color32::WHITE, content)
                .size()
                .y
                .ceil()
        };
        let note_height = line_height(&note).max(22.0);
        let error_height = error.as_deref().map_or(35.0, |s| line_height(s).max(35.0));
        let extra = note_height - 22.0 + error_height - 35.0;
        if Self::responsive_needed(ui, lang, 444.0 + delta, 178.0 + extra) {
            return self.draw_responsive(ui, lang);
        }
        let (area, _) = ui.allocate_exact_size(
            egui::vec2(444.0 + delta, 178.0 + extra),
            egui::Sense::hover(),
        );
        let at = |x: f32, y: f32, w: f32, h: f32| {
            egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h))
        };
        let display_name = self.path.file_stem().unwrap_or_default().to_string_lossy();
        ui.put(
            at(18.0, 8.0, content, 24.0),
            egui::Label::new(display_name.as_ref()).truncate(),
        )
        .on_hover_text(display_name.as_ref());
        super::original_dialogs::put_left(
            ui,
            at(18.0, 51.0, label_width, 23.0),
            egui::Label::new(password),
        );
        let edit = ui.put(
            at(122.0 + delta, 47.0, 307.0, 23.0),
            super::form_widgets::text_edit(&mut self.password)
                .password(true)
                .id(egui::Id::new("ndr-vault-unlock-password")),
        );
        if ui.is_enabled() && self.name_select_pending {
            edit.request_focus();
            self.name_select_pending = false;
        }
        super::original_dialogs::put_left(
            ui,
            at(18.0, 79.0, content, note_height),
            egui::Label::new(egui::RichText::new(note).small().weak()).wrap(),
        );
        if let Some(error) = error {
            super::original_dialogs::put_left(
                ui,
                at(18.0, 84.0 + note_height, content, error_height),
                egui::Label::new(
                    egui::RichText::new(error)
                        .small()
                        .color(ui.visuals().error_fg_color),
                )
                .wrap(),
            );
        }
        let mut close = false;
        let submit = ui
            .put(
                at(265.0 + delta, 145.0 + extra, 79.0, 25.0),
                super::dialog_focus::Button::new(lang.text("NDRVault.OK", "OK")),
            )
            .clicked();
        if ui
            .put(
                at(351.0 + delta, 145.0 + extra, 79.0, 25.0),
                super::dialog_focus::Button::new(lang.text("NDRVault.Cancel", "Cancel")),
            )
            .clicked()
        {
            close = true;
        }
        if ui.is_enabled()
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            close = true;
        }
        if ui.is_enabled() && !close && (submit || super::dialog_focus::default_enter(ui)) {
            self.authenticate();
        }
        close
    }
}

impl App {
    pub(super) fn open_vault(&mut self, path: PathBuf, creating: bool) {
        if !creating {
            let key = std::fs::canonicalize(&path).unwrap_or(path.clone());
            if let Some(mut database) = self.vault_sessions.remove(&key) {
                if !database.expired(SessionPolicy::from_settings(&self.settings))
                    && !database.backing_removed()
                {
                    match database.reload_after_mount() {
                        Ok(()) => {
                            self.vault_dialog = None;
                            self.attach_vault(self.active, PaneVault::new(path, database));
                            return;
                        }
                        Err(error) => {
                            eprintln!("NDR cached encrypted session refresh failed: {error}")
                        }
                    }
                }
            }
        }
        self.vault_dialog = Some(VaultDialog::new(path, creating));
    }

    pub(super) fn vault_window_ui(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.vault_dialog.take() else {
            return;
        };
        let covered = self.modal_keyboard_blocked();
        if !covered
            && !egui::Popup::is_any_open(ctx)
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            // Drop the password buffers without touching the file system.
            return;
        }
        if self.settings.flag("VaultLockOnMinimize", false)
            && ctx.input(|input| input.viewport().minimized.unwrap_or(false))
        {
            dialog.lock();
        }
        let mut close = false;
        if dialog.creating {
            // The ordinary New Folder prompt uses the same modal and title
            // helpers. This places both dialogs at the same owner-window
            // center and gives them matching chrome and title dragging.
            let id = egui::Id::new("ndr-vault-create-modal");
            super::keep_opaque(ctx, id);
            super::movable_modal(ctx, id).show(ctx, |ui| {
                super::dialog_focus::begin(ui, id, !covered, dialog.name_select_pending, true);
                if covered {
                    ui.disable();
                }
                let title = super::modal_title_start(
                    ui,
                    &self
                        .language_pack
                        .text("NDRVault.CreateTitle", "New encrypted folder"),
                );
                close = dialog.draw_create(ui, &self.language_pack);
                close |= super::modal_title_finish(ui, id, title);
                super::dialog_focus::finish(ui);
            });
        } else {
            let id = egui::Id::new("ndr-vault-unlock-modal");
            super::keep_opaque(ctx, id);
            super::movable_modal(ctx, id).show(ctx, |ui| {
                super::dialog_focus::begin(ui, id, !covered, dialog.name_select_pending, true);
                if covered {
                    ui.disable();
                }
                let title = super::modal_title_start(
                    ui,
                    &self
                        .language_pack
                        .text("NDRVault.UnlockTitle", "Unlock encrypted folder"),
                );
                close = dialog.draw_unlock(ui, &self.language_pack);
                close |= super::modal_title_finish(ui, id, title);
                super::dialog_focus::finish(ui);
            });
        }
        if let Some(database) = dialog.vault.take() {
            self.attach_vault(self.active, PaneVault::new(dialog.path.clone(), database));
            return;
        }
        if !close {
            self.vault_dialog = Some(dialog);
        }
        // Otherwise the connection and all plaintext/password UI buffers drop.
    }
}
