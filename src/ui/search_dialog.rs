//! C# SearchWindow + SearchAsync (find files and folders): search location list (presets, browse, add, up/down/remove, save), name history,
//! category, extension, content, size range, date range, date basis, options. Results become the active pane list like C# (F5 returns to the original list).
//! Rules are ndr::tools::search_advanced. Difference: dates are typed as "yyyy-MM-dd" text instead of a calendar.
use super::combo_focus::ComboRowUi as _;
use super::dialog_focus::ButtonUi as _;
use super::original_dialogs::{DialogKind, DialogResult};
use super::tools_dialog::network_share_code;
use super::*;
use ndr::msgbox::{MB_ICONASTERISK, MB_ICONEXCLAMATION, MB_OK};
use ndr::tools::{SearchCategory, SearchCriteria, SearchTimeKind};

const MAXIMUM_PATTERN_HISTORY: usize = 20;

/// Bind a filesystem search to its destination's committed local tab.
/// Remote and Vault rows have different identity and mutation contracts.
#[derive(Clone, Debug)]
pub(super) struct SearchOrigin {
    pane: usize,
    generation: u64,
    tab: usize,
    path: PathBuf,
}
impl SearchOrigin {
    pub(super) fn capture(app: &App, index: usize) -> Option<Self> {
        let pane = app.panes.get(index)?;
        if pane.pending_local_navigation.is_some()
            || pane.archive.is_some()
            || pane.remote.is_some()
            || pane.vault.is_some()
            || pane.active_network_tab()
            || app
                .navigation_auth_pending
                .iter()
                .any(|(i, g, _)| *i == index && *g == pane.generation)
        {
            return None;
        }
        Some(Self {
            pane: index,
            generation: pane.generation,
            tab: pane.tab,
            path: pane.path.clone(),
        })
    }
    fn matches(&self, app: &App) -> bool {
        Self::capture(app, self.pane).is_some_and(|current| {
            current.generation == self.generation && self.same_location(&current)
        })
    }
    fn same_location(&self, current: &Self) -> bool {
        current.tab == self.tab && current.path.as_os_str() == self.path.as_os_str()
    }
}

pub(super) struct SearchResults {
    pub(super) entries: Vec<Entry>,
    pub(super) prepared: Option<super::panes::PreparedLocalListing>,
}
impl SearchResults {
    pub(super) fn prepare(
        mut entries: Vec<Entry>,
        plan: super::panes::LocalListingPlan,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        let prepared = if entries.len() >= 16_384 {
            Some(
                plan.prepare_search(&mut entries, cancel)
                    .ok_or_else(|| "Cancelled".to_owned())?,
            )
        } else {
            None
        };
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".to_owned());
        }
        Ok(Self { entries, prepared })
    }
}

fn search_text(language: &compat::Language, key: &str, en: &str, ko: &str) -> String {
    let fallback = if language.code.eq_ignore_ascii_case("ko") {
        ko
    } else {
        en
    };
    language.text(&format!("formNDRSearch.{key}"), fallback)
}

#[derive(Clone, Debug)]
pub(super) struct SearchForm {
    pub root: String,
    pub locations: Vec<String>,
    pub selected_location: Option<usize>,
    pub patterns: String,
    pub history: Vec<String>,
    pub category: usize,
    pub extensions: String,
    pub content: String,
    pub minimum: String,
    pub minimum_unit: usize,
    pub maximum: String,
    pub maximum_unit: usize,
    pub date_from: String,
    pub time_from: String,
    pub date_to: String,
    pub time_to: String,
    pub time_kind: usize,
    pub recursive: bool,
    pub hidden: bool,
    pub files: bool,
    pub folders: bool,
    pub match_case: bool,
    pub custom2: Option<String>,
}

/// SearchWindow buttons and preset actions.
pub(super) enum SearchAction {
    Search,
    Cancel,
    Browse,
    Add,
    Preset(usize),
    Up,
    Down,
    Remove,
    SaveLocations,
}

/// NormalizeLocation: strips quotes and spaces and expands environment variables into a full path.
fn normalize_location(value: &str) -> Option<String> {
    let value = value.trim().trim_matches('"');
    if value.is_empty() {
        return None;
    }
    let expanded = native::expand_environment(value);
    std::path::absolute(expanded)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// TrySize: None when empty, a non-negative decimal x unit (bytes, KiB, MiB, GiB).
fn size(value: &str, unit: usize) -> Result<Option<u64>, ()> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if (whole.is_empty() && fraction.is_empty())
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(());
    }
    let multiplier = 1u64 << (10 * unit.min(3));
    let whole = whole
        .bytes()
        .try_fold(0u64, |n, b| {
            n.checked_mul(10)?.checked_add(u64::from(b - b'0'))
        })
        .ok_or(())?;
    // Evaluate the fractional digits from right to left. Integer division
    // preserves the exact floor of the scaled decimal without floating-point
    // rounding, even for an arbitrarily long fractional part.
    let fraction = fraction
        .bytes()
        .rev()
        .fold(0u64, |n, b| (u64::from(b - b'0') * multiplier + n) / 10);
    let bytes = whole
        .checked_mul(multiplier)
        .and_then(|n| n.checked_add(fraction))
        .ok_or(())?;
    (bytes <= i64::MAX as u64).then_some(Some(bytes)).ok_or(())
}

