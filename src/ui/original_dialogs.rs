//! Original dialog boxes: TfGetText (input), TfRename (rename), TfDelWarning (delete warning), TfDelConfirm (confirm deleting protected items).
//! Same rules as C# NDR's InputDialog, RenameWindow, DeleteWarningWindow, DeleteConfirmationWindow.
//! Drawn as egui modals; results are returned through a callback. Only the most recently opened (topmost) dialog is visible at a time (they can stack like an input box on top of a window).
use super::combo_focus::ComboRowUi as _;
use super::dialog_focus::ButtonUi as _;
use super::*;
use eframe::egui::{FontId, text::LayoutJob};

pub(super) const INVALID_NAME_CHARACTERS: &str = "\\/:*?\"<>|";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DeleteWarningMode {
    Recycle,
    Delete,
    /// Three-button fallback for a provider without Recycle Bin support
    /// (remote, network, or virtual archive members). Both affirmative
    /// buttons explicitly confirm permanent deletion.
    NetworkDelete,
    Shred,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DeleteWarningChoice {
    Delete,
    Yes,
    No,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DeleteConfirmChoice {
    All,
    Yes,
    No,
    /// The window was closed without a button (original OnClose 0x41eea4 → 0x10): the whole delete stops.
    Cancel,
}

pub(super) enum DialogKind {
    /// `file_name`: bit 0 (+0x400) of the flags in the original TfGetText display FUN_0040bea0. If true, btnOKClick (0x428c64) blocks forbidden characters.
    Prompt {
        message: String,
        value: String,
        history: Option<Vec<String>>,
        password: bool,
        file_name: bool,
    },
    Rename {
        message: String,
        name: String,
        extension: String,
    },
    DeleteWarning {
        message: String,
        show_delete: bool,
        default_button: usize,
    },
    DeleteConfirm {
        message: String,
        attributes: String,
    },
    Attributes(AttributeForm),
    Split(super::split_dialogs::SplitForm),
    Join(super::split_dialogs::JoinForm),
    ListExport(Box<super::list_export_dialog::ListExportForm>),
    EditShortcut(super::shortcut_window::EditShortcutForm),
    AdvancedRename(Box<super::rename_dialog::RenameForm>),
    Search(Box<super::search_dialog::SearchForm>),
    Choice(ChoiceForm),
    Comparison(Box<super::compare_dialog::ComparisonForm>),
    Favorites(Box<super::favorites_dialog::FavoritesForm>),
    /// Original TfFolderTree (folder selection, F10).
    FolderTree(Box<super::folder_tree_dialog::FolderTreeForm>),
    /// C# CredentialsWindow.
    Credentials {
        user: String,
        password: String,
    },
    Destination(Box<super::destination_dialog::DestinationForm>),
    ArchiveCreate(Box<super::archive_dialog::ArchiveCreateForm>),
    /// C# DiskCopyWindow.
    DiskCopy(Box<super::disk_copy_dialog::DiskCopyForm>),
    /// C# RemoteWindow.
    Remote(Box<super::remote_window::RemoteForm>),
    /// C# RemoteTransferProgressWindow.
    RemoteTransfer(Box<super::remote_window::TransferForm>),
    /// C# RemotePermissionsWindow.
    RemotePermissions(Box<super::remote_window::PermissionForm>),
    /// C# RemoteSitesWindow.
    RemoteSites(Box<super::remote_sites::SitesForm>),
    /// C# RemoteSiteEditorWindow.
    SiteEditor(Box<super::remote_sites::SiteEditorForm>),
    /// Original TfFTPQuickConnect (quick connect in panel FTP mode).
    FtpQuickConnect(Box<super::ftp_pane::FtpQuickForm>),
    /// C# SettingsWindow.
    Settings(Box<super::settings_window::SettingsForm>),
    /// C# FunctionKeyEditWindow.
    FunctionKeyEdit(Box<super::function_key_editor::FunctionKeyEditForm>),

    /// C# FileConflictWindow.
    FileConflict(Box<super::file_operation::ConflictForm>),
    /// Unified checksum results, independently copyable for each algorithm.
    Checksum(Box<super::tools_dialog::ChecksumForm>),
}

/// C# ChoiceDialog: instruction text, a selection box (initial choice is `selected`), OK/Cancel.
#[derive(Clone, Debug)]
pub(super) struct ChoiceForm {
    pub message: String,
    pub options: Vec<String>,
    pub selected: usize,
}

pub(super) enum DialogResult {
    Text(Option<String>),
    Rename(Option<(String, String)>),
    DeleteWarning(DeleteWarningChoice),
    DeleteConfirm(DeleteConfirmChoice),
    Attributes(AttributeAction, Option<ndr::tools::AttributeChanges>),
    Split(Option<(PathBuf, u64, u64)>),
    Join(Option<super::split_dialogs::JoinOptions>),
    /// File list save window: Some(()) OK (btnSave, ModalResult 1), None Cancel.
    ListExport(Option<()>),
    EditShortcut(Option<String>),
    AdvancedRename(bool),
    Search(Option<ndr::tools::SearchCriteria>),
    /// Index of the chosen item (None on cancel).
    Choice(Option<usize>),
    /// (include subfolders, compare file contents).
    /// Differences whose "Copy" was enabled in the sync preview (original order). None if the comparison result window is closed.
    Comparison(Option<Vec<ndr::folder_compare::Difference>>),
    /// (files to delete, whether to also empty the recycle bin). None on cancel.
    /// Saved (name, path) fields. None on cancel.
    Favorites(Option<Vec<(String, String)>>),
    /// Chosen folder. None on cancel.
    FolderTree(Option<PathBuf>),
    /// (user name (leading/trailing whitespace trimmed), password). None on cancel.
    Credentials(Option<(String, String)>),
    /// Chosen destination folder (full path). None on cancel.
    Destination(Option<PathBuf>),
    ArchiveCreate(Option<super::archive_dialog::ArchiveChoice>),
    /// Disk copy window was closed (C# MainWindow does not use the ShowDialog result).
    DiskCopy,
    Remote,
    RemoteTransfer,
    /// (action, permission bits). None on cancel.
    RemotePermissions(Option<(super::remote_window::PermissionAction, u32)>),
    /// Saved site list and the index of the site to connect to. None on cancel.
    RemoteSites(Option<(Vec<super::remote_window::SiteProfile>, Option<usize>)>),
    SiteEditor(Option<super::remote_window::SiteProfile>),
    /// Connection input values. None on cancel.
    FtpQuickConnect(Option<super::ftp_pane::FtpQuickForm>),
    /// Confirmed copy of the settings. None on cancel.
    Settings(Option<ndr::settings::Settings>),
    FunctionKeyEdit(Option<super::function_key_editor::Binding>),

    /// (chosen answer, apply to all). None (= cancel) if the window is closed.
    FileConflict(Option<(ndr::fsops::ConflictChoice, bool)>),
    /// Checksum window was closed.
    Checksum,
}

/// C# FileAttributeDialogAction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AttributeAction {
    Apply,
    ApplyToAll,
    Skip,
    Cancel,
}

/// Input state of the C# AttributeTimeWindow. Attribute fields have three states (None = unchanged, the initial state).
#[derive(Clone, Debug)]
pub(super) struct AttributeForm {
    pub path: String,
    pub archive: Option<bool>,
    pub read_only: Option<bool>,
    pub hidden: Option<bool>,
    pub system: Option<bool>,
    pub recursive: bool,
    pub apply_to_folders: bool,
    pub change_time: bool,
    pub date: chrono::NaiveDate,
    pub time: chrono::NaiveTime,
}

impl AttributeForm {
    /// Original FUN_0043657c → FUN_0041a0e8: for each item, set the checkboxes to a two-state value from that item's attributes
    /// (GetFileAttributesW: 0x20 A, 1 R, 2 H, 4 S), and the date/time fields to that item's modification time (files GetFileSystemTime, folders GetDirSystemTime, local time).
    /// Changed: the original used the previous item's time (1899-12-30 for the first) when it could not open the file → now uses the current time.
    pub(super) fn new(path: &Path) -> Self {
        use std::os::windows::fs::MetadataExt;
        let metadata = ndr::tools::attribute_metadata(path).ok();
        let attributes = metadata.as_ref().map(|m| m.file_attributes());
        let modified = metadata
            .and_then(|m| m.modified().ok())
            .map_or_else(chrono::Local::now, chrono::DateTime::<chrono::Local>::from);
        let bit = |mask: u32| attributes.map(|bits| bits & mask != 0);
        Self {
            path: path.to_string_lossy().into_owned(),
            archive: bit(0x20),
            read_only: bit(0x1),
            hidden: bit(0x2),
            system: bit(0x4),
            recursive: false,
            apply_to_folders: true,
            change_time: false,
            date: modified.date_naive(),
            time: chrono::Timelike::with_nanosecond(&modified.time(), 0)
                .unwrap_or_else(|| modified.time()),
        }
    }

    /// Original FUN_0041a200 (checkboxes → attributes) and FUN_0041a264 (date/time fields → local time → FILETIME). The time is changed only when chkChangeTime is set.
    pub(super) fn changes(&self) -> Result<ndr::tools::AttributeChanges, ()> {
        let modified = if self.change_time {
            let local = self
                .date
                .and_time(self.time)
                .and_local_timezone(chrono::Local)
                .earliest()
                .ok_or(())?;
            Some(std::time::SystemTime::from(local))
        } else {
            None
        };
        Ok(ndr::tools::AttributeChanges {
            archive: self.archive,
            hidden: self.hidden,
            system: self.system,
            read_only: self.read_only,
            modified,
            recursive: self.recursive,
            apply_to_folders: self.apply_to_folders,
        })
    }
}

/// Original TCheckBox (no AllowGrayed): toggles between two states.
fn cycle(state: &mut Option<bool>) {
    *state = Some(*state != Some(true));
}

pub(super) type DialogCallback = Box<dyn FnOnce(&mut App, DialogResult, &egui::Context)>;

pub(super) struct OriginalDialog {
    pub title: String,
    pub kind: DialogKind,
    pub serial: u64,
    pub focused: bool,
    pub(super) vault_search_pane: Option<usize>,
    on_result: Option<DialogCallback>,
}

impl OriginalDialog {
    pub(super) fn wipe_vault_search(&mut self) {
        use zeroize::Zeroize;
        if self.vault_search_pane.is_none() {
            return;
        }
        match &mut self.kind {
            DialogKind::Prompt { value, history, .. } => {
                value.zeroize();
                if let Some(history) = history {
                    history.zeroize();
                }
            }
            DialogKind::Choice(form) => form.options.zeroize(),
            _ => {}
        }
    }
}

/// Converts Delphi TOpenDialog.Filter ("name|pattern|name|pattern") into (name, pattern) pairs. An unpaired trailing fragment is discarded.
/// Reads the BMP (BI_RGB, 4/8/24-bit, bottom-up) in DFM Glyph.Data. Like VCL TSpeedButton (TButtonGlyph), treats the color of the bottom-left pixel as
/// transparent.
pub(super) fn decode_glyph(bmp: &[u8]) -> Option<egui::ColorImage> {
    let u16_at = |at: usize| Some(u16::from_le_bytes(bmp.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_le_bytes(bmp.get(at..at + 4)?.try_into().ok()?));
    if bmp.get(0..2)? != b"BM" || u32_at(30)? != 0 {
        return None;
    }
    let (offset, header) = (u32_at(10)? as usize, u32_at(14)? as usize);
    let (width, height) = (u32_at(18)? as i32, u32_at(22)? as i32);
    let bits = u16_at(28)? as usize;
    if width <= 0 || height == 0 || width > 256 || height.abs() > 256 || ![4, 8, 24].contains(&bits)
    {
        return None;
    }
    let (width, rows) = (width as usize, height.unsigned_abs() as usize);
    let colors = match u32_at(46)? as usize {
        0 if bits <= 8 => 1 << bits,
        n => n,
    };
    let palette: Vec<Color32> = (0..if bits <= 8 { colors } else { 0 })
        .map(|i| {
            bmp.get(14 + header + i * 4..14 + header + i * 4 + 3)
                .map(|c| Color32::from_rgb(c[2], c[1], c[0]))
        })
        .collect::<Option<_>>()?;
    let stride = (width * bits).div_ceil(32) * 4;
    let mut pixels = vec![Color32::TRANSPARENT; width * rows];
    for y in 0..rows {
        let source = if height > 0 { rows - 1 - y } else { y };
        let line = bmp.get(offset + source * stride..offset + source * stride + stride)?;
        for x in 0..width {
            pixels[y * width + x] = match bits {
                24 => Color32::from_rgb(line[x * 3 + 2], line[x * 3 + 1], line[x * 3]),
                8 => *palette.get(line[x] as usize)?,
                _ => *palette
                    .get(((line[x / 2] >> if x % 2 == 0 { 4 } else { 0 }) & 0x0f) as usize)?,
            };
        }
    }
    let transparent = pixels[(rows - 1) * width];
    for pixel in &mut pixels {
        if *pixel == transparent {
            *pixel = Color32::TRANSPARENT;
        }
    }
    Some(egui::ColorImage {
        size: [width, rows],
        pixels,
        source_size: egui::vec2(width as f32, rows as f32),
    })
}

/// Texture for an original image button (created once per name).
pub(super) fn glyph_texture(
    ctx: &egui::Context,
    name: &str,
    bmp: &'static [u8],
) -> Option<egui::TextureHandle> {
    let id = egui::Id::new(("ndr-glyph", name));
    if let Some(texture) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return Some(texture);
    }
    let texture = ctx.load_texture(name, decode_glyph(bmp)?, egui::TextureOptions::NEAREST);
    ctx.data_mut(|d| d.insert_temp(id, texture.clone()));
    Some(texture)
}

pub(super) fn delphi_filter(text: &str) -> Vec<(String, String)> {
    let parts: Vec<&str> = text.split('|').collect();
    parts
        .chunks_exact(2)
        .map(|pair| (pair[0].to_owned(), pair[1].to_owned()))
        .collect()
}

/// Original OD_PROGRAMFILTER (Filter of the program picker open dialog FUN_00417258, FUN_0041fca4, FUN_004506c8).
pub(super) fn program_filter(language: &compat::Language) -> Vec<(String, String)> {
    delphi_filter(&language.text(
        "RES.OD_PROGRAMFILTER",
        "Program Files(*.exe)|*.exe|All Files(*.*)|*.*",
    ))
}

/// Converts NXLabel markup into an egui text layout.
pub(super) fn markup_job(
    text: &str,
    size: f32,
    color: Color32,
    back: Color32,
    wrap: f32,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap;
    for span in ndr::markup::render(text) {
        let ink = span
            .color
            .map_or(color, |(r, g, b)| Color32::from_rgb(r, g, b));
        let ink = if ndr::styles::luminance([back.r(), back.g(), back.b(), 255]) > 0.5 {
            super::skin_pane::classic_text_color(ink, back, 5.5)
        } else {
            super::skin_pane::readable_color(ink, back, 4.5)
        };
        let mut format = egui::TextFormat {
            font_id: FontId::proportional(size),
            color: ink,
            ..Default::default()
        };
        if span.bold {
            // Bold is a font style, not a hardcoded white foreground.
            // The caller's current theme text color must remain visible.
            format.font_id =
                FontId::new(size, egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into()));
        }
        format.italics = span.italic;
        if span.underline {
            format.underline = egui::Stroke::new(1.0_f32, format.color);
        }
        job.append(&span.text, 0.0, format);
    }
    job
}

