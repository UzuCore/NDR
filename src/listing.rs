//! C# file list rules: column texts of FileSystemService.ListLocal (type, attributes, date), sorting of MainWindow.SortPaneItems,
//! group keys of FileGroupingService, group categories of FileTypeCatalog, text colors of ExtensionColorConverter.
use crate::fsops::Entry;
use crate::parity::{list_extension, list_stem};
use serde_json::Value;
use std::{
    borrow::{Borrow, Cow},
    cmp::Ordering,
    collections::HashMap,
    ffi::OsStr,
    os::windows::ffi::OsStrExt,
    time::SystemTime,
};

pub const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
pub const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
pub const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
pub const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
const FILE_ATTRIBUTE_PINNED: u32 = 0x0008_0000;
const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;

pub(crate) fn wide(value: &str) -> Vec<u16> {
    OsStr::new(value).encode_wide().chain(Some(0)).collect()
}

/// C# AttributeText: a letter per R/H/S/A slot, '-' when absent.
pub fn attribute_text(attributes: u32) -> String {
    [
        (FILE_ATTRIBUTE_READONLY, 'R'),
        (FILE_ATTRIBUTE_HIDDEN, 'H'),
        (FILE_ATTRIBUTE_SYSTEM, 'S'),
        (FILE_ATTRIBUTE_ARCHIVE, 'A'),
    ]
    .iter()
    .map(|(bit, letter)| if attributes & bit != 0 { *letter } else { '-' })
    .collect()
}

/// Original GetAttrString: in "____", position 0 A (archive), 1 H (hidden), 2 R (read-only), 3 S (system).
pub fn attr_string(attributes: u32) -> String {
    let mut text = ['_'; 4];
    for (bit, slot, letter) in [
        (FILE_ATTRIBUTE_ARCHIVE, 0, 'A'),
        (FILE_ATTRIBUTE_HIDDEN, 1, 'H'),
        (FILE_ATTRIBUTE_READONLY, 2, 'R'),
        (FILE_ATTRIBUTE_SYSTEM, 3, 'S'),
    ] {
        if attributes & bit != 0 {
            text[slot] = letter;
        }
    }
    text.iter().collect()
}

/// Kind of C# ListLocal: folders are "folder", "file" without an extension, otherwise "{EXT} file" (upper case). English uses the same form.
pub fn type_name(name: &str, is_dir: bool, korean: bool) -> String {
    if is_dir {
        return if korean { "폴더" } else { "Folder" }.into();
    }
    let extension = list_extension(name);
    if extension.is_empty() {
        return if korean { "파일" } else { "File" }.into();
    }
    let upper = extension.trim_start_matches('.').to_uppercase();
    if korean {
        format!("{upper} 파일")
    } else {
        format!("{upper} File")
    }
}

/// SYSTEMTIME (local time).
fn local_systemtime(time: SystemTime) -> windows_sys::Win32::Foundation::SYSTEMTIME {
    systemtime_of(&chrono::DateTime::<chrono::Local>::from(time))
}

fn systemtime_of(
    local: &chrono::DateTime<chrono::Local>,
) -> windows_sys::Win32::Foundation::SYSTEMTIME {
    use chrono::{Datelike, Timelike};
    windows_sys::Win32::Foundation::SYSTEMTIME {
        wYear: local.year().clamp(1601, 30827) as u16,
        wMonth: local.month() as u16,
        wDayOfWeek: local.weekday().num_days_from_sunday() as u16,
        wDay: local.day() as u16,
        wHour: local.hour() as u16,
        wMinute: local.minute() as u16,
        wSecond: local.second() as u16,
        wMilliseconds: (local.nanosecond() / 1_000_000).min(999) as u16,
    }
}

/// User locale value (GetLocaleInfoW).
fn locale_info(kind: u32) -> Option<String> {
    let mut buffer = vec![0u16; 16];
    // SAFETY: the buffer length is passed with the buffer.
    let written = unsafe {
        windows_sys::Win32::Globalization::GetLocaleInfoW(
            0x400,
            kind,
            buffer.as_mut_ptr(),
            buffer.len() as i32,
        )
    };
    (written > 1).then(|| String::from_utf16_lossy(&buffer[..written as usize - 1]))
}

/// Date separator ('/' slot, LOCALE_SDATE) and time separator (':' slot, LOCALE_STIME) of the current .NET culture.
pub fn date_separators() -> (String, String) {
    (
        locale_info(0x1D).unwrap_or_else(|| "/".into()),
        locale_info(0x1E).unwrap_or_else(|| ":".into()),
    )
}

/// Turns a .NET custom format into a Win32 picture string: '/' and ':' are culture separators, "..." and '\x' are literal (wrapped in single quotes).
fn dotnet_to_picture(format: &str) -> String {
    let (date_separator, time_separator) = date_separators();
    let quote = |text: &str| format!("'{}'", text.replace('\'', "''"));
    let mut out = String::new();
    let mut chars = format.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '/' => out.push_str(&quote(&date_separator)),
            ':' => out.push_str(&quote(&time_separator)),
            '\\' => {
                if let Some(next) = chars.next() {
                    out.push_str(&quote(&next.to_string()));
                }
            }
            '"' | '\'' => {
                let mut literal = String::new();
                for next in chars.by_ref() {
                    if next == c {
                        break;
                    }
                    literal.push(next);
                }
                out.push_str(&quote(&literal));
            }
            other => out.push(other),
        }
    }
    out
}

/// GetDateFormatW / GetTimeFormatW (LOCALE_USER_DEFAULT, picture string). Uses the same letters as .NET custom formats (yyyy, MM, dd, HH, mm, ss, tt...).
/// Fixed (speed): previously each item read the locale separators twice (GetLocaleInfoW) and rebuilt the picture string, so building cell texts for a 20,000-file list
/// took nearly 70 ms. The picture string is reused for a few seconds (locale changes are picked up soon), and texts for the same day and time are reused too.
fn win32_format(time: SystemTime, format: &str, date: bool) -> Option<String> {
    win32_format_st(&local_systemtime(time), format, date)
}

fn win32_format_st(
    st: &windows_sys::Win32::Foundation::SYSTEMTIME,
    format: &str,
    date: bool,
) -> Option<String> {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::time::{Duration, Instant};
    thread_local! {
        static PICTURES: RefCell<(Option<Instant>, HashMap<String, Vec<u16>>)> = RefCell::new((None, HashMap::new()));
        // Group by format so the overwhelmingly common cache hit can look up
        // `&str` directly, without allocating a new owned format string for
        // every file's date and time on each listing rebuild.
        static TEXTS: RefCell<HashMap<String, HashMap<(bool, i64), String>>> = RefCell::new(HashMap::new());
    }
    if format.is_empty() {
        return Some(String::new());
    }
    // Date text depends only on the day, time text only on the second.
    let slot = if date {
        (st.wYear as i64) * 10_000 + (st.wMonth as i64) * 100 + st.wDay as i64
    } else {
        (st.wHour as i64) * 3600 + (st.wMinute as i64) * 60 + st.wSecond as i64
    };
    let fresh = PICTURES.with(|p| {
        let mut p = p.borrow_mut();
        let stale = p.0.is_none_or(|at| at.elapsed() > Duration::from_secs(5));
        if stale {
            p.0 = Some(Instant::now());
            p.1.clear();
        }
        stale
    });
    if fresh {
        TEXTS.with(|t| t.borrow_mut().clear());
    }
    let key = (date, slot);
    if let Some(text) = TEXTS.with(|t| {
        t.borrow()
            .get(format)
            .and_then(|slots| slots.get(&key))
            .cloned()
    }) {
        return Some(text);
    }
    let picture = PICTURES.with(|p| {
        p.borrow_mut()
            .1
            .entry(format.to_owned())
            .or_insert_with(|| wide(&dotnet_to_picture(format)))
            .clone()
    });
    let text = win32_format_with(st, &picture, date)?;
    TEXTS.with(|t| {
        let mut t = t.borrow_mut();
        if t.values().map(HashMap::len).sum::<usize>() > 20_000 {
            t.clear();
        }
        t.entry(format.to_owned())
            .or_default()
            .insert(key, text.clone());
    });
    Some(text)
}

fn win32_format_with(
    st: &windows_sys::Win32::Foundation::SYSTEMTIME,
    picture: &[u16],
    date: bool,
) -> Option<String> {
    use windows_sys::Win32::Globalization::{GetDateFormatW, GetTimeFormatW};
    const LOCALE_USER_DEFAULT: u32 = 0x400;
    let mut buffer = [0u16; 256];
    // SAFETY: SYSTEMTIME and both strings live through the call; the buffer length is passed.
    let written = unsafe {
        if date {
            GetDateFormatW(
                LOCALE_USER_DEFAULT,
                0,
                st,
                picture.as_ptr(),
                buffer.as_mut_ptr(),
                buffer.len() as i32,
            )
        } else {
            GetTimeFormatW(
                LOCALE_USER_DEFAULT,
                0,
                st,
                picture.as_ptr(),
                buffer.as_mut_ptr(),
                buffer.len() as i32,
            )
        }
    };
    (written > 0).then(|| String::from_utf16_lossy(&buffer[..written as usize - 1]))
}

/// Original FUN_00422068 (name conflict window): GetDateFormatW(LOCALE_SYSTEM_DEFAULT 0x800, DATE_LONGDATE 2) and
/// GetTimeFormatW(0x800, LOCALE_NOUSEROVERRIDE 0x80000000), the system long date and time. "yyyy-MM-dd", "HH:mm:ss" when unreadable.
pub fn long_date_and_time(time: SystemTime) -> (String, String) {
    use windows_sys::Win32::Globalization::{GetDateFormatW, GetTimeFormatW};
    let st = local_systemtime(time);
    let mut date = vec![0u16; 128];
    let mut clock = vec![0u16; 64];
    // SAFETY: SYSTEMTIME lives through the calls; the buffer lengths are passed; null formats use the locale defaults.
    let (d, t) = unsafe {
        (
            GetDateFormatW(
                0x800,
                2,
                &st,
                std::ptr::null(),
                date.as_mut_ptr(),
                date.len() as i32,
            ),
            GetTimeFormatW(
                0x800,
                0x8000_0000,
                &st,
                std::ptr::null(),
                clock.as_mut_ptr(),
                clock.len() as i32,
            ),
        )
    };
    let local = chrono::DateTime::<chrono::Local>::from(time);
    (
        if d > 0 {
            String::from_utf16_lossy(&date[..d as usize - 1])
        } else {
            local.format("%Y-%m-%d").to_string()
        },
        if t > 0 {
            String::from_utf16_lossy(&clock[..t as usize - 1])
        } else {
            local.format("%H:%M:%S").to_string()
        },
    )
}

/// .NET DateTime.ToString("g", CurrentCulture): short date + short time (GetDateFormatW DATE_SHORTDATE, GetTimeFormatW TIME_NOSECONDS).
pub fn general_date_text(time: SystemTime) -> String {
    use windows_sys::Win32::Globalization::{GetDateFormatW, GetTimeFormatW};
    const LOCALE_USER_DEFAULT: u32 = 0x400;
    let st = local_systemtime(time);
    let mut date = vec![0u16; 128];
    let mut clock = vec![0u16; 128];
    // SAFETY: SYSTEMTIME lives through the calls; the buffer lengths are passed; null formats use the locale defaults.
    let (d, t) = unsafe {
        (
            GetDateFormatW(
                LOCALE_USER_DEFAULT,
                1,
                &st,
                std::ptr::null(),
                date.as_mut_ptr(),
                date.len() as i32,
            ),
            GetTimeFormatW(
                LOCALE_USER_DEFAULT,
                2,
                &st,
                std::ptr::null(),
                clock.as_mut_ptr(),
                clock.len() as i32,
            ),
        )
    };
    if d > 0 && t > 0 {
        format!(
            "{} {}",
            String::from_utf16_lossy(&date[..d as usize - 1]),
            String::from_utf16_lossy(&clock[..t as usize - 1])
        )
    } else {
        chrono::DateTime::<chrono::Local>::from(time)
            .format("%Y-%m-%d %H:%M")
            .to_string()
    }
}

/// FormatDate(value, DateFormat, TimeFormat, UseDateAge): empty text without a date. Date ages use the original form (`age_date_text`,
/// Korean/English defaults). Otherwise "date format time format", "yyyy-MM-dd HH:mm" when a format is invalid.
pub fn date_text(
    modified: Option<SystemTime>,
    date_format: &str,
    time_format: &str,
    use_age: bool,
    korean: bool,
    now: SystemTime,
) -> String {
    if use_age {
        let labels = if korean {
            ["오늘", "어제", "%d일 전"]
        } else {
            ["Today", "Yesterday", "%d days ago"]
        };
        return age_date_text(modified, date_format, time_format, labels, now);
    }
    let Some(time) = modified else {
        return String::new();
    };
    match (
        win32_format(time, date_format, true),
        win32_format(time, time_format, false),
    ) {
        (Some(date), Some(clock)) => format!("{date} {clock}"),
        _ => chrono::DateTime::<chrono::Local>::from(time)
            .format("%Y-%m-%d %H:%M")
            .to_string(),
    }
}

/// Date age of original TNXCustomFileListView::DateToStr (0x7df294): when the calendar day difference (FUN_007df08c, -1 for a future date) is 0,
/// labels[0] (TODAY); 1 gives labels[1] (YESTERDAY), 2-30 labels[2] (DATEAGE with %d = days), otherwise the date format.
/// The column text is "date time" like GetFieldMaxWidth (TimeToStr = time format).
pub fn age_date_text(
    modified: Option<SystemTime>,
    date_format: &str,
    time_format: &str,
    labels: [&str; 3],
    now: SystemTime,
) -> String {
    date_time_parts(modified, date_format, time_format, Some(labels), now)
        .map(|(date, clock)| format!("{date} {clock}"))
        .unwrap_or_default()
}

/// Between date text and time text in the list date cell. Original DrawListItem (field 4) draws DateToStr at the cell left and TimeToStr at the right
/// (DT_RIGHT) separately. U+00A0 is used so it is not confused with ordinary spaces of date ages ("5일 전", "5 days ago") or format text.
pub const LIST_DATE_TIME_GAP: char = '\u{a0}';

/// List date cell text: (date text)U+00A0(time text). With labels, date ages (UseDateAge, same rule as `age_date_text`).
pub fn list_date_text(
    modified: Option<SystemTime>,
    date_format: &str,
    time_format: &str,
    labels: Option<[&str; 3]>,
    now: SystemTime,
) -> String {
    date_time_parts(modified, date_format, time_format, labels, now)
        .map(|(date, clock)| format!("{date}{LIST_DATE_TIME_GAP}{clock}"))
        .unwrap_or_default()
}

/// A single listing rebuild has a fixed format, locale and reference day.
/// Keep its component strings locally instead of consulting the thread-local
/// picture/expiry caches and cloning both components for every unique timestamp.
pub struct ListDateFormatter<'a> {
    date_picture: Option<Vec<u16>>,
    time_picture: Option<Vec<u16>>,
    labels: Option<[&'a str; 3]>,
    today: chrono::NaiveDate,
    dates: HashMap<chrono::NaiveDate, Option<String>>,
    clocks: HashMap<u32, Option<String>>,
    minute_precision: bool,
}

