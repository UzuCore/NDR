//! C# CreateArchiveAsync / AddToArchiveAsync(move) / CreateZipAsync / ExtractArchiveAsync(Selected·CurrentFolder·NewFolder·Auto) /
//! Create Archive window (original TfAddToArc, [formAddToArchive]) plus extraction and archive properties. Creating and extracting always use the bundled 7-Zip.
//! Formats the bundled 7-Zip
//! cannot create, such as RAR and ARJ, cannot be chosen. The name field takes a name only; the archive is always created in the current pane folder.
//! Difference (HANDOFF): C# writes "built-in" ZIP/7Z/TAR with SharpCompress, Rust uses the bundled 7-Zip (same output format). Adding to a multi-volume
//! ZIP/7Z archive extracts a temporary snapshot and rebuilds the volume set; ordinary archive jobs use a progress window without pause.
use super::combo_focus::ComboRowUi as _;
use super::dialog_focus::ButtonUi as _;
use super::original_dialogs::{DialogKind, DialogResult};
use super::*;
use ndr::archive;
use ndr::msgbox::{IDYES, MB_ICONEXCLAMATION, MB_OK, MB_YESNO};

/// Supported format, display name and highest compression level.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ArchiveFormat {
    pub extension: String,
    pub label: String,
    pub max_level: i32,
}

/// Create archive / add / move sources after adding / quick ZIP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ArchiveKind {
    Create,
    Add,
    Move,
    Zip,
}

/// C# ExtractMode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExtractMode {
    Selected,
    CurrentFolder,
    NewFolder,
    Auto,
    /// One always-separate directory per selected archive, named for
    /// the archive set (multipart/composite extensions removed).
    Each,
}

/// ArchiveCreateWindow input.
#[derive(Clone, Debug)]
pub(super) struct ArchiveCreateForm {
    pub formats: Vec<ArchiveFormat>,
    pub format: usize,
    pub preset: usize,
    pub password: String,
    pub volume: String,
    pub recursive: bool,
    pub preset_labels: Vec<String>,
    pub volume_labels: Vec<String>,
    pub default_level: i32,
    /// Original TfAddToArc cbFileName: archive file name (created in the current pane folder).
    pub file_name: String,
    /// Current pane folder when the window opened (relative names are created here). It stays fixed even if the pane changes while the window is open.
    pub folder: PathBuf,
}

/// PathRenameExtensionW from original rbFormatClick (0x4169d4): replaces the trailing extension (both parts of .tar.gz/.tar.bz2) with the new one.
pub(super) fn rename_extension(name: &str, extension: &str) -> String {
    let split = name.rfind(['\\', '/']).map(|i| i + 1).unwrap_or(0);
    let (folder, file) = name.split_at(split);
    let lower = file.to_lowercase();
    let stem = if let Some(cut) = [".tar.gz", ".tar.bz2"]
        .iter()
        .find(|e| lower.ends_with(*e))
        .map(|e| file.len() - e.len())
    {
        &file[..cut]
    } else {
        file.rfind('.')
            .filter(|i| *i > 0)
            .map(|i| &file[..i])
            .unwrap_or(file)
    };
    format!("{folder}{stem}.{}", extension.trim_start_matches('.'))
}

impl ArchiveCreateForm {
    /// Changing the format changes the cbFileName extension to that format (original rbFormatClick).
    pub(super) fn set_format(&mut self, index: usize) {
        let Some(format) = self.formats.get(index) else {
            return;
        };
        self.format = index;
        let extension = format.extension.clone();
        if !self.file_name.trim().is_empty() {
            self.file_name = rename_extension(&self.file_name, &extension);
        }
    }
}

/// Window result (C# ArchiveCreateOptions + chosen field indices).
#[derive(Clone, Debug)]
pub(super) struct ArchiveChoice {
    pub format: ArchiveFormat,
    pub format_index: usize,
    pub preset: usize,
    pub level: i32,
    pub password: String,
    pub volume: Option<u64>,
    pub recursive: bool,
    /// Current pane folder + the cbFileName name. None means choose with a save dialog (quick ZIP, empty name).
    pub output: Option<PathBuf>,
}

/// Volume size: original miArcAddToArchiveClick (0x43a7f8) reads the combo text with FUN_0040d86c (`original_size_value`); 0 or less (the first
/// item "no splitting", empty or unreadable text) means one archive.
pub(super) fn parse_volume(text: &str) -> Option<u64> {
    u64::try_from(ndr::split::original_size_value(text))
        .ok()
        .filter(|&size| size > 0)
}

/// CompressionPresetIndex(level): 1 or less is fast, 6 or more is maximum, otherwise normal.
fn preset_for_level(level: i32) -> usize {
    if level <= 1 {
        2
    } else if level >= 6 {
        0
    } else {
        1
    }
}

/// CompressionLevelForPreset. Built-in ZIP normal (-1, the default) is 7-Zip's default 5.
pub(super) fn level_for_preset(format: &ArchiveFormat, preset: usize, default_level: i32) -> i32 {
    let max = format.max_level.clamp(0, 9);
    match format
        .extension
        .trim_start_matches('.')
        .to_lowercase()
        .as_str()
    {
        "zip" | "7z" | "wim" => [9, 5, 0][preset.min(2)],
        "rar" => [5, 3, 0][preset.min(2)],
        "arj" => {
            if preset == 2 {
                0
            } else {
                1
            }
        }
        _ => match preset {
            0 => max,
            2 => 1.min(max),
            _ => default_level.clamp(0, max),
        },
    }
}

/// GetDefaultArchiveFileName: one item gives its name (without extension), otherwise the current folder name (drive letter at a root), else "archive".
pub(super) fn default_archive_name(paths: &[PathBuf], current: &Path, extension: &str) -> String {
    let mut base = if paths.len() == 1 {
        paths[0]
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        String::new()
    };
    if base.trim().is_empty() {
        let text = current.to_string_lossy();
        let trimmed = if text.len() > 3 {
            text.trim_end_matches(['\\', '/'])
        } else {
            &text
        };
        base = Path::new(trimmed)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if base.trim().is_empty() {
            base = text
                .trim_end_matches(['\\', '/'])
                .trim_end_matches(':')
                .to_owned();
        }
    }
    if base.trim().is_empty() {
        base = "archive".into();
    }
    format!("{base}.{extension}")
}

/// Archive path = current pane folder + the cbFileName name. Changed (user request): the original created the archive at a typed path (PathIsRelativeW false),
/// but here only the file name of the typed text is used and the archive always goes to the current folder. Empty text is None.
pub(super) fn archive_output_path(text: &str, current: &Path) -> Option<PathBuf> {
    let text = text.trim().trim_matches('"');
    let name = text.rsplit(['\\', '/']).next().unwrap_or("").trim();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    let combined = current.join(name);
    Some(std::path::absolute(&combined).unwrap_or(combined))
}

/// EnsureArchiveOutputSafe: Err(text) when the output is one of the source files or inside a source folder.
pub(super) fn output_conflict(
    sources: &[PathBuf],
    output: &Path,
    language: &compat::Language,
) -> Option<String> {
    let full = |p: &Path| {
        std::path::absolute(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .into_owned()
    };
    let output = full(output);
    for source in sources {
        let source_full = full(source);
        if source.is_file() && ndr::names::equals_ignore_case(&source_full, &output) {
            return Some(language.text(
                "NDR.OP_ARCHIVE_THE_ARCHIVE_PATH_IS_THE_SAME_AS_A_SOURCE",
                "The archive path is the same as a source file.",
            ));
        }
        if source.is_dir() {
            let prefix = format!("{}\\", source_full.trim_end_matches(['\\', '/']));
            if output.to_lowercase().starts_with(&prefix.to_lowercase()) {
                return Some(language.text(
                    "NDR.OP_ARCHIVE_THE_ARCHIVE_CANNOT_BE_SAVED_INSIDE_A_FOLDER_BEING",
                    "The archive cannot be saved inside a folder being archived.",
                ));
            }
        }
    }
    None
}

/// Scrollable form for small viewports; the desktop layout and archive engine are unchanged.
fn compact_archive_create_ui(
    ui: &mut egui::Ui,
    form: &mut ArchiveCreateForm,
    language: &compat::Language,
    enter: bool,
) -> Option<usize> {
    use super::original_dialogs::{access_job_colored, responsive_scroll_form, take_dialog_char};
    let t = |key: &str, fallback: &str| language.text(&format!("formAddToArchive.{key}"), fallback);
    let raw = |key: &str, fallback: &str| {
        language
            .raw(&format!("formAddToArchive.{key}"))
            .unwrap_or_else(|| fallback.to_owned())
    };
    let labels = [
        t("Caption.btnOk", "Compress"),
        t("Caption.btnCancel", "Cancel"),
    ];
    let (_, choice) = responsive_scroll_form(
        ui,
        "compact-archive-body",
        egui::vec2(560.0, 600.0),
        &labels,
        |ui| {
            let field_label = |ui: &mut egui::Ui, caption: &str, target: egui::Id| {
                let (mut job, access) = access_job_colored(ui, caption, None);
                job.wrap.max_width = ui.available_width();
                ui.add(egui::Label::new(job).wrap());
                if take_dialog_char(ui.ctx(), access) {
                    ui.memory_mut(|m| m.request_focus(target));
                }
            };
            ui.strong(t("Caption.lSecName", "1. File Name"));
            let name_id = egui::Id::new("archive-file-name");
            field_label(ui, &raw("Caption.lFileName", "&Filename:"), name_id);
            ui.add_sized(
                [ui.available_width(), 23.0],
                super::form_widgets::text_edit(&mut form.file_name).id(name_id),
            );
            ui.separator();
            ui.strong(t("Caption.lSecFormat", "2. Archive Type"));
            let mut picked = form.format;
            ui.horizontal_wrapped(|ui| {
                for (extension, caption) in [
                    ("zip", "&zip"),
                    ("7z", "&7z"),
                    ("tar", "&tar"),
                    ("tar.gz", "tar.&gz"),
                    ("tar.bz2", "tar.&bz2"),
                ] {
                    let Some(index) = form.formats.iter().position(|f| {
                        f.extension
                            .trim_start_matches('.')
                            .eq_ignore_ascii_case(extension)
                    }) else {
                        continue;
                    };
                    let (job, access) = access_job_colored(ui, caption, None);
                    let response = ui.add(egui::RadioButton::new(form.format == index, job));
                    let moved =
                        super::dialog_focus::radio(&response, egui::Id::new("archive-formats"));
                    if response.clicked() || moved || take_dialog_char(ui.ctx(), access) {
                        picked = index;
                    }
                }
            });
            if picked != form.format {
                form.set_format(picked);
            }
            ui.separator();
            ui.strong(t("Caption.lSecOptions", "3. Options"));
            ui.label(t("Caption.lLevel", "Le&vel:"));
            egui::ComboBox::from_id_salt("archive-level")
                .width((ui.available_width() - 8.0).max(80.0))
                .selected_text(
                    form.preset_labels
                        .get(form.preset)
                        .cloned()
                        .unwrap_or_default(),
                )
                .show_opaque(ui, |ui| {
                    for (index, label) in form.preset_labels.iter().enumerate() {
                        ui.combo_value(&mut form.preset, index, label);
                    }
                });
            let (mut job, access) = access_job_colored(
                ui,
                &raw("Caption.chkRecursive", "Includ&e Subfolders"),
                None,
            );
            job.wrap.max_width = (ui.available_width() - 24.0).max(1.0);
            let response = ui.add(egui::Checkbox::new(&mut form.recursive, job));
            super::dialog_focus::option(&response);
            if take_dialog_char(ui.ctx(), access) {
                form.recursive = !form.recursive;
            }
            let volume_id = egui::Id::new("archive-volume");
            field_label(ui, &raw("Caption.lVolume", "Volume(&S):"), volume_id);
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 34.0).max(40.0);
                ui.add_sized(
                    [w, 23.0],
                    super::form_widgets::text_edit(&mut form.volume).id(volume_id),
                );
                ui.menu_button("▼", |ui| {
                    for label in form.volume_labels.clone() {
                        if ui.dialog_button(&label).clicked() {
                            form.volume = label;
                            ui.close();
                        }
                    }
                });
            });
            let password_id = egui::Id::new("archive-password");
            field_label(ui, &raw("Caption.lPassword", "&Password:"), password_id);
            ui.add_sized(
                [ui.available_width(), 23.0],
                super::form_widgets::text_edit(&mut form.password)
                    .id(password_id)
                    .password(true),
            );
        },
    );
    choice.or_else(|| enter.then_some(0))
}

