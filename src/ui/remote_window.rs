//! C# RemoteWindow (NDR remote connection, 1060x720) + RemoteTransferProgressWindow + RemotePermissionsWindow + NexusFileFtpHostService.
//! Connection row (protocol FTP/FTPS (initial)/SFTP, host (recent hosts list), port, user, password, connect/disconnect, for quick connect "add to FTP site list" and
//! passive mode), local (back/forward/up/path/go/refresh, "Computer" = drive list) and remote (back/up/path/go/refresh) lists, ▲▼ in the middle (ShowVerticalBar),
//! status text and download/upload/upload chosen folder.../close at the bottom. Remote list right-click menu = new remote folder, rename, delete, change permissions.
//! Transfers use a progress window (pause/resume, details/brief, abort). Closing the window disconnects, and if something was downloaded the opening pane moves to that local folder.
//! Difference (HANDOFF): transfers use the Rust remote module (download to a temp name then rename, name checks), and the progress bar is indeterminate when the file size is unknown.
//! FTP remote commands send only the Rust safe control command list. An English UI shows all window text in English (C# is partly Korean).
use super::combo_focus::ComboRowUi as _;
use super::dialog_focus::ButtonUi as _;
use super::grid::{self, Column, GridState, GridView};
use super::original_dialogs::{DeleteWarningChoice, DeleteWarningMode, DialogKind, DialogResult};
use super::*;
use ndr::fsops::ConflictChoice;
use ndr::msgbox::{IDCANCEL, IDYES, MB_ICONEXCLAMATION, MB_OK, MB_YESNO, MB_YESNOCANCEL};
use ndr::remote::{Client, Config, RemoteEntry};
use ndr::shortcut_bindings::{self as bindings, Modifiers as KeyMods};
use serde_json::{Value, json};
use std::collections::VecDeque;

/// Computer (drive list) path of C# FileSystemService.
pub(super) const DRIVES: &str = "::drives::";
/// PaneState.HistoryCapacity.
const HISTORY_CAPACITY: usize = 20;

// Keep network/server replies and OS diagnostics verbatim. The backend also
// exposes a finite set of NDR validation reasons as legacy String errors;
// classify those exact reasons here, rather than replacing arbitrary text.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RemoteValidation {
    ControlCharacters,
    AuthFailed,
    Disconnected,
    RegularUploadFile,
    RegularUploadItem,
    ProtectedDeletePath,
    ProtectedReplacement,
    ModeRange,
    PortRange,
    MissingHost,
}
impl RemoteValidation {
    fn classify(detail: &str) -> Option<Self> {
        Some(match detail {
            "Remote paths and commands cannot contain control characters" => {
                Self::ControlCharacters
            }
            "SSH authentication failed" => Self::AuthFailed,
            "Connection is closed; reconnect before continuing" => Self::Disconnected,
            "Upload source must be a regular file" => Self::RegularUploadFile,
            "Upload source is not a regular file or directory" => Self::RegularUploadItem,
            "Refusing recursive delete of a root or dot path" => Self::ProtectedDeletePath,
            "Refusing to replace a directory or symbolic link" => Self::ProtectedReplacement,
            "Permission mode must be within 0000..7777 octal" => Self::ModeRange,
            "Remote port must be between 1 and 65535" => Self::PortRange,
            "Host is required" => Self::MissingHost,
            _ => return None,
        })
    }
    fn key(self) -> &'static str {
        match self {
            Self::ControlCharacters => "NDR.NET_CONTROL_CHARACTERS",
            Self::AuthFailed => "NDR.NET_SSH_AUTH_FAILED",
            Self::Disconnected => "NDR.NET_RECONNECT_REQUIRED",
            Self::RegularUploadFile => "NDR.NET_UPLOAD_REQUIRES_REGULAR_FILE",
            Self::RegularUploadItem => "NDR.NET_UPLOAD_REQUIRES_REGULAR_ITEM",
            Self::ProtectedDeletePath => "NDR.NET_DELETE_PROTECTED_PATH",
            Self::ProtectedReplacement => "NDR.NET_REPLACE_PROTECTED_PATH",
            Self::ModeRange => "NDR.NET_PERMISSION_MODE_RANGE",
            Self::PortRange => "NDR.NET_PORT_RANGE",
            Self::MissingHost => "NDR.NET_HOST_REQUIRED",
        }
    }
}

pub(super) fn remote_error_text(language: &compat::Language, detail: &str) -> String {
    RemoteValidation::classify(detail).map_or_else(
        || detail.to_owned(),
        |reason| language.text(reason.key(), detail),
    )
}

/// Interpolate one named template without reprocessing literal host/path/diagnostic data.
pub(super) fn net_template(template: String, args: &[(&str, &str)]) -> String {
    let mut output = String::with_capacity(template.len());
    let mut rest = template.as_str();
    while let Some((before, after)) = rest.split_once('{') {
        output.push_str(before);
        if let Some((key, tail)) = after.split_once('}') {
            if let Some((_, value)) = args.iter().find(|(arg, _)| *arg == key) {
                output.push_str(value);
                rest = tail;
                continue;
            }
        }
        output.push('{');
        rest = after;
    }
    output.push_str(rest);
    output
}

/// .NET "N0".
pub(super) fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, c) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// C# RemoteSiteProfile (one entry of the RemoteSites setting).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SiteProfile {
    pub name: String,
    pub protocol: String,
    pub host: String,
    pub port: i64,
    pub user: String,
    pub encrypted_password: String,
    pub remote_directory: String,
    pub passive: bool,
    pub encoding_name: String,
    pub private_key_path: String,
    pub encrypted_key_passphrase: String,
    pub known_host_fingerprint: String,
}

impl Default for SiteProfile {
    fn default() -> Self {
        Self {
            name: String::new(),
            protocol: "FTP".into(),
            host: String::new(),
            port: 21,
            user: String::new(),
            encrypted_password: String::new(),
            remote_directory: "/".into(),
            passive: true,
            encoding_name: "UTF-8".into(),
            private_key_path: String::new(),
            encrypted_key_passphrase: String::new(),
            known_host_fingerprint: String::new(),
        }
    }
}

impl SiteProfile {
    pub(super) fn from_json(value: &Value) -> Self {
        let d = Self::default();
        let text = |key: &str, fallback: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or(fallback)
                .to_owned()
        };
        Self {
            name: text("Name", &d.name),
            protocol: text("Protocol", &d.protocol),
            host: text("Host", &d.host),
            port: value.get("Port").and_then(Value::as_i64).unwrap_or(d.port),
            user: text("User", &d.user),
            encrypted_password: text("EncryptedPassword", ""),
            remote_directory: text("RemoteDirectory", &d.remote_directory),
            passive: value
                .get("Passive")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            encoding_name: text("EncodingName", &d.encoding_name),
            private_key_path: text("PrivateKeyPath", ""),
            encrypted_key_passphrase: text("EncryptedKeyPassphrase", ""),
            known_host_fingerprint: text("KnownHostFingerprint", ""),
        }
    }

    pub(super) fn to_json(&self) -> Value {
        json!({
            "Name": self.name, "Protocol": self.protocol, "Host": self.host, "Port": self.port, "User": self.user,
            "EncryptedPassword": self.encrypted_password, "RemoteDirectory": self.remote_directory, "Passive": self.passive,
            "EncodingName": self.encoding_name, "PrivateKeyPath": self.private_key_path,
            "EncryptedKeyPassphrase": self.encrypted_key_passphrase, "KnownHostFingerprint": self.known_host_fingerprint,
        })
    }
}

pub(super) fn load_sites(settings: &ndr::settings::Settings) -> Vec<SiteProfile> {
    settings
        .values
        .get("RemoteSites")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(SiteProfile::from_json).collect())
        .unwrap_or_default()
}

pub(super) fn store_sites(settings: &mut ndr::settings::Settings, sites: &[SiteProfile]) {
    settings.values.insert(
        "RemoteSites".into(),
        Value::Array(sites.iter().map(SiteProfile::to_json).collect()),
    );
}

/// NexusFileFtpHostService.PrepareHost: if "ftp://" appears anywhere, up to 256 characters from UTF-16 position 6 (the URL is not decoded).
pub(super) fn prepare_host(host: &str) -> String {
    if !host.contains("ftp://") {
        return host.to_owned();
    }
    let units: Vec<u16> = host.encode_utf16().collect();
    let length = 256.min(units.len().saturating_sub(6));
    String::from_utf16_lossy(&units[6..6 + length])
}

/// NexusFileFtpHostService.ParsePort: StrToIntExW(text, 0), 21 when unreadable.
pub(super) fn parse_port(text: &str) -> i64 {
    native::str_to_int_ex(text).map_or(21, i64::from)
}

/// QuickConnectProtocol: SFTP when FTP is chosen and the port is exactly 22.
fn quick_connect_protocol(selected: &str, port: i64) -> String {
    if selected == "FTP" && port == 22 {
        "SFTP".into()
    } else {
        selected.into()
    }
}

/// RemoteWindow.ParentPath.
pub(super) fn parent_path(path: &str) -> String {
    let clean = path.trim_end_matches('/');
    match clean.rfind('/') {
        Some(at) if at > 0 => clean[..at].to_owned(),
        _ => "/".into(),
    }
}

/// SafeLocalName: only the last name part; "", "." and ".." are rejected.
fn safe_local_name(name: &str) -> Option<String> {
    let safe = name.rsplit(['/', '\\']).next().unwrap_or("");
    if safe.is_empty() || safe == "." || safe == ".." {
        return None;
    }
    Some(safe.to_owned())
}

/// egui key -> WPF Key name (for ShortcutBindingService comparisons).
pub(super) fn wpf_key(key: egui::Key) -> Option<String> {
    use egui::Key;
    Some(match key {
        Key::ArrowLeft => "Left".into(),
        Key::ArrowRight => "Right".into(),
        Key::ArrowUp => "Up".into(),
        Key::ArrowDown => "Down".into(),
        Key::Backspace => "Back".into(),
        Key::Minus => "OemMinus".into(),
        Key::Plus | Key::Equals => "OemPlus".into(),
        Key::Comma => "OemComma".into(),
        Key::Period => "OemPeriod".into(),
        _ => {
            let name = key.name();
            if name.len() == 1 && name.as_bytes()[0].is_ascii_digit() {
                format!("D{name}")
            } else {
                name.to_owned()
            }
        }
    })
}

/// Whether any key pressed this frame matches the definition (id).
pub(super) fn pressed(ctx: &egui::Context, settings: &ndr::settings::Settings, id: &str) -> bool {
    ctx.input(|i| {
        i.events.iter().any(|event| match event {
            egui::Event::Key {
                key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } => {
                let mods = KeyMods {
                    ctrl: modifiers.ctrl,
                    alt: modifiers.alt,
                    shift: modifiers.shift,
                };
                wpf_key(*key).is_some_and(|name| bindings::matches(settings, id, &name, mods))
            }
            _ => false,
        })
    })
}

/// One local list row (the parts of C# FileItem this window uses).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct LocalRow {
    pub name: String,
    pub kind: String,
    pub size_text: String,
    pub modified_text: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_parent: bool,
    pub is_drive: bool,
}

/// C# RemoteEntry.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct RemoteRow {
    pub name: String,
    pub kind: String,
    pub size_text: String,
    pub modified_text: String,
    pub remote_path: String,
    pub mode: Option<u32>,
    pub size: Option<u64>,
    pub is_dir: bool,
    pub is_parent: bool,
}

/// C# FileSystemService.ListLocal(path, hidden, no descriptions): the drive list, or ".." + folders + files.
pub(super) fn list_local(
    path: &str,
    show_hidden: bool,
    language: &compat::Language,
) -> Result<Vec<LocalRow>, String> {
    if path == DRIVES {
        return Ok(native::drives()
            .into_iter()
            .filter(|root| root.is_dir())
            .map(|root| LocalRow {
                name: root.to_string_lossy().into_owned(),
                kind: localized_drive_kind(language, native::drive_type_name(&root)),
                size_text: String::new(),
                modified_text: String::new(),
                path: root,
                is_dir: true,
                is_parent: false,
                is_drive: true,
            })
            .collect());
    }
    let full = std::path::absolute(path).map_err(|e| e.to_string())?;
    if !full.is_dir() {
        return Err(format!(
            "{}: {}",
            language.text("NDR.NET_FOLDER_NOT_FOUND", "Folder not found"),
            full.display()
        ));
    }
    let mut rows = Vec::new();
    if let Some(parent) = full.parent() {
        rows.push(LocalRow {
            name: "..".into(),
            kind: language.text("RES.FUNC_GOTOPARENT", "Parent folder"),
            size_text: String::new(),
            modified_text: String::new(),
            path: parent.to_path_buf(),
            is_dir: true,
            is_parent: true,
            is_drive: false,
        });
    }
    let now = std::time::SystemTime::now();
    let entries = ndr::fsops::list_dir(&full, show_hidden)?;
    let row = |e: &Entry| LocalRow {
        name: e.name.clone(),
        kind: if e.is_dir {
            language.text("RES.FOLDER", "Folder")
        } else {
            ndr::listing::type_name(&e.name, false, language.code.eq_ignore_ascii_case("ko"))
        },
        size_text: if e.is_dir {
            String::new()
        } else {
            ndr::parity::format_size(e.size, "Auto", true)
        },
        modified_text: ndr::listing::date_text(
            e.modified,
            "yyyy-MM-dd",
            "HH:mm",
            false,
            language.code.eq_ignore_ascii_case("ko"),
            now,
        ),
        path: e.path.to_path_buf(),
        is_dir: e.is_dir,
        is_parent: false,
        is_drive: false,
    };
    rows.extend(entries.iter().filter(|e| e.is_dir).map(row));
    rows.extend(entries.iter().filter(|e| !e.is_dir).map(row));
    Ok(rows)
}

/// Rows of C# LoadListingAsync: folders first, by name (case-insensitive), ".." at the top unless at "/".
#[cfg(test)]
pub(super) fn remote_rows(directory: &str, entries: &[RemoteEntry], ko: bool) -> Vec<RemoteRow> {
    let current = compat::Language::load(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages"),
        if ko { "ko" } else { "en" },
    );
    remote_rows_localized(directory, entries, &current)
}

fn remote_rows_localized(
    directory: &str,
    entries: &[RemoteEntry],
    language: &compat::Language,
) -> Vec<RemoteRow> {
    let now = std::time::SystemTime::now();
    let mut rows: Vec<RemoteRow> = entries
        .iter()
        .map(|e| RemoteRow {
            name: e.name.clone(),
            kind: if e.is_dir {
                language.text("RES.FOLDER", "Folder")
            } else {
                language.text("NDR.NET_FILE", "File")
            },
            size_text: if e.is_dir {
                String::new()
            } else {
                ndr::parity::format_size(e.size, "Auto", true)
            },
            modified_text: e
                .modified
                .map(|s| {
                    ndr::listing::date_text(
                        Some(std::time::UNIX_EPOCH + Duration::from_secs(s.max(0) as u64)),
                        "yyyy-MM-dd",
                        "HH:mm",
                        false,
                        language.code.eq_ignore_ascii_case("ko"),
                        now,
                    )
                })
                .unwrap_or_default(),
            remote_path: format!("{}/{}", directory.trim_end_matches('/'), e.name),
            mode: e.mode,
            size: (!e.is_dir).then_some(e.size),
            is_dir: e.is_dir,
            is_parent: false,
        })
        .collect();
    rows.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    if directory != "/" {
        rows.insert(
            0,
            RemoteRow {
                name: "..".into(),
                kind: language.text("RES.FUNC_GOTOPARENT", "Parent folder"),
                size_text: String::new(),
                modified_text: String::new(),
                remote_path: String::new(),
                mode: None,
                size: None,
                is_dir: true,
                is_parent: true,
            },
        );
    }
    rows
}

