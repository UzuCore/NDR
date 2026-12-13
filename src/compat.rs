//! NexusFile-compatible language, command, shortcut, rename and description formats.
use crate::settings::Settings;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) fn decode(bytes: &[u8], utf16_default: bool) -> String {
    let (encoding, skip) = if bytes.starts_with(&[255, 254]) {
        (Some(encoding_rs::UTF_16LE), 2)
    } else if bytes.starts_with(&[254, 255]) {
        (Some(encoding_rs::UTF_16BE), 2)
    } else if bytes.starts_with(&[239, 187, 191]) {
        (Some(encoding_rs::UTF_8), 3)
    } else if utf16_default {
        (Some(encoding_rs::UTF_16LE), 0)
    } else {
        (None, 0)
    };
    if let Some(encoding) = encoding {
        return encoding
            .decode_without_bom_handling(&bytes[skip..])
            .0
            .into_owned();
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => encoding_rs::EUC_KR
            .decode_without_bom_handling(bytes)
            .0
            .into_owned(),
    }
}
fn parse_resource(text: &str, only: Option<&HashSet<String>>) -> HashMap<String, String> {
    let mut section = "Root";
    let section_needed = |name: &str| {
        only.is_none_or(|keys| {
            let prefix = format!("{}.", name.to_lowercase());
            keys.iter().any(|key| key.starts_with(&prefix))
        })
    };
    let mut include_section = section_needed(section);
    let mut values = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with([';', '#']) {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = &trimmed[1..trimmed.len() - 1];
            include_section = section_needed(section);
            continue;
        }
        if !include_section {
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && !key.trim().is_empty()
        {
            let key = format!("{section}.{}", key.trim()).to_lowercase();
            if only.is_none_or(|keys| keys.contains(&key)) {
                values.insert(key, value.replace("\\n", "\n").replace("\\r", ""));
            }
        }
    }
    values
}

#[derive(Clone, Debug, Default)]
pub struct Language {
    pub code: String,
    // Catalogs are immutable after construction. Dialogs/jobs can retain
    // the old locale safely across a language switch without deep copies.
    values: Arc<HashMap<String, String>>,
    fallback: Arc<HashMap<String, String>>,
    keys_by_text: Arc<HashMap<String, String>>,
    literal_pairs: Arc<HashMap<u64, String>>,
}
// Opt-in diagnostics for isolated debug/test runs. Release lookups and
// ordinary debug sessions never allocate trace records.
#[cfg(any(debug_assertions, feature = "layout-audit"))]
thread_local! {
    static LOCALE_LOOKUPS: std::cell::RefCell<Option<std::collections::BTreeSet<(String, String, String, String)>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(any(debug_assertions, feature = "layout-audit"))]
pub fn begin_locale_lookup_audit() {
    LOCALE_LOOKUPS.with(|log| *log.borrow_mut() = Some(Default::default()));
}

#[cfg(any(debug_assertions, feature = "layout-audit"))]
pub fn end_locale_lookup_audit() -> Vec<(String, String, String, String)> {
    LOCALE_LOOKUPS.with(|log| {
        log.borrow_mut()
            .take()
            .unwrap_or_default()
            .into_iter()
            .collect()
    })
}

impl Language {
    #[cfg(any(debug_assertions, feature = "layout-audit"))]
    fn audit_lookup(&self, key: &str, source: &str, value: Option<&str>) {
        LOCALE_LOOKUPS.with(|log| {
            if let Some(log) = log.borrow_mut().as_mut() {
                log.insert((
                    self.code.clone(),
                    key.to_ascii_lowercase(),
                    source.to_owned(),
                    value.unwrap_or_default().to_owned(),
                ));
            }
        });
    }
    /// Load a catalog and its English fallback. An unknown locale uses Korean.
    pub fn load(directory: &Path, code: &str) -> Self {
        Self::load_impl(directory, code, true, None)
    }

    /// An early-start catalog does not need the legacy phrase reverse index.
    pub fn load_labels(directory: &Path, code: &str) -> Self {
        Self::load_impl(directory, code, false, None)
    }

    /// Early paint only uses two explicit startup captions. Avoid keeping
    /// thousands of unrelated strings on the UI thread before handoff.
    pub fn load_startup_labels(directory: &Path, code: &str) -> Self {
        let keys = ["NDR.UI_STARTUP_LOADING", "NDR.UI_STARTUP_FAILED"]
            .into_iter()
            .flat_map(Self::keys)
            .collect::<HashSet<_>>();
        Self::load_impl(directory, code, false, Some(&keys))
    }
    fn load_impl(
        directory: &Path,
        code: &str,
        phrase_index: bool,
        only: Option<&HashSet<String>>,
    ) -> Self {
        let read = |code: &str| {
            Arc::new(
                fs::read(directory.join(format!("{code}.lang")))
                    .ok()
                    .map(|b| parse_resource(&decode(&b, false), only))
                    .unwrap_or_default(),
            )
        };
        let (code, stem) =
            resolve_catalog(directory, code).unwrap_or_else(|| ("ko".into(), "ko".into()));
        let korean = if code == "ko" || phrase_index {
            read("ko")
        } else {
            Arc::default()
        };
        let english = read("en");
        let mut keys_by_text = HashMap::new();
        for strings in [&korean, &english].into_iter().filter(|_| phrase_index) {
            let mut entries: Vec<_> = strings.iter().collect();
            entries.sort_by_key(|(key, _)| {
                (!key.starts_with("res."), !key.starts_with("root."), *key)
            });
            for (key, value) in entries {
                let text = clean_language_text(value);
                if !text.is_empty() {
                    keys_by_text
                        .entry(text.to_lowercase())
                        .or_insert_with(|| key.clone());
                }
            }
        }
        let values = if code == "ko" {
            korean
        } else if code == "en" {
            english.clone()
        } else {
            read(&stem)
        };
        let literal_pairs = if phrase_index {
            values
                .iter()
                .filter_map(|(key, value)| {
                    let suffix = key.strip_prefix("ndr.ui_pair_")?;
                    Some((
                        u64::from_str_radix(suffix, 16).ok()?,
                        clean_language_text(value),
                    ))
                })
                .collect()
        } else {
            HashMap::new()
        };
        Self {
            code,
            values,
            fallback: english,
            keys_by_text: Arc::new(keys_by_text),
            literal_pairs: Arc::new(literal_pairs),
        }
    }
    /// Fetch an explicit catalog key with language-appropriate built-in text
    /// when neither the selected nor its English catalog contains it.
    pub fn localized(&self, key: &str, korean: &str, english: &str) -> String {
        // Korean has its own authoritative source fallback. The English
        // catalog must not override it just because the Korean key is absent.
        if self.code == "ko" && !korean.is_empty() {
            self.primary_raw(key)
                .filter(|text| !text.trim().is_empty())
                .map_or_else(|| korean.to_owned(), clean_language_text)
        } else {
            self.text(key, english)
        }
    }

    /// Accepts RES.KEY, Root.KEY, formMain.Menu.miOpen, Menu.miOpen or a bare root key.
    /// Original FUN_0040bd74 / FUN_0040bc8c: ReadString(section, key, default) on the language TIniFile (DAT_008d44bc), the default when no file is loaded.
    pub fn text(&self, key: &str, fallback: &str) -> String {
        let raw = self.raw(key);
        #[cfg(any(debug_assertions, feature = "layout-audit"))]
        if raw.is_none() {
            self.audit_lookup(key, "literal-fallback", Some(fallback));
        }
        clean_language_text(raw.as_deref().unwrap_or(fallback))
    }
    /// An equivalent already translated catalog entry can be reused only
    /// when its meaning and format arguments are the same.
    fn alias(key: &str) -> Option<&'static str> {
        match key {
            "ndr.upd_title" | "ndr.upd_install_title" => Some("ndrupdate.title"),
            "ndr.upd_none" => Some("res.update_noupdate"),
            _ => None,
        }
    }

    /// The selected catalog's own string, never the fallback catalog.
    pub fn primary_raw(&self, key: &str) -> Option<&str> {
        let keys = Self::keys(key);
        let value = keys
            .iter()
            .find_map(|candidate| self.values.get(candidate).map(String::as_str))
            .or_else(|| {
                Self::alias(&keys[0]).and_then(|alias| self.values.get(alias).map(String::as_str))
            });
        #[cfg(any(debug_assertions, feature = "layout-audit"))]
        self.audit_lookup(
            key,
            if value.is_some() {
                "primary"
            } else {
                "primary-missing"
            },
            value,
        );
        value
    }

    fn keys(key: &str) -> Vec<String> {
        let lower = key.to_lowercase();
        if let Some(rest) = lower
            .strip_prefix("root.")
            .or_else(|| lower.strip_prefix("res."))
        {
            vec![format!("res.{rest}"), format!("root.{rest}")]
        } else if lower.starts_with("menu.") || lower.starts_with("toolbutton.") {
            vec![lower.clone(), format!("formmain.{lower}")]
        } else if !lower.contains('.') {
            vec![format!("res.{lower}"), format!("root.{lower}")]
        } else {
            vec![lower]
        }
    }

    /// The stored value (including '&' accelerators), or None when absent.
    /// Same key rules as [Language::text].
    pub fn raw(&self, key: &str) -> Option<String> {
        if let Some(local) = self.primary_raw(key) {
            return Some(local.into());
        }
        let keys = Self::keys(key);
        let value = keys
            .iter()
            .find_map(|candidate| self.fallback.get(candidate))
            .or_else(|| Self::alias(&keys[0]).and_then(|alias| self.fallback.get(alias)))
            .cloned();
        #[cfg(any(debug_assertions, feature = "layout-audit"))]
        self.audit_lookup(
            key,
            if value.is_some() {
                "english-fallback"
            } else {
                "missing"
            },
            value.as_deref(),
        );
        value
    }
    /// NDR literal-pair overrides are keyed by source, not by a translated
    /// sentence. They have priority over cross-referenced legacy catalog keys.
    pub fn literal_pair(&self, korean: &str, english: &str) -> Option<&str> {
        let hash = korean
            .bytes()
            .chain([0])
            .chain(english.bytes())
            .fold(0xcbf29ce484222325_u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
            });
        let value = self.literal_pairs.get(&hash).map(String::as_str);
        #[cfg(any(debug_assertions, feature = "layout-audit"))]
        if let Some(text) = value {
            self.audit_lookup(
                &format!("ndr.ui_pair_{hash:016x}"),
                "primary-pair",
                Some(text),
            );
        }
        value
    }

    /// Resolve either source caption through cached resource keys; performs no filesystem I/O.
    pub fn translate_pair(&self, korean: &str, english: &str) -> String {
        if let Some(text) = self.literal_pair(korean, english) {
            return text.into();
        }
        let fallback = if self.code.eq_ignore_ascii_case("ko") {
            korean
        } else {
            english
        };
        if let Some(key) = self
            .keys_by_text
            .get(&clean_language_text(korean).to_lowercase())
            .or_else(|| {
                self.keys_by_text
                    .get(&clean_language_text(english).to_lowercase())
            })
        {
            // The reverse index can point to a key found only in a base
            // catalog. Do not replace an explicit bilingual source fallback
            // with an unrelated English fallback from that key.
            let primary = self.primary_raw(key).filter(|text| !text.trim().is_empty());
            #[cfg(any(debug_assertions, feature = "layout-audit"))]
            if primary.is_none() {
                self.audit_lookup(key, "pair-fallback", Some(fallback));
            }
            primary.map_or_else(|| fallback.to_owned(), clean_language_text)
        } else {
            #[cfg(any(debug_assertions, feature = "layout-audit"))]
            {
                let hash = korean
                    .bytes()
                    .chain([0])
                    .chain(english.bytes())
                    .fold(0xcbf29ce484222325_u64, |hash, byte| {
                        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
                    });
                self.audit_lookup(
                    &format!("ndr.ui_pair_{hash:016x}"),
                    "pair-fallback",
                    Some(fallback),
                );
            }
            fallback.into()
        }
    }
}
fn clean_language_text(value: &str) -> String {
    value
        .replace("&&", "\u{1}")
        .replace('&', "")
        .replace('\u{1}', "&")
}
/// The packaged NDR locale IDs and localized display names.
pub const BUILTIN_LANGUAGES: &[(&str, &str)] = &[
    ("af", "Afrikaans"),
    ("bg", "Български"),
    ("ca", "Català"),
    ("cs", "Čeština"),
    ("da", "Dansk"),
    ("de", "Deutsch"),
    ("el", "Ελληνικά"),
    ("en", "English"),
    ("es", "Español"),
    ("et", "Eesti"),
    ("eu", "Euskara"),
    ("fi", "Suomi"),
    ("fil", "Filipino"),
    ("fr", "Français"),
    ("hr", "Hrvatski"),
    ("hu", "Magyar"),
    ("id", "Bahasa Indonesia"),
    ("is", "Íslenska"),
    ("it", "Italiano"),
    ("ja", "日本語"),
    ("ko", "한국어"),
    ("lt", "Lietuvių"),
    ("lv", "Latviešu"),
    ("ms", "Bahasa Melayu"),
    ("nb", "Norsk bokmål"),
    ("nl", "Nederlands"),
    ("pl", "Polski"),
    ("pt-BR", "Português (Brasil)"),
    ("pt-PT", "Português (Portugal)"),
    ("ro", "Română"),
    ("ru", "Русский"),
    ("sk", "Slovenčina"),
    ("sl", "Slovenščina"),
    ("sr-Latn", "Srpski (latinica)"),
    ("sv", "Svenska"),
    ("tr", "Türkçe"),
    ("uk", "Українська"),
    ("vi", "Tiếng Việt"),
    ("zh-CN", "简体中文"),
    ("zh-TW", "繁體中文"),
];

fn normalized_locale(locale: &str) -> Option<String> {
    let locale = locale.trim().replace('_', "-").to_ascii_lowercase();
    if locale.len() > 64
        || locale
            .split('-')
            .any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return None;
    }
    Some(locale)
}

fn resolve_catalog(directory: &Path, requested: &str) -> Option<(String, String)> {
    let locale = normalized_locale(requested)?;
    let mut parts = locale.split('-');
    let primary = parts.next()?;
    let alternatives: Vec<&str> = match primary {
        "zh" => {
            let variant: Vec<_> = parts.collect();
            if variant.contains(&"hant")
                || variant
                    .iter()
                    .any(|&part| matches!(part, "tw" | "hk" | "mo"))
            {
                vec!["zh-TW", "zh-CN"]
            } else {
                vec!["zh-CN", "zh-TW"]
            }
        }
        "pt" if parts.any(|part| part == "br") => vec!["pt-BR", "pt-PT"],
        "pt" => vec!["pt-PT", "pt-BR"],
        "sr" => vec!["sr-Latn", "sr"],
        "no" => vec!["nb"],
        "tl" => vec!["fil"],
        "in" => vec!["id"],
        _ => vec![primary],
    };
    let from_disk = |stem: String| {
        let code = BUILTIN_LANGUAGES
            .iter()
            .find(|(known, _)| {
                normalized_locale(&stem).is_some_and(|stem| known.eq_ignore_ascii_case(&stem))
            })
            .map_or_else(|| stem.clone(), |(code, _)| (*code).into());
        (code, stem)
    };
    // Soundly validated names can be opened directly; enumerate only for case
    // variants or imported packs stored under a noncanonical spelling.
    let choices = std::iter::once(locale.as_str()).chain(alternatives);
    let mut disk_codes: Option<Vec<String>> = None;
    for choice in choices {
        let canonical = BUILTIN_LANGUAGES
            .iter()
            .find(|(known, _)| known.eq_ignore_ascii_case(choice))
            .map_or(choice, |(known, _)| *known);
        if directory.join(format!("{canonical}.lang")).is_file() {
            return Some(from_disk(canonical.to_owned()));
        }
        let codes = disk_codes.get_or_insert_with(|| available_codes(directory));
        if let Some(stem) = codes.iter().find(|code| {
            normalized_locale(code).is_some_and(|code| code.eq_ignore_ascii_case(choice))
        }) {
            return Some(from_disk(stem.clone()));
        }
    }
    None
}

/// Report the effective bundled or custom language ID without rewriting a saved preference.
pub fn resolve_language_code(directory: &Path, requested: &str) -> String {
    resolve_catalog(directory, requested).map_or_else(|| "ko".into(), |(code, _)| code)
}

pub fn available_codes(directory: &Path) -> Vec<String> {
    let mut codes: Vec<_> = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file()
                || !path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("lang"))
            {
                return None;
            }
            path.file_stem()?.to_str().map(str::to_owned)
        })
        .collect();
    codes.sort_by_key(|code| code.to_lowercase());
    codes.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    codes
}

#[derive(Clone, Debug, Default)]
pub struct MacroPane {
    pub path: PathBuf,
    pub focused: Option<String>,
    pub selected: Vec<String>,
    /// Some (including an empty list) is an authoritative physical target
    /// list, not basenames to be joined to the displayed folder.
    pub selected_paths: Option<Vec<PathBuf>>,
    pub focused_is_dir: Option<bool>,
}

