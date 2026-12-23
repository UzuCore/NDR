//! File split and join of C# FileSystemService (SplitFile, WriteSplitMetadata, FindNumberedParts, HasContinuousNumberedParts,
//! SuggestJoinedFileName, JoinOrderedFiles) and SplitFileWindow.TryParseSize / SelectDefaultSplitSize.
use crate::names;
use crate::operation_control::check_cancel as cancelled;
use crate::operation_diagnostic::OperationDiagnostic as Diag;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

#[cfg(test)]
use std::sync::atomic::Ordering;

const BUFFER: usize = 131_072;
// Keep the text reader's buffer odd. This exercises partial UTF-16 units and
// makes malformed/fragmented code-unit handling part of normal production I/O.
const TEXT_BUFFER: usize = BUFFER - 1;

fn temporary_suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:016x}{:08x}", nanos as u64, std::process::id())
}

/// Original FUN_0040d86c (split size cbSplitSizeChange/miSplitFileClick, archive volume miArcAddToArchiveClick): the text upper-cased; the unit
/// is 2^30 if it contains "GB", else 2^20 for "MB", else 1024 for "KB", else 1 (bytes); the number is the text before the first space or
/// letter read by StrToInt64ExW (leading white space, optional sign, decimal digits up to the first other character; no digits = 0),
/// times the unit. Fixed: the original copied the text into a 32-character buffer without a length check.
pub fn original_size_value(text: &str) -> i64 {
    let upper = text.to_uppercase();
    let unit: i64 = if upper.contains("GB") {
        1 << 30
    } else if upper.contains("MB") {
        1 << 20
    } else if upper.contains("KB") {
        1024
    } else {
        1
    };
    let end = upper
        .find(|c: char| c == ' ' || c.is_alphabetic())
        .unwrap_or(upper.len());
    let number = upper[..end].trim_start();
    let (negative, digits) = match number.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, number.strip_prefix('+').unwrap_or(number)),
    };
    let digits: String = digits.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return 0;
    }
    let value = digits.bytes().fold(0i64, |v, d| {
        v.wrapping_mul(10).wrapping_add(i64::from(d - b'0'))
    });
    (if negative {
        value.wrapping_neg()
    } else {
        value
    })
    .wrapping_mul(unit)
}

/// Split size: the original rule (`original_size_value`). Fixed: a value of 0 or less was passed on to the splitter; it is rejected here.
pub fn parse_split_size(text: &str) -> Option<u64> {
    u64::try_from(original_size_value(text))
        .ok()
        .filter(|&size| size > 0)
}

/// Original TfFileSplit cbSplitSize Items (DFM).
pub const SPLIT_SIZE_PRESETS: [&str; 7] = [
    "1440 KB", "2880 KB", "5 MB", "10 MB", "20 MB", "50 MB", "100 MB",
];

/// Original TntFormShow (0x4236e4): Text "720 KB" (0x8e2792) below 1440 KB, otherwise ItemIndex 0/2/3/4/5/6 below 5/20/50/100/200 MB and above,
/// then cbSplitSizeChange (0x423958) fills the piece count.
pub fn default_split_size(length: u64) -> &'static str {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    if length < 1440 * KIB {
        return "720 KB";
    }
    SPLIT_SIZE_PRESETS[match length {
        l if l < 5 * MIB => 0,
        l if l < 20 * MIB => 2,
        l if l < 50 * MIB => 3,
        l if l < 100 * MIB => 4,
        l if l < 200 * MIB => 5,
        _ => 6,
    }]
}

/// Piece count (at least 1).
pub fn part_count(length: u64, part_size: u64) -> u64 {
    length.div_ceil(part_size.max(1)).max(1)
}

/// C# FileSplitResult.
#[derive(Debug, Default, PartialEq)]
pub struct SplitResult {
    pub parts: Vec<PathBuf>,
    pub source_size: u64,
    /// Upper-case hexadecimal without leading zeros (.NET "X"). Empty text when no pieces were made.
    pub crc32: String,
}

/// Original FUN_0043b8b8: save folder + PathRemoveExtensionW(file name). The whole name when the result is empty (".bashrc").
pub fn split_prefix(destination: &Path, file_name: &str) -> PathBuf {
    split_prefix_native(destination, std::ffi::OsStr::new(file_name))
}

fn split_prefix_native(destination: &Path, file_name: &std::ffi::OsStr) -> PathBuf {
    let stem = names::remove_extension_native(file_name);
    destination.join(if stem.is_empty() { file_name } else { &stem })
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_owned();
    value.push(suffix);
    PathBuf::from(value)
}

/// C# SplitFile: makes nothing when the source is at most the piece size. Fails before writing if any piece to create ("{prefix}.001"...) already exists
/// (approved fix). Pieces are written under temp names then moved; on failure created pieces are deleted. Progress is (pieces done, bytes written).
pub fn split_file(
    path: &Path,
    part_size: u64,
    destination: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64, &Path),
) -> Result<SplitResult, String> {
    split_file_with_locale(path, part_size, destination, cancel, progress, None)
}

pub fn split_file_with_locale(
    path: &Path,
    part_size: u64,
    destination: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64, &Path),
    language: Option<&crate::compat::Language>,
) -> Result<SplitResult, String> {
    if part_size == 0 {
        return Err(Diag::SplitSize.render(language));
    }
    let source = std::path::absolute(path).map_err(|e| e.to_string())?;
    let destination = std::path::absolute(destination).map_err(|e| e.to_string())?;
    if !destination.is_dir() {
        return Err(Diag::SplitDestination(&destination).render(language));
    }
    let file_name = source
        .file_name()
        .ok_or_else(|| Diag::SplitName.render(language))?;
    let prefix = split_prefix_native(&destination, file_name);
    let mut input = File::open(&source).map_err(|e| e.to_string())?;
    let length = input.metadata().map_err(|e| e.to_string())?.len();
    if length <= part_size {
        return Ok(SplitResult {
            parts: vec![],
            source_size: length,
            crc32: String::new(),
        });
    }
    let count = part_count(length, part_size);
    for number in 1..=count {
        let planned = append_suffix(&prefix, &format!(".{number:03}"));
        if planned.exists() {
            return Err(Diag::SplitCollision(&planned.to_string_lossy()).render(language));
        }
    }
    let mut created: Vec<PathBuf> = Vec::new();
    let mut hasher = crc32fast::Hasher::new();
    let mut buffer = vec![0u8; BUFFER];
    let mut written = 0u64;
    let result = (|| {
        for number in 1..=count {
            cancelled(cancel)?;
            let part = append_suffix(&prefix, &format!(".{number:03}"));
            let temporary = append_suffix(&part, &format!(".{}.tmp", temporary_suffix()));
            write_staged_file(&temporary, &part, false, cancel, |target| {
                let mut remaining = part_size.min(length - written);
                while remaining > 0 {
                    cancelled(cancel)?;
                    let want = remaining.min(BUFFER as u64) as usize;
                    let read = input.read(&mut buffer[..want]).map_err(|e| e.to_string())?;
                    if read == 0 {
                        return Err(Diag::SplitChanged.render(language));
                    }
                    target
                        .write_all(&buffer[..read])
                        .map_err(|e| e.to_string())?;
                    hasher.update(&buffer[..read]);
                    remaining -= read as u64;
                    written += read as u64;
                    progress(created.len() as u64, written, &part);
                }
                Ok(())
            })?;
            created.push(part.clone());
            progress(created.len() as u64, written, &part);
        }
        cancelled(cancel)
    })();
    if let Err(error) = result {
        for part in &created {
            let _ = fs::remove_file(part);
        }
        return Err(error);
    }
    Ok(SplitResult {
        parts: created,
        source_size: length,
        crc32: format!("{:X}", hasher.finalize()),
    })
}