/// Scroll the message independently of the editable controls and buttons.
fn compact_input_message(
    ui: &mut egui::Ui,
    message: &str,
    color: Color32,
    width: f32,
    height: f32,
) {
    egui::ScrollArea::vertical()
        .id_salt("compact-input-message")
        .max_width(width)
        .max_height((height - 145.0).clamp(36.0, 180.0))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let mut job = markup_job(
                message,
                13.0,
                color,
                ui.visuals().window_fill(),
                ui.available_width(),
            );
            job.wrap.break_anywhere = true;
            ui.label(job);
        });
}

pub(super) fn compact_input_buttons(
    ui: &mut egui::Ui,
    ok: &str,
    cancel: &str,
    width: f32,
) -> (bool, bool) {
    let button_width = ((width - ui.spacing().item_spacing.x) / 2.0).max(40.0);
    let font = egui::TextStyle::Button.resolve(ui.style());
    let pad = ui.spacing().button_padding;
    let height = [ok, cancel]
        .into_iter()
        .map(|s| {
            ui.fonts_mut(|f| {
                f.layout(
                    s.to_owned(),
                    font.clone(),
                    Color32::PLACEHOLDER,
                    (button_width - 2.0 * pad.x - 2.0).max(1.0),
                )
                .size()
                .y
            })
        })
        .fold(25.0_f32, |h, y| h.max(y + 2.0 * pad.y + 4.0));
    ui.horizontal(|ui| {
        let ok = ui
            .add_sized(
                [button_width, height],
                super::dialog_focus::Button::new(ok).wrap(),
            )
            .clicked();
        let cancel = ui
            .add_sized(
                [button_width, height],
                super::dialog_focus::Button::new(cancel).wrap(),
            )
            .clicked();
        (ok, cancel)
    })
    .inner
}

impl App {
    fn push_dialog(&mut self, title: String, kind: DialogKind, on_result: DialogCallback) {
        self.msgbox_serial += 1;
        self.original_dialogs.push(OriginalDialog {
            title,
            kind,
            serial: self.msgbox_serial,
            focused: false,
            vault_search_pane: None,
            on_result: Some(on_result),
        });
    }

    /// Puts a window from another module (split, join, etc.) into the dialog queue.
    pub(super) fn push_original_dialog(
        &mut self,
        title: String,
        kind: DialogKind,
        on_result: impl FnOnce(&mut App, DialogResult, &egui::Context) + 'static,
    ) {
        self.push_dialog(title, kind, Box::new(on_result));
    }

    /// TfGetText(title, message, initial): the input value on OK, None on cancel. If `history` is present, the history list can be selected from.
    pub(super) fn prompt(
        &mut self,
        title: &str,
        message: &str,
        initial: &str,
        history: Option<Vec<String>>,
        password: bool,
        on_result: impl FnOnce(&mut App, Option<String>, &egui::Context) + 'static,
    ) {
        self.push_dialog(
            title.into(),
            DialogKind::Prompt {
                message: message.into(),
                value: initial.into(),
                history,
                password,
                file_name: false,
            },
            Box::new(move |app, result, ctx| {
                if let DialogResult::Text(value) = result {
                    on_result(app, value, ctx)
                }
            }),
        );
    }

    /// TfGetText with flags 1 (file name): new folder (FUN_00432378), empty file (FUN_00434630). If a forbidden character is present on confirm,
    /// shows MSG_INVALID_FILENAME and keeps the window open (btnOKClick 0x428c64, StrCSpnIW "\/:*?\"<>|").
    pub(super) fn prompt_file_name(
        &mut self,
        title: &str,
        message: &str,
        initial: &str,
        on_result: impl FnOnce(&mut App, Option<String>, &egui::Context) + 'static,
    ) {
        self.push_dialog(
            title.into(),
            DialogKind::Prompt {
                message: message.into(),
                value: initial.into(),
                history: None,
                password: false,
                file_name: true,
            },
            Box::new(move |app, result, ctx| {
                if let DialogResult::Text(value) = result {
                    on_result(app, value, ctx)
                }
            }),
        );
    }

    /// TfRename: (new name, new extension) or None.
    pub(super) fn rename_dialog(
        &mut self,
        file_name: &str,
        name: &str,
        extension: &str,
        index: usize,
        count: usize,
        on_result: impl FnOnce(&mut App, Option<(String, String)>, &egui::Context) + 'static,
    ) {
        let template = self.language_pack.text(
            "RES.MSG_RENAME",
            "Type a new file name.(\\/:*?\"<>| characters cannot be used.)\n\n<b><c0000FF>%s</c></b> <c666666>(%d / %d)</c>",
        );
        let message = ndr::markup::substitute(
            &template,
            &[file_name, &index.to_string(), &count.to_string()],
        );
        let title = self.language_pack.text("RES.RENAME", "Rename");
        self.push_dialog(
            title,
            DialogKind::Rename {
                message,
                name: name.into(),
                extension: extension.into(),
            },
            Box::new(move |app, result, ctx| {
                if let DialogResult::Rename(value) = result {
                    on_result(app, value, ctx)
                }
            }),
        );
    }

    /// C# DeleteWarningWindow.BuildMessage: for one item MSG_DELWARNING1 (mode text, file name), for several MSG_DELWARNING2 (mode text, count).
    pub(super) fn delete_warning_message(
        &self,
        mode: DeleteWarningMode,
        count: usize,
        first_name: &str,
    ) -> String {
        let mode_text = match mode {
            DeleteWarningMode::Delete | DeleteWarningMode::NetworkDelete => self
                .language_pack
                .text("RES.MSG_DELWARN_DELETE", "<b>Delete</b>?\n\n"),
            DeleteWarningMode::Shred => self.language_pack.text(
                "RES.MSG_DELWARN_SHRED",
                "<b>Shred</b>?\n(Contents are wiped and <cFF0000>cannot be recovered</c>.)\n",
            ),
            DeleteWarningMode::Recycle => self.language_pack.text(
                "RES.MSG_DELWARN_RECYCLEBIN",
                "Move to the <b>Recycle Bin</b>?\n\n",
            ),
        };
        if count == 1 {
            let template = self.language_pack.text(
                "RES.MSG_DELWARNING1",
                "Do you really want to %s<b><c0000FF>%s</c></b>",
            );
            ndr::markup::substitute(&template, &[&mode_text, first_name])
        } else {
            let template = self.language_pack.text(
                "RES.MSG_DELWARNING2",
                "Do you really want to %s<b><c0000FF>%d selected files/folders</c></b>",
            );
            ndr::markup::substitute(&template, &[&mode_text, &count.to_string()])
        }
    }

    /// TfDelWarning (original FUN_0040c5c4). The Delete button uses the recycle-bin mode and is present only when showdelbtn is set. defdelbtn selects the default button.
    pub(super) fn delete_warning(
        &mut self,
        mode: DeleteWarningMode,
        count: usize,
        first_name: &str,
        on_result: impl FnOnce(&mut App, DeleteWarningChoice, &egui::Context) + 'static,
    ) {
        let message = self.delete_warning_message(mode, count, first_name);
        let show_delete = mode == DeleteWarningMode::NetworkDelete
            || (mode == DeleteWarningMode::Recycle && self.settings.flag("ShowDeleteButton", true));
        let default_button = (self
            .settings
            .values
            .get("DefaultDeleteButton")
            .and_then(|v| v.as_i64())
            .unwrap_or(2))
        .clamp(0, 2) as usize;
        let title = self
            .language_pack
            .text("formDelWarning.Form.Caption", "Delete");
        self.push_dialog(
            title,
            DialogKind::DeleteWarning {
                message,
                show_delete,
                default_button,
            },
            Box::new(move |app, result, ctx| {
                if let DialogResult::DeleteWarning(choice) = result {
                    on_result(app, choice, ctx)
                }
            }),
        );
    }

    /// TfDelConfirm (original FUN_0041ea78): Yes to All / Yes / No for a single item that has a protected attribute.
    pub(super) fn delete_confirm(
        &mut self,
        message: &str,
        attributes: &str,
        on_result: impl FnOnce(&mut App, DeleteConfirmChoice, &egui::Context) + 'static,
    ) {
        let title = self
            .language_pack
            .text("formDelConfirm.Form.Caption", "Confirm File Delete");
        self.push_dialog(
            title,
            DialogKind::DeleteConfirm {
                message: message.into(),
                attributes: attributes.into(),
            },
            Box::new(move |app, result, ctx| {
                if let DialogResult::DeleteConfirm(choice) = result {
                    on_result(app, choice, ctx)
                }
            }),
        );
    }

    /// C# ChoiceDialog.Show(title, prompt, choices, selected): the chosen index, None on cancel. If there is nothing to choose, it is not opened (C# returns null).
    pub(super) fn choice_dialog(
        &mut self,
        title: &str,
        message: &str,
        options: Vec<String>,
        selected: usize,
        on_result: impl FnOnce(&mut App, Option<usize>, &egui::Context) + 'static,
    ) {
        if options.is_empty() {
            return;
        }
        let selected = selected.min(options.len() - 1);
        self.push_dialog(
            title.into(),
            DialogKind::Choice(ChoiceForm {
                message: message.into(),
                options,
                selected,
            }),
            Box::new(move |app, result, ctx| {
                if let DialogResult::Choice(value) = result {
                    on_result(app, value, ctx)
                }
            }),
        );
    }

    /// Closes the topmost dialog with a result (shared by tests and buttons).
    pub(super) fn answer_dialog(&mut self, result: DialogResult, ctx: &egui::Context) {
        if self.original_dialogs.is_empty() {
            return;
        }
        let mut current = self.original_dialogs.pop().expect("a dialog is open");
        current.wipe_vault_search();
        let closed_settings = matches!(current.kind, DialogKind::Settings(_));
        if closed_settings {
            egui::Popup::close_all(ctx);
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
        }
        if matches!(&current.kind, DialogKind::FolderTree(_)) {
            let DialogKind::FolderTree(form) = current.kind else {
                unreachable!()
            };
            self.close_folder_tree(form);
            if let Some(callback) = current.on_result.take() {
                callback(self, result, ctx);
            }
            return;
        }
        if let Some(callback) = current.on_result.take() {
            callback(self, result, ctx);
        }
        #[cfg(feature = "allocation-audit")]
        if closed_settings {
            drop(current);
            crate::allocation_audit::sample(self.options.profile.as_deref(), "after-close");
        }
    }

    /// C# AttributeTimeWindow (single item): Apply to All / Skip / OK / Cancel.
    pub(super) fn attribute_dialog(
        &mut self,
        path: &Path,
        on_result: impl FnOnce(
            &mut App,
            AttributeAction,
            Option<ndr::tools::AttributeChanges>,
            &egui::Context,
        ) + 'static,
    ) {
        let title = self
            .language_pack
            .text("formChangeAttr.Form.Caption", "Change Attributes");
        self.push_dialog(
            title,
            DialogKind::Attributes(AttributeForm::new(path)),
            Box::new(move |app, result, ctx| {
                if let DialogResult::Attributes(action, changes) = result {
                    on_result(app, action, changes, ctx)
                }
            }),
        );
    }

    /// Attribute window buttons: OK and Apply to All check the date/time and, if invalid, show a warning box (window title, warning icon) while keeping the window open.
    pub(super) fn submit_attributes(&mut self, action: AttributeAction, ctx: &egui::Context) {
        let Some(DialogKind::Attributes(form)) = self.original_dialogs.last().map(|d| &d.kind)
        else {
            return;
        };
        let result = match action {
            AttributeAction::Skip | AttributeAction::Cancel => {
                DialogResult::Attributes(action, None)
            }
            _ => match form.changes() {
                Ok(changes) => DialogResult::Attributes(action, Some(changes)),
                Err(()) => {
                    let title = self.original_dialogs[self.original_dialogs.len() - 1]
                        .title
                        .clone();
                    let text = self.catalog(
                        "NDR.UI_PAIR_23EEDF5CA7CA6101",
                        "날짜 또는 시간이 올바르지 않습니다.",
                        "The date or time is invalid.",
                    );
                    return self.system_box(
                        &title,
                        &text,
                        ndr::msgbox::MB_OK | ndr::msgbox::MB_ICONEXCLAMATION,
                        |_, _, _| {},
                    );
                }
            },
        };
        self.answer_dialog(result, ctx);
    }