fn drive(path: &str) -> String {
    if path.as_bytes().get(1) == Some(&b':') {
        return format!("{}\\", &path[..2]);
    }
    if let Some(unc) = path.strip_prefix(r"\\") {
        let mut parts = unc.split('\\');
        if let (Some(server), Some(share)) = (parts.next(), parts.next()) {
            return format!(r"\\{server}\{share}\");
        }
    }
    if path.starts_with('/') {
        return "/".into();
    }
    String::new()
}
fn split_name(name: &str) -> (&str, &str) {
    name.rsplit_once('.').unwrap_or((name, ""))
}
fn pane_value(group: &str, pane: &MacroPane) -> String {
    let path = pane.path.to_string_lossy();
    let focused = pane.focused.as_deref().unwrap_or("");
    let (stem, ext) = if pane
        .focused_is_dir
        .unwrap_or_else(|| pane.path.join(focused).is_dir())
    {
        (focused, "")
    } else {
        split_name(focused)
    };
    match group {
        "SELECTED" => {
            if let Some(paths) = &pane.selected_paths {
                return paths
                    .iter()
                    .map(|path| format!("\"{}\"", path.to_string_lossy()))
                    .collect::<Vec<_>>()
                    .join(" ");
            }
            let selected = if pane.selected.is_empty() {
                pane.focused.iter().map(String::as_str).collect::<Vec<_>>()
            } else {
                pane.selected.iter().map(String::as_str).collect()
            };
            selected
                .into_iter()
                .map(|name| {
                    let full = if name == ".." {
                        pane.path
                            .parent()
                            .unwrap_or(&pane.path)
                            .to_string_lossy()
                            .into_owned()
                    } else if path.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{}\\{}", path.trim_end_matches(['\\', '/']), name)
                    };
                    format!("\"{full}\"")
                })
                .collect::<Vec<_>>()
                .join(" ")
        }
        "PATH" => {
            if path.is_empty() || path.ends_with('\\') {
                path.into_owned()
            } else {
                format!("{path}\\")
            }
        }
        "DRIVE" => drive(&path),
        "FILENAME" => focused.to_owned(),
        "NAME" => stem.to_owned(),
        "EXTENSION" => ext.to_owned(),
        _ => String::new(),
    }
}
pub fn expand_command(
    text: &str,
    active: &MacroPane,
    left: &MacroPane,
    right: &MacroPane,
) -> String {
    let mut result = text.to_owned();
    for (legacy, group) in [
        ("!..!", "SELECTED"),
        ("!\\", "PATH"),
        ("!:", "DRIVE"),
        ("!.!", "FILENAME"),
        ("!,", "NAME"),
        (",!", "EXTENSION"),
    ] {
        for (token, pane) in [
            (legacy.to_owned(), active),
            (format!("$({group})"), active),
            (format!("$({group}1)"), left),
            (format!("$({group}2)"), right),
        ] {
            // Original FUN_00442dd4 replaces each token with FUN_0040d5a8 (StrCmpNIW at every position, so case does not matter).
            let regex = regex::RegexBuilder::new(&regex::escape(&token))
                .case_insensitive(true)
                .build()
                .expect("escaped token");
            result = regex
                .replace_all(&result, regex::NoExpand(&pane_value(group, pane)))
                .into_owned();
        }
    }
    result
}

/// Program macros are case sensitive in command fields, and do not expand environment variables.
pub fn expand_program_macros(text: &str, directory: &Path) -> String {
    let path = directory.to_string_lossy();
    let path = if path.len() > 3 {
        path.trim_end_matches('\\')
    } else {
        &path
    };
    text.replace("$(PROGRAMDIR)", path)
        .replace("$(PROGRAMDRIVE)", &drive(path))
}
pub fn strip_function_key_label(command: &str) -> &str {
    if command.starts_with('[') {
        command.split_once(']').map(|(_, c)| c).unwrap_or("")
    } else {
        command
    }
}
pub fn take_parameter_prompt(arguments: &mut String) -> bool {
    if let Some(index) = arguments.find("%p").or_else(|| arguments.find("%P")) {
        arguments.replace_range(index..index + 2, "");
        true
    } else {
        false
    }
}

/// C# NexusFileMacroService.ExpandSetting: %environment variables% and $(PROGRAMDIR)/$(PROGRAMDRIVE).
pub fn expand_setting(value: &str) -> String {
    let env = regex::Regex::new(r"%([^%]+)%").expect("constant regex");
    let value = env.replace_all(value, |capture: &regex::Captures<'_>| {
        std::env::var(&capture[1]).unwrap_or_else(|_| capture[0].to_owned())
    });
    let directory = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_owned))
        .unwrap_or_default();
    let macro_pattern =
        regex::Regex::new(r"(?i)\$\((PROGRAMDIR|PROGRAMDRIVE)\)").expect("constant regex");
    macro_pattern
        .replace_all(&value, |capture: &regex::Captures<'_>| {
            if capture[1].eq_ignore_ascii_case("PROGRAMDIR") {
                directory.to_string_lossy().into_owned()
            } else {
                drive(&directory.to_string_lossy())
            }
        })
        .into_owned()
}

/// Imports only the explicitly supplied source; never saves or touches a default profile.
/// The keys are the ones the original reads at startup in FUN_00474dac (nexusfile.ini [Window] maximized, dualview, … looked up by name)
/// and writes back in FUN_0046ff1c (one "%s=%d" / "%s=%s" line per key, FUN_0046fd54 / FUN_0046fe1c); its default shortcut list
/// (miOpen=Enter, …) is built by FUN_0047a788 at startup. NDR keeps one settings.json and only imports the ini.
pub fn import_ini(path: &Path) -> Result<Settings, String> {
    use serde_json::json;
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let sample = &bytes[..bytes.len().min(128)];
    let utf16 = bytes.len() >= 4
        && bytes.len().is_multiple_of(2)
        && sample
            .iter()
            .skip(1)
            .step_by(2)
            .filter(|&&b| b == 0)
            .count()
            >= sample.len() / 8;
    let mut raw = BTreeMap::new();
    let mut section = "";
    let content = decode(&bytes, utf16);
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with([';', '#']) || line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim();
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let name = format!("{section}.{}", key.trim());
            if let Some(existing) = raw
                .keys()
                .find(|key: &&String| key.eq_ignore_ascii_case(&name))
                .cloned()
            {
                raw.remove(&existing);
            }
            raw.insert(name, value.trim().trim_matches('"').to_owned());
        }
    }
    let parsed: HashMap<_, _> = raw
        .iter()
        .map(|(k, v)| (k.to_lowercase(), v.clone()))
        .collect();
    let get = |section: &str, key: &str| {
        parsed
            .get(&format!("{section}.{key}").to_lowercase())
            .map(String::as_str)
    };
    let mut settings = Settings::default();
    settings.values.insert("LegacyIniValues".into(), json!(raw));
    settings.set_text(
        "LegacyIniPath",
        fs::canonicalize(path)
            .map_err(|e| e.to_string())?
            .to_string_lossy(),
    );
    for (property, section, key, default) in [
        ("DualPaneMode", "Window", "dualview", true),
        ("WindowMaximized", "Window", "maximized", false),
        ("UseWindowAlpha", "Window", "usewndalpha", false),
        ("HideWhenMinimized", "Window", "hidewhenminimized", false),
        ("ShowToolBar", "Show", "stoolbar", true),
        ("ShowFunctionBar", "Show", "sbuttonbar", true),
        ("ShowFolderDiskInfoBar", "Show", "sfolderinfobar", true),
        ("ShowFileInfoBar", "Show", "sfileinfobar", true),
        ("ShowExtensionInfoBar", "Show", "sextinfobar", false),
        ("ShowVerticalBar", "Show", "svertbar", true),
        ("ShowDriveButtons", "Show", "sdrivebtns", false),
        ("ShowAddressBar", "Show", "saddressbar", true),
        ("ShowIcons", "Display", "showicon", true),
        ("ShowDriveList", "Display", "showdrivelist", true),
        ("ShowColumnLines", "Display", "showcolline", true),
        ("ShowRowLines", "Display", "showrowline", false),
        ("UseMenuAlpha", "Display", "usemenualpha", true),
        ("ShowFileType", "Display", "showfiletype", true),
        ("UseDateAge", "Display", "usedateage", true),
        (
            "UseThousandsSeparator",
            "Display",
            "thousandsseparator",
            true,
        ),
        ("AttachExtensionToName", "Display", "attachext", false),
        ("ConfirmDelete", "Confirm", "delconfirm", true),
        ("ConfirmDragDrop", "Confirm", "confirmdrop", true),
        ("SaveDriveFolders", "Operation", "savedrivefolders", true),
        (
            "RemoveReadOnlyWhenCopying",
            "Operation",
            "remreadonly",
            true,
        ),
        ("RenameWithExtension", "Operation", "renamewithext", true),
        ("SelectFolders", "Operation", "selectfolder", false),
        ("UseExplorerMenu", "Operation", "explorermenu", false),
        ("ShowDeleteButton", "Operation", "showdelbtn", true),
        (
            "CheckForUpdatesOnStartup",
            "Operation",
            "checkupdate",
            false,
        ),
        (
            "UseAlternateDriveHandling",
            "Operation",
            "hanshdrive",
            false,
        ),
        ("UseLogicalSort", "Operation", "uselogsort", true),
        ("UseTabs", "Operation", "usetab", true),
        ("UseOverlayIcons", "Operation", "overlay", true),
        ("UseCopyHandler", "Operation", "usecopyhandler", false),
        ("UseSingleInstance", "Operation", "runonce", false),
        ("UseDescriptionFile", "Operation", "useion", true),
        ("SaveFolderTreeState", "Tree", "tfileinroot", true),
        ("TreeWindowMatchesMainSize", "Tree", "tmainwndsize", true),
        ("TreeWindowMaximized", "Tree", "tmaximized", false),
        ("ShowHiddenFoldersInTree", "Tree", "tshowhidden", false),
        ("ShowFolderTreeIcons", "Tree", "tshowicon", true),
    ] {
        let value = get(section, key)
            .and_then(|s| {
                if s.eq_ignore_ascii_case("true") {
                    Some(true)
                } else if s.eq_ignore_ascii_case("false") {
                    Some(false)
                } else {
                    s.parse::<i64>().ok().map(|n| n != 0)
                }
            })
            .unwrap_or(default);
        settings.set_flag(property, value);
    }
    for (property, section, key, default) in [
        ("WindowLeft", "Window", "left", 10.),
        ("WindowTop", "Window", "top", 10.),
        ("WindowWidth", "Window", "width", 1450.),
        ("WindowHeight", "Window", "height", 900.),
        ("WindowAlpha", "Window", "wndalpha", 210.),
        ("CharacterCase", "Display", "charcase", 0.),
        ("ListLineSpace", "Display", "linespace", 0.),
        ("ThumbnailSize", "Display", "thumbsize", 120.),
        ("DefaultDeleteButton", "Operation", "defdelbtn", 2.),
        ("MaxRecentFileCount", "Operation", "mufcount", 10.),
        ("DefaultDestinationMode", "Operation", "defdest", 0.),
        ("PathClickMode", "Operation", "pathclick", 0.),
        ("TreeWindowLeft", "Tree", "tleft", 10.),
        ("TreeWindowTop", "Tree", "ttop", 10.),
        ("TreeWindowWidth", "Tree", "twidth", 800.),
        ("TreeWindowHeight", "Tree", "theight", 600.),
        ("FolderTreeItemWidth", "Tree", "titemwidth", 130.),
        ("FolderTreeDepth", "Tree", "tfullrefreshlevel", 10.),
        ("DefaultArchiveFormatIndex", "ArcDlg", "arcformat", 1.),
        (
            "DefaultArchiveCompressionPresetIndex",
            "ArcDlg",
            "arccomplevel",
            1.,
        ),
    ] {
        let decimal = matches!(
            property,
            "WindowLeft"
                | "WindowTop"
                | "WindowWidth"
                | "WindowHeight"
                | "TreeWindowLeft"
                | "TreeWindowTop"
                | "TreeWindowWidth"
                | "TreeWindowHeight"
        );
        let mut number = get(section, key)
            .and_then(|v| {
                if decimal {
                    v.parse::<f64>().ok()
                } else {
                    v.parse::<i64>().ok().map(|n| n as f64)
                }
            })
            .filter(|v| v.is_finite())
            .unwrap_or(default);
        if property == "PathClickMode" {
            number = number.clamp(0., 2.);
        }
        if property == "WindowAlpha" {
            number = number.clamp(0., 255.);
        }
        settings.values.insert(
            property.into(),
            if decimal {
                json!(number)
            } else {
                json!(number as i64)
            },
        );
    }
    for (property, section, key, default) in [
        ("DateFormat", "Display", "dateformat", "yyyy-MM-dd"),
        ("TimeFormat", "Display", "timeformat", "HH:mm"),
        ("ExplorerShortcutKey", "Operation", "shortcutkey", "Q"),
        ("CopyHandlerPath", "Operation", "copyhandler", ""),
        ("TextViewerPath", "ExtProg", "textviewer", "notepad.exe"),
        ("TextEditorPath", "ExtProg", "texteditor", "notepad.exe"),
        ("OpenWithParameters", "ExtProg", "OpenWithParam", ""),
    ] {
        settings.set_text(
            property,
            expand_setting(get(section, key).unwrap_or(default)),
        );
    }
    for (side, section, index) in [("Left", "View1", 1), ("Right", "View2", 2)] {
        for (property, key) in [("Path", "lastpath"), ("StartPath", "startpath")] {
            if let Some(v) = get(section, &format!("{key}{index}")) {
                settings.set_text(&format!("{side}{property}"), expand_setting(v));
            }
        }
        for (property, key) in [
            ("ShowHiddenFiles", "showhidden"),
            ("SortDescending", "sortdesc"),
            ("FolderSortDescending", "foldersortdesc"),
            ("AlwaysShowFolderSize", "alwaysshowsize"),
            ("StartPathEnabled", "usestartpath"),
            ("FolderTree", "showtree"),
        ] {
            let value = get(section, &format!("{key}{index}"))
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            let key = if property == "FolderTree" {
                format!("Show{side}FolderTree")
            } else {
                format!("{side}{property}")
            };
            settings.set_flag(&key, value);
        }
        for (property, key, default) in [
            ("FolderTreeWidth", "treewidth", 120),
            ("PaneWidth", "viewwidth", 50),
            ("ScrollStep", "scrollstep", 2),
            ("ColumnCount", "listcolumn", 0),
        ] {
            settings.values.insert(
                format!("{side}{property}"),
                json!(
                    get(section, &format!("{key}{index}"))
                        .and_then(|v| v.parse::<i64>().ok())
                        .unwrap_or(default)
                ),
            );
        }
        for (property, key) in [("SortMode", "sort"), ("FolderSortMode", "foldersort")] {
            // Original TNXFileSortType: 1 name ... 6 color; foldersort 0 (the default) follows the file sort (listing::effective_folder_sort).
            let folder = key == "foldersort";
            let mode = match get(section, &format!("{key}{index}")).unwrap_or(if folder {
                "0"
            } else {
                "1"
            }) {
                "0" if folder => "Auto",
                "2" => "Extension",
                "3" => "Size",
                "4" => "Modified",
                "5" => "Attributes",
                "6" => "Color",
                _ => "Name",
            };
            settings.set_text(&format!("{side}{property}"), mode);
        }
        // Original ReadInteger(View, viewstyleN, 0): 0 (auto) when missing.
        let mode = match get(section, &format!("viewstyle{index}")).unwrap_or("0") {
            "1" => "Names",
            "2" => "Details",
            "3" => "Thumbnails",
            _ => "Auto",
        };
        settings.set_text(&format!("{side}ViewStyle"), mode);
    }
    // The size in the original listfont/treefont "\"name\",size,style" is in points (TFont.Size). ListFontSize is pixels, so it is converted
    // (NDR default 14 px when missing). FolderTreeFontSize stays in points.
    // Original FUN_0046fb30 splits it with CommaText and uses it only with exactly 3 parts: name, StrToIntDef(size, 8), StrToIntDef(style, 0).
    for (property, section, key, default_size, pixels) in [
        (
            "List",
            "Display",
            "listfont",
            crate::settings::DEFAULT_LIST_FONT_PIXELS,
            true,
        ),
        ("FolderTree", "Tree", "treefont", 9., false),
    ] {
        let font = get(section, key).unwrap_or("");
        let mut pieces = font.split(',');
        let family = pieces.next().unwrap_or("").trim().trim_matches('"');
        settings.set_text(
            &format!("{property}Font"),
            if family.is_empty() {
                "Segoe UI"
            } else {
                family
            },
        );
        let size = pieces
            .next()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .map(|points| {
                if pixels {
                    crate::settings::font_points_to_pixels(points)
                } else {
                    points
                }
            })
            .unwrap_or(default_size)
            .clamp(8., 32.);
        settings
            .values
            .insert(format!("{property}FontSize"), json!(size));
        // Original "\"name\",size,style": style = TFontStyles byte (1 bold, 2 italic, 4 underline, 8 strikeout).
        let style = pieces
            .next()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .map_or(0, |v| v & 0x0F);
        settings
            .values
            .insert(format!("{property}FontStyle"), json!(style));
    }
    let theme = match get("Window", "skin")
        .unwrap_or("black")
        .to_lowercase()
        .as_str()
    {
        "black" | "nexus" => "Nexus",
        "classic" => "Classic",
        "gray" | "grey" => "Nexus",
        "white" | "light" => "Light",
        "system" => "System",
        _ => "Dark",
    };
    settings.set_text("Theme", theme);
    settings.set_flag(
        "StartWithRightPaneActive",
        get("Window", "lastfocus") == Some("1"),
    );
    settings.set_flag(
        "ShowFolderTree",
        settings.flag("ShowLeftFolderTree", false) || settings.flag("ShowRightFolderTree", false),
    );
    settings.set_flag(
        "NavigateOnPathClick",
        settings.values["PathClickMode"].as_f64() == Some(1.),
    );
    settings.set_flag(
        "HasWindowBounds",
        ["width", "height", "maximized"]
            .iter()
            .any(|k| get("Window", k).is_some()),
    );
    settings.set_flag(
        "HasTreeWindowBounds",
        ["twidth", "theight", "tmaximized"]
            .iter()
            .any(|k| get("Tree", k).is_some()),
    );
    settings.set_flag("ShowDeleteToolbarButton", true);
    // Original [Operation] completesound (setting +0xdc, completion sound 0x43d9fc) and playwav (+0xf0, 0x483c79 plays .wav inside the program)
    // are separate values. Both default to on (0x46f03a, 0x46f088).
    let on = |key: &str| {
        get("Operation", key)
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(true)
    };
    settings.set_flag("PlayCompletionSound", on("completesound"));
    settings.set_flag("PlayWaveInProgram", on("playwav"));
    if let Some(mode) = get("Operation", "esckey")
        .and_then(|v| v.parse::<u8>().ok())
        .filter(|v| *v <= 4)
    {
        settings
            .values
            .insert("EscapeKeyAction".into(), json!(mode));
    }
    let format = match get("ArcDlg", "arcformat").unwrap_or("1") {
        "1" => Some("zip"),
        "2" => Some("rar"),
        "3" => Some("7z"),
        "4" => Some("alz"),
        "5" => Some("arj"),
        _ => None,
    };
    settings
        .values
        .insert("DefaultArchiveFormatExtension".into(), json!(format));
    settings.set_strings(
        "WorkingFolders",
        (1..=5)
            .map(|n| expand_setting(get("WorkFolder", &format!("WF{n}")).unwrap_or("")))
            .collect(),
    );
    settings.values.insert(
        "FunctionKeys".into(),
        json!(raw_section(&content, "FuncKey")),
    );
    let special: BTreeMap<_, _> = [
        ("Documents", "path_documents"),
        ("Pictures", "path_pictures"),
        ("Music", "path_musics"),
        ("Videos", "path_videos"),
        ("Downloads", "path_downloads"),
    ]
    .iter()
    .filter_map(|(name, key)| {
        get("Paths", key)
            .filter(|v| !v.is_empty())
            .map(|v| (*name, expand_setting(v)))
    })
    .collect();
    settings
        .values
        .insert("SpecialFolderPaths".into(), json!(special));
    let parent = path.parent().unwrap_or(Path::new("."));
    let shortcut = parent.join("shortcut.ini");
    if shortcut.is_file() {
        settings.set_text("OriginalShortcutMapText", read_shortcut_file(&shortcut)?);
    }
    let excludes = parent.join("treeexcludes.ini");
    if excludes.is_file() {
        let text = decode(&fs::read(excludes).map_err(|e| e.to_string())?, false);
        settings.set_strings(
            "FolderTreeExcludedPaths",
            text.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with([';', '#']))
                .map(expand_setting)
                .collect(),
        );
    }
    import_sidecars(&mut settings, parent, path)?;
    settings.normalize();
    Ok(settings)
}
fn raw_section(content: &str, wanted: &str) -> BTreeMap<String, String> {
    let mut inside = false;
    let mut result = BTreeMap::new();
    for line in content.lines().map(str::trim) {
        if line.starts_with('[') && line.ends_with(']') {
            inside = line[1..line.len() - 1].eq_ignore_ascii_case(wanted);
            continue;
        }
        if inside
            && !line.starts_with([';', '#'])
            && let Some((k, v)) = line.split_once('=')
        {
            result.insert(k.trim().into(), v.trim().trim_matches('"').into());
        }
    }
    result
}