/// Bytes in the ANSI code page (CP_ACP) when convertible, None when some character cannot be converted.
pub fn ansi_bytes(text: &str) -> Option<Vec<u8>> {
    use windows_sys::Win32::Globalization::{CP_ACP, WideCharToMultiByte};
    const WC_NO_BEST_FIT_CHARS: u32 = 0x400;
    let wide: Vec<u16> = text.encode_utf16().collect();
    if wide.is_empty() {
        return Some(vec![]);
    }
    let mut used_default = 0i32;
    // SAFETY: the first call measures, the second fills a buffer of that size.
    unsafe {
        let size = WideCharToMultiByte(
            CP_ACP,
            WC_NO_BEST_FIT_CHARS,
            wide.as_ptr(),
            wide.len() as i32,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            &mut used_default,
        );
        if size <= 0 || used_default != 0 {
            return None;
        }
        let mut out = vec![0u8; size as usize];
        WideCharToMultiByte(
            CP_ACP,
            WC_NO_BEST_FIT_CHARS,
            wide.as_ptr(),
            wide.len() as i32,
            out.as_mut_ptr(),
            size,
            std::ptr::null(),
            &mut used_default,
        );
        (used_default == 0).then_some(out)
    }
}

pub(crate) fn ansi_text(bytes: &[u8]) -> String {
    use windows_sys::Win32::Globalization::{CP_ACP, MultiByteToWideChar};
    if bytes.is_empty() {
        return String::new();
    }
    // SAFETY: measured then filled buffer.
    unsafe {
        let size = MultiByteToWideChar(
            CP_ACP,
            0,
            bytes.as_ptr(),
            bytes.len() as i32,
            std::ptr::null_mut(),
            0,
        );
        let mut out = vec![0u16; size.max(0) as usize];
        MultiByteToWideChar(
            CP_ACP,
            0,
            bytes.as_ptr(),
            bytes.len() as i32,
            out.as_mut_ptr(),
            size,
        );
        String::from_utf16_lossy(&out)
    }
}

/// Path.ChangeExtension(first piece, ".crc").
fn metadata_path(first_part: &Path) -> PathBuf {
    first_part.with_extension("crc")
}

/// C# WriteSplitMetadata (success path of original FUN_0046431c): three lines "filename=, size=, crc32=" (CRLF) in ANSI, or UTF-8 BOM when the name cannot be written in ANSI
/// (approved fix). The size uses the full 64 bits (approved fix). Not written when the .crc path is the source file. Returns the written path or None.
pub fn write_split_metadata(
    first_part: &Path,
    source: &Path,
    source_size: u64,
    crc32: &str,
) -> Result<Option<PathBuf>, String> {
    write_split_metadata_with(first_part, source, source_size, crc32, |_| {})
}

fn write_split_metadata_with(
    first_part: &Path,
    source: &Path,
    source_size: u64,
    crc32: &str,
    before_commit: impl FnOnce(&Path),
) -> Result<Option<PathBuf>, String> {
    let path = std::path::absolute(metadata_path(first_part)).map_err(|e| e.to_string())?;
    let source_full = std::path::absolute(source).map_err(|e| e.to_string())?;
    if names::equals_ignore_case_native(path.as_os_str(), source_full.as_os_str()) {
        return Ok(None);
    }
    if fs::symlink_metadata(&path).is_ok() {
        return Err(format!("Split metadata already exists: {}", path.display()));
    }
    let name = source
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let text = format!("filename={name}\r\nsize={source_size}\r\ncrc32={crc32}\r\n");
    let bytes =
        ansi_bytes(&text).unwrap_or_else(|| [&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat());
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let stage = crate::fsops::unique_path(parent, "split-crc");
    let result = (|| -> Result<(), String> {
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&stage)
            .map_err(|error| error.to_string())?;
        output
            .write_all(&bytes)
            .map_err(|error| error.to_string())?;
        output.sync_all().map_err(|error| error.to_string())?;
        drop(output);
        before_commit(&path);
        crate::fsops::commit_file(&stage, &path, false)
    })();
    let _ = fs::remove_file(&stage);
    result?;
    Ok(Some(path))
}

fn numbered_suffix(name: &str) -> Option<(&str, &str, bool)> {
    // ".partN" (case-insensitive) or ".NNN" (three or more digits).
    let lower = name.to_ascii_lowercase();
    if let Some(at) = lower.rfind(".part") {
        let digits = &name[at + 5..];
        if at > 0 && !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
            return Some((&name[..at], digits, false));
        }
    }
    let at = name.rfind('.')?;
    let digits = &name[at + 1..];
    (at > 0 && digits.len() >= 3 && digits.chars().all(|c| c.is_ascii_digit())).then_some((
        &name[..at],
        digits,
        true,
    ))
}

/// C# FindNumberedParts: for "name.partN" every .partN with the same prefix, for "name.001" every number of three or more digits with the same prefix. In number order.
/// Starting from an old-style piece other than 001, such as ".002", finds nothing.
pub fn find_numbered_parts(part: &Path) -> Vec<PathBuf> {
    let Some(name) = part.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return vec![];
    };
    let Some((prefix, digits, legacy)) = numbered_suffix(&name) else {
        return vec![];
    };
    if legacy && digits != "001" {
        return vec![];
    }
    let Some(directory) = std::path::absolute(part)
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .filter(|d| d.is_dir())
    else {
        return vec![];
    };
    let mut found: Vec<(u128, PathBuf)> = fs::read_dir(&directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|entry| {
            let other = entry.file_name().to_string_lossy().into_owned();
            let (other_prefix, number, other_legacy) = numbered_suffix(&other)?;
            (other_legacy == legacy && names::equals_ignore_case(other_prefix, prefix))
                .then(|| Some((number.parse::<u128>().ok()?, entry.path())))
                .flatten()
        })
        .collect();
    found.sort_by(|(a, pa), (b, pb)| {
        a.cmp(b).then_with(|| {
            pa.to_string_lossy()
                .to_lowercase()
                .cmp(&pb.to_string_lossy().to_lowercase())
        })
    });
    found.into_iter().map(|(_, path)| path).collect()
}

/// C# HasContinuousNumberedParts: whether the numbers run from 1 without gaps.
pub fn has_continuous_numbered_parts(parts: &[PathBuf]) -> bool {
    !parts.is_empty()
        && parts.iter().enumerate().all(|(index, path)| {
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .and_then(|name| {
                    numbered_suffix(&name).and_then(|(_, digits, _)| digits.parse::<u128>().ok())
                })
                == Some(index as u128 + 1)
        })
}

/// TryReadSplitMetadataFileName: the "filename=" value (file name part) of the .crc next to the first piece.
fn metadata_file_name(first_part: &Path) -> Option<String> {
    let bytes = fs::read(metadata_path(first_part)).ok()?;
    let text = if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        String::from_utf8_lossy(rest).into_owned()
    } else if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        decode(rest, TextKind::Utf16Le)
    } else if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        decode(rest, TextKind::Utf16Be)
    } else {
        String::from_utf8(bytes).unwrap_or_else(|error| ansi_text(error.as_bytes()))
    };
    text.split('\n').find_map(|line| {
        let value = line
            .get(..9)
            .filter(|head| head.eq_ignore_ascii_case("filename="))
            .map(|_| &line[9..])?;
        let value = value.trim_end_matches(['\r', '\0']);
        let name = names::find_file_name(value);
        (!name.trim().is_empty()).then_some(name)
    })
}

