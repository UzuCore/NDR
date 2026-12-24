//! Ports the C# NDR name, description, open and delete flows. Each function notes the original address and the C# name.
//! Dialogs return results through callbacks, so loops that show a dialog per item pass their state on to the next step.
use super::file_operation::JobReport;
use super::original_dialogs::{
    DeleteConfirmChoice, DeleteWarningChoice, DeleteWarningMode, DialogKind,
};
use super::*;
use ndr::msgbox::{IDYES, MB_ICONHAND, MB_OK, MB_YESNO};
use ndr::names;

const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;

/// RenameAsync progress state.
struct RenameRun {
    pane: usize,
    items: Vec<Entry>,
    index: usize,
    focused: Option<String>,
    focus_after: Option<String>,
}

struct DescriptionRun {
    pane: usize,
    location: String,
    tab: usize,
    generation: u64,
    search: bool,
    directory: PathBuf,
    items: Vec<Entry>,
    index: usize,
    include_legacy: bool,
}
impl DescriptionRun {
    fn matches(&self, app: &App) -> bool {
        let p = &app.panes[self.pane];
        p.tab == self.tab
            && location_key(p) == self.location
            && p.pending_local_navigation.is_none()
            && p.search_results == self.search
            && (!self.search || p.generation == self.generation)
    }
}

/// Non-modal, cancellable delete preflight with an immutable path reservation.
pub(super) struct DeletePreparation {
    pub serial: u64,
    pub cancel: Arc<AtomicBool>,
    pub reservation: super::file_operation::TransferReservation,
    pub label: String,
}

/// Progress state of the DeleteAsync protected item checks.
pub(super) struct DeleteRun {
    pub scan: Option<Arc<AtomicBool>>,
    pub tree_target: Option<PathBuf>,
    pub paths: Vec<PathBuf>,
    pub items: Vec<(PathBuf, u32)>,
    pub total_items: Option<u64>,
    pub index: usize,
    pub approve_all: bool,
    pub skipped: Vec<PathBuf>,
}

/// C# DeleteWarningWindow.DisplayName: the last name without the trailing separator, otherwise (drive root) the path as is.
pub(super) fn display_name(path: &Path) -> String {
    let text = path.to_string_lossy();
    let trimmed = text.trim_end_matches(['\\', '/']);
    let name = Path::new(trimmed)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.is_empty() {
        text.into_owned()
    } else {
        name
    }
}