/// Functions that touch the outside (servers, file dialogs) (swapped in tests).
#[derive(Clone, Copy)]
pub(super) struct RemoteHooks {
    pub connect: fn(&Config) -> Result<Client, String>,
    /// Multi-file open dialog (title, initial folder).
    pub open_files: fn(&str, Option<&Path>) -> Vec<PathBuf>,
    /// Connection of the original pane FTP mode (ftp_pane::PaneFs). A fake remote folder in tests.
    pub pane_connect: fn(&Config) -> Result<Box<dyn super::ftp_pane::PaneFs>, String>,
}

impl Default for RemoteHooks {
    fn default() -> Self {
        Self {
            connect: Client::connect,
            open_files: ndr::file_dialogs::open_files,
            pane_connect: super::ftp_pane::connect_client,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Busy {
    Connecting,
    Listing,
    Navigating,
    Working,
}

/// What to do after an action from the remote list right-click menu.
#[derive(Clone, Debug)]
enum RemoteOp {
    Refresh,
    /// After delete: reread and select the remaining items.
    Delete {
        remaining: HashSet<String>,
    },
    /// After permissions: reread, select the remaining items and show the status text.
    Permissions {
        remaining: HashSet<String>,
        status: String,
        failures: Vec<String>,
    },
}

#[derive(Clone, Debug)]
enum TransferKind {
    Download { destination: String },
    Upload,
    UploadFolder { name: String },
}

/// ▲ (upload the chosen local items) does a folder upload per folder, then the files in order.
#[derive(Clone, Debug)]
enum UploadStep {
    Folder(PathBuf),
    Files(Vec<PathBuf>),
}

enum RemoteEvent {
    LocalListed {
        version: u64,
        path: String,
        history: Option<usize>,
        result: Result<Vec<LocalRow>, String>,
    },
    Connected {
        session: u64,
        client: Client,
        path: String,
    },
    ConnectFailed {
        session: u64,
        error: String,
        config: Box<Config>,
    },
    Listed {
        session: u64,
        listing: u64,
        path: String,
        result: Result<Vec<RemoteEntry>, String>,
    },
    Navigated {
        session: u64,
        previous: String,
        remember: bool,
        result: Result<(String, Option<String>), String>,
    },
    Done {
        session: u64,
        op: RemoteOp,
        result: Result<(), String>,
        caption: String,
    },
    Progress {
        path: String,
        bytes: u64,
        total: Option<u64>,
        completed: usize,
    },
    TransferDone {
        session: u64,
        kind: TransferKind,
        result: Result<(), String>,
        cancelled: bool,
        completed: usize,
        transferred: usize,
        warnings: usize,
    },
}

pub(super) struct RemoteForm {
    language: Arc<compat::Language>,
    pub protocol: usize,
    pub host: String,
    pub port: String,
    pub user: String,
    pub password: String,
    pub recent_hosts: Vec<String>,
    pub add_to_sites: bool,
    pub passive: bool,
    pub profile: Option<SiteProfile>,
    /// The opening pane (moved to the downloaded local folder on close).
    pub pane: usize,
    client: Option<Arc<Mutex<Client>>>,
    pub connected: bool,
    pub busy: Option<Busy>,
    session: u64,
    listing_version: u64,
    local_version: u64,
    pub remote_path: String,
    pub remote_path_box: String,
    pub remote_history: Vec<String>,
    pub items: Vec<RemoteRow>,
    pub remote_grid: GridState,
    pub listing_valid: bool,
    listed_path: Option<String>,
    pending_status: Option<String>,
    pending_select: Option<HashSet<String>>,
    pub local_path: String,
    pub local_path_box: String,
    pub local_items: Vec<LocalRow>,
    pub local_grid: GridState,
    pub local_history: Vec<String>,
    pub local_index: Option<usize>,
    pub local_loading: bool,
    show_hidden: bool,
    show_vertical_bar: bool,
    pub focus_remote: bool,
    pub status: String,
    pub downloaded: bool,
    tx: Sender<RemoteEvent>,
    rx: Receiver<RemoteEvent>,
    uploads: VecDeque<UploadStep>,
    /// SFTP server keys the user chose to trust in this connection.
    accepted_fingerprint: Option<String>,
}

pub(super) const PROTOCOLS: [&str; 3] = ["FTP", "FTPS", "SFTP"];

impl RemoteForm {
    fn protocol_name(&self) -> &'static str {
        PROTOCOLS[self.protocol.min(2)]
    }
    /// Whether the quick connect options (add to site list, passive mode, notice) are visible.
    pub(super) fn quick_options_visible(&self) -> bool {
        self.profile.is_none() && self.protocol < 2
    }
    pub(super) fn selected_remote(&self) -> Vec<RemoteRow> {
        self.remote_grid
            .selected_in_order()
            .into_iter()
            .filter_map(|i| self.items.get(i))
            .filter(|r| !r.is_parent)
            .cloned()
            .collect()
    }
    pub(super) fn selected_local(&self) -> Vec<LocalRow> {
        self.local_grid
            .selected_in_order()
            .into_iter()
            .filter_map(|i| self.local_items.get(i))
            .filter(|r| !r.is_parent)
            .cloned()
            .collect()
    }
    /// SelectedItem (cursor row, otherwise the first selected row).
    fn current_remote(&self) -> Option<RemoteRow> {
        let index = self
            .remote_grid
            .cursor
            .filter(|c| self.remote_grid.selected.contains(c))
            .or_else(|| self.remote_grid.selected_in_order().first().copied())?;
        self.items.get(index).cloned()
    }
    fn current_local(&self) -> Option<LocalRow> {
        let index = self
            .local_grid
            .cursor
            .filter(|c| self.local_grid.selected.contains(c))
            .or_else(|| self.local_grid.selected_in_order().first().copied())?;
        self.local_items.get(index).cloned()
    }
    fn local_box_text(&self) -> String {
        if self.local_path == DRIVES {
            self.language.text("NDR.NET_LOCAL_DRIVES", "Computer")
        } else {
            self.local_path.clone()
        }
    }
}

/// Window buttons and keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RemoteAction {
    Protocol(usize),
    Connect,
    Disconnect,
    LocalBack,
    LocalForward,
    LocalUp,
    LocalGo,
    LocalRefresh,
    LocalOpen,
    RemoteBack,
    RemoteUp,
    RemoteGo,
    RemoteRefresh,
    RemoteOpen,
    UploadSelected,
    Download,
    Upload,
    UploadFolder,
    Close,
    NewFolder,
    Rename,
    Delete,
    Permissions,
}

/// Draws the window (labels are passed by the caller from the language file).
pub(super) struct RemoteLabels {
    pub connect: String,
    pub disconnect: String,
    pub download: String,
    pub upload: String,
    pub add_to_sites: String,
    pub passive: String,
    pub password_notice: String,
    pub back: String,
    pub forward: String,
    pub menu: [String; 4],
    /// Original TfFTPQuickConnect lURL, lPort, lUser, lPassword ("A&ddress:" and so on, without &).
    pub fields: [String; 4],
    /// C# ApplyLegacyVerticalTransferIcons: the skin [VertBar] vbbtnimgs/vbbtnoverimgs (vertbarbtns.png / _over) strips. Cell 0 = upload, cell 1 = download.
    pub transfer_icons: [Option<egui::TextureHandle>; 2],
}

pub(super) fn remote_ui(
    ui: &mut egui::Ui,
    form: &mut RemoteForm,
    labels: &RemoteLabels,
    settings: &ndr::settings::Settings,
) -> Option<RemoteAction> {
    let language = Arc::clone(&form.language);
    let mut action = None;
    if form.busy.is_some() || form.local_loading {
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
    ui.set_width(1024.0);
    // Connection row.
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("remote-protocol")
                .width(90.0)
                .selected_text(form.protocol_name())
                .show_opaque(ui, |ui| {
                    for (index, name) in PROTOCOLS.iter().enumerate() {
                        if ui.combo_label(form.protocol == index, *name).clicked()
                            && form.protocol != index
                        {
                            action = Some(RemoteAction::Protocol(index));
                        }
                    }
                });
            ui.label(&labels.fields[0]);
            let host_hint = language.text("NDR.NET_HOST_NAME_OR_IP", "Host name or IP");
            let host_width = (ui.fonts_mut(|f| {
                f.layout_no_wrap(
                    host_hint.clone(),
                    egui::TextStyle::Body.resolve(ui.style()),
                    Color32::WHITE,
                )
                .size()
                .x
            }) + 20.0)
                .max(176.0);
            ui.add(
                super::form_widgets::text_edit(&mut form.host)
                    .desired_width(host_width)
                    .hint_text(host_hint),
            );
            if !form.recent_hosts.is_empty() {
                ui.menu_button("▼", |ui| {
                    for host in form.recent_hosts.clone() {
                        if ui.dialog_button(&host).clicked() {
                            form.host = host;
                            ui.close();
                        }
                    }
                });
            }
            ui.label(&labels.fields[1]);
            ui.add(
                super::form_widgets::text_edit(&mut form.port)
                    .desired_width(52.0)
                    .hint_text(language.text("NDR.NET_PORT", "Port")),
            );
            ui.label(&labels.fields[2]);
            ui.add(
                super::form_widgets::text_edit(&mut form.user)
                    .desired_width(140.0)
                    .hint_text(language.text("formPassword.Caption.lUser", "User name")),
            );
            ui.label(&labels.fields[3]);
            ui.add(
                super::form_widgets::text_edit(&mut form.password)
                    .password(true)
                    .desired_width(150.0)
                    .hint_text(language.text("NDRVault.Password", "Password")),
            )
            .on_hover_text(language.text("NDR.NET_PASSWORD_NOT_SAVED", "Password (not saved)"));
            if ui
                .add_enabled(
                    form.busy != Some(Busy::Connecting),
                    super::dialog_focus::Button::new(&labels.connect),
                )
                .clicked()
            {
                action = Some(RemoteAction::Connect);
            }
            if ui
                .add_enabled(
                    form.connected,
                    super::dialog_focus::Button::new(&labels.disconnect),
                )
                .clicked()
            {
                action = Some(RemoteAction::Disconnect);
            }
            if form.quick_options_visible() {
                super::form_widgets::checkbox(ui, &mut form.add_to_sites, &labels.add_to_sites);
                super::form_widgets::checkbox(ui, &mut form.passive, &labels.passive);
                ui.label(RichText::new(&labels.password_notice).small().weak());
            }
        });
    });
    ui.add_space(6.0);
    let half = 488.0;
    // Path row.
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(half, 26.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                let back = form.local_index.is_some_and(|i| i > 0) && !form.local_loading;
                let forward = form
                    .local_index
                    .is_some_and(|i| i + 1 < form.local_history.len())
                    && !form.local_loading;
                if ui
                    .add_enabled(back, super::dialog_focus::Button::new("←"))
                    .on_hover_text(&labels.back)
                    .clicked()
                {
                    action = Some(RemoteAction::LocalBack);
                }
                if ui
                    .add_enabled(forward, super::dialog_focus::Button::new("→"))
                    .on_hover_text(&labels.forward)
                    .clicked()
                {
                    action = Some(RemoteAction::LocalForward);
                }
                if ui
                    .dialog_button("↑")
                    .on_hover_text(language.text("RES.FUNC_GOTOPARENT", "Parent folder"))
                    .clicked()
                {
                    action = Some(RemoteAction::LocalUp);
                }
                let response = ui
                    .add(
                        super::form_widgets::text_edit(&mut form.local_path_box)
                            .desired_width(half - 190.0),
                    )
                    .on_hover_text(&form.local_path_box);
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    action = Some(RemoteAction::LocalGo);
                }
                if ui
                    .dialog_button(language.text("NDR.NET_GO", "Go"))
                    .clicked()
                {
                    action = Some(RemoteAction::LocalGo);
                }
                if ui
                    .dialog_button("↻")
                    .on_hover_text(
                        language.text("NDR.NET_REFRESH_LOCAL_FOLDER", "Refresh local folder"),
                    )
                    .clicked()
                {
                    action = Some(RemoteAction::LocalRefresh);
                }
            },
        );
        ui.allocate_ui_with_layout(
            egui::vec2(36.0, 26.0),
            egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
            |ui| {
                ui.label(RichText::new("⇄").weak());
            },
        );
        ui.allocate_ui_with_layout(
            egui::vec2(half, 26.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                if ui.dialog_button("←").clicked() {
                    action = Some(RemoteAction::RemoteBack);
                }
                if ui.dialog_button("↑").clicked() {
                    action = Some(RemoteAction::RemoteUp);
                }
                let response = ui
                    .add(
                        super::form_widgets::text_edit(&mut form.remote_path_box)
                            .desired_width(half - 150.0),
                    )
                    .on_hover_text(&form.remote_path_box);
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    action = Some(RemoteAction::RemoteGo);
                }
                if ui
                    .dialog_button(language.text("NDR.NET_GO", "Go"))
                    .clicked()
                {
                    action = Some(RemoteAction::RemoteGo);
                }
                if ui
                    .dialog_button("↻")
                    .on_hover_text(
                        language.text("NDR.NET_REFRESH_REMOTE_FOLDER", "Refresh remote folder"),
                    )
                    .clicked()
                {
                    action = Some(RemoteAction::RemoteRefresh);
                }
            },
        );
    });
    ui.add_space(6.0);
    // The two lists.
    let height = 470.0;
    let typing = ui.ctx().wants_keyboard_input();
    let mut local_columns = [
        Column::text(language.text("RES.FIELD_NAME", "Name"), half * 0.38),
        Column::text(language.text("NDR.NET_TYPE", "Type"), half * 0.19),
        Column::right(language.text("RES.FIELD_SIZE", "Size"), half * 0.19),
        Column::text(
            language.text("RES.FIELD_DATEMODIFIED", "Modified"),
            half * 0.24,
        ),
    ];
    let mut remote_columns = [
        Column::text(language.text("RES.FIELD_NAME", "Name"), half * 0.27),
        Column::text(language.text("NDR.NET_TYPE", "Type"), half * 0.13),
        Column::right(language.text("RES.FIELD_SIZE", "Size"), half * 0.13),
        Column::text(
            language.text("RES.FIELD_DATEMODIFIED", "Modified"),
            half * 0.19,
        ),
        Column::text(
            language.text("NDR.NET_REMOTE_PATH", "Remote path"),
            half * 0.28,
        ),
    ];
    // Reserve enough space for the actual translated header before
    // distributing the rest among the data columns.
    for columns in [&mut local_columns[..], &mut remote_columns[..]] {
        let minimums: Vec<f32> = columns
            .iter()
            .map(|c| {
                ui.fonts_mut(|f| {
                    f.layout_no_wrap(
                        c.title.clone(),
                        egui::FontId::proportional(13.0),
                        Color32::WHITE,
                    )
                    .size()
                    .x
                })
                .ceil()
                    + 14.0
            })
            .collect();
        let minimum: f32 = minimums.iter().sum();
        if minimum <= half && columns.iter().zip(&minimums).any(|(c, m)| c.width < *m) {
            let extras: Vec<f32> = columns
                .iter()
                .zip(&minimums)
                .map(|(c, m)| (c.width - m).max(0.0))
                .collect();
            let total_extra: f32 = extras.iter().sum();
            for ((column, min), extra) in columns.iter_mut().zip(minimums).zip(extras) {
                column.width = min + (half - minimum) * extra / total_extra.max(1.0);
            }
        }
    }
    let menu_labels = labels.menu.clone();
    let menu = move |ui: &mut egui::Ui| -> Option<usize> {
        menu_labels
            .iter()
            .position(|label| ui.dialog_button(label).clicked())
    };
    ui.horizontal_top(|ui| {
        ui.allocate_ui(egui::vec2(half, height + 26.0), |ui| {
            let view = GridView {
                id: "remote-local",
                columns: &local_columns,
                height,
                enabled: !form.local_loading,
                sortable: false,
                multi_select: true,
                keyboard: !form.focus_remote && !typing,
                context_menu: None,
                row_color: None,
                background: None,
                cell_tooltips: false,
            };
            let rows = &form.local_items;
            let events = grid::show(
                ui,
                &view,
                &mut form.local_grid,
                &|row, column| {
                    let r = &rows[row];
                    match column {
                        0 => r.name.clone(),
                        1 => r.kind.clone(),
                        2 => r.size_text.clone(),
                        _ => r.modified_text.clone(),
                    }
                },
                &|_| false,
            );
            if events.clicked {
                form.focus_remote = false;
            }
            if events.double_clicked.is_some() {
                form.focus_remote = false;
                action = Some(RemoteAction::LocalOpen);
            }
        });
        ui.allocate_ui_with_layout(
            egui::vec2(36.0, height),
            egui::Layout::top_down(egui::Align::Center),
            |ui| {
                if form.show_vertical_bar {
                    ui.add_space(height / 2.0 - 40.0);
                    // C# ApplyLegacyVerticalTransferIcons: cell 0 (upload) and cell 1 (download) of the skin strip, the over strip when hovered. Tooltips = miFTPPut, miFTPGet.
                    let [normal, over] = &labels.transfer_icons;
                    let transfer_button = |ui: &mut egui::Ui,
                                           index: usize,
                                           glyph: &str,
                                           tip: &str| {
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::hover());
                        let texture = if ui.rect_contains_pointer(rect) {
                            over.as_ref().or(normal.as_ref())
                        } else {
                            normal.as_ref()
                        };
                        // egui Image fits the whole strip ratio before applying uv, squashing the cell, so the cell (16x16) is painted directly over the button frame.
                        let response = match texture {
                            Some(_) => ui.put(
                                rect,
                                super::dialog_focus::Button::new("").min_size(rect.size()),
                            ),
                            None => ui.put(rect, super::dialog_focus::Button::new(glyph)),
                        };
                        if let Some(texture) = texture {
                            let uv = egui::Rect::from_min_max(
                                egui::pos2(index as f32 / 10.0, 0.0),
                                egui::pos2((index + 1) as f32 / 10.0, 1.0),
                            );
                            ui.painter().image(
                                texture.id(),
                                egui::Rect::from_center_size(rect.center(), egui::vec2(16.0, 16.0)),
                                uv,
                                Color32::WHITE,
                            );
                        }
                        response.on_hover_text(tip).clicked()
                    };
                    if transfer_button(ui, 0, "▲", &labels.upload) {
                        action = Some(RemoteAction::UploadSelected);
                    }
                    ui.add_space(8.0);
                    if transfer_button(ui, 1, "▼", &labels.download) {
                        action = Some(RemoteAction::Download);
                    }
                }
            },
        );
        ui.allocate_ui(egui::vec2(half, height + 26.0), |ui| {
            let view = GridView {
                id: "remote-remote",
                columns: &remote_columns,
                height,
                enabled: true,
                sortable: false,
                multi_select: true,
                keyboard: form.focus_remote && !typing,
                context_menu: Some(&menu),
                row_color: None,
                background: None,
                cell_tooltips: false,
            };
            let rows = &form.items;
            let events = grid::show(
                ui,
                &view,
                &mut form.remote_grid,
                &|row, column| {
                    let r = &rows[row];
                    match column {
                        0 => r.name.clone(),
                        1 => r.kind.clone(),
                        2 => r.size_text.clone(),
                        3 => r.modified_text.clone(),
                        _ => r.remote_path.clone(),
                    }
                },
                &|_| false,
            );
            if events.clicked || events.menu.is_some() {
                form.focus_remote = true;
            }
            if events.double_clicked.is_some() {
                form.focus_remote = true;
                action = Some(RemoteAction::RemoteOpen);
            }
            if let Some(choice) = events.menu {
                action = Some(
                    [
                        RemoteAction::NewFolder,
                        RemoteAction::Rename,
                        RemoteAction::Delete,
                        RemoteAction::Permissions,
                    ][choice.min(3)],
                );
            }
        });
    });
    // List keys (C# LocalGrid/RemoteGrid PreviewKeyDown).
    if !typing && action.is_none() {
        let ctx = ui.ctx().clone();
        if form.focus_remote {
            if form.connected && form.busy.is_none() {
                if pressed(&ctx, settings, "open")
                    && form.current_remote().is_some_and(|r| r.is_dir)
                {
                    action = Some(RemoteAction::RemoteOpen);
                } else if pressed(&ctx, settings, "refreshF5")
                    || pressed(&ctx, settings, "refreshCtrlR")
                {
                    action = Some(RemoteAction::RemoteRefresh);
                } else if pressed(&ctx, settings, "legacyChangeAttributes")
                    && !form.selected_remote().is_empty()
                {
                    action = Some(RemoteAction::Permissions);
                }
            }
        } else if !form.local_loading {
            if pressed(&ctx, settings, "historyBack") {
                action = Some(RemoteAction::LocalBack);
            } else if pressed(&ctx, settings, "historyForward") {
                action = Some(RemoteAction::LocalForward);
            } else if pressed(&ctx, settings, "open") && form.current_local().is_some() {
                action = Some(RemoteAction::LocalOpen);
            } else if pressed(&ctx, settings, "refreshF5")
                || pressed(&ctx, settings, "refreshCtrlR")
            {
                action = Some(RemoteAction::LocalRefresh);
            }
        }
    }
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.label(RichText::new(&form.status).weak());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .dialog_button(language.text("formCleanup.Caption.btnClose", "Close"))
                .clicked()
            {
                action = Some(RemoteAction::Close);
            }
            if ui
                .dialog_button(language.text("NDR.NET_UPLOAD_FOLDER", "Upload folder…"))
                .clicked()
            {
                action = Some(RemoteAction::UploadFolder);
            }
            if ui.dialog_button(&labels.upload).clicked() {
                action = Some(RemoteAction::Upload);
            }
            if ui.dialog_button(&labels.download).clicked() {
                action = Some(RemoteAction::Download);
            }
        });
    });
    action
}