/// Original miJoinFileClick (0x43bec8): the first file with its extension renamed to ".crc" gives the "filename" value; otherwise (".001" header,
/// FUN_0043bd20) the first file's name without its extension (PathRemoveExtension + PathFindFileName). ".partN" (C#) gives the prefix.
/// Previously a plain file proposed the C# "name.joined.ext".
pub fn suggest_joined_file_name(input: &Path) -> String {
    let name = input
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match numbered_suffix(&name) {
        Some((prefix, _, false)) => prefix.to_owned(),
        Some((prefix, _, true)) => metadata_file_name(input).unwrap_or_else(|| prefix.to_owned()),
        // The original reads "<first file>.crc" for any first file (PathRenameExtension + PathFileExists), not only for ".NNN" pieces.
        None => metadata_file_name(input).unwrap_or_else(|| {
            let extension = crate::parity::dotnet_extension(&name);
            name[..name.len() - extension.len()].to_owned()
        }),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextKind {
    Ansi,
    Utf8,
    Utf16Le,
    Utf16Be,
}

/// LooksLikeLegacyUtf8: whether, before the first NUL, the first non-ASCII is a 3-byte UTF-8 character that is a 2-byte (high bit) character in ANSI.
/// Original FUN_00465338 (lstrlenA, 0xE0/0x80 masks, WideCharToMultiByte CP_ACP, & 0x8080).
fn looks_like_legacy_utf8(sample: &[u8]) -> bool {
    let sample = &sample[..sample.iter().position(|b| *b == 0).unwrap_or(sample.len())];
    let first = sample
        .iter()
        .position(|b| *b > 0x7F)
        .unwrap_or(sample.len());
    if sample.len() - first < 3 {
        return false;
    }
    let (a, b, c) = (sample[first], sample[first + 1], sample[first + 2]);
    if a & 0xF0 != 0xE0 || b & 0xC0 != 0x80 || c & 0xC0 != 0x80 {
        return false;
    }
    let code = (u32::from(a & 0x0F) << 12) | (u32::from(b & 0x3F) << 6) | u32::from(c & 0x3F);
    let Some(ch) = char::from_u32(code) else {
        return false;
    };
    ansi_bytes(&ch.to_string()).is_some_and(|encoded| {
        encoded.len() == 2 && encoded[0] & 0x80 != 0 && encoded[1] & 0x80 != 0
    })
}

/// InspectLegacyTextFile: looks at the first 4096 bytes for a BOM (followed by at least one byte) or a UTF-8 shape. (kind, BOM length).
/// Original FUN_0046541c: at most 0x1000 bytes; FF FE / FE FF with 3+ bytes = Unicode, EF BB BF with 4+ bytes = UTF-8, otherwise FUN_00465338 (the
/// legacy UTF-8 shape) = UTF-8, else the default code page.
fn inspect_text(path: &Path) -> Result<(TextKind, usize), String> {
    let mut sample = vec![0u8; 4096];
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut length = 0;
    while length < sample.len() {
        let read = file
            .read(&mut sample[length..])
            .map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        length += read;
    }
    let bytes = &sample[..length];
    Ok(if bytes.len() >= 3 && bytes[..2] == [0xFF, 0xFE] {
        (TextKind::Utf16Le, 2)
    } else if bytes.len() >= 3 && bytes[..2] == [0xFE, 0xFF] {
        (TextKind::Utf16Be, 2)
    } else if bytes.len() >= 4 && bytes[..3] == [0xEF, 0xBB, 0xBF] {
        (TextKind::Utf8, 3)
    } else if looks_like_legacy_utf8(bytes) {
        (TextKind::Utf8, 0)
    } else {
        (TextKind::Ansi, 0)
    })
}

fn decode(bytes: &[u8], kind: TextKind) -> String {
    match kind {
        TextKind::Ansi => ansi_text(bytes),
        TextKind::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
        TextKind::Utf16Le | TextKind::Utf16Be => {
            let units = bytes.as_chunks::<2>().0.iter().map(|&pair| {
                if kind == TextKind::Utf16Le {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                }
            });
            char::decode_utf16(units)
                .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect()
        }
    }
}

fn incomplete_utf8_suffix(bytes: &[u8]) -> usize {
    let length = bytes.len();
    if length == 0 {
        return 0;
    }
    let mut start = length - 1;
    if bytes[start] & 0xC0 == 0x80 {
        let mut continuation = 1;
        while start > 0 && continuation < 3 && bytes[start - 1] & 0xC0 == 0x80 {
            start -= 1;
            continuation += 1;
        }
        if start == 0 {
            return 0;
        }
        start -= 1;
    }
    let expected = match bytes[start] {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return 0,
    };
    let available = length - start;
    if available < expected { available } else { 0 }
}

fn ansi_incomplete_suffix(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let code_page = unsafe { windows_sys::Win32::Globalization::GetACP() };
    if code_page == 65001 {
        return incomplete_utf8_suffix(bytes);
    }
    let mut index = 0;
    while index < bytes.len() {
        if unsafe { windows_sys::Win32::Globalization::IsDBCSLeadByteEx(code_page, bytes[index]) }
            != 0
        {
            if index + 1 == bytes.len() {
                return 1;
            }
            index += 2;
        } else {
            index += 1;
        }
    }
    0
}

enum TextDecoder {
    Ansi {
        pending: Vec<u8>,
    },
    Utf8 {
        pending: Vec<u8>,
    },
    Utf16 {
        little_endian: bool,
        pending_byte: Option<u8>,
        pending_high: Option<u16>,
    },
}

impl TextDecoder {
    fn new(kind: TextKind) -> Self {
        match kind {
            TextKind::Ansi => Self::Ansi {
                pending: Vec::new(),
            },
            TextKind::Utf8 => Self::Utf8 {
                pending: Vec::new(),
            },
            TextKind::Utf16Le => Self::Utf16 {
                little_endian: true,
                pending_byte: None,
                pending_high: None,
            },
            TextKind::Utf16Be => Self::Utf16 {
                little_endian: false,
                pending_byte: None,
                pending_high: None,
            },
        }
    }

    fn push(&mut self, bytes: &[u8], eof: bool, output: &mut String) {
        match self {
            Self::Ansi { pending } => {
                pending.extend_from_slice(bytes);
                let keep = if eof {
                    0
                } else {
                    ansi_incomplete_suffix(pending)
                };
                let complete = pending.len() - keep;
                if complete > 0 {
                    output.push_str(&ansi_text(&pending[..complete]));
                    pending.drain(..complete);
                }
            }
            Self::Utf8 { pending } => {
                pending.extend_from_slice(bytes);
                let keep = if eof {
                    0
                } else {
                    incomplete_utf8_suffix(pending)
                };
                let complete = pending.len() - keep;
                if complete > 0 {
                    output.push_str(&String::from_utf8_lossy(&pending[..complete]));
                    pending.drain(..complete);
                }
            }
            Self::Utf16 {
                little_endian,
                pending_byte,
                pending_high,
            } => {
                let mut index = 0;
                if let Some(first) = pending_byte.take() {
                    if bytes.is_empty() {
                        *pending_byte = Some(first);
                    } else {
                        let unit = if *little_endian {
                            u16::from_le_bytes([first, bytes[0]])
                        } else {
                            u16::from_be_bytes([first, bytes[0]])
                        };
                        decode_utf16_unit(unit, pending_high, output);
                        index = 1;
                    }
                }
                while index + 1 < bytes.len() {
                    let unit = if *little_endian {
                        u16::from_le_bytes([bytes[index], bytes[index + 1]])
                    } else {
                        u16::from_be_bytes([bytes[index], bytes[index + 1]])
                    };
                    decode_utf16_unit(unit, pending_high, output);
                    index += 2;
                }
                if index < bytes.len() {
                    *pending_byte = Some(bytes[index]);
                }
                if eof {
                    if pending_high.take().is_some() {
                        output.push('\u{fffd}');
                    }
                    *pending_byte = None;
                }
            }
        }
    }
}

fn decode_utf16_unit(unit: u16, pending_high: &mut Option<u16>, output: &mut String) {
    if let Some(high) = pending_high.take() {
        if (0xDC00..=0xDFFF).contains(&unit) {
            let scalar = 0x10000 + ((u32::from(high) - 0xD800) << 10) + (u32::from(unit) - 0xDC00);
            output.push(char::from_u32(scalar).unwrap_or('\u{fffd}'));
            return;
        }
        output.push('\u{fffd}');
    }
    if (0xD800..=0xDBFF).contains(&unit) {
        *pending_high = Some(unit);
    } else if (0xDC00..=0xDFFF).contains(&unit) {
        output.push('\u{fffd}');
    } else if let Some(character) = char::from_u32(u32::from(unit)) {
        output.push(character);
    }
}

struct TextJoinWriter<'a, W: Write> {
    output: &'a mut W,
    kind: TextKind,
    scratch: Vec<u8>,
    pending_cr: bool,
    line_open: bool,
}

impl<'a, W: Write> TextJoinWriter<'a, W> {
    fn new(output: &'a mut W, kind: TextKind) -> Self {
        Self {
            output,
            kind,
            scratch: Vec::new(),
            pending_cr: false,
            line_open: false,
        }
    }

    fn write_text(&mut self, text: &str) -> std::io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        match self.kind {
            TextKind::Utf8 => self.output.write_all(text.as_bytes())?,
            TextKind::Ansi => {
                self.scratch.clear();
                if let Some(bytes) = ansi_bytes(text) {
                    self.scratch.extend_from_slice(&bytes);
                } else {
                    for character in text.chars() {
                        let mut unit = [0u8; 4];
                        let encoded = character.encode_utf8(&mut unit);
                        if let Some(bytes) = ansi_bytes(encoded) {
                            self.scratch.extend_from_slice(&bytes);
                        } else {
                            self.scratch.push(b'?');
                        }
                    }
                }
                self.output.write_all(&self.scratch)?
            }
            TextKind::Utf16Le | TextKind::Utf16Be => {
                self.scratch.clear();
                for unit in text.encode_utf16() {
                    if self.kind == TextKind::Utf16Le {
                        self.scratch.extend_from_slice(&unit.to_le_bytes());
                    } else {
                        self.scratch.extend_from_slice(&unit.to_be_bytes());
                    }
                }
                self.output.write_all(&self.scratch)?
            }
        }
        self.line_open = true;
        Ok(())
    }

    fn write_newline(&mut self) -> std::io::Result<()> {
        self.write_text("\r\n")?;
        self.line_open = false;
        Ok(())
    }

    fn push(&mut self, text: &str) -> std::io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let mut start = 0;
        if self.pending_cr {
            if text.starts_with('\n') {
                start = 1;
            }
            self.write_newline()?;
            self.pending_cr = false;
        }
        let bytes = text.as_bytes();
        while start < bytes.len() {
            let Some(relative) = bytes[start..]
                .iter()
                .position(|byte| *byte == b'\r' || *byte == b'\n')
            else {
                self.write_text(&text[start..])?;
                break;
            };
            let at = start + relative;
            if at > start {
                self.write_text(&text[start..at])?;
            }
            if bytes[at] == b'\r' {
                if at + 1 == bytes.len() {
                    self.pending_cr = true;
                    break;
                }
                start = if bytes[at + 1] == b'\n' {
                    at + 2
                } else {
                    at + 1
                };
            } else {
                start = at + 1;
            }
            self.write_newline()?;
        }
        Ok(())
    }

    fn finish_source(&mut self) -> std::io::Result<()> {
        if self.pending_cr {
            self.write_newline()?;
            self.pending_cr = false;
        } else if self.line_open {
            self.write_newline()?;
        }
        Ok(())
    }
}

