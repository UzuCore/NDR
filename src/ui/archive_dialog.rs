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
                if let Some(entry) = pane.entries.get(*row) {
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
                return self.run_archive_task(kind, paths, output, choice);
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
                        app.run_archive_task(kind, paths, output, choice);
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
            let text = self.language_pack.text(
                "NDR.OP_ARCHIVE_MOVE_THE_ORIGINALS_TO_THE_RECYCLE_BIN_AFTER_CREATING",
                "Move the originals to the Recycle Bin after creating the archive?",
            );
            return self.system_box(
                &caption,
                &text,
                MB_YESNO | MB_ICONEXCLAMATION,
                move |app, answer, _| {
                    if answer == IDYES {
                        app.run_archive_task(kind, paths, output, choice);
                    }
                },
            );
        }
        self.run_archive_task(kind, paths, output, choice);
    }

    /// Archive job (ordinary job window). When done the status bar shows the result text (ArchiveStatus).
    fn run_archive_task(
        &mut self,
        kind: ArchiveKind,
        paths: Vec<PathBuf>,
        output: PathBuf,
        choice: ArchiveChoice,
    ) {
        let options = ndr::commands::ArchiveOptions {
            extension: choice.format.extension.clone(),
            level: choice.level,
            password: choice.password.clone(),
            volume_bytes: choice.volume,
            recursive: choice.recursive,
            append: matches!(kind, ArchiveKind::Add | ArchiveKind::Move),
        };
        let recycle = self.settings.flag("UseRecycleBin", true);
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
        let stopped = super::file_commands::operation_format(
            &self.language_pack,
            "NDR.OP_ARCHIVE_THE_ARCHIVE_WAS_CREATED_BUT_DELETING_THE_ORIGINALS_STOPPED",
            "The archive was created but deleting the originals stopped: {0}",
            &[&name],
        );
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
        let focus_output = output.clone();
        let rebuild = options.append && archive::output_family(&output).len() > 1;
        let rebuild_cancelled = self.language_pack.text(
            "NDR.OP_ARCHIVE_THE_MULTI_VOLUME_ARCHIVE_UPDATE_WAS_CANCELLED_THE_EXISTING",
            "The multi-volume archive update was cancelled. The existing archive was kept.",
        );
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
            if rebuild {
                // C# "prepare existing split archive": extract everything into a hidden work folder, overlay the chosen items, then rebuild with the same split size.
                let result = rebuild_multivolume(
                    &work_language,
                    &paths,
                    &output,
                    &options,
                    &events,
                    &cancel,
                );
                if cancel.load(Ordering::Relaxed) {
                    let _ = tx.send(AsyncResult::ArchiveStatus(rebuild_cancelled));
                    return Ok(());
                }
                result?;
            } else {
                archive::create_with_progress(&paths, &output, &options, &cancel, Some(sink))?;
            }
            let _ = events.send(Event::Progress {
                path: output.clone(),
                bytes: 0,
                files: paths.len() as u64,
            });
            if moving {
                let deleted = super::commands::run_nested(
                    Operation::Delete {
                        sources: paths,
                        recycle,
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
            let _ = tx.send(AsyncResult::ArchiveStatus(done));
            Ok(())
        };
        let started = self.start_archive_progress_task(title, progress_info, work);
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
            self.archive_focus = Some((pane, focus_output));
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
        if mode == ExtractMode::Auto {
            self.trace_auto_extract(
                "dispatch",
                &format!(
                    "pane={} inside_archive={} loading={}",
                    i,
                    in_archive.is_some(),
                    self.panes[i].loading
                ),
            );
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
                        entry.path.clone()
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
        if mode == ExtractMode::Auto {
            self.trace_auto_extract(
                "selection",
                &format!("selected={} archives={}", selected.len(), archives.len()),
            );
        }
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
        let started = self.start_archive_progress_task(title, progress, work);
        if mode == ExtractMode::Auto {
            self.trace_auto_extract("start", &format!("started={started}"));
        }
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
        let mut passwords = |archive: &Path, _: Option<&str>| {
            super::commands::ask_password(events, cancel, archive)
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
        for path in paths {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            let name = path.file_name().ok_or("Cannot archive a filesystem root")?;
            merge_tree(path, &existing.join(name))?;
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
        let rebuilt = ndr::commands::ArchiveOptions {
            append: false,
            recursive: true,
            ..options.clone()
        };
        archive::create_configured(&roots, &base, &rebuilt, cancel)
    })();
    if stage.exists() {
        if let Err(error) = std::fs::remove_dir_all(&stage) {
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
