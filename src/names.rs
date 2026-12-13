//! The shlwapi name and string functions the original uses (PathFindFileNameW, PathRemoveFileSpecW, StrStrIW, StrCmpNIW).
//! The same APIs are called directly instead of Rust to_lowercase to get the same case-insensitive rules as the original.
use std::{
    ffi::{OsStr, OsString},
    os::windows::ffi::{OsStrExt, OsStringExt},
};
use windows_sys::Win32::UI::Shell::{PathFindFileNameW, PathRemoveFileSpecW, StrCmpNIW, StrStrIW};

fn wide(value: &str) -> Vec<u16> {
    wide_native(OsStr::new(value))
}

fn wide_native(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

/// Reserved Windows device names in one filename component, including an
/// optional extension. This is not a general path validator. Callers keep
/// their own separator, control-character and trailing-dot/space checks.
/// https://learn.microsoft.com/windows/win32/fileio/naming-a-file
pub fn is_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ');
    if ["CON", "PRN", "AUX", "NUL"]
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return true;
    }
    let Some(prefix) = stem.get(..3) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case("COM") && !prefix.eq_ignore_ascii_case("LPT") {
        return false;
    }
    matches!(
        &stem[3..],
        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
    )
}

fn from_wide_ptr(start: *const u16) -> String {
    if start.is_null() {
        return String::new();
    }
    let mut length = 0;
    // SAFETY: start points into a NUL-terminated buffer owned by the caller for the whole call.
    unsafe {
        while *start.add(length) != 0 {
            length += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(start, length))
    }
}

/// PathFindFileNameW (original CopyPathToClipboard Tag 1).
pub fn find_file_name(path: &str) -> String {
    let buffer = wide(path);
    // SAFETY: buffer is NUL-terminated and outlives the call; the result points into it.
    from_wide_ptr(unsafe { PathFindFileNameW(buffer.as_ptr()) })
}

/// PathRemoveFileSpecW (original CopyPathToClipboard Tag 2): "C:\dir\file" -> "C:\dir", "C:\file" -> "C:\".
pub fn remove_file_spec(path: &str) -> String {
    let mut buffer = wide(path);
    // SAFETY: the buffer is writable, NUL-terminated and the API only shortens it.
    unsafe {
        PathRemoveFileSpecW(buffer.as_mut_ptr());
    }
    from_wide_ptr(buffer.as_ptr())
}

/// StrStrIW(value, search) != NULL. An empty search string gives NULL (not found).
pub fn contains_ignore_case(value: &str, search: &str) -> bool {
    let (value, search) = (wide(value), wide(search));
    // SAFETY: both buffers are NUL-terminated and live through the call.
    !unsafe { StrStrIW(value.as_ptr(), search.as_ptr()) }.is_null()
}

/// StrCmpNIW(prefix, value, len(prefix)) == 0 (by UTF-16 length).
pub fn starts_with_ignore_case(value: &str, prefix: &str) -> bool {
    let (value, prefix_wide) = (wide(value), wide(prefix));
    let count = (prefix_wide.len() - 1) as i32;
    // SAFETY: both buffers are NUL-terminated and live through the call.
    unsafe { StrCmpNIW(prefix_wide.as_ptr(), value.as_ptr(), count) == 0 }
}

/// Reuse the UTF-16 buffers for one search while retaining the original
/// shlwapi locale comparison and UTF-16 prefix length.
pub(crate) struct ListNameMatcher {
    query: zeroize::Zeroizing<Vec<u16>>,
    name: zeroize::Zeroizing<Vec<u16>>,
    prefix: bool,
}
impl ListNameMatcher {
    pub(crate) fn new(query: &str, prefix: bool) -> Self {
        Self {
            query: zeroize::Zeroizing::new(wide(query)),
            name: zeroize::Zeroizing::new(Vec::with_capacity(260)),
            prefix,
        }
    }
    pub(crate) fn matches(&mut self, name: &str) -> bool {
        // UTF-8 byte count bounds the UTF-16 length. A larger allocation
        // replaces (and scrubs) the old buffer instead of reallocating it.
        let required = name.len().saturating_add(1);
        if required > self.name.capacity() {
            self.name = zeroize::Zeroizing::new(Vec::with_capacity(required));
        }
        self.name.clear();
        self.name.extend(name.encode_utf16().chain(Some(0)));
        // SAFETY: both buffers are NUL terminated and live through the
        // call, with the same count as starts_with_ignore_case.
        unsafe {
            if self.prefix {
                StrCmpNIW(
                    self.query.as_ptr(),
                    self.name.as_ptr(),
                    (self.query.len() - 1) as i32,
                ) == 0
            } else {
                !StrStrIW(self.name.as_ptr(), self.query.as_ptr()).is_null()
            }
        }
    }
}