    /// Changes the input of the currently open attribute window (for tests).
    #[cfg(test)]
    pub(super) fn edit_dialog_kind(&mut self, edit: impl FnOnce(&mut DialogKind)) {
        if let Some(dialog) = self.original_dialogs.last_mut() {
            edit(&mut dialog.kind);
        }
    }

    /// Changes the input of the currently open attribute window (for tests).
    #[cfg(test)]
    pub(super) fn edit_attribute_form(&mut self, edit: impl FnOnce(&mut AttributeForm)) {
        if let Some(DialogKind::Attributes(form)) =
            self.original_dialogs.last_mut().map(|d| &mut d.kind)
        {
            edit(form);
        }
    }

    /// Changes the value of the name field of the currently open dialog (for tests).
    #[cfg(test)]
    pub(super) fn set_dialog_text(&mut self, first: &str, second: &str) {
        if let Some(dialog) = self.original_dialogs.last_mut() {
            match &mut dialog.kind {
                DialogKind::Prompt { value, .. } => *value = first.into(),
                DialogKind::Rename {
                    name, extension, ..
                } => {
                    *name = first.into();
                    *extension = second.into();
                }
                _ => {}
            }
        }
    }

    /// TfRename OK: the name must be non-empty and contain no forbidden characters. Otherwise shows MessageBoxW(MSG_INVALID_FILENAME, NULL caption, MB_OK) and keeps the window open.
    pub(super) fn submit_rename(&mut self, ctx: &egui::Context) {
        let Some(DialogKind::Rename {
            name, extension, ..
        }) = self.original_dialogs.last().map(|d| &d.kind)
        else {
            return;
        };
        let (name, extension) = (name.clone(), extension.clone());
        let acceptable = !name.is_empty()
            && !name.contains(|c| INVALID_NAME_CHARACTERS.contains(c))
            && !extension.contains(|c| INVALID_NAME_CHARACTERS.contains(c));
        if acceptable {
            self.answer_dialog(DialogResult::Rename(Some((name, extension))), ctx);
        } else {
            let text = self.language_pack.text("RES.MSG_INVALID_FILENAME", "A file name can't contain any of the following characters:\n  \\ / : * ? \" < > | ");
            self.system_box("", &text, ndr::msgbox::MB_OK, |_, _, _| {});
        }
    }

