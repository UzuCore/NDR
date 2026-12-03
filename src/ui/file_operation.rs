//! C# FileConflictWindow (name conflict prompt), FileOperationProgressWindow (file job progress), FileOperationErrorDialog (continue after each error),
//! ReportFileOperationResult (copy, move, paste results), delete and shred results, TryExternalCopyAsync (external copy program).
//! Difference (HANDOFF): an English UI also shows in English the texts C# fixed to Korean (progress window buttons and states, result notices).
//! Progress windows of archive, split, join and folder size jobs have no pause button (those jobs have no pause points).
use super::original_dialogs::{DialogKind, DialogResult};
use super::*;
use ndr::msgbox::{IDYES, MB_ICONEXCLAMATION, MB_ICONHAND, MB_ICONQUESTION, MB_OK, MB_YESNO};
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::time::SystemTime;

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// C# FileConflictInfo + the apply-to-all checkbox.
pub(super) struct ConflictForm {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub source_dir: bool,
    pub destination_dir: bool,
    pub source_size: Option<u64>,
    pub destination_size: Option<u64>,
    pub source_modified: Option<SystemTime>,
    pub destination_modified: Option<SystemTime>,
    pub allow_resume: bool,
    /// One side is a remote (FTP/SFTP) item: original FUN_00467764 shows btnOverNewer and hides btnReplace.
    pub remote: bool,
    pub apply_all: bool,
    /// Original imgOrg / imgNew (32x32 shell icons): RGBA and drawn textures of [existing, new].
    pub icons: [Option<(usize, usize, Vec<u8>)>; 2],
    pub textures: [Option<egui::TextureHandle>; 2],
}

/// Reserve concrete paths instead of entire directories. Independent
/// copies, moves and deletions can run together; mutations of overlapping
/// trees are rejected before launching a worker.
pub(super) struct TransferReservation {
    sources: Vec<String>,
    targets: Vec<String>,
    pub moving: bool,
    pub conflict_policy: Arc<std::sync::Mutex<Option<ConflictChoice>>>,
}

impl TransferReservation {
    pub fn from_operation(op: &Operation) -> Option<Self> {
        let (sources, destination, moving) = match op {
            Operation::Copy {
                sources,
                destination,
                move_files,
            } => (sources.as_slice(), Some(destination), *move_files),
            Operation::Delete { sources, .. } | Operation::DeleteSkipping { sources, .. } => {
                (sources.as_slice(), None, true)
            }
            _ => return None,
        };
        fn sorted_keys(paths: impl Iterator<Item = String>) -> Vec<String> {
            let mut keys: Vec<_> = paths.collect();
            keys.sort_unstable();
            keys.dedup();
            keys
        }
        let normalize = fsops::operation_path_key;
        let targets = sorted_keys(destination.into_iter().flat_map(|destination| {
            sources.iter().map(move |source| {
                normalize(&destination.join(source.file_name().unwrap_or_default()))
            })
        }));
        let sources = sorted_keys(sources.iter().map(|source| normalize(source)));
        Some(Self {
            sources,
            targets,
            moving,
            conflict_policy: Default::default(),
        })
    }

    pub fn deleting(paths: &[PathBuf]) -> Self {
        let mut sources: Vec<_> = paths
            .iter()
            .map(|path| fsops::operation_path_key(path))
            .collect();
        sources.sort_unstable();
        sources.dedup();
        Self {
            sources,
            targets: vec![],
            moving: true,
            conflict_policy: Default::default(),
        }
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        fn contains_path(roots: &[String], paths: &[String]) -> bool {
            roots.iter().any(|root| {
                if paths.binary_search(root).is_ok() {
                    return true;
                }
                let prefix = format!("{root}\\");
                paths
                    .get(paths.partition_point(|path| path < &prefix))
                    .is_some_and(|path| path.starts_with(&prefix))
            })
        }
        fn any(a: &[String], b: &[String]) -> bool {
            contains_path(a, b) || contains_path(b, a)
        }
        any(&self.targets, &other.targets)
            || any(&self.targets, &other.sources)
            || any(&other.targets, &self.sources)
            || (self.moving
                && (any(&self.sources, &other.sources) || any(&self.sources, &other.targets)))
            || (other.moving
                && (any(&other.sources, &self.sources) || any(&other.sources, &self.targets)))
    }
}

impl ConflictForm {
    /// Isolated sample dialogs/tests can still construct a local form.
    pub(super) fn read(source: &Path, destination: &Path, allow_resume: bool) -> Self {
        Self::from_snapshot(
            source,
            destination,
            allow_resume,
            fsops::ConflictSnapshot::read(source, destination),
        )
    }
    pub(super) fn from_snapshot(
        source: &Path,
        destination: &Path,
        allow_resume: bool,
        snapshot: fsops::ConflictSnapshot,
    ) -> Self {
        Self {
            source: source.into(),
            destination: destination.into(),
            source_dir: snapshot.source.directory,
            destination_dir: snapshot.destination.directory,
            source_size: snapshot.source.size,
            destination_size: snapshot.destination.size,
            source_modified: snapshot.source.modified,
            destination_modified: snapshot.destination.modified,
            allow_resume,
            remote: snapshot.remote,
            apply_all: false,
            icons: [None, None],
            textures: [None, None],
        }
    }
    /// C# CanResume.
    pub(super) fn can_resume(&self) -> bool {
        self.allow_resume
            && !self.source_dir
            && !self.destination_dir
            && matches!((self.source_size, self.destination_size), (Some(s), Some(d)) if d < s)
    }
    /// C# ConflictPolicy.IsCompatible: whether an apply-to-all answer also fits this conflict.
    pub(super) fn compatible(&self, choice: ConflictChoice) -> bool {
        match choice {
            ConflictChoice::Resume => self.can_resume(),
            ConflictChoice::ReplaceFolder => self.source_dir || self.destination_dir,
            _ => true,
        }
    }
}

/// Original FUN_00422068: file info text "<b>%s</b> bytes ( long date, time )" (size via FloatToStrF ffNumber = thousands separators).
/// With highlight, <c0000FF>...</c> like FUN_00422314 (red, the newer side).
pub(super) fn conflict_file_info(
    size: Option<u64>,
    modified: Option<SystemTime>,
    highlight: bool,
    language: &compat::Language,
) -> String {
    let bytes = size
        .map(|s| {
            let number = n0(s as usize);
            if language
                .primary_raw("NDR.OP_TRANSFER_CONFLICT_BYTES")
                .is_some()
            {
                super::file_commands::operation_format(
                    language,
                    "NDR.OP_TRANSFER_CONFLICT_BYTES",
                    "<b>{0}</b> bytes",
                    &[&number],
                )
            } else {
                format!(
                    "<b>{number}</b> {}",
                    language.text("NDR.UI_SIZE_BYTES", "bytes")
                )
            }
        })
        .unwrap_or_else(|| language.text("NDR.OP_TRANSFER_SIZE_UNAVAILABLE", "Size unavailable"));
    let info = match modified.map(ndr::listing::long_date_and_time) {
        Some((date, time)) => format!("{bytes} ( {date}, {time} )"),
        None => bytes,
    };
    if highlight {
        format!("<c0000FF>{info}</c>")
    } else {
        info
    }
}

/// Integer with thousands separators (C# N0).
pub(super) fn n0(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Buttons of the original TfFileExists (right column in the DFM, left 425, width 112, height 25).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ConflictButton {
    Resume,
    Overwrite,
    Skip,
    OverwriteNewer,
    ReplaceFolder,
    Rename,
    Cancel,
}

impl ConflictButton {
    /// DFM Top (original btnResume 25, btnOverwrite 56, btnSkip 87, btnOverNewer/btnReplace 118, btnRename 149, btnAbort 220).
    pub(super) fn top(self) -> f32 {
        match self {
            Self::Resume => 25.0,
            Self::Overwrite => 56.0,
            Self::Skip => 87.0,
            Self::OverwriteNewer | Self::ReplaceFolder => 118.0,
            Self::Rename => 149.0,
            Self::Cancel => 220.0,
        }
    }
    pub(super) fn choice(self) -> ConflictChoice {
        match self {
            Self::Resume => ConflictChoice::Resume,
            Self::Overwrite => ConflictChoice::Overwrite,
            Self::Skip => ConflictChoice::Skip,
            Self::OverwriteNewer => ConflictChoice::OverwriteNewer,
            Self::ReplaceFolder => ConflictChoice::ReplaceFolder,
            Self::Rename => ConflictChoice::Rename,
            Self::Cancel => ConflictChoice::Cancel,
        }
    }
}

/// xilesShell::IsSubFolder(parent, child) (0x7b543c): true when child is inside parent (not the same path). Case-insensitive.
pub(super) fn is_sub_folder(parent: &Path, child: &Path) -> bool {
    let normal = |p: &Path| {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    let (parent, child) = (normal(parent), normal(child));
    child.len() > parent.len()
        && child.starts_with(&parent)
        && child.as_bytes().get(parent.len()) == Some(&b'\\')
}

/// Visible buttons and their enabled state. Original FUN_004116dc (local copy): btnReplace when the new item is a folder, otherwise btnOverNewer (same position, Visible).
/// FUN_00422870 only disables (Enabled = False, virtual SetEnabled +0x94): when existing = new path, overwrite, overwrite newer and replace folder are disabled;
/// when replace folder is visible, it is disabled if the new item is inside the existing one, and replace folder and overwrite are disabled if the existing one is inside the new item. Resume (btnResume,
/// DFM Visible = False) shows for resumable jobs like the C# version and is enabled only when the existing file is smaller than the new one, like the original.
/// Fixed (user report): unusable buttons used to be hidden, which made the window look empty.
pub(super) fn conflict_buttons(form: &ConflictForm) -> Vec<(ConflictButton, bool)> {
    let same = form
        .source
        .to_string_lossy()
        .eq_ignore_ascii_case(&form.destination.to_string_lossy());
    let mut overwrite = !same;
    let mut replace = !same;
    if form.source_dir {
        if is_sub_folder(&form.destination, &form.source) {
            replace = false;
        }
        if is_sub_folder(&form.source, &form.destination) {
            replace = false;
            overwrite = false;
        }
    }
    let mut buttons = Vec::new();
    if form.allow_resume {
        buttons.push((ConflictButton::Resume, form.can_resume()));
    }
    buttons.push((ConflictButton::Overwrite, overwrite));
    buttons.push((ConflictButton::Skip, true));
    // Original FTP queue (FUN_00467764): btnOverNewer Visible = 1 and btnReplace Visible = 0, whatever the item kinds.
    // Fixed (r169): the FTP window used to show "replace folder" for a remote file against a local folder.
    if form.source_dir && !form.remote {
        buttons.push((ConflictButton::ReplaceFolder, replace));
    } else {
        buttons.push((ConflictButton::OverwriteNewer, !same));
    }
    buttons.push((ConflictButton::Rename, true));
    buttons.push((ConflictButton::Cancel, true));
    buttons
}

// These short transfer commands already have translations in the legacy
// catalog. Prefer an explicit localized dialog title, then the equivalent
// command, before letting the English fallback take over.
fn transfer_title(language: &compat::Language, key: &str, command: &str, fallback: &str) -> String {
    if language.primary_raw(key).is_none() {
        if let Some(local) = language.primary_raw(command) {
            return super::favorites_dialog::access_key(local).0;
        }
    }
    language.text(key, fallback)
}

fn conflict_cancel_caption(language: &compat::Language) -> String {
    let key = "formFileExists.Caption.btnAbort";
    if !matches!(language.code.as_str(), "ko" | "en")
        && language
            .primary_raw(key)
            .is_none_or(|caption| caption == "Stop(&C)" || caption == "&Stop")
        && let Some(cancel) = language.primary_raw("RES.CANCEL")
    {
        return cancel.to_owned();
    }
    language.raw(key).unwrap_or_else(|| "&Cancel".into())
}

fn conflict_button_label(
    form: &ConflictForm,
    language: &compat::Language,
    button: ConflictButton,
) -> String {
    let raw = |key: &str, fallback: &str| {
        language
            .raw(&format!("formFileExists.{key}"))
            .unwrap_or_else(|| fallback.to_owned())
    };
    match button {
        ConflictButton::Overwrite if form.source_dir && form.destination_dir => language
            .raw("RES.MERGE_FOLDER")
            .unwrap_or_else(|| "Mer&ge".into()),
        ConflictButton::Overwrite => raw("Caption.btnOverwrite", "Over&write"),
        ConflictButton::Resume => raw("Caption.btnResume", "Res&ume"),
        ConflictButton::Skip => raw("Caption.btnSkip", "&Skip"),
        ConflictButton::OverwriteNewer => raw("Caption.btnOverNewer", "Overwrite N&ewer"),
        ConflictButton::ReplaceFolder => raw("Caption.btnReplace", "Replac&e Folder"),
        ConflictButton::Rename => raw("Caption.btnRename", "&Rename"),
        ConflictButton::Cancel => conflict_cancel_caption(language),
    }
}

/// Keep every decision and the apply-all checkbox visible on a small viewport.
/// Both comparison rows remain available in one independently scrolling body.
fn compact_conflict_ui(
    ui: &mut egui::Ui,
    form: &mut ConflictForm,
    language: &compat::Language,
    enter: bool,
) -> Option<ConflictChoice> {
    use super::original_dialogs::{
        access_job_colored, compact_button_height, markup_job, take_dialog_char, vcl_wrapped_button,
    };
    let screen = ui.ctx().content_rect();
    let width = (screen.width() - 40.0).clamp(120.0, 545.0);
    let buttons = conflict_buttons(form);
    let labels: Vec<_> = buttons
        .iter()
        .map(|(b, _)| conflict_button_label(form, language, *b))
        .collect();
    let grid = |columns: usize| {
        let bw = (width - 12.0 - (columns - 1) as f32 * 6.0) / columns as f32;
        let heights: Vec<_> = labels
            .chunks(columns)
            .map(|row| compact_button_height(ui, row, bw))
            .collect();
        let h = heights.iter().sum::<f32>() + 5.0 * heights.len() as f32;
        (bw, heights, h)
    };
    let two = grid(2);
    let three = grid(3);
    // Choose the shorter footer at very small heights to leave as much
    // space as possible for comparison details.
    let (columns, (bw, heights, grid_height)) =
        if width >= 240.0 && screen.height() < 300.0 && three.2 < two.2 {
            (3, three)
        } else {
            (2, two)
        };
    let check = language
        .raw("formFileExists.Caption.chkApplyAll")
        .unwrap_or_else(|| "&Apply to all".into());
    let (mut check_job, access) = access_job_colored(ui, &check, None);
    check_job.wrap.max_width = (width - 34.0).max(1.0);
    check_job.wrap.break_anywhere = true;
    let ch = ui
        .fonts_mut(|f| f.layout_job(check_job.clone()).size().y)
        .max(18.0)
        + 4.0;
    let footer = grid_height + ch + 16.0;
    let body_height = (screen.height() - 62.0 - footer).clamp(32.0, 220.0);
    let (area, _) = ui.allocate_exact_size(
        egui::vec2(width, body_height + footer),
        egui::Sense::hover(),
    );
    let at = |x, y, w, h| egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h));
    let text_color = ui.visuals().text_color();
    let text =
        |key: &str, fallback: &str| language.text(&format!("formFileExists.{key}"), fallback);
    let body_rect = at(6.0, 0.0, width - 12.0, body_height);
    ui.scope_builder(egui::UiBuilder::new().max_rect(body_rect), |ui| {
        // egui's default minimum scrolled height is 64 points. It must
        // not expand into the checkbox or the fixed action area.
        ui.set_clip_rect(ui.clip_rect().intersect(body_rect));
        egui::ScrollArea::vertical()
            .id_salt("compact-conflict-details")
            .min_scrolled_height(0.0)
            .max_width(width - 12.0)
            .max_height(body_height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let wrap = (ui.available_width() - 2.0).max(1.0);
                let label = |ui: &mut egui::Ui, s: String, bold: bool| {
                    let font = if bold {
                        egui::FontId::new(
                            13.0,
                            egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into()),
                        )
                    } else {
                        egui::FontId::proportional(13.0)
                    };
                    let mut job = egui::text::LayoutJob::simple(s, font, text_color, wrap);
                    job.wrap.break_anywhere = true;
                    ui.label(job);
                };
                label(
                    ui,
                    text(
                        "Caption.lMsg",
                        "An item with this name already exists at the destination:",
                    ),
                    false,
                );
                let newer = match (form.destination_modified, form.source_modified) {
                    (Some(existing), Some(new)) if existing < new => Some(false),
                    (Some(existing), Some(new)) if existing > new => Some(true),
                    _ => None,
                };
                for (caption, path, directory, size, modified, highlight) in [
                    (
                        text("Caption.lOrgLabel", "Existing item"),
                        &form.destination,
                        form.destination_dir,
                        form.destination_size,
                        form.destination_modified,
                        newer == Some(true),
                    ),
                    (
                        text("Caption.lNewLabel", "Source item"),
                        &form.source,
                        form.source_dir,
                        form.source_size,
                        form.source_modified,
                        newer == Some(false),
                    ),
                ] {
                    ui.separator();
                    label(ui, caption, true);
                    label(ui, path.to_string_lossy().into_owned(), false);
                    if !directory {
                        let mut job = markup_job(
                            &conflict_file_info(size, modified, highlight, language),
                            13.0,
                            text_color,
                            ui.visuals().window_fill(),
                            wrap,
                        );
                        job.wrap.break_anywhere = true;
                        ui.label(job);
                    }
                }
            });
    });
    ui.put(
        at(6.0, body_height + 3.0, width - 12.0, ch),
        egui::Checkbox::new(&mut form.apply_all, check_job),
    );
    if ui.is_enabled() && take_dialog_char(ui.ctx(), access) {
        form.apply_all = !form.apply_all;
    }
    let mut chosen = None;
    let mut y = body_height + ch + 8.0;
    for (row, height) in heights.into_iter().enumerate() {
        for col in 0..columns {
            let i = row * columns + col;
            if let Some(&(button, enabled)) = buttons.get(i) {
                let (_, pressed) = vcl_wrapped_button(
                    ui,
                    at(6.0 + col as f32 * (bw + 6.0), y, bw, height),
                    enabled,
                    &labels[i],
                );
                if pressed && chosen.is_none() {
                    chosen = Some(button.choice());
                }
            }
        }
        y += height + 5.0;
    }
    if enter && chosen.is_none() {
        chosen = buttons
            .into_iter()
            .find(|(_, enabled)| *enabled)
            .map(|(button, _)| button.choice());
    }
    chosen
}