/// Original TfAddToArc (ClientWidth 443 x ClientHeight 354): lSecName (20,16 bold blue), lFileName (44,43) cbFileName (106,40 275x21),
/// lSecFormat (20,76), format row (104), lSecOptions (20,179), lLevel (44,209) cbCompLevel (143,206 121x21)
/// chkRecursive(276,208), lVolume(44,243) cbVolume(143,240), lPassword(44,276) ePassword(143,273), Bevel1(20,310 404),
/// btnOk (253,320) btnCancel (341,320) 83x25. The external program row (lExtProg, eExternalProg, btnBrowseExtProg), lHelp, rbRAR and rbARJ are left out.
/// Per the user request the formats are five radio buttons zip, 7z, tar, tar.gz, tar.bz2 on one row (104), without parenthesized notes. 0 = create, 1 = cancel.
pub(super) fn archive_create_ui(
    ui: &mut egui::Ui,
    form: &mut ArchiveCreateForm,
    language: &compat::Language,
    enter: bool,
) -> Option<usize> {
    use super::original_dialogs::put_left;
    let text =
        |key: &str, fallback: &str| language.text(&format!("formAddToArchive.{key}"), fallback);
    let raw = |key: &str, fallback: &str| {
        language
            .raw(&format!("formAddToArchive.{key}"))
            .unwrap_or_else(|| fallback.to_owned())
    };
    let measure = |caption: &str| super::original_dialogs::caption_width(ui, caption);
    let label_width = [
        raw("Caption.lFileName", "&Filename:"),
        raw("Caption.lLevel", "Le&vel:"),
        raw("Caption.lVolume", "Volume(&S):"),
        raw("Caption.lPassword", "&Password:"),
    ]
    .iter()
    .map(|s| measure(s))
    .fold(97.0_f32, f32::max)
        + 10.0;
    let field = 44.0 + label_width;
    let recursive = raw("Caption.chkRecursive", "Includ&e Subfolders");
    let preset_width = form
        .preset_labels
        .iter()
        .map(|s| measure(s) + 36.0)
        .fold(121.0_f32, f32::max);
    let volume_width = form
        .volume_labels
        .iter()
        .map(|s| measure(s) + 42.0)
        .fold(121.0_f32, f32::max);
    let ok = text("Caption.btnOk", "Compress");
    let cancel = text("Caption.btnCancel", "Cancel");
    let button_width = (measure(&ok).max(measure(&cancel)) + 24.0).max(83.0);
    let width = 443.0_f32
        .max(field + 295.0)
        .max(field + preset_width + 24.0)
        .max(field + volume_width + 24.0)
        .max(44.0 + measure(&recursive) + 40.0)
        .max(button_width * 2.0 + 48.0);
    let screen = ui.ctx().content_rect();
    if screen.width() < width + 40.0 || screen.height() < 440.0 {
        return compact_archive_create_ui(ui, form, language, enter);
    }
    let mut choice = None;
    let (area, _) = ui.allocate_exact_size(egui::vec2(width, 386.0), egui::Sense::hover());
    let at = |x: f32, y: f32, w: f32, h: f32| {
        egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h))
    };
    let blue = Color32::from_rgb(0x3f, 0x66, 0xe9);
    for (top, key, fallback) in [
        (16.0, "Caption.lSecName", "1. File Name"),
        (76.0, "Caption.lSecFormat", "2. Archive Type"),
        (179.0, "Caption.lSecOptions", "3. Options"),
    ] {
        put_left(
            ui,
            at(20.0, top, width - 40.0, 16.0),
            egui::Label::new(
                RichText::new(text(key, fallback))
                    .strong()
                    .family(egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into()))
                    .color(blue),
            ),
        );
    }
    let name_id = egui::Id::new("archive-file-name");
    super::original_dialogs::access_label(
        ui,
        at(44.0, 43.0, label_width - 4.0, 18.0),
        &raw("Caption.lFileName", "&Filename:"),
        name_id,
    );
    ui.put(
        at(field, 40.0, width - field - 24.0, 21.0),
        super::form_widgets::text_edit(&mut form.file_name).id(name_id),
    );
    // Per format: (extension, left, label with the access key). zip is bold like the original rbZIP.
    let layout = [
        ("zip", 44.0, "&zip"),
        ("7z", 101.0, "&7z"),
        ("tar", 152.0, "&tar"),
        ("tar.gz", 207.0, "tar.&gz"),
        ("tar.bz2", 280.0, "tar.&bz2"),
    ];
    let index_of = |extension: &str| {
        form.formats.iter().position(|f| {
            f.extension
                .trim_start_matches('.')
                .eq_ignore_ascii_case(extension)
        })
    };
    let mut picked = form.format;
    for (extension, left, caption) in layout {
        let Some(index) = index_of(extension) else {
            continue;
        };
        let width = if extension.contains('.') { 76.0 } else { 54.0 };
        let (mut job, access) = super::original_dialogs::access_job_colored(ui, caption, None);
        if extension == "zip" {
            for section in &mut job.sections {
                section.format.font_id = egui::FontId::new(
                    section.format.font_id.size,
                    egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into()),
                );
            }
        }
        let response = put_left(
            ui,
            at(left, 104.0, width, 17.0),
            egui::RadioButton::new(form.format == index, job),
        );
        let moved = super::dialog_focus::radio(&response, egui::Id::new("archive-formats"));
        if response.clicked()
            || moved
            || super::original_dialogs::take_dialog_char(ui.ctx(), access)
        {
            picked = index;
        }
    }
    if picked != form.format {
        form.set_format(picked);
    }
    put_left(
        ui,
        at(44.0, 209.0, label_width - 4.0, 18.0),
        egui::Label::new(text("Caption.lLevel", "Le&vel:")),
    );
    let current = form
        .preset_labels
        .get(form.preset)
        .cloned()
        .unwrap_or_default();
    ui.scope_builder(
        egui::UiBuilder::new().max_rect(at(field, 206.0, preset_width, 21.0)),
        |ui| {
            egui::ComboBox::from_id_salt("archive-level")
                .width(preset_width - 8.0)
                .selected_text(current)
                .show_opaque(ui, |ui| {
                    for (index, label) in form.preset_labels.iter().enumerate() {
                        ui.combo_value(&mut form.preset, index, label.as_str());
                    }
                });
        },
    );
    super::original_dialogs::access_checkbox(
        ui,
        at(44.0, 239.0, width - 68.0, 20.0),
        &mut form.recursive,
        &recursive,
    );
    let volume_id = egui::Id::new("archive-volume");
    super::original_dialogs::access_label(
        ui,
        at(44.0, 275.0, label_width - 4.0, 18.0),
        &raw("Caption.lVolume", "Volume(&S):"),
        volume_id,
    );
    ui.put(
        at(field, 272.0, volume_width - 22.0, 21.0),
        super::form_widgets::text_edit(&mut form.volume).id(volume_id),
    );
    ui.scope_builder(
        egui::UiBuilder::new().max_rect(at(field + volume_width - 22.0, 272.0, 22.0, 21.0)),
        |ui| {
            ui.menu_button("▼", |ui| {
                for label in form.volume_labels.clone() {
                    if ui.dialog_button(&label).clicked() {
                        form.volume = label;
                        ui.close();
                    }
                }
            });
        },
    );
    let password_id = egui::Id::new("archive-password");
    super::original_dialogs::access_label(
        ui,
        at(44.0, 308.0, label_width - 4.0, 18.0),
        &raw("Caption.lPassword", "&Password:"),
        password_id,
    );
    ui.put(
        at(field, 305.0, 180.0, 21.0),
        super::form_widgets::text_edit(&mut form.password)
            .password(true)
            .id(password_id),
    );
    ui.painter().hline(
        area.min.x + 20.0..=area.min.x + width - 19.0,
        area.min.y + 342.0,
        ui.visuals().widgets.noninteractive.bg_stroke,
    );
    if ui
        .put(
            at(width - 28.0 - 2.0 * button_width, 352.0, button_width, 25.0),
            super::dialog_focus::Button::new(ok).preferred(),
        )
        .clicked()
    {
        choice = Some(0);
    }
    if ui
        .put(
            at(width - 20.0 - button_width, 352.0, button_width, 25.0),
            super::dialog_focus::Button::new(cancel),
        )
        .clicked()
    {
        choice = Some(1);
    }
    if enter && choice.is_none() {
        choice = Some(0);
    }
    choice
}
fn n0(value: usize) -> String {
    ndr::parity::format_size(value as u64, "B", true)
        .trim_end_matches(" B")
        .to_owned()
}

impl App {
    /// Original FUN_00404890 (archive engine error -> [RES] text): a 7-Zip error text is shown as the original archive error text (only for display).
    /// Unclassified text and non-7-Zip text stay as they are.
    pub(super) fn archive_error_text(&self, raw: &str) -> String {
        if !(raw.contains("7-Zip failed") || raw.contains("Bundled 7-Zip")) {
            return raw.to_owned();
        }
        let Some(key) = ndr::archive::original_error_key(raw) else {
            return raw.to_owned();
        };
        let fallback = match key {
            "INVALID_PASSWORD" => "Invalid Password",
            "DISKISFULL" => "Disk is full.",
            "CANNOT_OPEN_FILE" => "Failed to open a compressed file.",
            "WRITE_FAILED" => "Couldn't write a file.",
            "7ZDLL_LOAD_FAILED" => "Couldn't load 7z.dll file.",
            "UNSUPPORTED_ARCHIVE_FILE" => "Unspported compressed file. Or not a compressed file.",
            "RAR_INVALIDFILE_OR_CORRUPTED" => {
                "Invalid password or a compressed file may be corrupted."
            }
            "CANNOT_READFILE" => "Couldn't read a file.",
            "CANNOT_CREATEFILE" => "Couldn't create a file.",
            _ => "Cannot find next part of a compressed file.",
        };
        self.language_pack.text(&format!("RES.{key}"), fallback)
    }
    /// Formats created with the bundled 7-Zip (user request): zip, 7z, tar, tar.gz, tar.bz2. Names are the bare extensions (no parenthesized notes).
    /// Creating ALZ (original arcformat 4), EGG and WIM is left out (user request). Extracting .alz and .egg still works.
    pub(super) fn archive_formats(&self, _include_wim: bool) -> Vec<ArchiveFormat> {
        let format = |extension: &str, max_level: i32| ArchiveFormat {
            extension: extension.into(),
            label: extension.into(),
            max_level,
        };
        vec![
            format("zip", 9),
            format("7z", 9),
            format("tar", 0),
            format("tar.gz", 9),
            format("tar.bz2", 9),
        ]
    }

    fn archive_form(&mut self) -> Option<&mut ArchiveCreateForm> {
        match self.original_dialogs.last_mut().map(|d| &mut d.kind) {
            Some(DialogKind::ArchiveCreate(form)) => Some(form),
            _ => None,
        }
    }

    /// Archive sources (displayed items of an ordinary folder).
    fn archive_sources(&self) -> Vec<PathBuf> {
        let p = &self.panes[self.active];
        if p.archive.is_some() {
            return vec![];
        }
        self.command_targets(self.active)
    }

    /// Menu state follows the actual selected rows. All extraction
    /// targets must be readable archive names, as in 7zip's menu.
    /// No file-content probing or filesystem I/O while drawing the menu.
    pub(super) fn archive_selection_state(&self, index: usize) -> (usize, bool) {
        let pane = &self.panes[index];
        if pane.loading
            || pane.archive.is_some()
            || pane.remote.is_some()
            || super::panes::is_drives(&pane.path)
            || !self.vault_has_filesystem(index)
        {
            return (0, false);
        }
        let mut count = 0;
        let mut all = true;
        let mut visit = |entry: &Entry| {
            if entry.drive || entry.is_parent() {
                return;
            }
            count += 1;
            // Vault entry paths are virtual, but the entry name still
            // identifies the format without reading the mounted drive.
            if all {
                all = !entry.is_dir && archive::bundled_can_browse(Path::new(&entry.name));
            }
        };
        if pane.selected.is_empty() {
            if let Some(entry) = pane.entries.get(pane.cursor) {
                visit(entry);
            }
        } else {
            for row in &pane.selected {
                if let Some(entry) = pane.entries.get(row) {
                    visit(entry);
                }
            }
        }
        (count, count > 0 && all)
    }

    /// Same one-ZIP-per-item behavior as UzuCore 7zip's CompressEach.
    /// Reuse the existing native job, cancellation and 7-Zip engine.
    pub(super) fn compress_each_command(&mut self) {
        let i = self.active;
        let (count, _) = self.archive_selection_state(i);
        if count < 2 {
            return;
        }
        let sources = self.archive_sources();
        if sources.len() != count {
            return;
        }
        let folder = self.command_directory(i);
        let title = self.language_pack.text(
            "formMain.Menu.mipCompressEach",
            "Compress by each file/folder name",
        );
        let title = title.replace('&', "");
        let caption = self
            .language_pack
            .text("RES.COMPRESSING", "Adding to the archive...");
        let progress = super::file_operation::ProgressInfo {
            from: Some(folder.to_string_lossy().into_owned()),
            to: Some(folder.to_string_lossy().into_owned()),
            total_files: Some(count as u64),
            prefer_bytes: false,
            caption: Some(caption),
            ..Default::default()
        };
        let tx = self.async_tx.clone();
        let done = self.language_pack.text(
            "NDR.OP_ARCHIVE_INDIVIDUAL_ZIP_DONE",
            "Individual ZIP archives created.",
        );
        let work = move |events: Sender<Event>, cancel: Arc<AtomicBool>| -> Result<(), String> {
            let base = folder.clone();
            let progress_events = events.clone();
            let sink: archive::EachZipProgress = Arc::new(move |completed, name| {
                let _ = progress_events.send(Event::Progress {
                    path: base.join(name),
                    bytes: 0,
                    files: completed as u64,
                });
            });
            archive::create_each_zip(&sources, &folder, &cancel, Some(sink))?;
            let _ = tx.send(AsyncResult::ArchiveStatus(done));
            Ok(())
        };
        if self.start_archive_progress_task(title, progress, work) {
            if let Some(job) = self.job.as_mut() {
                job.custom_status = true;
                job.chime = true;
            }
        }
    }