fn copy_text_source<W: Write>(
    path: &Path,
    kind: TextKind,
    bom: usize,
    cancel: &AtomicBool,
    writer: &mut TextJoinWriter<'_, W>,
) -> Result<u64, String> {
    let mut input = File::open(path).map_err(|error| error.to_string())?;
    input
        .seek(SeekFrom::Start(bom as u64))
        .map_err(|error| error.to_string())?;
    let mut decoder = TextDecoder::new(kind);
    let mut raw = vec![0u8; TEXT_BUFFER];
    let mut decoded = String::new();
    let mut bytes = bom as u64;
    loop {
        cancelled(cancel)?;
        let read = match input.read(&mut raw) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result.map_err(|error| error.to_string())?,
        };
        decoded.clear();
        if read == 0 {
            decoder.push(&[], true, &mut decoded);
            if !decoded.is_empty() {
                writer.push(&decoded).map_err(|error| error.to_string())?;
            }
            break;
        }
        bytes += read as u64;
        decoder.push(&raw[..read], false, &mut decoded);
        if !decoded.is_empty() {
            writer.push(&decoded).map_err(|error| error.to_string())?;
        }
    }
    cancelled(cancel)?;
    Ok(bytes)
}

/// C# JoinOrderedFiles: concatenates the inputs in order into a temp file, then moves it to the result name (overwrite only with explicit consent).
/// Joining text files: rewrites every line with CRLF; the output encoding is the last file's (UTF-16BE becomes UTF-16LE), except that when a non-ANSI file exists
/// and the last one uses the system ANSI code page, UTF-16LE. The BOM follows the output encoding (none for ANSI). Progress is (files done, input bytes processed).
/// Original text join FUN_00465588: each file goes through TStringList.LoadFromFile with the encoding from FUN_0046541c and AddStrings, then
/// SaveToFile with the last encoding, or TEncoding.Unicode when some file was not the default and the last one is. Fixed: FUN_0046541c gives
/// FF FE and FE FF the same encoding (FUN_00523990, little-endian Unicode), so a big-endian file comes out garbled; NDR decodes it as UTF-16BE.
pub fn join_ordered_files(
    inputs: &[PathBuf],
    output: &Path,
    join_text: bool,
    allow_overwrite: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64, &Path),
) -> Result<PathBuf, String> {
    join_ordered_files_with_locale(
        inputs,
        output,
        join_text,
        allow_overwrite,
        cancel,
        progress,
        None,
    )
}