/// RemoteTransferProgressWindow (600x250, 400 with details).
pub(super) struct TransferForm {
    language: Arc<compat::Language>,
    pub status: String,
    /// Last measured position, retained when the total becomes unknown.
    pub progress: Option<f32>,
    pub details: Vec<String>,
    current_detail: Option<String>,
    pub show_details: bool,
    pub paused: bool,
    pub cancelling: bool,
    pause: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TransferAction {
    Pause,
    Details,
    Cancel,
}

/// C# FormatBytes: N1 units.
fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let text = format!("{value:.1}");
    let (integer, fraction) = text.split_once('.').unwrap_or((&text, "0"));
    format!(
        "{}.{fraction} {}",
        grouped(integer.parse().unwrap_or(0)),
        UNITS[unit]
    )
}

impl TransferForm {
    fn new(language: compat::Language, pause: Arc<AtomicBool>, cancel: Arc<AtomicBool>) -> Self {
        Self {
            language: Arc::new(language.clone()),
            status: language.text("NDR.NET_PREPARING_THE_TRANSFER", "Preparing the transfer."),
            progress: None,
            details: Vec::new(),
            current_detail: None,
            show_details: false,
            paused: false,
            cancelling: false,
            pause,
            cancel,
        }
    }

    /// RenderLatestProgress.
    pub(super) fn show_progress(
        &mut self,
        path: &str,
        bytes: u64,
        total: Option<u64>,
        completed: usize,
    ) {
        let language = Arc::clone(&self.language);
        let count = net_template(
            language.text("NDR.NET_TRANSFER_PROGRESS_COUNT", "Completed: {count}"),
            &[("count", &grouped(completed as u64))],
        );
        let size = match total {
            Some(total) if total > 0 => {
                format!(" · {} / {}", format_bytes(bytes), format_bytes(total))
            }
            _ if bytes > 0 => format!(" · {}", format_bytes(bytes)),
            _ => String::new(),
        };
        if !self.cancelling {
            self.status = format!("{path}\n{count}{size}");
        }
        let measured = total.and_then(|n| super::progress_bar::ratio(bytes, n));
        let previous = self.progress.unwrap_or(0.0);
        let shown = super::progress_bar::advance(previous, measured, false);
        self.progress = (shown > 0.0 || measured.is_some()).then_some(shown);
        if self.current_detail.as_deref() != Some(path) {
            self.current_detail = Some(path.to_owned());
            self.details.push(path.to_owned());
            if self.details.len() > 500 {
                self.details.remove(0);
            }
        }
        let progress = match self.progress {
            Some(p) => format!(
                "{}{}%",
                if measured.is_none_or(|n| n + 0.005 < p) {
                    "~"
                } else {
                    ""
                },
                (p as f64 * 100.0).floor()
            ),
            None => format_bytes(bytes),
        };
        if let Some(last) = self.details.last_mut() {
            *last = format!("{path} — {progress}");
        }
    }

    /// RequestCancel.
    fn request_cancel(&mut self) {
        if self.cancelling {
            return;
        }
        self.cancelling = true;
        self.status = self
            .language
            .text("NDR.NET_STOPPING_THE_TRANSFER", "Stopping the transfer.");
        self.cancel.store(true, Ordering::SeqCst);
    }
}

pub(super) fn transfer_ui(ui: &mut egui::Ui, form: &mut TransferForm) -> Option<TransferAction> {
    let language = Arc::clone(&form.language);
    let mut action = None;
    ui.ctx().request_repaint_after(Duration::from_millis(100));
    ui.set_width(560.0);
    ui.add(egui::Label::new(form.status.as_str()).wrap());
    ui.add_space(12.0);
    ui.add(super::progress_bar::bar(form.progress, 10.0));
    if form.show_details {
        ui.add_space(12.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("remote-transfer-details")
                .max_height(140.0)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for line in &form.details {
                        ui.label(line);
                    }
                });
        });
    }
    ui.add_space(12.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
        if ui
            .add_enabled(
                !form.cancelling,
                super::dialog_focus::Button::new(language.text("NDR.NET_ABORT", "Abort"))
                    .min_size(egui::vec2(88.0, 26.0)),
            )
            .clicked()
        {
            action = Some(TransferAction::Cancel);
        }
        let details = if form.show_details {
            language.text("NDR.NET_FEWER_DETAILS", "Fewer details")
        } else {
            language.text("NDR.NET_MORE_DETAILS", "More details")
        };
        if ui
            .add(super::dialog_focus::Button::new(details).min_size(egui::vec2(88.0, 26.0)))
            .clicked()
        {
            action = Some(TransferAction::Details);
        }
        let pause = if form.paused {
            language.text("NDR.NET_RESUME", "Resume")
        } else {
            language.text("NDR.NET_PAUSE", "Pause")
        };
        if ui
            .add_enabled(
                !form.cancelling,
                super::dialog_focus::Button::new(pause).min_size(egui::vec2(88.0, 26.0)),
            )
            .clicked()
        {
            action = Some(TransferAction::Pause);
        }
    });
    action
}

/// RemotePermissionsWindow(590×420).
#[derive(Clone, Debug)]
pub(super) struct PermissionForm {
    pub name: String,
    pub path: String,
    /// Owner, group, others x read, write, execute.
    pub bits: [[bool; 3]; 3],
    pub mode_text: String,
}

/// RemotePermissionAction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PermissionAction {
    ApplyCurrent,
    ApplyAllRemaining,
    SkipCurrent,
}

/// GetNumericValue: permission bits as a decimal number like "644".
pub(super) fn numeric_value(mode: u32) -> u32 {
    ((mode >> 6) & 7) * 100 + ((mode >> 3) & 7) * 10 + (mode & 7)
}

impl PermissionForm {
    pub(super) fn new(mode: u32, name: &str, path: &str) -> Self {
        let mut form = Self {
            name: name.into(),
            path: path.into(),
            bits: [[false; 3]; 3],
            mode_text: String::new(),
        };
        form.set_mode(mode & 0o777);
        form
    }
    fn set_mode(&mut self, mode: u32) {
        for group in 0..3 {
            for permission in 0..3 {
                self.bits[group][permission] = mode & (0o400 >> (group * 3 + permission)) != 0;
            }
        }
        self.mode_text = numeric_value(mode).to_string();
    }
    pub(super) fn mode(&self) -> u32 {
        let mut mode = 0;
        for group in 0..3 {
            for permission in 0..3 {
                if self.bits[group][permission] {
                    mode |= 0o400 >> (group * 3 + permission);
                }
            }
        }
        mode
    }
    /// Mode_TextChanged (original FUN_00427238: three characters and a value below 0x30a = 778 → FUN_00426fc4): sets the checkboxes (each digit & (4 >> cell)).
    pub(super) fn text_changed(&mut self) {
        self.mode_text.retain(|c| c.is_ascii_digit());
        self.mode_text.truncate(3);
        if self.mode_text.len() != 3 {
            return;
        }
        let Ok(value) = self.mode_text.parse::<u32>() else {
            return;
        };
        if value >= 778 {
            return;
        }
        let digits = [value / 100, value / 10 % 10, value % 10];
        // Fixed: even below 778, a value with 8 or 9 such as "689" is not octal. Previously that digit read as 0 and other permissions were sent.
        if digits.iter().any(|&d| d > 7) {
            return;
        }
        for group in 0..3 {
            for permission in 0..3 {
                self.bits[group][permission] = digits[group] & (4 >> permission) != 0;
            }
        }
    }
}