/// Original TfFileExists (ClientWidth 545 x ClientHeight 253) layout: lMsg (20,13), lFileName (20,34 bold),
/// Panel1(17,56 396×155: lOrgLabel·imgOrg·lOrgDir·lOrgFile, Bevel1, lNewLabel·imgNew·lNewDir·lNewFile), chkApplyAll(20,221),
/// right button column (conflict_buttons). Enter = the first enabled button (overwrite), Esc = cancel (close the window).
pub(super) fn conflict_ui(
    ui: &mut egui::Ui,
    form: &mut ConflictForm,
    language: &compat::Language,
    _ko: bool,
    enter: bool,
) -> Option<ConflictChoice> {
    if ui.ctx().content_rect().width() < 610.0 || ui.ctx().content_rect().height() < 340.0 {
        return compact_conflict_ui(ui, form, language, enter);
    }
    let text =
        |key: &str, fallback: &str| language.text(&format!("formFileExists.{key}"), fallback);
    // Compound labels can be much wider than the original English buttons.
    let button_width = (ui.ctx().content_rect().width() - 473.0).clamp(112.0, 238.0);
    let max_button_caption = conflict_buttons(form)
        .iter()
        .map(|(button, _)| {
            super::original_dialogs::caption_width(
                ui,
                &ndr::msgbox::display_caption(&conflict_button_label(form, language, *button)).0,
            )
        })
        .fold(0.0_f32, f32::max);
    // The original desktop column cannot grow past the viewport or wrap
    // into the next action. Use the established measured grid when needed.
    if max_button_caption + 2.0 * ui.spacing().button_padding.x + 4.0 > button_width {
        return compact_conflict_ui(ui, form, language, enter);
    }
    let (area, _) = ui.allocate_exact_size(
        egui::vec2(433.0 + button_width, 253.0),
        egui::Sense::hover(),
    );
    let at = |x: f32, y: f32, w: f32, h: f32| {
        egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h))
    };
    let text_color = ui.visuals().text_color();
    super::original_dialogs::put_left(
        ui,
        at(20.0, 13.0, 390.0, 15.0),
        egui::Label::new(text(
            "Caption.lMsg",
            "A destination folder already contains a file/folder named",
        ))
        .truncate(),
    );
    let name = form
        .source
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    super::original_dialogs::put_left(
        ui,
        at(20.0, 34.0, 390.0, 17.0),
        egui::Label::new(
            RichText::new(name)
                .strong()
                .family(egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into())),
        )
        .truncate(),
    );
    // Panel1 (TNXPaintPanel, CustomDraw): bordered box.
    let panel = at(17.0, 56.0, 396.0, 155.0);
    ui.painter().rect(
        panel,
        4.0,
        ui.visuals().faint_bg_color,
        ui.visuals().widgets.noninteractive.bg_stroke,
        egui::StrokeKind::Inside,
    );
    ui.painter().hline(
        panel.min.x + 11.0..=panel.min.x + 382.0,
        panel.min.y + 72.0,
        ui.visuals().widgets.noninteractive.bg_stroke,
    );
    for (slot, icon) in form.icons.iter().enumerate() {
        if form.textures[slot].is_none() {
            if let Some((width, height, rgba)) =
                icon.as_ref().filter(|(w, h, rgba)| rgba.len() == w * h * 4)
            {
                let image = egui::ColorImage::from_rgba_unmultiplied([*width, *height], rgba);
                form.textures[slot] = Some(ui.ctx().load_texture(
                    format!("conflict-icon-{slot}"),
                    image,
                    Default::default(),
                ));
            }
        }
    }
    // Original FUN_00422314: CompareFileTime(existing, new) wraps the newer side's info text in <c0000FF> (red).
    let newer = match (form.destination_modified, form.source_modified) {
        (Some(existing), Some(new)) if existing < new => Some(false),
        (Some(existing), Some(new)) if existing > new => Some(true),
        _ => None,
    };
    let rows = [
        (
            0.0,
            text("Caption.lOrgLabel", "Existing File:"),
            form.destination.clone(),
            form.destination_dir,
            form.destination_size,
            form.destination_modified,
            newer == Some(true),
        ),
        (
            77.0,
            text("Caption.lNewLabel", "Copying File:"),
            form.source.clone(),
            form.source_dir,
            form.source_size,
            form.source_modified,
            newer == Some(false),
        ),
    ];
    for (slot, (dy, label, path, directory, size, modified, highlight)) in
        rows.into_iter().enumerate()
    {
        let local = |x: f32, y: f32, w: f32, h: f32| {
            egui::Rect::from_min_size(panel.min + egui::vec2(x, y + dy), egui::vec2(w, h))
        };
        super::original_dialogs::put_left(
            ui,
            local(14.0, 9.0, 370.0, 15.0),
            egui::Label::new(
                RichText::new(label)
                    .strong()
                    .family(egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into())),
            )
            .truncate(),
        );
        if let Some(texture) = &form.textures[slot] {
            ui.painter().image(
                texture.id(),
                local(14.0, 31.0 - if slot == 1 { 1.0 } else { 0.0 }, 32.0, 32.0),
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }
        // Original lOrgDir/lNewDir: the folder without the file name (with the trailing "\", FUN_00421f40), epPathEllipsis.
        let folder = path
            .parent()
            .map(|p| {
                let mut s = p.to_string_lossy().into_owned();
                if !s.ends_with('\\') {
                    s.push('\\');
                }
                s
            })
            .unwrap_or_default();
        let folder_font = egui::FontId::proportional(13.0);
        let folder = super::original_dialogs::path_ellipsis(ui, &folder, 324.0, &folder_font);
        super::original_dialogs::put_left(
            ui,
            local(62.0, 30.0, 324.0, 18.0),
            egui::Label::new(RichText::new(folder).font(folder_font)),
        );
        // Original FUN_00422314: for a folder conflict (+0x460) the info text is the full path, otherwise the FUN_00422068 text. The newer side is red.
        let info = if directory {
            let full = path.to_string_lossy().into_owned();
            if highlight {
                format!("<c0000FF>{full}</c>")
            } else {
                full
            }
        } else {
            conflict_file_info(size, modified, highlight, language)
        };
        super::original_dialogs::put_left(
            ui,
            local(62.0, if slot == 0 { 50.0 } else { 49.0 }, 324.0, 18.0),
            egui::Label::new(super::original_dialogs::markup_job(
                &info,
                13.0,
                text_color,
                ui.visuals().faint_bg_color,
                324.0,
            ))
            .truncate(),
        );
    }
    // The original TfFileExists has only buttons and a checkbox, so typing a letter triggers the access key (VCL CM_DIALOGCHAR).
    let raw = |key: &str, fallback: &str| {
        language
            .raw(&format!("formFileExists.{key}"))
            .unwrap_or_else(|| fallback.to_owned())
    };
    super::original_dialogs::access_checkbox(
        ui,
        at(20.0, 221.0, 390.0, 17.0),
        &mut form.apply_all,
        &raw("Caption.chkApplyAll", "&Apply to all"),
    );
    let mut chosen = None;
    for (button, enabled) in conflict_buttons(form) {
        // Original FUN_00422314: for a folder conflict the overwrite button text is MERGE_FOLDER ("폴더 합치기(&G)").
        let label = conflict_button_label(form, language, button);
        let (response, pressed) = super::original_dialogs::vcl_button(
            ui,
            at(425.0, button.top(), button_width, 25.0),
            enabled,
            &label,
        );
        response.on_hover_text(super::favorites_dialog::access_key(&label).0);
        if pressed && chosen.is_none() {
            chosen = Some(button.choice());
        }
    }
    // Enter presses the focused button: the first enabled one in the column (the original opens with btnOverwrite focused, seen in the running
    // original; Skip when overwriting is not possible). Previously Enter always skipped (C# version).
    if enter && chosen.is_none() {
        chosen = conflict_buttons(form)
            .into_iter()
            .find(|(_, enabled)| *enabled)
            .map(|(button, _)| button.choice());
    }
    chosen
}

