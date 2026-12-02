//! NDR skin and color-map resources, with compatibility for existing imported color maps.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
pub type Rgba = [u8; 4];

pub const DEFAULT_THEME: &str = "GitHub";
pub const THEMES: [&str; 3] = ["GitHub", "Nexus", "Classic"];

/// Black is the prior name of Nexus and still uses its existing resource path.
pub fn canonical_theme_name(value: &str) -> &'static str {
    let value = value.trim();
    if value.eq_ignore_ascii_case("classic") {
        "Classic"
    } else if ["black", "nexus", "dark", "gray", "grey"]
        .iter()
        .any(|name| value.eq_ignore_ascii_case(name))
    {
        "Nexus"
    } else {
        DEFAULT_THEME
    }
}

pub fn theme_skin_directory(theme: &str) -> Option<&'static str> {
    match theme.trim().to_ascii_lowercase().as_str() {
        "github" => Some("github"),
        "black" | "nexus" => Some("black"),
        "classic" => Some("classic"),
        _ => None,
    }
}

/// Six-digit RGB or WPF-compatible eight-digit ARGB, returned as RGBA.
/// Original RGBStrToColor (0x7d1fa8): only a 6-character value is read, each pair through StrToIntExW hex (FUN_007d21b4); anything else keeps
/// the default. ColorToRGBStr (0x7d2100) writes "%02X%02X%02X" (`rgb_hex`).
pub fn parse_color(text: &str) -> Option<Rgba> {
    let text = text.trim().trim_start_matches('#');
    if !matches!(text.len(), 6 | 8) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let number = u32::from_str_radix(text, 16).ok()?;
    Some([
        (number >> 16) as u8,
        (number >> 8) as u8,
        number as u8,
        if text.len() == 8 {
            (number >> 24) as u8
        } else {
            255
        },
    ])
}
/// NDR palette defaults (14 file-list roles, then six folder-tree roles).
pub const DEFAULT_ELEMENTS: &[(&str, &str)] = &[
    ("NXBACK", "08090A"),
    ("NXFORE", "C6C7C9"),
    ("NXFOLDER", "EF4242"),
    ("NXDRIVE", "898DF1"),
    ("NXREADONLY", "F1E663"),
    ("NXHIDDEN", "EE5558"),
    ("NXDESC", "579AC4"),
    ("NXMB", "F35C57"),
    ("NXGB", "F35C57"),
    ("NXSIZE", "87888B"),
    ("NXTIME", "98999C"),
    ("NXATTR", "87888B"),
    ("NXSELECT", "F1F2F4"),
    ("NXLINE", "2D2E31"),
    ("NXTBACK", "F8F8FA"),
    ("NXTFORE", "202124"),
    ("NXTOPENED", "D54141"),
    ("NXTFOCUSED", "315BC0"),
    ("NXTLINE", "BEC0C5"),
    ("NXTHINT", "737780"),
];

pub fn default_element_color(key: &str) -> Option<&'static str> {
    DEFAULT_ELEMENTS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| *value)
}

// Each skin has a complete role palette. The historical default table above
// also remains the key ordering and fallback for legacy imported .col files.
const GITHUB_ELEMENTS: &[(&str, &str)] = &[
    // GitHub has its own surfaces and selection, but shares Nexus ink.
    ("NXBACK", "0D1117"),
    ("NXSELECT", "58A6FF"),
    ("NXLINE", "30363D"),
    ("NXTBACK", "0D1117"),
    ("NXTLINE", "46515E"),
];

// Preserve the Nexus file classification palette; its tree is dark too.
const NEXUS_TREE_ELEMENTS: &[(&str, &str)] = &[
    ("NXTBACK", "101112"),
    ("NXTFORE", "C6C7C9"),
    ("NXTOPENED", "EF7070"),
    ("NXTFOCUSED", "80A6ED"),
    ("NXTLINE", "494A4D"),
    ("NXTHINT", "A1A2A5"),
];

// Classic uses its own light file and tree palette.
const CLASSIC_ELEMENTS: &[(&str, &str)] = &[
    ("NXBACK", "FAFAFB"),
    ("NXFORE", "202020"),
    ("NXFOLDER", "202020"),
    ("NXDRIVE", "202020"),
    ("NXREADONLY", "404040"),
    ("NXHIDDEN", "606060"),
    ("NXDESC", "505050"),
    ("NXMB", "505050"),
    ("NXGB", "505050"),
    ("NXSIZE", "505050"),
    ("NXTIME", "505050"),
    ("NXATTR", "505050"),
    ("NXSELECT", "245FAD"),
    ("NXLINE", "BDC1C7"),
    ("NXTBACK", "FAFAFB"),
    ("NXTFORE", "202020"),
    ("NXTOPENED", "202020"),
    ("NXTFOCUSED", "202020"),
    ("NXTLINE", "9A9FA7"),
    ("NXTHINT", "505050"),
];