#[test]
fn search_size_rejects_nonfinite_and_out_of_range_values() {
    for invalid in [
        "NaN",
        "nan",
        "inf",
        "Infinity",
        "-1",
        "9223372036854775808",
        ".",
        "1.2.3",
    ] {
        assert!(size(invalid, 0).is_err(), "{invalid}");
    }
    assert!(size("99999999999", 3).is_err());
    assert_eq!(size("", 0), Ok(None));
    assert_eq!(size("1.5", 1), Ok(Some(1536)));
    assert_eq!(size("0", 3), Ok(Some(0)));
    assert_eq!(size("9223372036854775807", 0), Ok(Some(i64::MAX as u64)));
    assert_eq!(
        size("9223372036854775807.9999999999999999", 0),
        Ok(Some(i64::MAX as u64))
    );
    assert_eq!(size(".5", 1), Ok(Some(512)));
    assert_eq!(size("1.", 1), Ok(Some(1024)));
    assert_eq!(size("0.00097656249999999999999999", 1), Ok(Some(0)));
    assert_eq!(size("0.0009765625", 1), Ok(Some(1)));
}

/// TryDateTime: None without a date (the time must be empty too). Without a time the start is midnight and the end the last moment of that day. The end includes up to the end of the minute/second.
fn date_time(
    date: &str,
    time: &str,
    inclusive_end: bool,
) -> Result<Option<std::time::SystemTime>, ()> {
    date_time_using(date, time, inclusive_end, |value, latest| {
        let local = value.and_local_timezone(chrono::Local);
        (if latest {
            local.latest()
        } else {
            local.earliest()
        })
        .map(std::time::SystemTime::from)
    })
}

fn date_time_using(
    date: &str,
    time: &str,
    inclusive_end: bool,
    local: impl Fn(chrono::NaiveDateTime, bool) -> Option<std::time::SystemTime>,
) -> Result<Option<std::time::SystemTime>, ()> {
    let (date, time) = (date.trim(), time.trim());
    if date.is_empty() {
        return if time.is_empty() { Ok(None) } else { Err(()) };
    }
    let day = ["%Y-%m-%d", "%Y/%m/%d", "%Y.%m.%d"]
        .iter()
        .find_map(|f| chrono::NaiveDate::parse_from_str(date, f).ok())
        .ok_or(())?;
    if time.is_empty() {
        // Resolve the next local midnight, not midnight + 24 hours:
        // a civil day can be 23 or 25 hours across a DST transition.
        let boundary = if inclusive_end {
            day.succ_opt().ok_or(())?
        } else {
            day
        }
        .and_hms_opt(0, 0, 0)
        .ok_or(())?;
        let start = local(boundary, false).ok_or(())?;
        return if inclusive_end {
            start
                .checked_sub(Duration::from_nanos(100))
                .map(Some)
                .ok_or(())
        } else {
            Ok(Some(start))
        };
    }
    let (format, step) = match time.len() {
        5 => ("%H:%M", 60),
        8 => ("%H:%M:%S", 1),
        _ => return Err(()),
    };
    let parsed = local(
        day.and_time(chrono::NaiveTime::parse_from_str(time, format).map_err(|_| ())?),
        inclusive_end,
    )
    .ok_or(())?;
    if inclusive_end {
        parsed
            .checked_add(Duration::from_secs(step) - Duration::from_nanos(100))
            .map(Some)
            .ok_or(())
    } else {
        Ok(Some(parsed))
    }
}

#[test]
fn search_date_bounds_respect_short_long_and_ambiguous_local_days() {
    use std::time::SystemTime;
    let utc = |v: chrono::NaiveDateTime| SystemTime::from(v.and_utc());
    let spring = chrono::NaiveDate::from_ymd_opt(2026, 3, 8).unwrap();
    let fall = chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
    let resolve = |value: chrono::NaiveDateTime, latest: bool| {
        let day = value.date();
        let hour = chrono::Timelike::hour(&value);
        if day == spring && hour == 2 {
            return None;
        }
        let daylight = if day == fall && hour == 1 {
            !latest
        } else {
            (day > spring || (day == spring && hour >= 3))
                && (day < fall || (day == fall && hour < 1))
        };
        Some(utc(value) + Duration::from_secs(if daylight { 4 * 3600 } else { 5 * 3600 }))
    };
    for (day, hours) in [("2026-03-08", 23), ("2026-11-01", 25)] {
        let start = date_time_using(day, "", false, resolve).unwrap().unwrap();
        let end = date_time_using(day, "", true, resolve).unwrap().unwrap();
        assert_eq!(
            end.duration_since(start).unwrap() + Duration::from_nanos(100),
            Duration::from_secs(hours * 3600)
        );
    }
    let start = date_time_using("2026-11-01", "01:15", false, resolve)
        .unwrap()
        .unwrap();
    let end = date_time_using("2026-11-01", "01:15", true, resolve)
        .unwrap()
        .unwrap();
    assert_eq!(
        end.duration_since(start).unwrap() + Duration::from_nanos(100),
        Duration::from_secs(3660)
    );
    assert!(date_time_using("2026-03-08", "02:15", false, resolve).is_err());
}

fn add_unique(form: &mut SearchForm, value: &str) {
    if let Some(path) = normalize_location(value) {
        if !form.locations.iter().any(|known| {
            ndr::names::equals_ignore_case(
                known.trim_end_matches('\\'),
                path.trim_end_matches('\\'),
            )
        }) {
            form.locations.push(path);
        }
    }
}