    pub(super) fn original_dialog_ui(&mut self, ctx: &egui::Context) {
        if self.poll_list_export(ctx) {
            return;
        }
        // If a message box is on top (e.g. a name error), this window is only drawn behind it and does not receive keys, buttons, or focus (like a Windows modal box).
        let covered = !self.msgboxes.is_empty();
        if self.original_dialogs.is_empty() {
            return;
        }
        let editing_shortcut = matches!(
            self.original_dialogs[self.original_dialogs.len() - 1].kind,
            DialogKind::EditShortcut(_)
        );
        if editing_shortcut && !covered {
            self.capture_shortcut_keys(ctx);
        }
        let shortcut_lines = if editing_shortcut {
            self.shortcut_lines()
        } else {
            vec![]
        };
        // Temporarily pop the topmost dialog so self can be borrowed while drawing.
        let mut taken = self.original_dialogs.pop().expect("a dialog is open");
        let dialog = &mut taken;
        let serial = dialog.serial;
        let first_frame = !dialog.focused && !covered;
        if !covered {
            dialog.focused = true;
        }
        let title = dialog.title.clone();
        let text_color = if self.dark {
            Color32::from_rgb(0xB9, 0xC8, 0xD9)
        } else {
            Color32::from_rgb(40, 48, 60)
        };
        let ko = self.language == "ko";
        // Original TfGetText buttons (formGetText.Caption.btnOk, btnCancel).
        let get_text_buttons = (
            self.language_pack
                .text("formGetText.Caption.btnOk", if ko { "확인" } else { "OK" }),
            self.language_pack.text(
                "formGetText.Caption.btnCancel",
                if ko { "취소" } else { "Cancel" },
            ),
        );
        enum Outcome {
            None,
            Ok,
            Cancel,
            Choice(usize),
        }
        let mut outcome = Outcome::None;
        let mut search_action = None;
        let mut comparison_action = None;
        let mut favorites_action = None;
        let mut folder_tree_action = None;
        let mut folder_tree_changed = Vec::new();
        let tree_colors = matches!(dialog.kind, DialogKind::FolderTree(_))
            .then(|| super::folder_tree_dialog::TreeColors::read(&self.settings));
        // Paint the main F10 window before optional shell/toolbar artwork
        // is resolved. Built-in glyphs are available on the first frame.
        let defer_tree_art =
            first_frame && matches!(&dialog.kind,DialogKind::FolderTree(form) if form.main_window);
        if defer_tree_art {
            ctx.request_repaint();
        }
        if let DialogKind::FolderTree(form) = &mut dialog.kind {
            if !defer_tree_art && form.drive_icons.len() != form.drives.len() {
                let roots: Vec<PathBuf> = form.drives.iter().map(|(r, _)| r.clone()).collect();
                form.drive_icons = roots.iter().map(|r| self.drive_icon(ctx, r)).collect();
                form.folder_icon = self.path_icon(ctx, Path::new("folder"), true);
            }
        }
        let tree_icons: Vec<Option<egui::TextureHandle>> =
            if tree_colors.is_some() && !defer_tree_art {
                [
                    "tb_desktop.png",
                    "tb_documents.png",
                    "tb_pictures.png",
                    "tb_music.png",
                    "tb_videos.png",
                ]
                .iter()
                .map(|name| self.toolbar_icon(ctx, name))
                .collect()
            } else {
                vec![]
            };
        let mut destination_action = None;
        let mut disk_action = None;
        let mut remote_action = None;
        let mut transfer_action = None;
        let mut permission_result = None;
        let mut sites_action = None;
        let mut editor_action = None;
        let mut settings_action = None;
        let mut function_key_edit = None;
        let mut ftp_quick = None;

        let mut conflict_choice = None;
        let remote_labels = if matches!(dialog.kind, DialogKind::Remote(_)) {
            let mut labels = self.remote_labels();
            labels.transfer_icons = [
                self.toolbar_icon(ctx, "vertbarbtns.png"),
                self.toolbar_icon(ctx, "vertbarbtns_over.png"),
            ];
            Some(labels)
        } else {
            None
        };
        let shift = ctx.input(|i| i.modifiers.shift);
        let screen = ctx.content_rect();
        // If a modal progress window (e.g. a custom cleanup search) is on top, this window is only drawn and does not receive keys or buttons.
        let waiting = covered
            || self.job.as_ref().is_some_and(|j| j.modal.is_some())
            || matches!(&dialog.kind, DialogKind::ListExport(form) if form.saving.is_some());
        // TfRename: forbidden characters typed in are not accepted (paste is checked at OK).
        if matches!(dialog.kind, DialogKind::Rename { .. }) {
            ctx.input_mut(|input| {
                for event in &mut input.events {
                    if let egui::Event::Text(text) = event {
                        text.retain(|c| !INVALID_NAME_CHARACTERS.contains(c));
                    }
                }
            });
        }
        let warning_icon = if matches!(
            dialog.kind,
            DialogKind::DeleteWarning { .. } | DialogKind::DeleteConfirm { .. }
        ) {
            self.msgbox_icon(ctx, 0x7f02)
        } else {
            None
        };
        let nested_popup = egui::Popup::is_any_open(ctx);
        let (enter, escape) = if waiting {
            (false, false)
        } else {
            ctx.input(|i| {
                (
                    i.key_pressed(egui::Key::Enter),
                    i.key_pressed(egui::Key::Escape),
                )
            })
        };
        // Windows dialog manager: Tab into an edit box selects its whole text, so typing replaces it (TfRename: Tab, "md" turns the extension
        // "txt" into "md"). egui moves the focus a frame later, so remember the focus at the Tab and select all once it has moved to a text box.
        // Previously the caret went to the end and the typing was appended ("txtmd").
        {
            let tab_id = egui::Id::new("ndr-dialog-tab-focus");
            let focused = ctx.memory(|m| m.focused());
            let pass = ctx.cumulative_pass_nr();
            // (focus at the Tab, pass of the Tab); dropped after a few passes when the focus did not move.
            let pending = ctx.data(|d| d.get_temp::<(Option<egui::Id>, u64)>(tab_id));
            if let Some((before, at)) = pending {
                if before != focused {
                    if let Some(id) = focused {
                        if let Some(mut state) = egui::TextEdit::load_state(ctx, id) {
                            state
                                .cursor
                                .set_char_range(Some(egui::text::CCursorRange::two(
                                    egui::text::CCursor::new(0),
                                    egui::text::CCursor::new(usize::MAX / 2),
                                )));
                            state.store(ctx, id);
                        }
                    }
                    ctx.data_mut(|d| d.remove::<(Option<egui::Id>, u64)>(tab_id));
                } else if pass > at + 3 {
                    ctx.data_mut(|d| d.remove::<(Option<egui::Id>, u64)>(tab_id));
                }
            }
            if !waiting && ctx.input(|i| i.key_pressed(egui::Key::Tab)) {
                ctx.data_mut(|d| d.insert_temp(tab_id, (focused, pass)));
            }
        }
        set_dialog_char(ctx, !waiting && !nested_popup);
        // Preferences are singleton dialogs. Reuse their egui identity so
        // each open does not retain a new set of scroll, edit and area state.
        let settings_dialog = matches!(dialog.kind, DialogKind::Settings(_));
        let modal_id = if settings_dialog {
            egui::Id::new("ndr-settings-modal")
        } else {
            egui::Id::new(("ndr-original-dialog", serial))
        };
        if settings_dialog && first_frame {
            ctx.data_mut(|d| d.remove::<egui::Vec2>(modal_id.with("ndr-drag-offset")));
        }
        super::keep_opaque(ctx, modal_id);
        let full_tree_dialog = matches!(&dialog.kind,DialogKind::FolderTree(form) if form.main_window||self.settings.flag("TreeWindowMatchesMainSize",true)||self.settings.flag("TreeWindowMaximized",false));
        let modal = if full_tree_dialog {
            egui::Modal::new(modal_id)
                .area(egui::Modal::default_area(modal_id).fade_in(false))
                .frame(
                    egui::Frame::popup(&ctx.style())
                        .inner_margin(4.0)
                        .outer_margin(0.0),
                )
        } else if settings_dialog {
            let offset = ctx
                .data(|d| d.get_temp::<egui::Vec2>(modal_id.with("ndr-drag-offset")))
                .unwrap_or_default();
            egui::Modal::new(modal_id).area(
                egui::Modal::default_area(modal_id)
                    .anchor(egui::Align2::CENTER_CENTER, offset)
                    .fade_in(false),
            )
        } else {
            super::movable_modal(ctx, modal_id)
        };
        let auto_default = matches!(
            dialog.kind,
            DialogKind::ArchiveCreate(_)
                | DialogKind::FileConflict(_)
                | DialogKind::Choice(_)
                | DialogKind::Split(_)
                | DialogKind::Join(_)
                | DialogKind::Attributes(_)
                | DialogKind::DeleteConfirm { .. }
                | DialogKind::DeleteWarning { .. }
                | DialogKind::ListExport(_)
                | DialogKind::Credentials { .. }
                | DialogKind::Prompt { .. }
                | DialogKind::Rename { .. }
                | DialogKind::RemotePermissions(_)
                | DialogKind::FunctionKeyEdit(_)
                | DialogKind::Checksum(_)
        );
        modal.show(ctx, |ui| {
            let owns_enter =
                super::dialog_focus::begin(ui, modal_id, !waiting, first_frame, auto_default);
            // Shift+Enter in the FTP permissions dialog is an explicit
            // Apply-All shortcut. The newly focused OK must not swallow it.
            let permission_apply_all = enter && shift && !nested_popup && matches!(dialog.kind,DialogKind::RemotePermissions(_));
            if permission_apply_all {
                ctx.input_mut(|i|i.events.retain(|e|!matches!(e,egui::Event::Key{key:egui::Key::Enter,pressed:true,modifiers,..} if modifiers.shift)));
            }
            let enter = enter && !owns_enter;
            let title_row = super::modal_title_start(ui, &title);
            match &mut dialog.kind {
                DialogKind::Prompt {
                    message,
                    value,
                    history,
                    password,
                    ..
                } => {
                    if screen.width() < 500.0 || screen.height() < 230.0 {
                        let width = (screen.width() - 40.0).clamp(120.0, 444.0);
                        ui.set_width(width);
                        ui.set_max_width(width);
                        compact_input_message(ui, message, text_color, width, screen.height());
                        let response = ui
                            .horizontal(|ui| {
                                let edit_width = if history.is_some() {
                                    (width - 32.0).max(60.0)
                                } else {
                                    width
                                };
                                let response = ui.add_sized(
                                    [edit_width, 23.0],
                                    super::form_widgets::text_edit(value)
                                        .password(*password)
                                        .desired_width(edit_width),
                                );
                                if let Some(items) = history.as_ref() {
                                    ui.menu_button("▼", |ui| {
                                        egui::ScrollArea::vertical()
                                            .max_height((screen.height() - 60.0).max(48.0))
                                            .show(ui, |ui| {
                                                for item in items {
                                                    if ui
                                                        .add(
                                                            super::dialog_focus::Button::new(item)
                                                                .wrap(),
                                                        )
                                                        .clicked()
                                                    {
                                                        *value = item.clone();
                                                        ui.close();
                                                    }
                                                }
                                            });
                                    });
                                }
                                response
                            })
                            .inner;
                        if first_frame {
                            response.request_focus();
                            select_all(ui, response.id, value.chars().count());
                        }
                        ui.separator();
                        let (ok, cancel) = compact_input_buttons(
                            ui,
                            &get_text_buttons.0,
                            &get_text_buttons.1,
                            width,
                        );
                        if ok || enter {
                            outcome = Outcome::Ok;
                        }
                        if cancel {
                            outcome = Outcome::Cancel;
                        }
                    } else {
                        // Original TfGetText (ClientWidth 444 × ClientHeight 127): lMessage (18,8 411×53, bottom aligned), cbText (16,67 413×21),
                        // btnOK (265,95 79×25, default), btnCancel (351,95 79×25, cancel).
                        let (area, _) =
                            ui.allocate_exact_size(egui::vec2(444.0, 127.0), egui::Sense::hover());
                        let at = |x: f32, y: f32, w: f32, h: f32| {
                            egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h))
                        };
                        bottom_label(
                            ui,
                            at(18.0, 8.0, 411.0, 53.0),
                            markup_job(
                                message,
                                13.0,
                                text_color,
                                ui.visuals().window_fill(),
                                411.0,
                            ),
                        );
                        // cbText is a drop-down combo whenever the caller passes a history list, even an empty one (the command line box shows its ▼ with no
                        // history; the filter box has none). Previously the ▼ appeared only with history entries.
                        let has_history = history.is_some();
                        let edit = super::form_widgets::text_edit(value).password(*password);
                        let response = ui.put(
                            at(16.0, 67.0, if has_history { 389.0 } else { 413.0 }, 21.0),
                            edit,
                        );
                        if let Some(items) = history.as_ref() {
                            ui.scope_builder(
                                egui::UiBuilder::new().max_rect(at(407.0, 67.0, 22.0, 21.0)),
                                |ui| {
                                    ui.menu_button("▼", |ui| {
                                        for item in items {
                                            if ui.dialog_button(item).clicked() {
                                                *value = item.clone();
                                                ui.close();
                                            }
                                        }
                                    });
                                },
                            );
                        }
                        if first_frame {
                            response.request_focus();
                            select_all(ui, response.id, value.chars().count());
                        }
                        if ui
                            .put(
                                at(265.0, 95.0, 79.0, 25.0),
                                super::dialog_focus::Button::new(get_text_buttons.0.as_str()),
                            )
                            .clicked()
                        {
                            outcome = Outcome::Ok;
                        }
                        if ui
                            .put(
                                at(351.0, 95.0, 79.0, 25.0),
                                super::dialog_focus::Button::new(get_text_buttons.1.as_str()),
                            )
                            .clicked()
                        {
                            outcome = Outcome::Cancel;
                        }
                        if enter && matches!(outcome, Outcome::None) {
                            outcome = Outcome::Ok;
                        }
                    }
                }
                DialogKind::Rename {
                    message,
                    name,
                    extension,
                } => {
                    if screen.width() < 500.0 || screen.height() < 235.0 {
                        let width = (screen.width() - 40.0).clamp(120.0, 444.0);
                        ui.set_width(width);
                        ui.set_max_width(width);
                        compact_input_message(ui, message, text_color, width, screen.height());
                        let ext_width = (width * 0.25).clamp(50.0, 90.0);
                        let name_width =
                            (width - ext_width - 2.0 * ui.spacing().item_spacing.x - 10.0)
                                .max(50.0);
                        let response = ui
                            .horizontal(|ui| {
                                let response = ui.add_sized(
                                    [name_width, 23.0],
                                    super::form_widgets::text_edit(name)
                                        .char_limit(260)
                                        .desired_width(name_width),
                                );
                                ui.label(".");
                                ui.add_sized(
                                    [ext_width, 23.0],
                                    super::form_widgets::text_edit(extension)
                                        .desired_width(ext_width),
                                );
                                response
                            })
                            .inner;
                        if first_frame {
                            response.request_focus();
                            select_all(ui, response.id, name.chars().count());
                        }
                        let ok_label = self.language_pack.text("formRename.Caption.btnOK", "OK");
                        let cancel_label = self
                            .language_pack
                            .text("formRename.Caption.btnCancel", "Cancel");
                        ui.separator();
                        let (ok, cancel) =
                            compact_input_buttons(ui, &ok_label, &cancel_label, width);
                        if ok || enter {
                            outcome = Outcome::Ok;
                        }
                        if cancel {
                            outcome = Outcome::Cancel;
                        }
                    } else {
                        // Original TfRename (444 × 132): lMessage (18,8 410×53, bottom aligned), cbName (16,67 334×21, 260 chars), Label1 "." (355,70),
                        // cbExt (362,67 69×21), btnOK (270,100 75×25), btnCancel (357,99 75×25).
                        let (area, _) =
                            ui.allocate_exact_size(egui::vec2(444.0, 132.0), egui::Sense::hover());
                        let at = |x: f32, y: f32, w: f32, h: f32| {
                            egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h))
                        };
                        bottom_label(
                            ui,
                            at(18.0, 8.0, 410.0, 53.0),
                            markup_job(
                                message,
                                13.0,
                                text_color,
                                ui.visuals().window_fill(),
                                410.0,
                            ),
                        );
                        let response = ui.put(
                            at(16.0, 67.0, 334.0, 21.0),
                            super::form_widgets::text_edit(name).char_limit(260),
                        );
                        super::original_dialogs::put_left(
                            ui,
                            at(355.0, 70.0, 6.0, 13.0),
                            egui::Label::new("."),
                        );
                        ui.put(
                            at(362.0, 67.0, 69.0, 21.0),
                            super::form_widgets::text_edit(extension),
                        );
                        if first_frame {
                            response.request_focus();
                            select_all(ui, response.id, name.chars().count());
                        }
                        let ok_label = self.language_pack.text("formRename.Caption.btnOK", "OK");
                        let cancel_label = self
                            .language_pack
                            .text("formRename.Caption.btnCancel", "Cancel");
                        if ui
                            .put(
                                at(270.0, 100.0, 75.0, 25.0),
                                super::dialog_focus::Button::new(ok_label),
                            )
                            .clicked()
                        {
                            outcome = Outcome::Ok;
                        }
                        if ui
                            .put(
                                at(357.0, 99.0, 75.0, 25.0),
                                super::dialog_focus::Button::new(cancel_label),
                            )
                            .clicked()
                        {
                            outcome = Outcome::Cancel;
                        }
                        if enter && matches!(outcome, Outcome::None) {
                            outcome = Outcome::Ok;
                        }
                    }
                }
                DialogKind::DeleteWarning {
                    message,
                    show_delete,
                    default_button,
                } => {
                    // Original TfDelWarning (443 × 119): Image1 (13,16), lMsg (64,16 364×62), btnDelete (64,86 75×25, hidden initially),
                    // btnYes (272,86), btnNo (353,86). If the text is longer than lMsg, the window grows by that much (a long overflowing list scrolls).
                    // Original TntFormShow (0x41f018): window width = lMsg text width (CaptionWidth) + lMsg.Left (64) + 20, clamped to screen − 50 if wider than the screen,
                    // and to 350 if narrower than 350 (outer width including the border). lMsg anchors left/top/right; Yes/No anchor top/right. Height is unchanged (NDR
                    // grows when there are many lines and scrolls on overflow). Changed: previously the width was fixed at 443, so a long name wrapped.
                    let natural = ui
                        .painter()
                        .layout_job(markup_job(
                            message,
                            13.0,
                            text_color,
                            ui.visuals().window_fill(),
                            f32::INFINITY,
                        ))
                        .size()
                        .x;
                    // Subtracting the bsDialog border (2 × SM_CXDLGFRAME 3) from the outer width gives the inner width. (+0x50 is the Left seen via SetBounds 0x662c80.)
                    let width = ((natural + 64.0 + 20.0)
                        .min(screen.width() - 50.0)
                        .max(350.0)
                        - 6.0)
                        .min((screen.width() - 40.0).max(120.0));
                    let raw = |key: &str, fallback: &str| {
                        self.language_pack
                            .raw(&format!("formDelWarning.{key}"))
                            .unwrap_or_else(|| fallback.to_owned())
                    };
                    let labels = [
                        raw("Caption.btnDelete", "&Delete"),
                        raw("Caption.btnYes", "&Yes"),
                        raw("Caption.btnNo", "&No"),
                    ];
                    let compact = width < 344.0
                        || screen.height() < 360.0
                        || labels[if *show_delete { 0 } else { 1 }..]
                            .iter()
                            .any(|label| {
                                caption_width(ui, &ndr::msgbox::display_caption(label).0)
                                    + 2.0 * ui.spacing().button_padding.x
                                    + 4.0
                                    > 75.0
                            });
                    let count = if *show_delete { 3.0 } else { 2.0 };
                    let bw = if compact {
                        (width - 12.0 - 6.0 * (count - 1.0)) / count
                    } else {
                        75.0
                    };
                    let bh = if compact {
                        compact_button_height(ui, &labels[if *show_delete { 0 } else { 1 }..], bw)
                    } else {
                        25.0
                    };
                    let left = if compact { 42.0 } else { 64.0 };
                    let message_width = width - left - 15.0;
                    let mut job = markup_job(
                        message,
                        13.0,
                        text_color,
                        ui.visuals().window_fill(),
                        (message_width - 10.0).max(1.0),
                    );
                    job.wrap.break_anywhere = true;
                    let galley = ui.painter().layout_job(job.clone());
                    let body_height = galley
                        .size()
                        .y
                        .max(if compact { 36.0 } else { 62.0 })
                        .min(560.0_f32.min((screen.height() - 92.0 - bh).max(36.0)));
                    let button_y = body_height + 24.0;
                    let (area, _) = ui.allocate_exact_size(
                        egui::vec2(width, button_y + bh + 8.0),
                        egui::Sense::hover(),
                    );
                    let at = |x: f32, y: f32, w: f32, h: f32| {
                        egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h))
                    };
                    if let Some(icon) = warning_icon.clone() {
                        ui.painter().image(
                            icon.id(),
                            if compact {
                                at(5.0, 16.0, 28.0, 28.0)
                            } else {
                                at(13.0, 16.0, 32.0, 32.0)
                            },
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                    let message_rect = at(left, 16.0, message_width, body_height);
                    ui.scope_builder(egui::UiBuilder::new().max_rect(message_rect), |ui| {
                        ui.set_clip_rect(ui.clip_rect().intersect(message_rect));
                        egui::ScrollArea::vertical()
                            .min_scrolled_height(0.0)
                            .max_width(message_width)
                            .max_height(body_height)
                            .show(ui, |ui| {
                                ui.label(job);
                            });
                    });
                    // Navigate the *actual* button focus, not egui's spatial
                    // search: the large gap before Delete can lose focus.
                    // No parallel focus index, event queue or extra frame.
                    let focus_slot = if *show_delete {
                        *default_button
                    } else if *default_button == 2 {
                        2
                    } else {
                        1
                    };
                    let button_at = |slot: usize| {
                        at(
                            if compact {
                                6.0 + (slot - usize::from(!*show_delete)) as f32 * (bw + 6.0)
                            } else {
                                [64.0, width - 171.0, width - 90.0][slot]
                            },
                            button_y,
                            bw,
                            bh,
                        )
                    };
                    let delete_id = if *show_delete {
                        let (delete, pressed) =
                            vcl_wrapped_button(ui, button_at(0), true, &labels[0]);
                        if first_frame && focus_slot == 0 {
                            delete.request_focus();
                        }
                        if pressed {
                            outcome = Outcome::Choice(0);
                        }
                        Some(delete.id)
                    } else {
                        None
                    };
                    let (yes, yes_pressed) = vcl_wrapped_button(ui, button_at(1), true, &labels[1]);
                    let (no, no_pressed) = vcl_wrapped_button(ui, button_at(2), true, &labels[2]);
                    if first_frame && focus_slot == 1 {
                        yes.request_focus();
                    }
                    if first_frame && focus_slot == 2 {
                        no.request_focus();
                    }
                    if !waiting {
                        let direction = ctx.input(|input| {
                            if input.key_pressed(egui::Key::ArrowLeft) {
                                -1
                            } else if input.key_pressed(egui::Key::ArrowRight) {
                                1
                            } else {
                                0
                            }
                        });
                        if direction != 0 {
                            let ids = [delete_id.unwrap_or(yes.id), yes.id, no.id];
                            let first = usize::from(delete_id.is_none());
                            ui.memory_mut(|memory| {
                                // egui already queued spatial navigation at
                                // begin_pass; cancel it or end_pass will
                                // override the explicitly selected button.
                                memory.move_focus(egui::FocusDirection::None);
                                let index = (first..ids.len())
                                    .find(|&index| memory.focused() == Some(ids[index]))
                                    .unwrap_or(focus_slot.clamp(first, 2));
                                let next = (index as isize + direction as isize)
                                    .clamp(first as isize, 2)
                                    as usize;
                                memory.request_focus(ids[next]);
                            });
                        }
                    }
                    if yes_pressed && matches!(outcome, Outcome::None) {
                        outcome = Outcome::Choice(1);
                    }
                    if no_pressed && matches!(outcome, Outcome::None) {
                        outcome = Outcome::Choice(2);
                    }
                }
                DialogKind::Split(form) => {
                    if let Some(choice) =
                        super::split_dialogs::split_ui(ui, form, &self.language_pack, enter)
                    {
                        outcome = Outcome::Choice(choice);
                    }
                }
                DialogKind::Search(form) => {
                    search_action =
                        super::search_dialog::search_ui(ui, form, &self.language_pack, ko, enter);
                }
                DialogKind::Choice(form) => {
                    // ChoiceDialog: 440 wide, message (14), selection box, OK/Cancel at the bottom right. Enter is OK.
                    ui.set_width(404.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(form.message.as_str())
                                .size(14.0)
                                .color(text_color),
                        )
                        .wrap(),
                    );
                    ui.add_space(12.0);
                    let current = form.options.get(form.selected).cloned().unwrap_or_default();
                    egui::ComboBox::from_id_salt(("ndr-choice", serial))
                        .width(404.0)
                        .selected_text(current)
                        .show_opaque(ui, |ui| {
                            for (index, option) in form.options.iter().enumerate() {
                                ui.combo_value(&mut form.selected, index, option.as_str());
                            }
                        });
                    ui.add_space(24.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                        if ui
                            .add_sized(
                                [82.0, 28.0],
                                super::dialog_focus::Button::new(
                                    self.language_pack.text("RES.CANCEL", "Cancel"),
                                ),
                            )
                            .clicked()
                        {
                            outcome = Outcome::Cancel;
                        }
                        if ui
                            .add_sized(
                                [82.0, 28.0],
                                super::dialog_focus::Button::new(
                                    self.language_pack.text("RES.OK", "OK"),
                                )
                                .preferred(),
                            )
                            .clicked()
                        {
                            outcome = Outcome::Ok;
                        }
                    });
                    if enter && matches!(outcome, Outcome::None) {
                        outcome = Outcome::Ok;
                    }
                }
                DialogKind::ArchiveCreate(form) => {
                    if let Some(choice) = super::archive_dialog::archive_create_ui(
                        ui,
                        form,
                        &self.language_pack,
                        enter,
                    ) {
                        outcome = Outcome::Choice(choice);
                    }
                }
                DialogKind::Destination(form) => {
                    let icon = self.path_icon(ctx, Path::new("A"), true);
                    let drive_icons: Vec<Option<egui::TextureHandle>> = form
                        .drives
                        .iter()
                        .map(|d| self.drive_icon(ctx, Path::new(&d.root)))
                        .collect();
                    destination_action = super::destination_dialog::destination_ui_original(
                        ui,
                        form,
                        enter,
                        icon.as_ref(),
                        &drive_icons,
                        screen.height(),
                    );
                }
                DialogKind::DiskCopy(form) => {
                    disk_action = super::disk_copy_dialog::disk_copy_ui(ui, form);
                }
                DialogKind::Remote(form) => {
                    if let Some(labels) = &remote_labels {
                        remote_action =
                            super::remote_window::remote_ui(ui, form, labels, &self.settings);
                    }
                }
                DialogKind::RemoteTransfer(form) => {
                    transfer_action = super::remote_window::transfer_ui(ui, form);
                }
                DialogKind::RemotePermissions(form) => {
                    if let Some(choice) = super::remote_window::permission_ui(
                        ui,
                        form,
                        &self.language_pack,
                        enter && !shift,
                        permission_apply_all,
                        escape,
                    ) {
                        permission_result = Some(choice.map(|action| (action, form.mode())));
                    }
                }
                DialogKind::RemoteSites(form) => {
                    sites_action =
                        super::remote_sites::sites_ui(ui, form, &self.language_pack, enter);
                }
                DialogKind::SiteEditor(form) => {
                    editor_action =
                        super::remote_sites::site_editor_ui(ui, form, &self.language_pack, enter);
                }
                DialogKind::FtpQuickConnect(form) => {
                    ftp_quick = super::ftp_pane::ftp_quick_ui(
                        ui,
                        form,
                        &self.language_pack,
                        first_frame,
                        enter,
                    );
                }
                DialogKind::Settings(form) => {
                    // Original lvFunctionKey OnKeyDown: Delete = delete (not received during a message box or modal operation).
                    let delete = !waiting && ui.input(|i| i.key_pressed(egui::Key::Delete));
                    settings_action = ui
                        .add_enabled_ui(!waiting, |ui| {
                            super::settings_window::settings_ui(ui, form, enter, delete)
                        })
                        .inner;
                    #[cfg(feature = "allocation-audit")]
                    crate::allocation_audit::settings_paint(self.options.profile.as_deref(), ui);
                }
                DialogKind::FunctionKeyEdit(form) => {
                    function_key_edit = super::function_key_editor::function_key_edit_ui(
                        ui,
                        form,
                        &self.language_pack,
                        enter,
                    );
                }

                DialogKind::FileConflict(form) => {
                    conflict_choice = super::file_operation::conflict_ui(
                        ui,
                        form,
                        &self.language_pack,
                        ko,
                        enter,
                    )
                    .map(|c| (c, form.apply_all));
                }

                DialogKind::Credentials { user, password } => {
                    if let Some(ok) = super::tools_dialog::credentials_ui(
                        ui,
                        user,
                        password,
                        &self.language_pack,
                        enter,
                        first_frame,
                    ) {
                        outcome = if ok { Outcome::Ok } else { Outcome::Cancel };
                    }
                }
                DialogKind::Checksum(form) => {
                    if let Some(slot) =
                        super::tools_dialog::checksum_ui(ui, form, &self.language_pack, screen)
                    {
                        outcome = if slot == 4 {
                            Outcome::Cancel
                        } else {
                            Outcome::Choice(slot)
                        };
                    }
                }
                DialogKind::Favorites(form) => {
                    favorites_action =
                        super::favorites_dialog::favorites_ui(ui, form, &self.language_pack);
                }
                DialogKind::FolderTree(form) => {
                    // FUN_00423e00: if tmainwndsize, use the file list window size; otherwise if tmaximized, maximize; otherwise twidth×theight (outer size).
                    let full = if full_tree_dialog {
                        // Match the main client area instead of a fixed
                        // 800x600 dialog; reserve the actual title and frame.
                        egui::vec2(
                            (screen.width() - 10.0).max(180.0),
                            (screen.height()
                                - title_row.height()
                                - ui.spacing().item_spacing.y
                                - 22.0)
                                .max(180.0),
                        )
                    } else if screen.width() < 697.0 || screen.height() < 464.0 {
                        egui::vec2(
                            (screen.width() - 40.0).max(180.0),
                            (screen.height() - 54.0).max(180.0),
                        )
                    } else {
                        egui::vec2(screen.width() - 24.0, screen.height() - 64.0)
                    };
                    let size = if full_tree_dialog || full.x < 657.0 || full.y < 400.0 {
                        full
                    } else {
                        let number = |key: &str, default: f64| {
                            self.settings
                                .values
                                .get(key)
                                .and_then(|v| v.as_f64())
                                .unwrap_or(default) as f32
                        };
                        egui::vec2(
                            (number("TreeWindowWidth", 800.0) - 16.0).clamp(400.0, full.x),
                            (number("TreeWindowHeight", 600.0) - 39.0 - 24.0).clamp(300.0, full.y),
                        )
                    };
                    let colors = tree_colors.unwrap_or_else(|| {
                        super::folder_tree_dialog::TreeColors::read(&self.settings)
                    });
                    folder_tree_action = super::folder_tree_dialog::folder_tree_ui(
                        ui,
                        form,
                        &self.language_pack,
                        &colors,
                        size,
                        !waiting,
                        &tree_icons,
                    );
                    folder_tree_changed = std::mem::take(&mut form.changed_branches);
                }
                DialogKind::Comparison(form) => {
                    // FolderComparisonWindow: 1120×700 (shrunk on a small screen).
                    let size = egui::vec2(
                        (screen.width() - 64.0).clamp(480.0, 1096.0),
                        (screen.height() - 300.0).clamp(140.0, 500.0),
                    );
                    comparison_action = super::compare_dialog::comparison_ui(
                        ui,
                        form,
                        &self.language_pack,
                        ko,
                        enter,
                        size,
                    );
                }
                DialogKind::AdvancedRename(form) => {
                    if let Some(choice) =
                        super::rename_dialog::rename_ui(ui, form, &self.language_pack, ko)
                    {
                        outcome = Outcome::Choice(choice);
                    }
                    if enter && matches!(outcome, Outcome::None) {
                        outcome = Outcome::Choice(0);
                    }
                }
                DialogKind::EditShortcut(form) => {
                    if let Some(choice) = super::shortcut_window::edit_shortcut_ui(
                        ui,
                        form,
                        &self.language_pack,
                        &shortcut_lines,
                    ) {
                        outcome = Outcome::Choice(choice);
                    }
                }
                DialogKind::ListExport(form) => {
                    if let Some(choice) =
                        super::list_export_dialog::list_export_ui(ui, form, &self.language_pack)
                    {
                        outcome = Outcome::Choice(choice);
                    }
                }
                DialogKind::Join(form) => {
                    if let Some(choice) = super::split_dialogs::join_ui(
                        ui,
                        form,
                        &self.language_pack,
                        first_frame,
                        enter,
                    ) {
                        outcome = Outcome::Choice(choice);
                    }
                }
                DialogKind::Attributes(form) => {
                    // Original TfChangeAttr (ClientWidth 437 × ClientHeight 288): lFileName (16,16), gbAttributes (16,44 177×161: chkArchive (red),
                    // chkReadOnly, chkHidden, chkSystem at left 24, top 34/59/85/111), gbTime (212,44 209×161: chkChangeTime (16,26), lDate (16,57)
                    // dtpDate (16,76 145×21), lTime (16,103) dtpTime (16,122)), chkRecursive (16,219), chkApplyToFolder (212,219),
                    // btnAll (95,255) btnSkip (176,255) btnOk (264,255) btnCancel (345,255) 75×25.
                    let text = |key: &str, fallback: &str| {
                        self.language_pack
                            .text(&format!("formChangeAttr.{key}"), fallback)
                            .replace('_', "")
                    };
                    let raw = |key: &str, fallback: &str| {
                        self.language_pack
                            .raw(&format!("formChangeAttr.{key}"))
                            .unwrap_or_else(|| fallback.to_owned())
                            .replace('_', "")
                    };
                    let narrow = screen.width() < 477.0
                        || screen.height() < 348.0
                        || [
                            ("Caption.chkArchive", "&Archive"),
                            ("Caption.chkReadOnly", "&Read Only"),
                            ("Caption.chkHidden", "&Hidden"),
                            ("Caption.chkSystem", "&System"),
                            ("Caption.chkChangeTime", "Modify Date/Time (&G)"),
                            ("Caption.chkRecursive", "Include Sub&folders"),
                            ("Caption.chkApplyToFolder", "Apply to &Folders"),
                        ]
                        .iter()
                        .any(|(key, fallback)| {
                            caption_width(ui, &ndr::msgbox::display_caption(&raw(key, fallback)).0)
                                + 30.0
                                > 130.0
                        })
                        || [
                            ("Caption.btnAll", "A&ll"),
                            ("Caption.btnSkip", "S&kip"),
                            ("Caption.btnOk", "OK"),
                            ("Caption.btnCancel", "Cancel"),
                        ]
                        .iter()
                        .any(|(key, fallback)| {
                            caption_width(ui, &ndr::msgbox::display_caption(&raw(key, fallback)).0)
                                + 2.0 * ui.spacing().button_padding.x
                                + 4.0
                                > 75.0
                        });
                    if narrow {
                        if enter {
                            ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                            });
                        }
                        let labels = [
                            raw("Caption.btnAll", "A&ll"),
                            raw("Caption.btnSkip", "S&kip"),
                            raw("Caption.btnOk", "OK"),
                            raw("Caption.btnCancel", "Cancel"),
                        ];
                        let (_, choice) = responsive_scroll_form(
                            ui,
                            "attributes-responsive",
                            egui::vec2(500.0, 470.0),
                            &labels,
                            |ui| {
                                ui.add(egui::Label::new(form.path.as_str()).truncate())
                                    .on_hover_text(form.path.as_str());
                                let attrs = |ui: &mut egui::Ui, form: &mut AttributeForm| {
                                    ui.strong(text("GroupBox.gbAttributes", "Attributes"));
                                    for (state, key, fallback, color) in [
                                        (
                                            &mut form.archive,
                                            "Caption.chkArchive",
                                            "&Archive",
                                            Some(Color32::from_rgb(0xff, 0x40, 0x40)),
                                        ),
                                        (
                                            &mut form.read_only,
                                            "Caption.chkReadOnly",
                                            "&Read Only",
                                            None,
                                        ),
                                        (&mut form.hidden, "Caption.chkHidden", "&Hidden", None),
                                        (&mut form.system, "Caption.chkSystem", "&System", None),
                                    ]
                                    .into_iter()
                                    {
                                        let mut checked = *state == Some(true);
                                        let (mut label, access) =
                                            access_job_colored(ui, &raw(key, fallback), color);
                                        label.wrap.max_width =
                                            (ui.available_width() - 30.0).max(1.0);
                                        label.wrap.break_anywhere = true;
                                        let response = ui.add(
                                            egui::Checkbox::new(&mut checked, label)
                                                .indeterminate(state.is_none()),
                                        );
                                        super::dialog_focus::option(&response);
                                        if response.clicked()
                                            || (ui.is_enabled()
                                                && take_dialog_char(ui.ctx(), access))
                                        {
                                            cycle(state);
                                        }
                                    }
                                };
                                let options =
                                    |ui: &mut egui::Ui, value: &mut bool, caption: &str| {
                                        let (mut label, access) =
                                            access_job_colored(ui, caption, None);
                                        label.wrap.max_width =
                                            (ui.available_width() - 30.0).max(1.0);
                                        label.wrap.break_anywhere = true;
                                        let response = ui.add(egui::Checkbox::new(value, label));
                                        super::dialog_focus::option(&response);
                                        if ui.is_enabled() && take_dialog_char(ui.ctx(), access) {
                                            *value = !*value;
                                        }
                                    };
                                let times = |ui: &mut egui::Ui, form: &mut AttributeForm| {
                                    ui.strong(text("GroupBox.gbTime", "Time"));
                                    options(
                                        ui,
                                        &mut form.change_time,
                                        &raw("Caption.chkChangeTime", "Modify Date/Time (&G)"),
                                    );
                                    ui.label(text("Caption.lDate", "Date"));
                                    let (rect, _) = ui.allocate_exact_size(
                                        egui::vec2(ui.available_width().min(145.0), 21.0),
                                        egui::Sense::hover(),
                                    );
                                    super::date_time_picker::date_picker(
                                        ui,
                                        rect,
                                        form.change_time,
                                        "change-attr-date",
                                        &mut form.date,
                                    );
                                    ui.label(text("Caption.lTime", "Time"));
                                    let (rect, _) = ui.allocate_exact_size(
                                        egui::vec2(ui.available_width().min(145.0), 21.0),
                                        egui::Sense::hover(),
                                    );
                                    super::date_time_picker::time_picker(
                                        ui,
                                        rect,
                                        form.change_time,
                                        "change-attr-time",
                                        &mut form.time,
                                    );
                                };
                                if ui.available_width() >= 400.0 {
                                    ui.columns(2, |cols| {
                                        attrs(&mut cols[0], form);
                                        times(&mut cols[1], form);
                                    });
                                } else {
                                    attrs(ui, form);
                                    ui.separator();
                                    times(ui, form);
                                }
                                ui.separator();
                                options(
                                    ui,
                                    &mut form.recursive,
                                    &raw("Caption.chkRecursive", "Include Sub&folders"),
                                );
                                options(
                                    ui,
                                    &mut form.apply_to_folders,
                                    &raw("Caption.chkApplyToFolder", "Apply to &Folders"),
                                );
                            },
                        );
                        if let Some(i) = choice {
                            outcome = Outcome::Choice(i);
                        }
                        if enter && matches!(outcome, Outcome::None) {
                            outcome = Outcome::Choice(2);
                        }
                        if !waiting && ctx.input(|i| i.key_pressed(egui::Key::End)) {
                            outcome = Outcome::Choice(0);
                        }
                    } else {
                        let (area, _) =
                            ui.allocate_exact_size(egui::vec2(437.0, 288.0), egui::Sense::hover());
                        let at = |x: f32, y: f32, w: f32, h: f32| {
                            egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h))
                        };
                        put_left(
                            ui,
                            at(16.0, 16.0, 405.0, 22.0),
                            egui::Label::new(form.path.as_str()).truncate(),
                        )
                        .on_hover_text(form.path.as_str());
                        group_box(
                            ui,
                            at(16.0, 44.0, 177.0, 161.0),
                            &text("GroupBox.gbAttributes", "Attributes"),
                        );
                        let red = Color32::from_rgb(0xff, 0x40, 0x40);
                        // Enter is the default button (btnOk) only; it must not also toggle the focused check box.
                        if enter {
                            ui.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                            });
                        }
                        for (top, state, key, fallback, color) in [
                            (
                                34.0,
                                &mut form.archive,
                                "Caption.chkArchive",
                                "&Archive",
                                Some(red),
                            ),
                            (
                                59.0,
                                &mut form.read_only,
                                "Caption.chkReadOnly",
                                "&Read Only",
                                None,
                            ),
                            (85.0, &mut form.hidden, "Caption.chkHidden", "&Hidden", None),
                            (
                                111.0,
                                &mut form.system,
                                "Caption.chkSystem",
                                "&System",
                                None,
                            ),
                        ]
                        .into_iter()
                        {
                            let mut checked = *state == Some(true);
                            let (label, access) =
                                access_job_colored(ui, &raw(key, fallback), color);
                            let response = put_left(
                                ui,
                                at(40.0, 44.0 + top, 130.0, 17.0),
                                egui::Checkbox::new(&mut checked, label)
                                    .indeterminate(state.is_none()),
                            );
                            super::dialog_focus::option(&response);
                            if response.clicked() || take_dialog_char(ui.ctx(), access) {
                                cycle(state);
                            }
                        }
                        group_box(
                            ui,
                            at(212.0, 44.0, 209.0, 161.0),
                            &text("GroupBox.gbTime", "Time"),
                        );
                        access_checkbox(
                            ui,
                            at(228.0, 70.0, 169.0, 17.0),
                            &mut form.change_time,
                            &raw("Caption.chkChangeTime", "Modify Date/Time (&G)"),
                        );
                        let enabled = form.change_time;
                        put_left(
                            ui,
                            at(228.0, 101.0, 145.0, 15.0),
                            egui::Label::new(text("Caption.lDate", "Date")),
                        );
                        // Original dtpDate (TDateTimePicker dtkDate) and dtpTime (dtkTime) 16,76 / 16,122 145×21, enabled by chkChangeTimeClick (0x41a1a4).
                        super::date_time_picker::date_picker(
                            ui,
                            at(228.0, 120.0, 145.0, 21.0),
                            enabled,
                            "change-attr-date",
                            &mut form.date,
                        );
                        put_left(
                            ui,
                            at(228.0, 147.0, 145.0, 15.0),
                            egui::Label::new(text("Caption.lTime", "Time")),
                        );
                        super::date_time_picker::time_picker(
                            ui,
                            at(228.0, 166.0, 145.0, 21.0),
                            enabled,
                            "change-attr-time",
                            &mut form.time,
                        );
                        access_checkbox(
                            ui,
                            at(16.0, 219.0, 177.0, 17.0),
                            &mut form.recursive,
                            &raw("Caption.chkRecursive", "Include Sub&folders"),
                        );
                        access_checkbox(
                            ui,
                            at(212.0, 219.0, 177.0, 17.0),
                            &mut form.apply_to_folders,
                            &raw("Caption.chkApplyToFolder", "Apply to &Folders"),
                        );
                        for (left, slot, key, fallback) in [
                            (95.0, 0, "Caption.btnAll", "A&ll"),
                            (176.0, 1, "Caption.btnSkip", "S&kip"),
                            (264.0, 2, "Caption.btnOk", "OK"),
                            (345.0, 3, "Caption.btnCancel", "Cancel"),
                        ] {
                            let (button, pressed) =
                                vcl_button(ui, at(left, 255.0, 75.0, 25.0), true, &raw(key, fallback));
                            // Match the responsive form: OK is the initial
                            // focused action, not the first attribute or All.
                            if slot == 2 {
                                super::dialog_focus::prefer(&button);
                            }
                            if pressed && matches!(outcome, Outcome::None) {
                                outcome = Outcome::Choice(slot);
                            }
                        }
                        if enter && matches!(outcome, Outcome::None) {
                            outcome = Outcome::Choice(2);
                        }
                        // Original TntFormKeyDown (0x41a2f4, KeyPreview): End (0x23) = btnAll (+0x40c).Click.
                        if !waiting && ctx.input(|i| i.key_pressed(egui::Key::End)) {
                            outcome = Outcome::Choice(0);
                        }
                    }
                }
                DialogKind::DeleteConfirm {
                    message,
                    attributes,
                } => {
                    // Original TfDelConfirm (434 × 138): Image1 (16,13), lMsg (80,13 337×58), lAttributes (80,80),
                    // btnAll (172,101 75×25), btnYes (256,101), btnNo (342,101).

                    let raw = |key: &str, fallback: &str| {
                        self.language_pack
                            .raw(&format!("formDelConfirm.{key}"))
                            .unwrap_or_else(|| fallback.to_owned())
                    };
                    let labels = [
                        raw("Caption.btnAll", "Yes to &All"),
                        raw("Caption.btnYes", "&Yes"),
                        raw("Caption.btnNo", "&No"),
                    ];
                    let compact = screen.width() < 490.0
                        || screen.height() < 240.0
                        || labels.iter().any(|label| {
                            caption_width(ui, &ndr::msgbox::display_caption(label).0)
                                + 2.0 * ui.spacing().button_padding.x
                                + 4.0
                                > 75.0
                        })
                        || ui
                            .painter()
                            .layout(
                                message.to_owned(),
                                egui::TextStyle::Body.resolve(ui.style()),
                                text_color,
                                337.0,
                            )
                            .size()
                            .y
                            > 58.0;
                    let width = if compact {
                        (screen.width() - 40.0).clamp(120.0, 434.0)
                    } else {
                        434.0
                    };
                    let bw = if compact { (width - 24.0) / 3.0 } else { 75.0 };
                    let bh = if compact {
                        compact_button_height(ui, &labels, bw)
                    } else {
                        25.0
                    };
                    let msg_height = if compact {
                        (screen.height() - 118.0 - bh).clamp(35.0, 140.0)
                    } else {
                        58.0
                    };
                    let button_y = if compact { msg_height + 36.0 } else { 101.0 };
                    let (area, _) = ui.allocate_exact_size(
                        egui::vec2(width, button_y + bh + 12.0),
                        egui::Sense::hover(),
                    );
                    let at = |x: f32, y: f32, w: f32, h: f32| {
                        egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h))
                    };
                    if let Some(icon) = warning_icon.clone() {
                        ui.painter().image(
                            icon.id(),
                            if compact {
                                at(5.0, 8.0, 28.0, 28.0)
                            } else {
                                at(16.0, 13.0, 32.0, 32.0)
                            },
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                    if compact {
                        let mw = width - 64.0;
                        let message_rect = at(54.0, 8.0, mw, msg_height);
                        ui.scope_builder(egui::UiBuilder::new().max_rect(message_rect), |ui| {
                            ui.set_clip_rect(ui.clip_rect().intersect(message_rect));
                            egui::ScrollArea::vertical()
                                .min_scrolled_height(0.0)
                                .max_width(mw)
                                .max_height(msg_height)
                                .show(ui, |ui| {
                                    let mut job = egui::text::LayoutJob::simple(
                                        message.to_owned(),
                                        egui::TextStyle::Body.resolve(ui.style()),
                                        text_color,
                                        (mw - 12.0).max(1.0),
                                    );
                                    job.wrap.break_anywhere = true;
                                    ui.label(job);
                                });
                        });
                        put_left(
                            ui,
                            at(54.0, msg_height + 14.0, mw, 16.0),
                            egui::Label::new(attributes.as_str()).truncate(),
                        )
                        .on_hover_text(attributes.as_str());
                    } else {
                        put_left(
                            ui,
                            at(80.0, 13.0, 337.0, 58.0),
                            egui::Label::new(message.as_str()).wrap(),
                        );
                        put_left(
                            ui,
                            at(80.0, 80.0, 337.0, 15.0),
                            egui::Label::new(attributes.as_str()).truncate(),
                        );
                    }
                    // Original: btnAll with tab order 0 takes focus first (TntFormShow 0x41ea78 does not call SetFocus), so Enter = Yes to All.
                    // Changed: previously there was no focus, so Enter did nothing.
                    for (slot, label) in labels.iter().enumerate() {
                        let left = if compact {
                            6.0 + slot as f32 * (bw + 6.0)
                        } else {
                            [172.0, 256.0, 342.0][slot]
                        };
                        let (button, pressed) =
                            vcl_wrapped_button(ui, at(left, button_y, bw, bh), true, label);
                        if first_frame && slot == 0 {
                            button.request_focus();
                        }
                        if pressed && matches!(outcome, Outcome::None) {
                            outcome = Outcome::Choice(slot);
                        }
                    }
                }
            }
            if super::modal_title_finish(ui, modal_id, title_row) {
                outcome = Outcome::Cancel;
            }
            super::dialog_focus::finish(ui);
        });
        self.original_dialogs.push(taken);
        if waiting {
            return;
        }
        if let Some(action) = favorites_action {
            return self.favorites_action(action, ctx);
        }
        for path in folder_tree_changed {
            self.crumb_cache.invalidate_local_branch(&path);
            self.refresh_tree_children(&path);
        }
        if let Some(action) = folder_tree_action {
            return self.folder_tree_action(action, ctx);
        }
        if let Some(action) = destination_action {
            return self.destination_action(action, ctx);
        }
        if let Some(action) = disk_action {
            return self.disk_copy_action(action, ctx);
        }
        if let Some(action) = remote_action {
            return self.remote_action(action, ctx);
        }
        if let Some(action) = transfer_action {
            return self.transfer_action(action);
        }
        if let Some(result) = permission_result {
            return self.answer_dialog(DialogResult::RemotePermissions(result), ctx);
        }
        if let Some(action) = sites_action {
            return self.sites_action(action, ctx);
        }
        if let Some(action) = editor_action {
            return self.site_editor_action(action, ctx);
        }
        if let Some(action) = settings_action {
            return self.settings_action(action, ctx);
        }
        if let Some(ok) = function_key_edit {
            return self.function_key_edit_done(ok, ctx);
        }
        if let Some(ok) = ftp_quick {
            let form = match self.original_dialogs.last().map(|d| &d.kind) {
                Some(DialogKind::FtpQuickConnect(form)) if ok => Some((**form).clone()),
                _ => None,
            };
            return self.answer_dialog(DialogResult::FtpQuickConnect(form), ctx);
        }

        if let Some(choice) = conflict_choice {
            return self.answer_dialog(DialogResult::FileConflict(Some(choice)), ctx);
        }
        if let Some(action) = search_action {
            return self.search_action(action, ctx);
        }
        if let Some(action) = comparison_action {
            return self.comparison_action(action, ctx);
        }
        // The folder tree window handles Esc itself (cancels scanning if a scan is in progress).
        // Original TfDelConfirm has no button with Cancel = True (DFM btnAll/btnYes/btnNo), so Esc does nothing there.
        let escape = escape
            && !nested_popup
            && !self.original_dialogs.last().is_some_and(|d| {
                matches!(
                    d.kind,
                    DialogKind::FolderTree(_) | DialogKind::DeleteConfirm { .. }
                )
            });
        if escape && matches!(outcome, Outcome::None) {
            // C# AttributeTimeWindow: Esc is Skip.
            outcome = if self
                .original_dialogs
                .last()
                .is_some_and(|d| matches!(d.kind, DialogKind::Attributes(_)))
            {
                Outcome::Choice(1)
            } else {
                Outcome::Cancel
            };
        }
        let Some(kind) = self.original_dialogs.last().map(|d| &d.kind) else {
            return;
        };
        let result = match (outcome, kind) {
            (Outcome::None, _) => return,
            (Outcome::Ok, DialogKind::Rename { .. }) => return self.submit_rename(ctx),
            (
                Outcome::Ok,
                DialogKind::Prompt {
                    value,
                    file_name: true,
                    ..
                },
            ) if value.contains(|c| INVALID_NAME_CHARACTERS.contains(c)) => {
                let text = self.language_pack.text("RES.MSG_INVALID_FILENAME", "A file name can't contain any of the following characters:\n  \\ / : * ? \" < > | ");
                self.system_box("", &text, ndr::msgbox::MB_OK, |_, _, _| {});
                return;
            }
            (Outcome::Choice(slot), DialogKind::Attributes(_)) => {
                let action = [
                    AttributeAction::ApplyToAll,
                    AttributeAction::Skip,
                    AttributeAction::Apply,
                    AttributeAction::Cancel,
                ][slot.min(3)];
                return self.submit_attributes(action, ctx);
            }
            (_, DialogKind::Attributes(_)) => {
                return self.submit_attributes(AttributeAction::Cancel, ctx);
            }
            (Outcome::Choice(0), DialogKind::Split(_) | DialogKind::Join(_)) => {
                return self.submit_split_or_join(ctx);
            }
            (_, DialogKind::Split(_)) => DialogResult::Split(None),
            (_, DialogKind::Join(_)) => DialogResult::Join(None),
            (Outcome::Choice(0), DialogKind::ListExport(_)) => return self.submit_list_export(ctx),
            (_, DialogKind::ListExport(_)) => DialogResult::ListExport(None),
            (Outcome::Choice(0), DialogKind::EditShortcut(form)) => {
                DialogResult::EditShortcut(Some(form.text.clone()))
            }
            (_, DialogKind::EditShortcut(_)) => DialogResult::EditShortcut(None),
            (Outcome::Choice(0), DialogKind::AdvancedRename(_)) => {
                return self.commit_advanced_rename();
            }
            (Outcome::Choice(2), DialogKind::AdvancedRename(_)) => return self.add_rename_rule(),
            (Outcome::Choice(3), DialogKind::AdvancedRename(_)) => return self.save_rename_macro(),
            (Outcome::Choice(4), DialogKind::AdvancedRename(_)) => {
                return self.delete_rename_macro();
            }
            (_, DialogKind::AdvancedRename(_)) => DialogResult::AdvancedRename(false),
            (_, DialogKind::Search(_)) => DialogResult::Search(None),
            (Outcome::Ok, DialogKind::Choice(form)) => DialogResult::Choice(Some(form.selected)),
            (_, DialogKind::Choice(_)) => DialogResult::Choice(None),
            // ×/Esc = close button (original btnCancel Cancel=True). If comparing, stop and close.
            (_, DialogKind::Comparison(_)) => DialogResult::Comparison(None),
            (_, DialogKind::Favorites(_)) => DialogResult::Favorites(None),
            (_, DialogKind::FolderTree(_)) => {
                return self
                    .folder_tree_action(super::folder_tree_dialog::FolderTreeAction::Cancel, ctx);
            }
            (Outcome::Ok, DialogKind::Credentials { user, password }) => {
                DialogResult::Credentials(Some((user.trim().to_owned(), password.clone())))
            }
            (_, DialogKind::Credentials { .. }) => DialogResult::Credentials(None),
            (_, DialogKind::Destination(_)) => DialogResult::Destination(None),
            (Outcome::Choice(choice), DialogKind::ArchiveCreate(_)) => {
                return self.submit_archive_create(choice, ctx);
            }
            (_, DialogKind::ArchiveCreate(_)) => DialogResult::ArchiveCreate(None),
            // ×/Esc = close button (does not close while an operation is running).
            (_, DialogKind::DiskCopy(_)) => {
                return self.disk_copy_action(super::disk_copy_dialog::DiskAction::Close, ctx);
            }
            // ×/Esc: for the remote window the close button, for the transfer window an abort request, × on the permissions window is cancel, and the sites window cancels.
            (_, DialogKind::Remote(_)) => {
                return self.remote_action(super::remote_window::RemoteAction::Close, ctx);
            }
            (_, DialogKind::RemoteTransfer(_)) => return self.transfer_close_requested(),
            (_, DialogKind::RemotePermissions(_)) => DialogResult::RemotePermissions(None),
            (_, DialogKind::RemoteSites(_)) => DialogResult::RemoteSites(None),
            (_, DialogKind::SiteEditor(_)) => DialogResult::SiteEditor(None),
            (_, DialogKind::FtpQuickConnect(_)) => DialogResult::FtpQuickConnect(None),
            (_, DialogKind::Settings(_)) => DialogResult::Settings(None),
            (_, DialogKind::FunctionKeyEdit(_)) => DialogResult::FunctionKeyEdit(None),

            (_, DialogKind::FileConflict(_)) => DialogResult::FileConflict(None),
            // Original btnCopyClick: copy the result text to the clipboard (window stays open).
            (Outcome::Choice(slot), DialogKind::Checksum(_)) => return self.copy_checksum(slot),
            (_, DialogKind::Checksum(_)) => DialogResult::Checksum,
            (Outcome::Ok, DialogKind::Prompt { value, .. }) => {
                DialogResult::Text(Some(value.clone()))
            }
            (Outcome::Cancel, DialogKind::Prompt { .. }) => DialogResult::Text(None),
            (_, DialogKind::Rename { .. }) => DialogResult::Rename(None),
            (Outcome::Choice(0), DialogKind::DeleteWarning { .. }) => {
                DialogResult::DeleteWarning(DeleteWarningChoice::Delete)
            }
            (Outcome::Choice(1), DialogKind::DeleteWarning { .. }) => {
                DialogResult::DeleteWarning(DeleteWarningChoice::Yes)
            }
            (_, DialogKind::DeleteWarning { .. }) => {
                DialogResult::DeleteWarning(DeleteWarningChoice::No)
            }
            (Outcome::Choice(0), DialogKind::DeleteConfirm { .. }) => {
                DialogResult::DeleteConfirm(DeleteConfirmChoice::All)
            }
            (Outcome::Choice(1), DialogKind::DeleteConfirm { .. }) => {
                DialogResult::DeleteConfirm(DeleteConfirmChoice::Yes)
            }
            // Original TfDelConfirm: btnAll 8, btnYes 4, btnNo 2 (0x41ee68/0x41ee7c/0x41ee90); closing with × leaves 0 and OnClose (0x41eea4) makes it 0x10.
            (Outcome::Cancel, DialogKind::DeleteConfirm { .. }) => {
                DialogResult::DeleteConfirm(DeleteConfirmChoice::Cancel)
            }
            (_, DialogKind::DeleteConfirm { .. }) => {
                DialogResult::DeleteConfirm(DeleteConfirmChoice::No)
            }
            (_, DialogKind::Prompt { .. }) => DialogResult::Text(None),
        };
        self.answer_dialog(result, ctx);
    }
}

