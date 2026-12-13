//! Thumbnail caption wrapping and height measurement shared by geometry and painting.
use std::{borrow::Cow, collections::HashMap};

/// Exact shared caption: a missing volume record differs from an empty label.
pub(super) fn thumbnail_caption<'a>(name: &'a str, label: Option<&str>) -> Cow<'a, str> {
    match label {
        Some(label) => Cow::Owned(format!("{label} ({}:)", name.trim_end_matches(['\\', ':']))),
        None => Cow::Borrowed(name),
    }
}

/// Original DrawThumbnailText(0x7e1998): split into lines by character, as many as fit in the width (GetTextExtentExPointW nFit) each (up to max_lines lines).
/// If the remaining text does not fully fit on the last line, draw it at the first length that fits after appending "...", shrinking from the fitting character count − 1 downward.
pub(super) fn thumbnail_lines(
    text: &str,
    width: f32,
    max_lines: usize,
    glyph: &mut dyn FnMut(char) -> f32,
) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let extent = |slice: &[char], glyph: &mut dyn FnMut(char) -> f32| {
        slice.iter().map(|&c| glyph(c)).sum::<f32>()
    };
    let fit = |slice: &[char], glyph: &mut dyn FnMut(char) -> f32| {
        let mut total = 0.0;
        slice
            .iter()
            .take_while(|&&c| {
                total += glyph(c);
                total <= width
            })
            .count()
    };
    let mut lines = Vec::new();
    let mut offset = 0;
    for line in 1..=max_lines.max(1) {
        if offset >= chars.len() {
            break;
        }
        let rest = &chars[offset..];
        // Fix: if the cell is narrower than the first character, only empty lines accumulated. Put at least one character on each line.
        let n = fit(rest, glyph).max(1);
        if (line < max_lines && offset + n < chars.len()) || extent(rest, glyph) <= width {
            lines.push(rest[..n].iter().collect());
            offset += n;
        } else {
            let shortened = (1..n).rev().find_map(|keep| {
                let candidate: String = rest[..keep]
                    .iter()
                    .chain("...".chars().collect::<Vec<_>>().iter())
                    .collect();
                (extent(&candidate.chars().collect::<Vec<_>>(), glyph) <= width)
                    .then_some(candidate)
            });
            // Fix: if there was no room to append "...", the whole last line was dropped. In that case only the fitting characters are shown.
            lines.push(shortened.unwrap_or_else(|| rest[..n].iter().collect()));
            break;
        }
    }
    lines
}

/// Original GetThumbnailTextHeight(0x7e1858): needed line count (up to max_lines) × (line height + spacing), plus 8 for a drive item (kind 4).
pub(super) fn thumbnail_text_height(
    text: &str,
    width: f32,
    max_lines: usize,
    spacing: f32,
    line_height: f32,
    drive: bool,
    glyph: &mut dyn FnMut(char) -> f32,
) -> f32 {
    // Only count the first visible lines. Do not allocate or decode a
    // potentially very long suffix that cannot affect the tile height.
    let mut chars = text.chars().peekable();
    let mut lines = 0usize;
    loop {
        lines += 1;
        let mut total = 0.0;
        let mut n = 0;
        while let Some(&c) = chars.peek() {
            total += glyph(c);
            if total <= width {
                chars.next();
                n += 1;
            } else {
                if n == 0 {
                    chars.next();
                }
                break;
            }
        }
        if chars.peek().is_none() || lines >= max_lines.max(1) {
            break;
        }
    }
    lines as f32 * (line_height + spacing) + if drive { 8.0 } else { 0.0 }
}

/// Exact font-derived ASCII widths use a direct table; uncommon Unicode
/// keeps a bounded map. Wrapping and font selection remain unchanged.
pub(super) struct ThumbnailGlyphMemo {
    ascii: [Option<f32>; 128],
    unicode: HashMap<char, f32>,
}
impl ThumbnailGlyphMemo {
    pub(super) fn new() -> Self {
        Self {
            ascii: [None; 128],
            unicode: HashMap::new(),
        }
    }
    fn width(&mut self, c: char, measure: impl FnOnce(char) -> f32) -> f32 {
        if c.is_ascii() {
            *self.ascii[c as usize].get_or_insert_with(|| measure(c))
        } else if let Some(&width) = self.unicode.get(&c) {
            width
        } else {
            let width = measure(c);
            if self.unicode.len() < 4096 - 128 {
                self.unicode.insert(c, width);
            }
            width
        }
    }
}