/// Labels: [formFTPAttributes].
pub(super) fn permission_ui(
    ui: &mut egui::Ui,
    form: &mut PermissionForm,
    language: &compat::Language,
    enter: bool,
    shift_enter: bool,
    escape: bool,
) -> Option<Option<PermissionAction>> {
    let text =
        |key: &str, fallback: &str| language.text(&format!("formFTPAttributes.{key}"), fallback);
    let mut result = None;
    // Original TfFTPAttributes (ClientWidth 355 x ClientHeight 242): lFileName (8,12 bold), gbOwner (8,39), gbGroup (123,39), gbUser (237,39) 110x110
    // (checkboxes at 28/51/74), lEdit (10,167) eAttr (131,164 57x21, three digits), TntBevel1 (8,197 339), btnAll (10,207) btnSkip (90,207)
    // btnOk(192,207) btnCancel(272,207) 75×25.
    let groups = [
        (8.0, 8.0, "GroupBox.gbOwner", "Owner"),
        (123.0, 6.0, "GroupBox.gbGroup", "Group"),
        (237.0, 7.0, "GroupBox.gbUser", "Public"),
    ];
    let names = [
        [
            ("Caption.chkORead", "Read(&Q)"),
            ("Caption.chkOWrite", "Write(&A)"),
            ("Caption.chkOExecute", "Execute(&Z)"),
        ],
        [
            ("Caption.chkGRead", "Read(&W)"),
            ("Caption.chkGWrite", "Write(&S)"),
            ("Caption.chkGExecute", "Execute(&X)"),
        ],
        [
            ("Caption.chkURead", "Read(&E)"),
            ("Caption.chkUWrite", "Write(&D)"),
            ("Caption.chkUExecute", "Execute(&C)"),
        ],
    ];
    let edit_label = text("Caption.lEdit", "Numeric Value(&T):");
    let edit_width = (super::original_dialogs::caption_width(ui, &edit_label) + 8.0).max(118.0);
    let measure = |s: &str| super::original_dialogs::caption_width(ui, s);
    let group_width = groups
        .iter()
        .map(|(_, _, key, fallback)| measure(&text(key, fallback)) + 22.0)
        .chain(
            names
                .iter()
                .flatten()
                .map(|(key, fallback)| measure(&text(key, fallback)) + 36.0),
        )
        .fold(110.0_f32, f32::max);
    let button_width = [
        ("Caption.btnAll", "All"),
        ("Caption.btnSkip", "Skip"),
        ("Caption.btnOk", "OK"),
        ("Caption.btnCancel", "Cancel"),
    ]
    .iter()
    .map(|(key, fallback)| measure(&text(key, fallback)) + 20.0)
    .fold(75.0_f32, f32::max);
    let width = (group_width * 3.0 + 25.0)
        .max(button_width * 4.0 + 55.0)
        .max(edit_width + 88.0)
        .max(355.0);
    let screen = ui.ctx().content_rect();
    if width + 40.0 > screen.width() || screen.height() < 302.0 {
        let labels = [
            text("Caption.btnAll", "All"),
            text("Caption.btnSkip", "Skip"),
            text("Caption.btnOk", "OK"),
            text("Caption.btnCancel", "Cancel"),
        ];
        let (end, choice) = super::original_dialogs::responsive_scroll_form(
            ui,
            "ftp-permission-responsive",
            egui::vec2(width, 440.0),
            &labels,
            |ui| {
                ui.add(egui::Label::new(RichText::new(&form.name).strong()).truncate())
                    .on_hover_text(if form.path.trim().is_empty() {
                        &form.name
                    } else {
                        &form.path
                    });
                let mut changed = false;
                let draw_group = |ui: &mut egui::Ui,
                                  group: usize,
                                  bits: &mut [[bool; 3]; 3],
                                  changed: &mut bool| {
                    let (_, _, key, fallback) = groups[group];
                    ui.add(egui::Label::new(RichText::new(text(key, fallback)).strong()).wrap());
                    for (permission, (key, fallback)) in names[group].iter().enumerate() {
                        if super::original_dialogs::flowing_option(
                            ui,
                            &text(key, fallback),
                            bits[group][permission],
                            false,
                        ) {
                            bits[group][permission] = !bits[group][permission];
                            *changed = true;
                        }
                    }
                };
                if ui.available_width() >= 390.0 {
                    ui.columns(3, |cols| {
                        for (group, col) in cols.iter_mut().enumerate() {
                            draw_group(col, group, &mut form.bits, &mut changed);
                        }
                    });
                } else {
                    for group in 0..3 {
                        draw_group(ui, group, &mut form.bits, &mut changed);
                    }
                }
                if changed {
                    form.mode_text = numeric_value(form.mode()).to_string();
                }
                ui.separator();
                ui.add(egui::Label::new(edit_label).wrap());
                let attr = ui.add_sized(
                    [ui.available_width().min(80.0), 23.0],
                    super::form_widgets::text_edit(&mut form.mode_text).char_limit(3),
                );
                if attr.changed() {
                    form.text_changed();
                }
                !attr.has_focus() && ui.input(|i| i.key_pressed(egui::Key::End))
            },
        );
        return choice
            .map(|i| match i {
                0 => Some(PermissionAction::ApplyAllRemaining),
                1 => Some(PermissionAction::SkipCurrent),
                2 => Some(PermissionAction::ApplyCurrent),
                _ => None,
            })
            .or(if escape {
                Some(Some(PermissionAction::SkipCurrent))
            } else if shift_enter || end {
                Some(Some(PermissionAction::ApplyAllRemaining))
            } else if enter {
                Some(Some(PermissionAction::ApplyCurrent))
            } else {
                None
            });
    }
    let (area, _) = ui.allocate_exact_size(egui::vec2(width, 242.0), egui::Sense::hover());
    let at = |x: f32, y: f32, w: f32, h: f32| {
        egui::Rect::from_min_size(area.min + egui::vec2(x, y), egui::vec2(w, h))
    };
    super::original_dialogs::put_left(
        ui,
        at(8.0, 12.0, width - 16.0, 15.0),
        egui::Label::new(
            RichText::new(&form.name)
                .strong()
                .family(egui::FontFamily::Name(super::BOLD_FONT_FAMILY.into())),
        )
        .truncate(),
    )
    .on_hover_text(if form.path.trim().is_empty() {
        &form.name
    } else {
        &form.path
    });
    let group_width = (width - 25.0) / 3.0;
    let mut changed = false;
    for (group, (_, inset, key, fallback)) in groups.into_iter().enumerate() {
        let left = 8.0 + group as f32 * (group_width + 4.5);
        super::original_dialogs::group_box(
            ui,
            at(left, 39.0, group_width, 110.0),
            &text(key, fallback),
        );
        for permission in 0..3 {
            let (key, fallback) = names[group][permission];
            let rect = at(
                left + inset,
                39.0 + 28.0 + 23.0 * permission as f32,
                group_width - inset - 4.0,
                17.0,
            );
            changed |= super::original_dialogs::put_left(
                ui,
                rect,
                egui::Checkbox::new(&mut form.bits[group][permission], text(key, fallback)),
            )
            .changed();
        }
    }
    if changed {
        form.mode_text = numeric_value(form.mode()).to_string();
    }
    super::original_dialogs::put_left(
        ui,
        at(10.0, 167.0, edit_width, 15.0),
        egui::Label::new(edit_label),
    );
    let attr = ui.put(
        at(13.0 + edit_width, 164.0, 57.0, 21.0),
        super::form_widgets::text_edit(&mut form.mode_text).char_limit(3),
    );
    if attr.changed() {
        form.text_changed();
    }
    // Original FormKeyDown (0x427334, KeyPreview): End (0x23) while eAttr (+0x414) has no focus sets ModalResult = mrAll (btnAll).
    let end = !attr.has_focus() && ui.input(|i| i.key_pressed(egui::Key::End));
    ui.painter().hline(
        area.min.x + 8.0..=area.min.x + width - 8.0,
        area.min.y + 197.0,
        ui.visuals().widgets.noninteractive.bg_stroke,
    );
    let buttons = [
        (
            10.0,
            "Caption.btnAll",
            "All",
            Some(PermissionAction::ApplyAllRemaining),
        ),
        (
            90.0,
            "Caption.btnSkip",
            "Skip",
            Some(PermissionAction::SkipCurrent),
        ),
        (
            192.0,
            "Caption.btnOk",
            "OK",
            Some(PermissionAction::ApplyCurrent),
        ),
        (272.0, "Caption.btnCancel", "Cancel", None),
    ];
    for (index, (_, key, fallback, action)) in buttons.into_iter().enumerate() {
        let left = if index < 2 {
            10.0 + index as f32 * (button_width + 5.0)
        } else {
            width - 8.0 - (4 - index) as f32 * button_width - (3 - index) as f32 * 5.0
        };
        let response = ui.put(
            at(left, 207.0, button_width, 25.0),
            super::dialog_focus::Button::new(text(key, fallback)),
        );
        if key == "Caption.btnOk" {
            super::dialog_focus::prefer(&response);
        }
        let response = if key == "Caption.btnAll" {
            response.on_hover_text("Shift+Enter")
        } else {
            response
        };
        if response.clicked() {
            result = Some(action);
        }
    }
    if result.is_none() {
        // Esc = skip, Shift+Enter or End = all (original FormKeyDown), Enter = OK (IsDefault).
        if escape {
            result = Some(Some(PermissionAction::SkipCurrent));
        } else if shift_enter || end {
            result = Some(Some(PermissionAction::ApplyAllRemaining));
        } else if enter {
            result = Some(Some(PermissionAction::ApplyCurrent));
        }
    }
    result
}

/// Permission change progress state (locals of C# ChangeRemotePermissionsAsync).
struct PermissionRun {
    entries: Vec<RemoteRow>,
    index: usize,
    apply_all: Option<u32>,
    default_confirmed: bool,
    plan: Vec<(RemoteRow, u32)>,
    skipped: usize,
}

fn spawn_event(tx: &Sender<RemoteEvent>, job: impl FnOnce() -> RemoteEvent + Send + 'static) {
    let tx = tx.clone();
    thread::spawn(move || {
        let _ = tx.send(job());
    });
}

/// "Cancelled" when abort was pressed (same text as the Rust remote module).
fn check(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::SeqCst) {
        Err("Cancelled".into())
    } else {
        Ok(())
    }
}

/// Waits while paused (returns at once on abort).
fn wait_if_paused(pause: &AtomicBool, cancel: &AtomicBool) {
    while pause.load(Ordering::SeqCst) && !cancel.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(50));
    }
}

impl App {
    pub(super) fn remote_form(&mut self) -> Option<&mut RemoteForm> {
        self.original_dialogs
            .iter_mut()
            .rev()
            .find_map(|d| match &mut d.kind {
                DialogKind::Remote(form) => Some(form.as_mut()),
                _ => None,
            })
    }

    pub(super) fn transfer_form(&mut self) -> Option<&mut TransferForm> {
        self.original_dialogs
            .iter_mut()
            .rev()
            .find_map(|d| match &mut d.kind {
                DialogKind::RemoteTransfer(form) => Some(form.as_mut()),
                _ => None,
            })
    }

    pub(super) fn remote_labels(&self) -> RemoteLabels {
        let menu = |key: &str, fallback: &str| {
            self.language_pack
                .text(&format!("formMain.Menu.{key}"), fallback)
        };
        let text = |id: &str, fallback: &str| self.language_pack.text(id, fallback);
        RemoteLabels {
            connect: menu("miFTPConnect", "Connect"),
            disconnect: menu("miFTPDisconnect", "Disconnect"),
            download: menu("miFTPGet", "Download"),
            upload: menu("miFTPPut", "Upload"),
            add_to_sites: text(
                "formFTPQuickConnect.Caption.chkAddToSites",
                "Add to the FTP site list",
            ),
            passive: text("formFTPQuickConnect.Caption.chkPassive", "Passive Mode"),
            password_notice: text(
                "NDRRemoteSites.PasswordStoredWhenSaved",
                "Password saved when adding a site",
            ),
            back: menu("miHistoryBack", "Back"),
            forward: menu("miHistoryForward", "Forward"),
            menu: [
                text("formFolderTree.Menu.miCreateNewFolder", "New remote folder"),
                text("formFolderTree.Menu.miRename", "Rename"),
                text("formFolderTree.Menu.miDelete", "Delete"),
                text(
                    "formFTPAttributes.Form.Caption",
                    "Change remote permissions",
                ),
            ],
            fields: [
                text("formFTPQuickConnect.Caption.lURL", "A&ddress:").replace('&', ""),
                text("formFTPQuickConnect.Caption.lPort", "&Port:").replace('&', ""),
                text("formFTPQuickConnect.Caption.lUser", "&User:").replace('&', ""),
                text("formFTPQuickConnect.Caption.lPassword", "&Password:").replace('&', ""),
            ],
            transfer_icons: [None, None],
        }
    }

    /// C# OpenRemoteWindow(profile, initialHost): opens from the active pane folder (inside an archive, the archive's folder).
    pub(super) fn open_remote_window(
        &mut self,
        profile: Option<SiteProfile>,
        initial_host: Option<String>,
    ) {
        let language = self.language_pack.clone();
        let pane = self.active;
        let p = &self.panes[pane];
        let destination = if let Some(archive) = &p.archive {
            archive
                .file
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default()
        } else {
            p.path.clone()
        };
        let local = if destination.is_dir() {
            destination
        } else {
            native::documents_folder().unwrap_or_default()
        };
        let show_hidden = self.settings.flag(
            if pane == 0 {
                "LeftShowHiddenFiles"
            } else {
                "RightShowHiddenFiles"
            },
            false,
        );
        let mut recent: Vec<String> = Vec::new();
        for host in self.settings.strings("RecentRemoteHosts") {
            if !host.trim().is_empty() && !recent.iter().any(|h| h.eq_ignore_ascii_case(&host)) {
                recent.push(host);
            }
        }
        let (tx, rx) = mpsc::channel();
        let mut form = RemoteForm {
            language: Arc::new(language.clone()),
            protocol: 1,
            host: String::new(),
            port: "21".into(),
            user: String::new(),
            password: String::new(),
            recent_hosts: recent,
            add_to_sites: false,
            passive: profile.as_ref().is_none_or(|p| p.passive),
            profile: None,
            pane,
            client: None,
            connected: false,
            busy: None,
            session: 0,
            listing_version: 0,
            local_version: 0,
            remote_path: "/".into(),
            remote_path_box: "/".into(),
            remote_history: Vec::new(),
            items: Vec::new(),
            remote_grid: GridState::new(0),
            listing_valid: false,
            listed_path: None,
            pending_status: None,
            pending_select: None,
            local_path: local.to_string_lossy().into_owned(),
            local_path_box: String::new(),
            local_items: Vec::new(),
            local_grid: GridState::new(0),
            local_history: Vec::new(),
            local_index: None,
            local_loading: false,
            show_hidden,
            show_vertical_bar: self.settings.flag("ShowVerticalBar", true),
            focus_remote: false,
            status: language.text("NDR.NET_CONNECT_TO_A_HOST", "Connect to a host."),
            downloaded: false,
            tx,
            rx,
            uploads: VecDeque::new(),
            accepted_fingerprint: None,
        };
        if let Some(site) = &profile {
            form.protocol = match site.protocol.to_ascii_uppercase().as_str() {
                "FTP" => 0,
                "FTPS" => 1,
                _ => 2,
            };
            form.host = site.host.clone();
            form.port = site.port.to_string();
            form.user = site.user.clone();
            form.password = native::unprotect_secret(&site.encrypted_password).unwrap_or_default();
            form.remote_path = if site.remote_directory.trim().is_empty() {
                "/".into()
            } else {
                site.remote_directory.clone()
            };
            form.remote_path_box = form.remote_path.clone();
        } else if let Some(host) = initial_host {
            form.protocol = 0;
            form.host = host;
        }
        let connect_now = profile.is_some();
        form.profile = profile;
        let title = language
            .text("NDR.NET_NDR_REMOTE_CONNECTION", "NDR Remote Connection")
            .to_owned();
        self.push_original_dialog(title, DialogKind::Remote(Box::new(form)), |_, _, _| {});
        let path = self
            .remote_form()
            .map(|f| f.local_path.clone())
            .unwrap_or_default();
        self.remote_read_local(path, None);
        if connect_now {
            self.remote_connect();
        }
    }