/// Select all when an input field is opened (C# SelectAll).
/// Places a widget filling and centered in the rect like ui.put, but allows it to be disabled (original Enabled = False button).
pub(super) fn put_enabled(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    enabled: bool,
    widget: impl egui::Widget,
) -> egui::Response {
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::centered_and_justified(
                egui::Direction::LeftToRight,
            )),
        |ui| ui.add_enabled(enabled, widget),
    )
    .inner
}

/// Preserve IME composition across frames of the same focused text field.
/// Enabled alone is not a composition: require Preedit or Commit. A commit
/// frame still owns its Enter/Escape, even if the composition just ended.
pub(super) fn protect_dialog_ime(ctx: &egui::Context, raw: &mut egui::RawInput, active: bool) {
    let state_id = egui::Id::new("ndr-dialog-ime-preedit");
    let focus = ctx
        .memory(|m| m.focused())
        .filter(|id| egui::TextEdit::load_state(ctx, *id).is_some());
    if !active || !raw.focused || focus.is_none() {
        ctx.data_mut(|d| d.remove::<egui::Id>(state_id));
        return;
    }
    let was = ctx.data(|d| d.get_temp::<egui::Id>(state_id));
    let mut composing = focus == was;
    let mut owned = composing;
    for e in &raw.events {
        if let egui::Event::Ime(event) = e {
            match event {
                egui::ImeEvent::Preedit(s) => {
                    owned |= composing || !s.is_empty();
                    composing = !s.is_empty();
                }
                egui::ImeEvent::Commit(_) => {
                    owned = true;
                    composing = false;
                }
                egui::ImeEvent::Disabled => {
                    composing = false;
                }
                egui::ImeEvent::Enabled => {}
            }
        }
    }
    if owned {
        // Suppress these before egui processes them (its default Escape
        // behavior can otherwise surrender the text editor's focus).
        raw.events.retain(|event| {
            !matches!(
                event,
                egui::Event::Key {
                    pressed: true,
                    key: egui::Key::Enter
                        | egui::Key::Escape
                        | egui::Key::ArrowUp
                        | egui::Key::ArrowDown
                        | egui::Key::Tab,
                    ..
                }
            )
        });
    }
    ctx.data_mut(|d| {
        if let Some(id) = focus.filter(|_| composing) {
            d.insert_temp(state_id, id);
        } else {
            d.remove::<egui::Id>(state_id);
        }
    });
}