/// Format numbered localization placeholders without rescanning inserted values.
/// A path or an error containing "{1}" must stay literal.
pub(super) fn operation_format(
    language: &compat::Language,
    key: &str,
    fallback: &str,
    args: &[&dyn std::fmt::Display],
) -> String {
    use std::fmt::Write as _;
    let template = language.text(key, fallback);
    let mut rest = template.as_str();
    let mut out = String::with_capacity(rest.len());
    while let Some(open) = rest.find('{') {
        let (before, tail) = rest.split_at(open);
        out.push_str(before);
        if let Some(close) = tail.find('}') {
            if let Ok(index) = tail[1..close].parse::<usize>() {
                if let Some(value) = args.get(index) {
                    let _ = write!(&mut out, "{value}");
                    rest = &tail[close + 1..];
                    continue;
                }
            }
        }
        out.push('{');
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

/// A read-only network capability check must never execute an old
/// selection after navigation, cancellation or a different tree dialog.
enum DeleteRouteOrigin {
    Pane {
        index: usize,
        path: PathBuf,
        tab: usize,
        generation: u64,
    },
    Tree {
        serial: u64,
    },
}
pub(super) struct DeleteRouteRequest {
    paths: Vec<PathBuf>,
    tree_target: Option<PathBuf>,
    origin: DeleteRouteOrigin,
    cancel: Arc<AtomicBool>,
}

impl App {
    pub(super) fn notice_operation(&mut self, text: &str) {
        self.system_box("", text, MB_OK, |_, _, _| {});
    }

    pub(super) fn warn_operation(&mut self, text: &str) {
        self.system_box(
            "NDR",
            text,
            MB_OK | ndr::msgbox::MB_ICONEXCLAMATION,
            |_, _, _| {},
        );
    }

    /// [RES]/[Root] text (language file value, otherwise the original English literal).
    pub(super) fn root_text(&self, key: &str, fallback: &str) -> String {
        self.language_pack.text(&format!("RES.{key}"), fallback)
    }

    /// Target items in display order (original FUN_00485bbc: marked items, otherwise the cursor item).
    pub(super) fn target_entries(&self, pane: usize) -> Vec<Entry> {
        self.panes[pane].operation_entries().cloned().collect()
    }

    /// Only for callers that have independently proved the displayed rows
    /// belong to the current location. Never use during actual navigation.
    pub(super) fn displayed_target_entries(&self, pane: usize) -> Vec<Entry> {
        self.panes[pane]
            .displayed_operation_entries()
            .cloned()
            .collect()
    }

    fn focused_name(&self, pane: usize) -> Option<String> {
        let p = &self.panes[pane];
        (!p.loading)
            .then(|| p.entries.get(p.cursor).map(|e| e.name.clone()))
            .flatten()
    }

    /// C# FocusPaneItemByName after RefreshPaneAsync: when the new list arrives, put the cursor on that name (case-insensitive).
    pub(super) fn refresh_and_focus(&mut self, pane: usize, name: Option<String>) {
        self.pending_focus[pane] = name;
        self.refresh(pane);
    }

    /// Original FUN_0040c31c (C# ShowNameOperationError): system error text (else MSG_UNKNOWN_ERROR), TITLE_ERROR caption, error icon.
    /// With ask_continue, "\n" + MSG_WANTTOCONTINUE2 and yes/no. The callback receives whether to continue (true).
    pub(super) fn show_name_operation_error(
        &mut self,
        error: u32,
        ask_continue: bool,
        then: impl FnOnce(&mut App, bool, &egui::Context) + 'static,
    ) {
        let mut text = names::system_message(error).unwrap_or_else(|| {
            self.root_text(
                "MSG_UNKNOWN_ERROR",
                "Unknown error occurred. Error number: %d",
            )
            .replace("%d", &error.to_string())
        });
        let title = self.root_text("TITLE_ERROR", "NexusFile Error");
        let flags = if ask_continue {
            text.push('\n');
            text.push_str(&self.root_text(
                "MSG_WANTTOCONTINUE2",
                "Do you want to keep working on the rest of the files?",
            ));
            MB_YESNO | MB_ICONHAND
        } else {
            MB_OK | MB_ICONHAND
        };
        self.system_box(&title, &text, flags, move |app, result, ctx| {
            then(app, !ask_continue || result == IDYES, ctx)
        });
    }

    /// Original FUN_00432378 (C# NewFolderAsync): default is the short date ('\' and '/' -> '-'), no trimming or character filtering, empty input does nothing,
    /// CreateDirectoryW (no intermediate folders, an existing name fails). Failure shows only an error box; success refreshes and puts the cursor on the new folder.
    pub(super) fn new_folder(&mut self) {
        if self.panes[self.active].vault.is_some() {
            return self.vault_new_item(true);
        }
        let pane = self.active;
        if self.panes[pane].remote.is_some() {
            return self.ftp_new_folder(pane);
        }
        if self.panes[pane].archive.is_some() {
            return self.archive_new_folder(pane);
        }
        let directory = self.panes[pane].path.to_string_lossy().into_owned();
        let title = self.root_text("TITLE_NEWFOLDER", "New Folder");
        let message = self.root_text("MSG_NEWFOLDER", "Type a folder name to be created.");
        self.prompt_file_name(
            &title,
            &message,
            &names::new_folder_default_name(),
            move |app, value, _| {
                let Some(name) = value.filter(|v| !v.is_empty()) else {
                    return;
                };
                let path = names::combine_typed_name(&directory, &name);
                if !app.mutation_paths_available(&[PathBuf::from(&path)]) {
                    return;
                }
                let error = names::create_directory(&path);
                if error != 0 {
                    return app.show_name_operation_error(error, false, |_, _, _| {});
                }
                app.refresh_and_focus(pane, Some(display_name(Path::new(&path))));
                app.completion_notice_operation(
                    app.language_pack
                        .text("NDR.OP_FILE_FOLDER_CREATED", "Folder created"),
                    name,
                );
            },
        );
    }

    /// Original FUN_00434630 (C# CreateEmptyFileAsync): empty default; CreateFileW(CREATE_NEW) never empties an existing item.
    /// Approved fix: the original silently ignores failure, NDR reports it. Then refresh and put the cursor on the typed name.
    pub(super) fn create_empty_file(&mut self) {
        if self.panes[self.active].vault.is_some() {
            return self.vault_new_item(false);
        }
        let pane = self.active;
        if self.panes[pane].archive.is_some() {
            return self.archive_empty_file(pane);
        }
        let directory = self.panes[pane].path.to_string_lossy().into_owned();
        let title = self.root_text("TITLE_CREATEEMPTYFILE", "Create an empty file");
        let message = self.root_text(
            "MSG_CREATEEMPTYFILE",
            "0 byte file will be created.\nType a new file name to be created.",
        );
        self.prompt_file_name(&title, &message, "", move |app, value, _| {
            let Some(name) = value.filter(|v| !v.is_empty()) else {
                return;
            };
            let path = names::combine_typed_name(&directory, &name);
            if !app.mutation_paths_available(&[PathBuf::from(&path)]) {
                return;
            }
            let error = names::create_empty_file(&path);
            if error != 0 {
                app.show_name_operation_error(error, false, |_, _, _| {});
            }
            app.refresh_and_focus(pane, Some(names::find_file_name(&path)));
            if error == 0 {
                app.completion_notice_operation(
                    app.language_pack
                        .text("NDR.OP_FILE_FILE_CREATED", "File created"),
                    name,
                );
            }
        });
    }

    /// Original FUN_004351cc (C# RenameAsync): TfRename for each item in display order. Cancel stops.
    /// New name = the name when the extension is empty, else name + "." + extension. MoveFileW within the same folder.
    pub(super) fn rename_items(&mut self) {
        if self.panes[self.active].vault.is_some() {
            return self.vault_rename_item();
        }
        let pane = self.active;
        if self.panes[pane].remote.is_some() {
            return self.ftp_rename(pane);
        }
        if self.panes[pane].archive.is_some() {
            return self.archive_rename(pane);
        }
        let on_drive_item = self.panes[pane]
            .entries
            .get(self.panes[pane].cursor)
            .is_some_and(|e| e.drive);
        if super::panes::is_drives(&self.panes[pane].path) || on_drive_item {
            return self.rename_drive_label(pane);
        }
        let items = self.target_entries(pane);
        if items.is_empty() {
            return;
        }
        let focused = self.focused_name(pane);
        self.rename_step(RenameRun {
            pane,
            items,
            index: 0,
            focused,
            focus_after: None,
        });
    }

    fn rename_step(&mut self, mut run: RenameRun) {
        let Some(entry) = run.items.get(run.index).cloned() else {
            return self.finish_rename(run);
        };
        let encrypted_folder = entry.path.is_file()
            && entry
                .path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("ndr"));
        let (name, extension) = names::split_for_rename(&entry.name, entry.is_dir);
        let count = run.items.len();
        let file_name = entry.name.clone();
        self.rename_dialog(
            &file_name,
            &name,
            &extension,
            run.index + 1,
            count,
            move |app, value, _| {
                let Some((new_name, new_extension)) = value else {
                    return app.finish_rename(run);
                };
                let directory = entry
                    .path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| app.panes[run.pane].path.clone());
                let mut target_name = if new_extension.is_empty() {
                    new_name
                } else {
                    format!("{new_name}.{new_extension}")
                };
                if encrypted_folder && !target_name.to_ascii_lowercase().ends_with(".ndr") {
                    target_name.push_str(".ndr");
                }
                if !app.mutation_paths_available(&[
                    entry.path.to_path_buf(),
                    directory.join(&target_name),
                ]) {
                    return app.finish_rename(run);
                }
                let target = directory.join(&target_name);
                let error = names::move_file_path(&entry.path.as_path(), &target);
                if error == 0 {
                    app.invalidate_folder_mutations(
                        &super::pane_chrome::FolderMutationScope::from_operation(
                            &Operation::Rename {
                                source: entry.path.to_path_buf(),
                                destination: target,
                            },
                        ),
                    );
                    app.completion_notice_operation(
                        app.language_pack
                            .text("NDR.OP_FILE_RENAME_COMPLETED", "Rename completed"),
                        target_name.clone(),
                    );
                    // Original FUN_004361f8 -> FUN_0040f7f0: the description follows the new name.
                    let include_legacy = app.settings.flag("UseDescriptionFile", true);
                    if let Err(message) = compat::rename_descriptions(
                        &directory,
                        &[(entry.name.clone(), target_name.clone())],
                        include_legacy,
                    ) {
                        app.status = message;
                    }
                    if run
                        .focused
                        .as_deref()
                        .is_some_and(|f| names::equals_ignore_case(f, &entry.name))
                    {
                        run.focus_after = Some(if encrypted_folder {
                            target_name
                                .strip_suffix(".ndr")
                                .unwrap_or(&target_name)
                                .to_owned()
                        } else {
                            target_name
                        });
                    }
                    run.index += 1;
                    return app.rename_step(run);
                }
                // MoveFileW is the authoritative no-overwrite check. Both
                // collision codes must retry this same item, not advance the
                // multi-item run or require acknowledging an error box.
                if matches!(
                    error,
                    windows_sys::Win32::Foundation::ERROR_FILE_EXISTS
                        | windows_sys::Win32::Foundation::ERROR_ALREADY_EXISTS
                ) {
                    app.rename_collision_notice(&target_name);
                    return app.rename_step(run);
                }
                // The original asks whether to continue only when items remain after the failed one.
                let ask = count - 1 > run.index;
                app.show_name_operation_error(error, ask, move |app, go_on, _| {
                    if go_on {
                        run.index += 1;
                        app.rename_step(run);
                    } else {
                        app.finish_rename(run);
                    }
                });
            },
        );
    }

    fn finish_rename(&mut self, run: RenameRun) {
        self.refresh_and_focus(run.pane, run.focus_after);
    }

    /// Drive item branch of original FUN_004351cc: if the drive is ready, TfGetText(window title, MSG_DRIVELABEL, current volume name).
    /// On OK with non-empty text, SetVolumeLabelW(root, name). Success rereads; ERROR_ACCESS_DENIED (5) shows ACCESS_DENIED;
    /// other failures are ignored. ACCESS_DENIED is the brief notice over that list like the original (FUN_0040e138, TfMessage).
    fn rename_drive_label(&mut self, pane: usize) {
        let Some(entry) = self.panes[pane]
            .entries
            .get(self.panes[pane].cursor)
            .cloned()
        else {
            return;
        };
        let Some(label) = (self.system.volume_label)(&entry.path.as_path()) else {
            return;
        };
        let message = self
            .language_pack
            .text("RES.MSG_DRIVELABEL", "Rename Drive. Type a new drive name.");
        let root = entry.path.to_path_buf();
        self.prompt(
            "NDR",
            &message,
            &label,
            None,
            false,
            move |app, value, _| {
                let Some(value) = value.filter(|v| !v.is_empty()) else {
                    return;
                };
                match (app.system.set_volume_label)(&root, &value) {
                    Ok(()) => {
                        super::panes::DriveListCache::invalidate(&app.drive_list);
                        app.refresh(pane)
                    }
                    Err(5) => {
                        let text = app.language_pack.text("RES.ACCESS_DENIED", "Access Denied");
                        app.pane_message(pane, text);
                    }
                    Err(_) => {}
                }
            },
        );
    }

    /// Original FUN_00432958 (C# EditDescriptionAsync): TfGetText(TITLE_DESCRIPT, MSG_DESCRIPT with %s = name) for each item in display order.
    /// Cancel stops. OK saves the description (empty removes it) and unmarks the item. At the end descript.ion is moved and the pane refreshed.
    pub(super) fn edit_descriptions(&mut self) {
        let pane = self.active;
        if self.panes[pane].archive.is_some() || self.panes[pane].remote.is_some() {
            return self.warn_operation(&self.language_pack.text(
                "NDR.OP_FILE_COMMENTS_CANNOT_BE_CHANGED_INSIDE_AN_ARCHIVE_OR_A",
                "Comments cannot be changed inside an archive or a remote folder.",
            ));
        }
        if !self.vault_has_filesystem(pane) {
            return;
        }
        let items = self.target_entries(pane);
        if items.is_empty() {
            return;
        }
        let p = &self.panes[pane];
        self.description_step(DescriptionRun {
            pane,
            location: location_key(p),
            tab: p.tab,
            generation: p.generation,
            search: p.search_results,
            directory: self.command_directory(pane),
            items,
            index: 0,
            include_legacy: self.settings.flag("UseDescriptionFile", true),
        });
    }

    fn description_step(&mut self, mut run: DescriptionRun) {
        if !run.matches(self) {
            return;
        }
        let Some(entry) = run.items.get(run.index).cloned() else {
            return self.finish_descriptions(run);
        };
        // Recursive hits can have identical basenames in different folders.
        let (directory, target) = if run.search {
            let Some(parent) = entry.path.parent() else {
                return;
            };
            (parent.to_path_buf(), entry.path.to_path_buf())
        } else {
            (
                run.directory.clone(),
                if self.panes[run.pane].vault.is_some() {
                    run.directory.join(&entry.name)
                } else {
                    entry.path.to_path_buf()
                },
            )
        };
        let name = entry.name;
        let include_legacy = run.include_legacy;
        let current = compat::read_descriptions(&directory, include_legacy)
            .ok()
            .and_then(|map| {
                map.into_iter()
                    .find(|(key, _)| names::equals_ignore_case(key, &name))
                    .map(|(_, value)| value)
            })
            .unwrap_or_default();
        let title = self.root_text("TITLE_DESCRIPT", "File Comment");
        let message = self
            .root_text("MSG_DESCRIPT", "Add/Edit comment for a file.\nComment will be shown on file information status bar.\n<b>%s</b>")
            .replace("%s", &name);
        self.prompt(
            &title,
            &message,
            &current,
            None,
            false,
            move |app, value, _| {
                if !run.matches(app) {
                    return;
                }
                let Some(value) = value else {
                    return app.finish_descriptions(run);
                };
                if !app.mutation_paths_available(&[target.clone(), directory.join("descript.dat")])
                {
                    return;
                }
                if let Err(message) =
                    compat::set_description(&directory, &name, &value, include_legacy)
                {
                    // C# ends the flow with an exception (no refresh).
                    app.status = message;
                    return;
                }
                let p = &mut app.panes[run.pane];
                if let Some(row) = p
                    .entries
                    .iter()
                    .position(|e| e.path == target && e.name == name)
                {
                    p.selected.remove(&row);
                }
                run.index += 1;
                app.description_step(run);
            },
        );
    }

    fn finish_descriptions(&mut self, run: DescriptionRun) {
        if !run.matches(self) {
            return;
        }
        // Only an ordinary listing is a directory-wide migration source.
        if !run.search {
            let listed: Vec<String> = self.panes[run.pane]
                .entries
                .iter()
                .map(|e| e.name.clone())
                .collect();
            if let Err(message) =
                compat::migrate_legacy_descriptions(&run.directory, &listed, run.include_legacy)
            {
                self.status = message;
            }
        }
        self.refresh(run.pane);
    }

    /// Both pane states for macro expansion (current folder, marked names, cursor item).
    pub(super) fn macro_panes(&self) -> [compat::MacroPane; 2] {
        std::array::from_fn(|i| {
            let p = &self.panes[i];
            let focused = p.entries.get(p.cursor);
            let directory = if p.search_results {
                focused
                    .and_then(|e| e.path.parent())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| self.command_directory(i))
            } else {
                self.command_directory(i)
            };
            compat::MacroPane {
                path: directory,
                focused: focused.map(|e| e.name.clone()),
                selected: p
                    .selected
                    .iter()
                    .filter_map(|row| p.entries.get(row).map(|e| e.name.clone()))
                    .collect(),
                selected_paths: p.search_results.then(|| p.targets()),
                focused_is_dir: p.search_results.then(|| focused.is_some_and(|e| e.is_dir)),
            }
        })
    }

    /// Enters a folder item in the other pane (same rule as the folder branch of open_current).
    fn enter_folder(&mut self, pane: usize, entry: Entry) {
        if let Some(location) = self.panes[pane].archive.as_mut() {
            location.prefix = format!("{}/", entry.path.to_string_lossy().replace('\\', "/"));
            self.refresh(pane);
        } else if self.panes[pane].remote.is_some() {
            if entry.name == ".." {
                self.ftp_parent(pane);
            } else {
                self.ftp_open_dir(pane, &entry.name);
            }
        } else {
            self.navigate(pane, entry.path.to_path_buf(), true);
        }
    }

    /// Original FUN_00431dd4 (C# OpenWithParametersAsync, Ctrl+Enter): acts only on the cursor item.
    /// Folder: enter it, and if the other pane has a folder with the same name enter it there too (approved fix: a file with the same name is ignored).
    /// Files in archive or remote panes: ordinary open. Otherwise TfGetText(OPEN_WITH_PARAM, MSG_OPEN_WITH_PARAM with %s = name, empty default),
    /// expand $(...) macros and ShellExecuteExW(file, arguments, current folder). The shell reports failures; NDR shows nothing extra.
    pub(super) fn open_with_parameters(&mut self) {
        let pane = self.active;
        if self.panes[pane].loading {
            return;
        }
        let Some(focused) = self.panes[pane]
            .entries
            .get(self.panes[pane].cursor)
            .cloned()
        else {
            return;
        };
        if focused.is_dir {
            let other = 1 - pane;
            let twin = self.panes[other]
                .entries
                .iter()
                .find(|e| e.is_dir && names::equals_ignore_case(&e.name, &focused.name))
                .cloned();
            self.open_current();
            if let Some(twin) = twin {
                self.enter_folder(other, twin);
            }
            return;
        }
        if self.panes[pane].archive.is_some() || self.panes[pane].remote.is_some() {
            return self.open_current();
        }
        if !self.vault_has_filesystem(pane) {
            return;
        }
        let title = self.root_text("OPEN_WITH_PARAM", "Open with parameters");
        let message = self
            .root_text(
                "MSG_OPEN_WITH_PARAM",
                "Type parameters to be used with this file execution\n<b>%s</b>",
            )
            .replace("%s", &focused.name);
        let panes = self.macro_panes();
        let directory = panes[pane].path.clone();
        let path = if self.panes[pane].vault.is_some() {
            self.command_directory(pane).join(&focused.name)
        } else {
            focused.path.to_path_buf()
        };
        if let Err(error) = native::validate_shell_path(&path) {
            self.status = error;
            return;
        }
        let location = location_key(&self.panes[pane]);
        let tab = self.panes[pane].tab;
        let generation = self.panes[pane].generation;
        let search = self.panes[pane].search_results;
        self.prompt(&title, &message, "", None, false, move |app, value, _| {
            let Some(parameters) = value else { return };
            let p = &app.panes[pane];
            if p.tab != tab
                || location_key(p) != location
                || p.search_results != search
                || (search && p.generation != generation)
                || p.pending_local_navigation.is_some()
                || !app.vault_has_filesystem(pane)
            {
                return;
            }
            let expanded = compat::expand_command(&parameters, &panes[pane], &panes[0], &panes[1]);
            let _ = (app.shell_runner)(&path, &expanded, &directory);
        });
    }

    /// Original FUN_0042c734 (C# DeleteAsync): TfDelWarning when delconfirm is on or the mode is not the Recycle Bin.
    /// No stops; the Delete button switches to permanent delete. Permanent delete asks TfDelConfirm for each item with protected attributes.
    pub(super) fn delete_items(&mut self, recycle: bool) {
        if self.delete_flow_busy() {
            return;
        }
        if self.panes[self.active].vault.is_some() {
            return self.vault_remove_items();
        }
        let pane = self.active;
        if self.panes[pane].remote.is_some() {
            return self.ftp_delete(pane);
        }
        if self.panes[pane].archive.is_some() {
            return self.archive_delete(pane);
        }
        let paths = self.panes[pane].targets();
        if paths.is_empty() {
            return;
        }
        self.request_delete_paths(paths, recycle, None);
    }

    /// One delete flow owns its warning, preparation, protection questions
    /// and job. A repeated Delete command must not queue another flow.
    fn delete_flow_busy(&self) -> bool {
        self.delete_route_pending.is_some()
            || self.delete_preparation.is_some()
            || self.original_dialogs.iter().any(|dialog| {
                matches!(
                    &dialog.kind,
                    DialogKind::DeleteWarning { .. } | DialogKind::DeleteConfirm { .. }
                )
            })
    }

    fn show_delete_preparing(&mut self, paths: &[PathBuf], cancel: Arc<AtomicBool>) {
        self.msgbox_serial += 1;
        self.delete_preparation = Some(DeletePreparation {
            serial: self.msgbox_serial,
            cancel,
            reservation: super::file_operation::TransferReservation::deleting(paths),
            label: paths
                .first()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        });
        self.egui_ctx.request_repaint();
    }

    fn close_delete_preparing(&mut self, cancel: &Arc<AtomicBool>) -> bool {
        if self
            .delete_preparation
            .as_ref()
            .is_some_and(|p| Arc::ptr_eq(&p.cancel, cancel))
        {
            self.delete_preparation = None;
            true
        } else {
            false
        }
    }

    pub(super) fn cancel_delete_preparation(&mut self) {
        if let Some(preparation) = self.delete_preparation.take() {
            preparation.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(cancel) = self.delete_route_pending.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn delete_preparation_ui(&mut self, ctx: &egui::Context) {
        let Some(preparation) = self.delete_preparation.as_ref() else {
            return;
        };
        let id = egui::Id::new(("ndr-delete-preparing", preparation.serial));
        let title = self.language_pack.text("RES.DELETING", "Deleting...");
        let message = self.language_pack.text(
            "NDR.OP_TRANSFER_PREPARING_THE_OPERATION",
            "Preparing the operation.",
        );
        let cancel_label = super::favorites_dialog::access_key(
            &self
                .language_pack
                .text("formProgress.Caption.btnCancel", "&Cancel"),
        )
        .0;
        let offset = ctx
            .data(|d| d.get_temp::<egui::Vec2>(id.with("ndr-drag-offset")))
            .unwrap_or_default();
        let covered = !self.original_dialogs.is_empty() || !self.msgboxes.is_empty();
        let mut cancel = false;
        egui::Area::new(id)
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, offset)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    let width = (ctx.content_rect().width() - 40.0).clamp(120.0, 320.0);
                    ui.set_width(width);
                    ui.set_max_width(width);
                    if super::modal_title_bar(ui, id, &title, None) {
                        cancel = true;
                    }
                    ui.separator();
                    ui.add(egui::Label::new(message).wrap());
                    ui.add(egui::Label::new(&preparation.label).truncate());
                    ui.add_space(6.0);
                    ui.add_sized([width, 14.0], super::progress_bar::bar(None, 14.0));
                    ui.add_space(10.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(
                                !covered,
                                egui::Button::new(&cancel_label).min_size(egui::vec2(90.0, 25.0)),
                            )
                            .clicked()
                        {
                            cancel = true;
                        }
                    });
                });
            });
        if cancel && !covered {
            self.cancel_delete_preparation();
        }
    }

    /// Keep the same confirmation and default buttons across providers.
    /// Capability discovery for WSL is read-only and runs off the UI thread.
    pub(super) fn request_delete_paths(
        &mut self,
        paths: Vec<PathBuf>,
        recycle: bool,
        tree_target: Option<PathBuf>,
    ) {
        // Suppress repeated Delete keypresses while a probe is active.
        // Escape explicitly cancels it, and stale scopes never execute.
        if paths.is_empty()
            || self.delete_flow_busy()
            || !self.delete_paths_available(&paths, recycle)
        {
            return;
        }
        let network = paths.iter().any(|p| fsops::is_network_delete_path(p));
        if recycle && network && paths.iter().any(|p| fsops::is_wsl_unc(p)) {
            let Some(request) = self.begin_delete_route(paths, tree_target) else {
                return;
            };
            let cancel = request.cancel.clone();
            self.show_delete_preparing(&request.paths, cancel.clone());
            let tx = self.async_tx.clone();
            let repaint = self.egui_ctx.clone();
            let spawned = thread::Builder::new()
                .name("ndr-delete-route".into())
                .spawn(move || {
                    let available =
                        fsops::recycle_available_cancellable(&request.paths, &request.cancel);
                    if tx
                        .send(AsyncResult::DeleteRoute { request, available })
                        .is_ok()
                    {
                        repaint.request_repaint();
                    }
                });
            if spawned.is_err() {
                self.delete_route_pending = None;
                self.close_delete_preparing(&cancel);
                self.status = self
                    .language_pack
                    .text("NDR.OP_TRANSFER_OPERATION_FAILED", "Operation failed");
            }
            return;
        }
        let literal = paths.iter().any(|p| fsops::delete_requires_literal_path(p));
        self.finish_delete_route(paths, tree_target, recycle, !network && !literal, network);
    }

    pub(super) fn begin_delete_route(
        &mut self,
        paths: Vec<PathBuf>,
        tree_target: Option<PathBuf>,
    ) -> Option<DeleteRouteRequest> {
        if paths.is_empty() {
            return None;
        }
        let origin = if tree_target.is_some() {
            let dialog = self.original_dialogs.last()?;
            if !matches!(&dialog.kind, DialogKind::FolderTree(_)) {
                return None;
            }
            DeleteRouteOrigin::Tree {
                serial: dialog.serial,
            }
        } else {
            let index = self.active;
            let pane = &self.panes[index];
            DeleteRouteOrigin::Pane {
                index,
                path: pane.path.clone(),
                tab: pane.tab,
                generation: pane.generation,
            }
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.delete_route_pending = Some(cancel.clone());
        Some(DeleteRouteRequest {
            paths,
            tree_target,
            origin,
            cancel,
        })
    }

    pub(super) fn cancel_pending_delete_route(&mut self) -> bool {
        if let Some(cancel) = self.delete_route_pending.take() {
            cancel.store(true, Ordering::Relaxed);
            self.close_delete_preparing(&cancel);
            true
        } else {
            false
        }
    }

    pub(super) fn apply_delete_route(&mut self, request: DeleteRouteRequest, available: bool) {
        // A stale result must not clear a newer outstanding request.
        if !self
            .delete_route_pending
            .as_ref()
            .is_some_and(|p| Arc::ptr_eq(p, &request.cancel))
        {
            return;
        }
        self.delete_route_pending = None;
        self.close_delete_preparing(&request.cancel);
        if request.cancel.load(Ordering::Relaxed) {
            return;
        }
        let current = match &request.origin {
            DeleteRouteOrigin::Pane {
                index,
                path,
                tab,
                generation,
            } => {
                let pane = &self.panes[*index];
                self.active == *index
                    && pane.path == *path
                    && pane.tab == *tab
                    && pane.generation == *generation
                    && pane.archive.is_none()
                    && pane.remote.is_none()
                    && pane.vault.is_none()
                    && self.original_dialogs.is_empty()
                    && self.msgboxes.is_empty()
                    && pane.targets() == request.paths
            }
            DeleteRouteOrigin::Tree { serial } => {
                self.original_dialogs.last().is_some_and(|dialog| {
                    if dialog.serial != *serial {
                        return false;
                    }
                    let DialogKind::FolderTree(form) = &dialog.kind else {
                        return false;
                    };
                    form.focused.is_some_and(|item| {
                        request.tree_target.as_deref()
                            == Some(Path::new(&form.tree.full_path(item)))
                    })
                })
            }
        };
        if current {
            self.finish_delete_route(request.paths, request.tree_target, true, available, true);
        }
    }

    pub(super) fn finish_delete_route(
        &mut self,
        paths: Vec<PathBuf>,
        tree_target: Option<PathBuf>,
        recycle: bool,
        available: bool,
        network: bool,
    ) {
        if paths.is_empty()
            || self.delete_flow_busy()
            || !self.delete_paths_available(&paths, recycle)
        {
            return;
        }
        let use_bin = recycle && available;
        // Network fallback always confirms a permanent operation, even
        // when ordinary recycle confirmations are disabled. Yes and Delete
        // have identical effects; No and Escape are non-destructive.
        if self.settings.flag("ConfirmDelete", true) || !use_bin {
            let mode = if use_bin {
                DeleteWarningMode::Recycle
            } else if network && !available {
                DeleteWarningMode::NetworkDelete
            } else {
                DeleteWarningMode::Delete
            };
            let first = display_name(&paths[0]);
            self.delete_warning(
                mode,
                paths.len(),
                &first,
                move |app, choice, _| match choice {
                    DeleteWarningChoice::No => {}
                    DeleteWarningChoice::Delete => {
                        app.delete_confirmed_impl(paths, false, tree_target)
                    }
                    DeleteWarningChoice::Yes => {
                        app.delete_confirmed_impl(paths, use_bin, tree_target)
                    }
                },
            );
        } else {
            self.delete_confirmed_impl(paths, use_bin, tree_target);
        }
    }

    fn delete_confirmed_impl(
        &mut self,
        paths: Vec<PathBuf>,
        recycle: bool,
        tree_target: Option<PathBuf>,
    ) {
        if !self.delete_paths_available(&paths, recycle) {
            return;
        }
        if recycle {
            if tree_target.is_none() {
                self.original_take_marks(self.active, &paths);
            }
            let mut progress = super::file_operation::delete_progress(&paths, false);
            // Recycling reports completed selected roots, not their descendants.
            progress.total_files = Some(paths.len() as u64);
            let serial = self.next_job_serial;
            self.start_job(
                "Delete".into(),
                Operation::Delete {
                    sources: paths,
                    recycle: true,
                },
                JobReport::Delete {
                    recycle: true,
                    skipped: 0,
                },
                Some(progress),
            );
            if self.next_job_serial != serial {
                if let Some(job) = self
                    .job
                    .iter_mut()
                    .chain(self.background_jobs.iter_mut())
                    .find(|job| job.serial == self.next_job_serial)
                {
                    job.tree_delete = tree_target;
                }
            }
            return;
        }
        // Keep a cancellable, non-modal preparation visible during the
        // protected-item scan. Preserve approval before permanent deletion.
        let tx = self.async_tx.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let repaint = self.egui_ctx.clone();
        self.show_delete_preparing(&paths, cancel.clone());
        let spawned = thread::Builder::new()
            .name("ndr-delete-prepare".into())
            .spawn(move || {
                if let Some(scan) = fsops::inspect_protected_delete_scan(&paths, &worker_cancel)
                    && scan.complete
                {
                    if tx
                        .send(AsyncResult::ProtectedItems(DeleteRun {
                            scan: Some(worker_cancel),
                            tree_target,
                            paths,
                            items: scan.items,
                            total_items: scan.total_items,
                            index: 0,
                            approve_all: false,
                            skipped: vec![],
                        }))
                        .is_ok()
                    {
                        repaint.request_repaint();
                    }
                } else if !worker_cancel.load(Ordering::Relaxed) {
                    let _ = tx.send(AsyncResult::ProtectedScanIncomplete(worker_cancel));
                    repaint.request_repaint();
                }
            });
        if spawned.is_err() {
            self.close_delete_preparing(&cancel);
            self.status = self
                .language_pack
                .text("NDR.OP_TRANSFER_OPERATION_FAILED", "Operation failed");
        }
    }

    /// Abort before opening any protected-item dialogs when the scan could not
    /// prove that every selected descendant was inspected.
    pub(super) fn protected_scan_incomplete(&mut self, cancel: &Arc<AtomicBool>) {
        if self.close_delete_preparing(cancel) && !cancel.load(Ordering::Relaxed) {
            let title = self
                .language_pack
                .text("NDR.OP_TRANSFER_OPERATION_FAILED", "Operation failed");
            let detail = self.catalog(
                "NDR.OP_DELETE_PROTECTED_SCAN_FAILED",
                "보호 항목을 모두 확인하지 못해 삭제를 시작하지 않았습니다.",
                "Could not verify all protected items, so deletion was not started.",
            );
            self.error_notice_operation(title, detail);
        }
    }

    /// TfDelConfirm for each protected item (QUE_DELCONFIRM with %s = path, HAS_ATTRIBUTES with %s = attribute names).
    /// Yes to all approves the rest, No keeps that item (for a folder, everything inside). At the end the delete job starts.
    pub(super) fn protected_step(&mut self, mut run: DeleteRun) {
        if let Some(scan) = run.scan.take() {
            // Discard late completions even when a newer scan is active.
            if !self.close_delete_preparing(&scan) || scan.load(Ordering::Relaxed) {
                return;
            }
        }
        while let Some((path, attributes)) = run.items.get(run.index).cloned() {
            if run.approve_all
                || run
                    .skipped
                    .iter()
                    .any(|root| fsops::delete_path_contains(&path, root))
            {
                run.index += 1;
                continue;
            }
            let mut labels = Vec::new();
            if attributes & FILE_ATTRIBUTE_READONLY != 0 {
                labels.push(self.root_text("READONLY", "Read only"));
            }
            if attributes & FILE_ATTRIBUTE_SYSTEM != 0 {
                labels.push(self.root_text("SYSTEM", "System"));
            }
            if attributes & FILE_ATTRIBUTE_HIDDEN != 0 {
                labels.push(self.root_text("HIDDEN", "Hidden"));
            }
            let attribute_text = self
                .root_text("HAS_ATTRIBUTES", "File/Folder Attributes: %s")
                .replace("%s", &labels.join(", "));
            let warning = self
                .root_text("QUE_DELCONFIRM", "%s\nThis file has important attributes\nAre you sure you want to delete this file?")
                .replace("%s", &path.to_string_lossy());
            self.delete_confirm(&warning, &attribute_text, move |app, choice, _| {
                match choice {
                    DeleteConfirmChoice::All => run.approve_all = true,
                    DeleteConfirmChoice::No => run.skipped.push(path),
                    DeleteConfirmChoice::Yes => {}
                    // Original FUN_00414884: answer 0x10 aborts the delete (FUN_0040ac38, ERROR_CANCELLED). NDR asks before deleting
                    // anything, so nothing is deleted (the original keeps what it deleted before reaching this item).
                    DeleteConfirmChoice::Cancel => return,
                }
                run.index += 1;
                app.protected_step(run);
            });
            return;
        }
        let skipped = run.skipped.len();
        let mut progress = super::file_operation::delete_progress(&run.paths, false);
        // Skipped subtrees invalidate the all-items denominator. The
        // worker discovers the remaining work as it deletes, without
        // another progress-only scan of the protected tree.
        if skipped == 0 {
            progress.total_files = run.total_items;
        }
        if run.tree_target.is_none() {
            self.original_take_marks(self.active, &run.paths);
        }
        let operation = if run.skipped.is_empty() {
            Operation::Delete {
                sources: run.paths,
                recycle: false,
            }
        } else {
            Operation::DeleteSkipping {
                sources: run.paths,
                skipped: run.skipped,
            }
        };
        let serial = self.next_job_serial;
        self.start_job(
            "Delete".into(),
            operation,
            JobReport::Delete {
                recycle: false,
                skipped,
            },
            Some(progress),
        );
        if self.next_job_serial != serial {
            if let Some(job) = self
                .job
                .iter_mut()
                .chain(self.background_jobs.iter_mut())
                .find(|job| job.serial == self.next_job_serial)
            {
                job.tree_delete = run.tree_target;
            }
        }
    }

    /// C# ShredAsync (original FUN_0042c734 mode 2): the MSG_DELWARN_SHRED warning always shows and has no Delete button. Only Yes proceeds.
    pub(super) fn shred_items(&mut self) {
        if self.delete_flow_busy() {
            return;
        }
        let pane = self.active;
        // Original miShredClick (0x431c60) also goes to FUN_0042c734 (mode 2), whose FTP mode branch deletes remotely regardless of the mode.
        if self.panes[pane].remote.is_some() {
            return self.ftp_delete(pane);
        }
        if self.panes[pane].archive.is_some() {
            // User request: archive items have no real file to overwrite, so they are deleted from the archive instead.
            return self.archive_delete(pane);
        }
        let paths = self.panes[pane].targets();
        if paths.is_empty() {
            return self.warn_operation(&self.language_pack.text(
                "NDR.OP_FILE_SELECT_THE_ITEMS_TO_SHRED",
                "Select the items to shred.",
            ));
        }
        let first = display_name(&paths[0]);
        self.delete_warning(
            DeleteWarningMode::Shred,
            paths.len(),
            &first,
            move |app, choice, _| {
                if choice == DeleteWarningChoice::Yes {
                    app.original_take_marks(pane, &paths);
                    let progress = super::file_operation::delete_progress(&paths, true);
                    app.start_job(
                        "Shred".into(),
                        Operation::Shred { sources: paths },
                        JobReport::Shred,
                        Some(progress),
                    );
                }
            },
        );
    }
}