    /// archiveAdd / archiveMove / createArchive / createZip.
    pub(super) fn archive_command(&mut self, kind: ArchiveKind) {
        if self.panes[self.active].archive.is_some() {
            return match kind {
                ArchiveKind::Create => self.warn_operation(&self.language_pack.text(
                    "NDR.OP_ARCHIVE_A_NEW_ARCHIVE_CANNOT_BE_CREATED_INSIDE_AN_ARCHIVE",
                    "A new archive cannot be created inside an archive.",
                )),
                ArchiveKind::Zip => self.notice_operation(&self.language_pack.text(
                    "NDR.OP_ARCHIVE_A_NEW_ARCHIVE_CANNOT_BE_CREATED_INSIDE_AN_ARCHIVE",
                    "A new archive cannot be created inside an archive.",
                )),
                _ => self.warn_operation(&self.language_pack.text(
                    "NDR.OP_ARCHIVE_A_NEW_ARCHIVE_CANNOT_BE_CREATED_INSIDE_AN_ARCHIVE",
                    "A new archive cannot be created inside an archive.",
                )),
            };
        }
        let paths = self.archive_sources();
        if paths.is_empty() {
            return if kind == ArchiveKind::Zip {
                self.notice_operation(&self.language_pack.text(
                    "NDR.OP_ARCHIVE_SELECT_THE_FILES_OR_FOLDERS_TO_ARCHIVE",
                    "Select the files or folders to archive.",
                ))
            } else {
                self.warn_operation(&self.language_pack.text(
                    "NDR.OP_ARCHIVE_SELECT_THE_FILES_OR_FOLDERS_TO_ARCHIVE",
                    "Select the files or folders to archive.",
                ))
            };
        }
        if kind == ArchiveKind::Zip {
            let zip = self.archive_formats(false).remove(0);
            let choice = ArchiveChoice {
                format: zip,
                format_index: 0,
                preset: 1,
                level: 2,
                password: String::new(),
                volume: None,
                recursive: true,
                output: None,
            };
            return self.archive_save_step(kind, paths, choice);
        }
        let formats = self.archive_formats(kind == ArchiveKind::Create);
        let default_level = self
            .settings
            .values
            .get("DefaultArchiveCompressionLevel")
            .and_then(|v| v.as_i64())
            .unwrap_or(2)
            .clamp(0, 9) as i32;
        let preset = self
            .settings
            .values
            .get("DefaultArchiveCompressionPresetIndex")
            .and_then(|v| v.as_i64())
            .map(|v| v.clamp(0, 2) as usize)
            .unwrap_or_else(|| preset_for_level(default_level));
        let default_index = self
            .settings
            .values
            .get("DefaultArchiveFormatIndex")
            .and_then(|v| v.as_i64())
            .unwrap_or(1);
        let default_extension = self.settings.text("DefaultArchiveFormatExtension", "");
        let format = if !default_extension.trim().is_empty() {
            formats
                .iter()
                .position(|f| f.extension.eq_ignore_ascii_case(&default_extension))
        } else {
            None
        }
        .unwrap_or_else(|| ((default_index - 1).max(0) as usize).min(formats.len() - 1));
        let split = |key: &str, fallback: &str| {
            self.language_pack
                .text(&format!("formAddToArchive.{key}"), fallback)
                .split(';')
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let volume_labels = split(
            "ComboBox.cbVolume",
            "No Volume;1440 KB;2880 KB;5 MB;10 MB;20 MB;50 MB;100 MB",
        );
        // Original miArcAddToArchiveClick (0x43a7f8): cbFileName = default name (the item name for one item, otherwise the folder name), extension from the chosen format
        // (rbFormatClick). Changed (user request): the other pane folder + name row is not added (always created in the current folder).
        let current = self.command_directory(self.active);
        let name = default_archive_name(&paths, &current, &formats[format].extension);
        let form = ArchiveCreateForm {
            formats,
            format,
            preset,
            password: String::new(),
            volume: volume_labels.first().cloned().unwrap_or_default(),
            recursive: paths.iter().any(|p| p.is_dir()),
            preset_labels: split("ComboBox.cbCompLevel", "Best;Normal;Fast"),
            volume_labels,
            default_level,
            file_name: name,
            folder: current,
        };
        let title = self
            .language_pack
            .text("formAddToArchive.Form.Caption", "Add to Archive");
        self.push_original_dialog(
            title,
            DialogKind::ArchiveCreate(Box::new(form)),
            move |app, result, _| {
                let DialogResult::ArchiveCreate(Some(choice)) = result else {
                    return;
                };
                // RememberArchiveDialogChoices.
                app.settings.values.insert(
                    "DefaultArchiveFormatIndex".into(),
                    serde_json::json!((choice.format_index + 1).max(1)),
                );
                app.settings
                    .set_text("DefaultArchiveFormatExtension", &choice.format.extension);
                app.settings.values.insert(
                    "DefaultArchiveCompressionPresetIndex".into(),
                    serde_json::json!(choice.preset),
                );
                app.save();
                app.archive_save_step(kind, paths, choice);
            },
        );
    }

    /// Window buttons: create (checks the split size), cancel.
    pub(super) fn submit_archive_create(&mut self, choice: usize, ctx: &egui::Context) {
        let Some(form) = self.archive_form() else {
            return;
        };
        match choice {
            1 => self.answer_dialog(DialogResult::ArchiveCreate(None), ctx),
            _ => {
                let Some(format) = form.formats.get(form.format).cloned() else {
                    return;
                };
                let volume = parse_volume(&form.volume);
                let choice = ArchiveChoice {
                    level: level_for_preset(&format, form.preset, form.default_level),
                    format,
                    format_index: form.format,
                    preset: form.preset,
                    password: form.password.clone(),
                    volume,
                    recursive: form.recursive,
                    output: archive_output_path(&form.file_name, &form.folder),
                };
                self.answer_dialog(DialogResult::ArchiveCreate(Some(choice)), ctx);
            }
        }
    }

    /// Validate the supported archive format options.
    pub(super) fn validate_archive_choice(&self, choice: &ArchiveChoice) -> Result<(), String> {
        let extension = choice.format.extension.as_str();
        // The bundled 7zip+ puts passwords on ZIP/7Z and splits ZIP/7Z/ALZ/EGG (.001...).
        if !choice.password.is_empty() && !matches!(extension, "zip" | "7z") {
            return Err(super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_ARCHIVE_THE_0_FORMAT_CANNOT_BE_ENCRYPTED",
                "The .{0} format cannot be encrypted.",
                &[&extension],
            ));
        }
        if choice.volume.is_some() && !matches!(extension, "zip" | "7z" | "alz" | "egg") {
            return Err(super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_ARCHIVE_THE_0_FORMAT_CANNOT_BE_SPLIT_INTO_VOLUMES",
                "The .{0} format cannot be split into volumes.",
                &[&extension],
            ));
        }
        Ok(())
    }

    /// From the save dialog through checks, confirmation and the run.
    fn archive_save_step(&mut self, kind: ArchiveKind, paths: Vec<PathBuf>, choice: ArchiveChoice) {
        if let Err(error) = self.validate_archive_choice(&choice) {
            return self.system_box("NDR", &error, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
        }
        let extension = choice.format.extension.clone();
        let folder = self.command_directory(self.active);
        let upper = extension.to_uppercase();
        let (title, filter_name, filter_spec, name) = match kind {
            ArchiveKind::Zip => (
                self.language_pack
                    .text("NDR.OP_ARCHIVE_CREATE_ZIP_ARCHIVE", "Create ZIP archive"),
                self.language_pack
                    .text("NDR.OP_ARCHIVE_ZIP_ARCHIVES_ZIP", "ZIP archives (*.zip)"),
                "*.zip".to_owned(),
                self.language_pack
                    .text("NDR.OP_ARCHIVE_NEW_ARCHIVE_ZIP", "New archive.zip"),
            ),
            ArchiveKind::Create => (
                self.language_pack
                    .text("NDR.OP_ARCHIVE_CREATE_ARCHIVE", "Create archive"),
                super::file_commands::operation_format(
                    &self.language_pack,
                    "NDR.OP_ARCHIVE_0_FILES_1",
                    ".{0} files (*.{1})",
                    &[&upper, &extension],
                ),
                format!("*.{extension}"),
                default_archive_name(&paths, &folder, &extension),
            ),
            _ => {
                let mut specs: Vec<String> = vec![];
                for format in self.archive_formats(false) {
                    let spec = format!("*.{}", format.extension);
                    if !specs.iter().any(|s| s.eq_ignore_ascii_case(&spec)) {
                        specs.push(spec);
                    }
                }
                let joined = specs.join(";");
                (
                    if kind == ArchiveKind::Move {
                        self.language_pack
                            .text("NDR.OP_ARCHIVE_MOVE_TO_ARCHIVE", "Move to archive")
                    } else {
                        self.language_pack
                            .text("NDR.OP_ARCHIVE_ADD_TO_ARCHIVE", "Add to archive")
                    },
                    super::file_commands::operation_format(
                        &self.language_pack,
                        "NDR.OP_ARCHIVE_ARCHIVES_0",
                        "Archives ({0})",
                        &[&joined],
                    ),
                    joined,
                    default_archive_name(&paths, &folder, &extension),
                )
            }
        };
        let all = self
            .language_pack
            .text("NDR.OP_COMMON_ALL_FILES_FILTER", "All files (*.*)");
        let filters: Vec<(&str, &str)> = if kind == ArchiveKind::Zip {
            vec![(filter_name.as_str(), filter_spec.as_str())]
        } else {
            vec![
                (filter_name.as_str(), filter_spec.as_str()),
                (all.as_str(), "*.*"),
            ]
        };
        let chosen = match choice.output.clone() {
            // Original TfAddToArc: the window's cbFileName is the output name (no save dialog).
            Some(path) => path,
            None => {
                let Some(chosen) =
                    (self.save_dialog)(&title, Some(&folder), &name, &filters, &extension, false)
                else {
                    return;
                };
                chosen
            }
        };
        let output = if matches!(kind, ArchiveKind::Add | ArchiveKind::Move) {
            archive::first_volume_path(&chosen)
        } else {
            std::path::absolute(&chosen).unwrap_or(chosen)
        };
        if let Some(error) = output_conflict(&paths, &output, &self.language_pack) {
            return self.system_box("NDR", &error, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
        }
        let family = archive::output_family(&output);
        if matches!(kind, ArchiveKind::Create | ArchiveKind::Zip) {
            if family.is_empty() {
                return self.run_archive_task(kind, paths, output, choice, true);
            }
            let mut preview = family
                .iter()
                .take(8)
                .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .collect::<Vec<_>>()
                .join("\r\n");
            if family.len() > 8 {
                preview += &super::file_commands::operation_format(
                    &self.language_pack,
                    "NDR.OP_ARCHIVE_MORE",
                    "\r\nand {0} more",
                    &[&n0(family.len() - 8)],
                );
            }
            let text = super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_ARCHIVE_REPLACE_SET",
                "Replace the {0} existing archive files with the new result?\r\n\r\n{1}",
                &[&n0(family.len()), &preview],
            );
            let caption = self
                .language_pack
                .text("NDR.OP_ARCHIVE_REPLACE_ARCHIVE", "Replace archive");
            return self.system_box(
                &caption,
                &text,
                MB_YESNO | MB_ICONEXCLAMATION,
                move |app, answer, _| {
                    if answer == IDYES {
                        app.run_archive_task(kind, paths, output, choice, false);
                    }
                },
            );
        }
        // Add: checks the format, solid mode, split size and read-only state.
        let exists = output.is_file();
        let target_format = archive::archive_format(&output);
        if !target_format
            .as_deref()
            .is_some_and(|f| f.eq_ignore_ascii_case(&extension))
        {
            let shown = target_format
                .unwrap_or_else(|| self.language_pack.text("NDR.OP_ARCHIVE_UNKNOWN", "unknown"));
            return self.warn_operation(&super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_ARCHIVE_WRONG_FORMAT",
                "The target file format ({0}) differs from the selected format (.{1}).",
                &[&shown, &extension],
            ));
        }
        if !exists && !family.is_empty() {
            return self.warn_operation(&self.language_pack.text("NDR.OP_ARCHIVE_ITEMS_CANNOT_BE_ADDED_TO_AN_INCOMPLETE_ARCHIVE_SET", "Items cannot be added to an incomplete archive set. Choose an archive with all of its volumes."));
        }
        let mut choice = choice;
        if exists && family.len() > 1 {
            // C# multi-volume update: bundled 7-Zip only (7z, zip). Split size = chosen value, otherwise the largest volume (rounded down to MiB).
            if !matches!(extension.as_str(), "7z" | "zip") {
                return self.warn_operation(&super::file_commands::operation_format(&self.language_pack, "NDR.OP_ARCHIVE_EXTERNAL_VOLUME", "Updating this split .{0} archive is not supported. Use the built-in ZIP or 7z support to create a new split archive instead.", &[&extension]));
            }
            if choice.volume.is_none() {
                let largest = family
                    .iter()
                    .filter_map(|p| std::fs::metadata(p).ok())
                    .map(|m| m.len())
                    .max()
                    .unwrap_or(0);
                const MIB: u64 = 1024 * 1024;
                choice.volume = (largest > 0).then(|| (largest / MIB).max(1) * MIB);
            }
            if choice.volume.is_none() {
                return self.warn_operation(&self.language_pack.text("NDR.OP_ARCHIVE_THE_EXISTING_VOLUME_SIZE_COULD_NOT_BE_DETERMINED_CHOOSE", "The existing volume size could not be determined. Choose a new volume size in the add-to-archive window."));
            }
        } else if exists && choice.volume.is_some() {
            return self.warn_operation(&self.language_pack.text(
                "NDR.OP_ARCHIVE_A_VOLUME_SIZE_CANNOT_BE_USED_WHEN_ADDING_TO",
                "A volume size cannot be used when adding to an existing archive.",
            ));
        }
        if exists && std::fs::metadata(&output).is_ok_and(|m| m.permissions().readonly()) {
            let name = output
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            return self.warn_operation(&super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_ARCHIVE_READ_ONLY",
                "The existing archive is read-only: {0}",
                &[&name],
            ));
        }
        if kind == ArchiveKind::Move {
            let caption = self.language_pack.text(
                "NDR.OP_ARCHIVE_MOVE_AFTER_ARCHIVING",
                "Move after archiving",
            );
            let text = if self.settings.flag("UseRecycleBin", true) {
                self.language_pack.text(
                    "NDR.OP_ARCHIVE_MOVE_THE_ORIGINALS_TO_THE_RECYCLE_BIN_AFTER_CREATING",
                    "Move the originals to the Recycle Bin after creating the archive?",
                )
            } else {
                self.catalog(
                    "NDR.OP_ARCHIVE_MOVE_THE_ORIGINALS_PERMANENTLY_AFTER_CREATING",
                    "아카이브를 만든 뒤 원본을 영구 삭제할까요?",
                    "Permanently delete the originals after creating the archive?",
                )
            };
            return self.system_box(
                &caption,
                &text,
                MB_YESNO | MB_ICONEXCLAMATION,
                move |app, answer, _| {
                    if answer == IDYES {
                        app.run_archive_task(kind, paths, output, choice, false);
                    }
                },
            );
        }
        self.run_archive_task(kind, paths, output, choice, false);
    }

    /// Archive job (ordinary job window). When done the status bar shows the result text (ArchiveStatus).
    fn run_archive_task(
        &mut self,
        kind: ArchiveKind,
        paths: Vec<PathBuf>,
        output: PathBuf,
        choice: ArchiveChoice,
        fresh_output: bool,
    ) {
        let options = ndr::commands::ArchiveOptions {
            extension: choice.format.extension.clone(),
            level: choice.level,
            password: choice.password.clone(),
            volume_bytes: choice.volume,
            recursive: choice.recursive,
            append: matches!(kind, ArchiveKind::Add | ArchiveKind::Move),
        };
        let name = output
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let upper = choice.format.extension.to_uppercase();
        let count = n0(paths.len());
        let done = match kind {
            ArchiveKind::Create => super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_ARCHIVE_CREATED_THE_0_ARCHIVE",
                "Created the {0} archive.",
                &[&upper],
            ),
            ArchiveKind::Zip => super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_ARCHIVE_CREATED_THE_ZIP_FILE_0",
                "Created the ZIP file: {0}",
                &[&name],
            ),
            _ => super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_ARCHIVE_ADDED_0_ITEMS_TO_1",
                "Added {0} items to {1}.",
                &[&count, &name],
            ),
        };
        let title = match kind {
            ArchiveKind::Create => super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_ARCHIVE_CREATE_0_ARCHIVE",
                "Create {0} archive",
                &[&upper],
            ),
            ArchiveKind::Zip => self
                .language_pack
                .text("NDR.OP_ARCHIVE_CREATE_ZIP_ARCHIVE", "Create ZIP archive"),
            ArchiveKind::Add => self
                .language_pack
                .text("NDR.OP_ARCHIVE_ADD_TO_ARCHIVE", "Add to archive"),
            ArchiveKind::Move => self
                .language_pack
                .text("NDR.OP_ARCHIVE_MOVE_TO_ARCHIVE", "Move to archive"),
        };
        let tx = self.async_tx.clone();
        let moving = kind == ArchiveKind::Move;
        let recycle = moving && self.settings.flag("UseRecycleBin", true);
        let permanent_move = moving && !recycle;
        let stopped = super::file_commands::operation_format(
            &self.language_pack,
            "NDR.OP_ARCHIVE_THE_ARCHIVE_WAS_CREATED_BUT_DELETING_THE_ORIGINALS_STOPPED",
            "The archive was created but deleting the originals stopped: {0}",
            &[&name],
        );
        let focus_output = output.clone();
        let rebuild = options.append && archive::output_family(&output).len() > 1;
        // Only fresh single-volume ZIP/7z creation has the narrowly
        // verified copy-sharing contract for creation. Volume updates
        // and archive moves retain exclusive admission.
        let copy_scope = if fresh_output
            && matches!(kind, ArchiveKind::Create | ArchiveKind::Zip)
            && !self.exclusive_io_busy()
            && !options.append
            && options.volume_bytes.is_none()
            && matches!(options.extension.as_str(), "zip" | "7z")
        {
            archive_concurrency::ArchiveCopyScope::for_create(&paths, &output, &self.resources)
        } else {
            None
        };
        // Creation uses the bundled engine's cancellable progress task.
        // Progress window: like the original TfProgress, lFrom = source folder, lTo = archive folder, lFileName = file 7-Zip is adding, bar = 7-Zip percentage.
        // Fixed: previously only "preparing the job" showed until 7-Zip finished and the bar did not move.
        let source_folder = paths
            .first()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let total_bytes = super::file_operation::flat_totals(&paths)
            .map(|t| t.1)
            .filter(|b| *b > 0)
            .unwrap_or(100);
        let progress_info = super::file_operation::ProgressInfo {
            from: Some(source_folder.to_string_lossy().into_owned()),
            to: output.parent().map(|p| p.to_string_lossy().into_owned()),
            total_bytes: Some(total_bytes),
            prefer_bytes: true,
            caption: Some(
                self.language_pack
                    .text("RES.COMPRESSING", "Adding to the archive..."),
            ),
            ..Default::default()
        };
        let work_language = self.language_pack.clone();
        let work = move |events: Sender<Event>, cancel: Arc<AtomicBool>| -> Result<(), String> {
            let sink: archive::ProgressSink = {
                let events = events.clone();
                let last = std::sync::Mutex::new(String::new());
                let base = source_folder.clone();
                Arc::new(move |percent: u8, name: &str| {
                    let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
                    if !name.is_empty() {
                        *last = name.to_owned();
                    }
                    let path = if last.is_empty() {
                        base.clone()
                    } else {
                        base.join(last.as_str())
                    };
                    let _ = events.send(Event::Progress {
                        path,
                        bytes: total_bytes.saturating_mul(percent as u64) / 100,
                        files: 0,
                    });
                })
            };
            let item_count = paths.len() as u64;
            if rebuild {
                // C# "prepare existing split archive": extract everything into a hidden work folder, overlay the chosen items, then rebuild with the same split size.
                let result = rebuild_multivolume(
                    &work_language,
                    &paths,
                    &output,
                    &options,
                    &events,
                    &cancel,
                    permanent_move,
                );
                result?;
            } else if permanent_move {
                archive::create_with_progress_for_move(
                    &paths,
                    &output,
                    &options,
                    &cancel,
                    Some(sink),
                )?;
            } else {
                archive::create_with_progress(&paths, &output, &options, &cancel, Some(sink))?;
            }
            if recycle {
                let deleted = super::commands::run_nested(
                    Operation::Delete {
                        sources: paths,
                        recycle: true,
                    },
                    &events,
                    &cancel,
                );
                if cancel.load(Ordering::Relaxed) {
                    let _ = tx.send(AsyncResult::ArchiveStatus(stopped));
                    return Ok(());
                }
                deleted?;
            }
            let _ = events.send(Event::Progress {
                path: output.clone(),
                bytes: 0,
                files: item_count,
            });
            let _ = tx.send(AsyncResult::ArchiveStatus(done));
            Ok(())
        };
        let started =
            self.start_scoped_archive_progress_task(title, progress_info, copy_scope, work);
        if started {
            if let Some(job) = self.job.as_mut() {
                job.custom_status = true;
                job.chime = kind == ArchiveKind::Create;
            }
            // After creating, put the cursor on the new archive (user request), in a pane that shows that folder (current pane first).
            let key = |p: &Path| {
                p.to_string_lossy()
                    .trim_end_matches(['\\', '/'])
                    .to_lowercase()
            };
            let folder = focus_output.parent().map(key);
            let shows = |i: usize| {
                folder
                    .as_ref()
                    .is_some_and(|f| key(&self.panes[i].path) == *f)
            };
            let pane = if shows(self.active) {
                self.active
            } else {
                (0..2).find(|&i| shows(i)).unwrap_or(self.active)
            };
            if let Some(job) = self.job.as_mut() {
                job.archive_focus = Some((pane, focus_output));
            }
        }
    }

    /// Report an unsupported format without attempting a program launch.
    pub(super) fn warn_unsupported_archive(&mut self, archive_path: PathBuf) {
        let extension = archive_path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        self.warn_operation(&super::file_commands::operation_format(
            &self.language_pack,
            "NDR.OP_ARCHIVE_CANNOT_OPEN_FORMAT",
            "The {0} format cannot be opened.",
            &[&extension],
        ));
    }

    /// C# ExtractArchiveAsync.
    pub(super) fn extract_command(&mut self, mode: ExtractMode) {
        let i = self.active;
        let in_archive = self.panes[i].archive.clone();
        if mode == ExtractMode::Each && !self.archive_selection_state(i).1 {
            return;
        }
        if in_archive.is_some() && mode == ExtractMode::CurrentFolder {
            return;
        }
        // Alt+Q means automatic extraction of the complete archive.
        // Inside an archive use its containing file, not virtual member
        // rows. The old early return made the chord silently do nothing.
        if mode == ExtractMode::Auto {
            if let Some(location) = in_archive.as_ref() {
                let file = archive::first_volume_path(&location.file);
                let parent = file.parent().map(Path::to_path_buf).unwrap_or_default();
                // A nested archive is staged in the preview cache.
                // Extract beside the original local folder, not into a
                // disposable cache directory.
                let base = if parent == self.panes[i].path {
                    parent
                } else {
                    self.panes[i].path.clone()
                };
                return self.run_extract(
                    vec![file],
                    Vec::new(),
                    location.password.clone(),
                    base,
                    mode,
                );
            }
        }
        // Same-location watcher/drive refresh leaves the old rows visible
        // and preserves the selected paths. Auto Extract is a read-only
        // operation on those explicit archive paths, so it need not lose
        // the shortcut during this brief refresh. The extraction worker
        // reopens and validates the archive; a missing/invalid archive is
        // reported normally. Never read stale rows from a different folder,
        // remote location, or encrypted/virtual listing.
        let pane = &self.panes[i];
        let same_local_relist = mode == ExtractMode::Auto
            && pane.loading
            && pane.archive.is_none()
            && pane.remote.is_none()
            && pane.vault.is_none()
            && pane.listed.as_deref() == Some(location_key(pane).as_str());
        let selected = if same_local_relist {
            self.displayed_target_entries(i)
        } else {
            self.target_entries(i)
        };
        let command_folder = self.command_directory(i);
        let archives: Vec<PathBuf> = match &in_archive {
            Some(location) => vec![archive::first_volume_path(&location.file)],
            None => {
                let mut list: Vec<PathBuf> = vec![];
                for entry in selected.iter().filter(|e| !e.is_dir) {
                    let selected_path = if self.panes[i].vault.is_some() {
                        command_folder.join(&entry.name)
                    } else {
                        entry.path.to_path_buf()
                    };
                    if archive::archive_format(&selected_path).is_none() {
                        continue;
                    }
                    let first = archive::first_volume_path(&selected_path);
                    if !list.iter().any(|p| {
                        ndr::names::equals_ignore_case(
                            &p.to_string_lossy(),
                            &first.to_string_lossy(),
                        )
                    }) {
                        list.push(first);
                    }
                }
                list
            }
        };
        if archives.is_empty() {
            return self.warn_operation(&self.language_pack.text(
                "NDR.OP_ARCHIVE_SELECT_AN_ARCHIVE_OR_OPEN_ONE_FIRST",
                "Select an archive or open one first.",
            ));
        }
        if let Some(unsupported) = archives
            .iter()
            .find(|path| !archive::bundled_can_browse(path))
        {
            let name = unsupported
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            return self.warn_operation(&super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_ARCHIVE_UNSUPPORTED_FORMAT",
                "Unsupported archive format: {0}",
                &[&name],
            ));
        }
        if in_archive.is_some() && selected.is_empty() {
            return;
        }
        let keys: Vec<String> = if in_archive.is_some() {
            selected
                .iter()
                .map(|e| e.path.to_string_lossy().replace('\\', "/"))
                .collect()
        } else {
            vec![]
        };
        let password = in_archive
            .as_ref()
            .map(|l| l.password.clone())
            .unwrap_or_default();
        let parent = archives[0]
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        if mode == ExtractMode::Selected || in_archive.is_some() {
            let other = &self.panes[1 - i];
            let initial = if other.archive.is_none() {
                self.command_directory(1 - i)
            } else {
                parent
            };
            let current = self.command_directory(i);
            return self.select_destination(
                super::destination_dialog::DestinationPurpose::Extract,
                initial,
                Some(current),
                move |app, base| {
                    app.run_extract(archives, keys, password, base, mode);
                },
            );
        }
        self.run_extract(archives, keys, password, parent, mode);
    }

    /// Copies archive items to that folder (archive side of C# CopyToOtherAsync and CopyMoveToFolderAsync).
    pub(super) fn extract_keys_to(
        &mut self,
        pane: usize,
        keys: Vec<PathBuf>,
        destination: PathBuf,
    ) {
        let Some(location) = self.panes[pane].archive.clone() else {
            return;
        };
        let keys = keys
            .into_iter()
            .map(|k| k.to_string_lossy().replace('\\', "/"))
            .collect();
        self.run_extract(
            vec![archive::first_volume_path(&location.file)],
            keys,
            location.password,
            destination,
            ExtractMode::Selected,
        );
    }

    fn run_extract(
        &mut self,
        archives: Vec<PathBuf>,
        keys: Vec<String>,
        password: String,
        base: PathBuf,
        mode: ExtractMode,
    ) {
        if let Some(unsupported) = archives
            .iter()
            .find(|path| !archive::bundled_can_browse(path))
        {
            let name = unsupported
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            return self.warn_operation(&super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_ARCHIVE_UNSUPPORTED_FORMAT",
                "Unsupported archive format: {0}",
                &[&name],
            ));
        }
        self.remember_destination(&base);
        let tx = self.async_tx.clone();
        let done = super::file_commands::operation_format(
            &self.language_pack,
            "NDR.OP_ARCHIVE_EXTRACTED_TO",
            "Extracted to {0}",
            &[&base.display()],
        );
        let title = self.language_pack.text("NDR.OP_ARCHIVE_EXTRACT", "Extract");
        // Reserve the output parent as well for existing-folder merges:
        // the engine's staging and rollback directories are siblings of
        // base, not necessarily children. Auto may choose either layout.
        let may_merge = !matches!(mode, ExtractMode::NewFolder | ExtractMode::Each);
        let copy_scope = if !self.exclusive_io_busy() {
            archive_concurrency::ArchiveCopyScope::for_extract(
                &archives,
                &base,
                &self.resources,
                may_merge,
            )
        } else {
            None
        };
        // C# RunArchiveExtractionWithProgress: the built-in path is FileOperationProgressWindow.Run (source = archive, destination, pausable),
        // Bundled decoding uses the progress task.
        let progress = super::file_operation::ProgressInfo {
            from: archives.first().map(|a| a.to_string_lossy().into_owned()),
            to: Some(base.to_string_lossy().into_owned()),
            caption: Some(self.language_pack.text("RES.EXTRACTING", "Extracting...")),
            prefer_bytes: true,
            ..Default::default()
        };
        let language = self.language_pack.clone();
        let work = move |events: Sender<Event>, cancel: Arc<AtomicBool>| -> Result<(), String> {
            let password = (!password.is_empty()).then_some(password);
            for archive_path in &archives {
                let mut conflicts = |source: &Path, target: &Path| {
                    super::commands::ask_conflict(&events, &cancel, source, target)
                };
                let mut passwords = |archive: &Path, _: Option<&str>| {
                    super::commands::ask_password(&events, &cancel, archive)
                };
                let mut destination = base.clone();
                let mut known = password.clone();
                let mut prepared = None;
                let mut new_destination = false;
                match mode {
                    ExtractMode::NewFolder => {
                        destination = archive::available_extract_folder(
                            &base,
                            &archive::extract_folder_name(archive_path),
                        )?;
                        new_destination = true;
                    }
                    ExtractMode::Each => {
                        let name = archive::base_name(archive_path);
                        destination = archive::available_extract_folder(&base, &name)?;
                        new_destination = true;
                    }
                    ExtractMode::Auto => {
                        let single = match archive::prepare_extraction(
                            archive_path,
                            known.as_deref(),
                            &cancel,
                            &mut passwords,
                            Some(&language),
                        ) {
                            Ok(plan) => {
                                known = plan.password().map(str::to_owned);
                                let single = plan.single_root_folder();
                                prepared = Some(plan);
                                single
                            }
                            Err(error) if error == "Archive password request cancelled" => {
                                return Ok(());
                            }
                            Err(_) => false,
                        };
                        if !single {
                            destination = archive::available_extract_folder(
                                &base,
                                &archive::extract_folder_name(archive_path),
                            )?;
                            new_destination = true;
                        }
                    }
                    _ => std::fs::create_dir_all(&base).map_err(|e| e.to_string())?,
                }
                // Progress window: bar = extracted items / total (known after reading the listing), lFileName = item just extracted, lTo = its folder.
                // Fixed: previously only the archive name showed and the bar did not move.
                let mut announced = None;
                let engine_bytes = std::cell::Cell::new(None::<u64>);
                let _ = events.send(Event::Totals {
                    files: None,
                    bytes: Some(0),
                });
                // Original 0x439593: when the next volume is missing, ask with ARC_CHANGEVOL and retry on OK (cancel ends with that error).
                loop {
                    let plan = match prepared.take() {
                        Some(plan) => Ok(plan),
                        None => archive::prepare_extraction(
                            archive_path,
                            known.as_deref(),
                            &cancel,
                            &mut passwords,
                            Some(&language),
                        ),
                    };
                    let outcome = plan.and_then(|plan| {
                        known = plan.password().map(str::to_owned);
                        archive::extract_prepared_with_locale(
                            plan,
                            &destination,
                            &keys,
                            &cancel,
                            &mut conflicts,
                            &mut passwords,
                            &mut |done, total, key| {
                                if announced != Some(total) {
                                    announced = Some(total);
                                    let _ = events.send(Event::Totals {
                                        files: Some(total as u64),
                                        bytes: None,
                                    });
                                }
                                let bytes = if done == total && total > 0 {
                                    engine_bytes.get().unwrap_or(0)
                                } else {
                                    0
                                };
                                let _ = events.send(Event::Progress {
                                    path: destination.join(key.replace('/', "\\")),
                                    bytes,
                                    files: done as u64,
                                });
                            },
                            &mut |percent, total_bytes, key| {
                                if engine_bytes.get() != total_bytes {
                                    engine_bytes.set(total_bytes);
                                    let _ = events.send(Event::Totals {
                                        files: None,
                                        bytes: Some(total_bytes.unwrap_or(0)),
                                    });
                                }
                                if let Some(bytes) = total_bytes {
                                    // Engine percentage is an estimate of
                                    // unpacked bytes, not a completed file count.
                                    let done = (bytes as u128 * percent as u128 / 100) as u64;
                                    let _ = events.send(Event::Progress {
                                        path: destination.join(key.replace('/', "\\")),
                                        bytes: done,
                                        files: 0,
                                    });
                                }
                            },
                            new_destination,
                            Some(&language),
                        )
                    });
                    match outcome {
                        Err(error) if !cancel.load(Ordering::Relaxed) => {
                            if let Some(volume) = archive::missing_volume(&error) {
                                if super::commands::ask_change_volume(&events, &cancel, &volume) {
                                    continue;
                                }
                            }
                            return Err(error);
                        }
                        outcome => {
                            outcome?;
                            break;
                        }
                    }
                }
            }
            let _ = tx.send(AsyncResult::ArchiveStatus(done));
            Ok(())
        };
        let started = self.start_scoped_archive_progress_task(title, progress, copy_scope, work);
        if started {
            if let Some(job) = self.job.as_mut() {
                job.custom_status = true;
            }
        }
    }

    /// C# ShowArchivePropertiesAsync: text window "Archive Properties".
    pub(super) fn archive_properties_command(&mut self) {
        let i = self.active;
        let archive_path = match &self.panes[i].archive {
            Some(location) => Some(location.file.clone()),
            None => self
                .command_targets(i)
                .into_iter()
                .find(|path| archive::archive_format(path).is_some()),
        };
        let Some(archive_path) = archive_path else {
            return self.warn_operation(&self.language_pack.text(
                "NDR.OP_ARCHIVE_OPEN_OR_SELECT_AN_ARCHIVE_TO_SEE_ITS_PROPERTIES",
                "Open or select an archive to see its properties.",
            ));
        };
        let ko = self.language == "ko";
        let unit = self.settings.text("SizeUnit", "Auto");
        let thousands = self.settings.flag("UseThousandsSeparator", true);
        let (date_format, time_format) = (
            self.settings.text("DateFormat", "yyyy-MM-dd"),
            self.settings.text("TimeFormat", "HH:mm"),
        );
        let password = self.panes[i]
            .archive
            .as_ref()
            .map(|l| l.password.clone())
            .filter(|p| !p.is_empty());
        let title = self
            .language_pack
            .text("NDR.OP_ARCHIVE_ARCHIVE_PROPERTIES", "Archive properties");
        let language = self.language_pack.clone();
        let tx = self.async_tx.clone();
        thread::spawn(move || {
            let outcome = (|| -> Result<String, String> {
                let metadata = std::fs::metadata(&archive_path).map_err(|e| e.to_string())?;
                let entries = archive::list(&archive_path, password.as_deref())?;
                let (files, folders, bytes) = archive::summary(&entries);
                let format = archive::archive_format(&archive_path)
                    .map(|f| f.to_uppercase())
                    .unwrap_or_else(|| language.text("NDR.OP_ARCHIVE_UNKNOWN", "unknown"));
                let modified = ndr::listing::date_text(
                    metadata.modified().ok(),
                    &date_format,
                    &time_format,
                    false,
                    ko,
                    std::time::SystemTime::now(),
                );
                let name = archive_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let size = |b: u64| ndr::parity::format_size(b, &unit, thousands);
                let lines = [
                    super::file_commands::operation_format(
                        &language,
                        "NDR.OP_ARCHIVE_PROP_FILE",
                        "File: {0}",
                        &[&name],
                    ),
                    super::file_commands::operation_format(
                        &language,
                        "NDR.OP_ARCHIVE_PROP_FORMAT",
                        "Format: {0}",
                        &[&format],
                    ),
                    super::file_commands::operation_format(
                        &language,
                        "NDR.OP_ARCHIVE_PROP_SIZE",
                        "Size: {0}",
                        &[&size(metadata.len())],
                    ),
                    super::file_commands::operation_format(
                        &language,
                        "NDR.OP_ARCHIVE_PROP_MODIFIED",
                        "Modified: {0}",
                        &[&modified],
                    ),
                    super::file_commands::operation_format(
                        &language,
                        "NDR.OP_ARCHIVE_PROP_FILES",
                        "File entries: {0}",
                        &[&n0(files)],
                    ),
                    super::file_commands::operation_format(
                        &language,
                        "NDR.OP_ARCHIVE_PROP_FOLDERS",
                        "Folder entries: {0}",
                        &[&n0(folders)],
                    ),
                    super::file_commands::operation_format(
                        &language,
                        "NDR.OP_ARCHIVE_PROP_UNPACKED",
                        "Extracted size: {0}",
                        &[&size(bytes)],
                    ),
                ];
                Ok(lines.join("\r\n"))
            })();
            let _ = tx.send(match outcome {
                Ok(text) => AsyncResult::Text { title, text },
                Err(error) => AsyncResult::Warning(error),
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "owned actual ordinary-disk archive plus copy scheduling and alias checks"]
    fn archive_and_independent_copy_actual_contract() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        use std::fs;
        let root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!(
                "ndr-archive-copy-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        fs::create_dir(&root).unwrap();
        let _cleanup = Cleanup(root.clone());
        let input = root.join("archive-input");
        let output_dir = root.join("archive-output");
        let copy_in = root.join("copy-input");
        let copy_out = root.join("copy-output");
        for folder in [&input, &output_dir, &copy_in, &copy_out] {
            fs::create_dir(folder).unwrap();
        }
        let archive_source = input.join("archive-data.bin");
        let archive_output = output_dir.join("created.zip");
        let source = copy_in.join("copy-data.bin");
        let payload: Vec<u8> = (0..8 * 1024 * 1024usize)
            .map(|i| ((i * 31) ^ (i >> 12)) as u8)
            .collect();
        fs::write(&archive_source, &payload).unwrap();
        fs::write(&source, b"independent payload").unwrap();
        let ctx = egui::Context::default();
        let mut app = App::from_context(
            &ctx,
            Options {
                profile: Some(root.join("profile")),
                left: Some(output_dir.clone()),
                right: Some(copy_out.clone()),
                language: Some("en".into()),
                ..Default::default()
            },
        );
        app.settings
            .values
            .insert("PlayCompletionSound".into(), serde_json::Value::Bool(false));
        let wait = |app: &mut App, done: &dyn Fn(&App) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !done(app) {
                assert!(Instant::now() < deadline, "job timeout: {}", app.status);
                app.poll(&ctx);
                thread::sleep(Duration::from_millis(5));
            }
        };
        wait(&mut app, &|a| a.panes.iter().all(|p| !p.loading));
        let scope = archive_concurrency::ArchiveCopyScope::for_create(
            &[archive_source.clone()],
            &archive_output,
            &app.resources,
        )
        .expect("ordinary direct-volume fixture");
        let copy = |sources: Vec<PathBuf>, destination: PathBuf, moving: bool| Operation::Copy {
            sources,
            destination,
            move_files: moving,
        };
        let request = || copy(vec![source.clone()], copy_out.clone(), false);
        assert!(scope.allows_copy(&request(), true));
        let moving = || copy(vec![source.clone()], copy_out.clone(), true);
        let deleting = |sources: Vec<PathBuf>| Operation::Delete {
            sources,
            recycle: false,
        };
        assert!(scope.allows_operation(&moving(), true));
        assert!(scope.allows_operation(&deleting(vec![source.clone()]), true));
        assert!(!scope.allows_operation(
            &Operation::Delete {
                sources: vec![source.clone()],
                recycle: true
            },
            true
        ));
        assert!(!scope.allows_operation(&deleting(vec![archive_source.clone()]), true));
        assert!(!scope.allows_operation(&deleting(vec![copy_in.clone()]), true));
        assert!(
            !scope.allows_operation(&copy(vec![copy_in.clone()], copy_out.clone(), true), true)
        );
        assert!(!scope.allows_operation(&deleting(vec![source.clone(), source.clone()]), true));
        let alias_file = copy_in.join("hardlink-to-archive.bin");
        fs::hard_link(&archive_source, &alias_file).unwrap();
        assert!(!scope.allows_operation(&deleting(vec![alias_file.clone()]), true));
        assert!(!scope.allows_operation(
            &copy(vec![alias_file.clone()], copy_out.clone(), true),
            true
        ));
        fs::remove_file(&alias_file).unwrap();
        let sidecar = copy_in.join("descript.ion");
        fs::write(&sidecar, b"copy-data.bin kept metadata").unwrap();
        assert!(!scope.allows_operation(&moving(), true));
        assert!(!scope.allows_operation(&deleting(vec![source.clone()]), true));
        fs::remove_file(sidecar).unwrap();
        // An extended-length spelling of the same physical directory
        // must not defeat the identity-based reservation.
        let alternate = fs::canonicalize(&input).unwrap();
        assert!(!scope.allows_copy(&copy(vec![source.clone()], alternate, false), true));
        for destination in [
            &input,
            &output_dir,
            &root,
            &std::env::temp_dir(),
            &app.resources,
        ] {
            assert!(
                !scope.allows_copy(
                    &copy(vec![source.clone()], destination.clone(), false),
                    true
                ),
                "{destination:?}"
            );
        }
        assert!(!scope.allows_copy(
            &copy(vec![archive_source.clone()], copy_out.clone(), false),
            true
        ));
        assert!(!scope.allows_copy(&copy(vec![source.clone()], copy_out.clone(), true), true));
        assert!(!scope.allows_copy(
            &Operation::Delete {
                sources: vec![source.clone()],
                recycle: false
            },
            true
        ));
        assert!(!scope.allows_copy(
            &copy(
                vec![source.clone(), source.clone()],
                copy_out.clone(),
                false
            ),
            true
        ));
        fs::write(copy_out.join("copy-data.bin"), b"do not overwrite").unwrap();
        assert!(!scope.allows_copy(&request(), true));
        fs::remove_file(copy_out.join("copy-data.bin")).unwrap();
        fs::write(copy_out.join("descript.dat"), b"metadata alias guard").unwrap();
        assert!(!scope.allows_copy(&request(), true));
        assert!(scope.allows_copy(&request(), false));
        fs::remove_file(copy_out.join("descript.dat")).unwrap();
        let junction = root.join("alias");
        let alias = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&input)
            .output()
            .unwrap();
        assert!(alias.status.success());
        assert!(!scope.allows_copy(&copy(vec![source.clone()], junction.clone(), false), true));
        fs::remove_dir(&junction).unwrap();
        // A changed path identity must not admit a copy against stale reservations.
        let renamed = root.join("renamed-output");
        fs::rename(&output_dir, &renamed).unwrap();
        fs::create_dir(&output_dir).unwrap();
        assert!(!scope.allows_copy(&request(), true));
        fs::remove_dir(&output_dir).unwrap();
        fs::rename(&renamed, &output_dir).unwrap();
        assert!(scope.allows_copy(&request(), true));
        // Deterministic lifecycle: keep archive work pending while the real
        // independent copy completes. Its completion must not consume the
        // archive's focus. Exercise both modeless progress areas and the
        // conservative rejection of additional/mutating jobs.
        let (release, gate) = mpsc::channel();
        let out = archive_output.clone();
        let input_file = archive_source.clone();
        let options = ndr::commands::ArchiveOptions {
            extension: "zip".into(),
            level: 2,
            password: String::new(),
            volume_bytes: None,
            recursive: true,
            append: false,
        };
        assert!(app.start_archive_progress_task(
            "Archive".into(),
            file_operation::ProgressInfo::default(),
            move |_, cancel| {
                gate.recv_timeout(Duration::from_secs(20))
                    .map_err(|e| e.to_string())?;
                archive::create_with_progress(&[input_file], &out, &options, &cancel, None)
            }
        ));
        {
            let j = app.job.as_mut().unwrap();
            j.archive_copy_scope = Some(scope);
            j.archive_focus = Some((0, archive_output.clone()));
        }
        let report = file_operation::JobReport::Transfer {
            verb: ("copy", "copy"),
            requested: 1,
            clipboard_sequence: None,
        };
        let submit = |app: &mut App, operation: Operation| {
            app.start_job(
                "Copy".into(),
                operation,
                report.clone(),
                Some(file_operation::ProgressInfo::default()),
            )
        };
        submit(&mut app, copy(vec![source.clone()], input.clone(), false));
        assert!(app.background_jobs.is_empty());
        assert!(!app.mutation_paths_available(&[source.clone()]));
        submit(&mut app, request());
        assert_eq!(app.background_jobs.len(), 1, "independent copy admitted");
        assert!(!Arc::ptr_eq(
            &app.job.as_ref().unwrap().cancel,
            &app.background_jobs[0].cancel
        ));
        assert!(!app.job.as_ref().unwrap().cancel.load(Ordering::Relaxed));
        let archive_id = egui::Id::new(("ndr-archive-progress", app.job.as_ref().unwrap().serial));
        let copy_id = egui::Id::new(("ndr-transfer-progress", app.background_jobs[0].serial));
        for _ in 0..3 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1280., 900.),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    app.file_progress_ui(ctx);
                    app.concurrent_transfers_ui(ctx);
                },
            );
        }
        let (a, b) = ctx.memory(|m| {
            (
                m.area_rect(archive_id).unwrap(),
                m.area_rect(copy_id).unwrap(),
            )
        });
        assert!(!a.intersects(b), "progress windows overlap: {a:?} {b:?}");
        submit(&mut app, copy(vec![source.clone()], copy_out.clone(), true));
        assert_eq!(app.background_jobs.len(), 1);
        wait(&mut app, &|a| a.background_jobs.is_empty());
        assert!(!app.job.as_ref().unwrap().finished);
        assert_eq!(
            app.job.as_ref().unwrap().archive_focus,
            Some((0, archive_output.clone()))
        );
        assert_eq!(
            fs::read(copy_out.join("copy-data.bin")).unwrap(),
            b"independent payload"
        );
        // The same real archive worker is still held at its start gate.
        // Run a native move via the ordinary transfer entry point, then
        // verify a permanent delete through its actual confirmation flow.
        let moving_file = copy_in.join("move-data.bin");
        fs::write(&moving_file, b"move payload").unwrap();
        app.local_transfer_native(
            vec![moving_file.clone()],
            copy_out.clone(),
            true,
            file_operation::TransferKind::OtherPane,
            None,
        );
        assert_eq!(app.background_jobs.len(), 1);
        wait(&mut app, &|a| a.background_jobs.is_empty());
        assert!(!moving_file.exists());
        assert_eq!(
            fs::read(copy_out.join("move-data.bin")).unwrap(),
            b"move payload"
        );
        assert!(!app.job.as_ref().unwrap().finished);
        let deleting_file = copy_in.join("delete-data.bin");
        fs::write(&deleting_file, b"delete payload").unwrap();
        app.request_delete_paths(vec![archive_source.clone()], false, None);
        assert!(app.original_dialogs.is_empty());
        app.request_delete_paths(vec![deleting_file.clone()], true, None);
        assert!(app.original_dialogs.is_empty());
        app.request_delete_paths(vec![deleting_file.clone()], false, None);
        assert!(matches!(
            app.original_dialogs.last().map(|d| &d.kind),
            Some(DialogKind::DeleteWarning { .. })
        ));
        app.answer_dialog(
            DialogResult::DeleteWarning(super::super::original_dialogs::DeleteWarningChoice::No),
            &ctx,
        );
        assert!(deleting_file.is_file());
        app.request_delete_paths(vec![deleting_file.clone()], false, None);
        app.answer_dialog(
            DialogResult::DeleteWarning(super::super::original_dialogs::DeleteWarningChoice::Yes),
            &ctx,
        );
        assert!(app.delete_preparation.is_some());
        assert!(!app.delete_paths_available(&[source.clone()], false));
        wait(&mut app, &|a| {
            a.delete_preparation.is_none() && a.background_jobs.is_empty()
        });
        assert!(!deleting_file.exists());
        assert!(!app.job.as_ref().unwrap().finished);
        // Protected-item approval remains mandatory, and declining it
        // leaves the file untouched even during another archive worker.
        let protected = copy_in.join("protected.bin");
        fs::write(&protected, b"protected payload").unwrap();
        native::set_attributes(&protected, true, false).unwrap();
        for approve in [false, true] {
            app.request_delete_paths(vec![protected.clone()], false, None);
            assert!(matches!(
                app.original_dialogs.last().map(|d| &d.kind),
                Some(DialogKind::DeleteWarning { .. })
            ));
            app.answer_dialog(
                DialogResult::DeleteWarning(
                    super::super::original_dialogs::DeleteWarningChoice::Yes,
                ),
                &ctx,
            );
            wait(&mut app, &|a| {
                a.original_dialogs
                    .last()
                    .is_some_and(|d| matches!(d.kind, DialogKind::DeleteConfirm { .. }))
            });
            assert_eq!(fs::read(&protected).unwrap(), b"protected payload");
            app.answer_dialog(
                DialogResult::DeleteConfirm(if approve {
                    super::super::original_dialogs::DeleteConfirmChoice::Yes
                } else {
                    super::super::original_dialogs::DeleteConfirmChoice::No
                }),
                &ctx,
            );
            wait(&mut app, &|a| {
                a.delete_preparation.is_none() && a.background_jobs.is_empty()
            });
            assert_eq!(protected.exists(), !approve);
        }
        assert_eq!(fs::read(&archive_source).unwrap(), payload);
        assert_eq!(
            app.job.as_ref().unwrap().archive_focus,
            Some((0, archive_output.clone()))
        );
        release.send(()).unwrap();
        wait(&mut app, &|a| {
            a.job.as_ref().is_some_and(|j| j.finished) && a.panes.iter().all(|p| !p.loading)
        });
        assert!(app.job.as_ref().unwrap().errors.is_empty());
        assert!(app.job.as_ref().unwrap().archive_focus.is_none());
        assert_eq!(
            app.panes[0].entries[app.panes[0].cursor].name,
            "created.zip"
        );
        assert_eq!(fs::read(&archive_source).unwrap(), payload);
        assert_eq!(
            archive::list(&archive_output, None)
                .unwrap()
                .iter()
                .filter(|e| !e.is_dir)
                .count(),
            1
        );
        // Production wiring: fresh ZIP and 7z creation through the
        // actual form launch must carry the same guard. Verify the
        // decompressed bytes, not just the member names.
        for extension in ["zip", "7z"] {
            let second = output_dir.join(format!("second.{extension}"));
            fs::remove_file(copy_out.join("copy-data.bin")).unwrap();
            let format = app
                .archive_formats(false)
                .into_iter()
                .find(|f| f.extension == extension)
                .unwrap();
            app.run_archive_task(
                ArchiveKind::Create,
                vec![archive_source.clone()],
                second.clone(),
                ArchiveChoice {
                    format,
                    format_index: 0,
                    preset: 1,
                    level: 2,
                    password: String::new(),
                    volume: None,
                    recursive: true,
                    output: Some(second.clone()),
                },
                true,
            );
            assert!(app.job.as_ref().unwrap().archive_copy_scope.is_some());
            submit(&mut app, request());
            assert_eq!(app.background_jobs.len(), 1);
            wait(&mut app, &|a| {
                a.job.as_ref().is_some_and(|j| j.finished)
                    && a.background_jobs.is_empty()
                    && a.panes.iter().all(|p| !p.loading)
            });
            assert!(app.job.as_ref().unwrap().errors.is_empty());
            let restored = root.join(format!("restored-{extension}"));
            archive::extract(&second, &restored, None, &AtomicBool::new(false)).unwrap();
            assert_eq!(
                fs::read(restored.join("archive-data.bin")).unwrap(),
                payload
            );
            assert_eq!(
                fs::read(copy_out.join("copy-data.bin")).unwrap(),
                b"independent payload"
            );
            assert_eq!(fs::read(&source).unwrap(), b"independent payload");
            assert_eq!(fs::read(&archive_source).unwrap(), payload);
        }
        // An existing output family stays exclusive even if it is otherwise
        // in an ordinary folder. A cancelled archive must not consume a
        // concurrent copy's flag or publish its own output.
        let cancelled_output = output_dir.join("cancelled.zip");
        fs::remove_file(copy_out.join("copy-data.bin")).unwrap();
        let scope = archive_concurrency::ArchiveCopyScope::for_create(
            &[archive_source.clone()],
            &cancelled_output,
            &app.resources,
        )
        .unwrap();
        let (release, gate) = mpsc::channel();
        let out = cancelled_output.clone();
        let input_file = archive_source.clone();
        let options = ndr::commands::ArchiveOptions {
            extension: "zip".into(),
            level: 2,
            password: String::new(),
            volume_bytes: None,
            recursive: true,
            append: false,
        };
        assert!(app.start_archive_progress_task(
            "Cancelled archive".into(),
            file_operation::ProgressInfo::default(),
            move |_, cancel| {
                gate.recv_timeout(Duration::from_secs(20))
                    .map_err(|e| e.to_string())?;
                archive::create_with_progress(&[input_file], &out, &options, &cancel, None)
            }
        ));
        app.job.as_mut().unwrap().archive_copy_scope = Some(scope);
        submit(&mut app, request());
        assert_eq!(app.background_jobs.len(), 1);
        let archive_cancel = app.job.as_ref().unwrap().cancel.clone();
        let copy_cancel = app.background_jobs[0].cancel.clone();
        let archive_id = egui::Id::new(("ndr-archive-progress", app.job.as_ref().unwrap().serial));
        let frame = |app: &mut App, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1280., 900.),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    app.file_progress_ui(ctx);
                    app.concurrent_transfers_ui(ctx);
                },
            )
        };
        for _ in 0..2 {
            let _ = frame(&mut app, vec![]);
        }
        let area = ctx.memory(|m| m.area_rect(archive_id)).unwrap();
        let label = super::super::favorites_dialog::access_key(
            &app.language_pack
                .text("formProgress.Caption.btnCancel", "&Cancel"),
        )
        .0;
        fn text_center(shape: &egui::Shape, label: &str, area: egui::Rect) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(t)
                    if t.galley.text() == label
                        && area.contains(t.visual_bounding_rect().center()) =>
                {
                    Some(t.visual_bounding_rect().center())
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|s| text_center(s, label, area)),
                _ => None,
            }
        }
        let output = frame(&mut app, vec![]);
        let button = output
            .shapes
            .iter()
            .find_map(|s| text_center(&s.shape, &label, area))
            .unwrap();
        let click = |pressed| egui::Event::PointerButton {
            pos: button,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = frame(
            &mut app,
            vec![egui::Event::PointerMoved(button), click(true)],
        );
        let _ = frame(&mut app, vec![click(false)]);
        assert!(archive_cancel.load(Ordering::Relaxed));
        assert!(!copy_cancel.load(Ordering::Relaxed));
        release.send(()).unwrap();
        wait(&mut app, &|a| {
            a.job.as_ref().is_some_and(|j| j.finished)
                && a.background_jobs.is_empty()
                && a.panes.iter().all(|p| !p.loading)
        });
        assert!(!cancelled_output.exists());
        assert_eq!(
            fs::read(copy_out.join("copy-data.bin")).unwrap(),
            b"independent payload"
        );
        assert_eq!(fs::read(&archive_source).unwrap(), payload);
        println!(
            "ARCHIVE_COPY_CONTRACT independent=true overlap=false aliases=false focus=true separate_progress=true actual_zip_7z=true restored_bytes=true cancel_isolated=true independent_move=true permanent_delete_confirmed=true hardlink_guard=true"
        );
        drop(app);
    }

    #[test]
    #[ignore = "owned real ZIP/7z extraction with independent native file operations"]
    fn archive_extraction_peer_actual_contract() {
        use sha2::{Digest, Sha256};
        use std::fs;
        use std::io::{Read, Write};
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!(
                "ndr-extract-peer-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        fs::create_dir(&root).unwrap();
        let _cleanup = Cleanup(root.clone());
        let input = root.join("original");
        let archives = root.join("archives");
        let base = root.join("extracted");
        let peer_in = root.join("peer-in");
        let peer_out = root.join("peer-out");
        for dir in [&input, &archives, &base, &peer_in, &peer_out] {
            fs::create_dir(dir).unwrap();
        }
        let payload = input.join("payload.bin");
        let peer = peer_in.join("peer.bin");
        let mut block = vec![0u8; 1024 * 1024];
        let mut seed = 0x8a23_486fu32;
        for byte in &mut block {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *byte = seed as u8;
        }
        let write_blocks = |path: &Path, count: usize| {
            let mut file = fs::File::create(path).unwrap();
            for _ in 0..count {
                file.write_all(&block).unwrap();
            }
        };
        let verify_blocks = |path: &Path, count: usize| {
            let mut file = fs::File::open(path).unwrap();
            let mut buf = vec![0; block.len()];
            for _ in 0..count {
                file.read_exact(&mut buf).unwrap();
                assert!(buf == block, "decoded bytes differ: {path:?}");
            }
            assert_eq!(file.read(&mut buf).unwrap(), 0);
        };
        let digest = |path: &Path| {
            let mut file = fs::File::open(path).unwrap();
            let mut buf = vec![0u8; 1024 * 1024];
            let mut hash = Sha256::new();
            loop {
                let n = file.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                hash.update(&buf[..n]);
            }
            hash.finalize()
        };
        write_blocks(&payload, 256);
        write_blocks(&peer, 64);
        let expected = digest(&payload);
        let peer_expected = digest(&peer);
        let ctx = egui::Context::default();
        let mut app = App::from_context(
            &ctx,
            Options {
                profile: Some(root.join("profile")),
                left: Some(base.clone()),
                right: Some(peer_out.clone()),
                language: Some("en".into()),
                ..Default::default()
            },
        );
        app.settings
            .values
            .insert("PlayCompletionSound".into(), serde_json::Value::Bool(false));
        let wait = |app: &mut App, done: &dyn Fn(&App) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !done(app) {
                assert!(Instant::now() < deadline, "job timeout: {}", app.status);
                app.poll(&ctx);
                thread::sleep(Duration::from_millis(2));
            }
        };
        let idle = |a: &App| {
            a.job.as_ref().is_some_and(|j| j.finished)
                && a.background_jobs.is_empty()
                && a.delete_preparation.is_none()
        };
        wait(&mut app, &|a| a.panes.iter().all(|p| !p.loading));
        // Observe a real staging directory, rather than keeping an archive
        // worker at a scheduler gate. It is created by the decoding engine
        // immediately before launching 7-Zip and removed after publication.
        let staging = || {
            fs::read_dir(&base)
                .unwrap()
                .filter_map(Result::ok)
                .any(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(".ndr-batch-extract-")
                        && e.path().join("decoded").is_dir()
                })
        };
        let wait_stage = |app: &mut App| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !staging() {
                app.poll(&ctx);
                assert!(
                    !app.job.as_ref().unwrap().finished,
                    "decode ended before staging was observed"
                );
                assert!(Instant::now() < deadline, "staging timeout");
                thread::sleep(Duration::from_millis(1));
            }
        };
        let transfer = |app: &mut App, source: PathBuf, destination: PathBuf, moving: bool| {
            app.local_transfer_native(
                vec![source],
                destination,
                moving,
                file_operation::TransferKind::OtherPane,
                None,
            );
        };
        for (extension, mode) in [("zip", ExtractMode::NewFolder), ("7z", ExtractMode::Each)] {
            let archive_file = archives.join(format!("sample.{extension}"));
            let options = ndr::commands::ArchiveOptions {
                extension: extension.into(),
                level: 0,
                password: String::new(),
                volume_bytes: None,
                recursive: true,
                append: false,
            };
            archive::create_with_progress(
                &[payload.clone()],
                &archive_file,
                &options,
                &AtomicBool::new(false),
                None,
            )
            .unwrap();
            let archive_hash = digest(&archive_file);
            let scope = || {
                archive_concurrency::ArchiveCopyScope::for_extract(
                    &[archive_file.clone()],
                    &base,
                    &app.resources,
                    false,
                )
            };
            assert!(scope().is_some());
            let part = archive_file.with_file_name(format!("sample.{extension}.001"));
            fs::write(&part, b"split sibling").unwrap();
            assert!(scope().is_none());
            fs::remove_file(&part).unwrap();
            if extension == "zip" {
                let split = archive_file.with_extension("z01");
                fs::write(&split, b"split sibling").unwrap();
                assert!(scope().is_none());
                fs::remove_file(split).unwrap();
            }
            let alias = peer_in.join("archive-alias");
            fs::hard_link(&archive_file, &alias).unwrap();
            assert!(scope().is_none());
            fs::remove_file(alias).unwrap();
            let reserved = scope().unwrap();
            let copy_request = |source: PathBuf, destination: PathBuf| Operation::Copy {
                sources: vec![source],
                destination,
                move_files: false,
            };
            assert!(!reserved.allows_operation(&copy_request(peer.clone(), base.clone()), true));
            assert!(
                !reserved
                    .allows_operation(&copy_request(archive_file.clone(), peer_out.clone()), true)
            );
            assert!(!reserved.allows_operation(
                &copy_request(peer.clone(), fs::canonicalize(&archives).unwrap()),
                true
            ));
            assert!(!reserved.allows_delete(&[archive_file.clone()], true));
            assert!(!reserved.allows_delete(&[peer_in.clone()], true));
            assert!(reserved.allows_operation(&copy_request(peer.clone(), peer_out.clone()), true));
            let foreign = base.join("sample");
            if !foreign.exists() {
                fs::create_dir(&foreign).unwrap();
                fs::write(foreign.join("keep"), b"foreign").unwrap();
            }
            let restored = archive::available_extract_folder(&base, "sample").unwrap();
            let begin = Instant::now();
            app.run_extract(
                vec![archive_file.clone()],
                vec![],
                String::new(),
                base.clone(),
                mode,
            );
            assert!(app.job.as_ref().unwrap().archive_copy_scope.is_some());
            wait_stage(&mut app);
            let decode_started = begin.elapsed();
            transfer(&mut app, peer.clone(), base.clone(), false);
            assert!(
                app.background_jobs.is_empty(),
                "staging parent must be reserved"
            );
            transfer(&mut app, peer.clone(), peer_out.clone(), false);
            assert_eq!(app.background_jobs.len(), 1);
            let peer_started = begin.elapsed();
            let stage_after_admission = staging();
            let archive_flag = app.job.as_ref().unwrap().cancel.clone();
            let peer_flag = app.background_jobs[0].cancel.clone();
            assert!(!Arc::ptr_eq(&archive_flag, &peer_flag));
            // The second peer must wait even if its source is independent.
            transfer(&mut app, peer.clone(), peer_out.clone(), true);
            assert_eq!(app.background_jobs.len(), 1);
            let mut archive_done = None;
            let mut peer_done = None;
            while !idle(&app) {
                assert!(
                    begin.elapsed() < Duration::from_secs(30),
                    "concurrent decode timeout: {}",
                    app.status
                );
                app.poll(&ctx);
                if app.job.as_ref().unwrap().finished {
                    archive_done.get_or_insert_with(|| begin.elapsed());
                }
                if app.background_jobs.is_empty() {
                    peer_done.get_or_insert_with(|| begin.elapsed());
                }
                thread::sleep(Duration::from_millis(2));
            }
            assert!(app.job.as_ref().unwrap().errors.is_empty());
            assert!(!archive_flag.load(Ordering::Relaxed));
            assert!(!peer_flag.load(Ordering::Relaxed));
            assert!(!staging());
            println!(
                "EXTRACT_PEER format={extension} decode_stage_ms={:.3} peer_admitted_ms={:.3} staging_after_admission={} archive_done_ms={:.3} peer_done_ms={:.3}",
                decode_started.as_secs_f64() * 1000.0,
                peer_started.as_secs_f64() * 1000.0,
                stage_after_admission,
                archive_done.unwrap().as_secs_f64() * 1000.0,
                peer_done.unwrap().as_secs_f64() * 1000.0
            );
            assert_eq!(digest(&restored.join("payload.bin")), expected);
            assert_eq!(digest(&peer_out.join("peer.bin")), peer_expected);
            assert_eq!(digest(&peer), peer_expected);
            assert_eq!(digest(&archive_file), archive_hash);
            assert_eq!(fs::read(foreign.join("keep")).unwrap(), b"foreign");
            fs::remove_file(peer_out.join("peer.bin")).unwrap();
            fs::remove_dir_all(restored).unwrap();

            // Real destructive peer, still using the ordinary confirmation
            // and protected-item admission rather than a privileged test path.
            let peer_mutation = peer_in.join("mutation.bin");
            fs::write(&peer_mutation, b"owned mutation").unwrap();
            let restored = archive::available_extract_folder(&base, "sample").unwrap();
            let begin = Instant::now();
            app.run_extract(
                vec![archive_file.clone()],
                vec![],
                String::new(),
                base.clone(),
                mode,
            );
            wait_stage(&mut app);
            if extension == "zip" {
                transfer(&mut app, peer_mutation.clone(), peer_out.clone(), true);
                assert_eq!(app.background_jobs.len(), 1);
                // The minimum supported viewport has room for both
                // modeless progress areas without hiding either cancel button.
                let a = egui::Id::new(("ndr-archive-progress", app.job.as_ref().unwrap().serial));
                let b = egui::Id::new(("ndr-transfer-progress", app.background_jobs[0].serial));
                for _ in 0..3 {
                    let _ = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                egui::vec2(960.0, 720.0),
                            )),
                            ..Default::default()
                        },
                        |ctx| {
                            app.file_progress_ui(ctx);
                            app.concurrent_transfers_ui(ctx);
                        },
                    );
                }
                let (a, b) = ctx.memory(|m| (m.area_rect(a).unwrap(), m.area_rect(b).unwrap()));
                assert!(
                    !a.intersects(b),
                    "minimum viewport progress overlap: {a:?} {b:?}"
                );
            } else {
                app.request_delete_paths(vec![peer_mutation.clone()], true, None);
                assert!(
                    app.original_dialogs.is_empty(),
                    "shell recycling is still exclusive"
                );
                app.request_delete_paths(vec![peer_mutation.clone()], false, None);
                assert!(matches!(
                    app.original_dialogs.last().map(|d| &d.kind),
                    Some(DialogKind::DeleteWarning { .. })
                ));
                app.answer_dialog(
                    DialogResult::DeleteWarning(
                        super::super::original_dialogs::DeleteWarningChoice::No,
                    ),
                    &ctx,
                );
                assert!(peer_mutation.exists());
                app.request_delete_paths(vec![peer_mutation.clone()], false, None);
                app.answer_dialog(
                    DialogResult::DeleteWarning(
                        super::super::original_dialogs::DeleteWarningChoice::Yes,
                    ),
                    &ctx,
                );
                assert!(app.delete_preparation.is_some());
            }
            wait(&mut app, &idle);
            let mutation_elapsed = begin.elapsed();
            assert!(app.job.as_ref().unwrap().errors.is_empty());
            assert!(!peer_mutation.exists());
            if extension == "zip" {
                assert_eq!(
                    fs::read(peer_out.join("mutation.bin")).unwrap(),
                    b"owned mutation"
                );
                fs::remove_file(peer_out.join("mutation.bin")).unwrap();
            }
            verify_blocks(&restored.join("payload.bin"), 256);
            fs::remove_dir_all(restored).unwrap();
            println!(
                "EXTRACT_MUTATION format={extension} kind={} finished_ms={:.3}",
                if extension == "zip" {
                    "move"
                } else {
                    "confirmed_delete"
                },
                mutation_elapsed.as_secs_f64() * 1000.0
            );

            // Cancellation and a no-replace publication race must not
            // consume the independent transfer's cancellation state.
            let restored = archive::available_extract_folder(&base, "sample").unwrap();
            app.run_extract(
                vec![archive_file.clone()],
                vec![],
                String::new(),
                base.clone(),
                mode,
            );
            wait_stage(&mut app);
            transfer(&mut app, peer.clone(), peer_out.clone(), false);
            assert_eq!(app.background_jobs.len(), 1);
            let peer_flag = app.background_jobs[0].cancel.clone();
            if extension == "zip" {
                app.job
                    .as_ref()
                    .unwrap()
                    .cancel
                    .store(true, Ordering::Relaxed);
            } else {
                fs::create_dir(&restored).unwrap();
                fs::write(restored.join("foreign-marker"), b"do not replace").unwrap();
            }
            wait(&mut app, &idle);
            assert!(!peer_flag.load(Ordering::Relaxed));
            verify_blocks(&peer_out.join("peer.bin"), 64);
            fs::remove_file(peer_out.join("peer.bin")).unwrap();
            assert!(!staging());
            if extension == "zip" {
                assert!(!restored.exists(), "cancelled decode must not publish");
            } else {
                assert_eq!(
                    fs::read(restored.join("foreign-marker")).unwrap(),
                    b"do not replace"
                );
                assert!(!restored.join("payload.bin").exists());
                assert!(
                    !app.job.as_ref().unwrap().errors.is_empty(),
                    "publication conflict must be reported"
                );
                fs::remove_dir_all(restored).unwrap();
            }
            assert_eq!(fs::read(foreign.join("keep")).unwrap(), b"foreign");
            println!(
                "EXTRACT_ISOLATION format={extension} cancel_or_collision_preserved_peer=true"
            );

            if extension == "zip" {
                // Five paired measurements, alternating order. Time the
                // whole pair of real jobs; validate all output outside
                // the timed interval. This is not a decoder-only speedup.
                let mut sequential = Vec::new();
                let mut concurrent = Vec::new();
                for trial in 0..5 {
                    for parallel in [trial % 2 == 1, trial % 2 == 0] {
                        wait(&mut app, &|a| a.panes.iter().all(|p| !p.loading));
                        let restored = archive::available_extract_folder(&base, "sample").unwrap();
                        let started = Instant::now();
                        app.run_extract(
                            vec![archive_file.clone()],
                            vec![],
                            String::new(),
                            base.clone(),
                            mode,
                        );
                        wait_stage(&mut app);
                        if !parallel {
                            wait(&mut app, &idle);
                        }
                        transfer(&mut app, peer.clone(), peer_out.clone(), false);
                        if parallel {
                            assert_eq!(app.background_jobs.len(), 1);
                        }
                        wait(&mut app, &idle);
                        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                        if parallel {
                            concurrent.push(elapsed);
                        } else {
                            sequential.push(elapsed);
                        }
                        verify_blocks(&restored.join("payload.bin"), 256);
                        verify_blocks(&peer_out.join("peer.bin"), 64);
                        fs::remove_dir_all(restored).unwrap();
                        fs::remove_file(peer_out.join("peer.bin")).unwrap();
                    }
                }
                sequential.sort_by(f64::total_cmp);
                concurrent.sort_by(f64::total_cmp);
                println!(
                    "EXTRACT_PEER_AB pairs=5 sequential_ms={:.3} concurrent_ms={:.3} samples_sequential={sequential:?} samples_concurrent={concurrent:?}",
                    sequential[2], concurrent[2]
                );
                for exclusive in [
                    ExtractMode::Auto,
                    ExtractMode::CurrentFolder,
                    ExtractMode::Selected,
                ] {
                    app.run_extract(
                        vec![archive_file.clone()],
                        vec![],
                        String::new(),
                        base.join(format!("missing-base-{exclusive:?}")),
                        exclusive,
                    );
                    assert!(app.job.as_ref().unwrap().archive_copy_scope.is_none());
                    app.job
                        .as_ref()
                        .unwrap()
                        .cancel
                        .store(true, Ordering::Relaxed);
                    wait(&mut app, &idle);
                }
            }
            assert_eq!(digest(&archive_file), archive_hash);
        }
        // A small archive and a much larger peer exercise the opposite
        // completion order without a worker gate. The finished archive
        // must not cancel or consume the remaining transfer.
        let tiny = input.join("tiny.bin");
        write_blocks(&tiny, 1);
        let tiny_archive = archives.join("tiny.zip");
        archive::create_with_progress(
            &[tiny],
            &tiny_archive,
            &ndr::commands::ArchiveOptions {
                extension: "zip".into(),
                level: 0,
                password: String::new(),
                volume_bytes: None,
                recursive: true,
                append: false,
            },
            &AtomicBool::new(false),
            None,
        )
        .unwrap();
        let large_peer = peer_in.join("large.bin");
        write_blocks(&large_peer, 512);
        let started = Instant::now();
        app.run_extract(
            vec![tiny_archive],
            vec![],
            String::new(),
            base.clone(),
            ExtractMode::NewFolder,
        );
        transfer(&mut app, large_peer.clone(), peer_out.clone(), false);
        assert_eq!(app.background_jobs.len(), 1);
        let flag = app.background_jobs[0].cancel.clone();
        let mut archive_finished_with_peer = false;
        while !idle(&app) {
            assert!(started.elapsed() < Duration::from_secs(30));
            app.poll(&ctx);
            archive_finished_with_peer |=
                app.job.as_ref().unwrap().finished && !app.background_jobs.is_empty();
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!flag.load(Ordering::Relaxed));
        assert!(app.job.as_ref().unwrap().errors.is_empty());
        verify_blocks(&base.join("tiny").join("tiny.bin"), 1);
        verify_blocks(&peer_out.join("large.bin"), 512);
        println!(
            "EXTRACT_REVERSE archive_finished_with_peer_pending={archive_finished_with_peer} total_ms={:.3}",
            started.elapsed().as_secs_f64() * 1000.0
        );
        drop(app);
    }

    #[test]
    #[ignore = "owned existing-folder archive merge, conflicts, and copy-first actual I/O"]
    fn archive_merge_and_copy_first_actual_contract() {
        use std::fs;
        use std::io::{Read, Write};
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!(
                "ndr-archive-merge-peer-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        fs::create_dir(&root).unwrap();
        let _cleanup = Cleanup(root.clone());
        let source = root.join("source");
        let archive_dir = root.join("archives");
        let parent = root.join("merge-parent");
        let base = parent.join("target");
        let sibling = parent.join("sibling");
        let peer_in = root.join("peer-in");
        let peer_out = root.join("peer-out");
        for path in [&source, &archive_dir, &base, &sibling, &peer_in, &peer_out] {
            fs::create_dir_all(path).unwrap();
        }
        let a = source.join("a.bin");
        let b = source.join("b.bin");
        let payload = vec![0x7bu8; 8 * 1024 * 1024];
        fs::write(&a, &payload).unwrap();
        fs::write(&b, b"new b").unwrap();
        let zip = archive_dir.join("pair.zip");
        let archive_options = |extension: &str| ndr::commands::ArchiveOptions {
            extension: extension.into(),
            level: 0,
            password: String::new(),
            volume_bytes: None,
            recursive: true,
            append: false,
        };
        archive::create_with_progress(
            &[a.clone(), b.clone()],
            &zip,
            &archive_options("zip"),
            &AtomicBool::new(false),
            None,
        )
        .unwrap();
        let nested = source.join("nested");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("a.bin"), &payload).unwrap();
        fs::write(nested.join("b.bin"), b"nested b").unwrap();
        let seven = archive_dir.join("nested.7z");
        archive::create_with_progress(
            &[nested],
            &seven,
            &archive_options("7z"),
            &AtomicBool::new(false),
            None,
        )
        .unwrap();
        let zip_bytes = fs::read(&zip).unwrap();
        let seven_bytes = fs::read(&seven).unwrap();
        let peer = peer_in.join("peer.bin");
        let mut file = fs::File::create(&peer).unwrap();
        for _ in 0..64 {
            file.write_all(&payload).unwrap();
        }
        drop(file);
        let verify_peer = || {
            let mut f = fs::File::open(peer_out.join("peer.bin")).unwrap();
            let mut block = vec![0u8; payload.len()];
            for _ in 0..64 {
                f.read_exact(&mut block).unwrap();
                assert_eq!(block, payload);
            }
            assert_eq!(f.read(&mut block).unwrap(), 0);
        };
        let ctx = egui::Context::default();
        let mut app = App::from_context(
            &ctx,
            Options {
                profile: Some(root.join("profile")),
                left: Some(base.clone()),
                right: Some(peer_out.clone()),
                language: Some("en".into()),
                ..Default::default()
            },
        );
        app.settings
            .values
            .insert("PlayCompletionSound".into(), serde_json::Value::Bool(false));
        let wait = |app: &mut App, done: &dyn Fn(&App) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !done(app) {
                assert!(Instant::now() < deadline, "job timeout: {}", app.status);
                app.poll(&ctx);
                thread::sleep(Duration::from_millis(2));
            }
        };
        let idle = |a: &App| {
            a.job.as_ref().is_some_and(|j| j.finished)
                && a.background_jobs.is_empty()
                && a.panes.iter().all(|p| !p.loading)
        };
        let conflict = |a: &App| {
            a.original_dialogs
                .last()
                .is_some_and(|d| matches!(d.kind, DialogKind::FileConflict(_)))
        };
        let answer = |a: &mut App, choice| {
            a.answer_dialog(DialogResult::FileConflict(Some((choice, false))), &ctx)
        };
        let copy = |a: &mut App, file: PathBuf, dest: PathBuf, moving: bool| {
            a.local_transfer_native(
                vec![file],
                dest,
                moving,
                file_operation::TransferKind::OtherPane,
                None,
            );
        };
        wait(&mut app, &|a| a.panes.iter().all(|p| !p.loading));

        // Merges reserve the base's parent, not just its child tree.
        fs::write(base.join("a.bin"), b"old a").unwrap();
        fs::write(base.join("b.bin"), b"old b").unwrap();
        let scope = archive_concurrency::ArchiveCopyScope::for_extract(
            &[zip.clone()],
            &base,
            &app.resources,
            true,
        )
        .unwrap();
        let req = |file: PathBuf, dest: PathBuf| Operation::Copy {
            sources: vec![file],
            destination: dest,
            move_files: false,
        };
        assert!(!scope.allows_operation(&req(peer.clone(), sibling.clone()), true));
        assert!(!scope.allows_operation(&req(peer_in.clone(), peer_out.clone()), true));
        let hardlink = peer_in.join("alias.bin");
        fs::hard_link(base.join("a.bin"), &hardlink).unwrap();
        assert!(!scope.allows_operation(&req(hardlink.clone(), peer_out.clone()), true));
        fs::remove_file(hardlink).unwrap();
        fs::write(peer_in.join("descript.dat"), b"peer.bin=note").unwrap();
        assert!(!scope.allows_operation(&req(peer.clone(), peer_out.clone()), true));
        fs::remove_file(peer_in.join("descript.dat")).unwrap();
        assert!(scope.allows_operation(&req(peer.clone(), peer_out.clone()), true));

        app.run_extract(
            vec![zip.clone()],
            vec![],
            String::new(),
            base.clone(),
            ExtractMode::CurrentFolder,
        );
        assert!(app.job.as_ref().unwrap().archive_copy_scope.is_some());
        copy(&mut app, peer.clone(), sibling.clone(), false);
        assert!(app.background_jobs.is_empty());
        copy(&mut app, peer.clone(), peer_out.clone(), false);
        assert_eq!(app.background_jobs.len(), 1);
        let peer_cancel = app.background_jobs[0].cancel.clone();
        wait(&mut app, &conflict);
        answer(&mut app, ConflictChoice::Overwrite);
        wait(&mut app, &conflict);
        answer(&mut app, ConflictChoice::Cancel);
        wait(&mut app, &idle);
        assert!(!app.job.as_ref().unwrap().errors.is_empty());
        assert!(!peer_cancel.load(Ordering::Relaxed));
        assert_eq!(fs::read(base.join("a.bin")).unwrap(), b"old a");
        assert_eq!(fs::read(base.join("b.bin")).unwrap(), b"old b");
        verify_peer();
        fs::remove_file(peer_out.join("peer.bin")).unwrap();

        // Selected members are flattened into the chosen existing folder.
        let move_file = peer_in.join("move.bin");
        fs::write(&move_file, b"independent move").unwrap();
        app.run_extract(
            vec![seven.clone()],
            vec!["nested/a.bin".into()],
            String::new(),
            base.clone(),
            ExtractMode::Selected,
        );
        assert!(app.job.as_ref().unwrap().archive_copy_scope.is_some());
        copy(&mut app, move_file.clone(), peer_out.clone(), true);
        assert_eq!(app.background_jobs.len(), 1);
        wait(&mut app, &conflict);
        answer(&mut app, ConflictChoice::Rename);
        wait(&mut app, &idle);
        assert!(app.job.as_ref().unwrap().errors.is_empty());
        assert_eq!(fs::read(base.join("a (1).bin")).unwrap(), payload);
        assert_eq!(fs::read(base.join("a.bin")).unwrap(), b"old a");
        assert_eq!(fs::read(base.join("b.bin")).unwrap(), b"old b");
        assert!(!move_file.exists());
        assert_eq!(
            fs::read(peer_out.join("move.bin")).unwrap(),
            b"independent move"
        );

        // Auto chooses a merge for an archive with a single root folder.
        // Replacement of that subtree must remain an explicit conflict.
        fs::create_dir(base.join("nested")).unwrap();
        fs::write(base.join("nested/old.bin"), b"old subtree").unwrap();
        app.run_extract(
            vec![seven.clone()],
            vec![],
            String::new(),
            base.clone(),
            ExtractMode::Auto,
        );
        assert!(app.job.as_ref().unwrap().archive_copy_scope.is_some());
        copy(&mut app, peer.clone(), peer_out.clone(), false);
        assert_eq!(app.background_jobs.len(), 1);
        wait(&mut app, &conflict);
        assert!(
            matches!(&app.original_dialogs.last().unwrap().kind, DialogKind::FileConflict(f) if f.source_dir && f.destination_dir)
        );
        answer(&mut app, ConflictChoice::ReplaceFolder);
        wait(&mut app, &idle);
        assert!(app.job.as_ref().unwrap().errors.is_empty());
        assert_eq!(fs::read(base.join("nested/a.bin")).unwrap(), payload);
        assert_eq!(fs::read(base.join("nested/b.bin")).unwrap(), b"nested b");
        assert!(!base.join("nested/old.bin").exists());
        verify_peer();
        fs::remove_file(peer_out.join("peer.bin")).unwrap();

        let copying = || {
            fs::read_dir(&peer_out)
                .unwrap()
                .filter_map(Result::ok)
                .any(|e| e.file_name().to_string_lossy().starts_with(".ndr-copy-"))
        };
        // Real copy-first transfer, no gate. Reject an overlapping
        // extraction, then promote a disjoint archive without replacing
        // the existing job's serial or cancellation channel.
        let begin = Instant::now();
        copy(&mut app, peer.clone(), peer_out.clone(), false);
        wait(&mut app, &|a| {
            a.job
                .as_ref()
                .unwrap()
                .native_archive_peer
                .as_ref()
                .is_some_and(|s| s.get().is_some())
        });
        let serial = app.job.as_ref().unwrap().serial;
        let flag = app.job.as_ref().unwrap().cancel.clone();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !copying() {
            assert!(
                Instant::now() < deadline,
                "native copy staging not observed"
            );
            thread::sleep(Duration::from_millis(1));
        }
        app.run_extract(
            vec![zip.clone()],
            vec![],
            String::new(),
            peer_out.clone(),
            ExtractMode::NewFolder,
        );
        assert_eq!(app.job.as_ref().unwrap().serial, serial);
        assert!(app.background_jobs.is_empty());
        app.run_extract(
            vec![zip.clone()],
            vec![],
            String::new(),
            base.clone(),
            ExtractMode::Auto,
        );
        assert!(app.job.as_ref().unwrap().archive_copy_scope.is_some());
        assert_eq!(app.background_jobs.len(), 1);
        assert_eq!(app.background_jobs[0].serial, serial);
        assert!(Arc::ptr_eq(&app.background_jobs[0].cancel, &flag));
        assert!(!Arc::ptr_eq(&app.job.as_ref().unwrap().cancel, &flag));
        let admitted = begin.elapsed();
        let stage_after_admission = copying();
        wait(&mut app, &idle);
        let completed = begin.elapsed();
        assert!(app.job.as_ref().unwrap().errors.is_empty());
        assert_eq!(fs::read(base.join("pair/a.bin")).unwrap(), payload);
        assert_eq!(fs::read(base.join("pair/b.bin")).unwrap(), b"new b");
        verify_peer();
        fs::remove_file(peer_out.join("peer.bin")).unwrap();
        println!(
            "ARCHIVE_MERGE_COPY_FIRST admitted_ms={:.3} completed_ms={:.3} stage_after_admission={stage_after_admission} rollback=true selected_rename=true auto_replace=true",
            admitted.as_secs_f64() * 1000.0,
            completed.as_secs_f64() * 1000.0
        );

        // Creation can follow the same copy-first contract. A subsequent
        // admitted native mutation revokes the pre-write proof instead of
        // letting a future archive reuse stale directory observations.
        copy(&mut app, peer.clone(), peer_out.clone(), false);
        wait(&mut app, &|a| {
            a.job
                .as_ref()
                .unwrap()
                .native_archive_peer
                .as_ref()
                .is_some_and(|s| s.get().is_some())
        });
        let serial = app.job.as_ref().unwrap().serial;
        let out = archive_dir.join("created.zip");
        let format = app
            .archive_formats(false)
            .into_iter()
            .find(|f| f.extension == "zip")
            .unwrap();
        app.run_archive_task(
            ArchiveKind::Create,
            vec![a.clone()],
            out.clone(),
            ArchiveChoice {
                format,
                format_index: 0,
                preset: 1,
                level: 0,
                password: String::new(),
                volume: None,
                recursive: true,
                output: Some(out.clone()),
            },
            true,
        );
        assert_eq!(app.background_jobs.len(), 1);
        assert_eq!(app.background_jobs[0].serial, serial);
        wait(&mut app, &idle);
        assert!(app.job.as_ref().unwrap().errors.is_empty());
        let restored = root.join("created-restored");
        archive::extract(&out, &restored, None, &AtomicBool::new(false)).unwrap();
        assert_eq!(fs::read(restored.join("a.bin")).unwrap(), payload);
        verify_peer();
        fs::remove_file(peer_out.join("peer.bin")).unwrap();

        copy(&mut app, peer.clone(), peer_out.clone(), false);
        wait(&mut app, &|a| {
            a.job
                .as_ref()
                .unwrap()
                .native_archive_peer
                .as_ref()
                .is_some_and(|s| s.get().is_some())
        });
        let serial = app.job.as_ref().unwrap().serial;
        assert!(app.mutation_paths_available(&[root.join("unrelated-name")]));
        assert!(app.job.as_ref().unwrap().native_archive_peer.is_none());
        app.run_extract(
            vec![zip.clone()],
            vec![],
            String::new(),
            base.clone(),
            ExtractMode::NewFolder,
        );
        assert_eq!(app.job.as_ref().unwrap().serial, serial);
        assert!(app.background_jobs.is_empty());
        wait(&mut app, &idle);
        verify_peer();
        fs::remove_file(peer_out.join("peer.bin")).unwrap();
        // Paired real copy-first measurements, using the same inputs,
        // destination naming, job polling and verification in both modes.
        let mut sequential = Vec::new();
        let mut parallel = Vec::new();
        let mut overlap = 0;
        for trial in 0..5 {
            for concurrent in [trial % 2 == 1, trial % 2 == 0] {
                let restored = archive::available_extract_folder(&base, "pair").unwrap();
                let started = Instant::now();
                copy(&mut app, peer.clone(), peer_out.clone(), false);
                if concurrent {
                    wait(&mut app, &|a| {
                        a.job
                            .as_ref()
                            .unwrap()
                            .native_archive_peer
                            .as_ref()
                            .is_some_and(|s| s.get().is_some())
                    });
                } else {
                    wait(&mut app, &idle);
                }
                app.run_extract(
                    vec![zip.clone()],
                    vec![],
                    String::new(),
                    base.clone(),
                    ExtractMode::NewFolder,
                );
                if concurrent {
                    assert_eq!(app.background_jobs.len(), 1);
                    overlap += usize::from(copying());
                }
                wait(&mut app, &idle);
                let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                if concurrent {
                    parallel.push(elapsed);
                } else {
                    sequential.push(elapsed);
                }
                assert!(app.job.as_ref().unwrap().errors.is_empty());
                assert_eq!(fs::read(restored.join("a.bin")).unwrap(), payload);
                assert_eq!(fs::read(restored.join("b.bin")).unwrap(), b"new b");
                verify_peer();
                fs::remove_dir_all(restored).unwrap();
                fs::remove_file(peer_out.join("peer.bin")).unwrap();
            }
        }
        sequential.sort_by(f64::total_cmp);
        parallel.sort_by(f64::total_cmp);
        println!(
            "COPY_FIRST_AB pairs=5 active_copy_stages={overlap} serial_ms={:.3} concurrent_ms={:.3} serial={sequential:?} concurrent={parallel:?}",
            sequential[2], parallel[2]
        );
        assert_eq!(fs::read(&zip).unwrap(), zip_bytes);
        assert_eq!(fs::read(&seven).unwrap(), seven_bytes);
        assert_eq!(fs::read(a).unwrap(), payload);
        assert_eq!(fs::read(b).unwrap(), b"new b");
        assert!(
            fs::read_dir(&parent)
                .unwrap()
                .filter_map(Result::ok)
                .all(|e| !e.file_name().to_string_lossy().starts_with(".ndr-"))
        );
        println!(
            "ARCHIVE_MERGE_CONTRACT staging_parent=true rollback=true copy_first_extract=true copy_first_create=true proof_revoked=true bytes=true"
        );
        drop(app);
    }

    #[test]
    fn archive_window_rules_follow_archivecreatewindow() {
        assert_eq!(parse_volume("No Volume"), None);
        assert_eq!(parse_volume("분할 안함"), None);
        assert_eq!(parse_volume(""), None);
        assert_eq!(parse_volume("1440 KB"), Some(1440 * 1024));
        assert_eq!(
            parse_volume("1.5 MB"),
            Some(1 << 20),
            "StrToInt64ExW stops at the dot"
        );
        assert_eq!(parse_volume("0"), None, "0 means no splitting");
        assert_eq!(parse_volume("12 bytes"), Some(12));
        assert_eq!(parse_volume("ten MB"), None, "unreadable text: one archive");
        let zip = ArchiveFormat {
            extension: "zip".into(),
            label: String::new(),
            max_level: 9,
        };
        let tar = ArchiveFormat {
            extension: "tar".into(),
            max_level: 0,
            ..zip.clone()
        };
        let rar = ArchiveFormat {
            extension: "rar".into(),
            max_level: 5,
            ..zip.clone()
        };
        assert_eq!([0, 1, 2].map(|p| level_for_preset(&zip, p, 2)), [9, 5, 0]);
        assert_eq!([0, 1, 2].map(|p| level_for_preset(&rar, p, 2)), [5, 3, 0]);
        assert_eq!([0, 1, 2].map(|p| level_for_preset(&tar, p, 2)), [0, 0, 0]);
        assert_eq!(
            [
                preset_for_level(0),
                preset_for_level(2),
                preset_for_level(7)
            ],
            [2, 1, 0]
        );
        assert_eq!(
            default_archive_name(
                &[PathBuf::from("C:\\x\\report.final.docx")],
                Path::new("C:\\x"),
                "zip"
            ),
            "report.final.zip"
        );
        assert_eq!(
            default_archive_name(
                &[PathBuf::from("a"), PathBuf::from("b")],
                Path::new("C:\\data\\work\\"),
                "7z"
            ),
            "work.7z"
        );
        assert_eq!(
            default_archive_name(
                &[PathBuf::from("a"), PathBuf::from("b")],
                Path::new("D:\\"),
                "zip"
            ),
            "D.zip"
        );
    }
}