fn read_utf16_sidecar(path: &Path) -> Result<Option<String>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(decode(&bytes, true))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}
fn import_sidecars(settings: &mut Settings, parent: &Path, ini: &Path) -> Result<(), String> {
    use serde_json::json;
    if let Some(text) = read_utf16_sidecar(&parent.join("favorits.save"))? {
        // Original FUN_004101bc: clears the 20 slots (FUN_00410948), reads favorits.save as Unicode with a Tab name/value separator ('='
        // for "NEXUSFILEFAV.VER2"); versioned lines give slot = StrToIntDef(first 2 chars, -1) (< 20), name = the next 255 chars and
        // value = Values[name]; a VER2 file is saved again as VER2.1 (FUN_00410778). Fixed: a negative slot such as "-5" is skipped
        // (the original only rejected -1 and wrote outside the table).
        let lines: Vec<_> = text.lines().collect();
        let mut slots = vec![(String::new(), String::new()); 20];
        let versioned = lines
            .first()
            .is_some_and(|line| matches!(*line, "NEXUSFILEFAV.VER2.1" | "NEXUSFILEFAV.VER2"));
        let separator = if lines.first() == Some(&"NEXUSFILEFAV.VER2") {
            '='
        } else {
            '\t'
        };
        let rows: Vec<_> = lines
            .iter()
            .map(|line| line.split_once(separator))
            .collect();
        for (index, row) in rows.iter().enumerate().skip(usize::from(versioned)) {
            let key = row.map(|(k, _)| k).unwrap_or("");
            let (slot, name) = if versioned {
                let prefix: String = key.chars().take(2).collect();
                let Some(slot) = prefix.parse::<usize>().ok().filter(|n| *n < 20) else {
                    continue;
                };
                (slot, key.chars().skip(2).take(255).collect::<String>())
            } else {
                if index >= 20 {
                    break;
                }
                (index, key.into())
            };
            let value = rows
                .iter()
                .flatten()
                .find(|(name, _)| name.eq_ignore_ascii_case(key))
                .map(|(_, value)| (*value).to_owned())
                .unwrap_or_default();
            slots[slot] = (name, value);
        }
        settings.set_strings("Favorites", slots.iter().map(|(_, v)| v.clone()).collect());
        settings.set_strings("FavoriteNames", slots.into_iter().map(|(n, _)| n).collect());
    }
    // Original tabs.save writer FUN_0046dad8: "NEXUSFILETABS.VER1", then "[Tab%d]" per pane followed by that pane's tab lines, saved as Unicode.
    // The reader FUN_0046d4b4 takes the pane number from "[Tab%d]" and every non-empty line after it; an older file ("[Tabs%d]" sections of
    // name=value lines) is converted and saved again in the new form.
    if let Some(text) = read_utf16_sidecar(&parent.join("tabs.save"))? {
        let lines: Vec<_> = text.lines().collect();
        let mut panes: [Vec<String>; 2] = [Vec::new(), Vec::new()];
        if lines.first() == Some(&"NEXUSFILETABS.VER1") {
            let mut pane = Some(0);
            for line in lines.iter().skip(1) {
                if line.starts_with("[Tab") && line.len() >= 5 {
                    pane = line
                        .get(4..line.len() - 1)
                        .and_then(|s| s.parse::<usize>().ok())
                        .filter(|n| *n < 2);
                    continue;
                }
                if let Some(pane) = pane
                    && let Some((_, path)) = line.split_once('\t')
                    && !path.is_empty()
                {
                    panes[pane].push(path.into());
                }
            }
        } else {
            for (pane, paths) in panes.iter_mut().enumerate() {
                if let Some(index) = lines
                    .iter()
                    .position(|line| line.eq_ignore_ascii_case(&format!("[Tabs{pane}]")))
                {
                    for line in lines
                        .iter()
                        .skip(index + 1)
                        .take_while(|line| !line.is_empty() && !line.starts_with("[Tabs"))
                    {
                        if let Some((_, path)) = line.split_once('=')
                            && !path.is_empty()
                        {
                            paths.push(path.into());
                        }
                    }
                }
            }
        }
        for (pane, side) in panes.iter_mut().zip(["Left", "Right"]) {
            let use_start = settings.flag(&format!("{side}StartPathEnabled"), false);
            let start = settings.text(&format!("{side}StartPath"), "");
            let current = if use_start && !start.trim().is_empty() {
                start
            } else {
                settings.text(&format!("{side}Path"), "")
            };
            let index = pane
                .iter()
                .position(|path| path.eq_ignore_ascii_case(&current))
                .unwrap_or_else(|| {
                    if pane.len() == 1 && use_start {
                        pane[0] = current;
                        0
                    } else {
                        pane.push(current);
                        pane.len() - 1
                    }
                });
            settings.set_strings(&format!("{side}Tabs"), std::mem::take(pane));
            settings
                .values
                .insert(format!("Selected{side}Tab"), json!(index));
        }
    }
    for (file, key) in [
        ("history_cmd.save", "CommandHistory"),
        ("history_exe.save", "ExecutableHistory"),
    ] {
        if let Some(text) = read_utf16_sidecar(&parent.join(file))? {
            settings.set_strings(key, text.lines().map(str::to_owned).collect());
        }
    }
    if let Some(text) = read_utf16_sidecar(&parent.join("history_drive.save"))? {
        let mut known = HashSet::new();
        let mut folders = BTreeMap::new();
        for line in text.lines() {
            if let Some((name, path)) = line.split_once('=')
                && !name.is_empty()
                && known.insert(name.to_lowercase())
            {
                folders.insert(name, path);
            }
        }
        settings
            .values
            .insert("LastFoldersByDrive".into(), json!(folders));
    }
    if let Some(text) = read_utf16_sidecar(&parent.join("ftpsite.ini"))? {
        let mut sites = Vec::new();
        let mut header = None;
        let mut rows = Vec::new();
        for line in text.lines() {
            if line.starts_with('[') {
                if let Some(name) = header {
                    sites.push(import_remote_site(name, &rows)?);
                }
                header = Some(line);
                rows.clear();
            } else if header.is_some() {
                rows.push(line);
            }
        }
        if let Some(name) = header {
            sites.push(import_remote_site(name, &rows)?);
        }
        settings.values.insert("RemoteSites".into(), json!(sites));
    }
    if let Some(text) = read_utf16_sidecar(&parent.join("history_dest.save"))? {
        settings.values.insert(
            "MostUsedDestinations".into(),
            json!(import_destination_history(&text)),
        );
    }
    let col = ini.with_extension("col");
    if col.is_file() {
        let bytes = fs::read(col).map_err(|e| e.to_string())?;
        if let Ok(map) = crate::styles::ColorMap::parse(&decode(&bytes, false)) {
            let hex = |color: &[u8; 4]| format!("{:02X}{:02X}{:02X}", color[0], color[1], color[2]);
            let elements: BTreeMap<_, _> = map
                .elements
                .iter()
                .map(|(key, color)| (key.clone(), hex(color)))
                .collect();
            let extensions: BTreeMap<_, _> = map
                .extensions
                .iter()
                .map(|(key, color)| (key.clone(), format!("#{}", hex(color))))
                .collect();
            settings.set_flag("UseNexusFileColorMap", !elements.is_empty());
            settings
                .values
                .insert("NexusFileColorMapValues".into(), json!(elements));
            settings
                .values
                .insert("ExtensionColors".into(), json!(extensions));
        }
    }
    Ok(())
}
/// Original ftpsite.ini reader FUN_00457b6c: a trimmed line starting with "[" opens a site whose name drops the first and last character, the
/// following lines up to the next "[" are its Values; FUN_00457720 reads host, port (StrToIntDef 21), user, pass (hex FUN_00456f50 then RC4
/// FUN_00456d5c), remotedir, passive (StrToIntDef 1, nonzero = on) and servertype.
fn import_remote_site(header: &str, rows: &[&str]) -> Result<serde_json::Value, String> {
    let get = |wanted: &str| {
        rows.iter()
            .find_map(|line| {
                line.split_once('=')
                    .filter(|(key, _)| key.eq_ignore_ascii_case(wanted))
                    .map(|(_, value)| value)
            })
            .unwrap_or("")
    };
    let name: String = header
        .chars()
        .skip(1)
        .take(header.chars().count().saturating_sub(2))
        .collect();
    let password = decode_legacy_password(get("pass"));
    let encrypted = if password.is_empty() {
        String::new()
    } else {
        crate::native::protect_secret(&password)?
    };
    Ok(
        serde_json::json!({"Name":name,"Host":get("host"),"Port":get("port").parse::<i32>().unwrap_or(21),"User":get("user"),"EncryptedPassword":encrypted,"RemoteDirectory":get("remotedir"),"Passive":get("passive").parse::<i32>().map(|n|n!=0).unwrap_or(true),"Protocol":if get("servertype").eq_ignore_ascii_case("SFTP"){"SFTP"}else{"FTP"}}),
    )
}
/// Legacy FTP password RC4 compatibility. The returned secret is for immediate DPAPI protection.
pub fn decode_legacy_password(encoded: &str) -> String {
    let chars: Vec<_> = encoded.chars().collect();
    let mut data: Vec<u16> = chars
        .chunks(2)
        .map(|chunk| u16::from_str_radix(&chunk.iter().collect::<String>(), 16).unwrap_or(0))
        .collect();
    data.push(0);
    let mut state: [usize; 256] = std::array::from_fn(|i| i);
    let key = b"xxx.xiles.net";
    let mut j = 0;
    for i in 0..256 {
        j = (j + state[i] + key[i % key.len()] as usize) & 255;
        state.swap(i, j);
    }
    let mut i = 0;
    j = 0;
    for value in data.iter_mut().take(chars.len() / 2) {
        i = (i + 1) & 255;
        j = (j + state[i]) & 255;
        state.swap(i, j);
        *value ^= state[(state[i] + state[j]) & 255] as u16;
    }
    let end = data.iter().position(|v| *v == 0).unwrap_or(data.len());
    String::from_utf16_lossy(&data[..end])
}
/// Original FUN_0046ddf0: the date is read by position (Copy of characters 1-4, 6-7, 9-10, 12-13, 15-16, 18-19 + StrToInt), so the
/// separators written by the locale do not matter. Fixed: NDR accepted only "-" and ":" and dropped every entry written with "/" or ".".
fn positional_date_time(text: &str) -> Option<chrono::NaiveDateTime> {
    let chars: Vec<char> = text.trim().chars().collect();
    let number = |from: usize, to: usize| -> Option<u32> {
        chars.get(from..to)?.iter().collect::<String>().parse().ok()
    };
    chrono::NaiveDate::from_ymd_opt(number(0, 4)? as i32, number(5, 7)?, number(8, 10)?)?
        .and_hms_opt(number(11, 13)?, number(14, 16)?, number(17, 19)?)
}

/// Original destination history (dest file): FUN_0046e008 reads it (Unicode; "NEXUSFILEDEST.VER1", then tab-separated path, count, date,
/// kept only when newer than the age limit; an older "path=count" file is converted and saved again), FUN_0046e4dc writes it ("%s\t%d\t%s",
/// skipping folders that no longer exist, date = FormatDateTime("yyyy/mm/dd hh:nn:ss"), whose '/' and ':' become the locale separators).
fn import_destination_history(text: &str) -> Vec<serde_json::Value> {
    use chrono::{Local, SecondsFormat, TimeZone, Utc};
    let mut lines = text.lines();
    let Some(first) = lines.next() else {
        return Vec::new();
    };
    let now = Local::now();
    let cutoff = now.naive_local() - chrono::Duration::days(60);
    if first == "NEXUSFILEDEST.VER1" {
        lines.filter_map(|line|{
            let fields:Vec<_>=line.split('\t').collect();if fields.len()!=3{return None;}
            let count=fields[1].trim().parse::<i32>().ok()?;let used=positional_date_time(fields[2])?;
            if used<=cutoff{return None;}
            let utc=Local.from_local_datetime(&used).latest()?.with_timezone(&Utc);
            Some(serde_json::json!({"Path":fields[0],"UseCount":count,"LastUsedUtc":utc.to_rfc3339_opts(SecondsFormat::Secs,true)}))
        }).collect()
    } else {
        std::iter::once(first).chain(lines).filter_map(|line|{
            let (path,count)=line.split_once('=')?;let count=count.trim().parse::<i32>().ok()?;
            Some(serde_json::json!({"Path":path,"UseCount":count,"LastUsedUtc":now.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Secs,true)}))
        }).collect()
    }
}

#[derive(Clone, Debug, Default)]
pub struct RenameSpec {
    pub find: String,
    pub replace: String,
    pub prefix: String,
    pub suffix: String,
    pub start: Option<u64>,
    pub digits: usize,
    pub case_mode: String,
    pub extension: Option<String>,
}

/// Ordered advanced rename rule, serialized with the original PascalCase field names.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct RenameRule {
    pub action: String,
    pub target: String,
    pub text: String,
    pub find: String,
    pub replace: String,
    pub position: String,
    pub case_mode: String,
    pub delete_from_mode: String,
    pub delete_to_mode: String,
    pub delete_direction: String,
    pub delete_to_delimiter: String,
    pub index: i64,
    pub count: i64,
    pub start: i64,
    pub step: i64,
    pub digits: usize,
}
impl Default for RenameRule {
    fn default() -> Self {
        Self {
            action: "Replace".into(),
            target: "Name".into(),
            text: String::new(),
            find: String::new(),
            replace: String::new(),
            position: "All".into(),
            case_mode: "Upper".into(),
            delete_from_mode: "Position".into(),
            delete_to_mode: "Count".into(),
            delete_direction: "LeftToRight".into(),
            delete_to_delimiter: String::new(),
            index: 1,
            count: 0,
            start: 1,
            step: 1,
            digits: 1,
        }
    }
}
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct RenamePreset {
    pub name: String,
    pub rules: Vec<RenameRule>,
}