impl<'a> ListDateFormatter<'a> {
    pub fn new(
        date_format: &str,
        time_format: &str,
        labels: Option<[&'a str; 3]>,
        now: SystemTime,
    ) -> Self {
        let picture = |format: &str| (!format.is_empty()).then(|| wide(&dotnet_to_picture(format)));
        Self {
            date_picture: picture(date_format),
            time_picture: picture(time_format),
            labels,
            today: today_of(now),
            dates: HashMap::new(),
            clocks: HashMap::new(),
            // Only proven minute-only pictures; arbitrary custom formats keep
            // second precision (including quoted/escaped format characters).
            minute_precision: matches!(
                time_format,
                "HH:mm"
                    | "H:mm"
                    | "hh:mm"
                    | "h:mm"
                    | "h:mm tt"
                    | "hh:mm tt"
                    | "tt h:mm"
                    | "tt hh:mm"
            ),
        }
    }

    pub fn format(&mut self, modified: Option<SystemTime>) -> String {
        let Some(time) = modified else {
            return String::new();
        };
        let local = chrono::DateTime::<chrono::Local>::from(time);
        let day = local.date_naive();
        let st = systemtime_of(&local);
        let mut slot = u32::from(st.wHour) * 3600 + u32::from(st.wMinute) * 60;
        if !self.minute_precision {
            slot += u32::from(st.wSecond);
        }
        // Bound the memory retained for unusual, very large directories.
        if self.dates.len() >= 8192 && !self.dates.contains_key(&day) {
            self.dates.clear();
        }
        if self.clocks.len() >= 8192 && !self.clocks.contains_key(&slot) {
            self.clocks.clear();
        }
        let date = self.dates.entry(day).or_insert_with(|| {
            let age = self.labels.and_then(|labels| {
                let days = if day > self.today {
                    -1
                } else {
                    (self.today - day).num_days()
                };
                match days {
                    0 => Some(labels[0].to_owned()),
                    1 => Some(labels[1].to_owned()),
                    2..=30 => Some(labels[2].replace("%d", &days.to_string())),
                    _ => None,
                }
            });
            age.or_else(|| match &self.date_picture {
                Some(picture) => win32_format_with(&st, picture, true),
                None => Some(String::new()),
            })
        });
        let clock = self
            .clocks
            .entry(slot)
            .or_insert_with(|| match &self.time_picture {
                Some(picture) => win32_format_with(&st, picture, false),
                None => Some(String::new()),
            });
        match (date.as_deref(), clock.as_deref()) {
            (Some(date), Some(clock)) => {
                let mut text =
                    String::with_capacity(date.len() + LIST_DATE_TIME_GAP.len_utf8() + clock.len());
                text.push_str(date);
                text.push(LIST_DATE_TIME_GAP);
                text.push_str(clock);
                text
            }
            _ => format!(
                "{}{}{}",
                local.format("%Y-%m-%d"),
                LIST_DATE_TIME_GAP,
                local.format("%H:%M")
            ),
        }
    }
}

#[test]
fn listing_date_formatter_matches_legacy_formats_and_age_boundaries() {
    use std::time::{Duration, UNIX_EPOCH};
    let now = UNIX_EPOCH + Duration::from_secs(1_790_000_000);
    let mut times = vec![
        None,
        Some(now),
        Some(now + Duration::from_secs(86400)),
        Some(UNIX_EPOCH),
    ];
    times.extend((0..=35).flat_map(|d| {
        [0, 1, 59, 60, 3601, 86399].map(move |s| Some(now - Duration::from_secs(d * 86400 + s)))
    }));
    for date in [
        "yyyy-MM-dd",
        "ddd, MMM d yyyy",
        "yyyy/MM/dd",
        "",
        "yyyy 'literal' MM",
    ] {
        for clock in [
            "HH:mm",
            "H:mm",
            "h:mm tt",
            "tt hh:mm",
            "HH:mm:ss",
            "",
            "HH':'mm 's'",
        ] {
            for labels in [None, Some(["Today", "Yesterday", "%d days ago"])] {
                let mut formatter = ListDateFormatter::new(date, clock, labels, now);
                for &time in &times {
                    assert_eq!(
                        formatter.format(time),
                        list_date_text(time, date, clock, labels, now),
                        "{date} {clock} {time:?}"
                    );
                }
            }
        }
    }
}

/// (date text, time text) of original DateToStr (0x7df294) and TimeToStr (0x7df550). ("yyyy-MM-dd", "HH:mm") when a format is invalid.
fn date_time_parts(
    modified: Option<SystemTime>,
    date_format: &str,
    time_format: &str,
    labels: Option<[&str; 3]>,
    now: SystemTime,
) -> Option<(String, String)> {
    let time = modified?;
    // Fixed (speed): the local time conversion (chrono Local) done four times per item is now done once, and today's date is reused for the same now.
    let local = chrono::DateTime::<chrono::Local>::from(time);
    let age = labels.and_then(|labels| {
        let file_day = local.date_naive();
        let today = today_of(now);
        let days = if file_day > today {
            -1
        } else {
            (today - file_day).num_days()
        };
        match days {
            0 => Some(labels[0].to_owned()),
            1 => Some(labels[1].to_owned()),
            2..=30 => Some(labels[2].replace("%d", &days.to_string())),
            _ => None,
        }
    });
    let st = systemtime_of(&local);
    match (
        age.or_else(|| win32_format_st(&st, date_format, true)),
        win32_format_st(&st, time_format, false),
    ) {
        (Some(date), Some(clock)) => Some((date, clock)),
        _ => Some((
            local.format("%Y-%m-%d").to_string(),
            local.format("%H:%M").to_string(),
        )),
    }
}

/// Local date of `now` (converted once when the same now is asked repeatedly).
fn today_of(now: SystemTime) -> chrono::NaiveDate {
    use std::cell::Cell;
    thread_local! {
        static TODAY: Cell<Option<(SystemTime, chrono::NaiveDate)>> = const { Cell::new(None) };
    }
    TODAY.with(|cell| match cell.get() {
        Some((at, day)) if at == now => day,
        _ => {
            let day = chrono::DateTime::<chrono::Local>::from(now).date_naive();
            cell.set(Some((now, day)));
            day
        }
    })
}

/// StrCmpLogicalW (UseLogicalSort) or a case-insensitive comparison in the current culture (CompareStringW NORM_IGNORECASE).
pub fn compare_text(a: &str, b: &str, logical: bool) -> Ordering {
    compare_wide(&wide(a), &wide(b), logical)
}

/// Base of compare_text: between UTF-16 texts already ending with NUL.
pub(crate) fn compare_wide(a: &[u16], b: &[u16], logical: bool) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    // SAFETY: both buffers are NUL-terminated and live through the call.
    let result = unsafe {
        if logical {
            windows_sys::Win32::UI::Shell::StrCmpLogicalW(a.as_ptr(), b.as_ptr())
        } else {
            const LOCALE_USER_DEFAULT: u32 = 0x400;
            const NORM_IGNORECASE: u32 = 0x1;
            match windows_sys::Win32::Globalization::CompareStringW(
                LOCALE_USER_DEFAULT,
                NORM_IGNORECASE,
                a.as_ptr(),
                -1,
                b.as_ptr(),
                -1,
            ) {
                // On failure (0) the result used to be always "less", which could break the sort order (Rust sort may panic then). Compares by UTF-16 value order.
                0 => return a.cmp(b),
                raw => raw - 2,
            }
        }
    };
    result.cmp(&0)
}

/// Settings of SortPaneItems (per pane): folder and file sort modes with descending flags, logical sort.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SortOptions {
    pub folder_mode: String,
    pub folder_descending: bool,
    pub file_mode: String,
    pub file_descending: bool,
    pub logical: bool,
}

fn sort_base(entry: &Entry) -> &str {
    if entry.is_dir {
        &entry.name
    } else {
        list_stem(&entry.name)
    }
}

fn sort_extension(entry: &Entry) -> &str {
    if entry.is_dir {
        ""
    } else {
        list_extension(&entry.name)
    }
}

/// LegacyPriorityRank: folders 1, pinned 2, normal 3, recall on open 4.
fn priority_rank(entry: &Entry) -> u8 {
    if entry.is_dir {
        1
    } else if entry.attributes & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0 {
        4
    } else if entry.attributes & FILE_ATTRIBUTE_PINNED != 0 {
        2
    } else {
        3
    }
}

/// Comparator for the ordinary-file ordered branches of sort_group.
/// Used within an exact group order for these modes. Exact ties
/// must fall back because the original full ordering is stable.
pub fn compare_ordered_files(a: &Entry, b: &Entry, options: &SortOptions) -> Ordering {
    debug_assert!(!a.is_dir && !b.is_dir && !a.drive && !b.drive);
    debug_assert!(matches!(
        options.file_mode.as_str(),
        "Name" | "Extension" | "Size" | "Modified" | "Attributes"
    ));
    priority_rank(a).cmp(&priority_rank(b)).then_with(|| {
        let base = || compare_text(sort_base(a), sort_base(b), options.logical);
        let ext = || compare_text(sort_extension(a), sort_extension(b), false);
        let by = match options.file_mode.as_str() {
            "Extension" => ext().then_with(base),
            "Size" => a.size.cmp(&b.size).then_with(base).then_with(ext),
            "Modified" => a.modified.cmp(&b.modified).then_with(base).then_with(ext),
            "Attributes" => a
                .attributes
                .cmp(&b.attributes)
                .then_with(base)
                .then_with(ext),
            _ => base().then_with(ext),
        };
        if options.file_descending {
            by.reverse()
        } else {
            by
        }
    })
}

/// C# SortPaneItems (before grouping): folders (folder mode) then files (priority rank ascending, then the file mode within). The sort is stable, so
/// "None" is the received order. Descending reverses the whole key except the rank (OrderByDescending.ThenByDescending).
pub fn sort_entries(entries: &mut [Entry], options: &SortOptions, color: &dyn Fn(&Entry) -> u32) {
    sort_entry_rows(entries, options, color);
}
fn sort_entry_rows(
    entries: &mut [impl Borrow<Entry>],
    options: &SortOptions,
    color: &dyn Fn(&Entry) -> u32,
) {
    let split = stable_partition_prefix(entries, |e| e.borrow().is_dir);
    let (folders, files) = entries.split_at_mut(split);
    let (folder_mode, folder_descending) = effective_folder_sort(options);
    sort_group(
        folders,
        folder_mode,
        folder_descending,
        options.logical,
        color,
        false,
    );
    sort_group(
        files,
        &options.file_mode,
        options.file_descending,
        options.logical,
        color,
        true,
    );
}

/// Stable partition without rebuilding the owned Entry buffer. Already
/// partitioned lists (including all-file folders) require no allocation or
/// element moves. For interleaved rows, only a permutation of indices is
/// allocated; paths and display names remain in their original allocations.
fn stable_partition_prefix<T>(rows: &mut [T], is_prefix: impl Fn(&T) -> bool) -> usize {
    let Some(split) = rows.iter().position(|row| !is_prefix(row)) else {
        return rows.len();
    };
    if !rows[split + 1..].iter().any(&is_prefix) {
        return split;
    }
    let tail = &mut rows[split..];
    let extra = if u32::try_from(tail.len()).is_ok() {
        let mut order = Vec::with_capacity(tail.len());
        order.extend(
            tail.iter()
                .enumerate()
                .filter_map(|(i, row)| is_prefix(row).then_some(i as u32)),
        );
        let extra = order.len();
        order.extend(
            tail.iter()
                .enumerate()
                .filter_map(|(i, row)| (!is_prefix(row)).then_some(i as u32)),
        );
        apply_small_order(tail, &mut order);
        extra
    } else {
        let mut order = Vec::with_capacity(tail.len());
        order.extend(
            tail.iter()
                .enumerate()
                .filter_map(|(i, row)| is_prefix(row).then_some(i)),
        );
        let extra = order.len();
        order.extend(
            tail.iter()
                .enumerate()
                .filter_map(|(i, row)| (!is_prefix(row)).then_some(i)),
        );
        apply_order(tail, &mut order);
        extra
    };
    split + extra
}

/// Preserve the original pane ordering: parents first, ordinary entries
/// sorted and grouped, appended drives last in alphabetical path order.
/// Drives participate in the intermediate sort/group pass as before.
pub fn sort_pane_entries(
    entries: &mut [Entry],
    options: &SortOptions,
    color: &dyn Fn(&Entry) -> u32,
    group_mode: &str,
    category_mode: &str,
    group_descending: bool,
) {
    sort_pane_rows(
        entries,
        options,
        color,
        group_mode,
        category_mode,
        group_descending,
    );
}

/// Sort borrowed rows using the exact same stable native ordering.
pub fn sort_pane_order(
    entries: &[Entry],
    options: &SortOptions,
    color: &dyn Fn(&Entry) -> u32,
    group_mode: &str,
    category_mode: &str,
    group_descending: bool,
) -> Option<Vec<u32>> {
    struct Row<'a>(&'a Entry, u32);
    impl Borrow<Entry> for Row<'_> {
        fn borrow(&self) -> &Entry {
            self.0
        }
    }
    u32::try_from(entries.len()).ok()?;
    let mut rows: Vec<_> = entries
        .iter()
        .enumerate()
        .map(|(i, e)| Row(e, i as u32))
        .collect();
    sort_pane_rows(
        &mut rows,
        options,
        color,
        group_mode,
        category_mode,
        group_descending,
    );
    Some(rows.into_iter().map(|r| r.1).collect())
}

fn sort_pane_rows(
    entries: &mut [impl Borrow<Entry>],
    options: &SortOptions,
    color: &dyn Fn(&Entry) -> u32,
    group_mode: &str,
    category_mode: &str,
    group_descending: bool,
) {
    if group_mode == "None"
        && options.file_mode == "None"
        && effective_folder_sort(options).0 == "None"
    {
        return sort_unsorted_pane(entries);
    }
    let parents = stable_partition_prefix(entries, |e| e.borrow().is_parent());
    let rows = &mut entries[parents..];
    sort_entry_rows(rows, options, color);
    sort_group_rows(rows, group_mode, category_mode, group_descending);
    let drives = stable_partition_prefix(rows, |e| !e.borrow().drive);
    rows[drives..].sort_by(|a, b| a.borrow().path.cmp(&b.borrow().path));
}

// No grouping or explicit sort: compose the three stable partitions
// and file priority into a single small permutation. Drives keep the
// same intermediate folder/file priority for equal drive paths.
fn unsorted_pane_rank(e: &Entry) -> usize {
    if e.is_parent() {
        0
    } else if e.drive {
        if e.is_dir {
            5
        } else {
            priority_rank(e) as usize + 4
        }
    } else if e.is_dir {
        1
    } else {
        priority_rank(e) as usize
    }
}
fn sort_unsorted_pane(entries: &mut [impl Borrow<Entry>]) {
    let mut counts = [0usize; 9];
    let mut ordered = true;
    let mut previous = 0;
    for entry in entries.iter() {
        let rank = unsorted_pane_rank(entry.borrow());
        ordered &= rank >= previous;
        previous = rank;
        counts[rank] += 1;
    }
    let drive_start = counts[..5].iter().sum::<usize>();
    if !ordered {
        let mut next = counts;
        let mut offset = 0;
        for count in &mut next {
            let len = *count;
            *count = offset;
            offset += len;
        }
        if let Ok(n) = u32::try_from(entries.len()) {
            let mut order = vec![0u32; n as usize];
            for (i, row) in entries.iter().enumerate() {
                let at = &mut next[unsorted_pane_rank(row.borrow())];
                order[*at] = i as u32;
                *at += 1;
            }
            apply_small_order(entries, &mut order);
        } else {
            let mut order = vec![0usize; entries.len()];
            for (i, row) in entries.iter().enumerate() {
                let at = &mut next[unsorted_pane_rank(row.borrow())];
                order[*at] = i;
                *at += 1;
            }
            apply_order(entries, &mut order);
        }
    }
    entries[drive_start..].sort_by(|a, b| a.borrow().path.cmp(&b.borrow().path));
}

/// Folder sort "Auto" = original foldersort 0 (the default). TNXFileList sort FUN_007d3350: with folder type 0 the folders take the file
/// type, except extension (2), size (3) and color (6), which become name (1); no file sort (0) leaves both unsorted. The folder comparer
/// FUN_007d32ac reverses with the same descending flag (+0x24) as the files (the original has no separate folder descend setter).
/// Previously NDR sorted folders by name unless the C# folder sort was set, so a time sort left the folders in name order.
pub fn effective_folder_sort(options: &SortOptions) -> (&str, bool) {
    if options.folder_mode != "Auto" {
        return (&options.folder_mode, options.folder_descending);
    }
    let mode = match options.file_mode.as_str() {
        "None" => "None",
        "Modified" => "Modified",
        "Attributes" => "Attributes",
        _ => "Name",
    };
    (mode, options.file_descending)
}