/// C# result notice style used when a job ends.
#[derive(Clone, Debug)]
pub(super) enum JobReport {
    /// Status line summary, plus an error text window when there are errors (archive, split, join, folder size and so on).
    Generic,
    /// C# ReportFileOperationResult(verb). requested = number of chosen items.
    Transfer {
        verb: (&'static str, &'static str),
        requested: usize,
        clipboard_sequence: Option<u32>,
    },
    /// End of C# DeleteSelectedAsync: skipped = protected items chosen to keep.
    Delete { recycle: bool, skipped: usize },
    /// End of C# ShredAsync.
    Shred,
}

/// An unknown total is not zero percent. Keep the usual progress track
/// and paint a bounded travelling segment without inventing a percentage.
fn indeterminate_segment(rect: egui::Rect, time: f64) -> egui::Rect {
    let padding = (rect.width().min(rect.height()) * 0.2).clamp(0.0, 2.0);
    let inner = rect.shrink(padding);
    let span = (inner.width() * 0.24).max(0.0);
    // Travel only left to right; restart at the left on the next cycle.
    let position = (time / 1.6).rem_euclid(1.0) as f32;
    let left = inner.left() + (inner.width() - span).max(0.0) * position;
    egui::Rect::from_min_size(
        egui::pos2(left, inner.top()),
        egui::vec2(span, inner.height().max(0.0)),
    )
}
/// The slim C-style track is centered in the existing control slot.
fn progress_track(rect: egui::Rect, show_percentage: bool) -> egui::Rect {
    let height = rect.height().min(if show_percentage { 16.0 } else { 9.0 });
    egui::Rect::from_center_size(rect.center(), egui::vec2(rect.width(), height))
}

fn progress_accent(visuals: &egui::Visuals) -> Color32 {
    let base = visuals.selection.stroke.color;
    // Keep the skin's hue, but lift the accent above the normal selection color.
    base.lerp_to_gamma(Color32::WHITE, if visuals.dark_mode { 0.26 } else { 0.10 })
}

/// A small bounded gradient mesh adds the glass-like surface and bright
/// leading edge without extra textures or a stationary zero-width dot.
fn progress_gloss(painter: &egui::Painter, fill: egui::Rect, accent: Color32) {
    let inner = fill.shrink(1.25);
    if inner.width() < 1.0 || inner.height() < 1.0 {
        return;
    }
    let xs = [
        inner.left(),
        (inner.right() - 14.0).max(inner.left()),
        inner.right(),
    ];
    let ys = [inner.top(), inner.center().y, inner.bottom()];
    let mut mesh = egui::epaint::Mesh::default();
    for (row, y) in ys.into_iter().enumerate() {
        let color = match row {
            0 => accent.lerp_to_gamma(Color32::WHITE, 0.38),
            1 => accent,
            _ => accent.gamma_multiply(0.85),
        };
        for (col, x) in xs.into_iter().enumerate() {
            let color = if col == 2 {
                color.lerp_to_gamma(Color32::WHITE, 0.56)
            } else {
                color
            };
            mesh.colored_vertex(egui::pos2(x, y), color);
        }
    }
    for row in 0..2 {
        for col in 0..2 {
            let i = row * 3 + col;
            mesh.add_triangle(i, i + 1, i + 3);
            mesh.add_triangle(i + 1, i + 4, i + 3);
        }
    }
    painter.add(egui::Shape::mesh(mesh));
}

/// Paint one track and one actual fill; a zero-total marquee must never
/// acquire the stock ProgressBar's minimum-width accent.
pub(super) fn file_progress_bar(
    fraction: Option<f32>,
    height: f32,
    show_percentage: bool,
) -> impl egui::Widget {
    move |ui: &mut egui::Ui| {
        let fraction = fraction
            .filter(|n| n.is_finite())
            .map(|n| n.clamp(0.0, 1.0));
        let width = ui.available_size_before_wrap().x.max(1.0);
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
        response.widget_info(|| {
            let mut info = egui::WidgetInfo::new(egui::WidgetType::ProgressIndicator);
            info.value = fraction.map(|n| (n as f64 * 100.0).floor());
            info
        });
        if ui.is_rect_visible(rect) {
            let visuals = ui.visuals();
            let painter = ui.painter().with_clip_rect(rect);
            let rect = progress_track(rect, show_percentage);
            let radius = |r: egui::Rect| (r.height().min(r.width()) / 2.0).clamp(0.0, 3.0);
            painter.rect_filled(rect, radius(rect), visuals.extreme_bg_color);
            painter.rect_stroke(
                rect,
                radius(rect),
                egui::Stroke::new(
                    0.7_f32,
                    visuals
                        .widgets
                        .noninteractive
                        .bg_stroke
                        .color
                        .gamma_multiply(0.6),
                ),
                egui::StrokeKind::Inside,
            );
            let fill = match fraction {
                Some(n) if n > 0.0 => Some(egui::Rect::from_min_size(
                    rect.min,
                    egui::vec2(rect.width() * n, rect.height()),
                )),
                Some(_) => None,
                None => {
                    ui.ctx().request_repaint_after(Duration::from_millis(33));
                    Some(indeterminate_segment(rect, ui.input(|i| i.time)))
                }
            };
            if let Some(fill) = fill.filter(|r| r.is_positive()) {
                let accent = progress_accent(visuals);
                painter.rect_filled(fill, radius(fill), accent);
                progress_gloss(&painter, fill, accent);
            }
            if show_percentage && let Some(n) = fraction {
                painter.text(
                    rect.left_center() + egui::vec2(ui.spacing().item_spacing.x, 0.0),
                    egui::Align2::LEFT_CENTER,
                    format!("{}%", (n * 100.0) as usize),
                    egui::TextStyle::Button.resolve(ui.style()),
                    visuals
                        .override_text_color
                        .unwrap_or(visuals.selection.stroke.color),
                );
            }
        }
        response
    }
}

fn operation_progress_bar(ui: &mut egui::Ui, rect: egui::Rect, fraction: Option<f64>) {
    ui.put(
        rect,
        file_progress_bar(fraction.map(|n| n as f32), rect.height(), false),
    );
}

#[test]
fn progress_bar_paints_no_stationary_accent_at_zero_or_while_preparing() {
    // Verify the actual painted shapes, not only the marquee coordinates.
    fn collect(shape: &egui::Shape, color: egui::Color32, rects: &mut Vec<egui::Rect>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect(shape, color, rects);
                }
            }
            egui::Shape::Rect(r) if r.fill == color => rects.push(r.rect),
            _ => {}
        }
    }
    let base = egui::Color32::from_rgb(19, 181, 107);
    let track = egui::Color32::from_rgb(71, 82, 93);
    let mut visuals = egui::Visuals::dark();
    visuals.selection.bg_fill = base;
    visuals.selection.stroke.color = base;
    let accent = progress_accent(&visuals);
    for fraction in [None, Some(0.0), Some(0.01), Some(0.5), Some(1.0)] {
        let ctx = egui::Context::default();
        ctx.set_visuals(visuals.clone());
        let mut bar_rect = egui::Rect::NOTHING;
        let output = ctx.run(
            egui::RawInput {
                time: Some(0.8),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 160.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.visuals_mut().selection.bg_fill = base;
                    ui.visuals_mut().selection.stroke.color = base;
                    ui.visuals_mut().extreme_bg_color = track;
                    bar_rect = ui
                        .add_sized([320.0, 14.0], file_progress_bar(fraction, 14.0, false))
                        .rect;
                });
            },
        );
        let bar_rect = progress_track(bar_rect, false);
        let mut fills = vec![];
        let mut tracks = vec![];
        for shape in &output.shapes {
            collect(&shape.shape, accent, &mut fills);
            collect(&shape.shape, track, &mut tracks);
        }
        assert_eq!(
            tracks,
            vec![bar_rect],
            "exactly one background: {fraction:?}"
        );
        match fraction {
            None => {
                assert_eq!(fills.len(), 1, "no fixed dot during marquee");
                assert!(fills[0].left() > bar_rect.left() + 20.0);
                assert!(bar_rect.contains_rect(fills[0]));
            }
            Some(0.0) => assert!(fills.is_empty(), "zero must be empty"),
            Some(n) => {
                assert_eq!(fills.len(), 1);
                assert_eq!(fills[0].left(), bar_rect.left());
                assert!((fills[0].width() - bar_rect.width() * n).abs() < 0.01);
            }
        }
    }
}
#[test]
fn batch6781_indeterminate_progress_has_visible_moving_segment() {
    let rect = egui::Rect::from_min_size(egui::pos2(10., 20.), egui::vec2(327., 16.));
    let first = indeterminate_segment(rect, 0.0);
    let last = indeterminate_segment(rect, 1.59);
    assert!(first.width() > 0.0 && first.height() > 0.0 && last.left() > first.left());
    for time in [0.0, 0.3, 1.6, 2.0, 3.2, 100.0] {
        assert!(rect.contains_rect(indeterminate_segment(rect, time)));
    }
    for cycle in 0..3 {
        let t = cycle as f64 * 1.6;
        let positions: Vec<_> = (0..16)
            .map(|i| indeterminate_segment(rect, t + i as f64 * 0.095).left())
            .collect();
        assert!(positions.windows(2).all(|pair| pair[0] <= pair[1]));
    }
}
/// C# FileOperationProgressWindow arguments.
#[derive(Clone, Debug, Default)]
pub(super) struct ProgressInfo {
    pub from: Option<String>,
    pub to: Option<String>,
    pub total_files: Option<u64>,
    pub total_bytes: Option<u64>,
    pub prefer_bytes: bool,
    /// Original progress window caption (COMPRESSING, EXTRACTING, SPLITTING, JOINING). Otherwise chosen by the job kind, or the job title.
    pub caption: Option<String>,
}
impl ProgressInfo {
    fn effective_totals(&self, files: u64, bytes: u64) -> (Option<u64>, Option<u64>) {
        // Advisory counts can become stale if a source changes after scan.
        // Do not pin the bar at 100% or display a false zero remaining.
        (
            self.total_files.filter(|&n| n >= files),
            self.total_bytes.filter(|&n| n >= bytes),
        )
    }
    fn fraction(&self, files: u64, bytes: u64) -> Option<f64> {
        let (total_files, total_bytes) = self.effective_totals(files, bytes);
        if self.prefer_bytes {
            if let Some(n) = total_bytes.filter(|&n| n > 0) {
                return Some(bytes as f64 / n as f64);
            }
        }
        total_files
            .filter(|&n| n > 0)
            .map(|n| files as f64 / n as f64)
    }
}
/// Copy/move never switches back to a marquee. Use actual transferred
/// bytes plus completed items; same-volume atomic renames have a zero
/// byte denominator and count only completed items. Stale totals or
/// rollback must not make the bar run backwards. Completion stays tied
/// to the worker's terminal event, not to an advisory byte count.
fn transfer_display_fraction(previous: f64, info: &ProgressInfo, files: u64, bytes: u64) -> f64 {
    let (total_files, total_bytes) = info.effective_totals(files, bytes);
    let candidate = match (total_files, total_bytes) {
        (Some(f), Some(b)) if f > 0 || b > 0 => {
            Some((files as f64 + bytes as f64) / (f as f64 + b as f64))
        }
        (Some(f), _) if f > 0 => Some(files as f64 / f as f64),
        (_, Some(b)) if b > 0 => Some(bytes as f64 / b as f64),
        _ => None,
    };
    previous.max(candidate.unwrap_or(0.0).clamp(0.0, 0.999))
}

/// A conservative estimate driven by real work, not elapsed time. Unknown
/// branches reserve work proportional to the observed directory cost.
fn inventory_display_fraction(
    previous: f64,
    inventory: fsops::WorkInventory,
    files: u64,
    bytes: u64,
    deleting: bool,
) -> f64 {
    // Small-file overhead matters alongside transferred bytes. Deletion
    // and atomic same-volume moves are naturally item-count driven.
    let overhead = if deleting { 1.0 } else { 64.0 * 1024.0 };
    let work = |files: u64, bytes: u64| {
        files as f64 * overhead + if deleting { 0.0 } else { bytes as f64 }
    };
    let done = work(files, bytes);
    let known = work(inventory.files, inventory.bytes);
    let stale = done > known;
    let exact = inventory.complete() && !stale;
    let total = if exact {
        known
    } else {
        let average = (known / (inventory.resolved.max(1) as f64)).max(overhead);
        known.max(done) + (inventory.pending.max(1) as f64 * average)
    };
    let estimate = if total > 0.0 { done / total } else { 0.0 };
    previous.max(estimate.clamp(0.0, if exact { 0.999 } else { 0.85 }))
}

