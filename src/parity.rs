//! Screen-independent behavior rules of C# NDR (the earlier port of the original NexusFile).
//! Each function comment notes the original function address and the C# NDR name.
use crate::names;
use std::collections::BTreeSet;

/// FUN_00485bbc(focusedOnly false), C# `OpenAllSelectedItems`: marked items in list order, otherwise the focused item.
/// The Rust list has no ".." or drive rows, so their exclusion rules are not needed.
pub fn collect_items(len: usize, marked: &BTreeSet<usize>, cursor: Option<usize>) -> Vec<usize> {
    collect_ordered_items(len, marked.iter().copied(), cursor)
}
/// The same cursor fallback for an ordered, distinct stream of marked rows.
pub fn collect_ordered_items(
    len: usize,
    marked: impl Iterator<Item = usize>,
    cursor: Option<usize>,
) -> Vec<usize> {
    let marked: Vec<usize> = marked.filter(|index| *index < len).collect();
    if !marked.is_empty() {
        return marked;
    }
    cursor.filter(|index| *index < len).into_iter().collect()
}

/// Tag of CopyPathToClipboard (0x43317c): 0 full path, 1 file name, 2 path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathPart {
    Full,
    Name,
    Folder,
}

/// Where an item lives. Local uses shlwapi rules, archives the C# NDR "archive!/entry" form, remote '/' paths.
#[derive(Clone, Debug)]
pub enum ItemPath<'a> {
    Local(&'a str),
    Archive {
        archive: &'a str,
        key: &'a str,
        name: &'a str,
    },
    Remote(&'a str),
}

fn part_of(item: &ItemPath<'_>, part: PathPart) -> String {
    match *item {
        ItemPath::Local(path) => match part {
            PathPart::Full => path.into(),
            PathPart::Name => names::find_file_name(path),
            PathPart::Folder => names::remove_file_spec(path),
        },
        ItemPath::Archive { archive, key, name } => {
            let trimmed = key.trim_end_matches('/');
            let folder = trimmed.rfind('/').map_or("", |at| &trimmed[..at]);
            match part {
                PathPart::Full => format!("{archive}!/{key}"),
                PathPart::Name => name.into(),
                PathPart::Folder => format!("{archive}!/{folder}"),
            }
        }
        ItemPath::Remote(path) => {
            let trimmed = path.trim_end_matches('/');
            let at = trimmed.rfind('/');
            match part {
                PathPart::Full => path.into(),
                PathPart::Name => at.map_or(trimmed, |at| &trimmed[at + 1..]).into(),
                PathPart::Folder => match at {
                    Some(0) | None => "/".into(),
                    Some(at) => trimmed[..at].into(),
                },
            }
        }
    }
}

/// CopyPathToClipboard (0x43317c), C# `CopyPathToClipboard`: nothing is copied without items (None). Shift doubles the backslashes.
/// Joined with CRLF, no trailing line break.
pub fn copy_path_text(
    items: &[ItemPath<'_>],
    part: PathPart,
    escape_backslashes: bool,
) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let lines: Vec<String> = items
        .iter()
        .map(|item| part_of(item, part))
        .map(|line| {
            if escape_backslashes {
                line.replace('\\', "\\\\")
            } else {
                line
            }
        })
        .collect();
    Some(lines.join("\r\n").trim_end_matches(['\r', '\n']).to_owned())
}

/// FUN_00437828, C# `OriginalFindInList`: from the item after the cursor to the end, then from the start up to the cursor.
/// With prefix, StrCmpNIW prefix match, otherwise StrStrIW substring match (empty text finds nothing). Without a cursor the first item is used (NDR difference).
pub fn find_in_list(
    names: &[String],
    cursor: Option<usize>,
    text: &str,
    prefix: bool,
) -> Option<usize> {
    find_in_list_by(names, String::as_str, cursor, text, prefix)
}

/// Search the immutable row snapshot without cloning all filenames.
/// Retain the original wraparound order, including the current row last.
pub fn find_in_list_by<T>(
    names: &[T],
    name: impl Fn(&T) -> &str,
    cursor: Option<usize>,
    text: &str,
    prefix: bool,
) -> Option<usize> {
    if names.is_empty() {
        return None;
    }
    let start = cursor.unwrap_or(0).min(names.len() - 1);
    let mut matcher = names::ListNameMatcher::new(text, prefix);
    (start + 1..names.len())
        .chain(0..=start)
        .find(|&index| matcher.matches(name(&names[index])))
}

/// Same native comparison and wrap order, with bounded cancellation checks
/// for a background search over an immutable listing snapshot.
pub fn find_in_list_by_cancel<T>(
    names: &[T],
    name: impl Fn(&T) -> &str,
    cursor: Option<usize>,
    text: &str,
    prefix: bool,
    cancel: &std::sync::atomic::AtomicBool,
) -> Option<usize> {
    use std::sync::atomic::Ordering;
    if names.is_empty() || cancel.load(Ordering::Relaxed) {
        return None;
    }
    let start = cursor.unwrap_or(0).min(names.len() - 1);
    let mut matcher = names::ListNameMatcher::new(text, prefix);
    for (step, index) in (start + 1..names.len()).chain(0..=start).enumerate() {
        if step % 128 == 0 && cancel.load(Ordering::Relaxed) {
            return None;
        }
        if matcher.matches(name(&names[index])) {
            return (!cancel.load(Ordering::Relaxed)).then_some(index);
        }
    }
    None
}

#[cfg(test)]
fn legacy_find_in_list(
    names: &[String],
    cursor: Option<usize>,
    text: &str,
    prefix: bool,
) -> Option<usize> {
    if names.is_empty() {
        return None;
    }
    let start = cursor.unwrap_or(0).min(names.len() - 1);
    (1..=names.len())
        .map(|offset| (start + offset) % names.len())
        .find(|&index| {
            if prefix {
                names::starts_with_ignore_case(&names[index], text)
            } else {
                names::contains_ignore_case(&names[index], text)
            }
        })
}

#[test]
fn borrowed_find_preserves_native_comparison_and_wraparound() {
    let mut names: Vec<String> = [
        "",
        "..",
        "alpha",
        "aLPHABET",
        "xALPHA",
        "\u{d55c}\u{ae00}",
        "\u{0130}stanbul",
        "i\u{0307}stanbul",
        "\u{212a}ey",
        "\u{03a3}",
        "\u{03c2}",
        "\u{1f680}",
        "nul\0tail",
        "\0",
        "short",
    ]
    .iter()
    .map(|s| (*s).into())
    .collect();
    names.push(format!("{}-end", "\u{1f680}".repeat(330)));
    for n in 0..=names.len() {
        let names = &names[..n];
        for cursor in std::iter::once(None).chain((0..=n + 2).map(Some)) {
            for prefix in [false, true] {
                for text in [
                    "",
                    "\0",
                    "a",
                    "ALPHA",
                    "bet",
                    "\u{d55c}",
                    "\u{0130}",
                    "\u{03c2}",
                    "\u{03c3}",
                    "k",
                    "\u{212a}",
                    "\u{1f680}",
                    "end",
                    "missing",
                    "nul\0tail",
                ] {
                    assert_eq!(
                        find_in_list_by(names, String::as_str, cursor, text, prefix),
                        legacy_find_in_list(names, cursor, text, prefix),
                        "{cursor:?} {text:?} {prefix}"
                    );
                }
            }
        }
    }
}

#[test]
fn cancellable_find_preserves_native_order_and_checks_cancellation() {
    use std::{
        cell::Cell,
        sync::atomic::{AtomicBool, Ordering},
    };
    let names: Vec<_> = (0..4096)
        .map(|i| format!("file-{i:05}.txt"))
        .chain(["\u{ac00}\u{03a3}.txt".into(), "NUL\0tail".into()])
        .collect();
    let cancel = AtomicBool::new(false);
    for cursor in [None, Some(0), Some(4095), Some(usize::MAX)] {
        for text in [
            "file-04095",
            "FILE-00",
            "\u{ac00}\u{03c3}",
            "NUL\0",
            "",
            "absent",
        ] {
            for prefix in [true, false] {
                assert_eq!(
                    find_in_list_by_cancel(&names, String::as_str, cursor, text, prefix, &cancel),
                    find_in_list(&names, cursor, text, prefix)
                );
            }
        }
    }
    let calls = Cell::new(0usize);
    let result = find_in_list_by_cancel(
        &names,
        |name| {
            calls.set(calls.get() + 1);
            if calls.get() == 7 {
                cancel.store(true, Ordering::Relaxed);
            }
            name.as_str()
        },
        Some(0),
        "absent",
        false,
        &cancel,
    );
    assert!(result.is_none());
    assert!(calls.get() <= 128);
    assert_eq!(
        find_in_list_by_cancel(&names, String::as_str, Some(0), "file", false, &cancel),
        None
    );
}

#[test]
#[ignore = "explicit owned directory file-list search A/B"]
fn borrowed_find_actual_directory_ab_benchmark() {
    use std::time::Instant;
    let root =
        std::path::PathBuf::from(std::env::var_os("NDR_FIND_QA_DIR").expect("owned directory"));
    let mut names: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|r| r.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort_unstable();
    assert!(names.len() >= 20000);
    let hit = names[1].clone();
    for (label, text, prefix, cursor) in [
        ("early_hit", hit.as_str(), true, Some(0)),
        (
            "substring_miss",
            "absent-unique-search-marker-123884",
            false,
            Some(names.len() / 2),
        ),
        (
            "prefix_miss",
            "absent-unique-search-marker-123884",
            true,
            Some(names.len() / 2),
        ),
        (
            "unicode_miss",
            "\u{d55c}\u{ae00}-not-found-123884",
            false,
            Some(names.len() / 2),
        ),
    ] {
        let expected = legacy_find_in_list(&names, cursor, text, prefix);
        if label == "early_hit" {
            assert_eq!(expected, Some(1));
        } else {
            assert_eq!(expected, None);
        }
        let mut times = [Vec::new(), Vec::new()];
        for round in 0..7 {
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let t = Instant::now();
                let actual = if mode == 0 {
                    let snapshot = names.clone();
                    legacy_find_in_list(&snapshot, cursor, text, prefix)
                } else {
                    find_in_list_by(&names, String::as_str, cursor, text, prefix)
                };
                let elapsed = t.elapsed().as_secs_f64() * 1000.;
                assert_eq!(actual, expected);
                times[mode].push(elapsed);
            }
        }
        for t in &mut times {
            t.sort_by(f64::total_cmp);
        }
        println!(
            "FIND_LIST_AB case={label} rows={} old_ms={:.6} new_ms={:.6}",
            names.len(),
            times[0][3],
            times[1][3]
        );
    }
}