/// One group of sort_entries (folders or files). Cache comparison data once,
/// pooling NUL-terminated UTF-16 keys to avoid two heap allocations per row.
/// Check a large, already ordered Name listing with the exact Windows
/// comparator, but only two reusable UTF-16 keys. NTFS often returns name
/// order; do not allocate a whole-directory key pool merely to discover it.
fn streamed_name_order(
    list: &[impl Borrow<Entry>],
    descending: bool,
    logical: bool,
    priority: bool,
) -> bool {
    #[derive(Default)]
    struct Key {
        words: Vec<u16>,
        extension: usize,
        rank: u8,
    }
    impl Key {
        fn load(&mut self, entry: &Entry, priority: bool) {
            self.words.clear();
            self.words
                .extend(sort_base(entry).encode_utf16().chain(Some(0)));
            self.extension = self.words.len();
            self.words
                .extend(sort_extension(entry).encode_utf16().chain(Some(0)));
            self.rank = if priority { priority_rank(entry) } else { 0 };
        }
        fn compare(&self, other: &Self, logical: bool, descending: bool) -> Ordering {
            self.rank.cmp(&other.rank).then_with(|| {
                let order = compare_wide(
                    &self.words[..self.extension],
                    &other.words[..other.extension],
                    logical,
                )
                .then_with(|| {
                    compare_wide(
                        &self.words[self.extension..],
                        &other.words[other.extension..],
                        false,
                    )
                });
                if descending { order.reverse() } else { order }
            })
        }
    }
    let Some(first) = list.first() else {
        return true;
    };
    let (mut a, mut b) = (Key::default(), Key::default());
    // Reject an inversion near the end or in an interleaved directory
    // before spending a full linear pass; the final scan remains exact.
    if list.len() >= 4096 {
        for i in (list.len() / 32..list.len()).step_by((list.len() / 32).max(1)) {
            a.load(list[i - 1].borrow(), priority);
            b.load(list[i].borrow(), priority);
            if a.compare(&b, logical, descending) == Ordering::Greater {
                return false;
            }
        }
        a.load(list[list.len() - 2].borrow(), priority);
        b.load(list[list.len() - 1].borrow(), priority);
        if a.compare(&b, logical, descending) == Ordering::Greater {
            return false;
        }
    }
    a.load(first.borrow(), priority);
    for entry in &list[1..] {
        b.load(entry.borrow(), priority);
        if a.compare(&b, logical, descending) == Ordering::Greater {
            return false;
        }
        std::mem::swap(&mut a, &mut b);
    }
    true
}

/// The metadata fast paths share the same native name tie-breaker.
/// Buffers stay unallocated until unequal names actually need comparison.
#[derive(Default)]
struct NameTieComparison {
    left: Vec<u16>,
    right: Vec<u16>,
}
impl NameTieComparison {
    fn text(&mut self, a: &str, b: &str, logical: bool) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        self.left.clear();
        self.right.clear();
        self.left.extend(a.encode_utf16().chain(Some(0)));
        self.right.extend(b.encode_utf16().chain(Some(0)));
        compare_wide(&self.left, &self.right, logical)
    }
    fn compare(&mut self, a: &Entry, b: &Entry, logical: bool) -> Ordering {
        self.text(sort_base(a), sort_base(b), logical)
            .then_with(|| self.text(sort_extension(a), sort_extension(b), false))
    }
}

// A metadata-sorted view commonly contains long equal-size, equal-time,
// or equal-attribute runs. One pass checks strict keys and exact native
// name ties, without rescanning the prefix when the first tie is late.
// Fall back at the first inversion.
fn ordered_metadata_with_ties(
    list: &[impl Borrow<Entry>],
    mode: &str,
    descending: bool,
    logical: bool,
    priority: bool,
) -> bool {
    if !matches!(mode, "Size" | "Modified" | "Attributes") {
        return false;
    }
    let mut names = NameTieComparison::default();
    for pair in list.windows(2) {
        let (a, b) = (pair[0].borrow(), pair[1].borrow());
        if priority {
            match priority_rank(a).cmp(&priority_rank(b)) {
                Ordering::Less => continue,
                Ordering::Greater => return false,
                Ordering::Equal => {}
            }
        }
        let primary = match mode {
            "Size" => a.size.cmp(&b.size),
            "Modified" => a.modified.cmp(&b.modified),
            _ => a.attributes.cmp(&b.attributes),
        };
        let order = primary.then_with(|| names.compare(a, b, logical));
        if (if descending { order.reverse() } else { order }) == Ordering::Greater {
            return false;
        }
    }
    true
}

/// Large mixed-size or mixed-time lists rarely need name keys for every
/// entry. Sort compact numeric indices first; refine only small equal-key
/// runs with the exact native tie-breaker. Dense ties retain the pooled
/// comparator instead of repeatedly encoding names in a large tie group.
fn sparse_metadata_sort(
    list: &mut [impl Borrow<Entry>],
    mode: &str,
    descending: bool,
    logical: bool,
    priority: bool,
) -> bool {
    if list.len() < 4096 || !matches!(mode, "Size" | "Modified") {
        return false;
    }
    let Ok(count) = u32::try_from(list.len()) else {
        return false;
    };
    let primary = |i: u32, j: u32| {
        let (a, b) = (list[i as usize].borrow(), list[j as usize].borrow());
        let rank = if priority {
            priority_rank(a).cmp(&priority_rank(b))
        } else {
            Ordering::Equal
        };
        rank.then_with(|| {
            let order = if mode == "Size" {
                a.size.cmp(&b.size)
            } else {
                a.modified.cmp(&b.modified)
            };
            if descending { order.reverse() } else { order }
        })
    };
    // Do not pay for an extra full numeric sort on a nearly uniform list.
    // Sampling only selects an optimization; exact ties are checked below.
    let mut sample: [u32; 64] =
        std::array::from_fn(|i| (i as u64 * u64::from(count - 1) / 63) as u32);
    sample.sort_unstable_by(|&i, &j| primary(i, j));
    if sample
        .windows(2)
        .filter(|w| primary(w[0], w[1]) == Ordering::Equal)
        .count()
        > 8
    {
        return false;
    }
    let mut order: Vec<u32> = (0..count).collect();
    order.sort_unstable_by(|&i, &j| primary(i, j).then_with(|| i.cmp(&j)));
    let ties = order
        .windows(2)
        .filter(|w| primary(w[0], w[1]) == Ordering::Equal)
        .count();
    if ties > list.len() / 8 {
        return false;
    }
    let mut names = NameTieComparison::default();
    let mut start = 0;
    while start < order.len() {
        let mut end = start + 1;
        while end < order.len() && primary(order[start], order[end]) == Ordering::Equal {
            end += 1;
        }
        if end - start > 1 {
            order[start..end].sort_unstable_by(|&i, &j| {
                let (a, b) = (list[i as usize].borrow(), list[j as usize].borrow());
                let order = names.compare(a, b, logical);
                (if descending { order.reverse() } else { order }).then_with(|| i.cmp(&j))
            });
        }
        start = end;
    }
    apply_small_order(list, &mut order);
    true
}

fn sort_group(
    list: &mut [impl Borrow<Entry>],
    mode: &str,
    descending: bool,
    logical: bool,
    color: &dyn Fn(&Entry) -> u32,
    priority: bool,
) {
    if list.len() < 2 {
        return;
    }
    if mode == "None" {
        // Even unsorted files keep stable priority buckets.
        if priority {
            // Stable priority buckets with no comparator-driven Entry
            // moves; already ranked normal directories allocate nothing.
            stable_priority_buckets(list);
        }
        return;
    }
    if list.len() >= 4096
        && (ordered_metadata_with_ties(list, mode, descending, logical, priority)
            || mode == "Name" && streamed_name_order(list, descending, logical, priority)
            || sparse_metadata_sort(list, mode, descending, logical, priority))
    {
        return;
    }
    // UTF-8 byte length bounds the UTF-16 pool, including both
    // terminators. Most directories fit 32-bit word offsets even when
    // they contain millions of rows. Keep a full-width fallback instead
    // of truncating offsets for exceptionally large lists.
    let capacity = list.iter().fold(0usize, |sum, e| {
        sum.saturating_add(e.borrow().name.len().saturating_add(2))
    });
    if u32::try_from(capacity).is_ok() {
        sort_group_words::<u32>(list, mode, descending, logical, color, priority, capacity);
    } else {
        sort_group_words::<usize>(list, mode, descending, logical, color, priority, capacity);
    }
}
fn stable_priority_buckets(list: &mut [impl Borrow<Entry>]) {
    if list
        .windows(2)
        .all(|pair| priority_rank(pair[0].borrow()) <= priority_rank(pair[1].borrow()))
    {
        return;
    }
    let mut counts = [0usize; 5];
    for row in list.iter() {
        counts[priority_rank(row.borrow()) as usize] += 1;
    }
    let mut next = 0;
    for count in &mut counts {
        let n = *count;
        *count = next;
        next += n;
    }
    if let Ok(n) = u32::try_from(list.len()) {
        let mut order = vec![0u32; n as usize];
        for (i, row) in list.iter().enumerate() {
            let dest = &mut counts[priority_rank(row.borrow()) as usize];
            order[*dest] = i as u32;
            *dest += 1;
        }
        apply_small_order(list, &mut order);
    } else {
        let mut order = vec![0usize; list.len()];
        for (i, row) in list.iter().enumerate() {
            let dest = &mut counts[priority_rank(row.borrow()) as usize];
            order[*dest] = i;
            *dest += 1;
        }
        apply_order(list, &mut order);
    }
}

#[cfg(test)]
#[test]
fn batch437_priority_buckets_match_stable_sort() {
    let mut rows: Vec<Entry> = (0..10001)
        .map(|i| Entry {
            path: (std::path::PathBuf::from(i.to_string())).into(),
            name: i.to_string(),
            is_dir: false,
            size: i,
            modified: None,
            hidden: false,
            attributes: match i % 4 {
                0 => FILE_ATTRIBUTE_PINNED,
                1 => FILE_ATTRIBUTE_RECALL_ON_OPEN,
                _ => 0,
            },
            drive: false,
        })
        .collect();
    let mut expected = rows.clone();
    expected.sort_by_key(priority_rank);
    stable_priority_buckets(&mut rows);
    assert!(
        rows.iter()
            .zip(expected)
            .all(|(a, b)| a.path == b.path && a.attributes == b.attributes)
    );
}

trait WordOffset: Copy {
    fn from_offset(value: usize) -> Self;
    fn offset(self) -> usize;
}
impl WordOffset for u32 {
    fn from_offset(value: usize) -> Self {
        u32::try_from(value).expect("bounded sort word offset")
    }
    fn offset(self) -> usize {
        self as usize
    }
}
impl WordOffset for usize {
    fn from_offset(value: usize) -> Self {
        value
    }
    fn offset(self) -> usize {
        self
    }
}
struct SortWordKey<I> {
    start: I,
    extension: I,
    color: u32,
    rank: u8,
}
fn sort_group_words<I: WordOffset>(
    list: &mut [impl Borrow<Entry>],
    mode: &str,
    descending: bool,
    logical: bool,
    color: &dyn Fn(&Entry) -> u32,
    priority: bool,
    capacity: usize,
) {
    let mut words = Vec::with_capacity(capacity);
    let keys: Vec<SortWordKey<I>> = list
        .iter()
        .map(|entry| {
            let entry = entry.borrow();
            let start = words.len();
            words.extend(sort_base(entry).encode_utf16().chain(Some(0)));
            let extension = words.len();
            words.extend(sort_extension(entry).encode_utf16().chain(Some(0)));
            SortWordKey {
                start: I::from_offset(start),
                extension: I::from_offset(extension),
                color: if mode == "Color" { color(entry) } else { 0 },
                rank: if priority { priority_rank(entry) } else { 0 },
            }
        })
        .collect();
    let compare = |i: usize, j: usize| {
        let (ka, kb) = (&keys[i], &keys[j]);
        ka.rank.cmp(&kb.rank).then_with(|| {
            let (a, b) = (list[i].borrow(), list[j].borrow());
            let base = || {
                let (a, b) = (
                    &words[ka.start.offset()..ka.extension.offset()],
                    &words[kb.start.offset()..kb.extension.offset()],
                );
                if a == b {
                    Ordering::Equal
                } else {
                    compare_wide(a, b, logical)
                }
            };
            let ext = || {
                let end = |index: usize| {
                    keys.get(index + 1)
                        .map_or(words.len(), |k| k.start.offset())
                };
                let (a, b) = (
                    &words[ka.extension.offset()..end(i)],
                    &words[kb.extension.offset()..end(j)],
                );
                if a == b {
                    Ordering::Equal
                } else {
                    compare_wide(a, b, false)
                }
            };
            let by_mode = match mode {
                "Extension" => ext().then_with(base),
                "Size" => a.size.cmp(&b.size).then_with(base).then_with(ext),
                // Original time and attribute sort breaks ties by base name before extension.
                "Modified" => a.modified.cmp(&b.modified).then_with(base).then_with(ext),
                "Attributes" => a
                    .attributes
                    .cmp(&b.attributes)
                    .then_with(base)
                    .then_with(ext),
                "Color" => ka.color.cmp(&kb.color).then_with(ext).then_with(base),
                _ => base().then_with(ext),
            };
            if descending {
                by_mode.reverse()
            } else {
                by_mode
            }
        })
    };
    // Local NTFS enumeration is often already ordered. Avoid allocating
    // and applying a 100k-element identity permutation. Use the *same*
    // native comparator and priority ranks, not an approximate sort key.
    if list.len() >= 4096 && (1..list.len()).all(|i| compare(i - 1, i) != Ordering::Greater) {
        return;
    }
    // Most lists need only 32-bit row indices. Keep the same stable native
    // comparator, while halving the permutation and its sort scratch space.
    if let Ok(count) = u32::try_from(list.len()) {
        let mut order: Vec<u32> = (0..count).collect();
        order.sort_by(|&i, &j| compare(i as usize, j as usize));
        apply_small_order(list, &mut order);
    } else {
        let mut order: Vec<usize> = (0..list.len()).collect();
        order.sort_by(|&i, &j| compare(i, j));
        apply_order(list, &mut order);
    }
}

fn apply_small_order<T>(rows: &mut [T], order: &mut [u32]) {
    for start in 0..order.len() {
        let mut current = start;
        loop {
            let next = std::mem::replace(&mut order[current], current as u32) as usize;
            if next == start {
                break;
            }
            rows.swap(current, next);
            current = next;
        }
    }
}

/// Move rows in place; the order maps destination indices to source indices.
fn apply_order<T>(rows: &mut [T], order: &mut [usize]) {
    for start in 0..order.len() {
        let mut current = start;
        loop {
            let next = std::mem::replace(&mut order[current], current);
            if next == start {
                break;
            }
            rows.swap(current, next);
            current = next;
        }
    }
}