/// Preview one item. Positions count Unicode characters, preserving valid supplementary characters.
pub fn rename_with_rules(
    file_name: &str,
    rules: &[RenameRule],
    item_index: usize,
    is_directory: bool,
) -> Result<String, String> {
    let (name, extension) = if is_directory {
        (file_name, "")
    } else {
        split_name(file_name)
    };
    let mut name = name.to_owned();
    let mut extension = extension.to_owned();
    for rule in rules {
        if rule.action == "Extension" {
            extension = rule.text.trim().trim_start_matches('.').into();
            continue;
        }
        let target = if rule.target == "Extension" {
            &mut extension
        } else {
            &mut name
        };
        *target = apply_rename_rule(target, rule, item_index)?;
        if rule.target == "Extension" {
            *target = target.trim_start_matches('.').into();
        }
    }
    let output = if extension.is_empty() {
        name
    } else {
        format!("{name}.{extension}")
    };
    validate_name(&output)?;
    Ok(output)
}
/// Builds previews using filesystem directory information. `apply_renames` commits this result.
pub fn rename_rules_preview(
    paths: &[PathBuf],
    rules: &[RenameRule],
) -> Result<Vec<String>, String> {
    let mut output = Vec::new();
    let mut seen = HashSet::new();
    for (index, path) in paths.iter().enumerate() {
        let name = path
            .file_name()
            .ok_or("Cannot rename a filesystem root")?
            .to_str()
            .ok_or("File name is not valid Unicode")?;
        let target = rename_with_rules(name, rules, index, path.is_dir())?;
        let parent =
            fs::canonicalize(path.parent().unwrap_or(Path::new("."))).map_err(|e| e.to_string())?;
        if !seen.insert(path_key(&parent.join(&target))) {
            return Err(format!("Duplicate result name: {target}"));
        }
        output.push(target);
    }
    Ok(output)
}
fn character_offset(text: &str, index: usize) -> usize {
    text.char_indices()
        .nth(index)
        .map(|(byte, _)| byte)
        .unwrap_or(text.len())
}
fn apply_rename_rule(value: &str, rule: &RenameRule, item_index: usize) -> Result<String, String> {
    // Original ins rule FUN_00469c48: an empty target becomes the text; last (-2) or a position past the end appends; otherwise the
    // text goes before the 1-based position (first = 1). Fixed: position 0 wrote before the buffer; it inserts at the start here.
    let insert = |text: &str| {
        let index = match rule.position.as_str() {
            "Suffix" | "Last" => value.len(),
            "Position" => character_offset(value, rule.index.saturating_sub(1).max(0) as usize),
            _ => 0,
        };
        format!("{}{text}{}", &value[..index], &value[index..])
    };
    match rule.action.as_str() {
        "Insert" => Ok(insert(&rule.text)),
        "Number" => {
            let number = rule
                .step
                .checked_mul(i64::try_from(item_index).map_err(|_| "Rename sequence overflow")?)
                .and_then(|v| rule.start.checked_add(v))
                .ok_or("Rename sequence overflow")?;
            // Original num rule FUN_0046c06c: wsprintfW("%0<digits>d", counter), counter += step per item, then inserted like ins
            // (FUN_00469c48). The width counts the minus sign ("-0003" for width 5). Previously the sign was added outside the width.
            let text = format!("{number:0width$}", width = rule.digits.clamp(1, 250));
            Ok(insert(&text))
        }
        "Replace" => {
            if rule.find.is_empty() {
                return Ok(value.into());
            }
            let regex = regex::RegexBuilder::new(&regex::escape(&rule.find))
                .case_insensitive(true)
                .build()
                .map_err(|e| e.to_string())?;
            // Original rep rule FUN_0046a45c compares case-insensitively (StrCmpNIW) at every position; First and All skip past a
            // match, Last keeps scanning from the next character, so the last match may overlap an earlier one.
            if matches!(rule.position.as_str(), "First" | "Last") {
                let found = if rule.position == "First" {
                    regex.find(value)
                } else {
                    value
                        .char_indices()
                        .rev()
                        .find_map(|(at, _)| regex.find_at(value, at).filter(|m| m.start() == at))
                };
                Ok(if let Some(m) = found {
                    format!(
                        "{}{}{}",
                        &value[..m.start()],
                        rule.replace,
                        &value[m.end()..]
                    )
                } else {
                    value.into()
                })
            } else {
                Ok(regex
                    .replace_all(value, regex::NoExpand(&rule.replace))
                    .into_owned())
            }
        }
        "Case" => Ok(match rule.case_mode.as_str() {
            "Upper" => value.to_uppercase(),
            "Lower" => value.to_lowercase(),
            "First" | "FirstLetter" => {
                let mut chars = value.chars();
                chars
                    .next()
                    .map(|c| c.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase())
                    .unwrap_or_default()
            }
            // Original cas rule FUN_0046ba18 upperword: CharLowerW, then CharUpperBuffW on the first character and on every character after
            // one of " ()[]_." (StrCSpnIW). Previously only spaces started a word.
            _ => {
                let mut out = String::with_capacity(value.len());
                let mut start = true;
                for c in value.chars() {
                    if start {
                        out.extend(c.to_uppercase());
                    } else {
                        out.extend(c.to_lowercase());
                    }
                    start = " ()[]_.".contains(c);
                }
                out
            }
        }),
        "Delete" => {
            // Original del rule FUN_0046adcc (1-based): start = 1 / length / Pos(text) + its length (forward) or − 1 (backward) / the
            // number; end = Pos(delimiter) − 1 (forward) or Pos(delimiter) (backward), or start ± (count − 1); the range between them,
            // clamped to the name, is removed. Fixed: a start text that is not found left forward deletion running from its length, a
            // count of 0 removed two characters, and a position of 0 started at 1; those now change nothing.
            let len = value.chars().count() as i64;
            if len == 0 {
                return Ok(value.into());
            }
            let forward = rule.delete_direction != "RightToLeft";
            let anchor = match rule.delete_from_mode.as_str() {
                "FromStart" => 0,
                "FromEnd" => len - 1,
                "Delimiter" => {
                    if rule.find.is_empty() {
                        return Ok(value.into());
                    }
                    let Some(index) = value.find(&rule.find) else {
                        return Ok(value.into());
                    };
                    let index = value[..index].chars().count() as i64;
                    if forward {
                        index + rule.find.chars().count() as i64
                    } else {
                        index - 1
                    }
                }
                _ => rule.index.saturating_sub(1),
            };
            if anchor < 0 {
                return Ok(value.into());
            }
            let other =
                if rule.delete_to_mode == "Delimiter" && !rule.delete_to_delimiter.is_empty() {
                    let Some(index) = value.find(&rule.delete_to_delimiter) else {
                        return Ok(value.into());
                    };
                    let index = value[..index].chars().count() as i64;
                    if forward { index - 1 } else { index }
                } else {
                    if rule.count <= 0 {
                        return Ok(value.into());
                    }
                    if forward {
                        anchor.saturating_add(rule.count - 1)
                    } else {
                        anchor.saturating_sub(rule.count - 1)
                    }
                };
            let start = anchor.min(other).max(0);
            let end = anchor.max(other).min(len - 1);
            if end < start {
                return Ok(value.into());
            }
            Ok(format!(
                "{}{}",
                &value[..character_offset(value, start as usize)],
                &value[character_offset(value, (end + 1) as usize)..]
            ))
        }
        _ => Ok(value.into()),
    }
}
pub fn validate_name(name: &str) -> Result<(), String> {
    let reserved = crate::names::is_reserved_device_name(name)
        || name.eq_ignore_ascii_case("CONIN$")
        || name.eq_ignore_ascii_case("CONOUT$");
    if name.is_empty()
        || name.ends_with([' ', '.'])
        || name.chars().any(|c| c < ' ' || "\\/:*?\"<>|".contains(c))
        || name.encode_utf16().count() > 255
        || reserved
    {
        return Err(format!("Invalid file name: {name}"));
    }
    Ok(())
}
/// Applies replace/case/prefix/sequence/suffix to the stem and preserves the extension by default.
pub fn rename_preview(names: &[String], spec: &RenameSpec) -> Result<Vec<String>, String> {
    let mut output = Vec::with_capacity(names.len());
    let mut unique = HashSet::new();
    let find = if spec.find.is_empty() {
        None
    } else {
        Some(
            regex::RegexBuilder::new(&regex::escape(&spec.find))
                .case_insensitive(true)
                .build()
                .map_err(|e| e.to_string())?,
        )
    };
    for (index, name) in names.iter().enumerate() {
        let (stem, extension) = split_name(name);
        let stem = find
            .as_ref()
            .map(|r| {
                r.replace_all(stem, regex::NoExpand(&spec.replace))
                    .into_owned()
            })
            .unwrap_or_else(|| stem.to_owned());
        let stem = match spec.case_mode.to_ascii_lowercase().as_str() {
            "upper" => stem.to_uppercase(),
            "lower" => stem.to_lowercase(),
            "first" | "firstletter" => {
                let mut chars = stem.chars();
                chars
                    .next()
                    .map(|c| c.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase())
                    .unwrap_or_default()
            }
            "title" => stem
                .split(' ')
                .map(|word| {
                    let mut c = word.chars();
                    c.next()
                        .map(|first| {
                            first.to_uppercase().collect::<String>() + &c.as_str().to_lowercase()
                        })
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join(" "),
            _ => stem,
        };
        let number = match spec.start {
            Some(start) => format!(
                "{:0width$}",
                start
                    .checked_add(index as u64)
                    .ok_or("Rename sequence overflow")?,
                width = spec.digits.clamp(1, 250)
            ),
            None => String::new(),
        };
        let extension = spec
            .extension
            .as_deref()
            .map(|s| s.trim().trim_start_matches('.'))
            .unwrap_or(extension);
        let mut target = format!("{}{stem}{number}{}", spec.prefix, spec.suffix);
        if !extension.is_empty() {
            target.push('.');
            target.push_str(extension);
        }
        validate_name(&target)?;
        if !unique.insert(target.to_lowercase()) {
            return Err(format!("Duplicate result name: {target}"));
        }
        output.push(target);
    }
    Ok(output)
}

#[cfg(windows)]
fn move_no_replace(source: &Path, destination: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    let source: Vec<_> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let destination: Vec<_> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    if unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileW(source.as_ptr(), destination.as_ptr())
    } == 0
    {
        let error = std::io::Error::last_os_error();
        return Err(format!(
            "MoveFileW source={:?}, target={:?}: {error}",
            String::from_utf16_lossy(&source[..source.len() - 1]),
            String::from_utf16_lossy(&destination[..destination.len() - 1])
        ));
    }
    Ok(())
}
#[cfg(not(windows))]
fn move_no_replace(source: &Path, destination: &Path) -> Result<(), String> {
    if fs::symlink_metadata(destination).is_ok() {
        return Err(format!("Target exists: {}", destination.display()));
    }
    fs::rename(source, destination).map_err(|e| e.to_string())
}
fn path_key(path: &Path) -> String {
    #[cfg(windows)]
    {
        crate::fsops::literal_guard_key(path)
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().to_lowercase()
    }
}

/// Preflights the entire batch, stages same-directory temporary names, then commits; supports cycles.
/// Rollback errors include recoverable temporary paths. Existing targets are never overwritten.
pub fn apply_renames(paths: &[PathBuf], names: &[String]) -> Result<(), String> {
    apply_renames_inner(paths, names, None)
}
fn apply_renames_inner(
    paths: &[PathBuf],
    names: &[String],
    fail_after: Option<usize>,
) -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if paths.len() != names.len() {
        return Err("Source and target counts differ".into());
    }
    let mut plan = Vec::new();
    let mut sources = HashSet::new();
    let mut targets = HashSet::new();
    for (path, name) in paths.iter().zip(names) {
        validate_name(name)?;
        let source_parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent_io = crate::fsops::literal_io_path(source_parent).map_err(|e| e.to_string())?;
        let source_parent = parent_io.as_ref();
        let parent = match fs::canonicalize(source_parent) {
            Ok(parent) => parent,
            Err(error) => {
                // Windows GetFinalPathNameByHandleW returns ERROR_UNRECOGNIZED_VOLUME
                // (1005) on an authenticated WinFsp-mounted NDR drive, even
                // when its real directory exists and normal Win32 rename works.
                // For that specific condition only, use the already-absolute
                // directory path after proving it is not a reparse point.
                // Ordinary disk errors still fail closed as before.
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    let safe_virtual_parent = error.raw_os_error() == Some(1005)
                        && source_parent.is_absolute()
                        && fs::symlink_metadata(source_parent)
                            .is_ok_and(|m| m.is_dir() && m.file_attributes() & 0x400 == 0);
                    if !safe_virtual_parent {
                        return Err(format!(
                            "Canonicalizing parent of {} failed: {error}",
                            path.display()
                        ));
                    }
                    source_parent.to_owned()
                }
                #[cfg(not(windows))]
                {
                    return Err(format!(
                        "Canonicalizing parent of {} failed: {error}",
                        path.display()
                    ));
                }
            }
        };
        let file_name = path.file_name().ok_or("Cannot rename a filesystem root")?;
        let source = parent.join(file_name);
        let source = crate::fsops::literal_io_path(&source)
            .map_err(|e| e.to_string())?
            .into_owned();
        fs::symlink_metadata(&source).map_err(|e| format!("{}: {e}", source.display()))?;
        let target = parent.join(name);
        if !sources.insert(path_key(&source)) {
            return Err(format!("Duplicate source: {}", source.display()));
        }
        if !targets.insert(path_key(&target)) {
            return Err(format!("Duplicate target: {}", target.display()));
        }
        plan.push((source, target));
    }
    for (source, target) in &plan {
        if plan
            .iter()
            .any(|(other, _)| other != source && source.starts_with(other))
        {
            return Err("A rename batch cannot contain an ancestor and its descendant".into());
        }
        if fs::symlink_metadata(target).is_ok() && !sources.contains(&path_key(target)) {
            return Err(format!("Target exists: {}", target.display()));
        }
    }
    plan.retain(|(source, target)| source != target);
    let mut descriptions = BTreeMap::<PathBuf, Vec<(String, String)>>::new();
    for (source, target) in &plan {
        let old = source.file_name().unwrap().to_string_lossy().into_owned();
        let new = target.file_name().unwrap().to_string_lossy().into_owned();
        if !is_description_file(&old) && !is_description_file(&new) {
            descriptions
                .entry(source.parent().unwrap().to_owned())
                .or_default()
                .push((old, new));
        }
    }
    // Keep the metadata snapshot, commit and rollback isolated from
    // other NDR comment writers, including writers through an alias path.
    // Do not acquire the lock again inside the transaction.
    let _description_write = if descriptions.is_empty() {
        None
    } else {
        Some(description_write_guard()?)
    };
    let mut backups = BTreeMap::new();
    for parent in descriptions.keys() {
        let path = parent.join("descript.dat");
        let backup = match fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.to_string()),
        };
        backups.insert(path, backup);
    }
    let mut staged = Vec::<(PathBuf, PathBuf, PathBuf, bool)>::new();
    let mut touched = Vec::new();
    let outcome = (|| {
        for (source, target) in &plan {
            let temporary = loop {
                let p = source.parent().unwrap().join(format!(
                    ".ndr-rename-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                if fs::symlink_metadata(&p).is_err() {
                    break p;
                }
            };
            move_no_replace(source, &temporary)?;
            staged.push((source.clone(), target.clone(), temporary, false));
        }
        for (index, (_, target, temporary, committed)) in staged.iter_mut().enumerate() {
            if fail_after == Some(index) {
                return Err("Injected commit failure".into());
            }
            move_no_replace(temporary, target)?;
            *committed = true;
        }
        for (parent, renames) in &descriptions {
            touched.push(parent.join("descript.dat"));
            rename_descriptions_locked(parent, renames, true)?;
        }
        Ok::<_, String>(())
    })();
    if let Err(error) = outcome {
        let mut errors = vec![error];
        for path in touched.into_iter().rev() {
            let restore = match &backups[&path] {
                Some(bytes) => write_description_bytes(&path, bytes),
                None => remove_description_file(&path),
            };
            if let Err(e) = restore {
                errors.push(format!("Description rollback {}: {e}", path.display()));
            }
        }
        // Vacate all committed targets before restoring sources, otherwise cycles collide.
        for (_, target, temporary, committed) in staged.iter_mut().rev() {
            if *committed {
                match move_no_replace(target, temporary) {
                    Ok(()) => *committed = false,
                    Err(e) => errors.push(format!(
                        "Rollback {} -> {}: {e}",
                        target.display(),
                        temporary.display()
                    )),
                }
            }
        }
        for (source, _, temporary, committed) in staged.iter().rev() {
            if !committed && let Err(e) = move_no_replace(temporary, source) {
                errors.push(format!(
                    "Rollback {} -> {}: {e}",
                    temporary.display(),
                    source.display()
                ));
            }
        }
        return Err(errors.join("\n"));
    }
    Ok(())
}

// Atomic replacement prevents torn files, but not lost read-modify-write
// updates. All NDR metadata mutations share this process-local lock.
// The lock is path-independent: different spellings, junctions, or drive
// aliases cannot bypass it. Ordinary listing/metadata reads stay lock-free.
// External applications and separate NDR processes are not covered.
fn description_write_guard() -> Result<std::sync::MutexGuard<'static, ()>, String> {
    static WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    WRITE
        .lock()
        .map_err(|_| "Description write lock poisoned".to_owned())
}

pub fn is_description_file(name: &str) -> bool {
    name.eq_ignore_ascii_case("descript.dat") || name.eq_ignore_ascii_case("descript.ion")
}
fn description_data(directory: &Path) -> Result<Vec<(String, String)>, String> {
    let exact = crate::fsops::literal_io_path(directory).map_err(|e| e.to_string())?;
    let directory = exact.as_ref();
    let path = directory.join("descript.dat");
    let bytes = match fs::read(&path) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    Ok(decode(&bytes, true)
        .lines()
        .filter_map(|line| {
            line.split_once('=')
                .filter(|(name, _)| !name.is_empty())
                .map(|(n, v)| (n.into(), v.into()))
        })
        .collect())
}
/// Original FUN_0040e86c (descriptions for a listing): with "Read comment file" on, descript.ion is read and empty lines dropped;
/// `"name with spaces" text` takes the name inside the quotes, otherwise the first space ends the name (a line without a space has no
/// description). descript.dat follows first and the descript.ion lines are appended after it, so the first match (case-insensitive
/// IndexOfName) wins and an empty DAT value hides the descript.ion text.
/// Fixed: for a quoted name the original shifted the rest left by one without shortening it, so the last character appeared twice,
/// and it kept the spaces after the first one; the text is trimmed here.
fn description_legacy(directory: &Path) -> Result<Vec<(String, String)>, String> {
    let exact = crate::fsops::literal_io_path(directory).map_err(|e| e.to_string())?;
    let directory = exact.as_ref();
    let bytes = match fs::read(directory.join("descript.ion")) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    Ok(decode(&bytes, false)
        .lines()
        .filter_map(|line| {
            let (name, value) = if let Some(quoted) = line.strip_prefix('"') {
                // Without a closing quote the line gets no '=' in the original, so it is not a description.
                quoted.split_once('"')?
            } else {
                line.split_once(' ')?
            };
            if name.is_empty() {
                None
            } else {
                Some((name.into(), value.trim().into()))
            }
        })
        .collect())
}
/// Reads descript.dat first, optionally merges descript.ion; empty DAT values mask legacy entries.
/// Keys retain source spelling. Use case-insensitive lookup for Windows filenames.
pub fn read_descriptions(
    directory: &Path,
    include_legacy: bool,
) -> Result<BTreeMap<String, String>, String> {
    let mut entries = description_data(directory)?;
    if include_legacy {
        entries.extend(description_legacy(directory)?);
    }
    let mut known = HashSet::new();
    let mut result = BTreeMap::new();
    for (name, value) in entries {
        if known.insert(name.to_lowercase()) && !value.is_empty() {
            result.insert(name, value);
        }
    }
    Ok(result)
}
fn normalized_description(value: &str) -> Option<String> {
    if value.trim().is_empty() {
        None
    } else {
        Some(value.replace(['\r', '\n'], " "))
    }
}
// Description keys refer to existing names, not newly created DOS names.
// Preserve literal NTFS names while rejecting record/path separators.
fn validate_description_key(name: &str) -> Result<(), String> {
    if name.is_empty()
        || matches!(name, "." | "..")
        || name.encode_utf16().count() > 255
        || name.chars().any(|c| c < ' ' || "\\/:*?\"<>|=".contains(c))
    {
        return Err(format!("Invalid description name: {name}"));
    }
    Ok(())
}