/// CompareStringOrdinal(a, b, TRUE) == CSTR_EQUAL: the same ordinal case-insensitive comparison as the file system (in place of C# OrdinalIgnoreCase).
pub fn equals_ignore_case(a: &str, b: &str) -> bool {
    equals_ignore_case_native(OsStr::new(a), OsStr::new(b))
}

/// Compare native filenames without replacing unpaired UTF-16 surrogates.
pub(crate) fn equals_ignore_case_native(a: &OsStr, b: &OsStr) -> bool {
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
    if a == b {
        return true;
    }
    let (a, b) = (wide_native(a), wide_native(b));
    // SAFETY: both buffers are valid for their explicitly supplied lengths.
    unsafe {
        CompareStringOrdinal(
            a.as_ptr(),
            a.len() as i32 - 1,
            b.as_ptr(),
            b.len() as i32 - 1,
            1,
        ) == CSTR_EQUAL
    }
}

/// A Windows-ordinal, case-insensitive key for restoring large marked lists.
/// Do not substitute to_lowercase() or a locale sort: those differ from the
/// CompareStringOrdinal comparison historically used by NDR.
struct OrdinalName(Vec<u16>);

impl OrdinalName {
    fn new(name: &str) -> Self {
        Self(name.encode_utf16().collect())
    }
}

impl Ord for OrdinalName {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        use windows_sys::Win32::Globalization::CompareStringOrdinal;
        // SAFETY: both UTF-16 vectors remain alive and explicit lengths
        // exclude no interior characters (including any embedded NUL).
        match unsafe {
            CompareStringOrdinal(
                self.0.as_ptr(),
                self.0.len() as i32,
                other.0.as_ptr(),
                other.0.len() as i32,
                1,
            )
        } {
            1 => Ordering::Less,
            2 => Ordering::Equal,
            3 => Ordering::Greater,
            // Preserve a total order if the API fails rather than panic.
            _ => self.0.cmp(&other.0),
        }
    }
}