#[cfg(test)]
mod dialog_batch_qa {
    use super::*;

    #[test]
    fn batch3421_ime_preedit_and_commit_do_not_activate_modal() {
        let ctx = egui::Context::default();
        let id = egui::Id::new("ime-dialog-test");
        let mut text = String::new();
        let key = |key| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut frame = |events: Vec<egui::Event>| {
            let mut actions = (false, false, false);
            let mut raw = egui::RawInput {
                focused: true,
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 200.0),
                )),
                ..Default::default()
            };
            protect_dialog_ime(&ctx, &mut raw, true);
            let _ = ctx.run(raw, |ctx| {
                actions = ctx.input(|i| {
                    (
                        i.key_pressed(egui::Key::Enter),
                        i.key_pressed(egui::Key::Escape),
                        i.key_pressed(egui::Key::ArrowDown),
                    )
                });
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.add(super::form_widgets::text_edit(&mut text).id(id))
                        .request_focus();
                });
            });
            actions
        };
        assert_eq!(frame(vec![]), (false, false, false));
        assert_eq!(
            frame(vec![
                egui::Event::Ime(egui::ImeEvent::Enabled),
                egui::Event::Ime(egui::ImeEvent::Preedit("abc".into())),
                key(egui::Key::ArrowDown)
            ]),
            (false, false, false)
        );
        assert_eq!(frame(vec![key(egui::Key::Escape)]), (false, false, false));
        assert_eq!(
            frame(vec![
                egui::Event::Ime(egui::ImeEvent::Commit("abc".into())),
                key(egui::Key::Enter)
            ]),
            (false, false, false)
        );
        assert_eq!(frame(vec![key(egui::Key::Escape)]), (false, true, false));
    }

    #[test]
    fn batch3442_path_fit_uses_bounded_probe_count() {
        let value = "x".repeat(32768);
        let mut probes = 0;
        let result = fitted_prefix(&value, "", "...", |candidate| {
            probes += 1;
            candidate.len() <= 100
        })
        .unwrap();
        assert_eq!(result.len(), 100);
        assert!(probes <= 17, "measured {probes} candidates");
    }
}
/// VCL CM_DIALOGCHAR: the accelerator character typed this frame. Cleared once a button accepts it.
const DIALOG_CHAR: &str = "ndr-dialog-char";