pub fn join_ordered_files_with_locale(
    inputs: &[PathBuf],
    output: &Path,
    join_text: bool,
    allow_overwrite: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64, &Path),
    language: Option<&crate::compat::Language>,
) -> Result<PathBuf, String> {
    if inputs.is_empty() {
        return Err(language.map_or_else(
            || "합칠 입력 파일이 없습니다.".to_owned(),
            |pack| Diag::JoinNoInput.render(Some(pack)),
        ));
    }
    let sources: Vec<PathBuf> = inputs
        .iter()
        .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone()))
        .collect();
    if sources.iter().any(|p| !p.is_file()) {
        return Err(language.map_or_else(
            || "입력 파일을 찾을 수 없습니다.".to_owned(),
            |pack| Diag::JoinMissingInput.render(Some(pack)),
        ));
    }
    let destination = std::path::absolute(output).map_err(|e| e.to_string())?;
    if sources
        .iter()
        .any(|p| names::equals_ignore_case_native(p.as_os_str(), destination.as_os_str()))
    {
        return Err(language.map_or_else(
            || "입력 파일을 결과 파일로 덮어쓸 수 없습니다.".to_owned(),
            |pack| Diag::JoinOverwriteInput.render(Some(pack)),
        ));
    }
    let directory = destination
        .parent()
        .filter(|d| d.is_dir())
        .ok_or_else(|| {
            language.map_or_else(
                || "결과 폴더를 찾을 수 없습니다.".to_owned(),
                |pack| Diag::JoinMissingDirectory.render(Some(pack)),
            )
        })?
        .to_path_buf();
    let kinds = if join_text {
        Some(
            sources
                .iter()
                .map(|s| inspect_text(s))
                .collect::<Result<Vec<_>, _>>()?,
        )
    } else {
        None
    };
    let mut temporary_name = std::ffi::OsString::from(".");
    temporary_name.push(destination.file_name().unwrap_or_default());
    temporary_name.push(format!(".{}.tmp", temporary_suffix()));
    let temporary = directory.join(temporary_name);
    let result = write_staged_file(&temporary, &destination, allow_overwrite, cancel, |out| {
        let mut processed = 0u64;
        if let Some(kinds) = &kinds {
            let non_default = kinds.iter().any(|(k, _)| *k != TextKind::Ansi);
            let last = kinds.last().map(|(k, _)| *k).unwrap_or(TextKind::Ansi);
            let output_kind = match (non_default, last) {
                (true, TextKind::Ansi) => TextKind::Utf16Le,
                (_, TextKind::Utf16Be) => TextKind::Utf16Le,
                (_, kind) => kind,
            };
            let preamble: &[u8] = match output_kind {
                TextKind::Ansi => &[],
                TextKind::Utf8 => &[0xEF, 0xBB, 0xBF],
                _ => &[0xFF, 0xFE],
            };
            let mut text_output = std::io::BufWriter::with_capacity(BUFFER, &mut *out);
            text_output.write_all(preamble).map_err(|e| e.to_string())?;
            let mut writer = TextJoinWriter::new(&mut text_output, output_kind);
            for (index, (source, (kind, bom))) in sources.iter().zip(kinds).enumerate() {
                cancelled(cancel)?;
                processed += copy_text_source(source, *kind, *bom, cancel, &mut writer)?;
                writer.finish_source().map_err(|error| error.to_string())?;
                progress(index as u64 + 1, processed, source);
            }
            drop(writer);
            text_output.flush().map_err(|e| e.to_string())?;
        } else {
            // Original join engine FUN_00464d2c: opens the result with CREATE_ALWAYS and copies each piece in order (progress kinds 4/3 = totals,
            // 0 = next piece, 1 = bytes, 2 = done; cancel = 0x4c7). Fixed: when the first piece ends in ".001" it reads its first 256 bytes and,
            // if the first '/' there follows a digit, skips every byte up to and including that '/' (FUN_008bc5a5 strchr 0x2f, SetFilePointer).
            // The original splitter (FUN_0046431c) writes no such header, so this cut real data (for example a text starting "2024/01/01");
            // NDR copies every byte.
            let mut buffer = vec![0u8; BUFFER];
            for (index, source) in sources.iter().enumerate() {
                let mut input = File::open(source).map_err(|e| e.to_string())?;
                loop {
                    cancelled(cancel)?;
                    let read = input.read(&mut buffer).map_err(|e| e.to_string())?;
                    if read == 0 {
                        break;
                    }
                    out.write_all(&buffer[..read]).map_err(|e| e.to_string())?;
                    processed += read as u64;
                    progress(index as u64, processed, source);
                }
                progress(index as u64 + 1, processed, source);
            }
        }
        Ok(())
    });
    result.map(|_| destination)
}

/// Delete only a staging file this operation actually created. A collision
/// during create_new must never remove another writer's existing file.
fn write_staged_file(
    temporary: &Path,
    destination: &Path,
    overwrite: bool,
    cancel: &AtomicBool,
    write: impl FnOnce(&mut File) -> Result<(), String>,
) -> Result<(), String> {
    cancelled(cancel)?;
    let mut target = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary)
        .map_err(|e| e.to_string())?;
    let result = write(&mut target).and_then(|_| {
        cancelled(cancel)?;
        target.sync_all().map_err(|e| e.to_string())?;
        cancelled(cancel)
    });
    drop(target);
    // The preflight check is advisory; the final move enforces overwrite policy.
    let result = result.and_then(|_| move_into_place(temporary, destination, overwrite));
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