impl PartialOrd for OrdinalName {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for OrdinalName {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for OrdinalName {}

/// The transient row lookup key never enters the set. Reuse its allocation
/// throughout a refresh and scrub the buffer on growth or drop.
struct OrdinalScratch(OrdinalName);
impl OrdinalScratch {
    fn new() -> Self {
        Self(OrdinalName(Vec::with_capacity(260)))
    }
    fn encode(&mut self, name: &str) -> &OrdinalName {
        use zeroize::Zeroize;
        let words = &mut self.0.0;
        if name.len() > words.capacity() {
            words.zeroize();
            *words = Vec::with_capacity(name.len());
        }
        words.clear();
        words.extend(name.encode_utf16());
        &self.0
    }
}
impl Drop for OrdinalScratch {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.0.0.zeroize();
    }
}

/// Restore selected rows after a listing is re-read/reordered, preserving the
/// ORIGINAL Windows case-insensitive first-match rule. Instead of scanning
/// every new row for each of M marks (O(N*M) plus repeated UTF-16 allocations),
/// scan rows once against the remaining marks (O((N+M)*log M)).
/// The caller excludes drive and parent items as the original algorithm did.
pub fn restore_marked_rows<'a>(
    eligible_rows: impl IntoIterator<Item = (usize, &'a str)>,
    names: &[String],
) -> Vec<usize> {
    use std::collections::BTreeSet;
    if names.is_empty() {
        return Vec::new();
    }
    let mut remaining: BTreeSet<OrdinalName> =
        names.iter().map(|name| OrdinalName::new(name)).collect();
    let mut found = Vec::with_capacity(remaining.len());
    let mut scratch = OrdinalScratch::new();
    for (index, name) in eligible_rows {
        if remaining.remove(scratch.encode(name)) {
            found.push(index);
            if remaining.is_empty() {
                break;
            }
        }
    }
    found
}

#[cfg(test)]
#[test]
fn reused_ordinal_scratch_matches_fresh_keys_after_long_and_short_names() {
    let long = format!("{}-end", "\u{1f680}".repeat(330));
    let mut scratch = OrdinalScratch::new();
    for name in [
        "",
        "A",
        "\u{d55c}\u{ae00}",
        long.as_str(),
        "\u{0130}",
        "x\0Y",
        "",
        "\u{212a}",
        long.as_str(),
    ] {
        assert_eq!(scratch.encode(name).0, OrdinalName::new(name).0);
    }
}

#[test]
#[ignore = "explicit owned directory selected-row restore A/B"]
fn reused_ordinal_restore_actual_directory_ab_benchmark() {
    use std::{collections::BTreeSet, time::Instant};
    let path =
        std::path::PathBuf::from(std::env::var_os("NDR_FIND_QA_DIR").expect("owned fixture"));
    let mut names: Vec<_> = std::fs::read_dir(&path)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort_unstable();
    assert!(names.len() >= 20000);
    for step in [4, 24, 240] {
        let mut marks: Vec<_> = names
            .iter()
            .step_by(step)
            .map(|s| s.to_uppercase())
            .collect();
        // Exercise full-scan misses, duplicates and exact first-match order.
        marks.push("absent-owned-mark-123884".into());
        marks.push(marks[0].clone());
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..7 {
            let mut result = [Vec::new(), Vec::new()];
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let t = Instant::now();
                result[mode] = if mode == 0 {
                    let mut remaining: BTreeSet<_> =
                        marks.iter().map(|s| OrdinalName::new(s)).collect();
                    let mut found = Vec::with_capacity(remaining.len());
                    for (i, s) in names.iter().enumerate() {
                        if remaining.remove(&OrdinalName::new(s)) {
                            found.push(i);
                            if remaining.is_empty() {
                                break;
                            }
                        }
                    }
                    found
                } else {
                    restore_marked_rows(
                        names.iter().enumerate().map(|(i, s)| (i, s.as_str())),
                        &marks,
                    )
                };
                times[mode].push(t.elapsed().as_secs_f64() * 1000.);
            }
            assert_eq!(result[0], result[1]);
        }
        for t in &mut times {
            t.sort_by(f64::total_cmp);
        }
        println!(
            "MARK_RESTORE_MEDIAN rows={} marks={} old_ms={:.3} new_ms={:.3}",
            names.len(),
            marks.len(),
            times[0][3],
            times[1][3]
        );
    }
}

fn last_error() -> u32 {
    // SAFETY: plain thread-local error read.
    unsafe { windows_sys::Win32::Foundation::GetLastError() }
}

/// CreateDirectoryW: no intermediate folders, fails when the name exists. 0 = success, otherwise a Win32 error code.
pub fn create_directory(path: &str) -> u32 {
    let Ok(path) = checked_creation_path(path) else {
        return 123;
    };
    let path = wide_native(path.as_os_str());
    // SAFETY: NUL-terminated path, no security attributes.
    if unsafe {
        windows_sys::Win32::Storage::FileSystem::CreateDirectoryW(path.as_ptr(), std::ptr::null())
    } != 0
    {
        0
    } else {
        last_error()
    }
}

/// MoveFileW: does not replace an existing item, but changing only the letter case is allowed. 0 = success.
pub fn move_file(source: &str, destination: &str) -> u32 {
    move_file_path(
        std::path::Path::new(source),
        std::path::Path::new(destination),
    )
}