/// miFindNextClick (0x437cd8, internal FindNext), the search C# `FindNextQuickSearchMatch` chooses:
/// a prefix search when quick search text is being typed, otherwise a substring search with the last find string, nothing when neither exists.
pub fn find_next_query<'a>(typed: &'a str, last_find: &'a str) -> Option<(&'a str, bool)> {
    if !typed.is_empty() {
        Some((typed, true))
    } else if !last_find.is_empty() {
        Some((last_find, false))
    } else {
        None
    }
}

/// r62 internal commands (#NAME), the table of C# `ExecuteFunctionKeyMacroAsync`. Returns a menu command ID or a special action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InternalCommand {
    None,
    CopyToOther {
        source: usize,
        moving: bool,
    },
    CopyActiveToOther {
        moving: bool,
    },
    FindNext,
    ExchangePath,
    ShowPathHistory,
    FocusAddressBar,
    SelectAll {
        with_folders: bool,
    },
    SelectCurrentAndMove,
    /// Original internal command 0x2a "Select": flips only the cursor item's selection (the cursor stays).
    SelectCurrent,
    DeselectAll,
    CloseTab,
    Back,
    Forward,
    NewTab,
    FavoritesMenu,
    Menu(&'static str),
    Unknown,
}

/// Picks the same action as the C# table from the name part of "#name[:argument]" (case-insensitive). 0 = left, 1 = right pane.
pub fn internal_command(name: &str) -> InternalCommand {
    use InternalCommand::*;
    let name = name
        .split(':')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    match name.as_str() {
        "NONE" => None,
        "COPYTOLEFT" => CopyToOther {
            source: 1,
            moving: false,
        },
        "COPYTORIGHT" => CopyToOther {
            source: 0,
            moving: false,
        },
        "MOVETOLEFT" => CopyToOther {
            source: 1,
            moving: true,
        },
        "MOVETORIGHT" => CopyToOther {
            source: 0,
            moving: true,
        },
        "FINDNEXT" => FindNext,
        "EXCHANGEPATH" => ExchangePath,
        "SHOWPATHHISTORY" => ShowPathHistory,
        "FOCUSADDRESSBAR" => FocusAddressBar,
        "SELECTALL" => SelectAll {
            with_folders: false,
        },
        "SELECTALLWITHFOLDER" => SelectAll { with_folders: true },
        "SELECTCURRANDMOVE" => SelectCurrentAndMove,
        "DESELECTALL" => DeselectAll,
        "CLOSETAB" => CloseTab,
        "BACK" => Back,
        "FORWARD" => Forward,
        "NEWTAB" => NewTab,
        "FAVORITES" => FavoritesMenu,
        "OPEN" => Menu("open"),
        "OPENWITHPARAM" => Menu("openWithParameters"),
        "COPYTO" => Menu("copyToFolder"),
        "MOVETO" => Menu("moveToFolder"),
        "COPY" | "EDITCOPY" => Menu("copy"),
        "CUT" | "EDITCUT" => Menu("cut"),
        "PASTE" | "EDITPASTE" => Menu("paste"),
        "DELETE" => Menu("deletePermanent"),
        "RECYCLEBIN" => Menu("deleteRecycle"),
        "SHRED" => Menu("shred"),
        "RENAME" => Menu("rename"),
        "ADVRENAME" => Menu("advancedRename"),
        "CHANGEATTR" => Menu("attributes"),
        "PROPERTIES" => Menu("properties"),
        "EDITDESCRIPTION" => Menu("description"),
        "NEWFOLDER" => Menu("newFolder"),
        "REFRESH" => Menu("refresh"),
        "GOTODESKTOP" => Menu("desktop"),
        "GOTODOCUMENTS" => Menu("documents"),
        "GOTOMUSIC" => Menu("music"),
        "GOTOPICTURES" => Menu("pictures"),
        "GOTOVIDEOS" => Menu("videos"),
        "GOTODOWNLOADS" => Menu("downloads"),
        "VIEW" => Menu("textView"),
        "EDIT" => Menu("textEdit"),
        "ADDTOARCHIVE" => Menu("archiveAdd"),
        "EXTRACT" => Menu("extractSelected"),
        "AUTOEXTRACT" => Menu("extractAuto"),
        "NETWORKDIALOG" => Menu("browseNetwork"),
        "SELECTSAMENAME" => Menu("selectSameName"),
        "SELECTSAMEEXT" => Menu("selectSameExt"),
        // Original FUN_00443f14 case 0x2a: Select(ItemIndex, !selected). (The C# table opened advancedSelect.)
        "SELECT" => SelectCurrent,
        "FTPSITEMANAGER" => Menu("sites"),
        "OPENALLSELECTED" => Menu("openAll"),
        // Fixed: the jump table of original FUN_00443f14 maps 0x2f (OpenAllSelected) and 0x30 (FolderTree) to a do-nothing slot (0x4446dc).
        // Following the function key name (FUNC_FOLDERTREE "folder tree"), it opens the F10 folder picker window (miFolderTreeClick).
        "FOLDERTREE" => Menu("folderTree"),
        "GOTOROOT" => Menu("goRoot"),
        "GOTOPARENT" => Menu("goParent"),
        "GOTOLASTDEST" => Menu("goLastDestination"),
        "INVERTSELECTION" => Menu("invertSelection"),
        "COMMANDLINE" => Menu("command"),
        "SPLITFILE" => Menu("split"),
        "JOINFILES" => Menu("join"),
        "OPENRECYCLEBIN" => Menu("openRecycle"),
        _ => Unknown,
    }
}