/// WCAG relative luminance, using the stored sRGB colors (opaque surfaces).
pub fn luminance(c: Rgba) -> f64 {
    // An eight-bit input has only 256 possible sRGB transfer values.
    // Exact same formula, computed once rather than per cell/role.
    static LINEAR: std::sync::OnceLock<[f64; 256]> = std::sync::OnceLock::new();
    let linear = LINEAR.get_or_init(|| {
        std::array::from_fn(|i| {
            let v = i as f64 / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        })
    });
    0.2126 * linear[c[0] as usize] + 0.7152 * linear[c[1] as usize] + 0.0722 * linear[c[2] as usize]
}

pub fn contrast_ratio(a: Rgba, b: Rgba) -> f64 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Readable display color without changing a saved palette or losing the
/// original hue unnecessarily. Already readable colors are bit-identical.
pub fn readable_on(fore: Rgba, back: Rgba, minimum: f64) -> Rgba {
    if contrast_ratio(fore, back) >= minimum {
        return fore;
    }
    let black = [0, 0, 0, 255];
    let white = [255, 255, 255, 255];
    let ink = if contrast_ratio(black, back) >= contrast_ratio(white, back) {
        black
    } else {
        white
    };
    let target = minimum.min(contrast_ratio(ink, back));
    let mix = |n: u16| {
        let mut c = fore;
        for i in 0..3 {
            c[i] = ((u16::from(fore[i]) * (255 - n) + u16::from(ink[i]) * n + 127) / 255) as u8;
        }
        c
    };
    let (mut lo, mut hi) = (0u16, 255u16);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if contrast_ratio(mix(mid), back) >= target {
            hi = mid
        } else {
            lo = mid + 1
        }
    }
    mix(hi)
}

/// Classic keeps authored/imported colors intact, but displays neutral ink.
/// For a user-supplied dark background, choose sufficiently light gray
/// rather than making the text unreadable just to preserve a dark shade.
pub fn classic_text_on(fore: Rgba, back: Rgba, minimum: f64) -> Rgba {
    let gray =
        ((299 * u32::from(fore[0]) + 587 * u32::from(fore[1]) + 114 * u32::from(fore[2]) + 500)
            / 1000) as u8;
    readable_on([gray, gray, gray, 255], back, minimum)
}

#[test]
fn batch1411_classic_ink_is_neutral_and_contrasting() {
    let bg = parse_color(theme_element_color("Classic", "NXBACK").unwrap()).unwrap();
    for key in [
        "NXFORE",
        "NXFOLDER",
        "NXDRIVE",
        "NXREADONLY",
        "NXHIDDEN",
        "NXDESC",
        "NXMB",
        "NXGB",
        "NXSIZE",
        "NXTIME",
        "NXATTR",
        "NXTFORE",
        "NXTOPENED",
        "NXTFOCUSED",
        "NXTHINT",
    ] {
        let c = parse_color(theme_element_color("Classic", key).unwrap()).unwrap();
        assert_eq!([c[0], c[0], c[0]], c[..3], "{key}");
        assert!(contrast_ratio(c, bg) >= 5.5, "{key}");
    }
    for back in [[250, 250, 251, 255], [16, 16, 16, 255]] {
        for c in [
            [255, 255, 0, 255],
            [255, 0, 0, 255],
            [0, 0, 255, 255],
            [25, 25, 25, 255],
        ] {
            let adjusted = classic_text_on(c, back, 5.5);
            assert_eq!([adjusted[0]; 3], adjusted[..3]);
            assert!(contrast_ratio(adjusted, back) >= 5.5);
            assert_eq!(classic_text_on(adjusted, back, 5.5), adjusted);
        }
    }
    for v in 0..=255u8 {
        let f = f64::from(v) / 255.;
        let linear = if f <= 0.04045 {
            f / 12.92
        } else {
            ((f + 0.055) / 1.055).powf(2.4)
        };
        assert!((luminance([v, v, v, 255]) - linear).abs() < 1e-15);
    }
}