#[test]
fn incremental_inventory_progress_is_weighted_and_never_reverses() {
    let mut inventory = fsops::WorkInventory {
        files: 64,
        bytes: 8 * 1024 * 1024,
        pending: 2,
        expanded: 1,
        resolved: 2,
        uncertain: false,
    };
    let first = inventory_display_fraction(0.0, inventory, 5, 1024 * 1024, false);
    assert!(first > 0.0 && first < 0.5);
    inventory.files = 1024;
    inventory.bytes *= 8;
    let second = inventory_display_fraction(first, inventory, 5, 1024 * 1024, false);
    assert_eq!(
        first, second,
        "newly found work cannot send the bar backwards"
    );
    inventory.pending = 0;
    assert!(inventory.complete());
    assert!(
        inventory_display_fraction(second, inventory, 512, inventory.bytes / 2, false) > second
    );
    assert!(
        inventory_display_fraction(second, inventory, inventory.files, inventory.bytes, false)
            < 1.0
    );
    assert_eq!(
        inventory_display_fraction(0.0, inventory, 512, u64::MAX, true),
        0.5
    );
}

#[test]
fn transfer_progress_is_determinate_monotonic_and_uses_move_bytes() {
    let mut info = ProgressInfo::default();
    assert_eq!(transfer_display_fraction(0.0, &info, 0, 0), 0.0);
    info.total_files = Some(1);
    info.total_bytes = Some(1000);
    let first = transfer_display_fraction(0.0, &info, 0, 250);
    let second = transfer_display_fraction(first, &info, 0, 600);
    assert!(first > 0.24 && first < 0.26);
    assert!(second > first && second < 0.61);
    assert_eq!(transfer_display_fraction(second, &info, 0, 100), second);
    info.total_files = None;
    info.total_bytes = None;
    assert_eq!(transfer_display_fraction(second, &info, 0, 700), second);
    info.total_files = Some(4);
    info.total_bytes = Some(0);
    assert_eq!(transfer_display_fraction(0.0, &info, 2, 0), 0.5);
    assert!(transfer_display_fraction(0.5, &info, 4, 0) < 1.0);
}

#[test]
fn batch7082_stale_progress_totals_never_claim_completion() {
    let info = ProgressInfo {
        total_files: Some(2),
        total_bytes: Some(10),
        prefer_bytes: true,
        ..Default::default()
    };
    assert_eq!(info.fraction(1, 5), Some(0.5));
    assert_eq!(info.fraction(1, 12), Some(0.5));
    assert_eq!(info.fraction(3, 12), None);
    assert_eq!(info.effective_totals(3, 12), (None, None));
    assert_eq!(info.fraction(2, 10), Some(1.0));
}
/// Original 0x412308 lTo: the folder of the current destination file. If the job reported the destination of the current source file (`current`) (Event::Target), that folder;
/// otherwise the same relative path below the starting source folder (`from`) appended to the starting destination folder (`to`) (`to` when it cannot be derived).
pub(super) fn progress_target_line(
    from: Option<&str>,
    to: Option<&str>,
    current: &str,
    target: Option<&(PathBuf, PathBuf)>,
) -> Option<String> {
    if let Some((_, destination)) =
        target.filter(|(source, _)| source.as_os_str() == std::ffi::OsStr::new(current))
    {
        if let Some(folder) = destination.parent() {
            return Some(folder.to_string_lossy().into_owned());
        }
    }
    let folder = Some(Path::new(current))
        .filter(|p| p.is_absolute())
        .and_then(Path::parent);
    match (from, to, folder) {
        (Some(base), Some(target), Some(folder)) => match folder.strip_prefix(base) {
            Ok(relative) if relative.as_os_str().is_empty() => Some(target.to_owned()),
            Ok(relative) => Some(
                Path::new(target)
                    .join(relative)
                    .to_string_lossy()
                    .into_owned(),
            ),
            Err(_) => Some(target.to_owned()),
        },
        _ => to.map(str::to_owned),
    }
}

/// C# GetFileOperationSourcePath: a folder itself, or the folder containing a file.
pub(super) fn source_folder(path: &Path) -> Option<String> {
    let full = std::path::absolute(path).ok()?;
    // Unknown/redirected/mapped drives may block for seconds on metadata.
    // A presentation-only label must not access those providers on the UI.
    if !native::direct_disk_hint(&full) {
        return Some(full.to_string_lossy().into_owned());
    }
    let metadata = fs::metadata(&full).ok()?;
    let folder = if metadata.is_dir() {
        full
    } else {
        full.parent()?.to_path_buf()
    };
    Some(folder.to_string_lossy().into_owned())
}

/// Original FUN_00411cbc: delete (Recycle Bin or permanent) and shred also open TfProgress (caption RECYCLING / DELETING). The totals arrive
/// from the job (Event::Totals, GetFileListToWork mode 2); shred measures bytes (flag 0x8), the others count items. No destination row.
pub(super) fn delete_progress(paths: &[PathBuf], shred: bool) -> ProgressInfo {
    // This label is presentation-only. Do not perform synchronous remote
    // metadata I/O while opening the deletion progress window.
    let from = if paths.len() == 1 {
        if fsops::is_wsl_unc(&paths[0]) {
            Some(paths[0].to_string_lossy().into_owned())
        } else {
            source_folder(&paths[0])
        }
    } else {
        None
    };
    ProgressInfo {
        from,
        prefer_bytes: shred,
        ..Default::default()
    }
}

/// C# TryGetFlatFileProgressTotals: (count, size) only when all are ordinary files.
pub(super) fn flat_totals(paths: &[PathBuf]) -> Option<(u64, u64)> {
    let mut bytes = 0u64;
    for path in paths {
        let m = fs::symlink_metadata(path).ok()?;
        if m.file_attributes() & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return None;
        }
        bytes = bytes.checked_add(m.len())?;
    }
    (!paths.is_empty()).then_some((paths.len() as u64, bytes))
}

/// Where copy/move was called from (the C# status texts differ).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TransferKind {
    OtherPane,
    Folder,
    Paste,
    Drag,
}