/// Determines this frame's accelerator character: Alt+letter always, a bare letter only when no text input field has focus (like a VCL window where a button or checkbox has focus).
pub(super) fn set_dialog_char(ctx: &egui::Context, enabled: bool) {
    let typed = if enabled {
        ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } if !modifiers.ctrl && !modifiers.command => {
                    let name = key.name();
                    let mut chars = name.chars();
                    match (chars.next(), chars.next()) {
                        (Some(c), None) if c.is_ascii_alphanumeric() => {
                            Some((c.to_ascii_uppercase(), modifiers.alt))
                        }
                        _ => None,
                    }
                }
                _ => None,
            })
        })
    } else {
        None
    };
    // Changed: egui's wants_keyboard_input is also true for a focused button, so a bare-letter accelerator (Delete (&D), etc.) did not work.
    // Like VCL, pass an Alt-less letter through only when a text input field (focus with TextEdit state) is focused.
    let text_focus = ctx
        .memory(|m| m.focused())
        .is_some_and(|id| egui::TextEdit::load_state(ctx, id).is_some());
    let typed = typed.filter(|(_, alt)| *alt || !text_focus).map(|(c, _)| c);
    ctx.data_mut(|d| d.insert_temp(egui::Id::new(DIALOG_CHAR), typed));
}

/// If the accelerator character is `access`, take it (so two buttons with the same letter are not both triggered).
pub(super) fn take_dialog_char(ctx: &egui::Context, access: Option<char>) -> bool {
    let Some(access) = access else { return false };
    ctx.data_mut(|d| {
        let slot = d.get_temp_mut_or_default::<Option<char>>(egui::Id::new(DIALOG_CHAR));
        let hit = slot.is_some_and(|c| c.eq_ignore_ascii_case(&access));
        if hit {
            *slot = None;
        }
        hit
    })
}