/// Keep long paths independent of the machine's LongPathsEnabled policy.
/// Normalize ordinary paths before adding a verbatim prefix; preserve
/// native UTF-16 and caller-provided verbatim/device namespaces exactly.
fn move_path(path: &Path) -> Result<Vec<u16>, String> {
    use std::path::{Component, Prefix};
    let native_namespace = matches!(path.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::Verbatim(_) | Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(_)));
    let path = if native_namespace {
        std::borrow::Cow::Borrowed(path)
    } else {
        std::borrow::Cow::Owned(std::path::absolute(path).map_err(|e| e.to_string())?)
    };
    let mut encoded: Vec<u16> = path.as_os_str().encode_wide().collect();
    if encoded.contains(&0) {
        return Err("Path contains NUL".into());
    }
    if encoded.len() >= 260 {
        let prefix = match path.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(_) => Some((r"\\?\", 0)),
                Prefix::UNC(..) => Some((r"\\?\UNC\", 2)),
                _ => None,
            },
            _ => None,
        };
        if let Some((prefix, skip)) = prefix {
            let mut extended: Vec<u16> = prefix.encode_utf16().collect();
            extended.extend_from_slice(&encoded[skip..]);
            encoded = extended;
        }
    }
    encoded.push(0);
    Ok(encoded)
}

/// File.Move(temp, destination, allowOverwrite): MoveFileExW (with or without REPLACE_EXISTING).
fn move_into_place(from: &Path, to: &Path, overwrite: bool) -> Result<(), String> {
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MoveFileExW};
    let (a, b) = (move_path(from)?, move_path(to)?);
    // SAFETY: both paths are NUL-terminated and live through the call.
    if unsafe {
        MoveFileExW(
            a.as_ptr(),
            b.as_ptr(),
            if overwrite {
                MOVEFILE_REPLACE_EXISTING
            } else {
                0
            },
        )
    } == 0
    {
        Err(std::io::Error::last_os_error().to_string())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "ndr-split-{}-{}-{label}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn split_sizes_follow_the_original_reader() {
        assert_eq!(parse_split_size("1440 KB"), Some(1440 * 1024));
        assert_eq!(parse_split_size("5 mb"), Some(5 << 20), "upper-cased first");
        assert_eq!(
            parse_split_size("2.5 MB"),
            Some(2 << 20),
            "StrToInt64ExW stops at the dot"
        );
        assert_eq!(parse_split_size("100"), Some(100), "no unit: bytes");
        assert_eq!(parse_split_size("1g"), Some(1), "a bare G is not a unit");
        assert_eq!(parse_split_size("1GB"), Some(1 << 30));
        assert_eq!(parse_split_size("10 bytes"), Some(10));
        assert_eq!(original_size_value("분할 안함"), 0);
        assert_eq!(
            original_size_value(" 5 MB"),
            0,
            "a leading space ends the number at once"
        );
        assert_eq!(original_size_value("-3 KB"), -3072);
        assert_eq!(parse_split_size("0 MB"), None);
        assert_eq!(
            parse_split_size("-3 KB"),
            None,
            "Fixed: the original passed it on"
        );
        assert_eq!(parse_split_size("abc"), None);
        assert_eq!(default_split_size(1000), "720 KB");
        assert_eq!(default_split_size(3 * 1024 * 1024), "1440 KB");
        assert_eq!(default_split_size(30 * 1024 * 1024), "10 MB");
        assert_eq!(default_split_size(5 << 30), "100 MB");
        assert_eq!(part_count(10, 3), 4);
        assert_eq!(part_count(0, 3), 1);
    }

    #[test]
    fn split_and_join_round_trip_with_metadata() {
        let root = fixture("roundtrip");
        let source = root.join("data.bin");
        let payload: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(&source, &payload).unwrap();
        let cancel = AtomicBool::new(false);
        let mut ticks = 0;
        let result = split_file(&source, 4096, &root, &cancel, &mut |_, _, _| ticks += 1).unwrap();
        assert_eq!(
            result.parts,
            vec![
                root.join("data.001"),
                root.join("data.002"),
                root.join("data.003")
            ],
            "stem without the last extension"
        );
        assert_eq!(result.crc32, format!("{:X}", crc32fast::hash(&payload)));
        assert!(ticks > 0);
        assert_eq!(
            write_split_metadata(&result.parts[0], &source, result.source_size, &result.crc32)
                .unwrap(),
            Some(root.join("data.crc"))
        );
        assert_eq!(
            fs::read_to_string(root.join("data.crc")).unwrap(),
            format!(
                "filename=data.bin\r\nsize=10000\r\ncrc32={}\r\n",
                result.crc32
            )
        );
        assert!(
            split_file(&source, 4096, &root, &cancel, &mut |_, _, _| {})
                .unwrap_err()
                .contains("already exists"),
            "existing parts are refused before writing"
        );
        assert!(
            split_file(&source, 20_000, &root, &cancel, &mut |_, _, _| {})
                .unwrap()
                .parts
                .is_empty(),
            "smaller than one part: nothing"
        );
        let parts = find_numbered_parts(&root.join("data.001"));
        assert_eq!(parts.len(), 3);
        assert!(has_continuous_numbered_parts(&parts));
        assert!(
            find_numbered_parts(&root.join("data.002")).is_empty(),
            "legacy parts must start at 001"
        );
        assert_eq!(
            suggest_joined_file_name(&root.join("data.001")),
            "data.bin",
            "the .crc name"
        );
        // The original reads "<first>.crc" for any first file: joining data.crc itself proposes data.bin, not "data".
        assert_eq!(
            suggest_joined_file_name(&root.join("data.crc")),
            "data.bin",
            "a first file with a .crc next to it"
        );
        let joined = join_ordered_files(
            &parts,
            &root.join("out.bin"),
            false,
            false,
            &cancel,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!(fs::read(joined).unwrap(), payload);
        assert!(
            join_ordered_files(
                &parts,
                &root.join("out.bin"),
                false,
                false,
                &cancel,
                &mut |_, _, _| {}
            )
            .is_err(),
            "never replaces without consent"
        );
        assert!(
            join_ordered_files(
                &parts,
                &root.join("out.bin"),
                false,
                true,
                &cancel,
                &mut |_, _, _| {}
            )
            .is_ok(),
            "replaces with consent"
        );
        assert!(
            join_ordered_files(&parts, &parts[0], false, true, &cancel, &mut |_, _, _| {}).is_err(),
            "an input cannot be the output"
        );
        fs::remove_file(root.join("data.002")).unwrap();
        assert!(!has_continuous_numbered_parts(&find_numbered_parts(
            &root.join("data.001")
        )));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn split_metadata_refuses_existing_and_racing_collisions_without_leftovers() {
        let root = fixture("metadata-collision");
        let source = root.join("data.bin");
        let first = root.join("data.001");
        let metadata = root.join("data.crc");
        fs::write(&source, b"source").unwrap();
        fs::write(&first, b"part").unwrap();
        fs::write(&metadata, b"existing metadata").unwrap();

        let error = write_split_metadata(&first, &source, 6, "12345678").unwrap_err();
        assert!(error.contains("already exists"));
        assert_eq!(fs::read(&metadata).unwrap(), b"existing metadata");

        fs::remove_file(&metadata).unwrap();
        let error = write_split_metadata_with(&first, &source, 6, "12345678", |path| {
            fs::write(path, b"competitor metadata").unwrap();
        })
        .unwrap_err();
        assert!(!error.is_empty());
        assert_eq!(fs::read(&metadata).unwrap(), b"competitor metadata");
        assert!(
            fs::read_dir(&root)
                .unwrap()
                .flatten()
                .all(|entry| !entry.file_name().to_string_lossy().contains("split-crc")),
            "the staged metadata is removed after a failed commit"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn split_collision_during_write_preserves_competing_file_and_rolls_back_owned_parts() {
        for collision in [1, 2] {
            let root = fixture(&format!("concurrent-part-{collision}"));
            let source = root.join("data.bin");
            let payload = b"abcdefghijkl";
            fs::write(&source, payload).unwrap();
            let competing = root.join(format!("data.{collision:03}"));
            let mut injected = false;
            let result = split_file(
                &source,
                4,
                &root,
                &AtomicBool::new(false),
                &mut |_, _, part| {
                    if part == competing && !injected {
                        fs::write(&competing, b"created by another writer").unwrap();
                        injected = true;
                    }
                },
            );
            assert!(injected);
            assert!(result.is_err(), "a later collision must not be overwritten");
            assert_eq!(fs::read(&source).unwrap(), payload);
            assert_eq!(fs::read(&competing).unwrap(), b"created by another writer");
            let mut names: Vec<_> = fs::read_dir(&root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            names.sort();
            let mut expected = vec![
                source.file_name().unwrap().to_owned(),
                competing.file_name().unwrap().to_owned(),
            ];
            expected.sort();
            assert_eq!(
                names, expected,
                "remove only this job's earlier parts and staging files"
            );
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn move_paths_preserve_utf16_and_extend_only_long_dos_or_unc_paths() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        let tail = "x".repeat(280);
        for (raw, expected) in [
            (
                format!(r"C:\{tail}\file.bin"),
                format!(r"\\?\C:\{tail}\file.bin"),
            ),
            (
                format!(r"\\server\share\{tail}\file.bin"),
                format!(r"\\?\UNC\server\share\{tail}\file.bin"),
            ),
            (
                format!(r"\\?\C:\{tail}\file.bin"),
                format!(r"\\?\C:\{tail}\file.bin"),
            ),
            (
                format!(r"\\?\UNC\server\share\{tail}\file.bin"),
                format!(r"\\?\UNC\server\share\{tail}\file.bin"),
            ),
            (
                format!(r"\\.\C:\{tail}\file.bin"),
                format!(r"\\.\C:\{tail}\file.bin"),
            ),
        ] {
            assert_eq!(
                move_path(Path::new(&raw)).unwrap(),
                expected.encode_utf16().chain(Some(0)).collect::<Vec<_>>()
            );
        }
        let short = Path::new(r".\ordinary\..\file.bin");
        assert_eq!(
            move_path(short).unwrap(),
            std::path::absolute(short)
                .unwrap()
                .as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>()
        );
        let mut native: Vec<u16> = format!(r"\\?\C:\{tail}\").encode_utf16().collect();
        native.extend([0xd800, b'.' as u16, b'x' as u16]);
        let path = PathBuf::from(OsString::from_wide(&native));
        native.push(0);
        assert_eq!(
            move_path(&path).unwrap(),
            native,
            "verbatim native names must not pass through lossy Unicode"
        );
        assert!(move_path(Path::new("bad\0path")).is_err());
        assert!(move_path(Path::new("\\\\?\\C:\\bad\0path")).is_err());
    }

    #[test]
    fn split_join_and_collision_preserve_long_windows_paths() {
        let root = fixture("long-path");
        let mut deep = root.clone();
        while deep.as_os_str().encode_wide().count() < 320 {
            deep.push("long-directory-component-01234567890123456789");
        }
        fs::create_dir_all(&deep).unwrap();
        let source = deep.join("data.bin");
        let payload = b"abcdefghijkl";
        fs::write(&source, payload).unwrap();
        let cancel = AtomicBool::new(false);
        let result = split_file(&source, 4, &deep, &cancel, &mut |_, _, _| {}).unwrap();
        assert_eq!(result.parts.len(), 3);
        let joined = deep.join("joined.bin");
        join_ordered_files(
            &result.parts,
            &joined,
            false,
            false,
            &cancel,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!(fs::read(&joined).unwrap(), payload);
        fs::write(&joined, b"preserve existing").unwrap();
        assert!(
            join_ordered_files(
                &result.parts,
                &joined,
                false,
                false,
                &cancel,
                &mut |_, _, _| {}
            )
            .is_err()
        );
        assert_eq!(fs::read(&joined).unwrap(), b"preserve existing");
        join_ordered_files(
            &result.parts,
            &joined,
            false,
            true,
            &cancel,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!(fs::read(&joined).unwrap(), payload);
        for part in result.parts {
            fs::remove_file(part).unwrap();
        }
        let competing = deep.join("data.002");
        let mut injected = false;
        assert!(
            split_file(&source, 4, &deep, &cancel, &mut |_, _, part| {
                if part == competing && !injected {
                    fs::write(&competing, b"other writer").unwrap();
                    injected = true;
                }
            })
            .is_err()
        );
        assert!(injected);
        assert_eq!(fs::read(&source).unwrap(), payload);
        assert_eq!(fs::read(&competing).unwrap(), b"other writer");
        assert!(!deep.join("data.001").exists());
        assert_eq!(
            fs::read_dir(&deep).unwrap().count(),
            3,
            "no staging files or other parts survive"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn split_cancel_after_last_write_does_not_publish_a_part() {
        let root = fixture("cancel-before-commit");
        let source = root.join("data.bin");
        fs::write(&source, b"abcdefgh").unwrap();
        let cancel = AtomicBool::new(false);
        let mut committed = 0;
        let result = split_file(&source, 4, &root, &cancel, &mut |parts, _, _| {
            committed = committed.max(parts);
            cancel.store(true, Ordering::Relaxed);
        });
        assert!(result.is_err());
        assert_eq!(committed, 0);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert_eq!(fs::read(&source).unwrap(), b"abcdefgh");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn staging_collision_and_cancellation_preserve_other_writers() {
        let root = fixture("staging-ownership");
        let temporary = root.join("competing.tmp");
        let destination = root.join("output.bin");
        fs::write(&temporary, b"other staging data").unwrap();
        fs::write(&destination, b"original output").unwrap();
        let cancel = AtomicBool::new(false);
        let mut wrote = false;
        let result = write_staged_file(&temporary, &destination, true, &cancel, |_| {
            wrote = true;
            Ok(())
        });
        assert!(result.is_err());
        assert!(!wrote);
        assert_eq!(fs::read(&temporary).unwrap(), b"other staging data");
        assert_eq!(fs::read(&destination).unwrap(), b"original output");
        fs::remove_file(&temporary).unwrap();
        assert!(
            write_staged_file(&temporary, &destination, false, &cancel, |file| {
                file.write_all(b"new output").map_err(|e| e.to_string())
            })
            .is_err()
        );
        assert!(!temporary.exists());
        assert_eq!(fs::read(&destination).unwrap(), b"original output");
        assert!(
            write_staged_file(&temporary, &destination, true, &cancel, |file| {
                file.write_all(b"cancelled output")
                    .map_err(|e| e.to_string())?;
                cancel.store(true, Ordering::Relaxed);
                Ok(())
            })
            .is_err()
        );
        assert!(!temporary.exists());
        assert_eq!(fs::read(&destination).unwrap(), b"original output");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn split_and_join_preserve_unpaired_utf16_filenames() {
        use std::{ffi::OsString, os::windows::ffi::OsStringExt};
        let root = fixture("native-names");
        let directory = root.join(OsString::from_wide(&[b'd' as u16, 0xd800]));
        fs::create_dir(&directory).unwrap();
        let source_name = OsString::from_wide(&[
            b'x' as u16,
            0xd801,
            b'.' as u16,
            b'b' as u16,
            b'i' as u16,
            b'n' as u16,
        ]);
        let source = directory.join(source_name);
        let payload = b"abcdefghijkl";
        fs::write(&source, payload).unwrap();
        let cancel = AtomicBool::new(false);
        let split = split_file(&source, 4, &directory, &cancel, &mut |_, _, _| {}).unwrap();
        assert_eq!(split.parts.len(), 3);
        for (index, part) in split.parts.iter().enumerate() {
            let mut expected = vec![b'x' as u16, 0xd801];
            expected.extend(format!(".{:03}", index + 1).encode_utf16());
            assert_eq!(
                part.file_name().unwrap().encode_wide().collect::<Vec<_>>(),
                expected
            );
        }
        let output = directory.join(OsString::from_wide(&[
            b'x' as u16,
            0xd802,
            b'.' as u16,
            b'b' as u16,
            b'i' as u16,
            b'n' as u16,
        ]));
        join_ordered_files(
            &split.parts,
            &output,
            false,
            false,
            &cancel,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!(fs::read(&output).unwrap(), payload);
        assert_eq!(fs::read(&source).unwrap(), payload);
        fs::remove_file(&output).unwrap();
        // These distinct native names both become x-replacement-character.bin
        // under lossy conversion. They must not be mistaken for the same input.
        join_ordered_files(
            std::slice::from_ref(&source),
            &output,
            false,
            false,
            &cancel,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!(fs::read(&output).unwrap(), payload);
        assert_eq!(fs::read(&source).unwrap(), payload);
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 5);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn text_join_preserves_mixed_newlines_invalid_utf16_and_cancelled_output() {
        let root = fixture("text-encoding-boundaries");
        let utf8 = root.join("utf8.txt");
        let utf16 = root.join("utf16be.txt");
        fs::write(&utf8, b"\xef\xbb\xbfone\r\ntwo\r\n\n").unwrap();
        let mut bytes = vec![0xfe, 0xff];
        bytes.extend(
            "\r\u{d55c}\u{ae00}\n\u{1f600}\r\n"
                .encode_utf16()
                .chain([0xd800, 10])
                .flat_map(u16::to_be_bytes),
        );
        bytes.push(0xff); // Preserve the legacy rule of ignoring an incomplete final unit.
        fs::write(&utf16, bytes).unwrap();
        let cancel = AtomicBool::new(false);
        let out16 = root.join("joined16.txt");
        join_ordered_files(
            &[utf8.clone(), utf16.clone()],
            &out16,
            true,
            false,
            &cancel,
            &mut |_, _, _| {},
        )
        .unwrap();
        let mut expected16 = vec![0xff, 0xfe];
        expected16.extend(
            "one\r\ntwo\r\n\r\n\r\n\u{d55c}\u{ae00}\r\n\u{1f600}\r\n\u{fffd}\r\n"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        assert_eq!(fs::read(&out16).unwrap(), expected16);
        let out8 = root.join("joined8.txt");
        join_ordered_files(
            &[utf16.clone(), utf8.clone()],
            &out8,
            true,
            false,
            &cancel,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!(
            fs::read(&out8).unwrap(),
            "\u{feff}\r\n\u{d55c}\u{ae00}\r\n\u{1f600}\r\n\u{fffd}\r\none\r\ntwo\r\n\r\n"
                .as_bytes()
        );
        fs::write(&out8, b"preserved output").unwrap();
        assert!(
            join_ordered_files(
                &[utf8, utf16],
                &out8,
                true,
                true,
                &cancel,
                &mut |_, _, _| {
                    cancel.store(true, Ordering::Relaxed);
                }
            )
            .is_err()
        );
        assert_eq!(fs::read(&out8).unwrap(), b"preserved output");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 4);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn text_join_reads_and_writes_the_system_ansi_code_page() {
        let Some(first) = ansi_bytes("한글\n테스트") else {
            return;
        };
        let Some(second) = ansi_bytes("끝") else {
            return;
        };
        let expected = ansi_bytes("한글\r\n테스트\r\n끝\r\n").unwrap();
        let root = fixture("text-cp949");
        let first_path = root.join("first.txt");
        let second_path = root.join("second.txt");
        fs::write(&first_path, first).unwrap();
        fs::write(&second_path, second).unwrap();
        let cancel = AtomicBool::new(false);
        let output = root.join("joined.txt");
        join_ordered_files(
            &[first_path, second_path],
            &output,
            true,
            false,
            &cancel,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!(fs::read(&output).unwrap(), expected);
        assert!(!fs::read(&output).unwrap().contains(&b'?'));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn text_join_streams_across_utf8_and_utf16_chunk_boundaries() {
        let root = fixture("text-chunk-boundaries");
        let cancel = AtomicBool::new(false);

        let prefix = "A".repeat(TEXT_BUFFER - 1);
        let utf8_text = format!("{prefix}한\nend\n");
        let utf8_path = root.join("utf8.txt");
        let mut utf8_bytes = vec![0xEF, 0xBB, 0xBF];
        utf8_bytes.extend_from_slice(utf8_text.as_bytes());
        fs::write(&utf8_path, utf8_bytes).unwrap();
        let utf8_output = root.join("utf8-joined.txt");
        join_ordered_files(
            &[utf8_path],
            &utf8_output,
            true,
            false,
            &cancel,
            &mut |_, _, _| {},
        )
        .unwrap();
        let mut expected_utf8 = vec![0xEF, 0xBB, 0xBF];
        expected_utf8.extend_from_slice(format!("{prefix}한\r\nend\r\n").as_bytes());
        assert_eq!(fs::read(&utf8_output).unwrap(), expected_utf8);

        // The odd-sized reader ends the second block immediately after a
        // surrogate, so both a UTF-16 unit and a surrogate pair cross reads.
        let prefix_units = TEXT_BUFFER - 1;
        let utf16_text = format!("{}😀\nZ\n", "A".repeat(prefix_units));
        let utf16_path = root.join("utf16.txt");
        let mut utf16_bytes = vec![0xFF, 0xFE];
        utf16_bytes.extend(utf16_text.encode_utf16().flat_map(u16::to_le_bytes));
        fs::write(&utf16_path, utf16_bytes).unwrap();
        let utf16_output = root.join("utf16-joined.txt");
        join_ordered_files(
            &[utf16_path],
            &utf16_output,
            true,
            false,
            &cancel,
            &mut |_, _, _| {},
        )
        .unwrap();
        let mut expected_utf16 = vec![0xFF, 0xFE];
        expected_utf16.extend(
            format!("{}😀\r\nZ\r\n", "A".repeat(prefix_units))
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        assert_eq!(fs::read(&utf16_output).unwrap(), expected_utf16);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn text_join_keeps_a_double_byte_ansi_character_across_chunk_boundary() {
        let Some(korean) = ansi_bytes("한") else {
            return;
        };
        let prefix = "A".repeat(TEXT_BUFFER - 1);
        let mut content = prefix.as_bytes().to_vec();
        content.extend_from_slice(&korean);
        content.extend_from_slice(&ansi_bytes("\n끝\n").unwrap());
        let expected = ansi_bytes(&format!("{prefix}한\r\n끝\r\n")).unwrap();

        let root = fixture("text-ansi-boundary");
        let input = root.join("ansi.txt");
        fs::write(&input, content).unwrap();
        let cancel = AtomicBool::new(false);
        let output = root.join("joined.txt");
        join_ordered_files(&[input], &output, true, false, &cancel, &mut |_, _, _| {}).unwrap();
        assert_eq!(fs::read(&output).unwrap(), expected);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn names_and_text_join_follow_the_csharp_rules() {
        let root = fixture("text");
        assert_eq!(
            split_prefix(&root, ".bashrc"),
            root.join(".bashrc"),
            "an empty stem keeps the whole name"
        );
        assert_eq!(
            split_prefix(&root, "movie.part 1"),
            root.join("movie.part 1"),
            "an extension with a space is kept"
        );
        assert_eq!(
            suggest_joined_file_name(Path::new("C:/x/movie.mkv.part3")),
            "movie.mkv"
        );
        assert_eq!(
            suggest_joined_file_name(Path::new("C:/x/notes.txt")),
            "notes",
            "original: the name without its extension"
        );
        assert_eq!(suggest_joined_file_name(Path::new("C:/x/README")), "README");
        fs::write(root.join("a.txt"), b"one\ntwo").unwrap();
        fs::write(root.join("b.txt"), b"three\r\n").unwrap();
        let cancel = AtomicBool::new(false);
        join_ordered_files(
            &[root.join("a.txt"), root.join("b.txt")],
            &root.join("ab.txt"),
            true,
            false,
            &cancel,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!(
            fs::read(root.join("ab.txt")).unwrap(),
            b"one\r\ntwo\r\nthree\r\n",
            "ASCII in, ASCII out, CRLF lines"
        );
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("가\n".encode_utf16().flat_map(u16::to_le_bytes));
        fs::write(root.join("c.txt"), utf16).unwrap();
        let mut ticks = Vec::new();
        let input_bytes = fs::metadata(root.join("c.txt")).unwrap().len();
        join_ordered_files(
            &[root.join("c.txt"), root.join("a.txt")],
            &root.join("ca.txt"),
            true,
            false,
            &cancel,
            &mut |files, bytes, _| ticks.push((files, bytes)),
        )
        .unwrap();
        assert_eq!(
            ticks,
            vec![(1, input_bytes), (2, input_bytes + 7)],
            "progress counts input bytes, not UTF-16 output or added CRLF"
        );
        let expected: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain(
                "가\r\none\r\ntwo\r\n"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes),
            )
            .collect();
        assert_eq!(
            fs::read(root.join("ca.txt")).unwrap(),
            expected,
            "non-ASCII input with an ASCII last file: UTF-16LE"
        );
        fs::remove_dir_all(root).unwrap();
    }
}