/// Rename an enumerated native name without converting it to lossy text.
/// The newly typed basename must still be an ordinary Windows name.
pub fn move_file_path(source: &std::path::Path, destination: &std::path::Path) -> u32 {
    const INVALID_NAME: u32 = 123;
    if !destination
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| crate::compat::validate_name(name).is_ok())
    {
        return INVALID_NAME;
    }
    let (Ok(source), Ok(destination)) = (
        crate::fsops::literal_io_path(source),
        crate::fsops::literal_io_path(destination),
    ) else {
        return INVALID_NAME;
    };
    let (source, destination) = (
        wide_native(source.as_os_str()),
        wide_native(destination.as_os_str()),
    );
    if source[..source.len() - 1].contains(&0) || destination[..destination.len() - 1].contains(&0)
    {
        return INVALID_NAME;
    }
    // SAFETY: both NUL-terminated.
    if unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileW(source.as_ptr(), destination.as_ptr())
    } != 0
    {
        0
    } else {
        last_error()
    }
}

/// Original FUN_00434630: CreateFileW(GENERIC_READ, FILE_SHARE_READ, CREATE_NEW, FILE_ATTRIBUTE_ARCHIVE) then CloseHandle.
/// Never empties an existing item. 0 = success.
pub fn create_empty_file(path: &str) -> u32 {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        Storage::FileSystem::*,
    };
    let Ok(path) = checked_creation_path(path) else {
        return 123;
    };
    let path = wide_native(path.as_os_str());
    // SAFETY: NUL-terminated path; the handle is closed immediately.
    unsafe {
        let handle = CreateFileW(
            path.as_ptr(),
            0x8000_0000,
            FILE_SHARE_READ,
            std::ptr::null(),
            CREATE_NEW,
            FILE_ATTRIBUTE_ARCHIVE,
            std::ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return last_error();
        }
        CloseHandle(handle);
    }
    0
}

/// Original PathCombineW(current folder, typed name): '\' at the start means the current drive root, "x:..." stays as is, "." and ".." are resolved.
/// Beyond MAX_PATH it falls back to a simple join (the same approved fix as C# NDR).
pub fn combine_typed_name(directory: &str, name: &str) -> String {
    // PathCombineW may trim a real NTFS directory's trailing dot/space.
    // Keep the exact components for native creation and validation.
    let joined = std::path::Path::new(directory).join(name);
    if crate::fsops::delete_requires_literal_path(&joined) {
        return joined.to_string_lossy().into_owned();
    }
    let (directory_wide, name_wide) = (wide(directory), wide(name));
    let mut buffer = vec![0u16; 260];
    // SAFETY: the destination holds MAX_PATH characters as the API requires.
    let result = unsafe {
        windows_sys::Win32::UI::Shell::PathCombineW(
            buffer.as_mut_ptr(),
            directory_wide.as_ptr(),
            name_wide.as_ptr(),
        )
    };
    if result.is_null() {
        return std::path::Path::new(directory)
            .join(name)
            .to_string_lossy()
            .into_owned();
    }
    from_wide_ptr(buffer.as_ptr())
}

fn checked_creation_path(path: &str) -> Result<std::borrow::Cow<'_, std::path::Path>, ()> {
    let path = std::path::Path::new(path);
    if !path
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| crate::compat::validate_name(name).is_ok())
    {
        return Err(());
    }
    let exact = crate::fsops::literal_io_path(path).map_err(|_| ())?;
    if crate::fsops::delete_requires_literal_path(path) {
        crate::fsops::ensure_plain_path(&exact).map_err(|_| ())?;
    }
    Ok(exact)
}

/// PathRemoveExtensionW(name): removes only the last extension (an extension containing a space is not an extension).
pub fn remove_extension(name: &str) -> String {
    let buffer = extensionless_wide(OsStr::new(name));
    from_wide_ptr(buffer.as_ptr())
}

fn extensionless_wide(name: &OsStr) -> Vec<u16> {
    let mut buffer = wide_native(name);
    // SAFETY: NUL-terminated writable buffer; the API only shortens it.
    unsafe {
        windows_sys::Win32::UI::Shell::PathRemoveExtensionW(buffer.as_mut_ptr());
    }
    buffer
}

pub(crate) fn remove_extension_native(name: &OsStr) -> OsString {
    let buffer = extensionless_wide(name);
    let length = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    OsString::from_wide(&buffer[..length])
}