/// Group categories of FileTypeCatalog (extensions with the dot, case-insensitive).
const GROUP_CATEGORIES: &[(&str, &[&str])] = &[
    (
        "Archives",
        &[
            ".7z", ".ace", ".alz", ".arj", ".br", ".bz2", ".cab", ".deb", ".dmg", ".egg", ".esd",
            ".gz", ".iso", ".lz", ".lz4", ".lzh", ".lzma", ".lzo", ".pkg", ".rar", ".rpm", ".tar",
            ".tgz", ".wim", ".xar", ".xz", ".z", ".zip", ".zst", ".zstd",
        ],
    ),
    (
        "Images",
        &[
            ".arw", ".avif", ".bmp", ".cr2", ".cr3", ".dng", ".emf", ".gif", ".heic", ".heif",
            ".ico", ".jfi", ".jfif", ".jif", ".jpe", ".jpeg", ".jpg", ".jxl", ".nef", ".orf",
            ".png", ".psd", ".raw", ".rw2", ".svg", ".tif", ".tiff", ".webp", ".wmf", ".xcf",
        ],
    ),
    (
        "Audio",
        &[
            ".aac", ".ac3", ".aif", ".aiff", ".alac", ".amr", ".ape", ".dff", ".dsf", ".flac",
            ".m4a", ".m4b", ".mid", ".midi", ".mka", ".mp3", ".oga", ".ogg", ".opus", ".wav",
            ".wma",
        ],
    ),
    (
        "Video",
        &[
            ".3g2", ".3gp", ".asf", ".avi", ".f4v", ".flv", ".m2ts", ".m4v", ".mkv", ".mov",
            ".mp4", ".mpe", ".mpeg", ".mpg", ".mxf", ".ogv", ".rm", ".rmvb", ".ts", ".vob",
            ".webm", ".wmv",
        ],
    ),
    (
        "Programs",
        &[
            ".appinstaller",
            ".appx",
            ".appxbundle",
            ".bat",
            ".cmd",
            ".com",
            ".cpl",
            ".dll",
            ".drv",
            ".exe",
            ".msi",
            ".msix",
            ".msixbundle",
            ".msp",
            ".msu",
            ".ocx",
            ".ps1",
            ".psd1",
            ".psm1",
            ".reg",
            ".scr",
            ".sys",
            ".vbs",
            ".wsf",
        ],
    ),
    (
        "Code",
        &[
            ".bash", ".c", ".cc", ".cfg", ".conf", ".cpp", ".cs", ".csproj", ".css", ".go", ".h",
            ".hpp", ".html", ".htm", ".ini", ".java", ".js", ".json", ".jsx", ".lua", ".php",
            ".py", ".rb", ".rs", ".sh", ".sln", ".sql", ".toml", ".ts", ".tsx", ".xml", ".yaml",
            ".yml",
        ],
    ),
    (
        "Documents",
        &[
            ".djvu", ".doc", ".docm", ".docx", ".dot", ".dotm", ".dotx", ".epub", ".md", ".odf",
            ".odg", ".odt", ".pages", ".pdf", ".rtf", ".tex", ".txt",
        ],
    ),
    (
        "Spreadsheets",
        &[
            ".csv", ".numbers", ".ods", ".xls", ".xlsb", ".xlsm", ".xlsx", ".xlt", ".xltm", ".xltx",
        ],
    ),
    (
        "Presentations",
        &[
            ".key", ".odp", ".pot", ".potm", ".potx", ".pps", ".ppsm", ".ppsx", ".ppt", ".pptm",
            ".pptx",
        ],
    ),
];
/// Immutable extension catalog. Preserve the original later-category-wins
/// behavior, including .ts, without scanning every category for every row.
pub fn group_category(extension: &str) -> &'static str {
    static INDEX: std::sync::OnceLock<HashMap<&'static str, &'static str>> =
        std::sync::OnceLock::new();
    let index = INDEX.get_or_init(|| {
        let mut index = HashMap::new();
        for &(category, extensions) in GROUP_CATEGORIES {
            for &extension in extensions {
                index.insert(extension, category);
            }
        }
        index
    });
    let lower: Cow<'_, str> = if extension.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(extension.to_ascii_lowercase())
    } else {
        Cow::Borrowed(extension)
    };
    index.get(lower.as_ref()).copied().unwrap_or("Other")
}

/// FileGroupingService.GetGroupKey: "order|name". Folders are "01|Folders" ("05|Folders" when the folder category is not Auto in category grouping).
pub fn group_key(entry: &Entry, mode: &str, folder_category_mode: &str) -> String {
    group_key_cow(entry, mode, folder_category_mode).into_owned()
}

/// Consecutive group keys (common in a grouped list) do not need another
/// allocation or local-time conversion. Static categories and size buckets
/// share exact keys even when underlying filenames or sizes differ.
pub struct GroupKeyStream<'a> {
    mode: &'a str,
    category: &'a str,
    previous: Option<GroupInput<'a>>,
    key: Cow<'static, str>,
}
enum GroupInput<'a> {
    Static(&'static str),
    Extension(&'a str),
    Time(Option<std::time::SystemTime>),
}
impl GroupInput<'_> {
    fn same_key(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Static(a), Self::Static(b)) => a == b,
            // Non-ASCII bytes must be identical. ASCII case folding is
            // sufficient here; all other Unicode cases use full lowercase.
            (Self::Extension(a), Self::Extension(b)) => a.eq_ignore_ascii_case(b),
            (Self::Time(a), Self::Time(b)) => a == b,
            _ => false,
        }
    }
    fn key(&self) -> Cow<'static, str> {
        match self {
            Self::Static(s) => Cow::Borrowed(s),
            Self::Extension(s) => format!("10|{}", s.to_lowercase()).into(),
            Self::Time(Some(time)) => format!(
                "10|{}",
                chrono::DateTime::<chrono::Local>::from(*time).format("%Y-%m")
            )
            .into(),
            Self::Time(None) => Cow::Borrowed("10|Unknown date"),
        }
    }
}
fn size_group_key(size: u64) -> &'static str {
    match size {
        0 => "10|Empty",
        s if s < 1024 => "11|Under 1 KB",
        s if s < 1024 * 1024 => "12|1 KB–1 MB",
        s if s < 100 * 1024 * 1024 => "13|1–100 MB",
        s if s < 1024 * 1024 * 1024 => "14|100 MB–1 GB",
        _ => "15|1 GB and larger",
    }
}
fn category_group_key(extension: &str) -> &'static str {
    match group_category(extension) {
        "Archives" => "10|Archives",
        "Documents" => "20|Documents",
        "Spreadsheets" => "30|Spreadsheets",
        "Presentations" => "40|Presentations",
        "Images" => "50|Images",
        "Audio" => "60|Audio",
        "Video" => "70|Video",
        "Programs" => "80|Programs",
        "Code" => "90|Code",
        _ => "99|Other",
    }
}
fn group_input<'a>(entry: &'a Entry, mode: &str, folder_category_mode: &str) -> GroupInput<'a> {
    if entry.is_dir {
        return GroupInput::Static(if mode != "Category" || folder_category_mode == "Auto" {
            "01|Folders"
        } else {
            "05|Folders"
        });
    }
    match mode {
        "Extension" => {
            let ext = list_extension(&entry.name);
            if ext.is_empty() {
                GroupInput::Static("10|No extension")
            } else {
                GroupInput::Extension(ext)
            }
        }
        "Size" => GroupInput::Static(size_group_key(entry.size)),
        "Time" => GroupInput::Time(entry.modified),
        "Category" => GroupInput::Static(category_group_key(list_extension(&entry.name))),
        _ => GroupInput::Static("00|"),
    }
}
impl<'a> GroupKeyStream<'a> {
    pub fn new(mode: &'a str, category: &'a str) -> Self {
        Self {
            mode,
            category,
            previous: None,
            key: Cow::Borrowed(""),
        }
    }
    pub fn advance(&mut self, entry: &'a Entry) -> (&str, bool) {
        let input = group_input(entry, self.mode, self.category);
        if self
            .previous
            .as_ref()
            .is_some_and(|old| old.same_key(&input))
        {
            return (&self.key, false);
        }
        let next = input.key();
        let changed = self.previous.is_none() || next != self.key;
        self.key = next;
        self.previous = Some(input);
        (&self.key, changed)
    }
}
/// Borrow fixed captions instead of allocating the same key for every row.
pub fn group_key_cow(entry: &Entry, mode: &str, folder_category_mode: &str) -> Cow<'static, str> {
    group_input(entry, mode, folder_category_mode).key()
}

fn group_rank(key: &str) -> u8 {
    if key.starts_with("00|") {
        0
    } else if key.starts_with("01|") {
        1
    } else {
        2
    }
}

/// Exact group-order comparison used by the stable full sort. Equal
/// collation keys must retain the underlying folder/file ordering.
pub fn compare_group_keys(a: &str, b: &str, descending: bool) -> Ordering {
    group_rank(a).cmp(&group_rank(b)).then_with(|| {
        let order = compare_text(a, b, false);
        if descending { order.reverse() } else { order }
    })
}

/// End of SortPaneItems: with grouping, sorts stably again by group key order (rank, then culture comparison, reversed for descending groups).
pub fn sort_groups(
    entries: &mut [Entry],
    mode: &str,
    folder_category_mode: &str,
    descending: bool,
) {
    sort_group_rows(entries, mode, folder_category_mode, descending);
}
fn sort_group_rows(
    entries: &mut [impl Borrow<Entry>],
    mode: &str,
    folder_category_mode: &str,
    descending: bool,
) {
    if mode == "None" || entries.len() < 2 {
        return;
    }
    // Each interned group ID is bounded by the row count. Ordinary
    // directories need only 4 bytes per row for this temporary mapping.
    if u32::try_from(entries.len()).is_ok() {
        sort_groups_ids::<u32>(entries, mode, folder_category_mode, descending);
    } else {
        sort_groups_ids::<usize>(entries, mode, folder_category_mode, descending);
    }
}

fn sort_groups_ids<I: WordOffset>(
    entries: &mut [impl Borrow<Entry>],
    mode: &str,
    folder_category_mode: &str,
    descending: bool,
) {
    // Many rows belong to the same group. Compare each distinct group using
    // Windows collation, then reorder the rows by inexpensive numeric ranks.
    let mut groups = Vec::new();
    let mut ids = HashMap::new();
    let mut extensions = HashMap::new();
    // Many copied/extracted files have identical timestamps. Reuse their
    // exact local-calendar group, but bound the temporary lookup on large
    // directories with unique timestamps.
    let mut time_groups = HashMap::new();
    const TIME_GROUP_LIMIT: usize = 4096;
    let row_groups: Vec<I> = entries
        .iter()
        .map(|e| {
            let e = e.borrow();
            let mut intern = || {
                let key = group_key_cow(e, mode, folder_category_mode);
                *ids.entry(key).or_insert_with_key(|key| {
                    let id = groups.len();
                    groups.push((group_rank(key), wide(key)));
                    id
                })
            };
            let id = if !e.is_dir && matches!(mode, "Category" | "Extension") {
                *extensions
                    .entry(list_extension(&e.name))
                    .or_insert_with(&mut intern)
            } else if !e.is_dir && mode == "Time" {
                if let Some(&id) = time_groups.get(&e.modified) {
                    id
                } else {
                    let id = intern();
                    if time_groups.len() < TIME_GROUP_LIMIT {
                        time_groups.insert(e.modified, id);
                    }
                    id
                }
            } else {
                intern()
            };
            I::from_offset(id)
        })
        .collect();
    if groups.len() == 1 {
        return;
    }
    let compare = |a: usize, b: usize| {
        let ((ra, ka), (rb, kb)) = (&groups[a], &groups[b]);
        ra.cmp(rb).then_with(|| {
            let order = compare_wide(ka, kb, false);
            if descending { order.reverse() } else { order }
        })
    };
    let mut sorted_groups: Vec<_> = (0..groups.len()).collect();
    sorted_groups.sort_unstable_by(|&a, &b| compare(a, b));
    let mut rank = vec![0; groups.len()];
    for (i, pair) in sorted_groups.windows(2).enumerate() {
        let [a, b] = [pair[0], pair[1]];
        // Distinct strings can compare equal in the active Windows locale.
        // Give them the same rank so their rows keep their original order.
        rank[b] = if compare(a, b).is_eq() {
            rank[a]
        } else {
            i + 1
        };
    }
    // Once the exact culture ranks are known, a stable counting pass is
    // sufficient. Equal collation ranks retain input order, even if their
    // spellings differ. An already grouped list needs no permutation.
    if row_groups
        .windows(2)
        .all(|w| rank[w[0].offset()] <= rank[w[1].offset()])
    {
        return;
    }
    let mut offsets = vec![0usize; groups.len()];
    for &id in &row_groups {
        offsets[rank[id.offset()]] += 1;
    }
    let mut next = 0;
    for offset in &mut offsets {
        let count = *offset;
        *offset = next;
        next += count;
    }
    if let Ok(count) = u32::try_from(entries.len()) {
        let mut order = vec![0u32; count as usize];
        for (row, &id) in row_groups.iter().enumerate() {
            let dest = &mut offsets[rank[id.offset()]];
            order[*dest] = row as u32;
            *dest += 1;
        }
        apply_small_order(entries, &mut order);
    } else {
        let mut order = vec![0usize; entries.len()];
        for (row, &id) in row_groups.iter().enumerate() {
            let dest = &mut offsets[rank[id.offset()]];
            order[*dest] = row;
            *dest += 1;
        }
        apply_order(entries, &mut order);
    }
}

/// Header text of GroupHeaderNameConverter: "Folders" is [RES] FOLDERS, known names use language item keys, others the name as is.
pub fn group_caption_key(key: &str) -> (&str, Option<&'static str>) {
    let label = key.split_once('|').map_or(key, |(_, label)| label);
    let caption = match label {
        "Folders" => Some("RES.FOLDERS"),
        "Archives" => Some("CategoryArchives"),
        "Documents" => Some("CategoryDocuments"),
        "Spreadsheets" => Some("GroupSpreadsheets"),
        "Presentations" => Some("GroupPresentations"),
        "Images" => Some("CategoryPictures"),
        "Audio" => Some("CategoryAudio"),
        "Video" => Some("CategoryVideo"),
        "Programs" => Some("CategoryApplications"),
        "Code" => Some("GroupCode"),
        "Other" => Some("CategoryOther"),
        "No extension" => Some("GroupNoExtension"),
        "Unknown date" => Some("GroupUnknownDate"),
        "Empty" => Some("GroupEmpty"),
        "Under 1 KB" => Some("GroupUnder1KB"),
        "1 KB–1 MB" => Some("Group1KBTo1MB"),
        "1–100 MB" => Some("Group1To100MB"),
        "100 MB–1 GB" => Some("Group100MBTo1GB"),
        "1 GB and larger" => Some("Group1GBPlus"),
        _ => None,
    };
    (label, caption)
}

fn hex_color(value: &str) -> Option<(u8, u8, u8)> {
    let hex = value.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let rgb = u32::from_str_radix(hex, 16).ok()?;
    Some(((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8))
}

/// Looks up a color table value (case-insensitive).
fn lookup<'a>(map: Option<&'a serde_json::Map<String, Value>>, key: &str) -> Option<&'a str> {
    map?.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .and_then(|(_, v)| v.as_str())
}

/// ExtensionColorConverter: folders NXFOLDER, hidden NXHIDDEN, read-only NXREADONLY (when the color table is used),
/// others the extension color, NXFORE when none. Without the color table only extension colors. No result means the default text color.
pub fn entry_color(
    entry: &Entry,
    extension_colors: Option<&serde_json::Map<String, Value>>,
    nexus_colors: Option<&serde_json::Map<String, Value>>,
) -> Option<(u8, u8, u8)> {
    let color = if entry.is_dir {
        lookup(nexus_colors, "NXFOLDER")
    } else if entry.attributes & FILE_ATTRIBUTE_HIDDEN != 0
        && lookup(nexus_colors, "NXHIDDEN").is_some()
    {
        lookup(nexus_colors, "NXHIDDEN")
    } else if entry.attributes & FILE_ATTRIBUTE_READONLY != 0
        && lookup(nexus_colors, "NXREADONLY").is_some()
    {
        lookup(nexus_colors, "NXREADONLY")
    } else {
        lookup(extension_colors, list_extension(&entry.name))
    };
    let color = color
        .filter(|c| !c.trim().is_empty())
        .or_else(|| lookup(nexus_colors, "NXFORE"));
    color.and_then(hex_color)
}