/// C# QuickFilterAsync (Enter in the toolbar quick search or search field): trims spaces; empty clears the filter,
/// text with '*' or '?' is used as is, otherwise "*text*".
pub fn quick_filter_pattern(query: &str) -> String {
    let query = query.trim();
    if query.is_empty() {
        String::new()
    } else if query.contains(['*', '?']) {
        query.into()
    } else {
        format!("*{query}*")
    }
}

/// FilterPattern of C# RefreshPaneAsync: visible when any ';'-separated mask matches (an empty pattern shows everything).
pub fn matches_filter(pattern: &str, name: &str) -> bool {
    CompiledFilter::new(pattern).matches(name)
}

/// ASCII-folded byte substring search. Check the first byte before comparing
/// a candidate suffix, and use the existing SIMD memchr dependency on longer
/// names. Unicode matching callers still use their original folding path.
pub fn ascii_contains_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, tail)) = needle.split_first() else {
        return true;
    };
    let Some(last) = haystack.len().checked_sub(needle.len()) else {
        return false;
    };
    let lo = first.to_ascii_lowercase();
    let hi = first.to_ascii_uppercase();
    let starts = &haystack[..=last];
    let matches = |i: usize| haystack[i + 1..i + needle.len()].eq_ignore_ascii_case(tail);
    if starts.len() < 32 {
        starts
            .iter()
            .enumerate()
            .any(|(i, &b)| (b == lo || b == hi) && matches(i))
    } else if lo == hi {
        memchr::memchr_iter(lo, starts).any(matches)
    } else {
        memchr::memchr2_iter(lo, hi, starts).any(matches)
    }
}