/// Field split of original FUN_004351cc. Folders get the whole name and an empty extension. Files get PathRemoveExtensionW(name) and
/// PathFindExtensionW(name) without the dot (only when the extension is longer than one character).
pub fn split_for_rename(file_name: &str, is_directory: bool) -> (String, String) {
    if is_directory {
        return (file_name.into(), String::new());
    }
    let mut stem = wide(file_name);
    let original = wide(file_name);
    // SAFETY: both buffers are NUL-terminated; PathRemoveExtensionW only shortens its buffer.
    let extension = unsafe {
        windows_sys::Win32::UI::Shell::PathRemoveExtensionW(stem.as_mut_ptr());
        from_wide_ptr(windows_sys::Win32::UI::Shell::PathFindExtensionW(
            original.as_ptr(),
        ))
    };
    let extension = if extension.chars().count() > 1 {
        extension.chars().skip(1).collect()
    } else {
        String::new()
    };
    (from_wide_ptr(stem.as_ptr()), extension)
}

/// Original new folder default name: today's date in the user short date format with '\' and '/' turned into '-'.
pub fn new_folder_default_name() -> String {
    use windows_sys::Win32::Globalization::GetDateFormatW;
    const LOCALE_USER_DEFAULT: u32 = 0x400;
    const DATE_SHORTDATE: u32 = 0x1;
    // SAFETY: the first call asks for the length, the second fills a buffer of that length.
    let text = unsafe {
        let required = GetDateFormatW(
            LOCALE_USER_DEFAULT,
            DATE_SHORTDATE,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
        );
        if required <= 0 {
            String::new()
        } else {
            let mut buffer = vec![0u16; required as usize];
            let written = GetDateFormatW(
                LOCALE_USER_DEFAULT,
                DATE_SHORTDATE,
                std::ptr::null(),
                std::ptr::null(),
                buffer.as_mut_ptr(),
                required,
            );
            if written > 0 {
                from_wide_ptr(buffer.as_ptr())
            } else {
                String::new()
            }
        }
    };
    let text = if text.is_empty() {
        chrono::Local::now().format("%Y-%m-%d").to_string()
    } else {
        text
    };
    text.replace(['\\', '/'], "-")
}