/// Item color of original FileListChangedBeforeSort (0x7d7924) (+0x34, name cell text color): folders (kind 1) GetBasic(2) NXFOLDER,
/// files (kind 3) the extension color (GetExtension 0x7d3894, otherwise GetBasic(1) NXFORE), others (drives kind 4, kind 2) GetBasic(3) NXDRIVE.
/// Hidden and read-only do not change the name color (only the size cell uses NXHIDDEN and NXREADONLY).
pub fn original_item_color(
    entry: &Entry,
    extension_colors: Option<&serde_json::Map<String, Value>>,
    basic: impl Fn(&str) -> (u8, u8, u8),
) -> (u8, u8, u8) {
    if entry.drive {
        basic("NXDRIVE")
    } else if entry.is_dir {
        basic("NXFOLDER")
    } else {
        lookup(extension_colors, list_extension(&entry.name))
            .and_then(hex_color)
            .unwrap_or_else(|| basic("NXFORE"))
    }
}

/// NDR classification colors used to initialize new profiles. Existing profile
/// maps are kept, including overrides and intentional empty maps.
pub const DEFAULT_EXTENSION_COLORS: &[(&str, &[&str])] = &[
    ("#DF0405", &["bak", "tmp"]),
    (
        "#D658E6",
        &[
            "bmp", "gif", "jpeg", "jpg", "png", "psd", "psp", "tif", "wmf",
        ],
    ),
    (
        "#418080",
        &[
            "cap", "doc", "docx", "gal", "gul", "hwp", "pdf", "rtf", "txt",
        ],
    ),
    ("#808080", &["cfg", "inf", "ini", "reg"]),
    ("#804205", &["chm", "hlp"]),
    ("#FC04FA", &["dll", "sys"]),
    ("#8080FA", &["htm", "html", "url"]),
    (
        "#FC8042",
        &[
            "asf", "avi", "mov", "mpeg", "mpg", "ram", "rm", "wmv", "mp4", "mkv", "swf", "tp", "ts",
        ],
    ),
    ("#ECF020", &["bat", "lnk", "pif", "cmd"]),
    ("#03FB42", &["exe", "msi"]),
    ("#D45B39", &["mid", "mp2", "mp3", "wav", "ogg", "wma"]),
    ("#0E8AB3", &["ppt", "xls", "xlsx", "pptx"]),
    (
        "#60A6D8",
        &[
            "c", "cpp", "as", "php", "asp", "pas", "vb", "cs", "jsp", "js", "pl", "h", "hpp",
        ],
    ),
    (
        "#808005",
        &[
            "ace", "alz", "arj", "cab", "gz", "lzh", "rar", "tar", "zip", "7z", "iso", "egg",
        ],
    ),
];

/// TryGetTColorSortKey: "RRGGBB" -> Delphi TColor (0x00BBGGRR). Color sorting puts colors equal to the default text color, or missing colors, last.
pub fn color_sort_key(
    entry: &Entry,
    extension_colors: Option<&serde_json::Map<String, Value>>,
    nexus_colors: Option<&serde_json::Map<String, Value>>,
) -> u32 {
    color_sort_key_with_palette(entry, extension_colors, nexus_colors, "Nexus")
}

pub fn color_sort_key_with_palette(
    entry: &Entry,
    extension_colors: Option<&serde_json::Map<String, Value>>,
    nexus_colors: Option<&serde_json::Map<String, Value>>,
    theme: &str,
) -> u32 {
    let element = |key: &str| {
        lookup(nexus_colors, key)
            .filter(|v| hex_color(v).is_some())
            .or_else(|| crate::styles::theme_element_color(theme, key))
    };
    let classic = crate::styles::canonical_theme_name(theme) == "Classic";
    let back = if classic {
        element("NXBACK")
            .and_then(crate::styles::parse_color)
            .unwrap_or([250, 250, 251, 255])
    } else {
        [0, 0, 0, 255]
    };
    let tcolor = |value: Option<&str>| {
        value.and_then(hex_color).map(|(r, g, b)| {
            let [r, g, b, _] = if classic {
                crate::styles::classic_text_on([r, g, b, 255], back, 5.5)
            } else {
                [r, g, b, 255]
            };
            (u32::from(b) << 16) | (u32::from(g) << 8) | u32::from(r)
        })
    };
    if entry.is_dir {
        return tcolor(element("NXFOLDER")).unwrap_or(u32::MAX);
    }
    let Some(file) = tcolor(lookup(extension_colors, list_extension(&entry.name))) else {
        return u32::MAX;
    };
    if tcolor(element("NXFORE")) == Some(file) {
        u32::MAX
    } else {
        file
    }
}