/// Theme defaults are only used when a user override does not supply the role.
pub fn theme_element_color(theme: &str, key: &str) -> Option<&'static str> {
    let elements = match canonical_theme_name(theme) {
        "GitHub" => GITHUB_ELEMENTS,
        "Classic" => CLASSIC_ELEMENTS,
        _ => NEXUS_TREE_ELEMENTS,
    };
    if let Some((_, color)) = elements
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
    {
        return Some(*color);
    }
    if canonical_theme_name(theme) == "GitHub"
        && let Some((_, color)) = NEXUS_TREE_ELEMENTS
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
    {
        return Some(*color);
    }
    default_element_color(key)
}

#[test]
fn batch1291_classic_defaults_and_display_contrast() {
    let back = parse_color(theme_element_color("Classic", "NXBACK").unwrap()).unwrap();
    assert!(luminance(back) > 0.9);
    for key in [
        "NXFORE",
        "NXFOLDER",
        "NXDRIVE",
        "NXREADONLY",
        "NXHIDDEN",
        "NXDESC",
        "NXMB",
        "NXGB",
        "NXSIZE",
        "NXTIME",
        "NXATTR",
        "NXSELECT",
    ] {
        let c = parse_color(theme_element_color("Classic", key).unwrap()).unwrap();
        assert!(contrast_ratio(c, back) >= 4.5, "{key} {:?}", c);
    }
    let tree = parse_color(theme_element_color("Classic", "NXTBACK").unwrap()).unwrap();
    for key in ["NXTFORE", "NXTOPENED", "NXTFOCUSED", "NXTHINT"] {
        let c = parse_color(theme_element_color("Classic", key).unwrap()).unwrap();
        assert!(contrast_ratio(c, tree) >= 4.5, "{key}");
    }
    for (color, _) in crate::listing::DEFAULT_EXTENSION_COLORS {
        let color = parse_color(color).unwrap();
        let adjusted = readable_on(color, back, 5.5);
        assert!(contrast_ratio(adjusted, back) >= 5.5);
        if contrast_ratio(color, back) >= 5.5 {
            assert_eq!(color, adjusted);
        }
    }
    for value in 0..=255u8 {
        let bg = [value, value, value, 255];
        let adjusted = readable_on([value, value, value, 255], bg, 4.5);
        assert!(contrast_ratio(adjusted, bg) >= 4.5);
    }
    assert_eq!(theme_element_color("Nexus", "NXFORE"), Some("C6C7C9"));
    assert_eq!(theme_element_color("GitHub", "NXFOLDER"), Some("EF4242"));
}

#[test]
fn dark_skin_ink_is_shared_classic_is_independent_and_cyan_migrates() {
    for (key, _) in DEFAULT_ELEMENTS {
        for theme in THEMES {
            assert!(
                theme_element_color(theme, key)
                    .and_then(parse_color)
                    .is_some(),
                "{theme} {key}"
            );
        }
    }
    for key in [
        "NXFORE",
        "NXFOLDER",
        "NXDRIVE",
        "NXREADONLY",
        "NXHIDDEN",
        "NXDESC",
        "NXMB",
        "NXGB",
        "NXSIZE",
        "NXTIME",
        "NXATTR",
        "NXTFORE",
        "NXTOPENED",
        "NXTFOCUSED",
        "NXTHINT",
    ] {
        let colors = THEMES.map(|theme| theme_element_color(theme, key));
        assert_eq!(colors[0], colors[1], "{key}");
        assert_ne!(colors[0], colors[2], "{key}");
    }
    for key in ["NXBACK", "NXSELECT", "NXLINE", "NXTBACK", "NXTLINE"] {
        let colors = THEMES.map(|theme| theme_element_color(theme, key));
        assert_ne!(colors[0], colors[1], "{key}");
        assert_ne!(colors[0], colors[2], "{key}");
    }
    for theme in THEMES {
        let bg = parse_color(theme_element_color(theme, "NXTBACK").unwrap()).unwrap();
        for key in ["NXTFORE", "NXTOPENED", "NXTFOCUSED", "NXTHINT"] {
            assert!(
                contrast_ratio(
                    parse_color(theme_element_color(theme, key).unwrap()).unwrap(),
                    bg
                ) >= 4.5,
                "{theme} {key}"
            );
        }
    }
    assert_eq!(theme_element_color(DEFAULT_THEME, "NXBACK"), Some("0D1117"));
    assert_eq!(canonical_theme_name(" Cyan "), DEFAULT_THEME);
    assert_eq!(THEMES, ["GitHub", "Nexus", "Classic"]);
    assert_eq!(theme_skin_directory("cyan"), None);
    assert!(theme_element_color(DEFAULT_THEME, "unknown").is_none());
}