impl App {
    /// Archive Ctrl+C/X: don't flash a full-size, empty "Preparing" dialog for
    /// fast extracts. For long jobs show genuine per-entry progress and a
    /// cancel action. The area animates in and disappears when the job ends.
    pub(super) fn archive_clipboard_progress_ui(&mut self, ctx: &egui::Context) {
        let Some(job) = self.job.as_ref().filter(|j| !j.finished) else {
            return;
        };
        let Some(started) = job.archive_clipboard_started else {
            return;
        };
        let elapsed = started.elapsed();
        let show_after = Duration::from_millis(180);
        if elapsed < show_after {
            ctx.request_repaint_after(show_after - elapsed);
            return;
        }
        let title = job.title.clone();
        let current = job.path.clone();
        let completed = job.files;
        let total = job.progress.as_ref().and_then(|p| p.total_files);
        let cancel_flag = job.cancel.clone();
        let covered = !self.msgboxes.is_empty() || !self.original_dialogs.is_empty();
        // Password and conflict dialogs must remain on top and fully usable.
        if covered {
            return;
        }
        let cancel_text = self.language_pack.text("NDR.OP_TRANSFER_CANCEL", "Cancel");
        let status = if current.is_empty() {
            self.language_pack.text(
                "NDR.OP_TRANSFER_PREPARING_ARCHIVE_ITEMS_FOR_THE_CLIPBOARD",
                "Preparing archive items for the clipboard…",
            )
        } else {
            Path::new(&current)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or(current)
        };
        let count = match total {
            Some(n) => format!("{} / {}", n0(completed as usize), n0(n as usize)),
            None => self
                .language_pack
                .text("NDR.OP_TRANSFER_SCANNING_ARCHIVE", "Scanning archive"),
        };
        let fraction = total
            .filter(|n| *n > 0)
            .map(|n| (completed as f32 / n as f32).clamp(0.0, 1.0));
        let mut cancel = !covered && ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let progress_id = egui::Id::new("ndr-archive-clipboard-progress");
        let drag_offset = ctx
            .data(|data| data.get_temp::<egui::Vec2>(progress_id.with("ndr-drag-offset")))
            .unwrap_or_default();
        egui::Area::new(progress_id)
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, drag_offset)
            .fade_in(true)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(390.0);
                    ui.set_max_width(460.0);
                    let header = ui.heading(&title);
                    // This is a real progress dialog, unlike transient popup
                    // menus/toasts. Its title can be dragged like all other
                    // NDR dialogs without moving the rest of the application.
                    super::drag_title(
                        ui,
                        progress_id,
                        egui::Rect::from_min_max(
                            header.rect.min,
                            egui::pos2(ui.max_rect().right(), header.rect.bottom()),
                        ),
                    );
                    ui.add_space(9.0);
                    ui.label(egui::RichText::new(&status).size(12.0));
                    ui.add_space(6.0);
                    ui.add_sized(
                        [ui.available_width(), 15.0],
                        file_progress_bar(fraction, 15.0, true),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(&count).weak().small());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(!covered, egui::Button::new(&cancel_text))
                                .clicked()
                            {
                                cancel = true;
                            }
                        });
                    });
                });
            });
        if cancel {
            cancel_flag.store(true, Ordering::Relaxed);
        }
        ctx.request_repaint_after(Duration::from_millis(33));
    }

    /// Brief, automatically dismissed completion cue instead of a dialog that
    /// needs another OK. Its last part fades out rather than abruptly blinking.
    pub(super) fn archive_clipboard_notice_ui(&mut self, ctx: &egui::Context) {
        let Some((since, moving)) = self.archive_clipboard_notice else {
            return;
        };
        let elapsed = since.elapsed();
        let lifetime = Duration::from_millis(1100);
        if elapsed >= lifetime {
            self.archive_clipboard_notice = None;
            return;
        }
        let message = if moving {
            self.language_pack.text(
                "NDR.OP_TRANSFER_CLIPBOARD_READY_MOVE",
                "Ready to move · paste to finish",
            )
        } else {
            self.language_pack.text(
                "NDR.OP_TRANSFER_CLIPBOARD_COPIED",
                "Copied to the clipboard",
            )
        };
        egui::Area::new(egui::Id::new("ndr-archive-clipboard-completed"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -56.0))
            .fade_in(true)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.label(egui::RichText::new(format!("✓  {message}")).strong());
                });
            });
        ctx.request_repaint_after(Duration::from_millis(33));
    }
    /// Original FUN_0042bdc4 (copy/move) and FUN_0042c734 (delete): when a job is made from the marks (not drag-and-drop or paste), the pane's marks are
    /// saved to the "last selection" (+0xd08, CopySelection) and cleared (ClearSelection). Without marks the last selection becomes empty. Skin theme.
    pub(super) fn original_take_marks(&mut self, sources: &[PathBuf]) {
        let Some(parent) = sources.first().and_then(|p| p.parent()) else {
            return;
        };
        let order = [self.active, 1 - self.active];
        let Some(i) = order.into_iter().find(|&i| {
            let pane = &self.panes[i];
            pane.archive.is_none()
                && pane.remote.is_none()
                && ndr::names::equals_ignore_case(
                    &pane.path.to_string_lossy(),
                    &parent.to_string_lossy(),
                )
        }) else {
            return;
        };
        self.original_take_pane_marks(i);
    }

    /// Variant of original_take_marks that knows the pane (drag-and-drop: original FUN_004856d8 does CopySelection + ClearSelection on the dragging list after the drop). Skin theme.
    pub(super) fn original_take_pane_marks(&mut self, i: usize) {
        if i > 1 {
            return;
        }
        let pane = &mut self.panes[i];
        self.last_selection[i] = pane
            .selected
            .iter()
            .filter_map(|&row| pane.entries.get(row))
            .filter(|e| !e.drive && !e.is_parent())
            .map(|e| e.path.clone())
            .collect();
        pane.selected.clear();
    }

    /// C# RunLocalFileOperationWithProgress(title, paths, destination, move): progress window and result notice. If an external copy program
    /// is configured, hands over to it (C# TryExternalCopyAsync).
    pub(super) fn local_transfer(
        &mut self,
        sources: Vec<PathBuf>,
        destination: PathBuf,
        moving: bool,
        kind: TransferKind,
    ) {
        let program = self
            .settings
            .flag("UseCopyHandler", false)
            .then(|| compat::expand_setting(&self.settings.text("CopyHandlerPath", "")))
            .filter(|p| !p.trim().is_empty());
        if self.exclusive_io_busy() || (program.is_some() && self.native_jobs_busy()) {
            self.status = self.language_pack.text(
                "NDR.OP_JOB_FINISH_FIRST",
                "Finish the current operation first.",
            );
            return;
        }
        if matches!(kind, TransferKind::OtherPane | TransferKind::Folder) {
            self.original_take_marks(&sources);
        }
        self.remember_destination(&destination);
        if let Some(program) = program {
            self.start_external_copy(program, sources, destination, moving, kind);
        } else {
            let sequence = (moving && kind == TransferKind::Paste)
                .then_some(self.clipboard_sequence)
                .flatten();
            self.local_transfer_native(sources, destination, moving, kind, sequence);
        }
    }
    pub(super) fn local_transfer_native(
        &mut self,
        sources: Vec<PathBuf>,
        destination: PathBuf,
        moving: bool,
        kind: TransferKind,
        clipboard_sequence: Option<u32>,
    ) {
        let (title, verb) = match (moving, kind) {
            (true, _) => (
                transfer_title(
                    &self.language_pack,
                    "NDR.OP_TRANSFER_MOVE_ITEMS",
                    "RES.FUNC_MOVETO",
                    "Move items",
                ),
                ("이동", "move"),
            ),
            (false, TransferKind::Paste) => (
                transfer_title(
                    &self.language_pack,
                    "NDR.OP_TRANSFER_PASTE_ITEMS",
                    "RES.FUNC_EDITPASTE",
                    "Paste items",
                ),
                ("붙여넣기", "paste"),
            ),
            (false, _) => (
                transfer_title(
                    &self.language_pack,
                    "NDR.OP_TRANSFER_COPY_ITEMS",
                    "RES.FUNC_COPYTO",
                    "Copy items",
                ),
                ("복사", "copy"),
            ),
        };
        // Large selections get their totals from the worker. A single
        // selection retains the immediately available progress labels.
        let totals = if sources.len() == 1 && native::direct_disk_hint(&sources[0]) {
            flat_totals(&sources)
        } else {
            None
        };
        let progress = ProgressInfo {
            from: if sources.len() == 1 {
                source_folder(&sources[0])
            } else {
                None
            },
            to: Some(destination.to_string_lossy().into_owned()),
            total_files: totals.map(|t| t.0),
            total_bytes: totals.map(|t| t.1),
            prefer_bytes: true,
            caption: None,
        };
        let report = JobReport::Transfer {
            verb,
            requested: sources.len(),
            clipboard_sequence,
        };
        self.start_job(
            title,
            Operation::Copy {
                sources,
                destination,
                move_files: moving,
            },
            report,
            Some(progress),
        );
    }

    /// Conflict question: answers at once when an apply-to-all answer fits, otherwise FileConflictWindow.
    #[cfg(test)]
    pub(super) fn ask_file_conflict(
        &mut self,
        source: PathBuf,
        destination: PathBuf,
        allow_resume: bool,
        reply: Sender<ConflictChoice>,
    ) {
        let snapshot = fsops::ConflictSnapshot::read(&source, &destination);
        self.ask_file_conflict_snapshot(source, destination, allow_resume, snapshot, reply)
    }
    pub(super) fn ask_file_conflict_snapshot(
        &mut self,
        source: PathBuf,
        destination: PathBuf,
        allow_resume: bool,
        snapshot: fsops::ConflictSnapshot,
        reply: Sender<ConflictChoice>,
    ) {
        let mut form = ConflictForm::from_snapshot(&source, &destination, allow_resume, snapshot);
        let owner = self.job.as_ref().map(|job| job.serial);
        let policy = self
            .job
            .as_ref()
            .and_then(|job| job.conflict_policy)
            .or_else(|| owner.is_none().then_some(self.conflict_all).flatten());
        if let Some(choice) = policy.filter(|c| form.compatible(*c)) {
            let _ = reply.send(choice);
            return;
        }
        // Original FUN_00422314: imgOrg = the existing item, imgNew = the shell icon of the item being copied (SHGetFileInfoW SHGFI_ICON).
        // Avoid shell namespace/provider I/O on the UI for redirected and
        // virtual items. Keep the ordinary local file's exact shell icon.
        let icon = |path: &Path, side: fsops::ConflictSide| {
            if side.virtual_item || !native::direct_disk_hint(path) {
                native::shell_large_type_icon(path, side.directory)
            } else {
                (self.system.large_icon)(path)
            }
        };
        form.icons = [
            icon(&destination, snapshot.destination),
            icon(&source, snapshot.source),
        ];
        let title = self
            .language_pack
            .text("formFileExists.Form.Caption", "Confirm File/Folder Replace");
        self.push_original_dialog(
            title,
            DialogKind::FileConflict(Box::new(form)),
            move |app, result, _| {
                let choice = match result {
                    DialogResult::FileConflict(Some((choice, all))) => {
                        if all && choice != ConflictChoice::Cancel {
                            if let Some(serial) = owner {
                                if let Some(job) = app
                                    .job
                                    .iter_mut()
                                    .chain(&mut app.background_jobs)
                                    .find(|job| job.serial == serial)
                                {
                                    job.conflict_policy = Some(choice);
                                    if let Some(reservation) = &job.reservation
                                        && let Ok(mut policy) = reservation.conflict_policy.lock()
                                    {
                                        *policy = Some(choice);
                                    }
                                }
                            } else {
                                app.conflict_all = Some(choice);
                            }
                        }
                        choice
                    }
                    _ => ConflictChoice::Cancel,
                };
                let _ = reply.send(choice);
            },
        );
    }

    /// Original FUN_0041190c: a TfGetText-style window (TITLE_RENAME_AND_COPY, MSG_RENAME_AND_COPY with %s = original name, initial value = original name).
    /// The FTP transfer queue builds the same window for a remote conflict (FUN_0046736c: the item's PathFindFileNameW, shown from the
    /// worker, which waits on an event for the answer).
    pub(super) fn ask_rename_target(&mut self, name: String, reply: Sender<Option<String>>) {
        let title = self
            .language_pack
            .text("RES.TITLE_RENAME_AND_COPY", "Rename and Copy");
        let message = self
            .language_pack
            .text(
                "RES.MSG_RENAME_AND_COPY",
                "Type a new name.\nThis file will be copied with a new name.\nOriginal filename:%s",
            )
            .replace("%s", &name);
        self.prompt(&title, &message, &name, None, false, move |_, value, _| {
            let _ = reply.send(value);
        });
    }

    /// C# FileOperationErrorDialog: error box (TITLE_FILEOPERROR, error icon), with MSG_WANTTOCONTINUE yes/no when it can continue.
    /// Original FUN_0041468c: MessageBoxW(TITLE_FILEOPERROR, FormatMessageW text or MSG_UNKNOWN_ERROR, 0x42010 = MB_ICONHAND | topmost).
    /// Original FUN_00414590: MessageBoxW(wsprintf(MSG_WANTTOCONTINUE, path), NULL caption, 0x24 = MB_YESNO | MB_ICONQUESTION); IDYES continues.
    /// Callers FUN_00412b00 (file) and FUN_00412fbc (folder item) ask only when work remains after the failed file (fsops `boundary`).
    pub(super) fn ask_file_failure(
        &mut self,
        path: PathBuf,
        message: String,
        can_continue: bool,
        reply: Sender<bool>,
    ) {
        let title = self
            .language_pack
            .text("RES.TITLE_FILEOPERROR", "File Operation Error");
        let detail = if message.trim().is_empty() {
            self.language_pack
                .text(
                    "RES.MSG_UNKNOWN_ERROR",
                    "Unknown error occurred. Error number: %d",
                )
                .replace("%d", "0")
        } else {
            message
        };
        self.system_box(&title.clone(), &detail, MB_OK | MB_ICONHAND, move |app, _, _| {
            if !can_continue {
                let _ = reply.send(true);
                return;
            }
            let prompt = app
                .language_pack
                .text("RES.MSG_WANTTOCONTINUE", "%s\nError occurred while doing operation for this file. Do you want to keep working on the rest of the file/folder(s)?")
                .replace("%s", &path.to_string_lossy());
            app.system_box("", &prompt, MB_YESNO | MB_ICONQUESTION, move |_, answer, _| {
                let _ = reply.send(answer == IDYES);
            });
        });
    }

    /// Original TfProgress (ClientWidth 441 x ClientHeight 143): lFrom (20,23 353x16) and lTo (20,42 353x15) path rows (epPathEllipsis),
    /// lFileName (20,71 317x17, end ellipsis), ProgressBar1 (18,94 327x16), btnCancel (355,90 78x25), lRemaining (18,116), lCount (right edge 345, 116).
    /// Original FUN_00412308 (per file): lFrom = the source file's folder (PathRemoveFileSpecW), lTo = destination folder, lFileName = file name,
    /// lCount = "(%d)" remaining items (total - done). FUN_00412558 (bytes): bar = percentage; for copy/move lRemaining =
    /// StrFormatByteSizeW(remaining bytes). FUN_00411cbc (preparing): lFileName = MSG_*_PREPARING, the other texts empty.
    /// Only in the C# version: the pause button (355,60 above btnCancel), remaining time for jobs without a byte total (in lRemaining's place), the done count when the total is unknown.
    /// Closing the window (x, Esc) requests cancel (C# OnClosing). With another window on top it only draws.
    pub(super) fn file_progress_ui(&mut self, ctx: &egui::Context) {
        // Local copy/move uses independent non-modal windows instead. Never
        // block the two file panes merely because a transfer is running.
        if self
            .job
            .as_ref()
            .is_some_and(|j| !j.finished && j.reservation.is_some())
        {
            return;
        }
        if self
            .job
            .as_ref()
            .is_some_and(|j| !j.finished && j.archive_clipboard_started.is_some())
        {
            self.archive_clipboard_progress_ui(ctx);
            return;
        }
        use super::original_dialogs::{path_ellipsis, put_enabled, put_left};
        let covered = !self.msgboxes.is_empty() || !self.original_dialogs.is_empty();

        let cancel_label = super::favorites_dialog::access_key(
            &self
                .language_pack
                .text("formProgress.Caption.btnCancel", "&Cancel"),
        )
        .0;
        let Some(job) = self.job.as_mut().filter(|j| !j.finished) else {
            return;
        };
        let Some(info) = job.progress.clone() else {
            return;
        };
        // Original rows: the first given path, otherwise the folder of the first reported path.
        if info.from.is_none() && job.from_seen.is_none() && !job.path.is_empty() {
            job.from_seen = Path::new(&job.path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned());
        }
        let from = info.from.clone().or_else(|| job.from_seen.clone());
        // Original 0x412308: per file lFrom = folder of the current source file, lTo = folder of the current destination file (PathRemoveFileSpecW).
        // File jobs (fsops) report the destination file (Event::Target, including names changed by conflicts). For jobs that do not,
        // it is derived from the same relative path below the starting folder (the starting destination folder when it cannot be derived).
        let current_folder = Some(Path::new(&job.path))
            .filter(|p| p.is_absolute())
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let to_line = progress_target_line(
            info.from.as_deref(),
            info.to.as_deref(),
            &job.path,
            job.target.as_ref(),
        );
        let from = current_folder
            .map(|f| f.to_string_lossy().into_owned())
            .or(from);
        let fraction = info.fraction(job.files, job.bytes);
        let (total_files, total_bytes) = info.effective_totals(job.files, job.bytes);
        // lRemaining: original FUN_00412558 = remaining bytes (StrFormatByteSizeW), only when the byte total is known. Initially (FUN_00411cbc) empty.
        let remaining = match total_bytes.filter(|t| *t > 0) {
            Some(total) if info.prefer_bytes => {
                localized_byte_size(&self.language_pack, total.saturating_sub(job.bytes))
            }
            None if info.prefer_bytes && job.bytes > 0 => {
                localized_byte_size(&self.language_pack, job.bytes)
            }
            _ => String::new(),
        };
        // lCount: original "(%d)" = remaining items. When the total is unknown, the done count like the C# version.
        let count = match total_files {
            Some(total) => format!("({})", n0(total.saturating_sub(job.files) as usize)),
            None => format!("({})", n0(job.files as usize)),
        };
        // lFileName: file name. While preparing, the original MSG_*_PREPARING.
        let file_line = if job.path.is_empty() {
            // Original FUN_00411cbc: the preparing text = MSG_COPY/MOVE/DEL_PREPARING by kind. Other jobs use the C# text.
            match &job.report {
                JobReport::Transfer {
                    verb: (_, "move"), ..
                } => self.language_pack.text(
                    "RES.MSG_MOVE_PREPARING",
                    "Preparing for moving file/folder(s)",
                ),
                JobReport::Transfer { .. } => self.language_pack.text(
                    "RES.MSG_COPY_PREPARING",
                    "Preparing for copying file/folder(s)",
                ),
                JobReport::Delete { .. } | JobReport::Shred => self.language_pack.text(
                    "RES.MSG_DEL_PREPARING",
                    "Preparing for deleting file/folder(s)",
                ),
                _ => self.language_pack.text(
                    "NDR.OP_TRANSFER_PREPARING_THE_OPERATION",
                    "Preparing the operation.",
                ),
            }
        } else {
            Path::new(&job.path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| job.path.clone())
        };
        let mut cancel = !covered && ctx.input(|i| i.key_pressed(egui::Key::Escape));
        // Original progress window caption (FUN_00411cbc by kind): COPYING / MOVING / DELETING / RECYCLING. Other jobs use the C# title.
        let caption = match &job.report {
            _ if info.caption.is_some() => info.caption.clone().unwrap_or_default(),
            JobReport::Transfer {
                verb: (_, "move"), ..
            } => self.language_pack.text("RES.MOVING", "Moving..."),
            JobReport::Transfer { .. } => self.language_pack.text("RES.COPYING", "Copying..."),
            JobReport::Delete { recycle: true, .. } => self
                .language_pack
                .text("RES.RECYCLING", "Sending to the RecycleBin..."),
            JobReport::Delete { .. } | JobReport::Shred => {
                self.language_pack.text("RES.DELETING", "Deleting...")
            }
            _ => job.title.clone(),
        };
        super::keep_opaque(ctx, egui::Id::new("ndr-file-progress"));
        let progress_id = egui::Id::new("ndr-file-progress");
        super::movable_modal(ctx, progress_id).show(ctx, |ui| {
            ui.set_width(441.0);
            if super::modal_title_bar(ui, progress_id, &caption, None) {
                cancel = true;
            }
            ui.separator();
            let (area, _) = ui.allocate_exact_size(egui::vec2(441.0, 143.0), egui::Sense::hover());
            let at = |x: f32, y: f32, w: f32, h: f32| {
                egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h))
            };
            let font = egui::FontId::proportional(13.0);
            for (top, height, value) in [
                (23.0, 16.0, from.as_deref()),
                (42.0, 15.0, to_line.as_deref()),
            ] {
                if let Some(value) = value.filter(|v| !v.trim().is_empty()) {
                    let shown = path_ellipsis(ui, value, 353.0, &font);
                    put_left(
                        ui,
                        at(20.0, top, 353.0, height),
                        egui::Label::new(RichText::new(shown).font(font.clone())),
                    );
                }
            }
            put_left(
                ui,
                at(20.0, 71.0, 317.0, 17.0),
                egui::Label::new(RichText::new(&file_line).font(font.clone())).truncate(),
            );
            operation_progress_bar(ui, at(18.0, 94.0, 327.0, 16.0), fraction);
            // Original btnCancelClick (0x451528): only sets the cancel flag (buttons and text stay; the job stops at its next check point).
            if put_enabled(
                ui,
                at(355.0, 90.0, 78.0, 25.0),
                true,
                egui::Button::new(&cancel_label),
            )
            .clicked()
            {
                cancel = true;
            }
            put_left(
                ui,
                at(18.0, 116.0, 268.0, 14.0),
                egui::Label::new(RichText::new(&remaining).size(12.0)).truncate(),
            );
            ui.painter().text(
                area.min + egui::vec2(345.0, 116.0),
                egui::Align2::RIGHT_TOP,
                &count,
                egui::FontId::proportional(12.0),
                ui.visuals().text_color(),
            );
        });
        if covered {
            return;
        }
        if cancel {
            job.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Keep the original progress layout and centered placement, with
    /// independent non-modal windows for copy, move and deletion.
    pub(super) fn concurrent_transfers_ui(&mut self, ctx: &egui::Context) {
        use super::original_dialogs::{path_ellipsis, put_enabled, put_left};
        let cancel_label = super::favorites_dialog::access_key(
            &self
                .language_pack
                .text("formProgress.Caption.btnCancel", "&Cancel"),
        )
        .0;
        let jobs = self
            .job
            .iter_mut()
            .chain(self.background_jobs.iter_mut())
            .filter(|job| !job.finished && job.reservation.is_some());
        for job in jobs {
            let id = egui::Id::new(("ndr-transfer-progress", job.serial));
            let moving = job.reservation.as_ref().is_some_and(|r| r.moving);
            let deleting = matches!(&job.report, JobReport::Delete { .. });
            let caption = match &job.report {
                JobReport::Delete { recycle: true, .. } => self
                    .language_pack
                    .text("RES.RECYCLING", "Sending to the RecycleBin..."),
                JobReport::Delete { .. } => self.language_pack.text("RES.DELETING", "Deleting..."),
                _ if moving => self.language_pack.text("RES.MOVING", "Moving..."),
                _ => self.language_pack.text("RES.COPYING", "Copying..."),
            };
            let Some(info) = job.progress.as_ref() else {
                continue;
            };
            let current_folder = Path::new(&job.path)
                .is_absolute()
                .then(|| Path::new(&job.path).parent())
                .flatten()
                .map(Path::to_path_buf);
            let from = current_folder
                .map(|p| p.to_string_lossy().into_owned())
                .or_else(|| info.from.clone())
                .or_else(|| job.from_seen.clone());
            let to_line = progress_target_line(
                info.from.as_deref(),
                info.to.as_deref(),
                &job.path,
                job.target.as_ref(),
            );
            let (total_files, total_bytes) = info.effective_totals(job.files, job.bytes);
            let mut estimated = job.inventory.is_some_and(|i| {
                !i.complete() || i.files < job.files || (!deleting && i.bytes < job.bytes)
            }) || (total_files.is_none()
                && (deleting || total_bytes.is_none()));
            let measured_fraction = if let Some(inventory) = job.inventory {
                inventory_display_fraction(0.0, inventory, job.files, job.bytes, deleting)
            } else if deleting {
                info.fraction(job.files, job.bytes)
                    .unwrap_or(0.0)
                    .clamp(0.0, 0.999)
            } else {
                transfer_display_fraction(0.0, info, job.files, job.bytes)
            };
            // If expanding the inventory lowered the computed fraction,
            // the held display remains visibly approximate until it catches up.
            estimated |= job.transfer_progress_shown > measured_fraction + 0.005;
            job.transfer_progress_shown = job.transfer_progress_shown.max(measured_fraction);
            let fraction = Some(job.transfer_progress_shown);
            let remaining = match total_bytes.filter(|n| *n > 0) {
                Some(total) if info.prefer_bytes => {
                    localized_byte_size(&self.language_pack, total.saturating_sub(job.bytes))
                }
                None if info.prefer_bytes && job.bytes > 0 => {
                    localized_byte_size(&self.language_pack, job.bytes)
                }
                _ => String::new(),
            };
            let percentage = format!(
                "{}{}%",
                if estimated { "~" } else { "" },
                (job.transfer_progress_shown * 100.0).floor() as u32
            );
            let remaining = if remaining.is_empty() {
                percentage
            } else {
                format!("{percentage}  {remaining}")
            };
            let count = match total_files {
                Some(total) => format!("({})", n0(total.saturating_sub(job.files) as usize)),
                None => format!("({})", n0(job.files as usize)),
            };
            let file_line = if job.path.is_empty() {
                if deleting {
                    self.language_pack.text(
                        "RES.MSG_DEL_PREPARING",
                        "Preparing for deleting file/folder(s)",
                    )
                } else {
                    self.language_pack.text(
                        if moving {
                            "RES.MSG_MOVE_PREPARING"
                        } else {
                            "RES.MSG_COPY_PREPARING"
                        },
                        if moving {
                            "Preparing for moving file/folder(s)"
                        } else {
                            "Preparing for copying file/folder(s)"
                        },
                    )
                }
            } else {
                Path::new(&job.path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| job.path.clone())
            };
            let mut cancel = false;
            // Same centered starting position and title-drag offset mechanism
            // as the original NDR modal. Each independent job has its own id,
            // so users can move overlapping windows without moving the others.
            let offset = ctx
                .data(|d| d.get_temp::<egui::Vec2>(id.with("ndr-drag-offset")))
                .unwrap_or_default();
            // Same popup frame and centered position as the original modal,
            // but as a normal Area: it can be dragged independently and does
            // not consume input in the file panes behind the progress dialog.
            egui::Area::new(id)
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_CENTER, offset)
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_width(441.0);
                        if super::modal_title_bar(ui, id, &caption, None) {
                            cancel = true;
                        }
                        ui.separator();
                        let (area, _) =
                            ui.allocate_exact_size(egui::vec2(441.0, 143.0), egui::Sense::hover());
                        let at = |x: f32, y: f32, w: f32, h: f32| {
                            egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h))
                        };
                        let font = egui::FontId::proportional(13.0);
                        for (top, height, value) in [
                            (23.0, 16.0, from.as_deref()),
                            (42.0, 15.0, to_line.as_deref()),
                        ] {
                            if let Some(value) = value.filter(|v| !v.trim().is_empty()) {
                                let shown = path_ellipsis(ui, value, 353.0, &font);
                                put_left(
                                    ui,
                                    at(20.0, top, 353.0, height),
                                    egui::Label::new(RichText::new(shown).font(font.clone())),
                                );
                            }
                        }
                        put_left(
                            ui,
                            at(20.0, 71.0, 317.0, 17.0),
                            egui::Label::new(RichText::new(&file_line).font(font.clone()))
                                .truncate(),
                        );
                        operation_progress_bar(ui, at(18.0, 94.0, 327.0, 16.0), fraction);
                        if put_enabled(
                            ui,
                            at(355.0, 90.0, 78.0, 25.0),
                            true,
                            egui::Button::new(&cancel_label),
                        )
                        .clicked()
                        {
                            cancel = true;
                        }
                        put_left(
                            ui,
                            at(18.0, 116.0, 268.0, 14.0),
                            egui::Label::new(RichText::new(&remaining).size(12.0)).truncate(),
                        );
                        ui.painter().text(
                            area.min + egui::vec2(345.0, 116.0),
                            egui::Align2::RIGHT_TOP,
                            &count,
                            egui::FontId::proportional(12.0),
                            ui.visuals().text_color(),
                        );
                    });
                });
            if cancel {
                job.cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Result notice when a job ends (Event::Finished). The job remains in its finished state (it does not block the next job).
    /// NexusFile/NDR completion cue (original FUN_0043d9fc).
    /// Keep this path shared between regular jobs and encrypted vault jobs so
    /// both respect the same setting, packaged WAV and Windows beep fallback.
    pub(super) fn play_operation_completion_sound(&self) {
        if self.settings.flag("PlayCompletionSound", true)
            && !(self.system.play_wave)(Some(&self.resources.join("complete.wav")))
        {
            native::completion_sound();
        }
    }

    pub(super) fn report_job(&mut self, cancelled: bool) {
        let Some(job) = self.job.as_ref() else { return };
        let report = job.report.clone();
        let errors = job.errors.clone();
        let fatal = job.fatal.clone();
        let comment_warning = job.delete_comment_warning.clone();
        let (files, interactive, skipped, title) =
            (job.files, job.interactive, job.skipped, job.title.clone());
        let (chime, custom_status, bytes) = (job.chime, job.custom_status, job.bytes);
        let unreported: Vec<String> = errors
            .iter()
            .skip(interactive.min(errors.len()))
            .cloned()
            .collect();
        // After creating an archive, put the cursor on it in the new listing of the pane that shows it.
        if let Some((pane, output)) = self.archive_focus.take() {
            let in_pane = output.parent().is_some_and(|folder| {
                ndr::names::equals_ignore_case(
                    &folder.to_string_lossy(),
                    &self.panes[pane].path.to_string_lossy(),
                )
            });
            if !cancelled
                && fatal.is_none()
                && output.exists()
                && in_pane
                && self.panes[pane].archive.is_none()
            {
                self.pending_focus[pane] =
                    output.file_name().map(|n| n.to_string_lossy().into_owned());
            }
        }
        self.refresh(0);
        self.refresh(1);
        self.ftp_queue_done();
        // Match the actual terminal outcome, not a merely started task or a
        // completion sound (which users may disable). One notice per batch.
        if !cancelled {
            if let Some(error) = &fatal {
                self.error_notice_operation(
                    self.language_pack
                        .text("NDR.OP_TRANSFER_OPERATION_FAILED", "Operation failed"),
                    error.clone(),
                );
            } else if !errors.is_empty() || skipped > 0 {
                self.warning_notice_operation(
                    self.language_pack
                        .text("NDR.OP_TRANSFER_PARTIAL", "Operation partially completed"),
                    super::file_commands::operation_format(
                        &self.language_pack,
                        "NDR.OP_TRANSFER_PARTIAL_DETAIL",
                        "{0} completed · {1} errors · {2} skipped",
                        &[&files, &errors.len(), &skipped],
                    ),
                );
            } else if let Some((count, detail)) = &comment_warning {
                // The deleted file is gone; a separate nonmodal warning
                // describes the failed comment maintenance. Never claim
                // the selected files could not be deleted.
                let title = match &report {
                    JobReport::Delete { recycle: true, .. } => self
                        .language_pack
                        .text("NDR.OP_TRANSFER_RECYCLE_DONE", "Moved to Recycle Bin"),
                    JobReport::Delete { .. } => self
                        .language_pack
                        .text("NDR.OP_TRANSFER_DELETE_DONE", "Delete completed"),
                    JobReport::Shred => self
                        .language_pack
                        .text("NDR.OP_TRANSFER_SHRED_DONE", "Shredding completed"),
                    _ => self
                        .language_pack
                        .text("NDR.OP_TRANSFER_PARTIAL", "Operation partially completed"),
                };
                self.warning_notice_operation(title, format!("descript.dat ({count}): {detail}"));
            } else {
                let completion = match &report {
                    JobReport::Transfer { verb, .. } => {
                        if verb.1.eq_ignore_ascii_case("move")
                            || verb.1.eq_ignore_ascii_case("moving")
                        {
                            Some(
                                self.language_pack
                                    .text("NDR.OP_TRANSFER_MOVE_DONE", "Move completed"),
                            )
                        } else {
                            Some(
                                self.language_pack
                                    .text("NDR.OP_TRANSFER_COPY_DONE", "Copy completed"),
                            )
                        }
                    }
                    JobReport::Delete { recycle: true, .. } => Some(
                        self.language_pack
                            .text("NDR.OP_TRANSFER_RECYCLE_DONE", "Moved to Recycle Bin"),
                    ),
                    JobReport::Delete { .. } => Some(
                        self.language_pack
                            .text("NDR.OP_TRANSFER_DELETE_DONE", "Delete completed"),
                    ),
                    JobReport::Shred => Some(
                        self.language_pack
                            .text("NDR.OP_TRANSFER_SHRED_DONE", "Shredding completed"),
                    ),
                    JobReport::Generic if chime && !custom_status => Some(
                        self.language_pack
                            .text("NDR.OP_TRANSFER_DONE", "Operation completed"),
                    ),
                    _ => None,
                };
                if let Some(completion) =
                    completion.filter(|_| files > 0 || matches!(report, JobReport::Generic))
                {
                    self.completion_notice_operation(
                        completion,
                        super::file_commands::operation_format(
                            &self.language_pack,
                            "NDR.OP_TRANSFER_DONE_DETAIL",
                            "{0} items processed · {1}",
                            &[&files, &format_size(bytes)],
                        ),
                    );
                }
            }
        }
        match report {
            JobReport::Generic => {
                if chime && !cancelled && errors.is_empty() && fatal.is_none() {
                    self.play_operation_completion_sound();
                }
                if let Some(message) = &fatal {
                    let shown = self.archive_error_text(message);
                    self.system_box("NDR", &shown, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
                }
                if custom_status {
                    return;
                }
                let cancel = if cancelled {
                    self.language_pack
                        .text("NDR.OP_TRANSFER_CANCELLED_SUFFIX", " (cancelled)")
                } else {
                    String::new()
                };
                let error_summary = if errors.is_empty() {
                    String::new()
                } else {
                    super::file_commands::operation_format(
                        &self.language_pack,
                        "NDR.OP_TRANSFER_ERROR_COUNT_SUFFIX",
                        " · {0} errors",
                        &[&errors.len()],
                    )
                };
                self.status = super::file_commands::operation_format(
                    &self.language_pack,
                    "NDR.OP_TRANSFER_GENERIC_SUMMARY",
                    "{0}: {1} files, {2}{3}{4}",
                    &[&title, &files, &format_size(bytes), &cancel, &error_summary],
                );
                if !errors.is_empty() {
                    self.show_error_text(&title, &errors);
                }
            }
            JobReport::Transfer {
                verb,
                requested,
                clipboard_sequence,
            } => {
                let v = match verb.1 {
                    "move" | "moving" => {
                        self.language_pack.text("NDR.OP_TRANSFER_VERB_MOVE", "move")
                    }
                    "paste" => self
                        .language_pack
                        .text("NDR.OP_TRANSFER_VERB_PASTE", "paste"),
                    _ => self.language_pack.text("NDR.OP_TRANSFER_VERB_COPY", "copy"),
                };
                let initial_v = capitalize(&v);
                if let Some(message) = fatal {
                    let caption = super::file_commands::operation_format(
                        &self.language_pack,
                        "NDR.OP_TRANSFER_ERROR_TITLE",
                        "{0} error",
                        &[&initial_v],
                    );
                    self.system_box(&caption, &message, MB_OK | MB_ICONHAND, |_, _, _| {});
                    self.status = super::file_commands::operation_format(
                        &self.language_pack,
                        "NDR.OP_TRANSFER_NOT_FINISHED",
                        "The {0} operation did not finish.",
                        &[&v],
                    );
                    return;
                }
                if cancelled {
                    self.status = super::file_commands::operation_format(
                        &self.language_pack,
                        "NDR.OP_TRANSFER_CANCELLED",
                        "The {0} operation was cancelled. Completed items were kept.",
                        &[&v],
                    );
                    return;
                }
                if !errors.is_empty() {
                    let mut details = unreported
                        .iter()
                        .take(30)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\r\n");
                    if unreported.len() > 30 {
                        details += &super::file_commands::operation_format(
                            &self.language_pack,
                            "NDR.OP_TRANSFER_MORE_ERRORS",
                            "\r\nand {0} more",
                            &[&n0(unreported.len() - 30)],
                        );
                    }
                    if skipped > 0 {
                        details += &super::file_commands::operation_format(
                            &self.language_pack,
                            "NDR.OP_TRANSFER_SKIPPED_BY_CHOICE",
                            "\r\n\r\nItems skipped by choice: {0}",
                            &[&n0(skipped)],
                        );
                    }
                    if !unreported.is_empty() || skipped > 0 {
                        let caption = super::file_commands::operation_format(
                            &self.language_pack,
                            "NDR.OP_TRANSFER_ERRORS_TITLE",
                            "Some items failed to {0} ({1})",
                            &[&v, &n0(errors.len())],
                        );
                        self.system_box(
                            &caption,
                            &details,
                            MB_OK | MB_ICONEXCLAMATION,
                            |_, _, _| {},
                        );
                    }
                    self.status = super::file_commands::operation_format(
                        &self.language_pack,
                        "NDR.OP_TRANSFER_FAILED_SUMMARY",
                        "{0} finished: {1} requested, {2} failed, {3} skipped",
                        &[&initial_v, &n0(requested), &n0(errors.len()), &n0(skipped)],
                    );
                    return;
                }
                if skipped > 0 {
                    self.status = super::file_commands::operation_format(
                        &self.language_pack,
                        "NDR.OP_TRANSFER_SKIPPED_SUMMARY",
                        "{0} finished: skipped {1} item(s).",
                        &[&initial_v, &n0(skipped)],
                    );
                    return;
                }
                if clipboard_sequence.is_some() && clipboard_sequence == self.clipboard_sequence {
                    self.clipboard = None;
                    self.clipboard_sequence = None;
                }
                self.status = super::file_commands::operation_format(
                    &self.language_pack,
                    "NDR.OP_TRANSFER_DONE_SUMMARY",
                    "Finished: {0} {1} requested item(s).",
                    &[&v, &n0(requested)],
                );
                self.play_operation_completion_sound();
            }
            JobReport::Delete { recycle, skipped } => {
                let failed = errors.len() + usize::from(fatal.is_some());
                let summary = if skipped > 0 {
                    super::file_commands::operation_format(
                        &self.language_pack,
                        "NDR.OP_TRANSFER_DELETE_SKIPPED",
                        " Skipped {0}.",
                        &[&n0(skipped)],
                    )
                } else {
                    String::new()
                };
                let completed = n0(files as usize);
                self.status = match (cancelled, recycle) {
                    (true, _) => super::file_commands::operation_format(
                        &self.language_pack,
                        "NDR.OP_TRANSFER_DELETE_STOPPED",
                        "Deletion stopped. Completed {0}, failed {1}.",
                        &[&completed, &n0(failed)],
                    ),
                    (false, true) => super::file_commands::operation_format(
                        &self.language_pack,
                        "NDR.OP_TRANSFER_RECYCLE_SUMMARY",
                        "Moved {0} item(s) to the Recycle Bin.{1} Failed {2}.",
                        &[&completed, &summary, &n0(failed)],
                    ),
                    (false, false) => super::file_commands::operation_format(
                        &self.language_pack,
                        "NDR.OP_TRANSFER_DELETE_SUMMARY",
                        "Deleted {0} item(s).{1} Failed {2}.",
                        &[&completed, &summary, &n0(failed)],
                    ),
                };
                if !cancelled && failed == 0 && skipped == 0 && files > 0 {
                    self.play_operation_completion_sound();
                }
                if let Some((count, detail)) = &comment_warning {
                    // Keep the information available even when completion
                    // toasts are disabled; actual deletion failures remain
                    // in the original error dialog below.
                    self.status
                        .push_str(&format!(" | descript.dat ({count}): {detail}"));
                }
                let mut rest = unreported;
                rest.extend(fatal);
                if !rest.is_empty() {
                    let title = self.language_pack.text(
                        "NDR.OP_TRANSFER_ITEMS_THAT_COULD_NOT_BE_DELETED",
                        "Items that could not be deleted",
                    );
                    self.show_error_text(&title, &rest);
                }
            }
            JobReport::Shred => {
                let mut all = errors;
                all.extend(fatal);
                if all.is_empty() {
                    self.status = self
                        .language_pack
                        .text("NDR.OP_TRANSFER_SHREDDING_FINISHED", "Shredding finished.");
                    self.play_operation_completion_sound();
                    if let Some((count, detail)) = &comment_warning {
                        self.status
                            .push_str(&format!(" | descript.dat ({count}): {detail}"));
                    }
                } else {
                    let title = self.language_pack.text(
                        "NDR.OP_TRANSFER_SOME_ITEMS_COULD_NOT_BE_SHREDDED",
                        "Some items could not be shredded.",
                    );
                    self.text = Some(TextDocument {
                        title,
                        text: all.join("\r\n"),
                    });
                }
            }
        }
    }

    /// C# TextWindow (title, 500 error rows + "... N more errors").
    fn show_error_text(&mut self, title: &str, errors: &[String]) {
        let mut text = errors
            .iter()
            .take(500)
            .map(|e| self.archive_error_text(e))
            .collect::<Vec<_>>()
            .join("\r\n");
        if errors.len() > 500 {
            text += &super::file_commands::operation_format(
                &self.language_pack,
                "NDR.OP_TRANSFER_MORE_ERRORS_TRUNCATED",
                "\r\n… {0} more errors",
                &[&n0(errors.len() - 500)],
            );
        }
        self.text = Some(TextDocument {
            title: title.into(),
            text,
        });
    }

    /// C# TryExternalCopyAsync: with UseCopyHandler and an existing CopyHandlerPath file (environment variables expanded), hands over to that program and returns true.
    /// KillCopy (GUI) and kc (console) take an ANSI list file, TeraCopy 4+ uses SendTo for multi-item copies, the rest get "Copy|Move source|*list destination /Close".
    /// When the program ends both panes refresh and a status text is written like C#. Failures show a warning box (C# RunSafely).
    fn start_external_copy(
        &mut self,
        program: String,
        mut sources: Vec<PathBuf>,
        destination: PathBuf,
        moving: bool,
        kind: TransferKind,
    ) {
        // Capture relative paths before the user navigates another pane.
        for source in &mut sources {
            if let Ok(full) = std::path::absolute(&*source) {
                *source = full;
            }
        }
        let destination = std::path::absolute(&destination).unwrap_or(destination);
        let program = std::path::absolute(&program)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or(program);
        self.external_copy_scope = Some(pane_chrome::FolderMutationScope::external_transfer(
            &sources,
            &destination,
            moving,
        ));
        self.sync_folder_size_activity();
        self.status = super::file_commands::operation_format(
            &self.language_pack,
            "NDR.OP_TRANSFER_EXTERNAL_PROCESSING",
            "External copy handler is processing {0} item(s).",
            &[&n0(sources.len())],
        );
        let clipboard_sequence = (moving && kind == TransferKind::Paste)
            .then_some(self.clipboard_sequence)
            .flatten();
        let runner = self.program_runner;
        let tx = self.async_tx.clone();
        let language = self.language_pack.clone();
        let spawned = thread::Builder::new()
            .name("ndr-external-copy".into())
            .spawn(move || {
                // The handler itself and its source metadata may be on an
                // unavailable redirector. No provider probes on the UI.
                let paths = if Path::new(&program).is_file() {
                    external_source_paths(&sources)
                } else {
                    None
                };
                let Some(paths) = paths.filter(|p| !p.is_empty()) else {
                    let _ = tx.send(AsyncResult::ExternalCopyFallback {
                        sources,
                        destination,
                        moving,
                        kind,
                        clipboard_sequence,
                    });
                    return;
                };
                let target = destination.to_string_lossy().into_owned();
                let name = Path::new(&program)
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                let kill_gui = name.contains("killcopy");
                let kill_console = name == "kc";
                let count = paths.len();
                let done = match (kind, moving) {
                    (TransferKind::OtherPane, false) => {
                        Some(super::file_commands::operation_format(
                            &language,
                            "NDR.OP_TRANSFER_EXTERNAL_COPIED",
                            "Copied {0} item(s).",
                            &[&n0(count)],
                        ))
                    }
                    (TransferKind::OtherPane, true) => {
                        Some(super::file_commands::operation_format(
                            &language,
                            "NDR.OP_TRANSFER_EXTERNAL_MOVED",
                            "Moved {0} item(s).",
                            &[&n0(count)],
                        ))
                    }
                    (TransferKind::Drag, false) => Some(super::file_commands::operation_format(
                        &language,
                        "NDR.OP_TRANSFER_EXTERNAL_DRAG_COPIED",
                        "Copied {0} dragged item(s).",
                        &[&n0(count)],
                    )),
                    (TransferKind::Drag, true) => Some(super::file_commands::operation_format(
                        &language,
                        "NDR.OP_TRANSFER_EXTERNAL_DRAG_MOVED",
                        "Moved {0} dragged item(s).",
                        &[&n0(count)],
                    )),
                    _ => None,
                };
                let teracopy = !moving
                    && paths.len() >= 2
                    && name.contains("teracopy")
                    && native::file_major_version(Path::new(&program)).is_some_and(|v| v >= 4)
                    && {
                        let estimate = program.len() * 2
                            + target.len() * 2
                            + 256
                            + paths.iter().map(|p| p.len() * 2 + 8).sum::<usize>();
                        estimate < 30_000
                    };
                let move_evidence =
                    clipboard_sequence.and_then(|_| external_move_snapshot(&sources));
                let result = run_external_copy(
                    &language,
                    runner,
                    &program,
                    &paths,
                    &target,
                    moving,
                    kill_gui,
                    kill_console,
                    teracopy,
                );
                // A handler may return after submitting work to another process.
                // Preserve cut marks unless the post-operation path evidence
                // agrees with the pre-operation source metadata.
                let clipboard_sequence = clipboard_sequence.filter(|_| {
                    result.is_ok()
                        && move_evidence.as_ref().is_some_and(|evidence| {
                            external_move_paths_confirmed(evidence, &destination)
                        })
                });
                let _ = tx.send(AsyncResult::ExternalCopy {
                    result,
                    status: done,
                    clipboard_sequence,
                });
            });
        if let Err(error) = spawned {
            self.external_copy_done(Err(error.to_string()), None, clipboard_sequence);
        }
    }

    pub(super) fn external_copy_fallback(
        &mut self,
        sources: Vec<PathBuf>,
        destination: PathBuf,
        moving: bool,
        kind: TransferKind,
        clipboard_sequence: Option<u32>,
    ) {
        // Transfer ownership on the UI thread before admitting the native job.
        self.external_copy_scope = None;
        self.local_transfer_native(sources, destination, moving, kind, clipboard_sequence);
        self.sync_folder_size_activity();
    }

    pub(super) fn external_copy_done(
        &mut self,
        result: Result<(), String>,
        status: Option<String>,
        clipboard_sequence: Option<u32>,
    ) {
        if let Some(scope) = self.external_copy_scope.take() {
            self.invalidate_folder_mutations(&scope);
        }
        self.sync_folder_size_activity();
        self.refresh(0);
        self.refresh(1);
        match result {
            Ok(()) => {
                if clipboard_sequence.is_some() && clipboard_sequence == self.clipboard_sequence {
                    self.clipboard = None;
                    self.clipboard_sequence = None;
                }
                if let Some(status) = status {
                    self.status = status;
                }
                self.completion_notice_operation(
                    self.language_pack.text(
                        "NDR.OP_TRANSFER_EXTERNAL_FILE_OPERATION_COMPLETED",
                        "External file operation completed",
                    ),
                    self.status.clone(),
                );
            }
            Err(message) => {
                self.error_notice_operation(
                    self.language_pack.text(
                        "NDR.OP_TRANSFER_EXTERNAL_FILE_OPERATION_FAILED",
                        "External file operation failed",
                    ),
                    message.clone(),
                );
                self.system_box("NDR", &message, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
            }
        }
    }
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().collect::<String>() + chars.as_str())
        .unwrap_or_default()
}

/// This is only conservative evidence for clearing the cut clipboard.
/// It is not a content-integrity proof or a detached-process lifecycle
/// guarantee. Unknown provider errors must not be treated as absence.
struct ExternalMoveEntry {
    path: PathBuf,
    directory: bool,
    bytes: u64,
}
fn external_move_snapshot(sources: &[PathBuf]) -> Option<Vec<ExternalMoveEntry>> {
    if sources.is_empty() {
        return None;
    }
    sources
        .iter()
        .map(|source| {
            let metadata = fs::symlink_metadata(source).ok()?;
            if fsops::is_reparse(&metadata) || (!metadata.is_file() && !metadata.is_dir()) {
                return None;
            }
            Some(ExternalMoveEntry {
                path: source.clone(),
                directory: metadata.is_dir(),
                bytes: metadata.len(),
            })
        })
        .collect()
}
fn external_move_paths_confirmed(sources: &[ExternalMoveEntry], destination: &Path) -> bool {
    !sources.is_empty()&&sources.iter().all(|source|{
        let Some(name)=source.path.file_name() else{return false;};
        let target=destination.join(name);
        if fsops::operation_path_key(&source.path)==fsops::operation_path_key(&target){return false;}
        if !matches!(fs::symlink_metadata(&source.path),Err(error) if error.kind()==std::io::ErrorKind::NotFound){return false;}
        fs::symlink_metadata(&target).is_ok_and(|metadata|
            !fsops::is_reparse(&metadata)&&metadata.is_dir()==source.directory
            &&(source.directory||(metadata.is_file()&&metadata.len()==source.bytes)))
    })
}

#[test]
fn batch8461_external_exit_does_not_prove_cut_completed() {
    let root = list_path("qa").unwrap();
    fs::create_dir(&root).unwrap();
    let source = root.join("src");
    let target = root.join("dst");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&target).unwrap();
    let a = source.join("a.txt");
    let b = source.join("b.txt");
    fs::write(&a, b"a").unwrap();
    fs::write(&b, b"b").unwrap();
    fs::write(target.join("a.txt"), b"old").unwrap();
    let evidence = external_move_snapshot(&[a.clone(), b.clone()]).unwrap();
    assert!(
        !external_move_paths_confirmed(&evidence, &target),
        "exit with source still present"
    );
    fs::remove_file(&a).unwrap();
    assert!(
        !external_move_paths_confirmed(&evidence, &target),
        "partial move"
    );
    fs::rename(&b, target.join("b.txt")).unwrap();
    assert!(
        !external_move_paths_confirmed(&evidence, &target),
        "pre-existing wrong-length destination"
    );
    fs::write(target.join("a.txt"), b"a").unwrap();
    assert!(external_move_paths_confirmed(&evidence, &target));
    fs::remove_file(target.join("a.txt")).unwrap();
    fs::create_dir(target.join("a.txt")).unwrap();
    assert!(
        !external_move_paths_confirmed(&evidence, &target),
        "destination type mismatch"
    );
    assert!(!external_move_paths_confirmed(&[], &target));
    assert!(external_move_snapshot(&[a]).is_none());
    fs::remove_dir_all(root).unwrap();
}