impl ThumbnailGlyphMemo {
    #[cfg(test)]
    pub(super) fn caption_height(
        &mut self,
        text: &str,
        width: f32,
        max_lines: usize,
        spacing: f32,
        line_height: f32,
        drive: bool,
        measure: impl FnMut(char) -> f32,
    ) -> f32 {
        self.caption_height_with_table(
            None,
            text,
            width,
            max_lines,
            spacing,
            line_height,
            drive,
            measure,
        )
    }

    pub(super) fn caption_height_with_table(
        &mut self,
        table: Option<&[f32; 128]>,
        text: &str,
        width: f32,
        max_lines: usize,
        spacing: f32,
        line_height: f32,
        drive: bool,
        mut measure: impl FnMut(char) -> f32,
    ) -> f32 {
        if !text.is_ascii() {
            return thumbnail_text_height(
                text,
                width,
                max_lines,
                spacing,
                line_height,
                drive,
                &mut |c| self.width(c, &mut measure),
            );
        }
        let lines = match table {
            Some(table) => {
                ascii_caption_lines(text.as_bytes(), width, max_lines, |b| table[b as usize])
            }
            None => ascii_caption_lines(text.as_bytes(), width, max_lines, |b| {
                *self.ascii[b as usize].get_or_insert_with(|| measure(b as char))
            }),
        };
        lines as f32 * (line_height + spacing) + if drive { 8.0 } else { 0.0 }
    }
}

/// Use one exact wrapping algorithm for lazy and primed ASCII glyphs.
/// Generic width access is monomorphized, with no per-glyph mode branch.
fn ascii_caption_lines(
    bytes: &[u8],
    width: f32,
    max_lines: usize,
    mut glyph: impl FnMut(u8) -> f32,
) -> usize {
    let mut pos = 0;
    let mut lines = 0;
    loop {
        lines += 1;
        let start = pos;
        let mut total = 0.0;
        while pos < bytes.len() {
            total += glyph(bytes[pos]);
            if total <= width {
                pos += 1;
            } else {
                if pos == start {
                    pos += 1;
                }
                break;
            }
        }
        if pos == bytes.len() || lines >= max_lines.max(1) {
            return lines;
        }
    }
}

pub(super) fn ascii_width_table(mut measure: impl FnMut(char) -> f32) -> [f32; 128] {
    std::array::from_fn(|i| measure(i as u8 as char))
}

/// Priming pays off for large ASCII-heavy lists, not Unicode-heavy lists.
/// Inspect evenly spaced names rather than scanning the entire directory.
pub(super) fn should_prime_ascii<T>(rows: &[T], name: impl Fn(&T) -> &str) -> bool {
    rows.len() >= 100_000
        && super::row_sampling::probe_indices(rows.len()).all(|row| name(&rows[row]).is_ascii())
}

/// Sample the actual font/width, not merely name length. Large rows with
/// many capped four-line captions can stop measuring ordinary captions
/// once the exact maximum has been reached.
pub(super) fn should_short_circuit_rows<T>(
    entries: &[T],
    columns: usize,
    max_plain: f32,
    is_drive: impl Fn(&T) -> bool,
    measure: &mut impl FnMut(&T) -> f32,
) -> bool {
    if entries.len() < 100_000 || columns < 2 || !max_plain.is_finite() || max_plain <= 0.0 {
        return false;
    }
    let mut sampled = 0usize;
    let mut capped = 0usize;
    for index in super::row_sampling::probe_indices(entries.len()) {
        let entry = &entries[index];
        if !is_drive(entry) {
            sampled += 1;
            capped += usize::from(measure(entry) >= max_plain);
        }
    }
    sampled > 0 && capped * 4 >= sampled * 3
}

pub(super) fn thumbnail_row_max<T>(
    entries: &[T],
    cap: Option<f32>,
    is_drive: impl Fn(&T) -> bool,
    measure: &mut impl FnMut(&T) -> f32,
) -> f32 {
    let Some(cap) = cap else {
        return entries.iter().map(measure).fold(0.0f32, f32::max);
    };
    let mut max = 0.0f32;
    let mut iter = entries.iter();
    for entry in iter.by_ref() {
        max = max.max(measure(entry));
        if max >= cap {
            // Drives have an extra eight pixels of caption height. Do
            // not assume drive positions or a nonempty label/cache.
            return iter
                .filter(|entry| is_drive(entry))
                .map(measure)
                .fold(max, f32::max);
        }
    }
    max
}

#[cfg(test)]
mod tests;