fn rgb_color_section(section: &str) -> bool {
    section.eq_ignore_ascii_case("NDRCOLOR1") || section.eq_ignore_ascii_case("NEXUSFILECOLOR5")
}

fn has_rgb_color_section(text: &str) -> bool {
    text.lines().any(|line| {
        line.trim()
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .is_some_and(rgb_color_section)
    })
}

fn rgb_hex(color: Rgba) -> String {
    format!("{:02X}{:02X}{:02X}", color[0], color[1], color[2])
}
fn extension_key(extension: &str) -> Option<String> {
    let extension = extension.trim().trim_start_matches('*');
    let extension = if extension.starts_with('.') {
        extension.to_lowercase()
    } else {
        format!(".{}", extension.to_lowercase())
    };
    if extension.encode_utf16().count() <= 1
        || extension.encode_utf16().count() > 32
        || extension
            .chars()
            .any(|c| c < ' ' || "\\/:*?\"<>|".contains(c))
    {
        return None;
    }
    Some(extension)
}
#[derive(Clone, Debug, Default)]
pub struct ColorMap {
    pub elements: BTreeMap<String, Rgba>,
    pub extensions: BTreeMap<String, Rgba>,
}
impl ColorMap {
    /// "[NDRCOLOR1]" and the compatible legacy "[NEXUSFILECOLOR5]" format hold 20 base colors as NX* = RRGGBB
    /// (RGBStrToColor) and, after "[Ext]", extension = RRGGBB lines. A file without that line is the older format: the basic colors are
    /// decimal TColor values under the old names of table 0x92d358 (GB shares MB, and size, time, attributes and selection share NORMAL),
    /// and the "[Ext]" lines are decimal too (converted with ColorToRGBStr). The original then saved the file in the new format; here it is
    /// only read. GetExtension 0x7d3894: Values[ext], else the normal text color.
    pub fn parse(text: &str) -> Result<Self, String> {
        if !has_rgb_color_section(text) {
            return Self::parse_legacy(text);
        }
        let mut map = Self::default();
        let mut section = "";
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim();
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim().trim_start_matches('#');
            if value.len() != 6 {
                continue;
            }
            let Some(color) = parse_color(value) else {
                continue;
            };
            if section.eq_ignore_ascii_case("Ext") {
                if let Some(key) = extension_key(key) {
                    map.extensions.insert(key, color);
                }
            } else if rgb_color_section(section)
                && key.trim().to_ascii_uppercase().starts_with("NX")
            {
                map.elements.insert(key.trim().to_ascii_uppercase(), color);
            }
        }
        if map.elements.is_empty() && map.extensions.is_empty() {
            return Err("The color map contains no usable colors".into());
        }
        Ok(map)
    }
    /// Older color files (see `parse`): `OLD = decimal TColor` lines, then "[Ext]" with `ext = decimal TColor`.
    fn parse_legacy(text: &str) -> Result<Self, String> {
        const OLD_NAMES: [&str; 20] = [
            "BACK", "NORMAL", "FOLDER", "DRIVE", "READONLY", "HIDDEN", "DESCRIPT", "MB", "MB",
            "NORMAL", "NORMAL", "NORMAL", "NORMAL", "LINE", "TBACK", "TNORMAL", "TOPEN", "TFOCUS",
            "TLINE", "THINT",
        ];
        // TColor 0x00BBGGRR; system colors (negative) and other values keep the default.
        let tcolor = |value: &str| -> Option<Rgba> {
            let number = value
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|n| (0..=0xFF_FFFF).contains(n))? as u32;
            Some([number as u8, (number >> 8) as u8, (number >> 16) as u8, 255])
        };
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        let ext_at = lines
            .iter()
            .position(|line| line.eq_ignore_ascii_case("[Ext]"));
        let value_of = |name: &str| {
            lines[..ext_at.unwrap_or(lines.len())]
                .iter()
                .filter_map(|line| line.split_once('='))
                .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
                .map(|(_, value)| value)
        };
        let mut map = Self::default();
        for ((element, _), old) in DEFAULT_ELEMENTS.iter().zip(OLD_NAMES) {
            if let Some(color) = value_of(old).and_then(tcolor) {
                map.elements.insert((*element).to_owned(), color);
            }
        }
        if let Some(at) = ext_at {
            for (key, value) in lines[at + 1..]
                .iter()
                .filter_map(|line| line.split_once('='))
            {
                if let (Some(key), Some(color)) = (extension_key(key), tcolor(value)) {
                    map.extensions.insert(key, color);
                }
            }
        }
        if map.elements.is_empty() && map.extensions.is_empty() {
            return Err("The color map contains no usable colors".into());
        }
        Ok(map)
    }
    /// Accept UTF-8 and UTF-16 with BOM; recognize older BOM-less UTF-16 maps and preserve the ANSI legacy fallback.
    pub fn load(path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let unicode = crate::compat::decode(&bytes, true);
        if has_rgb_color_section(&unicode) {
            return Self::parse(&unicode);
        }
        Self::parse(&crate::compat::decode(&bytes, false))
    }
    /// Original SaveToFile 0x7d4194: "[NEXUSFILECOLOR5]", the 20 basic colors "%s=%s" in table order (0x92d2c0), "[Ext]", then the
    /// extension lines; written as Unicode. Previously the basic colors were sorted by name.
    pub fn serialize(&self) -> String {
        let mut text = "[NEXUSFILECOLOR5]\r\n".to_owned();
        for (key, _) in DEFAULT_ELEMENTS {
            if let Some(color) = self.element(key) {
                text.push_str(&format!("{key}={}\r\n", rgb_hex(color)));
            }
        }
        text.push_str("[Ext]\r\n");
        for (extension, color) in &self.extensions {
            text.push_str(&format!(
                "{}={}\r\n",
                extension.trim_start_matches('.').to_ascii_uppercase(),
                rgb_hex(*color)
            ));
        }
        text
    }
    pub fn element(&self, key: &str) -> Option<Rgba> {
        self.elements
            .get(&key.to_ascii_uppercase())
            .copied()
            .or_else(|| default_element_color(key).and_then(parse_color))
    }
    pub fn extension(&self, extension: &str) -> Option<Rgba> {
        self.extensions.get(&extension_key(extension)?).copied()
    }
}
pub fn tcolor_sort_key(color: Rgba) -> u32 {
    (color[2] as u32) << 16 | (color[1] as u32) << 8 | color[0] as u32
}
#[derive(Clone, Debug)]
pub struct Skin {
    // A loaded skin is immutable. Repainting several panes/toolbars must
    // not duplicate the complete INI and color tables on each clone.
    pub values: std::sync::Arc<BTreeMap<String, String>>,
    pub colors: std::sync::Arc<BTreeMap<String, Rgba>>,
    directory: std::sync::Arc<Path>,
    theme: &'static str,
}
// The INI maps already contain lowercase keys. Common ASCII lookups
// use a bounded stack buffer, including colors queried every frame.
// Keep full Unicode lowercasing for arbitrary skin key spellings.
fn skin_key<T>(section: &str, key: &str, f: impl FnOnce(&str) -> T) -> T {
    let len = section.len().saturating_add(key.len()).saturating_add(1);
    if len <= 128 && section.is_ascii() && key.is_ascii() {
        let mut bytes = [0u8; 128];
        bytes[..section.len()].copy_from_slice(section.as_bytes());
        bytes[section.len()] = b'.';
        bytes[section.len() + 1..len].copy_from_slice(key.as_bytes());
        bytes[..len].make_ascii_lowercase();
        f(std::str::from_utf8(&bytes[..len]).expect("ASCII key"))
    } else {
        f(&format!("{section}.{key}").to_lowercase())
    }
}