/// Original FUN_0040edf8 saves a description by rewriting descript.dat from the pane's items ("%s=%s" for every item with text;
/// deleted when none). Fixed: entries of names not in the listing (hidden, filtered) were lost that way; only this name changes here.
pub fn set_description(
    directory: &Path,
    name: &str,
    value: &str,
    include_legacy: bool,
) -> Result<(), String> {
    validate_description_key(name)?;
    let _write = description_write_guard()?;
    let mut entries = description_data(directory)?;
    entries.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
    if let Some(value) = normalized_description(value) {
        entries.push((name.into(), value));
    } else if include_legacy
        && description_legacy(directory)?
            .iter()
            .any(|(n, v)| n.eq_ignore_ascii_case(name) && !v.is_empty())
    {
        entries.push((name.into(), String::new()));
    }
    write_descriptions(directory, &entries)
}
pub fn rename_descriptions(
    directory: &Path,
    renames: &[(String, String)],
    include_legacy: bool,
) -> Result<(), String> {
    let _write = description_write_guard()?;
    rename_descriptions_locked(directory, renames, include_legacy)
}

/// Caller must hold the shared description write guard for the entire
/// metadata transaction (including any file-rename rollback).
fn rename_descriptions_locked(
    directory: &Path,
    renames: &[(String, String)],
    include_legacy: bool,
) -> Result<(), String> {
    let map: HashMap<_, _> = renames
        .iter()
        .filter(|(old, new)| !is_description_file(old) && !is_description_file(new))
        .map(|(old, new)| (old.to_lowercase(), new))
        .collect();
    let mut entries = description_data(directory)?;
    let mut known: HashSet<_> = entries.iter().map(|(n, _)| n.to_lowercase()).collect();
    if include_legacy {
        for (name, value) in description_legacy(directory)? {
            if map.contains_key(&name.to_lowercase())
                && !value.is_empty()
                && known.insert(name.to_lowercase())
            {
                entries.push((name, value));
            }
        }
    }
    if !entries
        .iter()
        .any(|(n, _)| map.contains_key(&n.to_lowercase()))
    {
        return Ok(());
    }
    let targets: HashSet<_> = map.values().map(|s| s.to_lowercase()).collect();
    let mut written = HashSet::new();
    let mut output = Vec::new();
    for (name, value) in entries {
        if let Some(new) = map.get(&name.to_lowercase()) {
            if written.insert(new.to_lowercase()) {
                validate_description_key(new)?;
                output.push(((*new).clone(), value));
            }
        } else if !targets.contains(&name.to_lowercase()) {
            output.push((name, value));
        }
    }
    write_descriptions(directory, &output)
}
/// Original FUN_0040f020 (after a delete): drops the deleted names from that folder's descript.dat and saves it (attributes 0x20, then
/// 0x22) or deletes it when empty.
pub fn remove_descriptions(directory: &Path, names: &[String]) -> Result<(), String> {
    if names.is_empty() {
        return Ok(());
    }
    let _write = description_write_guard()?;
    let mut entries = description_data(directory)?;
    let count = entries.len();
    entries.retain(|(name, _)| !names.iter().any(|n| n.eq_ignore_ascii_case(name)));
    if entries.len() != count {
        write_descriptions(directory, &entries)?;
    }
    Ok(())
}
/// Deferred permanent-delete cleanup, with the same process-local write
/// guard as all other description writers. Only confirmed missing names
/// in the original directory may lose their comments. A recreated file,
/// replaced directory, reparse point or ambiguous I/O error is not proof
/// of deletion. Separate processes can still race the filesystem itself.
#[cfg(windows)]
pub(crate) fn remove_deleted_descriptions(
    directory: &Path,
    identity: (u32, u64, u64),
    names: &[String],
) -> Result<(), String> {
    remove_deleted_descriptions_impl(directory, Some(identity), names)
}
#[cfg(windows)]
pub(crate) fn remove_deleted_descriptions_immediate(
    directory: &Path,
    names: &[String],
) -> Result<(), String> {
    remove_deleted_descriptions_impl(directory, None, names)
}
#[cfg(windows)]
fn remove_deleted_descriptions_impl(
    directory: &Path,
    identity: Option<(u32, u64, u64)>,
    names: &[String],
) -> Result<(), String> {
    if names.is_empty() {
        return Ok(());
    }
    let _write = description_write_guard()?;
    let check_directory = || -> Result<(), String> {
        crate::fsops::ensure_plain_path(directory)?;
        if identity.is_some() && crate::native::folder_size_identity(directory) != identity {
            return Err(format!(
                "Description directory changed: {}",
                directory.display()
            ));
        }
        Ok(())
    };
    // A missing comment file needs no modification. In particular do not
    // report a failed deletion merely because a remote directory's
    // creation timestamp or file identity changed during the operation.
    // No metadata write is permitted until the identity check below.
    crate::fsops::ensure_plain_path(directory)?;
    let metadata_path = directory.join("descript.dat");
    match fs::symlink_metadata(&metadata_path) {
        Ok(m) if crate::fsops::is_reparse(&m) || !m.is_file() => {
            return Err(format!(
                "Description file is not an ordinary file: {}",
                metadata_path.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    }
    check_directory()?;
    let mut entries = description_data(directory)?;
    let present: HashSet<_> = entries
        .iter()
        .map(|(name, _)| name.to_ascii_lowercase())
        .collect();
    let mut missing = HashSet::with_capacity(names.len());
    for name in names {
        let key = name.to_ascii_lowercase();
        if !present.contains(&key) || missing.contains(&key) {
            continue;
        }
        // The queue contains only basename components, never arbitrary
        // paths. Keep case-insensitive DAT semantics from remove_descriptions.
        if Path::new(name).file_name().and_then(|n| n.to_str()) != Some(name.as_str()) {
            return Err("Invalid deleted description name".into());
        }
        let path = directory.join(name);
        let exact = crate::fsops::literal_io_path(&path).map_err(|e| e.to_string())?;
        match fs::symlink_metadata(&exact) {
            Ok(_) => {} // restored or recreated since the successful delete
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.insert(key);
            }
            Err(e) => return Err(format!("{}: {e}", directory.join(name).display())),
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let count = entries.len();
    entries.retain(|(name, _)| !missing.contains(&name.to_ascii_lowercase()));
    if entries.len() != count {
        check_directory()?;
        write_descriptions(directory, &entries)?;
    }
    Ok(())
}

pub fn clear_descriptions(directory: &Path) -> Result<(), String> {
    let _write = description_write_guard()?;
    remove_description_file(&directory.join("descript.dat"))
}

/// Metadata for one file operation that already committed. No files are copied by this helper.
#[derive(Clone, Debug)]
pub struct DescriptionTransfer {
    pub source_directory: PathBuf,
    pub source_name: String,
    pub destination_directory: PathBuf,
    pub destination_name: String,
    pub description: Option<String>,
    pub move_entry: bool,
}
/// Applies successful copy/move comment changes, grouping writes by directory; returns all metadata errors.
/// Original FUN_0040f2d4: looks each copied/moved name up in the source folder's descript.dat, adds or replaces it in the target's,
/// removes it from the source on a move, and saves each changed file as Unicode (deleted when empty), attributes 0x20 then 0x22.
pub fn apply_description_transfers(transfers: &[DescriptionTransfer]) -> Vec<String> {
    #[derive(Default)]
    struct Changes {
        directory: PathBuf,
        removed: HashSet<String>,
        updates: BTreeMap<String, (String, Option<String>)>,
    }
    let mut directories = BTreeMap::<String, Changes>::new();
    for transfer in transfers {
        if !is_description_file(&transfer.source_name) && transfer.move_entry {
            let changes = directories
                .entry(path_key(&transfer.source_directory))
                .or_insert_with(|| Changes {
                    directory: transfer.source_directory.clone(),
                    ..Default::default()
                });
            changes.removed.insert(transfer.source_name.to_lowercase());
        }
        if !is_description_file(&transfer.destination_name) {
            let changes = directories
                .entry(path_key(&transfer.destination_directory))
                .or_insert_with(|| Changes {
                    directory: transfer.destination_directory.clone(),
                    ..Default::default()
                });
            changes.updates.insert(
                transfer.destination_name.to_lowercase(),
                (
                    transfer.destination_name.clone(),
                    transfer
                        .description
                        .as_deref()
                        .and_then(normalized_description),
                ),
            );
        }
    }
    let mut errors = Vec::new();
    for changes in directories.into_values() {
        let result = (|| {
            let _write = description_write_guard()?;
            let entries = description_data(&changes.directory)?;
            let original = entries.len();
            let mut entries: Vec<_> = entries
                .into_iter()
                .filter(|(name, _)| {
                    !changes.removed.contains(&name.to_lowercase())
                        && !changes.updates.contains_key(&name.to_lowercase())
                })
                .collect();
            let mut changed = entries.len() != original;
            for (name, value) in changes.updates.into_values() {
                if let Some(value) = value {
                    validate_description_key(&name)?;
                    entries.push((name, value));
                    changed = true;
                }
            }
            if changed {
                write_descriptions(&changes.directory, &entries)?;
            }
            Ok::<_, String>(())
        })();
        if let Err(error) = result {
            errors.push(format!(
                "{}: {error}",
                changes.directory.join("descript.dat").display()
            ));
        }
    }
    errors
}
/// Imports comments for listed names into DAT while retaining unlisted metadata and legacy source bytes.
pub fn migrate_legacy_descriptions(
    directory: &Path,
    listed_names: &[String],
    include_legacy: bool,
) -> Result<(), String> {
    if !include_legacy {
        return Ok(());
    }
    let _write = description_write_guard()?;
    let mut entries = description_data(directory)?;
    let mut known: HashSet<_> = entries.iter().map(|(n, _)| n.to_lowercase()).collect();
    let mut legacy = BTreeMap::new();
    for (name, value) in description_legacy(directory)? {
        if !value.is_empty() {
            legacy.entry(name.to_lowercase()).or_insert(value);
        }
    }
    let mut changed = false;
    for name in listed_names {
        if known.contains(&name.to_lowercase()) {
            continue;
        }
        if let Some(value) = legacy.get(&name.to_lowercase()) {
            validate_description_key(name)?;
            entries.push((name.clone(), value.clone()));
            known.insert(name.to_lowercase());
            changed = true;
        }
    }
    if changed {
        write_descriptions(directory, &entries)?;
    }
    Ok(())
}
fn write_descriptions(directory: &Path, entries: &[(String, String)]) -> Result<(), String> {
    let exact = crate::fsops::literal_io_path(directory).map_err(|e| e.to_string())?;
    let directory = exact.as_ref();
    let path = directory.join("descript.dat");
    if entries.is_empty() {
        return remove_description_file(&path);
    }
    let mut text = String::new();
    for (name, value) in entries {
        text.push_str(name);
        text.push('=');
        text.push_str(value);
        text.push_str("\r\n");
    }
    let mut bytes = vec![255, 254];
    bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    write_description_bytes(&path, &bytes)
}
#[cfg(windows)]
fn description_attributes(path: &Path, attributes: u32) {
    use std::os::windows::ffi::OsStrExt;
    let path: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(path.as_ptr(), attributes);
    }
}
#[cfg(not(windows))]
fn description_attributes(_path: &Path, _attributes: u32) {}
fn write_description_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    description_attributes(path, 0x20);
    let result = crate::settings::atomic_write(path, bytes);
    description_attributes(path, 0x22);
    result
}
fn remove_description_file(path: &Path) -> Result<(), String> {
    description_attributes(path, 0x20);
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

const KEY_NAMES: &[&str] = &[
    "Escape",
    "F1",
    "F2",
    "F3",
    "F4",
    "F5",
    "F6",
    "F7",
    "F8",
    "F9",
    "F10",
    "F11",
    "F12",
    "Backspace",
    "Enter",
    "Insert",
    "Delete",
    "Home",
    "End",
    "PageUp",
    "PageDown",
    "Spacebar",
    "Left",
    "Right",
    "Up",
    "Down",
    "Num /",
    "Num *",
    "Num -",
    "Num +",
    "Num .",
    "Num 0",
    "Num 1",
    "Num 2",
    "Num 3",
    "Num 4",
    "Num 5",
    "Num 6",
    "Num 7",
    "Num 8",
    "Num 9",
];
const KEY_CODES: &[u16] = &[
    0x1b, 0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x7b, 0x08, 0x0d, 0x2d,
    0x2e, 0x24, 0x23, 0x21, 0x22, 0x20, 0x25, 0x27, 0x26, 0x28, 0x6f, 0x6a, 0x6d, 0x6b, 0x6e, 0x60,
    0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
];
const PUNCTUATION: &str = "`-=[]\\;',./";
const PUNCTUATION_CODES: &[u16] = &[
    0xc0, 0xbd, 0xbb, 0xdb, 0xdd, 0xdc, 0xba, 0xde, 0xbc, 0xbe, 0xbf,
];
const SHIFTED: &str = "~!@#$%^&*()_+{}|:\"<>?";
const SHIFTED_CODES: &[u16] = &[
    0xc0, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x30, 0xbd, 0xbb, 0xdb, 0xdd, 0xdc,
    0xba, 0xde, 0xbc, 0xbe, 0xbf,
];

/// Original Delphi TShortCut: low byte VK, 0x2000 Shift, 0x4000 Ctrl, 0x8000 Alt.
/// Original FUN_0047a158 (text → shortcut): splits at '+' (not the last character), Ctrl/Alt/Shift set the state, one character is looked up
/// in the shifted table (adds Shift), then the punctuation table, else CharUpperA; Bksp/Esc/Ins/Del become the full names before the
/// 0x29-entry key-name table. The reverse is FUN_0047a458.
pub fn text_to_shortcut(text: &str) -> u16 {
    let mut key = 0;
    let mut state = 0;
    let mut start = 0;
    let mut tokens = Vec::new();
    for (index, ch) in text.char_indices() {
        if ch == '+' && index + 1 != text.len() {
            tokens.push(&text[start..index]);
            start = index + 1;
        }
    }
    tokens.push(&text[start..]);
    for token in tokens {
        match token {
            "Ctrl" => {
                state |= 0x4000;
                continue;
            }
            "Alt" => {
                state |= 0x8000;
                continue;
            }
            "Shift" => {
                state |= 0x2000;
                continue;
            }
            _ => {}
        }
        if token.chars().count() == 1 {
            let ch = token.chars().next().unwrap();
            if let Some(index) = SHIFTED.chars().position(|c| c == ch) {
                state |= 0x2000;
                key = SHIFTED_CODES[index];
            } else if let Some(index) = PUNCTUATION.chars().position(|c| c == ch) {
                key = PUNCTUATION_CODES[index];
            } else {
                key = if ch.is_ascii() {
                    ch.to_ascii_uppercase() as u16
                } else {
                    0x100
                };
            }
        } else {
            let name = match token.to_ascii_lowercase().as_str() {
                "bksp" => "Backspace",
                "esc" => "Escape",
                "ins" => "Insert",
                "del" => "Delete",
                _ => token,
            };
            if let Some(index) = KEY_NAMES.iter().position(|n| n.eq_ignore_ascii_case(name)) {
                key = KEY_CODES[index];
            }
        }
    }
    if key > 255 { 0 } else { key | state }
}
/// Original FUN_0047a458 (shortcut → text): "Ctrl+", "Shift+", "Alt+" in that order, then the key name table, the punctuation table, or
/// the character itself for '0'..'Z'.
pub fn shortcut_to_text(shortcut: u16) -> String {
    let mut result = String::new();
    for (mask, text) in [(0x4000, "Ctrl+"), (0x2000, "Shift+"), (0x8000, "Alt+")] {
        if shortcut & mask != 0 {
            result.push_str(text);
        }
    }
    let key = shortcut & 255;
    if let Some(index) = KEY_CODES.iter().position(|&k| k == key) {
        result.push_str(KEY_NAMES[index]);
    } else if let Some(index) = PUNCTUATION_CODES.iter().position(|&k| k == key) {
        result.push(PUNCTUATION.as_bytes()[index] as char);
    } else if (0x30..=0x5a).contains(&key) {
        result.push(char::from_u32(key as u32).unwrap());
    }
    result
}
pub fn read_shortcut_file(path: &Path) -> Result<String, String> {
    Ok(fs::read(path)
        .map_err(|e| e.to_string())?
        .iter()
        .map(|b| (b & 127) as char)
        .collect())
}
fn shortcut_lines(text: &str) -> Vec<String> {
    let text = text.split('\0').next().unwrap_or("");
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<_> = text.split('\n').map(str::to_owned).collect();
    if text.ends_with('\n') || text.is_empty() {
        lines.pop();
    }
    lines
}
fn shortcut_name(line: &str) -> &str {
    line.split_once('=').map(|(n, _)| n).unwrap_or("")
}
fn shortcut_value(line: &str) -> &str {
    line.split_once('=').map(|(_, v)| v).unwrap_or("")
}

#[derive(Clone, Debug)]
pub struct ShortcutMap {
    pub lines: Vec<String>,
    pub menu_shortcuts: BTreeMap<String, u16>,
    menu_winners: BTreeMap<u16, &'static str>,
    internal_winners: BTreeMap<u16, &'static str>,
}
impl ShortcutMap {
    /// Set one command binding while preserving unrelated lines and duplicate internal bindings.
    pub fn set_binding(&mut self, command: &str, binding: &str) -> Result<(), String> {
        if command.is_empty()
            || command.contains(['=', '\r', '\n', '\0'])
            || binding.contains(['\r', '\n', '\0'])
        {
            return Err("Invalid shortcut entry".into());
        }
        if !MENU_SHORTCUTS
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(command))
            && !INTERNAL_COMMANDS
                .iter()
                .any(|name| name.eq_ignore_ascii_case(command))
        {
            return Err(format!("Unknown shortcut command: {command}"));
        }
        let replacement = format!("{command}={binding}");
        // The first line controls internal dispatch, the last line controls a menu component.
        let menu = MENU_SHORTCUTS
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(command));
        let index = if menu {
            self.lines
                .iter()
                .rposition(|line| shortcut_name(line).eq_ignore_ascii_case(command))
        } else {
            self.lines
                .iter()
                .position(|line| shortcut_name(line).eq_ignore_ascii_case(command))
        };
        if let Some(index) = index {
            self.lines[index] = replacement;
        } else {
            self.lines.push(replacement);
        }
        let text = self.to_text();
        *self = Self::parse(Some(&text));
        Ok(())
    }
    pub fn to_text(&self) -> String {
        format!(
            "NEXUSFILESHORTCUT1.0\r\n{}{}",
            self.lines.join("\r\n"),
            if self.lines.is_empty() { "" } else { "\r\n" }
        )
    }
    /// A header replaces defaults; a headerless file overrides each default name using its first occurrence.
    pub fn parse(text: Option<&str>) -> Self {
        let mut lines: Vec<_> = default_shortcut_bindings()
            .iter()
            .map(|&(action, chord)| {
                let text = shortcut_to_text(chord);
                // Keep the existing exported profile spelling for these menu actions.
                if matches!(action, "miShred" | "miFindNext" | "miEmptyRecycleBin") {
                    let key = text.strip_prefix("Ctrl+Shift+").unwrap_or(&text);
                    format!("{action}=Shift+Ctrl+{key}")
                } else {
                    format!("{action}={text}")
                }
            })
            .collect();
        let mut vault_explicit = false;
        if let Some(text) = text {
            let supplied = shortcut_lines(text);
            vault_explicit = supplied
                .iter()
                .any(|line| shortcut_name(line).eq_ignore_ascii_case("miNDRCreateVault"));
            if supplied
                .first()
                .is_some_and(|line| line == "NEXUSFILESHORTCUT1.0")
            {
                lines = supplied.into_iter().skip(1).collect();
            } else {
                for line in &mut lines {
                    if let Some(found) = supplied.iter().find(|entry| {
                        entry.contains('=')
                            && shortcut_name(entry).eq_ignore_ascii_case(shortcut_name(line))
                    }) {
                        *line = found.clone();
                    }
                }
                for entry in supplied {
                    let name = shortcut_name(&entry);
                    if MENU_SHORTCUTS
                        .iter()
                        .any(|(known, _)| known.eq_ignore_ascii_case(name))
                        && !lines
                            .iter()
                            .any(|line| shortcut_name(line).eq_ignore_ascii_case(name))
                    {
                        lines.push(entry);
                    }
                }
            }
        }
        // A complete imported legacy shortcut file can still mention
        // removed commands; discard them before editor/export/resolve.
        lines.retain(|line| {
            let name = shortcut_name(line);
            MENU_SHORTCUTS
                .iter()
                .any(|(known, _)| known.eq_ignore_ascii_case(name))
                || INTERNAL_COMMANDS
                    .iter()
                    .skip(1)
                    .any(|known| known.eq_ignore_ascii_case(name))
        });
        // Migrate older profiles without silently taking Ctrl+K from an
        // existing custom command. Explicit user removal is preserved.
        if !vault_explicit {
            let occupied = lines.iter().any(|line| {
                !shortcut_name(line).eq_ignore_ascii_case("miNDRCreateVault")
                    && text_to_shortcut(shortcut_value(line)) == 0x404b
            });
            let binding = if occupied { "" } else { "Ctrl+K" };
            let line = format!("miNDRCreateVault={binding}");
            if let Some(slot) = lines
                .iter_mut()
                .find(|line| shortcut_name(line).eq_ignore_ascii_case("miNDRCreateVault"))
            {
                *slot = line;
            } else {
                lines.push(line);
            }
        }
        let mut menu_shortcuts: BTreeMap<_, _> = MENU_SHORTCUTS
            .iter()
            .map(|(n, k)| ((*n).to_owned(), *k))
            .collect();
        for line in &lines {
            if let Some((_, code)) = menu_shortcuts
                .iter_mut()
                .find(|(n, _)| n.eq_ignore_ascii_case(shortcut_name(line)))
            {
                *code = text_to_shortcut(shortcut_value(line));
            }
        }
        // Resolve menu precedence once, not for every painted menu row or
        // keyboard event. Internal commands keep their legacy text matching.
        let mut menu_winners = BTreeMap::new();
        for &(name, _) in MENU_SHORTCUTS {
            if let Some(&code) = menu_shortcuts.get(name).filter(|code| **code != 0) {
                menu_winners.entry(code).or_insert(name);
            }
        }
        let mut internal_winners = BTreeMap::new();
        for line in &lines {
            let code = text_to_shortcut(shortcut_value(line));
            if code != 0
                && let Some(&name) = INTERNAL_COMMANDS
                    .iter()
                    .skip(1)
                    .find(|name| name.eq_ignore_ascii_case(shortcut_name(line)))
            {
                internal_winners.entry(code).or_insert(name);
            }
        }
        Self {
            lines,
            menu_shortcuts,
            menu_winners,
            internal_winners,
        }
    }
    /// Materialize the actual menu bindings, including those inherited
    /// by older complete profiles. The last duplicate menu binding wins;
    /// distinct internal bindings remain editable. Bound legacy checksum
    /// aliases are retained because they now open the combined dialog.
    pub fn parse_current(text: Option<&str>) -> Self {
        let map = Self::parse(text);
        let mut lines = Vec::with_capacity(map.lines.len() + MENU_SHORTCUTS.len());
        let mut present = std::collections::HashSet::new();
        let legacy_checksum = |name: &str| matches!(name, "miCRC" | "miMD5" | "miSHA1");
        for (index, line) in map.lines.iter().enumerate() {
            let name = shortcut_name(line);
            if let Some(&(name, _)) = MENU_SHORTCUTS
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
            {
                if map.lines[index + 1..]
                    .iter()
                    .any(|later| shortcut_name(later).eq_ignore_ascii_case(name))
                {
                    continue;
                }
                let code = map.menu_shortcuts[name];
                if legacy_checksum(name) && code == 0 {
                    continue;
                }
                present.insert(name);
                lines.push(format!("{name}={}", shortcut_to_text(code)));
            } else if let Some(&name) = INTERNAL_COMMANDS
                .iter()
                .skip(1)
                .find(|n| n.eq_ignore_ascii_case(name))
            {
                present.insert(name);
                lines.push(format!(
                    "{name}={}",
                    shortcut_to_text(text_to_shortcut(shortcut_value(line)))
                ));
            }
        }
        for &(name, _) in MENU_SHORTCUTS {
            if !legacy_checksum(name) && present.insert(name) {
                lines.push(format!(
                    "{name}={}",
                    shortcut_to_text(map.menu_shortcuts[name])
                ));
            }
        }
        for &(name, _) in default_shortcut_bindings() {
            if INTERNAL_COMMANDS.contains(&name) && present.insert(name) {
                lines.push(format!("{name}="));
            }
        }
        Self::parse(Some(&format!(
            "NEXUSFILESHORTCUT1.0\r\n{}\r\n",
            lines.join("\r\n")
        )))
    }

    /// Text of the binding that actually resolves to this menu action.
    /// Imported duplicate chords must not advertise a shadowed command.
    pub fn effective_menu_text(&self, name: &str) -> String {
        self.menu_shortcuts
            .get(name)
            .copied()
            .filter(|code| self.menu_winners.get(code).copied() == Some(name))
            .map(shortcut_to_text)
            .unwrap_or_default()
    }
    /// Returns an original miMenuName or internal command name. Menu order takes precedence.
    pub fn resolve(&self, shortcut: u16) -> Option<String> {
        if shortcut == 0 {
            return None;
        }
        if let Some(name) = self.menu_winners.get(&shortcut) {
            return Some((*name).into());
        }
        self.internal_winners
            .get(&shortcut)
            .map(|name| (*name).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn batch7561_vault_binding_migrates_without_stealing_custom_keys() {
        let mut map = ShortcutMap::parse(None);
        assert_eq!(map.effective_menu_text("miNDRCreateVault"), "Ctrl+K");
        assert_eq!(
            map.resolve(text_to_shortcut("Ctrl+K")).as_deref(),
            Some("miNDRCreateVault")
        );
        map.set_binding("miNDRCreateVault", "Ctrl+Shift+K").unwrap();
        assert_eq!(map.effective_menu_text("miNDRCreateVault"), "Ctrl+Shift+K");
        assert_ne!(
            map.resolve(text_to_shortcut("Ctrl+K")).as_deref(),
            Some("miNDRCreateVault")
        );
        let mut imported = ShortcutMap::parse(Some("NEXUSFILESHORTCUT1.0\r\nmiOpen=Ctrl+K\r\n"));
        assert_eq!(
            imported.resolve(text_to_shortcut("Ctrl+K")).as_deref(),
            Some("miOpen")
        );
        assert!(imported.effective_menu_text("miNDRCreateVault").is_empty());
        imported.set_binding("miNDRCreateVault", "Ctrl+K").unwrap();
        assert!(
            imported.effective_menu_text("miNDRCreateVault").is_empty(),
            "duplicate chord is shadowed"
        );
        imported.set_binding("miNDRCreateVault", "").unwrap();
        assert!(
            ShortcutMap::parse(Some(&imported.to_text()))
                .effective_menu_text("miNDRCreateVault")
                .is_empty()
        );
    }
    /// Writes the settings imported from the original default/nexusfile.ini to the NDR_DEFAULT_INI_DUMP file (for default comparisons; run by hand only).
    #[test]
    #[ignore]
    fn dump_original_default_ini() {
        let (Some(ini), Some(out)) = (
            std::env::var_os("NDR_DEFAULT_INI"),
            std::env::var_os("NDR_DEFAULT_INI_DUMP"),
        ) else {
            return;
        };
        let settings = import_ini(Path::new(&ini)).unwrap();
        fs::write(out, serde_json::to_string_pretty(&settings.values).unwrap()).unwrap();
    }
    fn sandbox(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("ndr-compat-{}-{label}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        root
    }
    #[test]
    fn macros_quote_unicode_and_respect_original_tokens() {
        let pane = MacroPane {
            path: PathBuf::from(r"C:\한 글"),
            focused: Some("문서.txt".into()),
            selected: vec!["a b.txt".into(), "문서.txt".into()],
            ..Default::default()
        };
        assert_eq!(
            expand_command(
                "!..! | $(path) | !: | !.! | !, | ,! | %TEMP%",
                &pane,
                &pane,
                &pane
            ),
            "\"C:\\한 글\\a b.txt\" \"C:\\한 글\\문서.txt\" | C:\\한 글\\ | C:\\ | 문서.txt | 문서 | txt | %TEMP%"
        );
    }
    #[test]
    fn batch1321_catalog_clones_share_storage_and_startup_labels_match_all_locales() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("Resources/Languages");
        for code in available_codes(&root) {
            let full = Language::load(&root, &code);
            let clone = full.clone();
            assert!(Arc::ptr_eq(&full.values, &clone.values));
            assert!(Arc::ptr_eq(&full.fallback, &clone.fallback));
            assert!(Arc::ptr_eq(&full.keys_by_text, &clone.keys_by_text));
            assert!(Arc::ptr_eq(&full.literal_pairs, &clone.literal_pairs));
            if full.code == "en" {
                assert!(Arc::ptr_eq(&full.values, &full.fallback));
            }
            let labels = Language::load_startup_labels(&root, &code);
            assert_eq!(full.code, labels.code);
            for key in ["NDR.UI_STARTUP_LOADING", "NDR.UI_STARTUP_FAILED"] {
                assert_eq!(
                    full.primary_raw(key),
                    labels.primary_raw(key),
                    "{code} {key}"
                );
                assert_eq!(full.raw(key), labels.raw(key), "{code} {key}");
            }
            assert!(labels.values.len() <= 2 && labels.fallback.len() <= 2);
        }
    }
    #[test]
    fn language_reads_original_korean_and_english_resources() {
        let directory = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/Resources/Languages"));
        assert_eq!(
            Language::load(directory, "en").text("RES.RENAME", "missing"),
            "Rename"
        );
        assert_ne!(
            Language::load(directory, "ko").text("RES.RENAME", "missing"),
            "missing"
        );
        assert_ne!(
            Language::load(directory, "en").text("Menu.miOpen", "missing"),
            "missing"
        );
    }
    #[test]
    fn missing_base_key_uses_korean_literal_before_english_catalog() {
        let root = sandbox("korean-missing-key");
        fs::write(root.join("ko.lang"), "[RES]\nRENAME=이름 바꾸기\n").unwrap();
        fs::write(
            root.join("en.lang"),
            "[NDR]\nSAMPLE=English fallback\n[RES]\nMISSING=English name\n",
        )
        .unwrap();
        let korean = Language::load(&root, "ko");
        assert_eq!(
            korean.localized("NDR.SAMPLE", "한국어 기본 문구", "English literal"),
            "한국어 기본 문구"
        );
        assert_eq!(
            korean.translate_pair("한국어 이름", "English name"),
            "한국어 이름"
        );
        assert_eq!(korean.text("NDR.SAMPLE", "Default"), "English fallback");
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn language_pair_translation_uses_cached_original_keys_and_custom_fallbacks() {
        let directory = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/Resources/Languages"));
        let english = Language::load(directory, "en");
        let korean = Language::load(directory, "ko");
        assert_eq!(
            english.translate_pair("이름 바꾸기", "Rename"),
            english.text("RES.RENAME", "missing")
        );
        assert_eq!(
            korean.translate_pair("이름 바꾸기", "Rename"),
            korean.text("RES.RENAME", "missing")
        );
        assert_eq!(
            korean.translate_pair("사용자 고유 문구", "Custom phrase 123456"),
            "사용자 고유 문구"
        );
        assert_eq!(
            english.translate_pair("사용자 고유 문구", "Custom phrase 123456"),
            "Custom phrase 123456"
        );
        let codes = available_codes(directory);
        assert!(codes.contains(&"ko".to_owned()));
        assert!(codes.contains(&"en".to_owned()));
        let root = sandbox("cached-lang");
        fs::write(root.join("en.lang"), "[RES]\nRENAME=Rename\n").unwrap();
        fs::write(root.join("ko.lang"), "[RES]\nRENAME=이름 바꾸기\n").unwrap();
        let cached = Language::load(&root, "ko");
        fs::remove_dir_all(root).unwrap();
        assert_eq!(
            cached.translate_pair("이름 바꾸기", "Rename"),
            "이름 바꾸기"
        );
    }
    #[test]
    fn legacy_archive_program_preferences_are_inert_but_text_apps_import() {
        let root = sandbox("retired-archive-programs");
        let file = root.join("nexusfile.ini");
        fs::write(&file,"[Operation]\nuseextarc=1\n[ExtProg]\nrarprog=untrusted-rar.exe\narjprog=untrusted-arj.exe\naceprog=untrusted-ace.exe\nalzprog=untrusted-alz.exe\ntextviewer=viewer.exe\ntexteditor=editor.exe\n").unwrap();
        let settings = import_ini(&file).unwrap();
        for key in [
            "UseExternalArchivePrograms",
            "ExternalPrograms",
            "ExternalArchiveArgumentTemplates",
            "ExternalArchiveExtractArgumentTemplates",
        ] {
            assert!(
                !settings.values.contains_key(key),
                "obsolete preference was imported: {key}"
            );
        }
        assert_eq!(settings.text("TextViewerPath", ""), "viewer.exe");
        assert_eq!(settings.text("TextEditorPath", ""), "editor.exe");
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn ini_maps_real_keys_and_preserves_unmapped_values() {
        let root = sandbox("ini");
        let file = root.join("nexusfile.ini");
        fs::write(&file, "[Window]\ndualview=0\nlastfocus=1\nskin=black\n[View1]\nlastpath1=C:\\한글\nshowhidden1=1\nsort1=3\n[Operation]\nuseion=0\n[Display]\nlistfont=\"Tahoma\",10,3\n[Tree]\ntreefont=Gulim,9\n[Future]\nunknown=keep\n").unwrap();
        let settings = import_ini(&file).unwrap();
        // Original "\"name\",size,style" (FUN_0044cd58 wsprintfW): style = TFontStyles byte. Size in points -> ListFontSize pixels (10 x 96 / 72 = 13).
        assert_eq!(
            (
                settings.text("ListFont", ""),
                settings.values["ListFontSize"].as_f64(),
                settings.values["ListFontStyle"].as_i64()
            ),
            ("Tahoma".to_owned(), Some(13.0), Some(3))
        );
        assert_eq!(
            settings.values["FolderTreeFontSize"].as_f64(),
            Some(9.0),
            "the folder tree size stays in points"
        );
        assert_eq!(
            (
                settings.text("FolderTreeFont", ""),
                settings.values["FolderTreeFontStyle"].as_i64()
            ),
            ("Gulim".to_owned(), Some(0))
        );
        assert!(!settings.flag("DualPaneMode", true));
        assert!(settings.flag("StartWithRightPaneActive", false));
        assert_eq!(settings.text("LeftPath", ""), "C:\\한글");
        assert_eq!(settings.text("LeftSortMode", ""), "Size");
        assert!(!settings.flag("UseDescriptionFile", true));
        assert_eq!(settings.values["LegacyIniValues"]["Future.unknown"], "keep");
        assert_eq!(settings.values["ThumbnailSize"].as_u64(), Some(120));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn ini_keeps_literal_windows_backslashes_and_imports_sidecars() {
        let root = sandbox("sidecars");
        let ini = root.join("nexusfile.ini");
        fs::write(&ini, "[View1]\nlastpath1=C:\\new\\next\n").unwrap();
        let unicode = |text: &str| {
            let mut bytes = vec![255, 254];
            bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
            bytes
        };
        fs::write(
            root.join("favorits.save"),
            unicode("NEXUSFILEFAV.VER2.1\r\n00한글\tC:\\new\\next\r\n"),
        )
        .unwrap();
        fs::write(
            root.join("tabs.save"),
            unicode(
                "NEXUSFILETABS.VER1\r\n[Tab0]\r\nOne\tC:\\new\\next\r\n[Tab1]\r\nTwo\tD:\\docs\r\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("history_cmd.save"),
            unicode(" cmd one \r\n한글 명령\r\n"),
        )
        .unwrap();
        fs::write(
            root.join("history_drive.save"),
            unicode("C=C:\\first\r\nc=C:\\later\r\n"),
        )
        .unwrap();
        fs::write(root.join("ftpsite.ini"),unicode("[테스트]\r\nhost=example.invalid\r\nhost=ignored\r\nport=22\r\nuser=test\r\npass=\r\nservertype=SFTP\r\npassive=0\r\n")).unwrap();
        let settings = import_ini(&ini).unwrap();
        assert_eq!(settings.text("LeftPath", ""), r"C:\new\next");
        assert_eq!(settings.strings("Favorites")[0], r"C:\new\next");
        assert_eq!(settings.strings("FavoriteNames")[0], "한글");
        assert_eq!(settings.strings("LeftTabs")[0], r"C:\new\next");
        assert_eq!(
            settings.strings("CommandHistory"),
            [" cmd one ", "한글 명령"]
        );
        assert_eq!(settings.values["LastFoldersByDrive"]["C"], r"C:\first");
        assert_eq!(settings.values["RemoteSites"][0]["Protocol"], "SFTP");
        assert_eq!(settings.values["RemoteSites"][0]["Host"], "example.invalid");
        assert_eq!(settings.values["RemoteSites"][0]["EncryptedPassword"], "");
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn rename_cycles_work_and_collisions_never_modify_sources() {
        let root = sandbox("rename");
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        fs::write(&a, b"AAA").unwrap();
        fs::write(&b, b"BBB").unwrap();
        assert!(apply_renames(std::slice::from_ref(&a), &["b.txt".into()]).is_err());
        assert_eq!(fs::read(&a).unwrap(), b"AAA");
        assert_eq!(fs::read(&b).unwrap(), b"BBB");
        assert!(apply_renames(std::slice::from_ref(&a), &["../outside".into()]).is_err());
        apply_renames(&[a.clone(), b.clone()], &["b.txt".into(), "a.txt".into()]).unwrap();
        assert_eq!(fs::read(a).unwrap(), b"BBB");
        assert_eq!(fs::read(b).unwrap(), b"AAA");
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn rename_partial_commit_rolls_back_cycles_and_descriptions() {
        let root = sandbox("rollback");
        let paths: Vec<_> = ["one", "two", "three"]
            .iter()
            .map(|n| root.join(n))
            .collect();
        for (index, path) in paths.iter().enumerate() {
            fs::write(path, [index as u8]).unwrap();
        }
        set_description(&root, "one", "first", true).unwrap();
        assert!(
            apply_renames_inner(
                &paths,
                &["two".into(), "three".into(), "one".into()],
                Some(2)
            )
            .is_err()
        );
        for (index, path) in paths.iter().enumerate() {
            assert_eq!(fs::read(path).unwrap(), [index as u8]);
        }
        assert_eq!(read_descriptions(&root, true).unwrap()["one"], "first");
        assert!(!fs::read_dir(&root).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".ndr-rename-")
        }));
        apply_renames(&paths, &["two".into(), "three".into(), "one".into()]).unwrap();
        assert_eq!(read_descriptions(&root, true).unwrap()["two"], "first");
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn language_decodes_cp949_and_resolves_root_alias() {
        let root = sandbox("cp949");
        let (bytes, _, errors) = encoding_rs::EUC_KR.encode("[RES]\r\nRENAME=이름 바꾸기(&R)\r\n");
        assert!(!errors);
        fs::write(root.join("ko.lang"), bytes.as_ref()).unwrap();
        assert_eq!(
            Language::load(&root, "ko").text("Root.RENAME", "missing"),
            "이름 바꾸기(R)"
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn description_encoding_and_legacy_mask_roundtrip() {
        let root = sandbox("description");
        fs::write(root.join("descript.ion"), "\"a b.txt\" legacy\n").unwrap();
        set_description(&root, "문서.txt", "한글\n설명", true).unwrap();
        let bytes = fs::read(root.join("descript.dat")).unwrap();
        assert!(bytes.starts_with(&[255, 254]));
        assert_eq!(
            read_descriptions(&root, true).unwrap()["문서.txt"],
            "한글 설명"
        );
        set_description(&root, "a b.txt", "", true).unwrap();
        assert!(
            !read_descriptions(&root, true)
                .unwrap()
                .contains_key("a b.txt")
        );
        fs::remove_dir_all(root).unwrap();
    }
    /// Original FUN_0040e86c: a quoted name or the text before the first space; tabs, lines without a space and an unclosed quote give
    /// no description. Fixed: the last character is not doubled and the text is trimmed.
    #[test]
    fn legacy_descriptions_follow_the_original_reader() {
        let root = sandbox("description-ion");
        fs::write(root.join("descript.ion"), "\"a b.txt\" quoted text\r\nplain.txt   spaced\r\ntab.txt\tignored\r\nlonely.txt\r\n\"open.txt rest\r\n\r\n").unwrap();
        let read = read_descriptions(&root, true).unwrap();
        assert_eq!(read.get("a b.txt").map(String::as_str), Some("quoted text"));
        assert_eq!(read.get("plain.txt").map(String::as_str), Some("spaced"));
        assert_eq!(read.len(), 2, "{read:?}");
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn shortcut_delphi_codes_and_header_rules() {
        assert_eq!(text_to_shortcut("Ctrl+Shift+Delete"), 0x602e);
        assert_eq!(text_to_shortcut("Ctrl+Num +"), 0x406b);
        assert_eq!(text_to_shortcut("Ctrl++"), 0x60bb);
        let map = ShortcutMap::parse(Some(
            "NEXUSFILESHORTCUT1.0\nDelete=Shift+Delete\nDelete=Shift+Alt+D\nmiOpen=F3\nmiOpen=F4\n",
        ));
        assert_eq!(map.menu_shortcuts["miOpen"], 0x73);
        assert_eq!(map.lines.len(), 5);
        assert_eq!(
            map.lines.last().map(String::as_str),
            Some("miNDRCreateVault=Ctrl+K")
        );
        assert_eq!(map.resolve(0x202e).as_deref(), Some("Delete"));
        assert_eq!(text_to_shortcut("Ctrl+PageUp"), 0x4021);
        assert_eq!(shortcut_to_text(0x4021), "Ctrl+PageUp");
    }
    /// Original rule appliers: the number width counts the sign (wsprintfW "%05d"), Last replace may overlap, and upperword starts a
    /// word after " ()[]_.".
    #[test]
    fn rename_rules_follow_the_original_appliers() {
        let rule = |action: &str| RenameRule {
            action: action.into(),
            ..Default::default()
        };
        let number = RenameRule {
            start: -3,
            digits: 5,
            position: "Suffix".into(),
            ..rule("Number")
        };
        assert_eq!(
            rename_with_rules("a.txt", &[number], 0, false).unwrap(),
            "a-0003.txt"
        );
        let last = RenameRule {
            find: "AA".into(),
            replace: "x".into(),
            position: "Last".into(),
            ..rule("Replace")
        };
        assert_eq!(
            rename_with_rules("aaa.txt", &[last], 0, false).unwrap(),
            "ax.txt"
        );
        let words = RenameRule {
            case_mode: "WordFirst".into(),
            ..rule("Case")
        };
        assert_eq!(
            rename_with_rules("my_file(two)[X].ab cd.TXT", &[words], 0, false).unwrap(),
            "My_File(Two)[X].Ab Cd.TXT"
        );
    }
    #[test]
    fn original_rename_pipeline_supports_target_order_and_delete_modes() {
        let rules = vec![
            RenameRule {
                action: "Replace".into(),
                find: "doc".into(),
                replace: "file".into(),
                ..Default::default()
            },
            RenameRule {
                action: "Insert".into(),
                text: "문서_".into(),
                position: "Prefix".into(),
                ..Default::default()
            },
            RenameRule {
                action: "Number".into(),
                start: 7,
                digits: 3,
                position: "Suffix".into(),
                ..Default::default()
            },
            RenameRule {
                action: "Case".into(),
                target: "Extension".into(),
                case_mode: "Lower".into(),
                ..Default::default()
            },
        ];
        assert_eq!(
            rename_with_rules("DOC.TXT", &rules, 1, false).unwrap(),
            "문서_file008.txt"
        );
        let delete = RenameRule {
            action: "Delete".into(),
            delete_from_mode: "FromEnd".into(),
            delete_direction: "RightToLeft".into(),
            count: 2,
            ..Default::default()
        };
        assert_eq!(
            rename_with_rules("한글문서.txt", &[delete], 0, false).unwrap(),
            "한글.txt"
        );
        let delete = RenameRule {
            action: "Delete".into(),
            delete_from_mode: "Delimiter".into(),
            find: "[".into(),
            delete_to_mode: "Delimiter".into(),
            delete_to_delimiter: "]".into(),
            ..Default::default()
        };
        assert_eq!(
            rename_with_rules("a[inside]z.ext", &[delete], 0, false).unwrap(),
            "a[]z.ext"
        );
    }
    #[test]
    fn description_failure_rolls_back_files_and_metadata() {
        let root = sandbox("metadata-rollback");
        let a = root.join("old");
        fs::write(&a, "data").unwrap();
        set_description(&root, "old", "comment", true).unwrap();
        let original = fs::read(root.join("descript.dat")).unwrap();
        assert!(apply_renames(std::slice::from_ref(&a), &["bad=name".into()]).is_err());
        assert_eq!(fs::read(&a).unwrap(), b"data");
        assert_eq!(fs::read(root.join("descript.dat")).unwrap(), original);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn shortcut_editor_preserves_duplicate_internal_bindings() {
        let mut map = ShortcutMap::parse(Some(
            "NEXUSFILESHORTCUT1.0\nDelete=Shift+Delete\nDelete=Shift+Alt+D\n",
        ));
        map.set_binding("miOpen", "Ctrl+Enter").unwrap();
        let reloaded = ShortcutMap::parse(Some(&map.to_text()));
        assert_eq!(reloaded.resolve(0x202e).as_deref(), Some("Delete"));
        assert_eq!(reloaded.menu_shortcuts["miOpen"], 0x400d);
        let mut repeated = ShortcutMap::parse(Some("NEXUSFILESHORTCUT1.0\nmiOpen=F3\nmiOpen=F4\n"));
        repeated.set_binding("miOpen", "F5").unwrap();
        assert_eq!(repeated.menu_shortcuts["miOpen"], 0x74);
    }
    #[test]
    fn destination_history_expires_old_dates_and_converts_current_local_time() {
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let entries = import_destination_history(&format!(
            "NEXUSFILEDEST.VER1\r\nC:\\old\t9\t2000-01-01 00:00:00\r\nC:\\new\t3\t{now}\r\n"
        ));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["Path"], r"C:\new");
        assert!(entries[0]["LastUsedUtc"].as_str().unwrap().ends_with('Z'));
        // Original FUN_0046ddf0 reads the date by position, so other locale separators work too.
        let recent = (chrono::Local::now() - chrono::Duration::days(1))
            .format("%Y/%m/%d %H.%M.%S")
            .to_string();
        let entries = import_destination_history(&format!(
            "NEXUSFILEDEST.VER1\r\nD:\\slash\t2\t{recent}\r\n"
        ));
        assert_eq!(
            entries
                .iter()
                .map(|e| e["Path"].as_str().unwrap_or(""))
                .collect::<Vec<_>>(),
            [r"D:\slash"]
        );
        assert!(
            positional_date_time("2026.10.31 22:05:09").is_some()
                && positional_date_time("2026-10-3").is_none()
        );
    }
    #[cfg(windows)]
    #[test]
    fn deferred_delete_preserves_recreated_names_and_refuses_replaced_directory() {
        let root = sandbox("description-deferred-identity");
        let dir = root.join("folder");
        fs::create_dir(&dir).unwrap();
        let identity = crate::native::folder_size_identity(&dir).unwrap();
        for name in ["gone.txt", "again.txt", "keep.txt"] {
            fs::write(dir.join(name), b"old").unwrap();
            set_description(&dir, name, "old note", false).unwrap();
        }
        fs::remove_file(dir.join("gone.txt")).unwrap();
        fs::remove_file(dir.join("again.txt")).unwrap();
        fs::write(dir.join("again.txt"), b"new file").unwrap();
        set_description(&dir, "again.txt", "new note", false).unwrap();
        remove_deleted_descriptions(&dir, identity, &["gone.txt".into(), "again.txt".into()])
            .unwrap();
        let actual = read_descriptions(&dir, false).unwrap();
        assert!(!actual.contains_key("gone.txt"));
        assert_eq!(
            actual.get("again.txt").map(String::as_str),
            Some("new note")
        );
        assert_eq!(actual.get("keep.txt").map(String::as_str), Some("old note"));
        assert_eq!(fs::read(dir.join("again.txt")).unwrap(), b"new file");
        // A directory with no comment file needs no metadata write, even
        // if the cached identity has become invalid on a remote provider.
        let no_comments = root.join("no-comments");
        fs::create_dir(&no_comments).unwrap();
        remove_deleted_descriptions(&no_comments, (0, 0, 0), &["gone.txt".into()]).unwrap();
        assert!(!no_comments.join("descript.dat").exists());
        let previous = root.join("previous");
        fs::rename(&dir, &previous).unwrap();
        fs::create_dir(&dir).unwrap();
        set_description(&dir, "gone.txt", "replacement note", false).unwrap();
        let old_bytes = fs::read(previous.join("descript.dat")).unwrap();
        let new_bytes = fs::read(dir.join("descript.dat")).unwrap();
        assert!(remove_deleted_descriptions(&dir, identity, &["gone.txt".into()]).is_err());
        assert_eq!(fs::read(dir.join("descript.dat")).unwrap(), new_bytes);
        assert_eq!(fs::read(previous.join("descript.dat")).unwrap(), old_bytes);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_description_writers_do_not_lose_unrelated_updates() {
        use std::sync::{Arc, Barrier};
        let root = sandbox("description-concurrent");
        set_description(&root, "keep.txt", "unrelated", false).unwrap();
        for i in 0..12 {
            set_description(&root, &format!("remove-{i}.txt"), "remove", false).unwrap();
        }
        let barrier = Arc::new(Barrier::new(6));
        std::thread::scope(|scope| {
            for worker in 0..6 {
                let barrier = barrier.clone();
                let root = &root;
                scope.spawn(move || {
                    barrier.wait();
                    for i in 0..4 {
                        let name = format!("worker-{worker}-{i}.txt");
                        set_description(root, &name, "new note", false).unwrap();
                        if worker < 3 {
                            remove_descriptions(root, &[format!("remove-{}.txt", worker * 4 + i)])
                                .unwrap();
                        }
                    }
                });
            }
        });
        let actual = read_descriptions(&root, false).unwrap();
        assert_eq!(actual.len(), 25);
        assert_eq!(
            actual.get("keep.txt").map(String::as_str),
            Some("unrelated")
        );
        for worker in 0..6 {
            for i in 0..4 {
                assert_eq!(
                    actual
                        .get(&format!("worker-{worker}-{i}.txt"))
                        .map(String::as_str),
                    Some("new note")
                );
            }
        }
        assert!(!actual.keys().any(|key| key.starts_with("remove-")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_rename_transfer_migration_and_set_preserve_all_notes() {
        use std::sync::{Arc, Barrier};
        let root = sandbox("description-concurrent-mixed");
        fs::write(root.join("rename.txt"), b"source").unwrap();
        fs::write(root.join("descript.ion"), b"legacy.txt old note\r\n").unwrap();
        set_description(&root, "rename.txt", "rename note", false).unwrap();
        set_description(&root, "copy.txt", "copy note", false).unwrap();
        let barrier = Arc::new(Barrier::new(4));
        std::thread::scope(|scope| {
            let b = barrier.clone();
            let r = &root;
            scope.spawn(move || {
                b.wait();
                apply_renames(&[r.join("rename.txt")], &["renamed.txt".into()]).unwrap();
            });
            let b = barrier.clone();
            let r = &root;
            scope.spawn(move || {
                b.wait();
                assert!(
                    apply_description_transfers(&[DescriptionTransfer {
                        source_directory: r.clone(),
                        source_name: "copy.txt".into(),
                        destination_directory: r.clone(),
                        destination_name: "copied.txt".into(),
                        description: Some("copy note".into()),
                        move_entry: false
                    }])
                    .is_empty()
                );
            });
            let b = barrier.clone();
            let r = &root;
            scope.spawn(move || {
                b.wait();
                migrate_legacy_descriptions(r, &["legacy.txt".into()], true).unwrap();
            });
            let b = barrier.clone();
            let r = &root;
            scope.spawn(move || {
                b.wait();
                set_description(r, "unrelated.txt", "keep", true).unwrap();
            });
        });
        let actual = read_descriptions(&root, false).unwrap();
        for (name, note) in [
            ("renamed.txt", "rename note"),
            ("copy.txt", "copy note"),
            ("copied.txt", "copy note"),
            ("legacy.txt", "old note"),
            ("unrelated.txt", "keep"),
        ] {
            assert_eq!(actual.get(name).map(String::as_str), Some(note), "{name}");
        }
        assert_eq!(actual.len(), 5);
        assert_eq!(fs::read(root.join("renamed.txt")).unwrap(), b"source");
        assert_eq!(
            fs::read(root.join("descript.ion")).unwrap(),
            b"legacy.txt old note\r\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn description_transfers_preserve_unrelated_entries_and_migrate_legacy() {
        let root = sandbox("transfers");
        let source = root.join("source");
        let destination = root.join("destination");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&destination).unwrap();
        fs::write(source.join("descript.ion"), "one.txt legacy comment\r\n").unwrap();
        migrate_legacy_descriptions(&source, &["one.txt".into()], true).unwrap();
        set_description(&source, "unrelated", "keep", true).unwrap();
        let errors = apply_description_transfers(&[DescriptionTransfer {
            source_directory: source.clone(),
            source_name: "one.txt".into(),
            destination_directory: destination.clone(),
            destination_name: "renamed.txt".into(),
            description: Some("legacy comment".into()),
            move_entry: true,
        }]);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(
            !read_descriptions(&source, false)
                .unwrap()
                .contains_key("one.txt")
        );
        assert_eq!(
            read_descriptions(&source, false).unwrap()["unrelated"],
            "keep"
        );
        assert_eq!(
            read_descriptions(&destination, false).unwrap()["renamed.txt"],
            "legacy comment"
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn imported_legacy_password_is_dpapi_protected_before_serialization() {
        assert_eq!(decode_legacy_password("AAA934535F95"), "secret");
        let site = import_remote_site(
            "[Owned Test]",
            &["host=example.invalid", "pass=AAA934535F95"],
        )
        .unwrap();
        let protected = site["EncryptedPassword"].as_str().unwrap();
        assert!(!protected.is_empty());
        assert_ne!(protected, "secret");
        assert_eq!(
            crate::native::unprotect_secret(protected).unwrap(),
            "secret"
        );
        assert!(!serde_json::to_string(&site).unwrap().contains("secret"));
    }
}

/// NDR-owned key chords mapped to action IDs. An action can appear more than
/// once; dispatch order is intentional. Legacy IDs are supported at the file boundary.
pub fn default_shortcut_bindings() -> &'static [(&'static str, u16)] {
    const SHIFT: u16 = 0x2000;
    const CTRL: u16 = 0x4000;
    const ALT: u16 = 0x8000;
    &[
        ("miOpen", 0x0d),
        ("miParameterOpen", CTRL | 0x0d),
        ("miOpenAllSelectedFiles", CTRL | ALT | 0x0d),
        ("miCopyTo", ALT | b'C' as u16),
        ("miMoveTo", ALT | b'M' as u16),
        ("miDelete", ALT | b'D' as u16),
        ("miShred", SHIFT | CTRL | b'D' as u16),
        ("miRename", ALT | b'R' as u16),
        ("miAdvRename", SHIFT | ALT | b'R' as u16),
        ("miChangeAttributes", CTRL | b'Z' as u16),
        ("miCalculateSelectedFolderSize", CTRL | SHIFT | b'R' as u16),
        ("miChecksum", 0),
        ("miProperties", 0x78),
        ("miDescription", ALT | 0x0d),
        ("miCreateEmptyFile", CTRL | b'N' as u16),
        ("miShortcutOnDesktop", CTRL | SHIFT | b'I' as u16),
        ("miExit", ALT | b'X' as u16),
        ("miFolderTree", 0x79),
        ("miFavorites", 0x7a),
        ("miNewFolder", ALT | b'K' as u16),
        ("miNDRCreateVault", CTRL | b'K' as u16),
        ("miHistoryBack", ALT | 0x25),
        ("miHistoryForward", ALT | 0x27),
        ("miToParent", 0x08),
        ("miToRoot", 0xdc),
        ("miToLastDest", CTRL | 0x08),
        ("miNetwork", SHIFT | 0xbf),
        ("miWorkFolder1", CTRL | b'1' as u16),
        ("miWorkFolder2", CTRL | b'2' as u16),
        ("miWorkFolder3", CTRL | b'3' as u16),
        ("miWorkFolder4", CTRL | b'4' as u16),
        ("miWorkFolder5", CTRL | b'5' as u16),
        ("miGoToWorkFolder1", ALT | b'1' as u16),
        ("miGoToWorkFolder2", ALT | b'2' as u16),
        ("miGoToWorkFolder3", ALT | b'3' as u16),
        ("miGoToWorkFolder4", ALT | b'4' as u16),
        ("miGoToWorkFolder5", ALT | b'5' as u16),
        ("miRefresh", CTRL | b'R' as u16),
        ("miEditCopy", CTRL | b'C' as u16),
        ("miEditCut", CTRL | b'X' as u16),
        ("miEditPaste", CTRL | b'V' as u16),
        ("miCopyFullPath", CTRL | ALT | b'F' as u16),
        ("miCopyFileName", CTRL | ALT | b'A' as u16),
        ("miCopyPath", CTRL | ALT | b'R' as u16),
        ("miSelect", 0x20),
        ("miSelectAll", ALT | b'U' as u16),
        ("miInvertSelection", 0x6a),
        ("miAdvSelect", 0x6b),
        ("miAdvDeselect", 0x6d),
        ("miRestoreLastSel", SHIFT | 0x08),
        ("miSelectSameExt", 0x6f),
        ("miSelectSameName", CTRL | 0x6f),
        ("miFind", CTRL | b'F' as u16),
        ("miFindNext", SHIFT | CTRL | b'F' as u16),
        ("miDualView", ALT | 0x71),
        ("miShowFolders", ALT | 0x72),
        ("miNewTab", CTRL | b'T' as u16),
        ("miListStyleAuto", 0),
        ("miListStyleNames", 0),
        ("miListStyleDetails", 0),
        ("miListStyleThumbs", 0),
        ("miColAuto", CTRL | ALT | b'0' as u16),
        ("miCol1", CTRL | ALT | b'1' as u16),
        ("miCol2", CTRL | ALT | b'2' as u16),
        ("miCol3", CTRL | ALT | b'3' as u16),
        ("miCol4", CTRL | ALT | b'4' as u16),
        ("miCol5", CTRL | ALT | b'5' as u16),
        ("miCol6", CTRL | ALT | b'6' as u16),
        ("miSortByNone", CTRL | ALT | b'O' as u16),
        ("miSortByName", CTRL | ALT | b'N' as u16),
        ("miSortByExt", CTRL | ALT | b'E' as u16),
        ("miSortBySize", CTRL | ALT | b'S' as u16),
        ("miSortByTime", CTRL | ALT | b'T' as u16),
        ("miSortByAttr", CTRL | ALT | b'B' as u16),
        ("miSortByColor", CTRL | ALT | b'C' as u16),
        ("miSortDescend", CTRL | ALT | 0x6d),
        ("miFilterCustom", CTRL | b'I' as u16),
        ("miShowHidden", ALT | b'Z' as u16),
        ("miToDesktop", CTRL | b'D' as u16),
        ("miToDocuments", CTRL | b'G' as u16),
        ("miToPictures", CTRL | b'Q' as u16),
        ("miToMusic", CTRL | b'S' as u16),
        ("miToVideos", CTRL | b'O' as u16),
        ("miToDownloads", 0),
        ("miControlPanel", ALT | 0x7b),
        ("miAddRemoveProg", ALT | 0x7a),
        ("miRecycleBin", CTRL | b'B' as u16),
        ("miEmptyRecycleBin", SHIFT | CTRL | b'B' as u16),
        ("miCommandLine", 0xbf),
        ("miArcAdd", CTRL | b'A' as u16),
        ("miArcMove", CTRL | SHIFT | b'A' as u16),
        ("miArcExtract", CTRL | b'E' as u16),
        ("miArcExtractToCurr", CTRL | SHIFT | b'E' as u16),
        ("miArcExtractToFolder", 0),
        ("miArcExtractAuto", ALT | b'Q' as u16),
        ("miFTPQuickConnect", 0),
        ("miFTPManageSites", 0),
        ("miFTPDisconnect", 0),
        ("miMapNetworkDrive", 0),
        ("miUnmapNetworkDrive", 0),
        ("miTextViewer", ALT | b'V' as u16),
        ("miTextEditor", ALT | b'B' as u16),
        ("miClearDescriptions", 0),
        ("miSaveList", 0),
        ("miSplitFile", CTRL | ALT | b'L' as u16),
        ("miJoinFile", CTRL | ALT | b'J' as u16),
        ("miDiskCopy", 0),
        ("miOptions", CTRL | 0x7b),
        ("CopyToLeft", CTRL | 0x25),
        ("CopyToRight", CTRL | 0x27),
        ("MoveToLeft", CTRL | ALT | 0x25),
        ("MoveToRight", CTRL | ALT | 0x27),
        ("CopyTo", 0x2d),
        ("MoveTo", SHIFT | 0x2d),
        ("SelectAllWithFolder", CTRL | 0x6a),
        ("FindNext", CTRL | b'L' as u16),
        ("ExchangePath", 0),
        ("ShowPathHistory", ALT | 0x28),
        ("RecycleBin", 0x2e),
        ("Delete", SHIFT | 0x2e),
        ("Delete", SHIFT | ALT | b'D' as u16),
        ("Shred", CTRL | SHIFT | 0x2e),
        ("FocusAddressBar", ALT | 0xc0),
        ("SelectSameName", SHIFT | 0xbc),
        ("SelectSameExt", SHIFT | 0xbe),
        ("CloseTab", CTRL | b'W' as u16),
        ("SelectCurrAndMove", 0x20),
    ]
}
const MENU_SHORTCUTS: &[(&str, u16)] = &[
    ("miOpen", 0x0000),
    ("miParameterOpen", 0x400d),
    ("miOpenAllSelectedFiles", 0x0000),
    ("miCopyTo", 0x8043),
    ("miMoveTo", 0x804d),
    ("miDelete", 0x8044),
    ("miShred", 0x6044),
    ("miRename", 0x8052),
    ("miAdvRename", 0xa052),
    ("miChangeAttributes", 0x405a),
    ("miCalculateSelectedFolderSize", 0x0000),
    ("miProperties", 0x0078),
    ("miDescription", 0x800d),
    ("miCreateEmptyFile", 0x404e),
    ("miShortcutOnDesktop", 0x6049),
    ("miChecksum", 0x0000),
    ("miCRC", 0x0000),
    ("miMD5", 0x0000),
    ("miSHA1", 0x0000),
    ("miExit", 0x8058),
    ("miFolderTree", 0x0079),
    ("miFavorites", 0x007a),
    ("miNewFolder", 0x804b),
    ("miHistoryBack", 0x8025),
    ("miHistoryForward", 0x8027),
    ("miToParent", 0x0000),
    ("miToRoot", 0x0000),
    ("miToLastDest", 0x4008),
    ("miNetwork", 0x0000),
    ("miWorkFolder1", 0x4031),
    ("miWorkFolder2", 0x4032),
    ("miWorkFolder3", 0x4033),
    ("miWorkFolder4", 0x4034),
    ("miWorkFolder5", 0x4035),
    ("miGoToWorkFolder1", 0x8031),
    ("miGoToWorkFolder2", 0x8032),
    ("miGoToWorkFolder3", 0x8033),
    ("miGoToWorkFolder4", 0x8034),
    ("miGoToWorkFolder5", 0x8035),
    ("miRefresh", 0x4052),
    ("miEditCopy", 0x4043),
    ("miEditCut", 0x4058),
    ("miEditPaste", 0x4056),
    ("miCopyFullPath", 0xc046),
    ("miCopyFileName", 0xc041),
    ("miCopyPath", 0xc052),
    ("miSelect", 0x0000),
    ("miSelectAll", 0x8055),
    ("miInvertSelection", 0x0000),
    ("miAdvSelect", 0x0000),
    ("miAdvDeselect", 0x0000),
    ("miRestoreLastSel", 0x2008),
    ("miSelectSameExt", 0x0000),
    ("miSelectSameName", 0x0000),
    ("miFind", 0x4046),
    ("miFindNext", 0x6046),
    ("miSearchFile", 0x4048),
    ("miDualView", 0x0000),
    ("miShowFolders", 0x0000),
    ("miViewToolbar", 0x0000),
    ("miViewFindResult", 0x0000),
    ("miViewVertBar", 0x0000),
    ("miViewButtonBar", 0x0000),
    ("miShowDriveButtons", 0x0000),
    ("miViewFolderInfoBar", 0x0000),
    ("miViewFileInfoBar", 0x0000),
    ("miNewTab", 0x4054),
    ("miListStyleAuto", 0x0000),
    ("miListStyleNames", 0x0000),
    ("miListStyleDetails", 0x0000),
    ("miListStyleThumbs", 0x0000),
    ("miColAuto", 0xc030),
    ("miCol1", 0xc031),
    ("miCol2", 0xc032),
    ("miCol3", 0xc033),
    ("miCol4", 0xc034),
    ("miCol5", 0xc035),
    ("miCol6", 0xc036),
    ("miSortByNone", 0xc04f),
    ("miSortByName", 0xc04e),
    ("miSortByExt", 0xc045),
    ("miSortBySize", 0xc053),
    ("miSortByTime", 0xc054),
    ("miSortByAttr", 0xc042),
    ("miSortByColor", 0xc043),
    ("miSortDescend", 0xc0bd),
    ("miFilterCustom", 0x4049),
    ("miShowHidden", 0x805a),
    ("miToDesktop", 0x4044),
    ("miToDocuments", 0x4057),
    ("miToPictures", 0x4051),
    ("miToMusic", 0x4053),
    ("miToVideos", 0x404f),
    ("miToDownloads", 0x0000),
    ("miControlPanel", 0x807b),
    ("miAddRemoveProg", 0x807a),
    ("miRecycleBin", 0x4042),
    ("miEmptyRecycleBin", 0x6042),
    ("miCommandLine", 0x0000),
    ("miArcAdd", 0x4041),
    ("miArcMove", 0x6041),
    ("miArcExtract", 0x4045),
    ("miArcExtractToCurr", 0x6045),
    ("miArcExtractToFolder", 0x0000),
    ("miArcExtractAuto", 0x8051),
    ("miArcInstall", 0x4049),
    ("miArcProperties", 0x0000),
    ("miFTPQuickConnect", 0x0000),
    ("miFTPManageSites", 0x0000),
    ("miFTPDisconnect", 0x0000),
    ("miFTPGet", 0x0000),
    ("miFTPPut", 0x0000),
    ("miMapNetworkDrive", 0x0000),
    ("miUnmapNetworkDrive", 0x0000),
    ("miTextViewer", 0x8056),
    ("miTextEditor", 0x8042),
    ("miClearDescriptions", 0x0000),
    ("miSaveList", 0x0000),
    ("miSplitFile", 0xc04c),
    ("miJoinFile", 0xc04a),
    ("miDiskCopy", 0x0000),
    ("miSynchronizeFolder", 0x0000),
    ("miOptions", 0x407b),
    ("miHelp", 0x0070),
    ("miShortcut", 0x007b),
    ("miHomepage", 0x0000),
    ("miCheckUpdate", 0x0000),
    ("miAbout", 0x0000),
    ("miNDRCreateVault", 0x0000),
    ("miNDRVaultCompact", 0x0000),
    ("mipCompressEach", 0x0000),
    ("mipExtractEach", 0x0000),
    ("mipOpenInNewTab", 0x0000),
    ("mipOpenWith", 0x0000),
    ("miAddToFavorites", 0x0000),
    ("miOrgFavorites", 0x0000),
];
const INTERNAL_COMMANDS: &[&str] = &[
    "None",
    "Open",
    "OpenWithParam",
    "CopyTo",
    "MoveTo",
    "CopyToLeft",
    "CopyToRight",
    "MoveToLeft",
    "MoveToRight",
    "Delete",
    "RecycleBin",
    "Shred",
    "Rename",
    "AdvRename",
    "ChangeAttr",
    "Properties",
    "EditDescription",
    "Favorites",
    "NewFolder",
    "Refresh",
    "GoToDesktop",
    "GoToDocuments",
    "GoToMusic",
    "GoToPictures",
    "GoToVideos",
    "GoToDownloads",
    "View",
    "Edit",
    "SelectAll",
    "AddToArchive",
    "Extract",
    "AutoExtract",
    "CloseTab",
    "SelectAllWithFolder",
    "FindNext",
    "ExchangePath",
    "ShowPathHistory",
    "FocusAddressBar",
    "NetworkDialog",
    "SelectSameName",
    "SelectSameExt",
    "SelectCurrAndMove",
    "Select",
    "DeselectAll",
    "FTPSiteManager",
    "Back",
    "Forward",
    "OpenAllSelected",
    "FolderTree",
    "GoToRoot",
    "GoToParent",
    "GoToLastDest",
    "EditCopy",
    "EditCut",
    "EditPaste",
    "InvertSelection",
    "NewTab",
    "CommandLine",
    "SplitFile",
    "JoinFiles",
];