#[test]
fn ascii_substring_candidate_scan_matches_reference() {
    let alphabet = b"aAbBcC0123.-_\x80\xff";
    let mut seed = 27u32;
    let mut bytes = |n: usize| -> Vec<u8> {
        (0..n)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                alphabet[(seed as usize >> 16) % alphabet.len()]
            })
            .collect()
    };
    for len in [0, 1, 3, 15, 31, 32, 33, 63, 64, 128, 260] {
        for n in [0, 1, 2, 3, 8, 16, 32, 64, 261] {
            for _ in 0..25 {
                let h = bytes(len);
                let p = bytes(n);
                let expected =
                    p.is_empty() || h.windows(p.len()).any(|w| w.eq_ignore_ascii_case(&p));
                assert_eq!(ascii_contains_ignore_case(&h, &p), expected);
                if n > 0 && n <= len {
                    let start = (len - n) / 2;
                    assert!(ascii_contains_ignore_case(&h, &h[start..start + n]));
                }
            }
        }
    }
}

/// Parse the list mask once instead of once per row.
pub struct CompiledFilter {
    masks: Vec<CompiledMask>,
}
struct CompiledMask {
    tokens: Vec<Token>,
    ascii: Option<AsciiMask>,
}
enum AsciiMask {
    All,
    Exact(Vec<u8>),
    Prefix(Vec<u8>),
    Suffix(Vec<u8>),
    Contains(Vec<u8>),
}
impl AsciiMask {
    fn compile(tokens: &[Token]) -> Option<Self> {
        if tokens.is_empty() {
            return None;
        }
        if tokens.iter().all(|t| *t == Token::Star) {
            return Some(Self::All);
        }
        let leading = tokens.first() == Some(&Token::Star);
        let trailing = tokens.last() == Some(&Token::Star);
        let middle = &tokens[usize::from(leading)..tokens.len() - usize::from(trailing)];
        let bytes = middle
            .iter()
            .map(|t| match t {
                Token::Char(c) if c.is_ascii() => Some(*c as u8),
                _ => None,
            })
            .collect::<Option<Vec<u8>>>()?;
        if bytes.is_empty() {
            return None;
        }
        Some(match (leading, trailing) {
            (false, false) => Self::Exact(bytes),
            (false, true) => Self::Prefix(bytes),
            (true, false) => Self::Suffix(bytes),
            (true, true) => Self::Contains(bytes),
        })
    }
    fn matches(&self, name: &[u8]) -> bool {
        if name.is_empty() {
            return false;
        }
        match self {
            Self::All => true,
            Self::Exact(p) => name.eq_ignore_ascii_case(p),
            Self::Prefix(p) => name
                .get(..p.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(p)),
            Self::Suffix(p) => name
                .len()
                .checked_sub(p.len())
                .is_some_and(|n| name[n..].eq_ignore_ascii_case(p)),
            Self::Contains(p) => ascii_contains_ignore_case(name, p),
        }
    }
}
impl CompiledFilter {
    pub fn new(pattern: &str) -> Self {
        Self {
            masks: pattern
                .split(';')
                .map(str::trim)
                .filter(|mask| !mask.is_empty())
                .map(|mask| {
                    let tokens = expression_tokens(mask);
                    let ascii = AsciiMask::compile(&tokens);
                    CompiledMask { tokens, ascii }
                })
                .collect(),
        }
    }
    pub fn matches(&self, name: &str) -> bool {
        if self.masks.is_empty() {
            return true;
        }
        let ascii = name.is_ascii();
        self.masks.iter().any(|mask| {
            if ascii && let Some(fast) = &mask.ascii {
                fast.matches(name.as_bytes())
            } else {
                match_tokens(&mask.tokens, name)
            }
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Token {
    Star,
    One,
    Char(char),
}

/// .NET FileSystemName.MatchesSimpleExpression(mask, name, ignoreCase: true): '*' is zero or more characters, '?' exactly one,
/// '\' takes the next character literally. Empty masks or names do not match. Case uses ordinal upper-case comparison (OrdinalIgnoreCase).
pub fn matches_simple_expression(mask: &str, name: &str) -> bool {
    match_tokens(&expression_tokens(mask), name)
}

fn ordinal_upper(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_uppercase();
    }
    let mut mapped = c.to_uppercase();
    match (mapped.next(), mapped.next()) {
        (Some(single), None) => single,
        _ => c,
    }
}

fn expression_tokens(mask: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = mask.chars();
    while let Some(c) = chars.next() {
        tokens.push(match c {
            '*' => Token::Star,
            '?' => Token::One,
            '\\' => Token::Char(ordinal_upper(chars.next().unwrap_or('\\'))),
            other => Token::Char(ordinal_upper(other)),
        });
    }
    tokens
}

fn match_tokens(tokens: &[Token], name: &str) -> bool {
    if tokens.is_empty() || name.is_empty() {
        return false;
    }
    // Work at UTF-8 character boundaries. Unlike a byte-oriented wildcard,
    // '?' still consumes exactly one Unicode scalar, and star backtracking
    // never lands inside a multibyte character. No per-row name allocation.
    let (mut t, mut n) = (0usize, 0usize);
    let mut backtrack: Option<(usize, usize)> = None;
    while n < name.len() {
        let ch = name[n..].chars().next().unwrap();
        match tokens.get(t) {
            Some(Token::Star) => {
                backtrack = Some((t, n));
                t += 1;
                continue;
            }
            Some(Token::One) => {
                t += 1;
                n += ch.len_utf8();
                continue;
            }
            Some(Token::Char(c)) if *c == ordinal_upper(ch) => {
                t += 1;
                n += ch.len_utf8();
                continue;
            }
            _ => {}
        }
        match backtrack {
            Some((star, from)) => {
                t = star + 1;
                n = from + name[from..].chars().next().unwrap().len_utf8();
                backtrack = Some((star, n));
            }
            None => return false,
        }
    }
    tokens[t..].iter().all(|token| *token == Token::Star)
}

/// Gap after which C# quick search input counts as interrupted (QuickSearchSequenceTimeout).
pub const QUICK_SEARCH_TIMEOUT_MS: u128 = 1100;

/// ',' every three digits ("N" format of the current ko-KR/en-US culture).
fn group_thousands(integer: &str) -> String {
    let digits: Vec<char> = integer.chars().collect();
    let mut out = String::new();
    for (index, digit) in digits.iter().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(*digit);
    }
    out
}

/// .NET number format "N{decimals}" (thousands) or "0.##..." (trailing zeros omitted).
fn format_number(value: f64, decimals: usize, thousands: bool, trim: bool) -> String {
    let text = format!("{value:.decimals$}");
    let (integer, fraction) = text
        .split_once('.')
        .map_or((text.as_str(), ""), |(i, f)| (i, f));
    let integer = if thousands {
        group_thousands(integer)
    } else {
        integer.to_owned()
    };
    let fraction = if trim {
        fraction.trim_end_matches('0')
    } else {
        fraction
    };
    if fraction.is_empty() {
        integer
    } else {
        format!("{integer}.{fraction}")
    }
}

/// Original TNXCustomFileListView::SizeToStr (0x7df870): list size cell text. unit = SizeUnit (Auto, B, KB, MB, GB = 0-4 of original +0x318),
/// comma = UseThousandsSeparator (+0x31c, original [Display] usesizecomma).
/// - Auto (FUN_007df5a4): from 1000 GB TB ((size>>30)/1024), from 1000 MB (0x3e800000) GB ((size>>20)/1024),
///   from 1000 KB (0xfa000) MB ((size>>10)/1024), from 1024 KB, otherwise "%d" (no unit). Values of 100 or more use Floor(v),
///   10 or more Floor(v*10)/10, otherwise Floor(v*100)/100 (FUN_00535544) -> FloatToStrF(ffFixed, 10, digits) + " " + unit.
///   Unit table 0x92d414 = "b","KB","MB","GB","TB". No thousands separators.
/// - A chosen unit uses FloatToText (ffFixed, or ffNumber with commas, 20, digits): B without decimals or unit text, KB/MB/GB two decimals + " KB" and so on.
pub fn size_to_str(size: u64, unit: &str, comma: bool) -> String {
    const UNITS: [&str; 5] = ["b", "KB", "MB", "GB", "TB"];
    // Integer quotient as fixed-point text with `digits` decimals (q is value x 10^digits).
    let fixed = |q: u128, digits: u32, comma: bool| {
        let factor = 10u128.pow(digits);
        let integer = (q / factor).to_string();
        let integer = if comma {
            group_thousands(&integer)
        } else {
            integer
        };
        if digits == 0 {
            integer
        } else {
            format!("{integer}.{:0width$}", q % factor, width = digits as usize)
        }
    };
    let requested = ["auto", "b", "kb", "mb", "gb"]
        .iter()
        .position(|u| u.eq_ignore_ascii_case(unit))
        .unwrap_or(0);
    if requested > 0 {
        let power = (requested - 1) as u32;
        if power == 0 {
            return fixed(size as u128, 0, comma);
        }
        // Decimal rounding of FloatToText (half up).
        let divisor = 1024u128.pow(power);
        let q = (size as u128 * 100 * 2 + divisor) / (2 * divisor);
        return format!("{} {}", fixed(q, 2, comma), UNITS[requested - 1]);
    }
    let (index, mantissa) = if size >= 1_073_741_824_000 {
        (4, size >> 30)
    } else if size >= 0x3e80_0000 {
        (3, size >> 20)
    } else if size >= 0xfa000 {
        (2, size >> 10)
    } else if size >= 0x400 {
        (1, size)
    } else {
        return size.to_string();
    };
    let digits = if mantissa >= 100 * 1024 {
        0
    } else if mantissa >= 10 * 1024 {
        1
    } else {
        2
    };
    // Floor(v x 10^digits) / 10^digits, v = mantissa / 1024 (FUN_00535544 = Trunc, minus one when Frac < 0, i.e. Math.Floor).
    // Fixed: previously rounded half to even, so 353,836 bytes showed "346 KB" where the running original shows "345 KB".
    let numerator = mantissa as u128 * 10u128.pow(digits);
    let q = numerator / 1024;
    format!("{} {}", fixed(q, digits, false), UNITS[index])
}

/// C# FileSystemService.FormatSize(size, SizeUnit, UseThousandsSeparator): a chosen unit uses that unit (B as an integer, others two decimals);
/// "Auto" divides by 1024 with B as an integer and others one decimal.
pub fn format_size(size: u64, unit: &str, thousands: bool) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if !unit.eq_ignore_ascii_case("Auto")
        && let Some(requested) = UNITS.iter().position(|u| u.eq_ignore_ascii_case(unit))
    {
        let value = size as f64 / 1024f64.powi(requested as i32);
        let text = if requested == 0 {
            format_number(value, 0, thousands, false)
        } else {
            format_number(value, 2, thousands, !thousands)
        };
        return format!("{text} {}", UNITS[requested]);
    }
    let mut value = size as f64;
    let mut index = 0;
    while value >= 1024.0 && index < UNITS.len() - 1 {
        value /= 1024.0;
        index += 1;
    }
    if index == 0 {
        return format!("{} B", format_number(size as f64, 0, thousands, false));
    }
    format!(
        "{} {}",
        format_number(value, 1, thousands, !thousands),
        UNITS[index]
    )
}

/// .NET Path.GetExtension(name): from the last '.' (including the dot). Empty when the dot is last.
pub fn dotnet_extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(at) if at + 1 < name.len() => &name[at..],
        _ => "",
    }
}