#[cfg(test)]
#[test]
fn batch2320_skin_keys_match_unicode_and_long_reference() {
    for (a, b) in [
        ("List", "lFILEBack"),
        ("Menu", "MMAINBACK"),
        ("", ""),
        ("UNICODE", "İΣ"),
        ("A", "long"),
    ] {
        assert_eq!(
            skin_key(a, b, str::to_owned),
            format!("{a}.{b}").to_lowercase()
        );
    }
    let long = "A".repeat(500);
    assert_eq!(
        skin_key(&long, "KEY", str::to_owned),
        format!("{long}.KEY").to_lowercase()
    );
}

impl Skin {
    pub fn load(directory: &Path, theme: &str) -> Result<Self, String> {
        let skin_dir =
            theme_skin_directory(theme).ok_or_else(|| format!("No NDR skin for theme: {theme}"))?;
        let theme_name = canonical_theme_name(theme);
        let directory =
            std::fs::canonicalize(directory.join(skin_dir)).map_err(|e| e.to_string())?;
        let bytes = std::fs::read(directory.join("conf.ini")).map_err(|e| e.to_string())?;
        let text = crate::compat::decode(&bytes, false);
        let mut values = BTreeMap::new();
        let mut section = "";
        for line in text.lines().map(str::trim) {
            if line.is_empty()
                || line.starts_with([';', '#'])
                || line.eq_ignore_ascii_case("NDRSKIN1.0")
                || line.to_ascii_uppercase().starts_with("NEXUSFILESKIN")
            {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim();
                continue;
            }
            if !section.is_empty()
                && let Some((key, value)) = line.split_once('=')
                && !key.trim().is_empty()
            {
                values.insert(
                    format!("{section}.{}", key.trim()).to_lowercase(),
                    value.trim().trim_matches('"').to_owned(),
                );
            }
        }
        let colors = values
            .iter()
            .filter_map(|(key, value)| parse_color(value).map(|color| (key.clone(), color)))
            .collect();
        Ok(Self {
            directory: directory.into(),
            theme: theme_name,
            values: std::sync::Arc::new(values),
            colors: std::sync::Arc::new(colors),
        })
    }
    pub fn theme_name(&self) -> &'static str {
        self.theme
    }

    /// Original skin reader FUN_00463798: Values[key] through FUN_00463444 (exactly six hex digits RRGGBB, otherwise the default color).
    pub fn color(&self, section: &str, key: &str) -> Option<Rgba> {
        skin_key(section, key, |k| self.colors.get(k).copied())
    }
    /// Original skin readers FUN_0046385c (Values[key] with StrToIntDef, default otherwise) and FUN_0046366e (the string value or default).
    pub fn positive_integer(&self, section: &str, key: &str, fallback: u32) -> u32 {
        skin_key(section, key, |k| {
            self.values.get(k).and_then(|v| v.parse::<u32>().ok())
        })
        .filter(|v| (1..=256).contains(v))
        .unwrap_or(fallback)
    }
    pub fn asset(&self, section: &str, key: &str) -> Option<PathBuf> {
        skin_key(section, key, |k| self.values.get(k)).and_then(|file| self.image_path(file))
    }
    /// Resolve only existing files beneath the canonical skin directory, including a symlink escape check.
    pub fn image_path(&self, file_name: &str) -> Option<PathBuf> {
        let file_name = file_name.trim().trim_matches('"');
        if file_name.is_empty()
            || file_name.contains('\0')
            || Path::new(file_name).is_absolute()
            || file_name.contains(':')
        {
            return None;
        }
        let path = std::fs::canonicalize(self.directory.join(file_name)).ok()?;
        if path.starts_with(self.directory.as_ref()) && path.is_file() {
            Some(path)
        } else {
            None
        }
    }
}
/// Original skin BMPs (toolbar_back.bmp, btnbar_back.bmp, btnbar_divider.bmp): only uncompressed 24/32-bit BITMAPINFOHEADER.
/// (width, height, RGBA top to bottom). A 32-bit image whose alpha is all 0 is treated as opaque (GDI BitBlt ignores alpha).
pub fn decode_bmp(bytes: &[u8]) -> Result<(usize, usize, Vec<u8>), String> {
    let u16_at = |at: usize| {
        bytes
            .get(at..at + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
    };
    let u32_at = |at: usize| {
        bytes
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    if bytes.get(..2) != Some(b"BM") {
        return Err("Not a BMP file".into());
    }
    let (offset, header, width, height, bits, compression) = (
        u32_at(10).ok_or("Truncated BMP")? as usize,
        u32_at(14).ok_or("Truncated BMP")?,
        u32_at(18).ok_or("Truncated BMP")? as i32,
        u32_at(22).ok_or("Truncated BMP")? as i32,
        u16_at(28).ok_or("Truncated BMP")?,
        u32_at(30).ok_or("Truncated BMP")?,
    );
    if header < 40
        || compression != 0
        || !matches!(bits, 24 | 32)
        || width <= 0
        || height == 0
        || width > 4096
        || height.unsigned_abs() > 4096
    {
        return Err("Unsupported BMP".into());
    }
    let (width, rows) = (width as usize, height.unsigned_abs() as usize);
    let channels = bits as usize / 8;
    let stride = (width * channels).div_ceil(4) * 4;
    let data = bytes
        .get(offset..offset + stride * rows)
        .ok_or("Truncated BMP pixels")?;
    let mut rgba = vec![0u8; width * rows * 4];
    let mut any_alpha = false;
    for row in 0..rows {
        // A positive height means rows are stored bottom-up.
        let source = if height > 0 { rows - 1 - row } else { row };
        for x in 0..width {
            let p = &data[source * stride + x * channels..][..channels];
            let alpha = if channels == 4 { p[3] } else { 255 };
            any_alpha |= channels == 4 && alpha != 0;
            rgba[(row * width + x) * 4..][..4].copy_from_slice(&[p[2], p[1], p[0], alpha]);
        }
    }
    if channels == 4 && !any_alpha {
        rgba.as_chunks_mut::<4>()
            .0
            .iter_mut()
            .for_each(|p| p[3] = 255);
    }
    Ok((width, rows, rgba))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn original_skin_bitmaps_decode() {
        for (file, size) in [
            ("toolbar_back.bmp", (8, 36)),
            ("btnbar_back.bmp", (8, 22)),
            ("btnbar_divider.bmp", (1, 14)),
        ] {
            let bytes = std::fs::read(
                concat!(env!("CARGO_MANIFEST_DIR"), "/Resources/Skins/black/").to_owned() + file,
            )
            .unwrap();
            let (width, height, rgba) = decode_bmp(&bytes).unwrap();
            assert_eq!(
                (width, height, rgba.len()),
                (size.0, size.1, size.0 * size.1 * 4),
                "{file}"
            );
            assert!(
                rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255),
                "{file} is opaque"
            );
        }
        assert!(decode_bmp(b"PNG").is_err());
    }
    #[test]
    fn original_rgb_argb_and_color_map_roundtrip() {
        assert_eq!(parse_color("#80112233"), Some([0x11, 0x22, 0x33, 0x80]));
        assert_eq!(parse_color("FF0080"), Some([255, 0, 128, 255]));
        assert_eq!(parse_color("broken"), None);
        let map = ColorMap::parse(
            "[NEXUSFILECOLOR5]\r\nnxback=112233\r\n[Ext]\r\n*.TXT=ABCDEF\r\nbad?=112233\r\n",
        )
        .unwrap();
        assert_eq!(map.element("NXBACK"), Some([17, 34, 51, 255]));
        assert_eq!(map.extension(".txt"), Some([171, 205, 239, 255]));
        assert!(map.extension("bad?").is_none());
        let reloaded = ColorMap::parse(&map.serialize()).unwrap();
        assert_eq!(reloaded.extension("TXT"), map.extension("txt"));
        assert_eq!(map.element("NXSELECT"), Some([0xF1, 0xF2, 0xF4, 255]));
        assert!(ColorMap::parse("[Ext]\r\nTXT=broken\r\n").is_err());
    }
    /// The color maps bundled like the original <program folder>\colors (black, blue, brown, nocolor, white1-3) all load with their base colors.
    #[test]
    fn bundled_color_maps_load() {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("Resources")
            .join("Colors");
        let mut names: Vec<String> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "black.col",
                "blue.col",
                "brown.col",
                "nocolor.col",
                "white1.col",
                "white2.col",
                "white3.col"
            ]
        );
        for name in names {
            let map = ColorMap::load(&folder.join(&name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(
                map.elements.contains_key("NXBACK") && map.elements.contains_key("NXFORE"),
                "{name}: {:?}",
                map.elements.keys().collect::<Vec<_>>()
            );
        }
    }
    #[test]
    fn ndr_presets_keep_roles_and_opt_in_extension_overrides() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("Resources/Colors");
        let black = ColorMap::load(&dir.join("black.col")).unwrap();
        let plain = ColorMap::load(&dir.join("nocolor.col")).unwrap();
        assert_eq!(black.elements.len(), DEFAULT_ELEMENTS.len());
        assert_eq!(plain.elements.len(), DEFAULT_ELEMENTS.len());
        assert_eq!(black.element("NXFOLDER"), Some([0xEF, 0x42, 0x42, 255]));
        assert_eq!(black.extension(".JPG"), Some([0xD6, 0x58, 0xE6, 255]));
        assert!(plain.extensions.is_empty());
    }

    /// Original LoadFromFile 0x7d3aa8 without "[NEXUSFILECOLOR5]": decimal TColor (0x00BBGGRR) under the old names; MB also gives GB and
    /// NORMAL also gives size, time, attributes and selection.
    #[test]
    fn legacy_color_files_use_the_old_names() {
        let map = ColorMap::parse("BACK=0\r\nNORMAL=12632256\r\nFOLDER=2237162\r\nMB=255\r\nTFOCUS=16711680\r\nHIDDEN=-16777211\r\n[Ext]\r\nEXE=65280\r\n").unwrap();
        assert_eq!(map.element("NXBACK"), Some([0, 0, 0, 255]));
        assert_eq!(map.element("NXFORE"), Some([0xC0, 0xC0, 0xC0, 255]));
        assert_eq!(map.element("NXFOLDER"), Some([0xEA, 0x22, 0x22, 255]));
        assert_eq!(map.element("NXGB"), Some([0xFF, 0, 0, 255]), "GB reads MB");
        assert_eq!(
            map.element("NXSELECT"),
            Some([0xC0, 0xC0, 0xC0, 255]),
            "selection reads NORMAL"
        );
        assert_eq!(map.element("NXTFOCUSED"), Some([0, 0, 0xFF, 255]));
        assert_eq!(
            map.element("NXHIDDEN"),
            default_element_color("NXHIDDEN").and_then(parse_color),
            "a system color keeps the NDR default"
        );
        assert_eq!(map.extension("exe"), Some([0, 0xFF, 0, 255]));
    }
    #[test]
    fn batch706_skin_clones_share_immutable_tables() {
        let skin = Skin::load(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Resources/Skins"),
            "Nexus",
        )
        .unwrap();
        let other = skin.clone();
        assert!(std::sync::Arc::ptr_eq(&skin.values, &other.values));
        assert!(std::sync::Arc::ptr_eq(&skin.colors, &other.colors));
        assert_eq!(skin.theme_name(), other.theme_name());
    }

    #[test]
    #[ignore = "explicit theme clone comparison"]
    fn batch706_skin_clone_benchmark() {
        let skin = Skin::load(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Resources/Skins"),
            "Nexus",
        )
        .unwrap();
        for _ in 0..3 {
            let t = std::time::Instant::now();
            for _ in 0..10000 {
                std::hint::black_box((skin.values.as_ref().clone(), skin.colors.as_ref().clone()));
            }
            let old = t.elapsed();
            let t = std::time::Instant::now();
            for _ in 0..10000 {
                std::hint::black_box(skin.clone());
            }
            println!(
                "B706 keys={} old_us={} new_us={}",
                skin.values.len() + skin.colors.len(),
                old.as_micros(),
                t.elapsed().as_micros()
            );
        }
    }

    #[test]
    fn bundled_black_skin_values_load() {
        let skin = Skin::load(
            Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/Resources/Skins")),
            "Black",
        )
        .unwrap();
        assert_eq!(
            skin.color("Menu", "mmainback"),
            Some([0x2B, 0x2C, 0x2E, 255])
        );
        assert_eq!(skin.positive_integer("Toolbar", "tbheight", 10), 36);
        assert!(skin.asset("Toolbar", "tbbackimg").is_some());
    }
    #[test]
    fn skin_assets_reject_escape_and_integer_limits() {
        let root = std::env::temp_dir().join(format!("ndr-style-{}", std::process::id()));
        let black = root.join("black");
        std::fs::create_dir_all(&black).unwrap();
        std::fs::write(root.join("outside.bin"), "owned outside fixture").unwrap();
        std::fs::write(black.join("inside.bin"), "owned inside fixture").unwrap();
        std::fs::write(black.join("conf.ini"),"NEXUSFILESKIN1.0\r\n[Test]\r\nOutside=../outside.bin\r\nInside=inside.bin\r\nTooLarge=257\r\nOkay=256\r\nAlpha=80112233\r\n").unwrap();
        let skin = Skin::load(&root, "black").unwrap();
        assert!(skin.asset("Test", "Outside").is_none());
        assert!(skin.asset("Test", "Inside").is_some());
        assert_eq!(skin.positive_integer("Test", "TooLarge", 5), 5);
        assert_eq!(skin.positive_integer("Test", "Okay", 5), 256);
        assert_eq!(skin.color("Test", "Alpha"), Some([17, 34, 51, 128]));
        assert!(Skin::load(&root, "../black").is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