    pub(super) fn remote_action(&mut self, action: RemoteAction, ctx: &egui::Context) {
        match action {
            RemoteAction::Protocol(index) => {
                let Some(form) = self.remote_form() else {
                    return;
                };
                form.protocol = index;
                form.port = if index == 2 { "22" } else { "21" }.into();
                if form.connected || form.busy == Some(Busy::Connecting) {
                    self.remote_disconnect();
                }
            }
            RemoteAction::Connect => self.remote_connect(),
            RemoteAction::Disconnect => self.remote_disconnect(),
            RemoteAction::LocalBack | RemoteAction::LocalForward => {
                let forward = action == RemoteAction::LocalForward;
                let Some(form) = self.remote_form() else {
                    return;
                };
                if form.local_loading {
                    return;
                }
                let Some(index) = form
                    .local_index
                    .and_then(|i| {
                        if forward {
                            i.checked_add(1)
                        } else {
                            i.checked_sub(1)
                        }
                    })
                    .filter(|i| *i < form.local_history.len())
                else {
                    return;
                };
                let path = form.local_history[index].clone();
                self.remote_read_local(path, Some(index));
            }
            RemoteAction::LocalUp => {
                let Some(form) = self.remote_form() else {
                    return;
                };
                if form.local_path == DRIVES {
                    return;
                }
                let full = std::path::absolute(&form.local_path)
                    .unwrap_or_else(|_| PathBuf::from(&form.local_path));
                let next = match full.parent() {
                    None => DRIVES.to_owned(),
                    Some(parent) => parent.to_string_lossy().into_owned(),
                };
                self.remote_navigate_local(next);
            }
            RemoteAction::LocalGo => {
                let Some(form) = self.remote_form() else {
                    return;
                };
                let path = form.local_path_box.trim().to_owned();
                let drives = form.language.text("NDR.NET_LOCAL_DRIVES", "Computer");
                self.remote_navigate_local(
                    if path.eq_ignore_ascii_case("Computer") || path.eq_ignore_ascii_case(&drives) {
                        DRIVES.into()
                    } else {
                        path
                    },
                );
            }
            RemoteAction::LocalRefresh => {
                let Some(form) = self.remote_form() else {
                    return;
                };
                let path = form.local_path.clone();
                self.remote_read_local(path, None);
            }
            RemoteAction::LocalOpen => self.remote_open_local(),
            RemoteAction::RemoteBack => {
                let Some(form) = self.remote_form() else {
                    return;
                };
                if !form.connected || form.busy.is_some() {
                    return;
                }
                let target = form.remote_history.pop().unwrap_or_else(|| "/".into());
                self.remote_navigate(target, false);
            }
            RemoteAction::RemoteUp => {
                let Some(form) = self.remote_form() else {
                    return;
                };
                let target = parent_path(&form.remote_path);
                self.remote_navigate(target, true);
            }
            RemoteAction::RemoteGo => {
                let Some(form) = self.remote_form() else {
                    return;
                };
                let target = form.remote_path_box.clone();
                self.remote_navigate(target, true);
            }
            RemoteAction::RemoteRefresh => {
                if self.remote_form().is_some_and(|f| f.busy.is_none()) {
                    self.remote_load_listing();
                }
            }
            RemoteAction::RemoteOpen => {
                let Some(form) = self.remote_form() else {
                    return;
                };
                let Some(entry) = form.current_remote() else {
                    return;
                };
                if entry.is_parent {
                    let target = parent_path(&form.remote_path);
                    self.remote_navigate(target, true);
                } else if entry.is_dir {
                    self.remote_navigate(entry.remote_path, true);
                }
            }
            RemoteAction::UploadSelected => self.remote_upload_selected_local(),
            RemoteAction::Download => self.remote_download(),
            RemoteAction::Upload => self.remote_upload_files(None),
            RemoteAction::UploadFolder => self.remote_upload_folder(None),
            RemoteAction::Close => self.remote_close(ctx),
            RemoteAction::NewFolder => self.remote_new_folder(),
            RemoteAction::Rename => self.remote_rename(),
            RemoteAction::Delete => self.remote_delete(),
            RemoteAction::Permissions => self.remote_permissions(),
        }
    }

    fn remote_box(&mut self, caption: impl AsRef<str>, text: impl AsRef<str>) {
        let detail = remote_error_text(&self.language_pack, text.as_ref());
        self.system_box(
            caption.as_ref(),
            &detail,
            MB_OK | MB_ICONEXCLAMATION,
            |_, _, _| {},
        );
    }

    /// MessageBox.Show(this, text): no caption or icon.
    fn remote_notice(&mut self, key: &str, english: &str) {
        let text = self.language_pack.text(key, english);
        self.system_box("", &text, MB_OK, |_, _, _| {});
    }

    /// C# ReadLocalPathAsync.
    fn remote_read_local(&mut self, path: String, history: Option<usize>) {
        let Some(form) = self.remote_form() else {
            return;
        };
        form.local_version += 1;
        form.local_loading = true;
        let (version, show_hidden, language) = (
            form.local_version,
            form.show_hidden,
            Arc::clone(&form.language),
        );
        spawn_event(&form.tx, move || {
            let result = list_local(&path, show_hidden, &language);
            RemoteEvent::LocalListed {
                version,
                path,
                history,
                result,
            }
        });
    }

    /// C# NavigateLocalAsync: expands environment variables into a full path; a missing folder gives a notice.
    fn remote_navigate_local(&mut self, path: String) {
        if path == DRIVES {
            return self.remote_read_local(path, None);
        }
        let full = std::path::absolute(native::expand_environment(&path))
            .map_err(|e| e.to_string())
            .and_then(|full| {
                if full.is_dir() {
                    Ok(full)
                } else {
                    Err(full.display().to_string())
                }
            });
        match full {
            Ok(full) => self.remote_read_local(full.to_string_lossy().into_owned(), None),
            Err(error) => {
                let Some(form) = self.remote_form() else {
                    return;
                };
                form.local_path_box = form.local_box_text();
                form.status = format!(
                    "{}: {error}",
                    form.language.text(
                        "NDR.NET_LOCAL_FOLDER_COULD_NOT_BE_OPENED",
                        "Local folder could not be opened"
                    )
                );
                let detail = form.status.clone();
                let caption = self
                    .language_pack
                    .text("NDR.NET_LOCAL_FOLDER", "Local folder");
                self.remote_box(&caption, &detail);
            }
        }
    }

    /// C# OpenSelectedLocalAsync: enters folders and opens files (working folder = current local folder).
    fn remote_open_local(&mut self) {
        let Some(form) = self.remote_form() else {
            return;
        };
        if form.local_loading {
            return;
        }
        let Some(item) = form.current_local() else {
            return;
        };
        if item.is_dir || item.is_parent {
            return self.remote_navigate_local(item.path.to_string_lossy().into_owned());
        }
        let directory = PathBuf::from(&form.local_path);
        if let Err(error) = (self.shell_runner)(&item.path, "", &directory) {
            let caption = self.language_pack.text("NDR.NET_OPEN_FILE", "Open file");
            self.remote_box(&caption, &error);
        }
    }

    /// C# DisconnectAsync.
    fn remote_disconnect(&mut self) {
        let Some(form) = self.remote_form() else {
            return;
        };
        form.session += 1;
        form.connected = false;
        form.busy = None;
        form.listing_valid = false;
        form.listed_path = None;
        form.pending_status = None;
        form.pending_select = None;
        form.items.clear();
        form.remote_grid = GridState::new(0);
        form.status = form
            .language
            .text("NDR.NET_CONNECT_TO_A_HOST", "Connect to a host.");
        if let Some(client) = form.client.take() {
            thread::spawn(move || {
                if let Ok(mut client) = client.lock() {
                    let _ = client.close();
                }
            });
        }
    }

    /// C# ConnectAsync/ConnectCoreAsync.
    fn remote_connect(&mut self) {
        let Some(form) = self.remote_form() else {
            return;
        };
        if form.busy == Some(Busy::Connecting) {
            return;
        }
        let accepted = form.accepted_fingerprint.take();
        self.remote_disconnect();
        let language = self.language_pack.clone();
        let connect = self.remote_hooks.connect;
        let Some(form) = self.remote_form() else {
            return;
        };
        let protocol = form.protocol_name();
        let host = prepare_host(&form.host);
        let port = if protocol == "SFTP" {
            match form.port.trim().parse::<i64>() {
                Ok(port)
                    if (1..=65535).contains(&port) && !host.is_empty() && !form.user.is_empty() =>
                {
                    port
                }
                _ => {
                    return self.remote_box_plain(
                        language.text(
                            "NDR.NET_ENTER_A_HOST_A_USER_NAME_AND_A",
                            "Enter a host, a user name and a valid port.",
                        ),
                        language.text("NDR.NET_REMOTE_CONNECTION", "Remote connection"),
                    );
                }
            }
        } else {
            parse_port(&form.port)
        };
        // Fixed: FTP and FTPS truncated the port to 16 bits (99999 -> 34463) and connected to another port. Out of range now warns like SFTP (0 is reported at the connect step).
        if !(0..=65535).contains(&port) {
            return self.remote_box_plain(
                language.text(
                    "NDR.NET_ENTER_A_HOST_A_USER_NAME_AND_A",
                    "Enter a host, a user name and a valid port.",
                ),
                language.text("NDR.NET_REMOTE_CONNECTION", "Remote connection"),
            );
        }
        if host.is_empty() {
            return self.remote_box_plain(
                language.text(
                    "NDR.NET_ENTER_A_HOST_A_USER_NAME_AND_A",
                    "Enter a host, a user name and a valid port.",
                ),
                language.text("NDR.NET_REMOTE_CONNECTION", "Remote connection"),
            );
        }
        let connection_protocol = if form.profile.is_none() {
            quick_connect_protocol(protocol, port)
        } else {
            protocol.to_owned()
        };
        form.status = net_template(
            language.text("NDR.NET_CONNECTING", "Connecting to the {protocol} server…"),
            &[("protocol", protocol)],
        );
        let mut quick_site = None;
        if form.profile.is_none() && form.add_to_sites && protocol != "SFTP" {
            // The original writes the input as a site before connecting (even if authentication fails). The host as typed, the initial folder empty.
            quick_site = Some(SiteProfile {
                name: form.host.clone(),
                protocol: connection_protocol.clone(),
                host: form.host.clone(),
                port,
                user: form.user.clone(),
                encrypted_password: native::protect_secret(&form.password).unwrap_or_default(),
                remote_directory: String::new(),
                passive: form.passive,
                encoding_name: "UTF-8".into(),
                ..Default::default()
            });
        }
        let profile = form.profile.clone();
        let fingerprint = accepted
            .or_else(|| {
                profile
                    .as_ref()
                    .map(|p| p.known_host_fingerprint.clone())
                    .filter(|f| !f.is_empty())
            })
            .unwrap_or_default();
        let private_key = profile
            .as_ref()
            .map(|p| PathBuf::from(&p.private_key_path))
            .filter(|p| !p.as_os_str().is_empty() && p.is_file())
            .unwrap_or_default();
        let config = Config {
            name: profile.as_ref().map(|p| p.name.clone()).unwrap_or_default(),
            protocol: connection_protocol.clone(),
            host: host.clone(),
            // FtpTransportPort: unchecked((ushort)port).
            port: port as u16,
            user: form.user.clone(),
            password: form.password.clone(),
            key_passphrase: if private_key.as_os_str().is_empty() {
                String::new()
            } else {
                profile
                    .as_ref()
                    .map(|p| {
                        native::unprotect_secret(&p.encrypted_key_passphrase).unwrap_or_default()
                    })
                    .unwrap_or_default()
            },
            private_key,
            fingerprint,
            passive: profile.as_ref().map_or(form.passive, |p| p.passive),
            encoding_name: profile
                .as_ref()
                .map(|p| p.encoding_name.clone())
                .unwrap_or_default(),
        };
        let initial = profile
            .as_ref()
            .map(|p| p.remote_directory.clone())
            .unwrap_or_default();
        form.busy = Some(Busy::Connecting);
        let session = form.session;
        let sftp = connection_protocol == "SFTP";
        let tx = form.tx.clone();
        if let Some(site) = quick_site {
            self.save_quick_connect_site(site);
        }
        thread::spawn(move || {
            let event = if !sftp && config.port == 0 {
                RemoteEvent::ConnectFailed {
                    session,
                    error: language.text("NDR.NET_INVALID_ZERO_PORT", "Cannot connect to port 0."),
                    config: Box::new(config),
                }
            } else {
                match connect(&config).and_then(|mut client| {
                    let path = if sftp {
                        let home = client.pwd()?;
                        if initial.is_empty() {
                            home
                        } else {
                            client.change_directory(&home, &initial)?.0
                        }
                    } else {
                        let directory = if initial.is_empty() {
                            "."
                        } else {
                            initial.as_str()
                        };
                        client.command(&format!("CWD {directory}"))?;
                        client.pwd()?
                    };
                    Ok((client, path))
                }) {
                    Ok((client, path)) => RemoteEvent::Connected {
                        session,
                        client,
                        path,
                    },
                    Err(error) => RemoteEvent::ConnectFailed {
                        session,
                        error,
                        config: Box::new(config),
                    },
                }
            };
            let _ = tx.send(event);
        });
    }

    fn remote_box_plain(&mut self, text: impl AsRef<str>, caption: impl AsRef<str>) {
        self.system_box(caption.as_ref(), text.as_ref(), MB_OK, |_, _, _| {});
    }

    /// C# SaveQuickConnectSite: appends to the list (a duplicate name is a separate entry), saves, status line.
    pub(super) fn save_quick_connect_site(&mut self, site: SiteProfile) {
        let mut sites = load_sites(&self.settings);
        let name = site.name.clone();
        sites.push(site);
        store_sites(&mut self.settings, &sites);
        // C# SaveQuickConnectSite: a failed save shows a warning box (title SaveFailedTitle, content = error), success writes the status line.
        match self.try_save() {
            Ok(()) => {
                self.status = self
                    .language_pack
                    .text("NDRRemoteSites.QuickConnectSaved", "Saved FTP site: {0}")
                    .replace("{0}", &name)
            }
            Err(error) => {
                let title = self
                    .language_pack
                    .text("NDRRemoteSites.SaveFailedTitle", "FTP site save failed");
                self.system_box(
                    &title,
                    &error,
                    ndr::msgbox::MB_OK | ndr::msgbox::MB_ICONEXCLAMATION,
                    |_, _, _| {},
                );
            }
        }
    }

    /// C# RecordRemoteHost: removes the same host (case-insensitive) and puts it first, up to 20.
    fn record_remote_host(&mut self, host: &str) {
        let value = host.trim();
        if value.is_empty() {
            return;
        }
        let mut hosts = self.settings.strings("RecentRemoteHosts");
        hosts.retain(|h| !h.eq_ignore_ascii_case(value));
        hosts.insert(0, value.to_owned());
        hosts.truncate(20);
        self.settings.set_strings("RecentRemoteHosts", hosts);
        // C# RecordRemoteHost: a failed save writes HostHistorySaveFailed to the status line.
        if let Err(error) = self.try_save() {
            self.status = self
                .language_pack
                .text(
                    "NDRRemoteSites.HostHistorySaveFailed",
                    "Could not save recent remote host history: {0}",
                )
                .replace("{0}", &error);
        }
    }