/// .NET Path.GetFileNameWithoutExtension(name).
pub fn dotnet_stem(name: &str) -> &str {
    match name.rfind('.') {
        Some(at) => &name[..at],
        None => name,
    }
}

/// File list extension (with the dot): like `dotnet_extension`, but a leading dot is not an extension (".gitconfig" is a name only).
/// Original TNXFileItem::SetFileName 0x7d27d4 splits a file with xilesShell ParseFileName 0x7b4e54 (at the last '.', anywhere) and
/// GetFileName 0x7d25dc joins it back ("%s.%s" when there is an extension; folders and drives keep the whole name).
/// Fixed (user request): the original and C# versions showed ".gitconfig" as an empty name with extension "gitconfig".
pub fn list_extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(at) if at > 0 && at + 1 < name.len() => &name[at..],
        _ => "",
    }
}

/// File list name without extension (pairs with `list_extension`).
pub fn list_stem(name: &str) -> &str {
    &name[..name.len() - list_extension(name).len()]
}

/// C# SelectQuickSearchMatch: starts at the cursor item (0 without a cursor or at the last item, the next item with cycle_from_next).
/// Goes around once from there, first StrCmpNIW prefix matches, otherwise StrStrIW substring matches.
pub fn quick_search_match(
    names: &[String],
    cursor: Option<usize>,
    query: &str,
    cycle_from_next: bool,
) -> Option<usize> {
    if query.is_empty() || names.is_empty() {
        return None;
    }
    let count = names.len();
    let start = match cursor.filter(|index| *index < count) {
        None => 0,
        Some(index) if index == count - 1 => 0,
        Some(index) => (index + usize::from(cycle_from_next)) % count,
    };
    let find = |substring: bool| {
        (0..count)
            .map(|offset| (start + offset) % count)
            .find(|index| {
                if substring {
                    names::contains_ignore_case(&names[*index], query)
                } else {
                    names::starts_with_ignore_case(&names[*index], query)
                }
            })
    };
    find(false).or_else(|| find(true))
}