impl SearchForm {
    pub(super) fn new(
        initial: &str,
        pattern: &str,
        saved: &[String],
        history: &[String],
        custom2: Option<String>,
    ) -> Self {
        let mut form = Self {
            root: initial.into(),
            locations: vec![],
            selected_location: None,
            patterns: if pattern.trim().is_empty() {
                "*".into()
            } else {
                pattern.into()
            },
            history: vec![],
            category: 0,
            extensions: "*.*".into(),
            content: String::new(),
            minimum: String::new(),
            minimum_unit: 0,
            maximum: String::new(),
            maximum_unit: 0,
            date_from: String::new(),
            time_from: String::new(),
            date_to: String::new(),
            time_to: String::new(),
            time_kind: 0,
            recursive: true,
            hidden: false,
            files: true,
            folders: false,
            match_case: false,
            custom2,
        };
        for item in history.iter().filter(|p| !p.trim().is_empty()) {
            if !form.history.iter().any(|h| h.eq_ignore_ascii_case(item))
                && form.history.len() < MAXIMUM_PATTERN_HISTORY
            {
                form.history.push(item.clone());
            }
        }
        for path in saved {
            add_unique(&mut form, path);
        }
        add_unique(&mut form, initial);
        form
    }

    /// AddLocation: only existing folders (or UNC), putting that path in the field too. Err when missing.
    pub(super) fn add_location(&mut self, value: &str) -> Result<(), ()> {
        let path = normalize_location(value)
            .filter(|p| Path::new(p).is_dir() || p.starts_with("\\\\"))
            .ok_or(())?;
        self.root = path.clone();
        add_unique(self, &path);
        self.selected_location = self
            .locations
            .iter()
            .position(|l| l.eq_ignore_ascii_case(&path));
        Ok(())
    }

    /// AddAllDrives: all non-network drives.
    pub(super) fn add_all_drives(&mut self) {
        // Exclude mapped network drives before touching their filesystem:
        // is_dir on a disconnected share can block the search dialog.
        let drives: Vec<String> = native::drives()
            .into_iter()
            .filter(|d| !native::is_network_drive(d) && d.is_dir())
            .map(|d| d.to_string_lossy().into_owned())
            .collect();
        for drive in &drives {
            add_unique(self, drive);
        }
        if let Some(first) = drives.first() {
            self.root = first.clone();
            self.selected_location = self
                .locations
                .iter()
                .position(|l| l.eq_ignore_ascii_case(first));
        }
    }

    /// Check order and texts of Commit (locations -> missing locations -> files/folders -> size -> date). On success the search criteria.
    /// `connect`: C# connectNetworkShare (an error number for UNC, the connect window result on credential failure). Cancelling the connect window (1223) is Err("") = do nothing.
    pub(super) fn criteria(
        &mut self,
        language: &compat::Language,
        connect: &dyn Fn(&str) -> u32,
    ) -> Result<SearchCriteria, String> {
        if self.locations.is_empty() {
            let _ = self.add_location(&self.root.clone());
        }
        if self.locations.is_empty() {
            return Err(search_text(
                language,
                "Message.NoRoots",
                "Add at least one search location.",
                "검색할 위치를 하나 이상 추가하세요.",
            ));
        }
        let mut missing: Vec<String> = Vec::new();
        for path in &self.locations {
            if Path::new(path).is_dir() {
                continue;
            }
            if path.starts_with("\\\\") {
                let code = connect(path);
                if code == 1223 {
                    return Err(String::new());
                }
                if code == 0 && Path::new(path).is_dir() {
                    continue;
                }
                missing.push(if code == 0 {
                    path.clone()
                } else {
                    format!("{path} (Windows {code}: {})", native::win32_message(code))
                });
                continue;
            }
            missing.push(path.clone());
        }
        if !missing.is_empty() {
            let head = search_text(
                language,
                "Message.StaleRoots",
                "These search locations cannot be found. Remove them or choose them again.",
                "다음 검색 위치를 찾을 수 없습니다. 목록에서 제거하거나 다시 선택하세요.",
            );
            return Err(format!("{head}\n{}", missing.join("\r\n")));
        }
        if !self.files && !self.folders {
            return Err(search_text(
                language,
                "Message.NoFileOrFolder",
                "Select files, folders or both.",
                "파일 또는 폴더를 하나 이상 선택하세요.",
            ));
        }
        let sizes = (
            size(&self.minimum, self.minimum_unit),
            size(&self.maximum, self.maximum_unit),
        );
        let (Ok(minimum), Ok(maximum)) = sizes else {
            return Err(search_text(
                language,
                "Message.InvalidSize",
                "Enter sizes of 0 or more; the minimum must not exceed the maximum.",
                "크기는 0 이상의 숫자로 입력하고 최소 크기는 최대 크기보다 작아야 합니다.",
            ));
        };
        if minimum.zip(maximum).is_some_and(|(a, b)| a > b) {
            return Err(search_text(
                language,
                "Message.InvalidSize",
                "Enter sizes of 0 or more; the minimum must not exceed the maximum.",
                "크기는 0 이상의 숫자로 입력하고 최소 크기는 최대 크기보다 작아야 합니다.",
            ));
        }
        let dates = (
            date_time(&self.date_from, &self.time_from, false),
            date_time(&self.date_to, &self.time_to, true),
        );
        let date_error = || {
            search_text(
                language,
                "Message.InvalidDateTime",
                "Pick dates and enter times as HH:mm or HH:mm:ss. The start cannot be later than the end.",
                "날짜를 선택하고 시각은 HH:mm 또는 HH:mm:ss 형식으로 입력하세요. 시작은 끝보다 늦을 수 없습니다.",
            )
        };
        let (Ok(date_from), Ok(date_to)) = dates else {
            return Err(date_error());
        };
        if date_from.zip(date_to).is_some_and(|(a, b)| a > b) {
            return Err(date_error());
        }
        let name_patterns = if self.patterns.trim().is_empty() {
            "*".to_owned()
        } else {
            self.patterns.trim().to_owned()
        };
        let mut history = vec![name_patterns.clone()];
        for item in &self.history {
            if !history.iter().any(|h| h.eq_ignore_ascii_case(item))
                && history.len() < MAXIMUM_PATTERN_HISTORY
            {
                history.push(item.clone());
            }
        }
        self.history = history;
        Ok(SearchCriteria {
            roots: self.locations.iter().map(PathBuf::from).collect(),
            name_patterns,
            extension_patterns: self.extensions.trim().into(),
            content: self.content.clone(),
            recursive: self.recursive,
            include_hidden: self.hidden,
            include_files: self.files,
            include_folders: self.folders,
            match_case: self.match_case,
            minimum_bytes: minimum,
            maximum_bytes: maximum,
            date_from,
            date_to,
            time_kind: [
                SearchTimeKind::Any,
                SearchTimeKind::Modified,
                SearchTimeKind::Created,
                SearchTimeKind::Accessed,
            ][self.time_kind.min(3)],
            category: [
                SearchCategory::All,
                SearchCategory::Documents,
                SearchCategory::Pictures,
                SearchCategory::Audio,
                SearchCategory::Video,
                SearchCategory::Archives,
                SearchCategory::Applications,
                SearchCategory::Folders,
                SearchCategory::Other,
            ][self.category.min(8)],
        })
    }
}