    /// C# LoadListingAsync.
    fn remote_load_listing(&mut self) {
        let Some(form) = self.remote_form() else {
            return;
        };
        if !form.connected {
            return;
        }
        let Some(client) = form.client.clone() else {
            return;
        };
        form.listing_version += 1;
        if form.busy.is_none() {
            form.busy = Some(Busy::Listing);
        }
        form.listing_valid = false;
        let directory = form.remote_path.clone();
        form.status = net_template(
            form.language
                .text("NDR.NET_READING_DIRECTORY", "Reading folder… {path}"),
            &[("path", &directory)],
        );
        let (session, listing) = (form.session, form.listing_version);
        spawn_event(&form.tx, move || {
            let result = client
                .lock()
                .map_err(|_| "Connection lock failed".to_owned())
                .and_then(|mut c| c.list(&directory));
            RemoteEvent::Listed {
                session,
                listing,
                path: directory,
                result,
            }
        });
    }

    /// C# NavigateAsync.
    fn remote_navigate(&mut self, path: String, remember: bool) {
        let Some(form) = self.remote_form() else {
            return;
        };
        if !form.connected || form.busy.is_some() {
            return;
        }
        let Some(client) = form.client.clone() else {
            return;
        };
        form.busy = Some(Busy::Navigating);
        let previous = form.remote_path.clone();
        let session = form.session;
        spawn_event(&form.tx, move || {
            let result = client
                .lock()
                .map_err(|_| "Connection lock failed".to_owned())
                .and_then(|mut c| c.change_directory(&previous, &path));
            RemoteEvent::Navigated {
                session,
                previous,
                remember,
                result,
            }
        });
    }

    /// Worker notifications of the window (every App::poll).
    pub(super) fn poll_remote_window(&mut self, ctx: &egui::Context) {
        let Some(form) = self.remote_form() else {
            return;
        };
        let events: Vec<RemoteEvent> = form.rx.try_iter().collect();
        for event in events {
            self.remote_event(event, ctx);
        }
    }