/// Text of FormatMessageW(FROM_SYSTEM | IGNORE_INSERTS, LOCALE_USER_DEFAULT) (including the trailing line break), None when missing.
pub fn system_message(error: u32) -> Option<String> {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        FORMAT_MESSAGE_ALLOCATE_BUFFER, FORMAT_MESSAGE_FROM_SYSTEM, FORMAT_MESSAGE_IGNORE_INSERTS,
        FormatMessageW,
    };
    let mut buffer: *mut u16 = std::ptr::null_mut();
    // SAFETY: with ALLOCATE_BUFFER the API stores a LocalAlloc'd pointer in `buffer`, freed below.
    unsafe {
        let length = FormatMessageW(
            FORMAT_MESSAGE_ALLOCATE_BUFFER
                | FORMAT_MESSAGE_FROM_SYSTEM
                | FORMAT_MESSAGE_IGNORE_INSERTS,
            std::ptr::null(),
            error,
            0x400,
            (&mut buffer as *mut *mut u16).cast(),
            0,
            std::ptr::null(),
        );
        if length == 0 || buffer.is_null() {
            return None;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(buffer, length as usize));
        windows_sys::Win32::Foundation::LocalFree(buffer.cast());
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_names_cover_extensions_superscripts_and_safe_near_matches() {
        for base in [
            "CON", "PRN", "AUX", "NUL", "COM1", "COM9", "LPT1", "LPT9", "COM¹", "COM²", "COM³",
            "LPT¹", "LPT²", "LPT³",
        ] {
            for name in [
                base.to_owned(),
                base.to_ascii_lowercase(),
                format!("{base}.txt"),
                format!("{base}.tar.gz"),
                format!("{base} .txt"),
            ] {
                assert!(is_reserved_device_name(&name), "accepted {name:?}");
            }
        }
        for name in [
            "",
            ".NUL",
            "CONSOLE",
            "NUL-file",
            "COM0",
            "COM10",
            "LPT0",
            "LPT10",
            "COM⁴",
            "LPT¹x",
            "COM１",
            "漢字.txt",
            "🧪.txt",
            "normal.txt",
        ] {
            assert!(!is_reserved_device_name(name), "rejected {name:?}");
        }
    }

    fn legacy_restore(rows: &[(usize, String)], names: &[String]) -> Vec<usize> {
        let mut result: Vec<usize> = names
            .iter()
            .filter_map(|name| {
                rows.iter()
                    .find(|(_, candidate)| equals_ignore_case(candidate, name))
                    .map(|(index, _)| *index)
            })
            .collect();
        result.sort_unstable();
        result.dedup();
        result
    }

    fn fast_restore(rows: &[(usize, String)], names: &[String]) -> Vec<usize> {
        // Pane.selected is a BTreeSet, so output order is index order even
        // when a test supplies the candidate rows in reverse traversal order.
        let mut result = restore_marked_rows(
            rows.iter()
                .map(|(index, candidate)| (*index, candidate.as_str())),
            names,
        );
        result.sort_unstable();
        result
    }

    #[test]
    fn many_marks_restore_the_original_first_match_with_unicode_and_duplicate_names() {
        let mut rows: Vec<(usize, String)> = (0..2048)
            .map(|i| (i + 1, format!("파일_{i:05}_Test.txt")))
            .collect();
        rows.extend([
            (2050, "Istanbul.txt".into()),
            (2051, "İstanbul.txt".into()),
            (2052, "ıstanbul.txt".into()),
            (2053, "Kelvin.txt".into()),
            (2054, "Kelvin.txt".into()),
            (2055, "Straße.txt".into()),
            (2056, "STRASSE.txt".into()),
            (2057, "Résumé.txt".into()),
            (2058, "résumé.txt".into()),
            (2059, "Alpha.TXT".into()),
            (2060, "alpha.txt".into()),
        ]);
        let mut marks: Vec<String> = (0..2048)
            .step_by(3)
            .map(|i| format!("파일_{i:05}_test.TXT"))
            .collect();
        marks.extend([
            "ISTANBUL.TXT".into(),
            "istanbul.txt".into(),
            "İstanbul.txt".into(),
            "ıSTANBUL.TXT".into(),
            "KELVIN.TXT".into(),
            "kelvin.txt".into(),
            "STRASSE.TXT".into(),
            "straße.txt".into(),
            "RÉSUMÉ.TXT".into(),
            "résumé.txt".into(),
            "alpha.txt".into(),
            "ALPHA.TXT".into(),
            "does-not-exist.txt".into(),
        ]);
        for mut order in [rows.clone(), {
            rows.reverse();
            rows
        }] {
            let expected = legacy_restore(&order, &marks);
            let actual = fast_restore(&order, &marks);
            assert_eq!(
                actual, expected,
                "bulk marking must match original Win32 ordinal comparison"
            );
            let first = order
                .iter()
                .find(|(_, name)| equals_ignore_case(name, "alpha.txt"))
                .unwrap()
                .0;
            assert!(actual.contains(&first));
            order.rotate_left(23);
            assert_eq!(fast_restore(&order, &marks), legacy_restore(&order, &marks));
        }
        assert!(fast_restore(&[(8, "file.txt".into())], &[]).is_empty());
        assert!(fast_restore(&[], &["file.txt".into()]).is_empty());
    }

    /// Run explicitly in Release when assessing the CPU hot path. The
    /// reference deliberately retains the old O(N*M) Win32 comparison loop.
    #[test]
    #[ignore = "measure with cargo test --release -- --ignored benchmark_bulk_selection"]
    fn benchmark_bulk_selection_against_legacy_lookup() {
        use std::time::Instant;
        let rows: Vec<(usize, String)> = (0..12_000)
            .map(|i| (i, format!("large-folder_항목_{i:05}_long_name_x8.txt")))
            .collect();
        let marks: Vec<String> = (0..12_000)
            .step_by(12)
            .map(|i| format!("LARGE-FOLDER_항목_{i:05}_LONG_NAME_X8.txt"))
            .collect();
        let before = Instant::now();
        let reference = legacy_restore(&rows, &marks);
        let legacy = before.elapsed();
        let before = Instant::now();
        let optimized = fast_restore(&rows, &marks);
        let fast = before.elapsed();
        assert_eq!(reference, optimized);
        println!(
            "bulk_restore files={} marks={} legacy_ms={:.3} indexed_ms={:.3} speedup={:.2}x",
            rows.len(),
            marks.len(),
            legacy.as_secs_f64() * 1_000.0,
            fast.as_secs_f64() * 1_000.0,
            legacy.as_secs_f64() / fast.as_secs_f64()
        );
    }

    #[test]
    fn native_name_operations_follow_the_original() {
        let root = std::env::temp_dir().join(format!(
            "ndr-names-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let folder = root.join("새 폴더");
        assert_eq!(create_directory(&folder.to_string_lossy()), 0);
        assert_eq!(
            create_directory(&folder.to_string_lossy()),
            183,
            "ERROR_ALREADY_EXISTS"
        );
        assert_ne!(
            create_directory(&root.join("a\\b").to_string_lossy()),
            0,
            "no intermediate folders"
        );
        let file = root.join("empty.txt");
        assert_eq!(create_empty_file(&file.to_string_lossy()), 0);
        std::fs::write(&file, b"keep").unwrap();
        assert_eq!(
            create_empty_file(&file.to_string_lossy()),
            80,
            "CREATE_NEW never truncates (ERROR_FILE_EXISTS)"
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"keep");
        assert_eq!(
            move_file(
                &file.to_string_lossy(),
                &root.join("EMPTY.txt").to_string_lossy()
            ),
            0,
            "case-only rename"
        );
        assert_ne!(
            move_file(
                &root.join("EMPTY.txt").to_string_lossy(),
                &folder.to_string_lossy()
            ),
            0,
            "never replaces"
        );
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            combine_typed_name(r"C:\work\sub", "x.txt"),
            r"C:\work\sub\x.txt"
        );
        assert_eq!(
            combine_typed_name(r"C:\work\sub", r"\x.txt"),
            r"C:\x.txt",
            "leading backslash: root of the drive"
        );
        assert_eq!(combine_typed_name(r"C:\work\sub", r"..\x"), r"C:\work\x");
        assert_eq!(combine_typed_name(r"C:\work", r"D:\y"), r"D:\y");
        assert_eq!(
            split_for_rename("archive.tar.gz", false),
            ("archive.tar".into(), "gz".into())
        );
        assert_eq!(
            split_for_rename("name.", false),
            ("name".into(), "".into()),
            "a one-character extension (just the dot) is not shown"
        );
        assert_eq!(
            split_for_rename("folder.v1", true),
            ("folder.v1".into(), "".into())
        );
        assert_eq!(
            split_for_rename(".gitignore", false),
            ("".into(), "gitignore".into())
        );
        let default = new_folder_default_name();
        assert!(!default.is_empty() && !default.contains(['\\', '/']));
        assert!(system_message(2).is_some_and(|m| !m.is_empty()));
    }

    #[test]
    fn shlwapi_name_rules() {
        assert_eq!(find_file_name(r"C:\dir\file.txt"), "file.txt");
        assert_eq!(find_file_name(r"C:\dir\sub\"), r"sub\");
        assert_eq!(remove_file_spec(r"C:\dir\file.txt"), r"C:\dir");
        assert_eq!(remove_file_spec(r"C:\file.txt"), r"C:\");
        assert_eq!(remove_file_spec(r"\\server\share\x"), r"\\server\share");
    }

    #[test]
    fn shlwapi_case_insensitive_search() {
        assert!(contains_ignore_case("Alphabet.doc", "PHA"));
        assert!(
            !contains_ignore_case("abc", ""),
            "StrStrIW returns NULL for an empty search text"
        );
        assert!(contains_ignore_case("한글 문서.txt", "문서"));
        assert!(starts_with_ignore_case("gamma.log", "G"));
        assert!(!starts_with_ignore_case("beta.txt", "eta"));
        assert!(starts_with_ignore_case("abc", ""));
        assert!(equals_ignore_case("Renamed.TXT", "renamed.txt"));
        assert!(equals_ignore_case("새 폴더", "새 폴더"));
        assert!(!equals_ignore_case("abc", "abcd"));
    }
}