#[cfg(test)]
mod tests {
    // Before Batch 76: build scalar vectors for every comparison.
    fn filter_reference(mask: &str, name: &str) -> bool {
        use super::{Token, ordinal_upper};
        if mask.is_empty() || name.is_empty() {
            return false;
        }
        let mut chars = mask.chars();
        let mut tokens = Vec::new();
        while let Some(c) = chars.next() {
            tokens.push(match c {
                '*' => Token::Star,
                '?' => Token::One,
                '\\' => Token::Char(chars.next().unwrap_or('\\')),
                c => Token::Char(c),
            });
        }
        let name: Vec<char> = name.chars().collect();
        let (mut t, mut n) = (0, 0);
        let mut backtrack = None;
        while n < name.len() {
            match tokens.get(t) {
                Some(Token::Star) => {
                    backtrack = Some((t, n));
                    t += 1;
                    continue;
                }
                Some(Token::One) => {
                    t += 1;
                    n += 1;
                    continue;
                }
                Some(Token::Char(c)) if ordinal_upper(*c) == ordinal_upper(name[n]) => {
                    t += 1;
                    n += 1;
                    continue;
                }
                _ => {}
            }
            match backtrack {
                Some((star, from)) => {
                    t = star + 1;
                    n = from + 1;
                    backtrack = Some((star, n));
                }
                None => return false,
            }
        }
        tokens[t..].iter().all(|token| *token == Token::Star)
    }

    fn old_filter(pattern: &str, name: &str) -> bool {
        let masks: Vec<_> = pattern
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        masks.is_empty() || masks.iter().any(|mask| filter_reference(mask, name))
    }

    #[test]
    fn compiled_filter_matches_unicode_and_escaped_reference() {
        let alphabet = [
            "a",
            "A",
            "0",
            "*",
            "?",
            "\\",
            ".",
            ";",
            "\u{ac00}",
            "\u{1f680}",
            "\u{00df}",
            "\u{0130}",
            "\u{03c2}",
            "\u{0301}",
        ];
        let mut names = vec![String::new(), "report-01.TXT".into(), "aaabbb".into()];
        for a in alphabet {
            for b in alphabet {
                names.push(format!("{a}{b}"));
            }
        }
        let mut masks = vec![
            "".into(),
            "*".into(),
            "?".into(),
            " ; ; ".into(),
            "*.TXT; report-??.csv".into(),
            "*a*b*".into(),
            "*?*?*".into(),
        ];
        for a in alphabet {
            for b in alphabet {
                masks.push(format!("{a}{b}"));
                masks.push(format!("*{a}*{b}"));
            }
        }
        for mask in masks {
            let compiled = super::CompiledFilter::new(&mask);
            for name in &names {
                assert_eq!(
                    compiled.matches(name),
                    old_filter(&mask, name),
                    "filter={mask:?}, name={name:?}"
                );
                assert_eq!(
                    super::matches_simple_expression(&mask, name),
                    filter_reference(&mask, name),
                    "expression={mask:?}, name={name:?}"
                );
            }
        }
    }