/// Draws the window.
/// Narrow search form: the existing criteria, validation and search
/// commands are reused. Each group has its own bounded controls.
fn responsive_search_ui(
    ui: &mut egui::Ui,
    form: &mut SearchForm,
    language: &compat::Language,
    enter: bool,
) -> Option<SearchAction> {
    let t = |key, en, ko| search_text(language, key, en, ko);
    let labels = [
        language.text("RES.SEARCH", "Search"),
        language.text("RES.CANCEL", "Cancel"),
    ];
    let (mut action, choice) = super::original_dialogs::responsive_scroll_form(
        ui,
        "search-body",
        egui::vec2(800.0, 690.0),
        &labels,
        |ui| {
            let mut action = None;
            let field = |ui: &mut egui::Ui, label: String, value: &mut String| {
                ui.add(egui::Label::new(label).wrap());
                ui.add_sized(
                    [ui.available_width(), 23.0],
                    super::form_widgets::text_edit(value),
                )
            };
            let location_and_name =
                |ui: &mut egui::Ui, form: &mut SearchForm, action: &mut Option<SearchAction>| {
                    field(
                        ui,
                        t("Caption.lRoot", "Search in", "검색 위치"),
                        &mut form.root,
                    )
                    .on_hover_text(&form.root);
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add(
                                super::dialog_focus::Button::new(t(
                                    "Caption.btnBrowse",
                                    "Browse…",
                                    "찾아보기…",
                                ))
                                .wrap(),
                            )
                            .clicked()
                        {
                            *action = Some(SearchAction::Browse);
                        }
                        if ui
                            .add(
                                super::dialog_focus::Button::new(t(
                                    "Caption.btnAdd",
                                    "Add",
                                    "추가",
                                ))
                                .wrap(),
                            )
                            .clicked()
                        {
                            *action = Some(SearchAction::Add);
                        }
                    });
                    let presets = [
                        language.text("NDRSearch.AllLocalDrives", "All local drives"),
                        language.text("NDRSearch.DriveC", "C:"),
                        language.text("NDRSearch.DriveD", "D:"),
                        language.text("NDRSearch.DriveE", "E:"),
                        language.text("NDRSearch.DriveF", "F:"),
                        language.text("NDRSearch.Documents", "Documents"),
                        language.text("NDRSearch.Custom2", "Custom 2"),
                    ];
                    egui::ComboBox::from_id_salt("search-presets")
                        .width((ui.available_width() - 8.0).max(80.0))
                        .selected_text("")
                        .show_opaque(ui, |ui| {
                            for (i, label) in presets.iter().enumerate() {
                                if ui.combo_label(false, label).clicked() {
                                    *action = Some(SearchAction::Preset(i));
                                }
                            }
                        });
                    egui::ScrollArea::vertical()
                        .id_salt("compact-search-locations")
                        .max_height(90.0)
                        .min_scrolled_height(0.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for (i, location) in form.locations.iter().enumerate() {
                                if ui
                                    .add(
                                        egui::Button::selectable(
                                            form.selected_location == Some(i),
                                            location,
                                        )
                                        .wrap(),
                                    )
                                    .on_hover_text(location)
                                    .clicked()
                                {
                                    form.selected_location = Some(i);
                                }
                            }
                        });
                    ui.horizontal_wrapped(|ui| {
                        for (label, value) in [
                            (t("Caption.btnMoveUp", "Up", "위로"), SearchAction::Up),
                            (
                                t("Caption.btnMoveDown", "Down", "아래로"),
                                SearchAction::Down,
                            ),
                            (
                                t("Caption.btnRemove", "Remove", "제거"),
                                SearchAction::Remove,
                            ),
                            (
                                t("Caption.btnSaveLocations", "Save locations", "위치 저장"),
                                SearchAction::SaveLocations,
                            ),
                        ] {
                            if ui
                                .add(super::dialog_focus::Button::new(label).wrap())
                                .clicked()
                            {
                                *action = Some(value);
                            }
                        }
                    });
                    ui.separator();
                    ui.add(egui::Label::new(t("Caption.lName", "File name", "파일 이름")).wrap());
                    ui.horizontal(|ui| {
                        let w = if form.history.is_empty() {
                            ui.available_width()
                        } else {
                            (ui.available_width() - 34.0).max(40.0)
                        };
                        let response = ui.add_sized(
                            [w, 23.0],
                            super::form_widgets::text_edit(&mut form.patterns),
                        );
                        super::dialog_focus::prefer_input(&response);
                        if !form.history.is_empty() {
                            ui.menu_button("▼", |ui| {
                                for item in form.history.clone() {
                                    if ui.dialog_button(&item).clicked() {
                                        form.patterns = item;
                                        ui.close();
                                    }
                                }
                            });
                        }
                    });
                    ui.add(egui::Label::new(t("Caption.lCategory", "Category", "범주")).wrap());
                    let categories = [
                        ("Caption.CategoryAll", "All files", "모든 파일"),
                        ("Caption.CategoryDocuments", "Documents", "문서"),
                        (
                            "Caption.CategoryPictures",
                            "Pictures and images",
                            "사진 및 이미지",
                        ),
                        ("Caption.CategoryAudio", "Audio", "오디오"),
                        ("Caption.CategoryVideo", "Video", "동영상"),
                        ("Caption.CategoryArchives", "Archives", "압축 파일"),
                        ("Caption.CategoryApplications", "Programs", "프로그램 파일"),
                        ("Caption.CategoryFolders", "Folders only", "폴더만"),
                        ("Caption.CategoryOther", "Other files", "기타 파일"),
                    ]
                    .map(|(key, en, ko)| t(key, en, ko));
                    egui::ComboBox::from_id_salt("search-category")
                        .width((ui.available_width() - 8.0).max(80.0))
                        .selected_text(&categories[form.category.min(8)])
                        .show_opaque(ui, |ui| {
                            for (i, label) in categories.iter().enumerate() {
                                ui.combo_value(&mut form.category, i, label);
                            }
                        });
                    field(
                        ui,
                        t("Caption.lExtension", "Extensions", "확장자"),
                        &mut form.extensions,
                    )
                    .on_hover_text(t(
                        "Hint.extension",
                        "e.g. TXT; DOC; *.PDF (empty: every extension)",
                        "예: TXT; DOC; *.PDF (비우면 모든 확장자)",
                    ));
                    field(
                        ui,
                        t("Caption.lContent", "Containing text", "파일 내용 포함"),
                        &mut form.content,
                    );
                };
            let filters = |ui: &mut egui::Ui, form: &mut SearchForm| {
                ui.strong(t("Caption.lSize", "Size range", "크기 범위"));
                let bytes = language.text("NDR.UI_SIZE_BYTES", "bytes");
                let units = [bytes.as_str(), "KiB", "MiB", "GiB"];
                for (id, label, value, unit) in [
                    (
                        "search-min-unit",
                        t("Caption.btnMinimum", "minimum", "최소"),
                        &mut form.minimum,
                        &mut form.minimum_unit,
                    ),
                    (
                        "search-max-unit",
                        t("Caption.btnMaximum", "maximum", "최대"),
                        &mut form.maximum,
                        &mut form.maximum_unit,
                    ),
                ] {
                    ui.add(egui::Label::new(label).wrap());
                    ui.horizontal(|ui| {
                        let w = (ui.available_width() - 94.0).max(40.0);
                        ui.add_sized([w, 23.0], super::form_widgets::text_edit(value));
                        egui::ComboBox::from_id_salt(id)
                            .width(75.0)
                            .selected_text(units[(*unit).min(3)])
                            .show_opaque(ui, |ui| {
                                for (i, u) in units.iter().enumerate() {
                                    ui.combo_value(unit, i, *u);
                                }
                            });
                    });
                }
                ui.separator();
                ui.strong(t("Caption.lDateRange", "Date/time range", "날짜/시간 범위"));
                for (label, date, time) in [
                    (
                        t("Caption.btnFrom", "from", "부터"),
                        &mut form.date_from,
                        &mut form.time_from,
                    ),
                    (
                        t("Caption.btnTo", "to", "까지"),
                        &mut form.date_to,
                        &mut form.time_to,
                    ),
                ] {
                    ui.add(egui::Label::new(label).wrap());
                    ui.horizontal(|ui| {
                        let w = ui.available_width() - ui.spacing().item_spacing.x;
                        ui.add_sized(
                            [w * 0.60, 23.0],
                            super::form_widgets::text_edit(date).hint_text("yyyy-MM-dd"),
                        );
                        ui.add_sized(
                            [w * 0.40, 23.0],
                            super::form_widgets::text_edit(time).hint_text("HH:mm"),
                        );
                    });
                }
                ui.add(egui::Label::new(t("Caption.lDateKind", "Date kind", "날짜 기준")).wrap());
                let kinds = [
                    ("Caption.TimeAll", "Any date", "모든 날짜"),
                    ("Caption.TimeModified", "Date modified", "수정한 날짜"),
                    ("Caption.TimeCreated", "Date created", "만든 날짜"),
                    (
                        "Caption.TimeAccessed",
                        "Date accessed",
                        "마지막 액세스 날짜",
                    ),
                ]
                .map(|(key, en, ko)| t(key, en, ko));
                egui::ComboBox::from_id_salt("search-time-kind")
                    .width((ui.available_width() - 8.0).max(80.0))
                    .selected_text(&kinds[form.time_kind.min(3)])
                    .show_opaque(ui, |ui| {
                        for (i, label) in kinds.iter().enumerate() {
                            ui.combo_value(&mut form.time_kind, i, label);
                        }
                    });
                ui.separator();
                ui.strong(t("Caption.lOptions", "Options", "검색 옵션"));
                for (value, label) in [
                    (
                        &mut form.recursive,
                        t(
                            "Caption.chkRecursive",
                            "Include subfolders",
                            "하위 폴더 포함",
                        ),
                    ),
                    (
                        &mut form.hidden,
                        t(
                            "Caption.chkHidden",
                            "Include hidden and system items",
                            "숨김·시스템 항목 포함",
                        ),
                    ),
                    (&mut form.files, t("Caption.chkFiles", "Files", "파일")),
                    (
                        &mut form.folders,
                        t("Caption.chkFolders", "Folders", "폴더"),
                    ),
                    (
                        &mut form.match_case,
                        t("Caption.chkMatchCase", "Match case", "대소문자 구분"),
                    ),
                ] {
                    let mut job = egui::text::LayoutJob::simple(
                        label,
                        egui::TextStyle::Body.resolve(ui.style()),
                        ui.visuals().text_color(),
                        (ui.available_width() - 24.0).max(1.0),
                    );
                    job.wrap.break_anywhere = true;
                    ui.add(egui::Checkbox::new(value, job));
                }
            };
            if ui.available_width() >= 620.0 {
                ui.columns(2, |columns| {
                    location_and_name(&mut columns[0], form, &mut action);
                    filters(&mut columns[1], form);
                });
            } else {
                location_and_name(ui, form, &mut action);
                ui.separator();
                filters(ui, form);
            }
            action
        },
    );
    if let Some(choice) = choice {
        action = Some(if choice == 0 {
            SearchAction::Search
        } else {
            SearchAction::Cancel
        });
    }
    if enter && action.is_none() {
        action = Some(SearchAction::Search);
    }
    action
}