    fn remote_event(&mut self, event: RemoteEvent, ctx: &egui::Context) {
        let language = self
            .remote_form()
            .map(|form| Arc::clone(&form.language))
            .unwrap_or_else(|| Arc::new(self.language_pack.clone()));
        match event {
            RemoteEvent::LocalListed {
                version,
                path,
                history,
                result,
            } => {
                let Some(form) = self.remote_form() else {
                    return;
                };
                if version != form.local_version {
                    return;
                }
                form.local_loading = false;
                match result {
                    Ok(rows) => {
                        form.local_path = path.clone();
                        if let Some(index) = history {
                            form.local_index = Some(index);
                        } else if form
                            .local_index
                            .is_none_or(|i| !form.local_history[i].eq_ignore_ascii_case(&path))
                        {
                            let keep = form.local_index.map_or(0, |i| i + 1);
                            form.local_history.truncate(keep);
                            form.local_history.push(path);
                            if form.local_history.len() > HISTORY_CAPACITY {
                                form.local_history.remove(0);
                            }
                            form.local_index = Some(form.local_history.len() - 1);
                        }
                        form.local_grid = GridState::new(rows.len());
                        form.local_items = rows;
                        form.local_path_box = form.local_box_text();
                    }
                    Err(error) => {
                        form.local_path_box = form.local_box_text();
                        form.status = format!(
                            "{}: {error}",
                            language.text(
                                "NDR.NET_LOCAL_FOLDER_COULD_NOT_BE_READ",
                                "Local folder could not be read"
                            )
                        );
                    }
                }
            }
            RemoteEvent::Connected {
                session,
                client,
                path,
            } => {
                let Some(form) = self.remote_form() else {
                    return;
                };
                if session != form.session {
                    thread::spawn(move || {
                        let mut client = client;
                        let _ = client.close();
                    });
                    return;
                }
                form.client = Some(Arc::new(Mutex::new(client)));
                form.connected = true;
                form.busy = None;
                form.remote_path = path.clone();
                form.remote_path_box = path;
                form.remote_history.clear();
                form.status = net_template(
                    language.text(
                        "NDR.NET_CONNECTED_STATUS",
                        "{protocol} connected · Download folder: {path}",
                    ),
                    &[
                        ("protocol", form.protocol_name()),
                        ("path", &form.local_path),
                    ],
                );
                let host = prepare_host(&form.host);
                self.record_remote_host(&host);
                self.remote_load_listing();
            }
            RemoteEvent::ConnectFailed {
                session,
                error,
                config,
            } => {
                let Some(form) = self.remote_form() else {
                    return;
                };
                if session != form.session {
                    return;
                }
                form.busy = None;
                let challenge = serde_json::from_str::<Value>(&error).ok().filter(|v| {
                    matches!(
                        v.get("kind").and_then(Value::as_str),
                        Some("unknown_host_key" | "host_key_mismatch")
                    )
                });
                if let Some(challenge) = challenge {
                    let changed = challenge["kind"] == "host_key_mismatch";
                    let candidate = challenge["candidate"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    let title = self.language_pack.text(
                        if changed {
                            "NDRSFTPHostKey.ChangedTitle"
                        } else {
                            "NDRSFTPHostKey.FirstUseTitle"
                        },
                        if changed {
                            "SFTP server key changed"
                        } else {
                            "SFTP server verification"
                        },
                    );
                    let host_label = self.language_pack.text("NDRSFTPHostKey.HostLabel", "Host");
                    let fingerprint_label = self
                        .language_pack
                        .text("NDRSFTPHostKey.FingerprintLabel", "SHA-256");
                    let question = self.language_pack.text(
                        "NDRSFTPHostKey.TrustQuestion",
                        "Trust this key and continue?",
                    );
                    let prompt = format!(
                        "{host_label}: {}:{}\r\n{fingerprint_label}: {candidate}\r\n\r\n{question}",
                        config.host, config.port
                    );
                    self.system_box(
                        &title,
                        &prompt,
                        MB_YESNO | MB_ICONEXCLAMATION,
                        move |app, answer, _| {
                            app.remote_host_key_answered(answer == IDYES, candidate)
                        },
                    );
                    return;
                }
                self.remote_connect_failed(&error);
            }
            RemoteEvent::Listed {
                session,
                listing,
                path,
                result,
            } => {
                let Some(form) = self.remote_form() else {
                    return;
                };
                if session != form.session
                    || listing != form.listing_version
                    || !form.connected
                    || path != form.remote_path
                {
                    return;
                }
                form.busy = None;
                match result {
                    Ok(entries) => {
                        let rows = remote_rows_localized(&path, &entries, &language);
                        form.remote_grid = GridState::new(rows.len());
                        if let Some(select) = form.pending_select.take() {
                            for (index, row) in rows.iter().enumerate() {
                                if select.contains(&row.remote_path) {
                                    form.remote_grid.selected.insert(index);
                                }
                            }
                        }
                        form.items = rows;
                        form.listing_valid = true;
                        form.listed_path = Some(path.clone());
                        form.status = net_template(
                            language.text("NDR.NET_LISTED_ITEM_COUNT", "{path} · {count} items"),
                            &[("path", &path), ("count", &grouped(entries.len() as u64))],
                        );
                        if let Some(status) = form.pending_status.take() {
                            form.status = status;
                        }
                    }
                    Err(error) => {
                        if form.listed_path.as_deref() != Some(path.as_str()) {
                            form.items.clear();
                            form.remote_grid = GridState::new(0);
                        }
                        form.status = form.pending_status.take().unwrap_or_else(|| {
                            language.text(
                                "NDR.NET_THE_REMOTE_FOLDER_COULD_NOT_BE_READ",
                                "The remote folder could not be read.",
                            )
                        });
                        form.pending_select = None;
                        let caption = language.text("NDR.NET_REMOTE_FOLDER", "Remote folder");
                        self.remote_box(
                            caption,
                            if error == "Connection lock failed" {
                                language.text(
                                    "NDR.NET_CONNECTION_LOCK_FAILED",
                                    "Connection lock failed",
                                )
                            } else {
                                error
                            },
                        );
                    }
                }
            }
            RemoteEvent::Navigated {
                session,
                previous,
                remember,
                result,
            } => {
                let Some(form) = self.remote_form() else {
                    return;
                };
                if session != form.session || !form.connected {
                    return;
                }
                form.busy = None;
                match result {
                    Ok((next, rejected)) => {
                        if remember && next != previous {
                            form.remote_history.push(previous);
                        }
                        form.remote_path = next.clone();
                        form.remote_path_box = next;
                        form.pending_status = rejected;
                        self.remote_load_listing();
                        if let Some(form) = self.remote_form() {
                            form.busy = Some(Busy::Navigating);
                        }
                    }
                    Err(error) => {
                        form.remote_path_box = form.remote_path.clone();
                        form.status = language.text(
                            "NDR.NET_COULD_NOT_OPEN_THE_REMOTE_FOLDER",
                            "Could not open the remote folder.",
                        );
                        let caption = language.text("NDR.NET_REMOTE_FOLDER", "Remote folder");
                        self.remote_box(
                            caption,
                            if error == "Connection lock failed" {
                                language.text(
                                    "NDR.NET_CONNECTION_LOCK_FAILED",
                                    "Connection lock failed",
                                )
                            } else {
                                error
                            },
                        );
                    }
                }
            }
            RemoteEvent::Done {
                session,
                op,
                result,
                caption,
            } => {
                let Some(form) = self.remote_form() else {
                    return;
                };
                if session != form.session {
                    return;
                }
                form.busy = None;
                match op {
                    RemoteOp::Refresh => {}
                    RemoteOp::Delete { remaining } => form.pending_select = Some(remaining),
                    RemoteOp::Permissions {
                        remaining,
                        status,
                        failures,
                    } => {
                        form.pending_select = Some(remaining);
                        form.pending_status = Some(status);
                        if !failures.is_empty() {
                            let mut summary = failures
                                .iter()
                                .take(10)
                                .cloned()
                                .collect::<Vec<_>>()
                                .join("\r\n");
                            if failures.len() > 10 {
                                summary.push_str(&format!(
                                    "\r\n{}",
                                    net_template(
                                        language.text(
                                            "NDR.NET_FAILED_ITEMS_REMAINDER",
                                            "and {count} more items"
                                        ),
                                        &[("count", &grouped(failures.len() as u64 - 10))]
                                    )
                                ));
                            }
                            let caption = language.text(
                                "NDR.NET_ITEMS_WHOSE_PERMISSIONS_WERE_NOT_CHANGED",
                                "Items whose permissions were not changed",
                            );
                            self.remote_box(caption, &summary);
                        }
                    }
                }
                if let Err(error) = result {
                    self.remote_box(&caption, &error);
                }
                self.remote_load_listing();
            }
            RemoteEvent::Progress {
                path,
                bytes,
                total,
                completed,
            } => {
                if let Some(form) = self.transfer_form() {
                    form.show_progress(&path, bytes, total, completed);
                }
            }
            RemoteEvent::TransferDone {
                session,
                kind,
                result,
                cancelled,
                completed,
                transferred,
                warnings,
            } => {
                if self
                    .original_dialogs
                    .last()
                    .is_some_and(|d| matches!(d.kind, DialogKind::RemoteTransfer(_)))
                {
                    self.answer_dialog(DialogResult::RemoteTransfer, ctx);
                } else {
                    self.original_dialogs
                        .retain(|d| !matches!(d.kind, DialogKind::RemoteTransfer(_)));
                }
                self.remote_transfer_done(
                    session,
                    kind,
                    result,
                    cancelled,
                    completed,
                    transferred,
                    warnings,
                );
            }
        }
    }

    fn remote_connect_failed(&mut self, error: &str) {
        self.remote_disconnect();
        let language = self.language_pack.clone();
        if let Some(form) = self.remote_form() {
            form.status = language.text("NDR.NET_COULD_NOT_CONNECT", "Could not connect.");
        }
        self.remote_box(
            language.text(
                "NDR.NET_REMOTE_CONNECTION_FAILED",
                "Remote connection failed",
            ),
            error,
        );
    }

    /// Answer to the SFTP HostKeyReceived box: yes reconnects with this key (a site stores it in KnownHostFingerprint), no fails the connection.
    fn remote_host_key_answered(&mut self, trust: bool, fingerprint: String) {
        if !trust {
            let detail = self.language_pack.text(
                "NDR.NET_KEY_EXCHANGE_NEGOTIATION_FAILED",
                "Key exchange negotiation failed.",
            );
            return self.remote_connect_failed(&detail);
        }
        let Some(form) = self.remote_form() else {
            return;
        };
        let mut saved = None;
        if let Some(profile) = form.profile.as_mut() {
            let before = profile.clone();
            profile.known_host_fingerprint = fingerprint.clone();
            saved = Some((before, profile.clone()));
        }
        form.accepted_fingerprint = Some(fingerprint);
        if let Some((before, after)) = saved {
            // C#: after the window closes, the fingerprint is saved if that site is in RemoteSites.
            let mut sites = load_sites(&self.settings);
            if let Some(site) = sites.iter_mut().find(|s| **s == before) {
                *site = after;
                store_sites(&mut self.settings, &sites);
                self.save();
            }
        }
        self.remote_connect();
    }

    /// Close (×, Esc, close button): disconnects and closes the window. After downloads, the opening pane goes to that local folder.
    fn remote_close(&mut self, ctx: &egui::Context) {
        self.remote_disconnect();
        let Some(form) = self.remote_form() else {
            return;
        };
        let (downloaded, local, pane) = (form.downloaded, form.local_path.clone(), form.pane);
        if self
            .original_dialogs
            .last()
            .is_some_and(|d| matches!(d.kind, DialogKind::Remote(_)))
        {
            self.answer_dialog(DialogResult::Remote, ctx);
        } else {
            self.original_dialogs
                .retain(|d| !matches!(d.kind, DialogKind::Remote(_)));
        }
        if downloaded && local != DRIVES && Path::new(&local).is_dir() {
            self.navigate(pane, PathBuf::from(local), true);
        }
    }

    /// Opens the transfer progress window and runs the worker.
    fn remote_start_transfer(
        &mut self,
        title: String,
        kind: TransferKind,
        job: impl FnOnce(
            &mut Client,
            &AtomicBool,
            &AtomicBool,
            &dyn Fn(String, u64, Option<u64>, usize),
        ) -> (Result<(), String>, usize, usize)
        + Send
        + 'static,
    ) {
        if !self.exclusive_io_available() {
            return;
        }
        let language = self.language_pack.clone();
        let Some(form) = self.remote_form() else {
            return;
        };
        let Some(client) = form.client.clone() else {
            return;
        };
        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let (worker_pause, worker_cancel) = (pause.clone(), cancel.clone());
        let tx = form.tx.clone();
        let session = form.session;
        form.busy = Some(Busy::Working);
        thread::spawn(move || {
            let progress_tx = tx.clone();
            let report = move |path: String, bytes: u64, total: Option<u64>, completed: usize| {
                let _ = progress_tx.send(RemoteEvent::Progress {
                    path,
                    bytes,
                    total,
                    completed,
                });
            };
            let (result, completed, transferred, warnings) = match client.lock() {
                Ok(mut client) => {
                    let (result, completed, transferred) =
                        job(&mut client, &worker_pause, &worker_cancel, &report);
                    (result, completed, transferred, client.take_warnings().len())
                }
                Err(_) => (Err("Connection lock failed".into()), 0, 0, 0),
            };
            let cancelled = worker_cancel.load(Ordering::SeqCst)
                && result.as_ref().err().is_none_or(|e| e == "Cancelled");
            let result = if cancelled { Ok(()) } else { result };
            let _ = tx.send(RemoteEvent::TransferDone {
                session,
                kind,
                result,
                cancelled,
                completed,
                transferred,
                warnings,
            });
        });
        self.push_original_dialog(
            title,
            DialogKind::RemoteTransfer(Box::new(TransferForm::new(language, pause, cancel))),
            |_, _, _| {},
        );
    }

    pub(super) fn transfer_action(&mut self, action: TransferAction) {
        let Some(form) = self.transfer_form() else {
            return;
        };
        match action {
            TransferAction::Pause => {
                form.paused = !form.paused;
                form.pause.store(form.paused, Ordering::SeqCst);
            }
            TransferAction::Details => form.show_details = !form.show_details,
            TransferAction::Cancel => form.request_cancel(),
        }
    }

    /// Trying to close the progress window (×, Esc) requests abort (OnClosing).
    pub(super) fn transfer_close_requested(&mut self) {
        if let Some(form) = self.transfer_form() {
            form.request_cancel();
        }
    }

    /// After a transfer ends (end of C# Download/Upload/UploadFolder).
    #[allow(clippy::too_many_arguments)]
    fn remote_transfer_done(
        &mut self,
        session: u64,
        kind: TransferKind,
        result: Result<(), String>,
        cancelled: bool,
        completed: usize,
        transferred: usize,
        warnings: usize,
    ) {
        let language = self.language_pack.clone();
        let Some(form) = self.remote_form() else {
            return;
        };
        if session != form.session {
            return;
        }
        form.busy = None;
        let suffix = if warnings == 0 {
            String::new()
        } else {
            format!(
                " · {}",
                net_template(
                    language.text(
                        "NDR.NET_TIMESTAMP_WARNINGS",
                        "timestamps not preserved: {count}"
                    ),
                    &[("count", &grouped(warnings as u64))]
                )
            )
        };
        let done = grouped(completed as u64);
        let error = result.err();
        let (failed, stopped, success, caption) = match &kind {
            TransferKind::Download { .. } => (
                format!(
                    "{}{suffix}",
                    net_template(
                        language.text(
                            "NDR.NET_DOWNLOAD_FAILED_COUNT",
                            "Download failed. Completed {count}"
                        ),
                        &[("count", &done)]
                    )
                ),
                format!(
                    "{}{suffix}",
                    net_template(
                        language.text(
                            "NDR.NET_DOWNLOAD_STOPPED_COUNT",
                            "Download stopped. Completed {count}"
                        ),
                        &[("count", &done)]
                    )
                ),
                format!(
                    "{}{suffix}",
                    net_template(
                        language.text("NDR.NET_DOWNLOAD_DONE_COUNT", "{count} items downloaded."),
                        &[("count", &done)]
                    )
                ),
                language.text("NDR.NET_DOWNLOAD_FAILED", "Download failed"),
            ),
            TransferKind::Upload => (
                format!(
                    "{}{suffix}",
                    net_template(
                        language.text(
                            "NDR.NET_UPLOAD_FAILED_COUNT",
                            "Upload failed. Completed {count}"
                        ),
                        &[("count", &done)]
                    )
                ),
                format!(
                    "{}{suffix}",
                    net_template(
                        language.text(
                            "NDR.NET_UPLOAD_STOPPED_COUNT",
                            "Upload stopped. Completed {count}"
                        ),
                        &[("count", &done)]
                    )
                ),
                format!(
                    "{}{suffix}",
                    net_template(
                        language.text("NDR.NET_UPLOAD_DONE_COUNT", "{count} files uploaded."),
                        &[("count", &done)]
                    )
                ),
                language.text("NDR.NET_UPLOAD_FAILED", "Upload failed"),
            ),
            TransferKind::UploadFolder { name } => (
                format!(
                    "{}{suffix}",
                    net_template(
                        language.text(
                            "NDR.NET_FOLDER_UPLOAD_FAILED_COUNT",
                            "Folder upload failed. Completed {count}"
                        ),
                        &[("count", &done)]
                    )
                ),
                format!(
                    "{}{suffix}",
                    net_template(
                        language.text(
                            "NDR.NET_FOLDER_UPLOAD_STOPPED_COUNT",
                            "Folder upload stopped. Completed {count}"
                        ),
                        &[("count", &done)]
                    )
                ),
                format!(
                    "{}{suffix}",
                    net_template(
                        language.text("NDR.NET_FOLDER_UPLOAD_DONE", "Folder uploaded: {name}"),
                        &[("name", name)]
                    )
                ),
                language.text("NDR.NET_FOLDER_UPLOAD_FAILED", "Folder upload failed"),
            ),
        };
        let status = if error.is_some() {
            failed
        } else if cancelled {
            stopped
        } else {
            success
        };
        form.status = status.clone();
        let ok = error.is_none() && !cancelled;
        if !ok {
            form.uploads.clear();
        }
        match &kind {
            TransferKind::Download { destination } => {
                form.downloaded |= transferred > 0;
                let reload =
                    transferred > 0 && !form.local_loading && *destination == form.local_path;
                if let Some(error) = &error {
                    self.remote_box(
                        caption,
                        if error == "Connection lock failed" {
                            language
                                .text("NDR.NET_CONNECTION_LOCK_FAILED", "Connection lock failed")
                        } else {
                            error.clone()
                        },
                    );
                }
                if reload {
                    let path = destination.clone();
                    self.remote_read_local(path, None);
                }
            }
            TransferKind::Upload | TransferKind::UploadFolder { .. } => {
                if let Some(error) = &error {
                    self.remote_box(
                        caption,
                        if error == "Connection lock failed" {
                            language
                                .text("NDR.NET_CONNECTION_LOCK_FAILED", "Connection lock failed")
                        } else {
                            error.clone()
                        },
                    );
                }
                if transferred > 0 {
                    if let Some(form) = self.remote_form() {
                        form.pending_status = Some(status);
                    }
                    self.remote_load_listing();
                }
            }
        }
        if ok {
            self.completion_notice_operation(
                self.language_pack.text(
                    "NDR.NET_REMOTE_TRANSFER_COMPLETED",
                    "Remote transfer completed",
                ),
                net_template(
                    language.text("NDR.NET_TRANSFERRED_COUNT", "Items transferred: {count}"),
                    &[("count", &completed.to_string())],
                ),
            );
            self.remote_next_upload();
        } else if let Some(message) = error {
            self.error_notice_operation(
                self.language_pack
                    .text("NDR.NET_REMOTE_TRANSFER_FAILED", "Remote transfer failed"),
                message,
            );
        }
    }

    /// C# UploadSelectedLocalAsync: folders one by one as folder uploads, then the files.
    fn remote_upload_selected_local(&mut self) {
        if !self.exclusive_io_available() {
            return;
        }
        let Some(form) = self.remote_form() else {
            return;
        };
        if form.busy.is_some() {
            return;
        }
        if !form.connected {
            return self.remote_notice(
                "NDR.NET_CONNECT_TO_A_REMOTE_SERVER_FIRST",
                "Connect to a remote server first.",
            );
        }
        if !form.listing_valid {
            return;
        }
        let selected = form.selected_local();
        if selected.is_empty() {
            return self.remote_notice(
                "NDR.NET_SELECT_LOCAL_FILES_OR_FOLDERS_TO_UPLOAD",
                "Select local files or folders to upload.",
            );
        }
        if selected
            .iter()
            .any(|item| item.is_dir && item.path.parent().is_none())
        {
            return self.remote_notice(
                "NDR.NET_SELECT_A_FOLDER_INSIDE_THE_DRIVE_INSTEAD_OF",
                "Select a folder inside the drive instead of the drive root.",
            );
        }
        let files: Vec<PathBuf> = selected
            .iter()
            .filter(|i| !i.is_dir)
            .map(|i| i.path.clone())
            .collect();
        form.uploads = selected
            .iter()
            .filter(|i| i.is_dir)
            .map(|i| UploadStep::Folder(i.path.clone()))
            .collect();
        if !files.is_empty() {
            form.uploads.push_back(UploadStep::Files(files));
        }
        self.remote_next_upload();
    }

    fn remote_next_upload(&mut self) {
        let Some(step) = self.remote_form().and_then(|f| f.uploads.pop_front()) else {
            return;
        };
        match step {
            UploadStep::Folder(path) => self.remote_upload_folder(Some(path)),
            UploadStep::Files(files) => self.remote_upload_files(Some(files)),
        }
    }

    /// C# DownloadSelectedAsync.
    fn remote_download(&mut self) {
        let language = self.language_pack.clone();
        let Some(form) = self.remote_form() else {
            return;
        };
        if !form.connected {
            return self.remote_notice(
                "NDR.NET_CONNECT_TO_A_REMOTE_SERVER_FIRST",
                "Connect to a remote server first.",
            );
        }
        if form.busy.is_some() {
            return;
        }
        let destination = form.local_path.clone();
        if destination == DRIVES {
            return self.remote_notice(
                "NDR.NET_SELECT_A_LOCAL_DRIVE_FIRST",
                "Select a local drive first.",
            );
        }
        let selected = form.selected_remote();
        if selected.is_empty() {
            return self.remote_notice(
                "NDR.NET_SELECT_THE_FILES_TO_DOWNLOAD",
                "Select the files to download.",
            );
        }
        let collisions = selected
            .iter()
            .filter(|e| {
                safe_local_name(&e.name).is_some_and(|n| {
                    std::fs::symlink_metadata(Path::new(&destination).join(n)).is_ok()
                })
            })
            .count();
        if collisions == 0 {
            return self.remote_begin_download(destination, selected, false);
        }
        let text = net_template(
            language.text(
                "NDR.NET_LOCAL_CONFLICT_PROMPT",
                "The local folder already has {count} items with the same names. Overwrite them?",
            ),
            &[("count", &collisions.to_string())],
        );
        let caption = language.text("NDR.NET_NAME_CONFLICT", "Name conflict");
        self.system_box(
            &caption,
            &text,
            MB_YESNOCANCEL | MB_ICONEXCLAMATION,
            move |app, answer, _| {
                if answer != IDCANCEL {
                    app.remote_begin_download(destination, selected, answer == IDYES);
                }
            },
        );
    }

    fn remote_begin_download(
        &mut self,
        destination: String,
        selected: Vec<RemoteRow>,
        overwrite: bool,
    ) {
        if !self.exclusive_io_available() {
            return;
        }
        let language = self.language_pack.clone();
        if let Err(error) = std::fs::create_dir_all(&destination) {
            return self.remote_box(
                language.text("NDR.NET_DOWNLOAD_FAILED", "Download failed"),
                error.to_string(),
            );
        }
        let title = language
            .text("NDR.NET_REMOTE_DOWNLOAD", "Remote download")
            .to_owned();
        let kind = TransferKind::Download {
            destination: destination.clone(),
        };
        self.remote_start_transfer(title, kind, move |client, pause, cancel, report| {
            let (mut completed, mut transferred) = (0usize, 0usize);
            let result = (|| {
                for entry in &selected {
                    wait_if_paused(pause, cancel);
                    check(cancel)?;
                    let local = Path::new(&destination).join(
                        safe_local_name(&entry.name).ok_or_else(|| {
                            language
                                .text("NDR.NET_UNSAFE_FILENAME", "The remote filename is unsafe.")
                        })?,
                    );
                    if std::fs::symlink_metadata(&local).is_ok() && !overwrite {
                        // A skipped item was handled but not downloaded.
                        // Keep transfer statistics limited to actual downloads.
                        report(
                            format!(
                                "{}: {}",
                                language.text("NDR.NET_SKIPPED", "Skipped"),
                                entry.name
                            ),
                            0,
                            None,
                            completed,
                        );
                        continue;
                    }
                    report(entry.remote_path.clone(), 0, entry.size, completed);
                    let base = completed;
                    let mut files = 0;
                    client.download_tree_with_conflicts(
                        &entry.remote_path,
                        &local,
                        cancel,
                        &mut |_, _, _| {
                            if overwrite {
                                ConflictChoice::Overwrite
                            } else {
                                ConflictChoice::Skip
                            }
                        },
                        &mut |p| {
                            wait_if_paused(pause, cancel);
                            files = p.files as usize;
                            report(p.path.clone(), p.bytes, None, base + files);
                        },
                    )?;
                    completed = base + files.max(1);
                    transferred += 1;
                    report(
                        entry.remote_path.clone(),
                        entry.size.unwrap_or(0),
                        entry.size,
                        completed,
                    );
                }
                Ok(())
            })();
            (result, completed, transferred)
        });
    }

    /// C# UploadFilesAsync(requestedPaths).
    fn remote_upload_files(&mut self, requested: Option<Vec<PathBuf>>) {
        let language = self.language_pack.clone();
        let Some(form) = self.remote_form() else {
            return;
        };
        if form.busy.is_some() {
            return;
        }
        if !form.connected {
            return self.remote_notice(
                "NDR.NET_CONNECT_TO_A_REMOTE_SERVER_FIRST",
                "Connect to a remote server first.",
            );
        }
        if !form.listing_valid {
            return;
        }
        let paths: Vec<PathBuf> = match requested {
            Some(paths) => {
                let mut unique: Vec<PathBuf> = Vec::new();
                for path in paths.into_iter().filter(|p| p.is_file()) {
                    if !unique.iter().any(|u| {
                        u.to_string_lossy()
                            .eq_ignore_ascii_case(&path.to_string_lossy())
                    }) {
                        unique.push(path);
                    }
                }
                unique
            }
            None => {
                let initial = if form.local_path == DRIVES {
                    native::documents_folder().unwrap_or_default()
                } else {
                    PathBuf::from(&form.local_path)
                };
                (self.remote_hooks.open_files)(
                    &language.text("NDR.NET_SELECT_FILES_TO_UPLOAD", "Select files to upload"),
                    Some(&initial),
                )
            }
        };
        if paths.is_empty() {
            return;
        }
        let Some(form) = self.remote_form() else {
            return;
        };
        if !form.connected || form.busy.is_some() || !form.listing_valid {
            return;
        }
        let remote_directory = form.remote_path.clone();
        let collisions: Vec<PathBuf> = paths
            .iter()
            .filter(|file| {
                let name = file
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                form.items
                    .iter()
                    .any(|e| !e.is_dir && e.name.eq_ignore_ascii_case(&name))
            })
            .cloned()
            .collect();
        if collisions.is_empty() {
            return self.remote_begin_upload(remote_directory, paths);
        }
        let text = net_template(
            language.text(
                "NDR.NET_REMOTE_CONFLICT_PROMPT",
                "The remote folder already has {count} files with the same names. Overwrite them?",
            ),
            &[("count", &grouped(collisions.len() as u64))],
        );
        let caption = language.text("NDR.NET_REMOTE_NAME_CONFLICT", "Remote name conflict");
        self.system_box(
            &caption,
            &text,
            MB_YESNOCANCEL | MB_ICONEXCLAMATION,
            move |app, answer, _| {
                if answer == IDCANCEL {
                    if let Some(form) = app.remote_form() {
                        form.uploads.clear();
                    }
                    return;
                }
                let list = if answer == IDYES {
                    paths
                } else {
                    paths
                        .into_iter()
                        .filter(|p| !collisions.contains(p))
                        .collect()
                };
                app.remote_begin_upload(remote_directory, list);
            },
        );
    }

    fn remote_begin_upload(&mut self, remote_directory: String, files: Vec<PathBuf>) {
        let language = self.language_pack.clone();
        let title = language
            .text("NDR.NET_REMOTE_UPLOAD", "Remote upload")
            .to_owned();
        self.remote_start_transfer(
            title,
            TransferKind::Upload,
            move |client, pause, cancel, report| {
                let (mut completed, mut transferred) = (0usize, 0usize);
                let result = (|| {
                    for file in &files {
                        wait_if_paused(pause, cancel);
                        check(cancel)?;
                        let name = file
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let remote = format!("{}/{name}", remote_directory.trim_end_matches('/'));
                        let size = std::fs::metadata(file).map(|m| m.len()).ok();
                        report(remote.clone(), 0, size, completed);
                        client.upload_tree_with_conflicts(
                            file,
                            &remote,
                            cancel,
                            &mut |_, _, _| ConflictChoice::Overwrite,
                            &mut |p| {
                                wait_if_paused(pause, cancel);
                                report(p.path.clone(), p.bytes, size, completed);
                            },
                        )?;
                        completed += 1;
                        transferred += 1;
                        report(remote, size.unwrap_or(0), size, completed);
                    }
                    Ok(())
                })();
                (result, completed, transferred)
            },
        );
    }

    /// C# UploadFolderAsync(selectedLocalRoot).
    fn remote_upload_folder(&mut self, selected: Option<PathBuf>) {
        let language = self.language_pack.clone();
        let Some(form) = self.remote_form() else {
            return;
        };
        if form.busy.is_some() {
            return;
        }
        if !form.connected {
            return self.remote_notice(
                "NDR.NET_CONNECT_TO_A_REMOTE_SERVER_FIRST",
                "Connect to a remote server first.",
            );
        }
        if !form.listing_valid {
            return;
        }
        let root = match selected {
            Some(root) => root,
            None => {
                let initial = if form.local_path == DRIVES {
                    native::documents_folder().unwrap_or_default()
                } else {
                    PathBuf::from(&form.local_path)
                };
                match (self.folder_picker)(
                    &language.text(
                        "NDR.NET_SELECT_A_FOLDER_TO_UPLOAD",
                        "Select a folder to upload",
                    ),
                    Some(&initial),
                ) {
                    Some(root) => root,
                    None => return,
                }
            }
        };
        let Some(form) = self.remote_form() else {
            return;
        };
        if !form.connected || form.busy.is_some() || !form.listing_valid {
            return;
        }
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let remote_root = format!("{}/{name}", form.remote_path.trim_end_matches('/'));
        let title = language
            .text("NDR.NET_REMOTE_FOLDER_UPLOAD", "Remote folder upload")
            .to_owned();
        self.remote_start_transfer(
            title,
            TransferKind::UploadFolder { name },
            move |client, pause, cancel, report| {
                let mut completed = 0usize;
                report(remote_root.clone(), 0, None, 0);
                let result = client.upload_tree_with_conflicts(
                    &root,
                    &remote_root,
                    cancel,
                    &mut |_, _, _| ConflictChoice::Overwrite,
                    &mut |p| {
                        wait_if_paused(pause, cancel);
                        completed = p.files as usize;
                        report(p.path.clone(), p.bytes, None, completed);
                    },
                );
                // Reread the list when a remote folder was created or at least one file was uploaded.
                let transferred = usize::from(result.is_ok() || completed > 0);
                (result, completed.max(transferred), transferred)
            },
        );
    }

    /// C# CreateRemoteFolderAsync.
    fn remote_new_folder(&mut self) {
        let language = self.language_pack.clone();
        self.prompt(
            &language.text("NDR.NET_NEW_REMOTE_FOLDER", "New remote folder"),
            &language.text("NDRVault.FolderName", "Folder name"),
            "NewFolder",
            None,
            false,
            move |app, value, _| {
                let Some(name) =
                    value.filter(|n| !n.trim().is_empty() && !n.contains('/') && !n.contains('\\'))
                else {
                    return;
                };
                let caption = app.remote_labels().menu[0].clone();
                app.remote_run(caption, RemoteOp::Refresh, move |client, directory| {
                    client.mkdir(&format!("{}/{name}", directory.trim_end_matches('/')))
                });
            },
        );
    }

    /// Runs one remote action on the worker (rereads when done). caption = failure box caption (menu name).
    fn remote_run(
        &mut self,
        caption: String,
        op: RemoteOp,
        job: impl FnOnce(&mut Client, &str) -> Result<(), String> + Send + 'static,
    ) {
        let Some(form) = self.remote_form() else {
            return;
        };
        let Some(client) = form.client.clone() else {
            return;
        };
        if !form.connected {
            return;
        }
        form.busy = Some(Busy::Working);
        let (session, directory) = (form.session, form.remote_path.clone());
        spawn_event(&form.tx, move || {
            let result = client
                .lock()
                .map_err(|_| "Connection lock failed".to_owned())
                .and_then(|mut c| job(&mut c, &directory));
            RemoteEvent::Done {
                session,
                op,
                result,
                caption,
            }
        });
    }

    /// C# RenameRemoteAsync.
    fn remote_rename(&mut self) {
        let language = self.language_pack.clone();
        let caption = self.remote_labels().menu[1].clone();
        let Some(form) = self.remote_form() else {
            return;
        };
        let Some(entry) = form.current_remote().filter(|e| !e.is_parent) else {
            return self.remote_box(
                &caption,
                language.text(
                    "NDR.NET_SELECT_ONE_REMOTE_ITEM_TO_RENAME",
                    "Select one remote item to rename.",
                ),
            );
        };
        self.prompt(
            &language.text("NDR.NET_RENAME_REMOTE_ITEM", "Rename remote item"),
            &language.text("NDR.NET_NEW_NAME", "New name"),
            &entry.name.clone(),
            None,
            false,
            move |app, value, _| {
                let Some(name) =
                    value.filter(|n| !n.trim().is_empty() && !n.contains('/') && !n.contains('\\'))
                else {
                    return;
                };
                let target = format!(
                    "{}/{name}",
                    parent_path(&entry.remote_path).trim_end_matches('/')
                );
                let source = entry.remote_path.clone();
                app.remote_run(caption, RemoteOp::Refresh, move |client, _| {
                    client.rename(&source, &target)
                });
            },
        );
    }

    /// C# DeleteRemoteAsync.
    fn remote_delete(&mut self) {
        let language = self.language_pack.clone();
        let caption = self.remote_labels().menu[2].clone();
        let Some(form) = self.remote_form() else {
            return;
        };
        if form.busy.is_some() {
            return;
        }
        let selected = form.selected_remote();
        if selected.is_empty() {
            return self.remote_box(
                &caption,
                language.text(
                    "NDR.NET_SELECT_THE_REMOTE_FILES_OR_FOLDERS_TO_DELETE",
                    "Select the remote files or folders to delete.",
                ),
            );
        }
        let first = selected[0].name.clone();
        self.delete_warning(
            DeleteWarningMode::NetworkDelete,
            selected.len(),
            &first,
            move |app, choice, _| {
                if choice == DeleteWarningChoice::No {
                    return;
                }
                let remaining: HashSet<String> =
                    selected.iter().map(|e| e.remote_path.clone()).collect();
                let Some(form) = app.remote_form() else {
                    return;
                };
                let Some(client) = form.client.clone() else {
                    return;
                };
                form.busy = Some(Busy::Working);
                let session = form.session;
                spawn_event(&form.tx, move || {
                    let mut remaining = remaining;
                    let cancel = AtomicBool::new(false);
                    let result = client
                        .lock()
                        .map_err(|_| "Connection lock failed".to_owned())
                        .and_then(|mut client| {
                            for entry in &selected {
                                if entry.is_dir {
                                    client.delete_tree(&entry.remote_path, &cancel)?
                                } else {
                                    client.delete(&entry.remote_path, false)?
                                }
                                remaining.remove(&entry.remote_path);
                            }
                            Ok(())
                        });
                    RemoteEvent::Done {
                        session,
                        op: RemoteOp::Delete { remaining },
                        result,
                        caption,
                    }
                });
            },
        );
    }

    /// C# ChangeRemotePermissionsAsync: a permission window per item (all/skip/OK/cancel); when unknown, a one-time "default 644" confirmation.
    fn remote_permissions(&mut self) {
        let language = self.language_pack.clone();
        let caption = self.remote_labels().menu[3].clone();
        let Some(form) = self.remote_form() else {
            return;
        };
        let selected = form.selected_remote();
        if selected.is_empty() {
            return self.remote_box(
                &caption,
                language.text(
                    "NDR.NET_SELECT_THE_REMOTE_ITEMS_WHOSE_PERMISSIONS_TO_CHANGE",
                    "Select the remote items whose permissions to change.",
                ),
            );
        }
        if !form.connected {
            return self.remote_box(
                &caption,
                language.text(
                    "NDR.NET_CONNECT_TO_A_REMOTE_SERVER_FIRST",
                    "Connect to a remote server first.",
                ),
            );
        }
        self.permission_step(
            PermissionRun {
                entries: selected,
                index: 0,
                apply_all: None,
                default_confirmed: false,
                plan: Vec::new(),
                skipped: 0,
            },
            false,
        );
    }

    fn permission_step(&mut self, mut run: PermissionRun, stopped: bool) {
        let language = self.language_pack.clone();
        if stopped || run.index >= run.entries.len() {
            return self.permission_finish(run, stopped);
        }
        let entry = run.entries[run.index].clone();
        if let Some(mode) = run.apply_all {
            run.plan.push((entry, mode));
            run.index += 1;
            return self.permission_step(run, false);
        }
        let mode = match entry.mode {
            Some(mode) => mode & 0o777,
            None if !run.default_confirmed => {
                let text = language.text(
                    "NDR.NET_THE_SERVER_DID_NOT_REPORT_THIS_ITEM_S",
                    "The server did not report this item's permissions. Edit it starting from 644?",
                );
                self.system_box(
                    &language.text("NDR.NET_REMOTE_PERMISSIONS", "Remote permissions"),
                    &text,
                    MB_YESNO | MB_ICONEXCLAMATION,
                    move |app, answer, _| {
                        if answer != IDYES {
                            return app.permission_finish(run, true);
                        }
                        run.default_confirmed = true;
                        app.permission_editor(run, 0o644);
                    },
                );
                return;
            }
            None => 0o644,
        };
        self.permission_editor(run, mode);
    }

    fn permission_editor(&mut self, run: PermissionRun, mode: u32) {
        let entry = &run.entries[run.index];
        let form = PermissionForm::new(mode, &entry.name, &entry.remote_path);
        let title = self
            .language_pack
            .text("formFTPAttributes.Form.Caption", "FTP Change Attributes");
        self.push_original_dialog(
            title,
            DialogKind::RemotePermissions(Box::new(form)),
            move |app, result, _| {
                let mut run = run;
                let DialogResult::RemotePermissions(choice) = result else {
                    return;
                };
                match choice {
                    None => app.permission_finish(run, true),
                    Some((PermissionAction::SkipCurrent, _)) => {
                        run.skipped += 1;
                        run.index += 1;
                        app.permission_step(run, false);
                    }
                    Some((action, mode)) => {
                        let entry = run.entries[run.index].clone();
                        run.plan.push((entry, mode));
                        if action == PermissionAction::ApplyAllRemaining {
                            run.apply_all = Some(mode);
                        }
                        run.index += 1;
                        app.permission_step(run, false);
                    }
                }
            },
        );
    }

    /// Applies the chosen permissions, rereads, then "changed permissions of N/M items, skipped K( (aborted))".
    fn permission_finish(&mut self, run: PermissionRun, stopped: bool) {
        let language = self.language_pack.clone();
        if run.plan.is_empty() && run.skipped == 0 {
            return;
        }
        let total = run.entries.len();
        let skipped = run.skipped;
        let caption = self.remote_labels().menu[3].clone();
        let Some(form) = self.remote_form() else {
            return;
        };
        let Some(client) = form.client.clone() else {
            return;
        };
        form.busy = Some(Busy::Working);
        let session = form.session;
        let plan = run.plan;
        let remaining: HashSet<String> =
            run.entries.iter().map(|e| e.remote_path.clone()).collect();
        spawn_event(&form.tx, move || {
            let mut remaining = remaining;
            let mut failures = Vec::new();
            let mut succeeded = 0u64;
            match client.lock() {
                Ok(mut client) => {
                    for (entry, mode) in &plan {
                        match client.chmod(&entry.remote_path, *mode & 0o777) {
                            Ok(()) => {
                                succeeded += 1;
                                remaining.remove(&entry.remote_path);
                            }
                            Err(error) => failures.push(format!("{}: {error}", entry.name)),
                        }
                    }
                }
                Err(_) => failures.push(
                    language.text("NDR.NET_CONNECTION_LOCK_FAILED", "Connection lock failed"),
                ),
            }
            let status = net_template(
                language.text(
                    "NDR.NET_PERMISSIONS_RESULT",
                    "Permissions changed: {done}/{total} · Skipped: {skipped}",
                ),
                &[
                    ("done", &grouped(succeeded)),
                    ("total", &grouped(total as u64)),
                    ("skipped", &grouped(skipped as u64)),
                ],
            );
            let status = if stopped {
                net_template(
                    language.text("NDR.NET_PERMISSIONS_STOPPED", "{summary} (stopped)"),
                    &[("summary", &status)],
                )
            } else {
                status
            };
            RemoteEvent::Done {
                session,
                op: RemoteOp::Permissions {
                    remaining,
                    status,
                    failures,
                },
                result: Ok(()),
                caption,
            }
        });
    }
}

#[cfg(test)]
mod localized_remote_tests {
    use super::*;