/// Rebuilds a multi-volume archive (C# UpdateMultiVolumeArchiveAsync): extracts all existing items into `<folder>\.ndr-multivolume-update-...\existing`,
/// overlays the chosen items, then creates a new set with the same split size under the set name ("x.7z"), deleting leftover old volumes. The work folder is removed afterwards.
fn rebuild_multivolume(
    language: &compat::Language,
    paths: &[PathBuf],
    first_volume: &Path,
    options: &ndr::commands::ArchiveOptions,
    events: &Sender<Event>,
    cancel: &Arc<AtomicBool>,
    moving: bool,
) -> Result<(), String> {
    let parent = first_volume.parent().ok_or("Invalid archive path")?;
    let mut random = [0u8; 16];
    native::random_bytes(&mut random)?;
    let stage = parent.join(format!(
        ".ndr-multivolume-update-{}",
        random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    ));
    let existing = stage.join("existing");
    let result = (|| {
        std::fs::create_dir_all(&existing).map_err(|e| e.to_string())?;
        let _ = native::set_attributes(&stage, false, true);
        let mut overwrite = |_: &Path, _: &Path| ndr::fsops::ConflictChoice::Overwrite;
        let mut prompted_password: Option<String> = None;
        let mut passwords = |archive: &Path, _: Option<&str>| {
            let value = super::commands::ask_password(events, cancel, archive)?;
            prompted_password = Some(value.clone());
            Some(value)
        };
        let initial = (!options.password.is_empty()).then_some(options.password.as_str());
        archive::extract_entries(
            first_volume,
            &existing,
            &[],
            initial,
            cancel,
            &mut overwrite,
            &mut passwords,
            &mut |done, _, _| {
                let _ = events.send(Event::Progress {
                    path: first_volume.to_path_buf(),
                    bytes: 0,
                    files: done as u64,
                });
            },
        )
        .map_err(|error| {
            let lower = error.to_lowercase();
            if lower.contains("password") || lower.contains("encrypted") || lower.contains("crypt")
            {
                super::file_commands::operation_format(
                    language,
                    "NDR.OP_ARCHIVE_REBUILD_PASSWORD",
                    "{0}\nEnter the existing archive password in the Add to Archive window.",
                    &[&error],
                )
            } else {
                error
            }
        })?;
        drop(passwords);
        let incoming = stage.join("incoming");
        let move_snapshot = moving
            .then(|| archive::snapshot_sources_for_move(paths, &incoming, cancel))
            .transpose()?;
        for path in paths {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            let name = path.file_name().ok_or("Cannot archive a filesystem root")?;
            let source = if moving {
                incoming.join(name)
            } else {
                path.to_path_buf()
            };
            merge_tree(&source, &existing.join(name))?;
        }
        let roots: Vec<PathBuf> = std::fs::read_dir(&existing)
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        if roots.is_empty() {
            return Err(language.text(
                "NDR.OP_ARCHIVE_REBUILT_EMPTY",
                "The updated archive contains no items.",
            ));
        }
        // "x.7z.001" -> "x.7z" (7-Zip appends .001, .002 ...).
        let name = first_volume
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let base = match name.rsplit_once('.') {
            Some((stem, tail)) if tail.len() >= 3 && tail.bytes().all(|b| b.is_ascii_digit()) => {
                parent.join(stem)
            }
            _ => first_volume.to_path_buf(),
        };
        let rebuilt_password = if options.password.is_empty() {
            prompted_password.unwrap_or_default()
        } else {
            options.password.clone()
        };
        let rebuilt = ndr::commands::ArchiveOptions {
            append: false,
            recursive: true,
            password: rebuilt_password,
            ..options.clone()
        };
        archive::create_configured(&roots, &base, &rebuilt, cancel)?;
        if let Some(snapshot) = move_snapshot {
            snapshot
                .remove(cancel)
                .map_err(|error| format!("Archive updated; source removal incomplete: {error}"))?;
        }
        Ok(())
    })();
    if stage.exists() {
        if let Err(error) = archive::remove_staging_tree(&stage) {
            let _ = events.send(Event::Error { path: stage.clone(), message: super::file_commands::operation_format(language, "NDR.OP_ARCHIVE_STAGE_CLEANUP_FAILED", "The archive was updated, but its temporary files could not be removed. Check the folder. {0}", &[&error]) });
        }
    }
    result
}

/// Overlays the chosen items onto the work folder (C# MergeArchiveInputSnapshot: same-named files are replaced, folders are merged).
fn merge_tree(source: &Path, target: &Path) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(source).map_err(|e| e.to_string())?;
    if ndr::fsops::is_reparse(&metadata) {
        return Err(format!("Links are not archived: {}", source.display()));
    }
    if metadata.is_dir() {
        if target.is_file() {
            std::fs::remove_file(target).map_err(|e| e.to_string())?;
        }
        std::fs::create_dir_all(target).map_err(|e| e.to_string())?;
        for item in std::fs::read_dir(source).map_err(|e| e.to_string())? {
            let item = item.map_err(|e| e.to_string())?;
            merge_tree(&item.path(), &target.join(item.file_name()))?;
        }
        return Ok(());
    }
    if target.is_dir() {
        std::fs::remove_dir_all(target).map_err(|e| e.to_string())?;
    }
    std::fs::copy(source, target)
        .map(|_| ())
        .map_err(|e| e.to_string())
}