/// VCL Caption text: underline the letter after '&'. (text, accelerator character). If `color` is None, the widget text color.
pub(super) fn access_job_colored(
    ui: &egui::Ui,
    caption: &str,
    color: Option<Color32>,
) -> (LayoutJob, Option<char>) {
    let (display, underline) = ndr::msgbox::display_caption(caption);
    let font = egui::TextStyle::Button.resolve(ui.style());
    let line = color.unwrap_or(ui.visuals().text_color());
    let mut job = LayoutJob::default();
    let mut access = None;
    for (index, character) in display.chars().enumerate() {
        let mut format = egui::TextFormat {
            font_id: font.clone(),
            color: color.unwrap_or(Color32::PLACEHOLDER),
            ..Default::default()
        };
        if underline == Some(index) {
            format.underline = egui::Stroke::new(1.0_f32, line);
            access = Some(character);
        }
        job.append(&character.to_string(), 0.0, format);
    }
    (job, access)
}

fn access_job(ui: &egui::Ui, caption: &str) -> (LayoutJob, Option<char>) {
    access_job_colored(ui, caption, None)
}

/// VCL TButton ('&' accelerator character in Caption, Enabled). (response, whether pressed: clicked or accelerator character).
pub(super) fn vcl_button(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    enabled: bool,
    caption: &str,
) -> (egui::Response, bool) {
    let (job, access) = access_job(ui, caption);
    let response = put_enabled(ui, rect, enabled, super::dialog_focus::Button::new(job));
    let pressed =
        response.clicked() || (enabled && ui.is_enabled() && take_dialog_char(ui.ctx(), access));
    (response, pressed)
}

/// Measure mnemonic-aware buttons before allocating a fixed footer.
pub(super) fn compact_button_height(ui: &egui::Ui, labels: &[String], width: f32) -> f32 {
    labels
        .iter()
        .map(|label| {
            let (mut job, _) = access_job(ui, label);
            job.wrap.max_width = (width - 2.0 * ui.spacing().button_padding.x - 2.0).max(1.0);
            job.wrap.break_anywhere = true;
            ui.fonts_mut(|f| f.layout_job(job).size().y) + 2.0 * ui.spacing().button_padding.y + 4.0
        })
        .fold(25.0, f32::max)
}

/// Content-sized scrolling form with a single reserved, measured footer.
/// Keep the confirmation actions outside the scroll viewport even when
/// translated captions occupy more than one line or row.
pub(super) fn responsive_scroll_form<R>(
    ui: &mut egui::Ui,
    id: &'static str,
    preferred: egui::Vec2,
    labels: &[String],
    body: impl FnOnce(&mut egui::Ui) -> R,
) -> (R, Option<usize>) {
    let screen = ui.ctx().content_rect();
    let width = (screen.width() - 40.0).max(120.0).min(preferred.x);
    ui.set_width(width);
    ui.set_max_width(width);
    let displays: Vec<String> = labels
        .iter()
        .map(|s| ndr::msgbox::display_caption(s).0)
        .collect();
    let gap = 6.0;
    let (slots, footer_height) =
        super::form_widgets::flow_buttons(ui, &displays, width, 84.0, 26.0, gap);
    let max_body = (screen.height() - 72.0 - footer_height)
        .max(44.0)
        .min(preferred.y);
    let result = egui::ScrollArea::vertical()
        .id_salt(id)
        .max_height(max_body)
        .min_scrolled_height(0.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.set_max_width(ui.available_width());
            body(ui)
        })
        .inner;
    ui.add_space(6.0);
    let (area, _) = ui.allocate_exact_size(egui::vec2(width, footer_height), egui::Sense::hover());
    let mut choice = None;
    for (i, (slot, label)) in slots.iter().zip(labels).enumerate() {
        let row_right = slots
            .iter()
            .filter(|r| (r.top() - slot.top()).abs() < 0.1)
            .map(|r| r.right())
            .fold(0.0_f32, f32::max);
        let rect = slot.translate(area.min.to_vec2() + egui::vec2(width - row_right, 0.0));
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .id_salt((id, "footer", i))
                .max_rect(rect)
                .layout(egui::Layout::centered_and_justified(
                    egui::Direction::LeftToRight,
                )),
        );
        let (mut job, access) = access_job(&child, label);
        job.wrap.max_width = (rect.width() - 2.0 * child.spacing().button_padding.x - 2.0).max(1.0);
        job.wrap.break_anywhere = true;
        let response = child.add_sized(rect.size(), super::dialog_focus::Button::new(job).wrap());
        if i == if matches!(id, "attributes-responsive" | "ftp-permission-responsive") {
            2
        } else {
            0
        } {
            super::dialog_focus::prefer(&response);
        }
        if response.clicked() || (child.is_enabled() && take_dialog_char(child.ctx(), access)) {
            choice = Some(i);
        }
    }
    (result, choice)
}

/// Measured field label: keep mnemonic focus behavior in flowing forms.
pub(super) fn flowing_label(ui: &mut egui::Ui, caption: &str, target: egui::Id) {
    let (mut job, access) = access_job_colored(ui, caption, None);
    job.wrap.max_width = ui.available_width().max(1.0);
    job.wrap.break_anywhere = true;
    ui.add(egui::Label::new(job).wrap());
    if ui.is_enabled() && take_dialog_char(ui.ctx(), access) {
        ui.memory_mut(|m| m.request_focus(target));
    }
}

/// A content-measured option retains its access key and theme-specific
/// check/radio glyph even when its caption needs several lines.
pub(super) fn flowing_option(ui: &mut egui::Ui, caption: &str, checked: bool, radio: bool) -> bool {
    let text = ndr::msgbox::display_caption(caption).0;
    let width = ui.available_width().max(1.0);
    let height =
        (super::form_widgets::wrap_height(ui, &text, (width - 30.0).max(1.0)) + 4.0).max(22.0);
    let rect = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(width, height));
    super::form_widgets::wrapped_mnemonic_option(ui, rect, caption, checked, radio)
}

/// Wrap ordinary action captions rather than letting a long translation
/// force a horizontal form row beyond its available width.
pub(super) fn flowing_button(ui: &mut egui::Ui, caption: &str) -> bool {
    let (mut job, access) = access_job(ui, caption);
    job.wrap.max_width =
        (ui.available_width() - 2.0 * ui.spacing().button_padding.x - 4.0).max(1.0);
    job.wrap.break_anywhere = true;
    ui.add(super::dialog_focus::Button::new(job).wrap())
        .clicked()
        || (ui.is_enabled() && take_dialog_char(ui.ctx(), access))
}

pub(super) fn vcl_wrapped_button(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    enabled: bool,
    caption: &str,
) -> (egui::Response, bool) {
    let (mut job, access) = access_job(ui, caption);
    job.wrap.max_width = (rect.width() - 2.0 * ui.spacing().button_padding.x - 2.0).max(1.0);
    job.wrap.break_anywhere = true;
    let response = put_enabled(
        ui,
        rect,
        enabled,
        super::dialog_focus::Button::new(job).wrap(),
    );
    let pressed =
        response.clicked() || (enabled && ui.is_enabled() && take_dialog_char(ui.ctx(), access));
    (response, pressed)
}

/// VCL TButton ('&' accelerator character in Caption). true if clicked or the accelerator character is typed.
pub(super) fn access_button(ui: &mut egui::Ui, rect: egui::Rect, caption: &str) -> bool {
    vcl_button(ui, rect, true, caption).1
}

/// VCL TRadioButton ('&' accelerator character in Caption). true if clicked or the accelerator character is typed.
pub(super) fn access_radio(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    selected: bool,
    caption: &str,
) -> bool {
    let (response, access) =
        super::form_widgets::mnemonic_option(ui, rect, caption, selected, true);
    response.clicked() || (ui.is_enabled() && take_dialog_char(ui.ctx(), access))
}

/// VCL TLabel ('&' accelerator character in Caption, FocusControl): typing the accelerator character gives focus to the `target` field.
pub(super) fn access_label(ui: &mut egui::Ui, rect: egui::Rect, caption: &str, target: egui::Id) {
    let (job, access) = access_job(ui, caption);
    put_left(ui, rect, egui::Label::new(job).truncate()).on_hover_text(caption.replace('&', ""));
    if ui.is_enabled() && take_dialog_char(ui.ctx(), access) {
        ui.memory_mut(|m| m.request_focus(target));
    }
}

/// Measure the actual mnemonic-aware text before reserving a label or button cell.
pub(super) fn caption_width(ui: &egui::Ui, caption: &str) -> f32 {
    let (job, _) = access_job(ui, caption);
    ui.fonts_mut(|fonts| fonts.layout_job(job).size().x).ceil()
}

/// VCL TCheckBox ('&' accelerator character in Caption): typing the accelerator character toggles the value. true if it changed.
pub(super) fn access_checkbox(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    value: &mut bool,
    caption: &str,
) -> bool {
    let (response, access) = super::form_widgets::mnemonic_option(ui, rect, caption, *value, false);
    let changed = response.clicked() || (ui.is_enabled() && take_dialog_char(ui.ctx(), access));
    if changed {
        *value = !*value;
    }
    changed
}

/// Original TLabel/TCheckBox placement (top-left aligned). Since ui.put stretches and centers in the rect, labels and checkboxes are placed with this.
pub(super) fn put_left_centered(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    widget: impl egui::Widget,
) -> egui::Response {
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
        |ui| ui.add(widget),
    )
    .inner
}

pub(super) fn put_left(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    widget: impl egui::Widget,
) -> egui::Response {
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Min)),
        |ui| ui.add(widget),
    )
    .inner
}

/// Bound text shaping to logarithmically many candidates instead of trying
/// every character of a long UNC/WSL path. All cuts are UTF-8 boundaries;
/// the final candidate is measured, even for non-monotone font shaping.
fn fitted_prefix(
    text: &str,
    leading: &str,
    trailing: &str,
    mut fits: impl FnMut(&str) -> bool,
) -> Option<String> {
    let mut cuts: Vec<_> = text.char_indices().map(|(i, _)| i).collect();
    cuts.push(text.len());
    let make = |i: usize| format!("{leading}{}{trailing}", &text[..cuts[i]]);
    if !fits(&make(0)) {
        return None;
    }
    let (mut lo, mut hi) = (0, cuts.len());
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if fits(&make(mid)) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    // lo is always a measured fitting candidate. A neighbouring ligature
    // may have a different width; do not infer that an unmeasured cut fits.
    Some(make(lo))
}
/// Original TLabel epPathEllipsis: keep the final filename when it fits.
/// Use actual font metrics for local, UNC and slash-separated remote paths.
pub(super) fn path_ellipsis(ui: &egui::Ui, text: &str, width: f32, font: &egui::FontId) -> String {
    if width <= 0.0 || !width.is_finite() {
        return String::new();
    }
    let fits = |s: &str| {
        ui.fonts_mut(|f| {
            f.layout_no_wrap(s.to_owned(), font.clone(), egui::Color32::WHITE)
                .size()
                .x
        }) <= width
    };
    if fits(text) {
        return text.to_owned();
    }
    let split = text.trim_end_matches(['\\', '/']).rfind(['\\', '/']);
    if let Some(split) = split {
        let (head, tail) = text.split_at(split);
        let suffix = format!("...{tail}");
        if let Some(value) = fitted_prefix(head, "", &suffix, fits) {
            return value;
        }
        if let Some(value) = fitted_prefix(tail, "...", "...", fits) {
            return value;
        }
        let name = tail.trim_start_matches(['\\', '/']);
        if let Some(value) = fitted_prefix(name, "", "...", fits) {
            return value;
        }
    } else if let Some(value) = fitted_prefix(text, "", "...", fits) {
        return value;
    }
    // Tiny columns must not overflow merely because the ellipsis itself
    // is wider than the available cell.
    ["...", "..", ".", ""]
        .into_iter()
        .find(|s| fits(s))
        .unwrap_or("")
        .to_owned()
}

/// Original TGroupBox: a frame border (starting half a text height down) and the title text at top-left 8.
pub(super) fn group_box(ui: &egui::Ui, rect: egui::Rect, caption: &str) {
    let stroke = ui.visuals().widgets.noninteractive.bg_stroke;
    let frame = egui::Rect::from_min_max(rect.min + egui::vec2(0.0, 7.0), rect.max);
    ui.painter()
        .rect_stroke(frame, 4.0, stroke, egui::StrokeKind::Inside);
    let galley = egui::WidgetText::from(egui::RichText::new(caption).size(13.0)).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        (rect.width() - 20.0).max(1.0),
        egui::TextStyle::Body,
    );
    let text_rect = egui::Rect::from_min_size(
        rect.min + egui::vec2(8.0, 0.0),
        galley.size() + egui::vec2(4.0, 0.0),
    );
    ui.painter()
        .rect_filled(text_rect, 0.0, ui.visuals().window_fill);
    ui.painter().galley(
        text_rect.min + egui::vec2(2.0, 0.0),
        galley,
        ui.visuals().text_color(),
    );
}

/// Original TNXLabel (AutoSize False, Layout = tlBottom): draws the text bottom-aligned within the rect (the top is clipped on overflow).
/// TNXLabel.DoDrawText 0x7c608c: Layout tlCenter/tlBottom moves the first line to (height - text height) / 2 or height - text height;
/// each line (empty ones too) advances by line height + LineSpace; Alignment right/center uses Width - TextWidth(line).
/// A disabled label draws the plain text twice with DrawTextW (clBtnHighlight at +1,+1, then clBtnShadow).
fn bottom_label(ui: &egui::Ui, rect: egui::Rect, mut job: LayoutJob) {
    job.wrap.max_width = rect.width();
    let galley = ui.painter().layout_job(job);
    let top = rect.bottom() - galley.size().y;
    ui.painter().with_clip_rect(rect).galley(
        egui::pos2(rect.left(), top),
        galley,
        ui.visuals().text_color(),
    );
}

pub(super) fn select_all(ui: &egui::Ui, id: egui::Id, length: usize) {
    if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), id) {
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(length),
            )));
        state.store(ui.ctx(), id);
    }
}