pub(super) fn search_ui(
    ui: &mut egui::Ui,
    form: &mut SearchForm,
    language: &compat::Language,
    _ko: bool,
    enter: bool,
) -> Option<SearchAction> {
    responsive_search_ui(ui, form, language, enter)
}

impl App {
    fn search_title(&self) -> String {
        search_text(
            &self.language_pack,
            "Form.Caption",
            "Search Files and Folders",
            "파일 및 폴더 검색",
        )
    }

    fn search_form(&mut self) -> Option<&mut SearchForm> {
        match self.original_dialogs.last_mut().map(|d| &mut d.kind) {
            Some(DialogKind::Search(form)) => Some(form),
            _ => None,
        }
    }

    /// C# SearchAsync: not inside archives. Passes the saved locations, name history and work folder 2.
    pub(super) fn search_command(&mut self) {
        let i = self.active;
        if self.panes[i].remote.is_some() || self.panes[i].vault.is_some() {
            return self.virtual_name_search_command(i);
        }
        if self.panes[i].archive.is_some() {
            let text = search_text(
                &self.language_pack,
                "Message.SearchUnavailableInArchive",
                "Name search is not available inside an archive.",
                "압축 파일 안에서는 이름 검색을 사용할 수 없습니다.",
            );
            return self.notice_operation(&text);
        }
        // Ordinary recursive paths must never become FTP/Vault item rows.
        // Keep those sessions untouched; filesystem searches use a local tab.
        let Some(origin) = SearchOrigin::capture(self, i) else {
            let pane = &self.panes[i];
            let text = if pane.remote.is_some() || pane.vault.is_some() || pane.active_network_tab()
            {
                self.language_pack.text(
                    "NDR.NET_SELECT_A_LOCAL_DRIVE_FIRST",
                    "Select a local drive first.",
                )
            } else {
                self.language_pack.text(
                    "NDR.OP_JOB_FINISH_FIRST",
                    "Finish the current operation first.",
                )
            };
            return self.notice_operation(&text);
        };
        let path = self.command_directory(i).to_string_lossy().into_owned();
        let custom2 = self
            .settings
            .strings("WorkingFolders")
            .get(1)
            .cloned()
            .filter(|p| !p.trim().is_empty());
        let form = SearchForm::new(
            &path,
            &self.toolbar_query.clone(),
            &self.settings.strings("SavedSearchLocations"),
            &self.settings.strings("SavedSearchPatterns"),
            custom2,
        );
        let title = self.search_title();
        self.push_original_dialog(
            title,
            DialogKind::Search(Box::new(form)),
            move |app, result, _| {
                let DialogResult::Search(Some(criteria)) = result else {
                    return;
                };
                let Some(current) =
                    SearchOrigin::capture(app, i).filter(|current| origin.same_location(current))
                else {
                    return;
                };
                if criteria.roots.is_empty() {
                    return;
                }
                let origin = current;
                app.status = search_text(
                    &app.language_pack,
                    "Status.Searching",
                    "Searching files and folders…",
                    "파일 및 폴더 검색 중…",
                );
                let tx = app.async_tx.clone();
                let root = criteria.roots[0].clone();
                let modal = ModalProgress {
                    stop: app.language_pack.text("RES.CANCEL", "Cancel"),
                    stopping: None,
                    stopping_text: search_text(
                        &app.language_pack,
                        "Progress.Canceling",
                        "Canceling the search…",
                        "검색을 취소하고 있습니다…",
                    ),
                    kind: ModalKind::Search,
                };
                let title = app.search_progress_title(&criteria.roots);
                let plan = super::panes::LocalListingPlan::capture_search(app, i);
                app.start_modal_task(title, modal, move |events, cancel| {
                    let mut last_progress: Option<Instant> = None;
                    let outcome = ndr::tools::search_advanced_with_progress(
                        &criteria,
                        &cancel,
                        &mut |scanned, matches, path| {
                            // Tiny folders can generate progress faster than
                            // the UI can drain it. Bound notification rate
                            // without suppressing the final exact counts.
                            let now = Instant::now();
                            if path.as_os_str().is_empty()
                                || last_progress.is_none_or(|last| {
                                    now.duration_since(last) >= Duration::from_millis(50)
                                })
                            {
                                last_progress = Some(now);
                                let _ = events.send(Event::Progress {
                                    path: path.to_path_buf(),
                                    bytes: matches as u64,
                                    files: scanned as u64,
                                });
                            }
                        },
                    )
                    .and_then(|entries| SearchResults::prepare(entries, plan, &cancel));
                    let folder_auto_volume = outcome.is_ok()
                        && !cancel.load(Ordering::Relaxed)
                        && criteria
                            .roots
                            .iter()
                            .all(|path| native::folder_size_local_volume(path));
                    let _ = tx.send(AsyncResult::SearchInPane {
                        origin,
                        root,
                        outcome,
                        cancelled: cancel.load(Ordering::Relaxed),
                        folder_auto_volume,
                    });
                    Ok(())
                });
            },
        );
    }