    #[test]
    fn known_validation_localizes_without_changing_server_or_os_diagnostics() {
        let (root, _ctx, app) =
            super::super::tools_tests::fixture("remote-error-localization", "ko");
        let test = RemoteValidation::AuthFailed;
        assert_eq!(
            RemoteValidation::classify("SSH authentication failed"),
            Some(test)
        );
        assert_eq!(
            remote_error_text(&app.language_pack, "SSH authentication failed"),
            "SSH 인증에 실패했습니다. 사용자 이름과 인증 정보를 확인하세요."
        );
        assert_eq!(
            remote_error_text(&app.language_pack, "530 SSH authentication failed"),
            "530 SSH authentication failed"
        );
        assert_eq!(
            remote_error_text(&app.language_pack, "Access is denied. (os error 5)"),
            "Access is denied. (os error 5)"
        );
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn network_templates_keep_inserted_paths_and_unknown_tokens_verbatim() {
        assert_eq!(
            net_template(
                "{path} · {count} · {future}".into(),
                &[("path", r"C:\{count}\file"), ("count", "22")]
            ),
            r"C:\{count}\file · 22 · {future}"
        );
    }

    #[test]
    fn remote_dialog_and_transfer_status_read_the_selected_locale() {
        let (root, _ctx, mut app) = super::super::tools_tests::fixture("remote-i18n-keys", "en");
        let catalogs = root.join("catalogs");
        std::fs::create_dir(&catalogs).unwrap();
        std::fs::write(catalogs.join("fr.lang"),
            "[NDR]\nNET_CONNECT_TO_A_HOST=Connectez-vous à un serveur.\nNET_NDR_REMOTE_CONNECTION=Connexion distante NDR\nNET_UPLOAD_DONE_COUNT=Envois : {count}\n").unwrap();
        app.language = "fr".into();
        app.language_pack = compat::Language::load(&catalogs, "fr");
        app.open_remote_window(None, None);
        assert_eq!(
            app.original_dialogs.last().unwrap().title,
            "Connexion distante NDR"
        );
        assert_eq!(
            app.remote_form().unwrap().status,
            "Connectez-vous à un serveur."
        );
        app.remote_transfer_done(0, TransferKind::Upload, Ok(()), false, 5, 0, 0);
        assert_eq!(app.remote_form().unwrap().status, "Envois : 5");
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }
}