/// Linear deduplication, retaining original order and exact Linux names.
fn external_source_paths(sources: &[PathBuf]) -> Option<Vec<String>> {
    let mut seen = std::collections::HashSet::with_capacity(sources.len());
    let mut paths = Vec::with_capacity(sources.len());
    for source in sources {
        let full = source.to_string_lossy().into_owned();
        let key = fsops::operation_path_key(source);
        if seen.insert(key) {
            // Never silently submit a subset and report the entire cut as done.
            if !source.exists() {
                return None;
            }
            paths.push(full);
        }
    }
    Some(paths)
}
/// Temporary list file name (C# ndr-copy-{Guid:N}). Never truncate a
/// pre-existing file and never fall back to a predictable random name.
fn list_path(extension: &str) -> Result<PathBuf, String> {
    let mut bytes = [0u8; 16];
    native::random_bytes(&mut bytes)?;
    Ok(std::env::temp_dir().join(format!(
        "ndr-copy-{}.{extension}",
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    )))
}
fn write_external_list(
    file: &Path,
    paths: &[String],
    ansi: bool,
    cleanup: &mut Option<PathBuf>,
) -> Result<(), String> {
    use std::io::Write;
    let opened = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(file)
        .map_err(|e| e.to_string())?;
    *cleanup = Some(file.to_owned());
    let mut writer = std::io::BufWriter::new(opened);
    if !ansi {
        writer
            .write_all(b"\xef\xbb\xbf")
            .map_err(|e| e.to_string())?;
    }
    for path in paths {
        if path.contains(['\r', '\n', '\0']) {
            return Err(
                "External copy list cannot represent a path containing a newline or NUL.".into(),
            );
        }
        if ansi {
            let bytes=ndr::split::ansi_bytes(path).ok_or("KillCopy reads file lists using the current Windows ANSI code page, which cannot represent one or more selected paths. Use a Unicode-capable handler such as TeraCopy for these paths.")?;
            writer.write_all(&bytes).map_err(|e| e.to_string())?;
        } else {
            writer
                .write_all(path.as_bytes())
                .map_err(|e| e.to_string())?;
        }
        writer.write_all(b"\r\n").map_err(|e| e.to_string())?;
    }
    writer.flush().map_err(|e| e.to_string())
}
#[test]
fn batch7741_external_list_uses_exclusive_creation_and_keeps_bom_and_order() {
    let file = list_path("txt").unwrap();
    let paths = vec!["a".into(), "b".into()];
    let mut cleanup = None;
    write_external_list(&file, &paths, false, &mut cleanup).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"\xef\xbb\xbfa\r\nb\r\n");
    let mut other = None;
    assert!(write_external_list(&file, &["replace".into()], false, &mut other).is_err());
    assert!(other.is_none());
    assert_eq!(fs::read(&file).unwrap(), b"\xef\xbb\xbfa\r\nb\r\n");
    fs::remove_file(&file).unwrap();
    assert!(write_external_list(&file, &["bad\nname".into()], false, &mut cleanup).is_err());
    assert_eq!(cleanup.as_ref(), Some(&file));
    fs::remove_file(file).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn run_external_copy(
    language: &compat::Language,
    runner: fn(&Path, &[String], &Path) -> Result<i32, String>,
    program: &str,
    paths: &[String],
    target: &str,
    moving: bool,
    kill_gui: bool,
    kill_console: bool,
    teracopy: bool,
) -> Result<(), String> {
    let directory = Path::new(program)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let mut list = None;
    let result = (|| {
        let mut args = Vec::new();
        if kill_gui || kill_console {
            // KillCopy reads the list in the current ANSI code page.
            let file = list_path("lst")?;
            write_external_list(&file, paths, true, &mut list)?;
            let shown = file.to_string_lossy().into_owned();
            if kill_gui {
                args.push(format!(
                    "/{shown}/{target}/{}",
                    if moving { " -m" } else { "" }
                ));
            } else {
                args.push(shown);
                args.push(target.to_owned());
                if moving {
                    args.push("-m".into());
                }
            }
            let code = runner(Path::new(program), &args, &directory).map_err(|e| {
                super::file_commands::operation_format(
                    language,
                    "NDR.OP_TRANSFER_KILLCOPY_START_ERR",
                    "KillCopy could not be started. {0}",
                    &[&e],
                )
            })?;
            if code != 0 {
                return Err(super::file_commands::operation_format(
                    language,
                    "NDR.OP_TRANSFER_KILLCOPY_EXIT_ERR",
                    "KillCopy exited with error code {0}.",
                    &[&code],
                ));
            }
            return Ok(());
        }
        if teracopy {
            args.extend(["SendTo".to_owned(), target.to_owned(), "/Close".to_owned()]);
            args.extend(paths.iter().cloned());
        } else {
            args.push(if moving { "Move" } else { "Copy" }.into());
            if paths.len() == 1 {
                args.push(paths[0].clone());
            } else {
                let file = list_path("txt")?;
                write_external_list(&file, paths, false, &mut list)?;
                args.push(format!("*{}", file.display()));
            }
            args.push(target.to_owned());
            args.push("/Close".into());
        }
        let code = runner(Path::new(program), &args, &directory)?;
        if code != 0 {
            return Err(super::file_commands::operation_format(
                language,
                "NDR.OP_TRANSFER_EXTERNAL_EXIT_ERR",
                "External copy handler exited with error code {0}.",
                &[&code],
            ));
        }
        Ok(())
    })();
    if let Some(file) = list {
        let _ = fs::remove_file(file);
    }
    result
}

/// Runs the program directly and waits until it ends (C# UseShellExecute = false, WaitForExitAsync).
pub(super) fn run_program(
    program: &Path,
    args: &[String],
    directory: &Path,
) -> Result<i32, String> {
    let mut command = std::process::Command::new(program);
    command.args(args);
    if directory.is_dir() {
        command.current_dir(directory);
    }
    command
        .status()
        .map(|s| s.code().unwrap_or(-1))
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod localized_caption_tests {
    use super::*;

    #[test]
    fn transfer_titles_reuse_local_commands_only_if_dialog_title_is_missing() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages");
        let ja = compat::Language::load(&dir, "ja");
        let en = compat::Language::load(&dir, "en");
        let title = |language: &compat::Language| {
            transfer_title(
                language,
                "NDR.OP_TRANSFER_COPY_ITEMS",
                "RES.FUNC_COPYTO",
                "Copy items",
            )
        };
        assert_eq!(title(&ja), "コピー");
        assert_eq!(title(&en), "Copy items");
        assert_eq!(conflict_cancel_caption(&ja), "キャンセル(&C)");
        assert_eq!(conflict_cancel_caption(&en), "Stop(&C)");
    }
}