#[cfg(test)]
mod operation_format_tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn bundled_zip_labels_and_archive_preview_keep_runtime_format() {
        let catalogs =
            std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/Resources/Languages"));
        let locales = compat::available_codes(catalogs);
        assert_eq!(locales.len(), 40);
        for code in locales {
            let pack = compat::Language::load(catalogs, &code);
            let primary = |key| {
                pack.primary_raw(key)
                    .unwrap_or_else(|| panic!("{code}: {key} is missing"))
            };
            let title = primary("NDR.OP_ARCHIVE_CREATE_ZIP_ARCHIVE");
            assert!(title.contains("ZIP"), "{code}: {title:?}");
            let filter = primary("NDR.OP_ARCHIVE_ZIP_ARCHIVES_ZIP");
            assert!(filter.ends_with("(*.zip)"), "{code}: {filter:?}");
            let default_name = primary("NDR.OP_ARCHIVE_NEW_ARCHIVE_ZIP");
            assert!(default_name.ends_with(".zip"), "{code}: {default_name:?}");
            assert!(
                !default_name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|']),
                "{code}: {default_name:?}"
            );
            let key = "NDR.OP_ARCHIVE_CREATED_THE_ZIP_FILE_0";
            assert_eq!(primary(key).matches("{0}").count(), 1, "{code}");
            let file = "archive-{0}.zip";
            let done = operation_format(&pack, key, "missing", &[&file]);
            assert_eq!(done.matches(file).count(), 1, "{code}: {done:?}");
            let key = "NDR.OP_ARCHIVE_MORE";
            assert!(primary(key).starts_with('\n'), "{code}");
            let more = operation_format(&pack, key, "missing", &[&12345]);
            assert!(
                more.starts_with('\n') && !more.contains('\r'),
                "{code}: {more:?}"
            );
            assert_eq!(more.matches('\n').count(), 1, "{code}: {more:?}");
            assert_eq!(more.matches("12345").count(), 1, "{code}: {more:?}");
            let key = "NDR.OP_ARCHIVE_EXTERNAL_VOLUME";
            let warning = primary(key);
            assert_eq!(warning.matches(".{0}").count(), 1, "{code}: {warning:?}");
            assert!(
                !warning.contains("{archive}") && !warning.contains("{sources}"),
                "{code}: {warning:?}"
            );
            let displayed = operation_format(&pack, key, "missing", &[&"rar"]);
            assert!(
                displayed.contains(".rar") && displayed.contains("ZIP") && displayed.contains("7z"),
                "{code}: {displayed:?}"
            );
        }
    }

    #[test]
    fn operation_catalog_reorders_arguments_and_does_not_interpolate_error_contents() {
        let dir = std::env::temp_dir().join(format!(
            "ndr-op-loc-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("en.lang"), "[NDR]\nOP_TEST=From {0} to {1}\n").unwrap();
        std::fs::write(dir.join("fr.lang"), "[NDR]\nOP_TEST=Vers {1} depuis {0}\n").unwrap();
        let language = compat::Language::load(&dir, "fr");
        let from = "source-{1}.txt";
        let to = "target-{0}.txt";
        assert_eq!(
            operation_format(&language, "NDR.OP_TEST", "unused", &[&from, &to]),
            "Vers target-{0}.txt depuis source-{1}.txt"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