    #[test]
    #[ignore = "explicit compiled-mask comparison"]
    fn batch771_ascii_mask_benchmark() {
        let names: Vec<_> = (0..100_000)
            .map(|i| format!("file-{i:06}.{}", ["txt", "csv", "log", "png", "zip"][i % 5]))
            .collect();
        let pattern = "*.TXT;file-03????.csv;*.zip;file-000001.log;*123*";
        let reference: Vec<_> = pattern.split(';').map(expression_tokens).collect();
        let filter = CompiledFilter::new(pattern);
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let old: Vec<_> = names
                .iter()
                .enumerate()
                .filter_map(|(i, n)| reference.iter().any(|p| match_tokens(p, n)).then_some(i))
                .collect();
            let before = t.elapsed();
            let t = std::time::Instant::now();
            let new: Vec<_> = names
                .iter()
                .enumerate()
                .filter_map(|(i, n)| filter.matches(n).then_some(i))
                .collect();
            let after = t.elapsed();
            assert_eq!(old, new);
            println!(
                "B771 names={} matched={} old_us={} new_us={}",
                names.len(),
                new.len(),
                before.as_micros(),
                after.as_micros()
            );
        }
    }

    #[test]
    #[ignore = "explicit Release benchmark"]
    fn benchmark_compiled_filter_100k() {
        let names: Vec<_> = (0..100000)
            .map(|i| format!("file-{i:06}.{}", ["txt", "csv", "log", "png", "zip"][i % 5]))
            .collect();
        let pattern = "*.TXT;file-03????.csv;*.zip;file-000001.log";
        let mut old = Vec::new();
        let mut new = Vec::new();
        for i in 0..13 {
            let before = || {
                let t = std::time::Instant::now();
                let rows: Vec<_> = names
                    .iter()
                    .enumerate()
                    .filter_map(|(i, s)| old_filter(pattern, s).then_some(i))
                    .collect();
                (t.elapsed().as_secs_f64() * 1000.0, rows)
            };
            let after = || {
                let t = std::time::Instant::now();
                let filter = super::CompiledFilter::new(pattern);
                let rows: Vec<_> = names
                    .iter()
                    .enumerate()
                    .filter_map(|(i, s)| filter.matches(s).then_some(i))
                    .collect();
                (t.elapsed().as_secs_f64() * 1000.0, rows)
            };
            let (a, b) = if i % 2 == 0 {
                (before(), after())
            } else {
                let b = after();
                (before(), b)
            };
            assert_eq!(a.1, b.1);
            if i > 0 {
                old.push(a.0);
                new.push(b.0);
            }
        }
        eprintln!("BATCH76 filter100k old_ms={old:?} new_ms={new:?}");
    }
    use super::*;

    fn n(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn item_collection_marks_then_focus() {
        let marked: BTreeSet<usize> = [3, 1].into_iter().collect();
        assert_eq!(
            collect_items(5, &marked, Some(0)),
            vec![1, 3],
            "marked items in list order"
        );
        assert_eq!(collect_items(5, &BTreeSet::new(), Some(2)), vec![2]);
        assert!(collect_items(0, &BTreeSet::new(), Some(0)).is_empty());
        assert!(collect_items(2, &[7].into_iter().collect(), None).is_empty());
    }

    #[test]
    fn copy_path_matches_copypathtoclipboard() {
        let items = [
            ItemPath::Local(r"C:\work\a.txt"),
            ItemPath::Local(r"C:\b.txt"),
        ];
        assert_eq!(
            copy_path_text(&items, PathPart::Full, false).unwrap(),
            "C:\\work\\a.txt\r\nC:\\b.txt"
        );
        assert_eq!(
            copy_path_text(&items, PathPart::Name, false).unwrap(),
            "a.txt\r\nb.txt"
        );
        assert_eq!(
            copy_path_text(&items, PathPart::Folder, false).unwrap(),
            "C:\\work\r\nC:\\"
        );
        assert_eq!(
            copy_path_text(&items[..1], PathPart::Full, true).unwrap(),
            r"C:\\work\\a.txt"
        );
        assert!(
            copy_path_text(&[], PathPart::Full, false).is_none(),
            "nothing collected, nothing copied"
        );
        let archive = [ItemPath::Archive {
            archive: r"C:\x.zip",
            key: "dir/one.txt",
            name: "one.txt",
        }];
        assert_eq!(
            copy_path_text(&archive, PathPart::Full, false).unwrap(),
            r"C:\x.zip!/dir/one.txt"
        );
        assert_eq!(
            copy_path_text(&archive, PathPart::Folder, false).unwrap(),
            r"C:\x.zip!/dir"
        );
        let remote = [ItemPath::Remote("/pub/file.bin"), ItemPath::Remote("/top")];
        assert_eq!(
            copy_path_text(&remote, PathPart::Name, false).unwrap(),
            "file.bin\r\ntop"
        );
        assert_eq!(
            copy_path_text(&remote, PathPart::Folder, false).unwrap(),
            "/pub\r\n/"
        );
    }

    #[test]
    fn find_follows_fun_00437828() {
        let names = n(&[
            "folder1",
            "alpha.txt",
            "Alphabet.doc",
            "beta.txt",
            "gamma.log",
        ]);
        assert_eq!(find_in_list(&names, Some(0), "PHA", false), Some(1));
        assert_eq!(
            find_in_list(&names, Some(1), "PHA", false),
            Some(2),
            "continues after the cursor"
        );
        assert_eq!(
            find_in_list(&names, Some(2), "PHA", false),
            Some(1),
            "wraps to the top"
        );
        assert_eq!(
            find_in_list(&names, Some(1), "alpha.txt", false),
            Some(1),
            "the cursor item itself is checked last"
        );
        assert_eq!(
            find_in_list(&names, Some(0), "", false),
            None,
            "StrStrIW: empty text finds nothing"
        );
        assert_eq!(find_in_list(&names, Some(0), "zzz", false), None);
        assert_eq!(
            find_in_list(&names, Some(0), "G", true),
            Some(4),
            "prefix search"
        );
        assert_eq!(
            find_in_list(&names, Some(0), "eta", true),
            None,
            "prefix only, no substring fallback"
        );
        assert_eq!(find_in_list(&[], Some(0), "a", false), None);
        assert_eq!(
            find_in_list(&names, None, "fold", false),
            Some(0),
            "no cursor counts as the first item (NDR deviation)"
        );
    }

    #[test]
    fn find_next_prefers_typed_text() {
        assert_eq!(find_next_query("G", "beta"), Some(("G", true)));
        assert_eq!(find_next_query("", "beta"), Some(("beta", false)));
        assert_eq!(find_next_query("", ""), None);
    }

    #[test]
    fn internal_commands_match_the_csharp_table() {
        use InternalCommand::*;
        assert_eq!(
            internal_command("CopyToLeft"),
            CopyToOther {
                source: 1,
                moving: false
            }
        );
        assert_eq!(internal_command("#ignored"), Unknown);
        assert_eq!(
            internal_command("MoveToRight:arg"),
            CopyToOther {
                source: 0,
                moving: true
            }
        );
        assert_eq!(internal_command("Select"), SelectCurrent);
        assert_eq!(internal_command("FolderTree"), Menu("folderTree"));
        assert_eq!(internal_command("Favorites"), FavoritesMenu);
        assert_eq!(internal_command("OpenRecycleBin"), Menu("openRecycle"));
        assert_eq!(internal_command("none"), None);
        assert_eq!(
            internal_command("SelectAllWithFolder"),
            SelectAll { with_folders: true }
        );
    }

    #[test]
    fn quick_filter_and_simple_expression_masks() {
        assert_eq!(quick_filter_pattern("  report "), "*report*");
        assert_eq!(quick_filter_pattern("*.txt"), "*.txt");
        assert_eq!(quick_filter_pattern("a?c"), "a?c");
        assert_eq!(quick_filter_pattern("   "), "");
        assert!(matches_filter("", "anything"));
        assert!(matches_filter("*.TXT; report-??.csv", "notes.txt"));
        assert!(matches_filter("*.txt;report-??.csv", "Report-01.CSV"));
        assert!(
            !matches_filter("*.txt;report-??.csv", "report-1.csv"),
            "? is exactly one character"
        );
        assert!(matches_simple_expression("*", "x"));
        assert!(
            !matches_simple_expression("*", ""),
            "an empty name never matches"
        );
        assert!(!matches_simple_expression("", "x"));
        assert!(matches_simple_expression("a*b*c", "aXbYbZc"));
        assert!(!matches_simple_expression("a*b", "ab c"));
        assert!(matches_simple_expression("*한글*", "새 한글 문서.txt"));
        assert!(
            matches_simple_expression("\\*x", "*x"),
            "backslash escapes the next character"
        );
        assert!(!matches_simple_expression("\\*x", "ax"));
        assert!(
            !matches_simple_expression("*.*", "noext"),
            "no implicit DOS *.* rule"
        );
    }

    #[test]
    fn quick_search_prefix_first_then_substring() {
        let names: Vec<String> = [
            "folder1",
            "alpha.txt",
            "Alphabet.doc",
            "beta.txt",
            "gamma.log",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(quick_search_match(&names, Some(0), "al", false), Some(1));
        assert_eq!(
            quick_search_match(&names, Some(1), "al", false),
            Some(1),
            "the cursor item itself first"
        );
        assert_eq!(
            quick_search_match(&names, Some(1), "al", true),
            Some(2),
            "cycle from the next item"
        );
        assert_eq!(
            quick_search_match(&names, Some(4), "g", false),
            Some(4),
            "last item: start from the top, wrap to it"
        );
        assert_eq!(
            quick_search_match(&names, Some(0), "eta", false),
            Some(3),
            "no prefix hit: substring"
        );
        assert_eq!(quick_search_match(&names, Some(0), "ETA.T", false), Some(3));
        assert_eq!(quick_search_match(&names, None, "zz", false), None);
        assert_eq!(quick_search_match(&[], Some(0), "a", false), None);
    }

    #[test]
    fn list_size_text_follows_the_original_sizetostr() {
        // Auto: below 1024 a number without unit, three significant digits.
        assert_eq!(size_to_str(0, "Auto", true), "0");
        assert_eq!(size_to_str(1023, "Auto", true), "1023");
        assert_eq!(size_to_str(1024, "Auto", true), "1.00 KB");
        assert_eq!(size_to_str(1536, "Auto", false), "1.50 KB");
        assert_eq!(size_to_str(1152, "Auto", false), "1.12 KB");
        assert_eq!(size_to_str(10240, "Auto", true), "10.0 KB");
        assert_eq!(size_to_str(102_400, "Auto", true), "100 KB");
        // FUN_00535544 is Floor: the running original shows 353,836 bytes as "345 KB" (345.54) and 9,006 as "8.79 KB".
        assert_eq!(size_to_str(353_836, "Auto", true), "345 KB");
        assert_eq!(size_to_str(9_006, "Auto", true), "8.79 KB");
        assert_eq!(size_to_str(1_023_999, "Auto", true), "999 KB");
        assert_eq!(
            size_to_str(1_024_000, "Auto", true),
            "0.97 MB",
            "1000 KB and above is MB"
        );
        assert_eq!(size_to_str(1_234_567, "Auto", true), "1.17 MB");
        assert_eq!(size_to_str(5 << 30, "Auto", true), "5.00 GB");
        assert_eq!(size_to_str(2_000_000_000_000, "Auto", true), "1.81 TB");
        // Chosen unit: B has no unit text, commas use ffNumber.
        assert_eq!(size_to_str(1_234_567, "B", true), "1,234,567");
        assert_eq!(size_to_str(1_234_567, "B", false), "1234567");
        assert_eq!(size_to_str(1_234_567, "KB", true), "1,205.63 KB");
        assert_eq!(
            size_to_str(128, "KB", false),
            "0.13 KB",
            "FloatToText rounds half up"
        );
        assert_eq!(size_to_str(1_234_567, "MB", false), "1.18 MB");
        assert_eq!(size_to_str(2_000_000_000_000, "GB", true), "1,862.65 GB");
    }

    #[test]
    fn size_text_follows_formatsize() {
        assert_eq!(format_size(999, "Auto", true), "999 B");
        assert_eq!(format_size(1_234_567, "Auto", true), "1.2 MB");
        assert_eq!(
            format_size(1024, "Auto", false),
            "1 KB",
            "0.# drops a zero fraction"
        );
        assert_eq!(format_size(1536, "Auto", false), "1.5 KB");
        assert_eq!(format_size(1_234_567, "B", true), "1,234,567 B");
        assert_eq!(format_size(1_234_567, "b", false), "1234567 B");
        assert_eq!(format_size(1536, "KB", true), "1.50 KB");
        assert_eq!(format_size(1536, "KB", false), "1.5 KB");
        assert_eq!(format_size(2_000_000_000_000, "GB", true), "1,862.65 GB");
        assert_eq!(format_size(5, "XB", true), "5 B", "unknown unit: automatic");
        assert_eq!(
            (dotnet_extension("a.tar.gz"), dotnet_stem("a.tar.gz")),
            (".gz", "a.tar")
        );
        assert_eq!(
            (dotnet_extension(".gitignore"), dotnet_stem(".gitignore")),
            (".gitignore", "")
        );
        assert_eq!(
            (dotnet_extension("name."), dotnet_extension("noext")),
            ("", "")
        );
        // List: a leading dot is part of the name.
        assert_eq!(
            (list_stem(".gitconfig"), list_extension(".gitconfig")),
            (".gitconfig", "")
        );
        assert_eq!(
            (list_stem(".config.json"), list_extension(".config.json")),
            (".config", ".json")
        );
        assert_eq!(
            (list_stem("a.tar.gz"), list_extension("a.tar.gz")),
            ("a.tar", ".gz")
        );
        assert_eq!((list_stem("name."), list_extension("name.")), ("name.", ""));
    }
}