/// Precomputed palette sort keys. First case-insensitive map match wins,
/// including invalid values, exactly like the legacy single-row lookup.
pub struct ColorSortPlan {
    folder: u32,
    extensions: HashMap<String, u32>,
}
impl ColorSortPlan {
    pub fn new(
        extension_colors: Option<&serde_json::Map<String, Value>>,
        nexus_colors: Option<&serde_json::Map<String, Value>>,
        theme: &str,
    ) -> Self {
        let element = |key: &str| {
            lookup(nexus_colors, key)
                .filter(|v| hex_color(v).is_some())
                .or_else(|| crate::styles::theme_element_color(theme, key))
        };
        let classic = crate::styles::canonical_theme_name(theme) == "Classic";
        let back = if classic {
            element("NXBACK")
                .and_then(crate::styles::parse_color)
                .unwrap_or([250, 250, 251, 255])
        } else {
            [0, 0, 0, 255]
        };
        let tcolor = |value: Option<&str>| {
            value.and_then(hex_color).map(|(r, g, b)| {
                let [r, g, b, _] = if classic {
                    crate::styles::classic_text_on([r, g, b, 255], back, 5.5)
                } else {
                    [r, g, b, 255]
                };
                (u32::from(b) << 16) | (u32::from(g) << 8) | u32::from(r)
            })
        };
        let fore = tcolor(element("NXFORE"));
        let mut extensions = HashMap::with_capacity(extension_colors.map_or(0, |m| m.len()));
        if let Some(map) = extension_colors {
            for (ext, value) in map {
                extensions
                    .entry(ext.to_ascii_lowercase())
                    .or_insert_with(|| {
                        tcolor(value.as_str())
                            .filter(|k| Some(*k) != fore)
                            .unwrap_or(u32::MAX)
                    });
            }
        }
        Self {
            folder: tcolor(element("NXFOLDER")).unwrap_or(u32::MAX),
            extensions,
        }
    }
    pub fn key(&self, entry: &Entry) -> u32 {
        if entry.is_dir {
            return self.folder;
        }
        let ext = list_extension(&entry.name);
        if ext.bytes().any(|b| b.is_ascii_uppercase()) {
            self.extensions
                .get(&ext.to_ascii_lowercase())
                .copied()
                .unwrap_or(u32::MAX)
        } else {
            self.extensions.get(ext).copied().unwrap_or(u32::MAX)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn batch1521_color_sort_index_matches_reference() {
        let mut colors = crate::settings::default_extension_palette("Nexus");
        colors.insert(".TXT".into(), Value::Null);
        colors.insert(".z".into(), Value::String("#C6C7C9".into()));
        colors.insert(".unknown".into(), Value::String("invalid".into()));
        let override_map = serde_json::from_value::<serde_json::Map<String, Value>>(
            serde_json::json!({"NXFORE":"ABCDEF","NXBACK":"101010","NXFOLDER":"334455"}),
        )
        .unwrap();
        for theme in crate::styles::THEMES {
            for map in [None, Some(&override_map)] {
                let plan = ColorSortPlan::new(Some(&colors), map, theme);
                for name in [
                    "foo.txt",
                    "foo.TXT",
                    "foo.TXt",
                    "foo.ZIP",
                    "foo.mp3",
                    "foo.unknown",
                    "foo.z",
                    "foo",
                    ".bashrc",
                    "a.\u{d55c}",
                    "foo.aBcD",
                ] {
                    for directory in [true, false] {
                        let e = entry(name, directory, 0, 0);
                        assert_eq!(
                            plan.key(&e),
                            color_sort_key_with_palette(&e, Some(&colors), map, theme),
                            "{theme} {name}"
                        );
                    }
                }
            }
        }
    }
    use std::{path::PathBuf, time::Duration};

    fn entry(name: &str, is_dir: bool, size: u64, attributes: u32) -> Entry {
        Entry {
            path: (PathBuf::from(name)).into(),
            name: name.into(),
            is_dir,
            size,
            modified: None,
            hidden: attributes & 2 != 0,
            attributes,
            drive: false,
        }
    }
    fn names(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|e| e.name.as_str()).collect()
    }
    fn options(folder: &str, file: &str, descending: bool) -> SortOptions {
        SortOptions {
            folder_mode: folder.into(),
            folder_descending: descending,
            file_mode: file.into(),
            file_descending: descending,
            logical: true,
        }
    }

    // Batch 73's pane ordering and allocation path, retained only as the
    // differential oracle. Use the same comparators to isolate partitioning.
    fn partitioned_pane_reference(
        entries: &mut Vec<Entry>,
        options: &SortOptions,
        color: &dyn Fn(&Entry) -> u32,
        group: &str,
        category: &str,
        descending: bool,
    ) {
        let (mut parents, rest): (Vec<_>, Vec<_>) = std::mem::take(entries)
            .into_iter()
            .partition(Entry::is_parent);
        let (mut folders, mut files): (Vec<_>, Vec<_>) = rest.into_iter().partition(|e| e.is_dir);
        let (mode, reverse) = effective_folder_sort(options);
        sort_group(&mut folders, mode, reverse, options.logical, color, false);
        sort_group(
            &mut files,
            &options.file_mode,
            options.file_descending,
            options.logical,
            color,
            true,
        );
        let mut rows = Vec::new();
        rows.extend(folders);
        rows.extend(files);
        sort_groups(&mut rows, group, category, descending);
        let (mut items, mut drives): (Vec<_>, Vec<_>) = rows.into_iter().partition(|e| !e.drive);
        drives.sort_by(|a, b| a.path.cmp(&b.path));
        items.append(&mut drives);
        parents.append(&mut items);
        *entries = parents;
    }

    fn assert_same_rows(expected: &[Entry], actual: &[Entry]) {
        assert_eq!(expected.len(), actual.len());
        for (a, b) in expected.iter().zip(actual) {
            assert_eq!(
                (
                    &a.path,
                    &a.name,
                    a.is_dir,
                    a.size,
                    a.modified,
                    a.hidden,
                    a.attributes,
                    a.drive
                ),
                (
                    &b.path,
                    &b.name,
                    b.is_dir,
                    b.size,
                    b.modified,
                    b.hidden,
                    b.attributes,
                    b.drive
                )
            );
        }
    }

    #[test]
    fn unsorted_pane_combined_buckets_match_legacy_with_equal_drive_paths() {
        let opts = options("None", "None", false);
        for seed in 0..64usize {
            let mut rows = (0..513)
                .map(|i| {
                    let n = (i * 7919 + seed * 71) % 513;
                    let mut e = entry(
                        &format!("item-{i}"),
                        n % 5 == 0,
                        i as u64,
                        match n % 3 {
                            0 => 0,
                            1 => FILE_ATTRIBUTE_PINNED,
                            _ => FILE_ATTRIBUTE_RECALL_ON_OPEN,
                        },
                    );
                    if n % 13 == 0 {
                        e = Entry::parent_item(PathBuf::from(format!("parent-{i}")), None);
                    } else if n % 7 == 0 {
                        e.drive = true;
                        e.path = PathBuf::from(format!("drive-{}", n % 3)).into();
                    }
                    e
                })
                .collect::<Vec<_>>();
            let mut expected = rows.clone();
            partitioned_pane_reference(&mut expected, &opts, &|_| 0, "None", "Auto", false);
            sort_pane_entries(&mut rows, &opts, &|_| 0, "None", "Auto", false);
            assert_same_rows(&expected, &rows);
        }
    }

    #[test]
    fn in_place_pane_sort_matches_batch73_partitioning() {
        let mut mixed: Vec<_> = (0..87)
            .map(|i| {
                let mut row = entry(
                    [
                        "a1.txt",
                        "a02.TXT",
                        "a1.txt",
                        "b10.zip",
                        ".hidden",
                        "noext",
                        "\u{ac00}\u{1f9ea}.txt",
                        "\u{00c5}3.zip",
                    ][i % 8],
                    i % 5 == 0,
                    (i % 7 * 1024) as u64,
                    [
                        0,
                        FILE_ATTRIBUTE_PINNED,
                        FILE_ATTRIBUTE_RECALL_ON_OPEN,
                        FILE_ATTRIBUTE_HIDDEN,
                    ][i % 4],
                );
                row.path = PathBuf::from(i.to_string()).into();
                row.modified = (i % 4 != 0).then_some(
                    SystemTime::UNIX_EPOCH + Duration::from_secs((i % 9) as u64 * 3_000_000),
                );
                row
            })
            .collect();
        let drive_path = PathBuf::from(r"Q:\");
        mixed.insert(7, Entry::parent_item(drive_path.clone(), None));
        mixed.insert(
            15,
            Entry {
                name: "Q:".into(),
                drive: true,
                ..Entry::parent_item(drive_path, None)
            },
        );
        mixed.push(Entry {
            name: "D:".into(),
            drive: true,
            ..Entry::parent_item(PathBuf::from(r"D:\"), None)
        });
        let files: Vec<_> = mixed.iter().filter(|e| !e.is_dir).cloned().collect();
        let folders: Vec<_> = mixed.iter().filter(|e| e.is_dir).cloned().collect();
        let mut ordered = mixed.clone();
        ordered.sort_by_key(|e| {
            (
                if e.is_parent() {
                    0
                } else if e.is_dir {
                    1
                } else {
                    2
                },
                e.drive,
            )
        });
        let color = |row: &Entry| (row.size % 3) as u32;
        for original in [Vec::new(), files, folders, mixed, ordered] {
            for mode in [
                "None",
                "Name",
                "Extension",
                "Size",
                "Modified",
                "Attributes",
                "Color",
            ] {
                for folder in ["Auto", "Name", "None"] {
                    for reverse in [false, true] {
                        for logical in [false, true] {
                            for group in ["None", "Extension", "Category", "Time", "Size"] {
                                let opts = SortOptions {
                                    logical,
                                    folder_descending: !reverse,
                                    ..options(folder, mode, reverse)
                                };
                                let category = if reverse { "Separate" } else { "Auto" };
                                let mut expected = original.clone();
                                let mut actual = original.clone();
                                let address = actual.as_ptr();
                                partitioned_pane_reference(
                                    &mut expected,
                                    &opts,
                                    &color,
                                    group,
                                    category,
                                    !reverse,
                                );
                                sort_pane_entries(
                                    &mut actual,
                                    &opts,
                                    &color,
                                    group,
                                    category,
                                    !reverse,
                                );
                                assert_same_rows(&expected, &actual);
                                let order = sort_pane_order(
                                    &original, &opts, &color, group, category, !reverse,
                                )
                                .unwrap();
                                let borrowed: Vec<_> = order
                                    .into_iter()
                                    .map(|i| original[i as usize].clone())
                                    .collect();
                                assert_same_rows(&expected, &borrowed);
                                assert_eq!(
                                    actual.as_ptr(),
                                    address,
                                    "entry buffer must stay allocated"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "explicit Release benchmark: 100,000 rows, paired in-place vs Batch 73 partitioning"]
    fn benchmark_in_place_pane_sort_100k() {
        use std::time::Instant;
        for mixed in [false, true] {
            let mut originals = Vec::with_capacity(100_003);
            originals.push(Entry::parent_item(PathBuf::from(r"D:\"), None));
            for i in 0..100_000 {
                let id = (i * 7919) % 100_000;
                let is_dir = mixed && id % 17 == 0;
                originals.push(entry(
                    &format!("file-{id:06}.txt"),
                    is_dir,
                    (id % 37) as u64,
                    0,
                ));
            }
            if mixed {
                originals.push(Entry {
                    name: "D:".into(),
                    drive: true,
                    ..Entry::parent_item(PathBuf::from(r"D:\"), None)
                });
            }
            for mode in ["None", "Name"] {
                let opts = options("Auto", mode, false);
                let mut old = Vec::new();
                let mut new = Vec::new();
                for i in 0..23 {
                    let (mut expected, mut actual) = (originals.clone(), originals.clone());
                    let baseline = |rows: &mut Vec<Entry>| {
                        let start = Instant::now();
                        partitioned_pane_reference(rows, &opts, &|_| 0, "None", "Auto", false);
                        start.elapsed().as_secs_f64() * 1_000.0
                    };
                    let improved = |rows: &mut Vec<Entry>| {
                        let start = Instant::now();
                        sort_pane_entries(rows, &opts, &|_| 0, "None", "Auto", false);
                        start.elapsed().as_secs_f64() * 1_000.0
                    };
                    let (a, b) = if i % 2 == 0 {
                        (baseline(&mut expected), improved(&mut actual))
                    } else {
                        let b = improved(&mut actual);
                        (baseline(&mut expected), b)
                    };
                    assert_same_rows(&expected, &actual);
                    if i >= 3 {
                        old.push(a);
                        new.push(b);
                    }
                }
                eprintln!("PANE100K mixed={mixed} mode={mode} old_ms={old:?} new_ms={new:?}");
            }
        }
    }

    // Stage 5 comparator and gather path; baseline for stability and benchmark comparisons.
    fn previous_sort_group(
        list: &mut Vec<Entry>,
        mode: &str,
        descending: bool,
        logical: bool,
        color: &dyn Fn(&Entry) -> u32,
        priority: bool,
    ) {
        if mode == "None" {
            // Even unsorted files keep priority buckets, but no comparison
            // requires UTF-16 filename/extension buffers or an index permutation.
            if priority {
                list.sort_by_key(priority_rank);
            }
            return;
        }
        struct Key {
            base: Vec<u16>,
            ext: Vec<u16>,
            color: u32,
            rank: u8,
        }
        let keys: Vec<Key> = list
            .iter()
            .map(|e| Key {
                base: wide(sort_base(e)),
                ext: wide(sort_extension(e)),
                color: if mode == "Color" { color(e) } else { 0 },
                rank: if priority { priority_rank(e) } else { 0 },
            })
            .collect();
        let mut order: Vec<usize> = (0..list.len()).collect();
        order.sort_by(|&i, &j| {
            let (a, b, ka, kb) = (&list[i], &list[j], &keys[i], &keys[j]);
            let base = || compare_wide(&ka.base, &kb.base, logical);
            let ext = || compare_wide(&ka.ext, &kb.ext, false);
            let by_mode = match mode {
                "None" => Ordering::Equal,
                "Extension" => ext().then_with(base),
                "Size" => a.size.cmp(&b.size).then_with(base).then_with(ext),
                // Original file comparer FUN_007d307c: base name (+4, StrCmpLogicalW or lstrcmpiW) breaks time and attribute ties before the
                // extension (+8, lstrcmpiW); color ties compare the extension first. Previously time and attribute ties used the extension first.
                "Modified" => a.modified.cmp(&b.modified).then_with(base).then_with(ext),
                "Attributes" => a
                    .attributes
                    .cmp(&b.attributes)
                    .then_with(base)
                    .then_with(ext),
                "Color" => ka.color.cmp(&kb.color).then_with(ext).then_with(base),
                _ => base().then_with(ext),
            };
            ka.rank.cmp(&kb.rank).then(if descending {
                by_mode.reverse()
            } else {
                by_mode
            })
        });
        let mut taken: Vec<Option<Entry>> = std::mem::take(list).into_iter().map(Some).collect();
        *list = order.into_iter().filter_map(|i| taken[i].take()).collect();
    }

    #[test]
    fn compact_and_wide_sort_offsets_preserve_all_native_orders() {
        assert_eq!(std::mem::size_of::<SortWordKey<u32>>(), 16);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<SortWordKey<usize>>(), 24);
        let names = [
            "a1.txt",
            "A01.txt",
            "a10.TXT",
            "a02.txt",
            ".hidden",
            "noext",
            "\u{ac00}\u{1f9ea}.zip",
            "\u{00c5}.txt",
            "file-\u{1f4c1}",
            "a1.txt",
        ];
        let mut initial: Vec<_> = (0..4613)
            .map(|i| {
                let mut e = entry(
                    names[(i * 37 + 11) % names.len()],
                    i % 17 == 0,
                    (i % 11) as u64,
                    [
                        0,
                        FILE_ATTRIBUTE_PINNED,
                        FILE_ATTRIBUTE_RECALL_ON_OPEN,
                        FILE_ATTRIBUTE_HIDDEN,
                    ][i % 4],
                );
                e.path = PathBuf::from(format!("unique-{i}")).into();
                e.modified = (i % 5 != 0)
                    .then_some(SystemTime::UNIX_EPOCH + Duration::from_secs((i % 7) as u64));
                e
            })
            .collect();
        // Stable ties must retain paths even when all other values match.
        initial.reverse();
        let cap = initial.iter().map(|e| e.name.len() + 2).sum();
        let color = |e: &Entry| e.attributes % 19;
        for mode in [
            "Name",
            "Extension",
            "Size",
            "Modified",
            "Attributes",
            "Color",
        ] {
            for descending in [false, true] {
                for logical in [false, true] {
                    for priority in [false, true] {
                        let mut compact = initial.clone();
                        let mut wide = initial.clone();
                        sort_group_words::<u32>(
                            &mut compact,
                            mode,
                            descending,
                            logical,
                            &color,
                            priority,
                            cap,
                        );
                        sort_group_words::<usize>(
                            &mut wide, mode, descending, logical, &color, priority, cap,
                        );
                        assert_same_rows(&compact, &wide);
                    }
                }
            }
        }
    }
    #[test]
    fn streamed_name_order_matches_pooled_native_comparator() {
        let names = [
            "a1.txt",
            "a01.TXT",
            "A1.txt",
            "a10.txt",
            ".hidden",
            "noext",
            "\u{ac00}\u{1f9ea}.txt",
            "\u{00c5}.zip",
            "a1.txt",
        ];
        let fixture: Vec<_> = (0..5137)
            .map(|i| {
                let mut e = entry(
                    names[(i * 13) % names.len()],
                    i % 17 == 0,
                    0,
                    [0, FILE_ATTRIBUTE_PINNED, FILE_ATTRIBUTE_RECALL_ON_OPEN][i % 3],
                );
                e.path = PathBuf::from(format!("unique-{i}")).into();
                e
            })
            .collect();
        for descending in [false, true] {
            for logical in [false, true] {
                for priority in [false, true] {
                    let mut ordered = fixture.clone();
                    let capacity = ordered.iter().map(|e| e.name.len() + 2).sum();
                    sort_group_words::<u32>(
                        &mut ordered,
                        "Name",
                        descending,
                        logical,
                        &|_| 0,
                        priority,
                        capacity,
                    );
                    assert!(streamed_name_order(&ordered, descending, logical, priority));
                    // Swap two non-equivalent rows near the end, not stable ties.
                    let different = (0..ordered.len() - 1)
                        .rev()
                        .find(|&i| {
                            !streamed_name_order(
                                &[ordered[i + 1].clone(), ordered[i].clone()],
                                descending,
                                logical,
                                priority,
                            )
                        })
                        .unwrap();
                    ordered.swap(different, different + 1);
                    assert!(!streamed_name_order(
                        &ordered, descending, logical, priority
                    ));
                }
            }
        }
        let mut large: Vec<_> = (0..70_000)
            .map(|i| entry(&format!("file-{i:07}.txt"), false, 0, 0))
            .collect();
        assert!(streamed_name_order(&large, false, true, true));
        large.swap(69_997, 69_998);
        assert!(!streamed_name_order(&large, false, true, true));
        let mut reference = large.clone();
        let cap = reference.iter().map(|e| e.name.len() + 2).sum();
        sort_group_words::<u32>(&mut reference, "Name", false, true, &|_| 0, true, cap);
        sort_group(&mut large, "Name", false, true, &|_| 0, true);
        assert_same_rows(&large, &reference);
    }

    #[test]
    fn metadata_tie_fast_path_matches_pooled_native_sort() {
        let names = [
            "a1.txt", "a01.TXT", "a10.txt", "A2.zip", "noext", "folder", "a1.txt",
        ];
        let fixture: Vec<_> = (0..4200)
            .map(|i| {
                let mut e = entry(
                    names[(i * 13) % names.len()],
                    false,
                    (i % 3) as u64,
                    [0, FILE_ATTRIBUTE_PINNED, FILE_ATTRIBUTE_RECALL_ON_OPEN][i % 3],
                );
                e.path = PathBuf::from(format!("tie-{i}")).into();
                e
            })
            .collect();
        for mode in ["Size", "Modified", "Attributes"] {
            for descending in [false, true] {
                for logical in [false, true] {
                    for priority in [false, true] {
                        let mut expected = fixture.clone();
                        let capacity = expected.iter().map(|e| e.name.len() + 2).sum();
                        sort_group_words::<u32>(
                            &mut expected,
                            mode,
                            descending,
                            logical,
                            &|_| 0,
                            priority,
                            capacity,
                        );
                        assert!(ordered_metadata_with_ties(
                            &expected, mode, descending, logical, priority
                        ));
                        let mut actual = expected.clone();
                        sort_group(&mut actual, mode, descending, logical, &|_| 0, priority);
                        assert_same_rows(&actual, &expected);
                        actual.reverse();
                        assert!(!ordered_metadata_with_ties(
                            &actual, mode, descending, logical, priority
                        ));
                    }
                }
            }
        }
    }

    #[test]
    fn sparse_numeric_sort_preserves_native_ties_and_dense_fallback() {
        let names = [
            "a1.txt",
            "a01.TXT",
            "a1.txt",
            "A2.zip",
            "noext",
            "folder",
            "\u{ac00}.txt",
        ];
        let fixture: Vec<_> = (0..8192usize)
            .map(|i| {
                let value = if i % 37 == 0 {
                    (i + 1) * 7919 % 8191
                } else {
                    i * 7919 % 8191
                };
                let mut e = entry(
                    names[i % names.len()],
                    false,
                    value as u64,
                    [0, FILE_ATTRIBUTE_PINNED, FILE_ATTRIBUTE_RECALL_ON_OPEN][i % 3],
                );
                e.path = PathBuf::from(format!("unique-{i}")).into();
                e.modified = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(value as u64));
                e
            })
            .collect();
        for mode in ["Size", "Modified"] {
            for descending in [false, true] {
                for logical in [false, true] {
                    for priority in [false, true] {
                        let mut expected = fixture.clone();
                        let cap = expected.iter().map(|e| e.name.len() + 2).sum();
                        sort_group_words::<u32>(
                            &mut expected,
                            mode,
                            descending,
                            logical,
                            &|_| 0,
                            priority,
                            cap,
                        );
                        let mut actual = fixture.clone();
                        assert!(sparse_metadata_sort(
                            &mut actual,
                            mode,
                            descending,
                            logical,
                            priority
                        ));
                        assert_same_rows(&actual, &expected);
                    }
                }
            }
        }
        let mut dense = fixture.clone();
        for row in &mut dense {
            row.size = 1;
            row.modified = None;
        }
        let expected = dense.clone();
        assert!(!sparse_metadata_sort(
            &mut dense, "Size", false, true, false
        ));
        assert_same_rows(&dense, &expected);
        // A diverse sample can miss dense ties. The exact post-sort
        // guard must reject them without changing the original order.
        for i in 0..64 {
            let at = i * (dense.len() - 1) / 63;
            dense[at].size = (i + 2) as u64;
        }
        let expected = dense.clone();
        assert!(!sparse_metadata_sort(
            &mut dense, "Size", false, true, false
        ));
        assert_same_rows(&dense, &expected);
    }

    #[test]
    #[ignore = "explicit controlled numeric sort comparison"]
    fn benchmark_sparse_numeric_sort_100k() {
        let originals: Vec<_> = (0..100_000usize)
            .map(|i| {
                let mut row = entry(
                    &format!("\u{ac00}-file-{:07}.txt", i),
                    false,
                    ((i * 7919) % 100_003) as u64,
                    0,
                );
                row.modified = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(row.size));
                row
            })
            .collect();
        let mut old = Vec::new();
        let mut new = Vec::new();
        for round in 0..5 {
            for optimized in [round % 2 == 0, round % 2 != 0] {
                let mut rows = originals.clone();
                let start = std::time::Instant::now();
                if optimized {
                    assert!(sparse_metadata_sort(&mut rows, "Size", false, true, true));
                } else {
                    let capacity = rows.iter().map(|e| e.name.len() + 2).sum();
                    sort_group_words::<u32>(&mut rows, "Size", false, true, &|_| 0, true, capacity);
                }
                let ms = start.elapsed().as_secs_f64() * 1000.;
                assert!(rows.windows(2).all(|w| w[0].size <= w[1].size));
                if optimized {
                    new.push(ms);
                } else {
                    old.push(ms);
                }
            }
        }
        old.sort_by(f64::total_cmp);
        new.sort_by(f64::total_cmp);
        eprintln!(
            "NDR_SPARSE_SORT rows=100000 old_ms={:.3} new_ms={:.3}",
            old[2], new[2]
        );
    }

    #[test]
    fn metadata_order_fast_path_handles_ties_and_rejects_inversions() {
        let mut rows: Vec<_> = (0..8192u64)
            .map(|i| Entry {
                path: (PathBuf::from(format!("file-{i:05}.txt"))).into(),
                name: format!("file-{i:05}.txt"),
                is_dir: false,
                size: i,
                modified: None,
                hidden: false,
                attributes: 0,
                drive: false,
            })
            .collect();
        for mode in ["Size", "Modified", "Attributes"] {
            assert!(ordered_metadata_with_ties(&rows, mode, false, true, true));
        }
        assert!(!ordered_metadata_with_ties(&rows, "Size", true, true, true));
        rows.reverse();
        assert!(ordered_metadata_with_ties(&rows, "Size", true, true, true));
        let cap = rows.iter().map(|e| e.name.len() + 2).sum();
        let mut reference = rows.clone();
        sort_group_words::<u32>(&mut reference, "Size", true, true, &|_| 0, true, cap);
        sort_group(&mut rows, "Size", true, true, &|_| 0, true);
        assert_same_rows(&rows, &reference);
        rows[1].size = rows[0].size;
        assert!(ordered_metadata_with_ties(&rows, "Size", true, true, true));
        let name = std::mem::replace(&mut rows[1].name, "zz.txt".into());
        assert!(!ordered_metadata_with_ties(&rows, "Size", true, true, true));
        rows[1].name = name;
        rows[1].size = rows[0].size + 1;
        assert!(!ordered_metadata_with_ties(&rows, "Size", true, true, true));
    }
    #[test]
    fn pooled_sort_preserves_stable_ties_and_windows_order() {
        let mut original: Vec<_> = (0..137)
            .map(|i| {
                let name = [
                    "a1.txt",
                    "a02.TXT",
                    "A2.txt",
                    "b6.txt",
                    "b10.txt",
                    ".hidden",
                    "noext",
                    "\u{ac00}\u{1f9ea}.txt",
                    "\u{00c5}3.zip",
                    "a1.txt",
                ][i % 10];
                let mut row = entry(
                    name,
                    i % 5 == 0,
                    (i % 3) as u64,
                    [
                        0,
                        FILE_ATTRIBUTE_PINNED,
                        FILE_ATTRIBUTE_RECALL_ON_OPEN,
                        FILE_ATTRIBUTE_HIDDEN,
                    ][i % 4],
                );
                // Unique path detects a reordering of even exactly equal sort keys.
                row.path = PathBuf::from(i.to_string()).into();
                row.modified = (i % 4 != 0)
                    .then_some(SystemTime::UNIX_EPOCH + Duration::from_secs((i % 7) as u64));
                row
            })
            .collect();
        original.rotate_right(29);
        let color = |entry: &Entry| (entry.size % 2) as u32;
        for mode in [
            "None",
            "Name",
            "Extension",
            "Size",
            "Modified",
            "Attributes",
            "Color",
        ] {
            for descending in [false, true] {
                for logical in [false, true] {
                    for priority in [false, true] {
                        let mut expected: Vec<_> = original
                            .iter()
                            .filter(|e| e.is_dir != priority)
                            .cloned()
                            .collect();
                        let mut actual = expected.clone();
                        previous_sort_group(
                            &mut expected,
                            mode,
                            descending,
                            logical,
                            &color,
                            priority,
                        );
                        sort_group(&mut actual, mode, descending, logical, &color, priority);
                        assert!(
                            actual
                                .iter()
                                .map(|e| &e.path)
                                .eq(expected.iter().map(|e| &e.path)),
                            "mode={mode}, descending={descending}, logical={logical}, priority={priority}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "run explicitly for performance measurements, not CI"]
    fn benchmark_pooled_sort_20k_entries() {
        use std::time::Instant;

        let originals: Vec<_> = (0..20_000usize)
            .map(|i| {
                let name = format!(
                    "file-{:05}{}",
                    (i * 17077) % 20_000,
                    [".txt", ".txt", ".zip", ".mp3", ".png"][i % 5]
                );
                entry(
                    &name,
                    false,
                    (i % 45) as u64,
                    if i % 191 == 0 {
                        FILE_ATTRIBUTE_PINNED
                    } else if i % 211 == 0 {
                        FILE_ATTRIBUTE_RECALL_ON_OPEN
                    } else {
                        0
                    },
                )
            })
            .collect();
        for mode in ["Name", "Extension", "Size"] {
            let (mut old, mut new) = (Vec::new(), Vec::new());
            for iteration in 0..13 {
                let (mut before, mut after) = (originals.clone(), originals.clone());
                let measure_old = |list| {
                    let start = Instant::now();
                    previous_sort_group(list, mode, false, true, &|_| 0, true);
                    start.elapsed()
                };
                let measure_new = |list| {
                    let start = Instant::now();
                    sort_group(list, mode, false, true, &|_| 0, true);
                    start.elapsed()
                };
                let (a, b) = if iteration % 2 == 0 {
                    (measure_old(&mut before), measure_new(&mut after))
                } else {
                    let b = measure_new(&mut after);
                    (measure_old(&mut before), b)
                };
                assert!(
                    before
                        .iter()
                        .map(|e| &e.path)
                        .eq(after.iter().map(|e| &e.path))
                );
                if iteration != 0 {
                    old.push(a);
                    new.push(b);
                }
            }
            old.sort_unstable();
            new.sort_unstable();
            let (a, b) = (old[old.len() / 2], new[new.len() / 2]);
            eprintln!(
                "{mode} 20k: previous={a:?}, pooled={b:?}, speedup={:.2}x",
                a.as_secs_f64() / b.as_secs_f64()
            );
        }
    }

    /// Original FUN_007d3350 with foldersort 0: folders follow a time or attribute sort and its descending flag; extension, size and color
    /// sorts keep the folders in name order.
    #[test]
    fn auto_folder_sort_follows_the_file_sort() {
        let at = |name: &str, secs: u64| Entry {
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)),
            ..entry(name, true, 0, 0x10)
        };
        let folders = || vec![at("Languages", 30), at("Skins", 10), at("Tools", 20)];
        let auto = |file: &str, descending: bool| {
            let mut list = folders();
            let options = SortOptions {
                folder_mode: "Auto".into(),
                folder_descending: false,
                file_mode: file.into(),
                file_descending: descending,
                logical: true,
            };
            sort_entries(&mut list, &options, &|_| 0);
            list.into_iter().map(|e| e.name).collect::<Vec<_>>()
        };
        assert_eq!(auto("Modified", false), ["Skins", "Tools", "Languages"]);
        assert_eq!(auto("Modified", true), ["Languages", "Tools", "Skins"]);
        assert_eq!(auto("Size", false), ["Languages", "Skins", "Tools"]);
        assert_eq!(auto("Extension", true), ["Tools", "Skins", "Languages"]);
        assert_eq!(auto("None", false), ["Languages", "Skins", "Tools"]);
        assert_eq!(
            effective_folder_sort(&options("Name", "Modified", false)),
            ("Name", false)
        );
        // FUN_007d307c: equal times fall back to the base name, then the extension.
        let same = |name: &str| Entry {
            modified: Some(SystemTime::UNIX_EPOCH),
            ..entry(name, false, 0, 0x20)
        };
        let mut files = vec![same("b.aaa"), same("a.zzz"), same("a.bbb")];
        sort_entries(&mut files, &options("Auto", "Modified", false), &|_| 0);
        assert_eq!(names(&files), ["a.bbb", "a.zzz", "b.aaa"]);
    }

    #[test]
    fn column_texts_follow_listlocal() {
        assert_eq!(attribute_text(0x21), "R--A");
        assert_eq!(attribute_text(0x6), "-HS-");
        assert_eq!(type_name("report.pdf", false, true), "PDF 파일");
        assert_eq!(type_name("README", false, true), "파일");
        assert_eq!(type_name("folder.v1", true, false), "Folder");
        assert_eq!(type_name("a.tar.GZ", false, false), "GZ File");
        let now = SystemTime::now();
        assert_eq!(date_text(None, "yyyy-MM-dd", "HH:mm", false, true, now), "");
        // Original DateToStr: calendar day difference 0/1/2-30 -> TODAY/YESTERDAY/DATEAGE, followed by the time. From 31 days and future dates the date format.
        let clock = |t: SystemTime| {
            chrono::DateTime::<chrono::Local>::from(t)
                .format("%H:%M")
                .to_string()
        };
        let midday = chrono::Local::now()
            .date_naive()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_local_timezone(chrono::Local)
            .unwrap();
        let noon: SystemTime = midday.into();
        assert_eq!(
            date_text(
                Some(noon - Duration::from_secs(60)),
                "yyyy-MM-dd",
                "HH:mm",
                true,
                true,
                noon
            ),
            "오늘 11:59"
        );
        assert_eq!(
            date_text(
                Some(noon - Duration::from_secs(86_400)),
                "yyyy-MM-dd",
                "HH:mm",
                true,
                false,
                noon
            ),
            "Yesterday 12:00"
        );
        let five = noon - Duration::from_secs(5 * 86_400);
        assert_eq!(
            date_text(Some(five), "yyyy-MM-dd", "HH:mm", true, true, noon),
            format!("5일 전 {}", clock(five))
        );
        assert_eq!(
            age_date_text(
                Some(five),
                "yyyy-MM-dd",
                "HH:mm",
                ["T", "Y", "%d ago"],
                noon
            ),
            format!("5 ago {}", clock(five))
        );
        // List cell: U+00A0 between date text (including date ages with spaces) and time text (drawn separately at the cell left and right).
        assert_eq!(
            list_date_text(
                Some(five),
                "yyyy-MM-dd",
                "HH:mm",
                Some(["T", "Y", "%d days ago"]),
                noon
            ),
            format!("5 days ago\u{a0}{}", clock(five))
        );
        assert_eq!(list_date_text(None, "yyyy-MM-dd", "HH:mm", None, noon), "");
        let local = chrono::DateTime::<chrono::Local>::from(five);
        assert_eq!(
            list_date_text(Some(five), "yyyy-MM-dd", "HH:mm", None, noon),
            format!("{}\u{a0}{}", local.format("%Y-%m-%d"), clock(five))
        );
        let old = noon - Duration::from_secs(31 * 86_400);
        let expected = chrono::DateTime::<chrono::Local>::from(old)
            .format("%Y-%m-%d %H:%M")
            .to_string();
        assert_eq!(
            date_text(Some(old), "yyyy-MM-dd", "HH:mm", true, true, noon),
            expected,
            "31 days or more: the formats"
        );
        let future = noon + Duration::from_secs(2 * 86_400);
        let expected = chrono::DateTime::<chrono::Local>::from(future)
            .format("%Y-%m-%d %H:%M")
            .to_string();
        assert_eq!(
            date_text(Some(future), "yyyy-MM-dd", "HH:mm", true, true, noon),
            expected,
            "a future date: the formats"
        );
        let (date_sep, time_sep) = date_separators();
        let local = chrono::DateTime::<chrono::Local>::from(old);
        let expected = format!(
            "{}{date_sep}{}{date_sep}{} {}{time_sep}{}{time_sep}{}",
            local.format("%y"),
            local.format("%m"),
            local.format("%d"),
            local.format("%H"),
            local.format("%M"),
            local.format("%S")
        );
        assert_eq!(
            date_text(Some(old), "yy/MM/dd", "HH:mm:ss", false, true, now),
            expected,
            "'/' and ':' are the culture separators"
        );
        let expected = format!(
            "{}/{} {}",
            local.format("%Y"),
            local.format("%m"),
            local.format("%Hh")
        );
        assert_eq!(
            date_text(Some(old), "yyyy'/'MM", "HH\\h", false, true, now),
            expected,
            "quoted and escaped literals"
        );
    }

    #[test]
    fn cached_date_time_formats_match_uncached_windows_output() {
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_706_000_000);
        let formats = [
            ("yyyy-MM-dd", true),
            ("yy/MM/dd", true),
            ("HH:mm", false),
            ("HH:mm:ss", false),
        ];
        for offset in [0, 1, 61, 3600, 86_400, 86_401, 2_592_000] {
            let time = base + Duration::from_secs(offset);
            let local = chrono::DateTime::<chrono::Local>::from(time);
            let st = systemtime_of(&local);
            for (format, date) in formats {
                let picture = wide(&dotnet_to_picture(format));
                let native = win32_format_with(&st, &picture, date).unwrap();
                assert_eq!(
                    win32_format_st(&st, format, date).as_deref(),
                    Some(native.as_str())
                );
                assert_eq!(
                    win32_format_st(&st, format, date).as_deref(),
                    Some(native.as_str()),
                    "cached second lookup must match Windows for {format}"
                );
            }
        }
    }

    #[test]
    fn sorting_follows_sortpaneitems() {
        let mut list = vec![
            entry("b10.txt", false, 5, 0x20),
            entry("B2.txt", false, 9, 0x20),
            entry("zeta", true, 0, 0x10),
            entry("a.doc", false, 1, 0x20),
            entry("Alpha", true, 0, 0x10),
            entry("pinned.txt", false, 1, 0x20 | FILE_ATTRIBUTE_PINNED),
            entry("cloud.txt", false, 1, 0x20 | FILE_ATTRIBUTE_RECALL_ON_OPEN),
        ];
        let none = |_: &Entry| u32::MAX;
        sort_entries(&mut list, &options("Name", "Name", false), &none);
        assert_eq!(
            names(&list),
            [
                "Alpha",
                "zeta",
                "pinned.txt",
                "a.doc",
                "B2.txt",
                "b10.txt",
                "cloud.txt"
            ],
            "folders, then pinned, normal (logical), recall"
        );
        sort_entries(&mut list, &options("Name", "Size", true), &none);
        assert_eq!(
            names(&list),
            [
                "zeta",
                "Alpha",
                "pinned.txt",
                "B2.txt",
                "b10.txt",
                "a.doc",
                "cloud.txt"
            ],
            "descending keeps the priority rank ascending"
        );
        sort_entries(&mut list, &options("Name", "Extension", false), &none);
        assert_eq!(
            names(&list),
            [
                "Alpha",
                "zeta",
                "pinned.txt",
                "a.doc",
                "B2.txt",
                "b10.txt",
                "cloud.txt"
            ]
        );
        let mut plain = vec![entry("x2", false, 0, 0), entry("x10", false, 0, 0)];
        sort_entries(
            &mut plain,
            &SortOptions {
                logical: false,
                ..options("Name", "Name", false)
            },
            &none,
        );
        assert_eq!(
            names(&plain),
            ["x10", "x2"],
            "without logical sort: culture text order"
        );
        let mut original = vec![entry("c", false, 0, 0), entry("a", false, 0, 0)];
        sort_entries(&mut original, &options("None", "None", false), &none);
        assert_eq!(names(&original), ["c", "a"], "None keeps the listing order");
    }

    #[test]
    fn unsorted_files_preserve_received_order_within_priority_buckets() {
        let mut list = vec![
            entry("normal-first", false, 0, 0),
            entry("cloud-first", false, 0, FILE_ATTRIBUTE_RECALL_ON_OPEN),
            entry("pinned-first", false, 0, FILE_ATTRIBUTE_PINNED),
            entry("normal-second", false, 0, 0),
            entry("pinned-second", false, 0, FILE_ATTRIBUTE_PINNED),
            entry("cloud-second", false, 0, FILE_ATTRIBUTE_RECALL_ON_OPEN),
        ];
        sort_entries(&mut list, &options("None", "None", true), &|_| 0);
        assert_eq!(
            names(&list),
            [
                "pinned-first",
                "pinned-second",
                "normal-first",
                "normal-second",
                "cloud-first",
                "cloud-second",
            ],
            "None sorts by priority only, preserving input order within each bucket"
        );
    }

    /// Pre-optimization reference: converts group names to UTF-16 on each
    /// comparison. Keep it in tests to catch locale/tie-order regressions.
    fn legacy_group_sort(
        entries: &mut Vec<Entry>,
        mode: &str,
        folder_mode: &str,
        descending: bool,
    ) {
        if mode == "None" {
            return;
        }
        let mut keyed: Vec<_> = std::mem::take(entries)
            .into_iter()
            .map(|e| (group_key(&e, mode, folder_mode), e))
            .collect();
        keyed.sort_by(|(a, _), (b, _)| {
            group_rank(a).cmp(&group_rank(b)).then_with(|| {
                let order = compare_text(a, b, false);
                if descending { order.reverse() } else { order }
            })
        });
        entries.extend(keyed.into_iter().map(|(_, e)| e));
    }

    #[test]
    fn category_index_matches_legacy_table_for_every_extension() {
        for extension in GROUP_CATEGORIES
            .iter()
            .flat_map(|(_, extensions)| extensions.iter().copied())
            .chain([".none", ".TS", "", ".unknown"])
        {
            let lower = extension.to_ascii_lowercase();
            let expected = GROUP_CATEGORIES
                .iter()
                .rev()
                .find(|(_, list)| list.contains(&lower.as_str()))
                .map_or("Other", |(name, _)| *name);
            assert_eq!(group_category(extension), expected);
            assert_eq!(group_category(&extension.to_ascii_uppercase()), expected);
        }
        assert_eq!(group_category(".ts"), "Code");
    }

    #[test]
    fn time_groups_match_reference_with_repeats_and_bounded_cache_overflow() {
        let originals: Vec<_> = (0..6000)
            .map(|i| {
                let mut e = entry(&format!("file-{i}"), i % 251 == 0, i as u64, 0);
                e.modified = if i % 9 == 0 {
                    None
                } else {
                    Some(
                        SystemTime::UNIX_EPOCH
                            + Duration::from_secs(if i % 7 == 0 { 42 } else { i as u64 * 86411 }),
                    )
                };
                e
            })
            .collect();
        for descending in [false, true] {
            let mut expected = originals.clone();
            let mut actual = originals.clone();
            legacy_group_sort(&mut expected, "Time", "Auto", descending);
            sort_groups(&mut actual, "Time", "Auto", descending);
            assert_eq!(names(&actual), names(&expected));
        }
    }

    #[test]
    #[ignore = "explicit category lookup benchmark"]
    fn batch510_category_index_benchmark() {
        let extensions: Vec<_> = GROUP_CATEGORIES
            .iter()
            .flat_map(|(_, extensions)| extensions.iter().copied())
            .chain([".unknown", ".zzz", ".TS"])
            .collect();
        let mut old = Vec::new();
        let mut new = Vec::new();
        for round in 0..5 {
            for indexed in [round % 2 == 0, round % 2 != 0] {
                let started = std::time::Instant::now();
                for i in 0..200_000 {
                    let extension = std::hint::black_box(extensions[i % extensions.len()]);
                    let result = if indexed {
                        group_category(extension)
                    } else {
                        let lower: Cow<'_, str> =
                            if extension.bytes().any(|b| b.is_ascii_uppercase()) {
                                Cow::Owned(extension.to_ascii_lowercase())
                            } else {
                                Cow::Borrowed(extension)
                            };
                        GROUP_CATEGORIES
                            .iter()
                            .rev()
                            .find(|(_, list)| list.contains(&lower.as_ref()))
                            .map_or("Other", |(name, _)| *name)
                    };
                    std::hint::black_box(result);
                }
                if indexed {
                    new.push(started.elapsed().as_secs_f64() * 1000.0)
                } else {
                    old.push(started.elapsed().as_secs_f64() * 1000.0)
                }
            }
        }
        old.sort_by(f64::total_cmp);
        new.sort_by(f64::total_cmp);
        eprintln!(
            "BATCH510_CATEGORY 200k legacy_ms={:.3} indexed_ms={:.3}",
            old[2], new[2]
        );
    }

    #[test]
    fn ranked_group_sort_matches_reference_across_modes() {
        let extensions = [
            ".zip",
            ".ZIP",
            ".txt",
            ".png",
            ".mp3",
            ".ts",
            ".exe",
            ".unknown",
            "",
            ".é",
            ".e\u{301}",
        ];
        let originals: Vec<_> = (0..3072usize)
            .map(|i| {
                let is_dir = i % 17 == 0;
                let name = if is_dir {
                    format!("folder-{:04}", (i * 7) % 1200)
                } else {
                    format!(
                        "{i:04}-{}{}",
                        if i % 3 == 0 { "가나다" } else { "AbC" },
                        extensions[i % extensions.len()]
                    )
                };
                Entry {
                    modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs((i * 1739) as u64)),
                    ..entry(&name, is_dir, ((i * 7727) % 1_300_000_000) as u64, 0)
                }
            })
            .collect();
        for mode in ["None", "Extension", "Size", "Time", "Category"] {
            for folder_mode in ["Auto", "Category"] {
                for descending in [false, true] {
                    let mut expected = originals.clone();
                    let mut actual = originals.clone();
                    legacy_group_sort(&mut expected, mode, folder_mode, descending);
                    sort_groups(&mut actual, mode, folder_mode, descending);
                    assert_eq!(
                        names(&actual),
                        names(&expected),
                        "mode={mode}, folder_mode={folder_mode}, descending={descending}"
                    );
                }
            }
        }
    }

    fn previous_group_sort(
        entries: &mut Vec<Entry>,
        mode: &str,
        folder_category_mode: &str,
        descending: bool,
    ) {
        if mode == "None" {
            return;
        }
        // Windows CompareStringW expects UTF-16. Convert each group key once;
        // previously every comparison allocated two fresh UTF-16 buffers (about
        // O(n log n) heap allocations for a large grouped directory).
        let mut keyed: Vec<(u8, Vec<u16>, Entry)> = std::mem::take(entries)
            .into_iter()
            .map(|e| {
                let name = group_key(&e, mode, folder_category_mode);
                (group_rank(&name), wide(&name), e)
            })
            .collect();
        keyed.sort_by(|(rank_a, ka, _), (rank_b, kb, _)| {
            rank_a.cmp(rank_b).then_with(|| {
                let order = compare_wide(ka, kb, false);
                if descending { order.reverse() } else { order }
            })
        });
        entries.extend(keyed.into_iter().map(|(_, _, e)| e));
    }

    #[test]
    #[ignore = "run explicitly for performance measurements, not CI"]
    fn benchmark_group_sort_20k_entries() {
        let originals: Vec<_> = (0..20_000usize)
            .map(|i| {
                let name = format!(
                    "file-{i:05}{}",
                    [".zip", ".ts", ".txt", ".mp3", ".png"][i % 5]
                );
                entry(&name, i % 17 == 0, (i * 12477) as u64, 0)
            })
            .collect();
        for mode in ["Extension", "Category", "Size"] {
            let mut previous_times = Vec::new();
            let mut optimized_times = Vec::new();
            for round in 0..9 {
                let mut before = originals.clone();
                let mut after = originals.clone();
                let start = std::time::Instant::now;
                let mut old = || {
                    let at = start();
                    previous_group_sort(&mut before, mode, "Auto", false);
                    previous_times.push(at.elapsed());
                };
                let mut new = || {
                    let at = start();
                    sort_groups(&mut after, mode, "Auto", false);
                    optimized_times.push(at.elapsed());
                };
                if round % 2 == 0 {
                    old();
                    new();
                } else {
                    new();
                    old();
                }
                assert_eq!(names(&before), names(&after));
            }
            previous_times.sort_unstable();
            optimized_times.sort_unstable();
            let (old, new) = (previous_times[4], optimized_times[4]);
            eprintln!(
                "Group sort 20k {mode}: previous={old:?}, optimized={new:?}, speedup={:.2}x",
                old.as_secs_f64() / new.as_secs_f64()
            );
        }
    }

    #[test]
    fn batch3571_group_keys_preserve_size_boundaries_and_case() {
        let samples = [
            (0, "10|Empty"),
            (1, "11|Under 1 KB"),
            (1023, "11|Under 1 KB"),
            (1024, "12|1 KB\u{2013}1 MB"),
            (1024 * 1024 - 1, "12|1 KB\u{2013}1 MB"),
            (1024 * 1024, "13|1\u{2013}100 MB"),
            (100 * 1024 * 1024, "14|100 MB\u{2013}1 GB"),
            (1024 * 1024 * 1024, "15|1 GB and larger"),
            (u64::MAX, "15|1 GB and larger"),
        ];
        let rows: Vec<_> = samples
            .iter()
            .map(|(size, _)| entry("file.txt", false, *size, 0))
            .collect();
        let mut stream = GroupKeyStream::new("Size", "Auto");
        let mut last = "";
        for (e, (_, expected)) in rows.iter().zip(samples) {
            let (actual, changed) = stream.advance(e);
            assert_eq!(actual, expected);
            assert_eq!(changed, last != expected);
            last = expected;
        }
        let variants: Vec<_> = ["x.txt", "x.TXT", "x.\u{0130}", "x.i", "x.\u{0130}"]
            .iter()
            .map(|name| entry(name, false, 1, 0))
            .collect();
        let mut stream = GroupKeyStream::new("Extension", "Auto");
        let mut previous = String::new();
        for e in &variants {
            let expected = group_key_cow(e, "Extension", "Auto");
            let (actual, changed) = stream.advance(e);
            assert_eq!(actual, expected);
            assert_eq!(changed, previous != expected);
            previous = expected.into_owned();
        }
        assert_eq!(category_group_key(".TXT"), "20|Documents");
        assert_eq!(category_group_key(".zip"), "10|Archives");
    }

    #[test]
    fn batch951_group_key_stream_matches_uncached_keys() {
        let mut rows = Vec::new();
        for i in 0..2400usize {
            let mut e = entry(
                &format!(
                    "file-{i:05}{}",
                    [".txt", ".TXT", ".zip", ".ts", ".\u{0130}", ""][i / 7 % 6]
                ),
                i % 19 == 0,
                (i % 6) as u64 * 1024,
                0,
            );
            e.modified = if i % 29 == 0 {
                None
            } else {
                Some(
                    std::time::UNIX_EPOCH
                        + Duration::from_secs(1609459200 + 86400 * (i / 37) as u64),
                )
            };
            rows.push(e);
        }
        for mode in ["None", "Extension", "Category", "Size", "Time"] {
            for category in ["Auto", "Category"] {
                let mut keys = GroupKeyStream::new(mode, category);
                let mut previous = None;
                for e in &rows {
                    let expected = group_key_cow(e, mode, category);
                    let (actual, changed) = keys.advance(e);
                    assert_eq!(actual, expected);
                    assert_eq!(changed, previous.as_ref() != Some(&expected));
                    previous = Some(expected);
                }
                for desc in [false, true] {
                    let mut wide = rows.clone();
                    let mut compact = rows.clone();
                    sort_groups_ids::<usize>(&mut wide, mode, category, desc);
                    sort_groups_ids::<u32>(&mut compact, mode, category, desc);
                    assert!(wide.iter().zip(&compact).all(|(a, b)| a.path == b.path));
                }
            }
        }
    }

    #[test]
    #[ignore = "explicit million-record memory and group order benchmark"]
    fn batch951_million_record_group_indices_and_date_stream() {
        let mut rows: Vec<_> = (0..1_000_000usize)
            .map(|i| {
                let mut e = entry(
                    &format!("file-{i:07}.{}", ["txt", "jpg", "zip"][i % 3]),
                    false,
                    (i % 7) as u64 * 1024,
                    0,
                );
                e.modified = Some(
                    std::time::UNIX_EPOCH
                        + Duration::from_secs(1609459200 + 86400 * (i / 5000) as u64),
                );
                e
            })
            .collect();
        let mut compact = rows.clone();
        let at = std::time::Instant::now();
        sort_groups_ids::<usize>(&mut rows, "Extension", "Auto", false);
        let wide_ms = at.elapsed().as_secs_f64() * 1000.;
        let at = std::time::Instant::now();
        sort_groups_ids::<u32>(&mut compact, "Extension", "Auto", false);
        let compact_ms = at.elapsed().as_secs_f64() * 1000.;
        assert!(rows.iter().zip(&compact).all(|(a, b)| a.path == b.path));
        drop(compact);
        let at = std::time::Instant::now();
        let mut old = 0usize;
        let mut prev = None;
        for e in &rows {
            let key = group_key_cow(e, "Time", "Auto");
            if prev.as_ref() != Some(&key) {
                old += 1;
                prev = Some(key);
            }
        }
        let old_ms = at.elapsed().as_secs_f64() * 1000.;
        let at = std::time::Instant::now();
        let mut stream = GroupKeyStream::new("Time", "Auto");
        let mut new = 0;
        for e in &rows {
            new += usize::from(stream.advance(e).1);
        }
        let new_ms = at.elapsed().as_secs_f64() * 1000.;
        assert_eq!(old, new);
        println!(
            "B951 rows={} wide_group_ms={wide_ms:.3} compact_group_ms={compact_ms:.3} old_index_bytes={} new_index_bytes={} old_dates_ms={old_ms:.3} stream_dates_ms={new_ms:.3} group_boundaries={new}",
            rows.len(),
            rows.len() * std::mem::size_of::<usize>(),
            rows.len() * std::mem::size_of::<u32>()
        );
    }

    #[test]
    fn groups_follow_filegroupingservice() {
        assert_eq!(
            group_key(&entry("x.ZIP", false, 1, 0), "Extension", "Auto"),
            "10|.zip"
        );
        assert_eq!(
            group_key(&entry("README", false, 1, 0), "Extension", "Auto"),
            "10|No extension"
        );
        assert_eq!(
            group_key(
                &entry("big", false, 2 * 1024 * 1024 * 1024, 0),
                "Size",
                "Auto"
            ),
            "15|1 GB and larger"
        );
        assert_eq!(
            group_key(&entry("e", false, 0, 0), "Size", "Auto"),
            "10|Empty"
        );
        assert_eq!(
            group_key(&entry("dir", true, 0, 0), "Category", "Auto"),
            "01|Folders"
        );
        assert_eq!(
            group_key(&entry("dir", true, 0, 0), "Category", "Category"),
            "05|Folders"
        );
        assert_eq!(
            group_key(&entry("clip.ts", false, 1, 0), "Category", "Auto"),
            "90|Code",
            "last-added-wins: .ts is Code"
        );
        assert_eq!(
            group_key(&entry("photo.JPG", false, 1, 0), "Category", "Auto"),
            "50|Images"
        );
        assert_eq!(
            group_key(&entry("x.unknown", false, 1, 0), "Category", "Auto"),
            "99|Other"
        );
        let mut list = vec![
            entry("b.txt", false, 1, 0),
            entry("dir", true, 0, 0),
            entry("a.zip", false, 1, 0),
            entry("c.txt", false, 1, 0),
        ];
        sort_groups(&mut list, "Extension", "Auto", false);
        assert_eq!(
            names(&list),
            ["dir", "b.txt", "c.txt", "a.zip"],
            "folders first, then groups, stable inside"
        );
        sort_groups(&mut list, "Extension", "Auto", true);
        assert_eq!(
            names(&list),
            ["dir", "a.zip", "b.txt", "c.txt"],
            "group descending keeps folders first"
        );
        assert_eq!(
            group_caption_key("10|Archives"),
            ("Archives", Some("CategoryArchives"))
        );
        assert_eq!(group_caption_key("10|.zip"), (".zip", None));
    }

    #[test]
    fn original_item_colors_follow_file_list_changed_before_sort() {
        // Original 0x7d7924: folders NXFOLDER, files the extension color (otherwise NXFORE), drives NXDRIVE. Hidden and read-only do not change the name color.
        let basic = |key: &str| match key {
            "NXFOLDER" => (234, 34, 34),
            "NXDRIVE" => (128, 128, 255),
            _ => (192, 192, 192),
        };
        let colors = serde_json::json!({".zip": "#808000"});
        let map = colors.as_object();
        assert_eq!(
            original_item_color(&entry("docs", true, 0, 0x10), map, basic),
            (234, 34, 34)
        );
        assert_eq!(
            original_item_color(&entry("a.ZIP", false, 1, 0), map, basic),
            (128, 128, 0)
        );
        assert_eq!(
            original_item_color(&entry("a.dat", false, 1, 2), map, basic),
            (192, 192, 192)
        );
        assert_eq!(
            original_item_color(&entry("b.zip", false, 1, 1), map, basic),
            (128, 128, 0)
        );
        let mut drive = entry("C:", true, 0, 0);
        drive.drive = true;
        assert_eq!(original_item_color(&drive, map, basic), (128, 128, 255));
    }
    #[test]
    fn colors_follow_extensioncolorconverter() {
        let ext: serde_json::Map<String, Value> =
            serde_json::from_str(r##"{".txt":"#112233"}"##).unwrap();
        let nexus: serde_json::Map<String, Value> =
            serde_json::from_str(r#"{"NXFOLDER":"EA2222","NXHIDDEN":"FF0000","NXFORE":"C0C0C0"}"#)
                .unwrap();
        assert_eq!(
            entry_color(&entry("a.TXT", false, 0, 0), Some(&ext), None),
            Some((0x11, 0x22, 0x33))
        );
        assert_eq!(
            entry_color(&entry("a.doc", false, 0, 0), Some(&ext), None),
            None
        );
        assert_eq!(
            entry_color(&entry("dir", true, 0, 0), Some(&ext), Some(&nexus)),
            Some((0xEA, 0x22, 0x22))
        );
        assert_eq!(
            entry_color(
                &entry("h.txt", false, 0, FILE_ATTRIBUTE_HIDDEN),
                Some(&ext),
                Some(&nexus)
            ),
            Some((0xFF, 0, 0))
        );
        assert_eq!(
            entry_color(
                &entry("r.txt", false, 0, FILE_ATTRIBUTE_READONLY),
                Some(&ext),
                Some(&nexus)
            ),
            Some((0x11, 0x22, 0x33)),
            "no NXREADONLY: extension"
        );
        assert_eq!(
            entry_color(&entry("a.doc", false, 0, 0), Some(&ext), Some(&nexus)),
            Some((0xC0, 0xC0, 0xC0)),
            "NXFORE fallback"
        );
        assert_eq!(
            color_sort_key(&entry("a.txt", false, 0, 0), Some(&ext), None),
            0x332211
        );
        assert_eq!(
            color_sort_key(&entry("a.doc", false, 0, 0), Some(&ext), None),
            u32::MAX
        );
        assert_eq!(
            color_sort_key(&entry("dir", true, 0, 0), None, None),
            0x4242EF,
            "default NXFOLDER"
        );
    }
}