    /// SearchProgressWindow title: "searching · N locations" for several locations, "searching · folder name" for one (an empty name for a drive root).
    pub(super) fn search_progress_title(&self, roots: &[PathBuf]) -> String {
        let mut distinct: Vec<String> = vec![];
        for root in roots {
            let text = root.to_string_lossy().into_owned();
            if !distinct
                .iter()
                .any(|known| known.eq_ignore_ascii_case(&text))
            {
                distinct.push(text);
            }
        }
        let searching = search_text(
            &self.language_pack,
            "Progress.Searching",
            "Searching",
            "검색 중",
        );
        if distinct.len() > 1 {
            let count = ndr::parity::format_size(distinct.len() as u64, "B", true)
                .trim_end_matches(" B")
                .to_owned();
            return format!(
                "{searching} · {count} {}",
                search_text(
                    &self.language_pack,
                    "Progress.LocationCount",
                    "locations",
                    "개 위치"
                )
            );
        }
        let root = distinct.first().map(String::as_str).unwrap_or("");
        let trimmed = if root.len() > 3 {
            root.trim_end_matches(['\\', '/'])
        } else {
            root
        };
        let name = Path::new(trimmed)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("{searching} · {name}")
    }

    /// Handles the window's buttons.
    pub(super) fn search_action(&mut self, action: SearchAction, ctx: &egui::Context) {
        let ko = self.language == "ko";
        let title = self.search_title();
        let warn = |app: &mut App, text: &str| {
            app.system_box(&title, text, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {})
        };
        let missing_folder = search_text(
            &self.language_pack,
            "Message.MissingFolder",
            "The folder to add does not exist.",
            "추가할 폴더가 존재하지 않습니다.",
        );
        match action {
            SearchAction::Cancel => self.answer_dialog(DialogResult::Search(None), ctx),
            SearchAction::Search => {
                let connect_share = self.system.connect_share;
                let path_error = self.system.network_path_error;
                let connect = move |path: &str| network_share_code(path, path_error, connect_share);
                let Some(DialogKind::Search(form)) = self
                    .original_dialogs
                    .last_mut()
                    .map(|dialog| &mut dialog.kind)
                else {
                    return;
                };
                match form.criteria(&self.language_pack, &connect) {
                    Ok(criteria) => {
                        let history = form.history.clone();
                        self.settings.set_strings("SavedSearchPatterns", history);
                        self.save();
                        self.answer_dialog(DialogResult::Search(Some(criteria)), ctx);
                    }
                    Err(message) if message.is_empty() => {}
                    Err(message) => warn(self, &message),
                }
            }
            SearchAction::Browse => {
                let picker_title = search_text(
                    &self.language_pack,
                    "Dialog.TitleLocation",
                    "Choose a search location",
                    "검색 위치 선택",
                );
                let folder_picker = self.folder_picker;
                let Some(form) = self.search_form() else {
                    return;
                };
                let initial = Path::new(&form.root)
                    .is_dir()
                    .then(|| PathBuf::from(&form.root));
                if let Some(folder) = folder_picker(&picker_title, initial.as_deref()) {
                    if form.add_location(&folder.to_string_lossy()).is_err() {
                        warn(self, &missing_folder);
                    }
                }
            }
            SearchAction::Add => {
                let Some(form) = self.search_form() else {
                    return;
                };
                let root = form.root.clone();
                if form.add_location(&root).is_err() {
                    warn(self, &missing_folder);
                }
            }
            SearchAction::Preset(index) => {
                let documents = PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default())
                    .join("Documents");
                let unavailable = self.language_pack.text(
                    "NDRSearch.Custom2Unavailable",
                    if ko {
                        "작업 폴더 2가 설정되어 있지 않습니다. 설정에서 작업 폴더 2를 지정하세요."
                    } else {
                        "Work folder 2 is not set. Set it in the options."
                    },
                );
                let Some(form) = self.search_form() else {
                    return;
                };
                let outcome = match index {
                    0 => {
                        form.add_all_drives();
                        Ok(())
                    }
                    1..=4 => form.add_location(&format!("{}:\\", ["C", "D", "E", "F"][index - 1])),
                    5 => form.add_location(&documents.to_string_lossy()),
                    _ => match form.custom2.clone() {
                        Some(path) => form.add_location(&path),
                        None => {
                            return self.system_box(
                                &title,
                                &unavailable,
                                MB_OK | MB_ICONASTERISK,
                                |_, _, _| {},
                            );
                        }
                    },
                };
                if outcome.is_err() {
                    warn(self, &missing_folder);
                }
            }
            SearchAction::Up | SearchAction::Down => {
                let offset: isize = if matches!(action, SearchAction::Up) {
                    -1
                } else {
                    1
                };
                let Some(form) = self.search_form() else {
                    return;
                };
                if let Some(index) = form.selected_location.filter(|i| *i < form.locations.len()) {
                    let next = index as isize + offset;
                    if next >= 0 && (next as usize) < form.locations.len() {
                        form.locations.swap(index, next as usize);
                        form.selected_location = Some(next as usize);
                    }
                }
            }
            SearchAction::Remove => {
                let Some(form) = self.search_form() else {
                    return;
                };
                if let Some(index) = form.selected_location.filter(|i| *i < form.locations.len()) {
                    form.locations.remove(index);
                    form.selected_location =
                        (!form.locations.is_empty()).then(|| index.min(form.locations.len() - 1));
                }
            }
            SearchAction::SaveLocations => {
                let Some(form) = self.search_form() else {
                    return;
                };
                let locations = form.locations.clone();
                self.settings.set_strings("SavedSearchLocations", locations);
                self.save();
                let text = search_text(
                    &self.language_pack,
                    "Message.LocationsSaved",
                    "The search locations were saved.",
                    "검색 위치 목록을 저장했습니다.",
                );
                self.system_box(&title, &text, MB_OK | MB_ICONASTERISK, |_, _, _| {});
            }
        }
    }

    /// Puts the results in the active pane list (clearing the filter; for a different location, switch to that folder first, then insert the results).
    pub(super) fn search_done(
        &mut self,
        origin: SearchOrigin,
        root: PathBuf,
        outcome: Result<SearchResults, String>,
        cancelled: bool,
        folder_auto_volume: bool,
    ) {
        // Cancellation can arrive between the engine's final check and
        // publication of its completed result. Keep the committed pane.
        if cancelled || !origin.matches(self) {
            self.status = search_text(
                &self.language_pack,
                "Status.Cancelled",
                "Search canceled.",
                "검색을 취소했습니다.",
            );
            return;
        }
        let SearchResults {
            entries: results,
            prepared,
        } = match outcome {
            Err(error) => {
                // SearchProgressWindow.Run: MessageBox(error, "search", OK, Warning).
                let title = self.language_pack.text("RES.SEARCH", "Search");
                return self.system_box(&title, &error, MB_OK | MB_ICONEXCLAMATION, |_, _, _| {});
            }
            Ok(results) => results,
        };
        let pane = origin.pane;
        if prepared.as_ref().is_some_and(|ready| {
            ready.plan != super::panes::LocalListingPlan::capture_search(self, pane)
                || ready.day != chrono::Local::now().date_naive()
        }) {
            // A different sort plan cannot safely reuse the old prepared
            // ordering (including stable ties). Keep the existing pane.
            self.status = search_text(
                &self.language_pack,
                "Status.Cancelled",
                "Search canceled.",
                "검색을 취소했습니다.",
            );
            return;
        }
        if self.panes[pane].path != root {
            self.record_local_history(pane, &root, super::panes::LocalHistory::Remember);
        }
        self.cancel_list_find_for(pane);
        self.cancel_large_sort(pane);
        self.close_crumb_menu(pane);
        self.clear_automatic_folder_sizes(pane);
        let ctx = self.egui_ctx.clone();
        self.arm_folder_watch(pane, None, &ctx);
        self.pending_focus[pane] = None;
        self.typed_search[pane] = TypedSearch::default();
        let p = &mut self.panes[pane];
        p.listing_cancel.store(true, Ordering::Relaxed);
        p.cancel_manual_folder_jobs();
        p.path = root.clone();
        p.address = root.to_string_lossy().into_owned();
        p.tabs[p.tab] = root;
        p.listed = Some(location_key(p));
        p.search_results = true;
        p.link_recheck = None;
        p.change_due = None;
        p.filter.clear();
        p.generation = p.generation.wrapping_add(1);
        p.loading = false;
        let retired = std::mem::replace(&mut p.entries, results.into());
        p.local_snapshot = None;
        p.entry_share_revision = None;
        p.summary = None;
        p.descriptions.clear();
        p.drive_infos.clear();
        p.folder_sizes.clear();
        p.folder_bytes.clear();
        p.folder_hint_bytes.clear();
        p.folder_auto_paths.clear();
        p.folder_auto_volume = Some(folder_auto_volume);
        p.selected.clear();
        p.cursor = 0;
        p.anchor = 0;
        p.shift_anchor = None;
        p.range_drag = None;
        p.first_column = 0;
        p.detail_x = 0.0;
        p.adjust = Some((0, false));
        p.reveal = true;
        p.error = None;
        let count = p.entries.len();
        if let Some(ready) = prepared {
            p.thumb_content_revision = p.thumb_content_revision.wrapping_add(1);
            p.view = ready.view;
            p.summary = Some(ready.summary);
            p.prepared_field_max = ready
                .field
                .map(|(plan, fm)| (p.thumb_content_revision, plan, fm));
        } else {
            self.sort_pane(pane);
            self.panes[pane].cursor = 0;
            self.panes[pane].anchor = 0;
        }
        self.retire_ordinary_listing(retired.0);
        if self.settings.flag("ShowFolderDiskInfoBar", true) {
            self.update_disk_capacity(pane);
        }
        let template = self.language_pack.text(
            "formNDRSearch.Status.ResultCount",
            "검색 결과 {0:N0}개 · F5로 원래 목록 새로고침",
        );
        let count = ndr::parity::format_size(count as u64, "B", true)
            .trim_end_matches(" B")
            .to_owned();
        self.status = template.replace("{0:N0}", &count);
    }
}
