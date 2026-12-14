//! Native list-font metrics and bounded glyph caches.
use super::wide;
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    ptr,
    sync::Mutex,
};
use windows_sys::Win32::{
    Foundation::SIZE,
    Graphics::Gdi::{
        CreateFontW, DEFAULT_CHARSET, DeleteObject, GetDC, GetTextExtentPoint32W, GetTextMetricsW,
        HDC, HFONT, HGDIOBJ, ReleaseDC, SelectObject, TEXTMETRICW,
    },
};

/// Own a selected font and screen DC on the calling thread. Never measure
/// the default font after a failed selection or cache a failed GDI result.
struct GdiFont {
    dc: HDC,
    font: HFONT,
    previous: HGDIOBJ,
}
impl GdiFont {
    fn open(face: &str, pixels: i32, style: u8) -> Option<Self> {
        if face.contains('\0') || pixels <= 0 {
            return None;
        }
        let name = wide(face);
        // SAFETY: the face name is NUL terminated and each partial
        // acquisition is released on failure.
        unsafe {
            let font = CreateFontW(
                -pixels,
                0,
                0,
                0,
                if style & 1 != 0 { 700 } else { 400 },
                (style & 2 != 0) as u32,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                0,
                0,
                name.as_ptr(),
            );
            if font.is_null() {
                return None;
            }
            let dc = GetDC(ptr::null_mut());
            if dc.is_null() {
                DeleteObject(font);
                return None;
            }
            let previous = SelectObject(dc, font);
            if previous.is_null() || previous as isize == -1 {
                ReleaseDC(ptr::null_mut(), dc);
                DeleteObject(font);
                return None;
            }
            Some(Self { dc, font, previous })
        }
    }
    fn height(&self) -> Option<i32> {
        // SAFETY: live DC, valid output buffer.
        unsafe {
            let mut metrics: TEXTMETRICW = std::mem::zeroed();
            (GetTextMetricsW(self.dc, &mut metrics) != 0 && metrics.tmHeight > 0)
                .then_some(metrics.tmHeight)
        }
    }
    fn glyph_width(&self, ch: char) -> Option<i32> {
        let mut units = [0u16; 2];
        let units = ch.encode_utf16(&mut units);
        let mut size = SIZE { cx: 0, cy: 0 };
        // SAFETY: live selected DC, UTF-16 buffer with the exact length.
        (unsafe { GetTextExtentPoint32W(self.dc, units.as_ptr(), units.len() as i32, &mut size) }
            != 0)
            .then_some(size.cx)
    }
}
impl Drop for GdiFont {
    fn drop(&mut self) {
        // SAFETY: handles are owned by this guard, restored/released once
        // on the same thread that acquired the screen DC.
        unsafe {
            SelectObject(self.dc, self.previous);
            ReleaseDC(ptr::null_mut(), self.dc);
            DeleteObject(self.font);
        }
    }
}

// Text heights are looked up repeatedly for the same font on each pane.
// Borrow the face on a hit and bound retained font variants.
#[derive(Default)]
struct GdiHeightCache {
    rows: VecDeque<((String, i32, u8), i32)>,
}
impl GdiHeightCache {
    const LIMIT: usize = 64;
    fn get_or_measure(
        &mut self,
        face: &str,
        pixels: i32,
        style: u8,
        measure: impl FnOnce() -> Option<i32>,
    ) -> Option<i32> {
        if face.contains('\0') || pixels <= 0 {
            return None;
        }
        let style = style & 3;
        if let Some(index) = self
            .rows
            .iter()
            .position(|((f, p, s), _)| f == face && *p == pixels && *s == style)
        {
            if index == 0 {
                return Some(self.rows[0].1);
            }
            let row = self.rows.remove(index).expect("matched metric row");
            let height = row.1;
            self.rows.push_front(row);
            return Some(height);
        }
        // A transient resource failure must not poison a font forever.
        let height = measure()?;
        if self.rows.len() >= Self::LIMIT {
            self.rows.pop_back();
        }
        self.rows
            .push_front(((face.to_owned(), pixels, style), height));
        Some(height)
    }
}

/// VCL TCanvas.TextHeight (TEXTMETRIC tmHeight) for the configured font.
/// None on GDI failure, allowing a consistent fallback.
pub fn gdi_text_height(face: &str, pixels: i32, style: u8) -> Option<i32> {
    static CACHE: Mutex<GdiHeightCache> = Mutex::new(GdiHeightCache {
        rows: VecDeque::new(),
    });
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.get_or_measure(face, pixels, style, || {
        GdiFont::open(face, pixels, style)?.height()
    })
}

struct GlyphWidths {
    // The upper half is permanently missing. It allows a byte-indexed
    // batch sum without a range check or a second ASCII scan; UTF-8
    // multibyte strings automatically take the exact Unicode path.
    ascii: [i32; 256],
    other: HashMap<char, i32>,
}
impl Default for GlyphWidths {
    fn default() -> Self {
        Self {
            ascii: [i32::MIN; 256],
            other: HashMap::new(),
        }
    }
}
impl GlyphWidths {
    fn get(&self, ch: char) -> Option<i32> {
        if ch.is_ascii() {
            let w = self.ascii[ch as usize];
            (w != i32::MIN).then_some(w)
        } else {
            self.other.get(&ch).copied()
        }
    }
    fn insert(&mut self, ch: char, width: i32) {
        if ch.is_ascii() {
            self.ascii[ch as usize] = width;
        } else if self.other.len() < 4096 {
            self.other.insert(ch, width);
        }
    }
    fn measure<S: AsRef<str>>(
        &mut self,
        texts: &[S],
        glyph: impl FnMut(char) -> Option<i32>,
    ) -> Option<Vec<i32>> {
        let bulk = texts.len() >= 4096
            && (0..16).all(|i| {
                let last = texts.len() - 1;
                texts[i * (last / 15) + i * (last % 15) / 15]
                    .as_ref()
                    .is_ascii()
            });
        self.measure_impl(texts, glyph, bulk)
    }

    fn measure_impl<S: AsRef<str>>(
        &mut self,
        texts: &[S],
        mut glyph: impl FnMut(char) -> Option<i32>,
        bulk: bool,
    ) -> Option<Vec<i32>> {
        let mut result = Vec::with_capacity(texts.len());
        for text in texts {
            let text = text.as_ref();
            if bulk && text.len() <= u32::MAX as usize {
                // Each missing/negative width contributes at least 2^31.
                // The u64 sum cannot overflow under the length bound.
                // A result fitting i32 therefore proves every character
                // was cached ASCII with a nonnegative width and that
                // the original checked addition could not overflow.
                let total = text.as_bytes().iter().fold(0u64, |sum, &byte| {
                    sum + u64::from(self.ascii[byte as usize] as u32)
                });
                if let Ok(total) = i32::try_from(total) {
                    result.push(total);
                    continue;
                }
            }
            // Retain the cached ASCII fast path and exact Unicode fallback.
            if text.is_ascii() {
                let mut total = 0i32;
                let mut complete = true;
                for &byte in text.as_bytes() {
                    let width = self.ascii[byte as usize];
                    if width == i32::MIN {
                        complete = false;
                        break;
                    }
                    total = total.checked_add(width)?;
                }
                if complete {
                    result.push(total);
                    continue;
                }
            }
            let mut total = 0i32;
            for ch in text.chars() {
                let width = if let Some(width) = self.get(ch) {
                    width
                } else {
                    // A failed extent is not a zero-width character. Leave
                    // it uncached so the next request can measure it again.
                    let width = glyph(ch)?;
                    self.insert(ch, width);
                    width
                };
                total = total.checked_add(width)?;
            }
            result.push(total);
        }
        Some(result)
    }
}

/// VCL TCanvas.TextWidth (GetTextExtentPoint32W) with the system font links.
/// Keep the original per-character sum and a bounded per-thread cache.
/// Return None for the entire batch on a failed extent, never mixed metrics.
pub fn gdi_text_widths<S: AsRef<str>>(
    face: &str,
    pixels: i32,
    style: u8,
    texts: &[S],
) -> Option<Vec<i32>> {
    type Cache = HashMap<(String, i32, u8), GlyphWidths>;
    thread_local! { static CACHE:RefCell<Cache>=RefCell::new(HashMap::new()); }
    if face.contains('\0') || pixels <= 0 {
        return None;
    }
    CACHE.with(|cache| {
        let mut fonts = cache.borrow_mut();
        let key = (face.to_owned(), pixels, style & 3);
        if fonts.len() >= 16
            && !fonts.contains_key(&key)
            && let Some(old) = fonts.keys().next().cloned()
        {
            fonts.remove(&old);
        }
        let widths = fonts.entry(key).or_default();
        let mut font = None;
        widths.measure(texts, |ch| {
            if font.is_none() {
                font = Some(GdiFont::open(face, pixels, style)?);
            }
            font.as_ref()?.glyph_width(ch)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bulk_ascii_widths_preserve_missing_negative_overflow_and_unicode_contracts() {
        let mut old = GlyphWidths::default();
        let mut new = GlyphWidths::default();
        for (c, w) in [('a', 7), ('b', 0), ('n', -2), ('W', i32::MAX), ('x', 1)] {
            old.insert(c, w);
            new.insert(c, w);
        }
        let glyph = |c| match c {
            'c' => Some(3),
            '\u{ac00}' => Some(12),
            '\u{1f680}' => Some(21),
            '!' => None,
            _ => panic!("unexpected glyph"),
        };
        for texts in [
            vec!["ab", "bn", "c", "ac", "\u{ac00}a", "\u{1f680}", ""],
            vec!["W"],
            vec!["Wn"],
            vec!["Wx"],
            vec!["a!"],
            vec!["a", "abc", "b"],
        ] {
            assert_eq!(
                old.measure_impl(&texts, glyph, false),
                new.measure_impl(&texts, glyph, true)
            );
        }
    }

    #[test]
    #[ignore = "controlled actual GDI large filename width A/B"]
    fn bulk_ascii_gdi_width_actual_ab() {
        use std::time::Instant;
        let font = GdiFont::open("Segoe UI", 13, 0).unwrap();
        for kind in ["short", "long", "mixed", "unicode"] {
            let texts: Vec<_> = (0..200_000usize)
                .map(|i| match kind {
                    "long" => format!("{}_file{i:07}.txt", "AbcDefgh_".repeat(8)),
                    "unicode" => format!("\u{ac00}\u{b098}\u{03a3}\u{1f680}-{i:07}.png"),
                    "mixed" if i % 3 == 0 => format!("\u{ac00}\u{b098}-{i:07}.png"),
                    _ => format!("file{i:07}.txt"),
                })
                .collect();
            let bulk = (0..16).all(|i| texts[i * (texts.len() - 1) / 15].is_ascii());
            let mut samples = [Vec::new(), Vec::new()];
            for round in 0..7 {
                let mut expected = None;
                for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let mut cache = GlyphWidths::default();
                    let started = Instant::now();
                    let result = cache
                        .measure_impl(&texts, |c| font.glyph_width(c), mode == 1 && bulk)
                        .unwrap();
                    if round > 0 {
                        samples[mode].push(started.elapsed().as_secs_f64() * 1000.0);
                    }
                    if let Some(ref old) = expected {
                        assert_eq!(old, &result);
                    } else {
                        expected = Some(result);
                    }
                }
            }
            samples.iter_mut().for_each(|s| s.sort_by(f64::total_cmp));
            println!(
                "GDI_BULK_AB kind={kind} enabled={bulk} old_ms={:.3} new_ms={:.3}",
                samples[0][3], samples[1][3]
            );
        }
    }
    #[test]
    fn batch5281_font_height_cache_is_bounded_and_reuses_style_equivalent_metrics() {
        let mut cache = GdiHeightCache::default();
        assert_eq!(cache.get_or_measure("Tahoma", 16, 1, || Some(19)), Some(19));
        assert_eq!(
            cache.get_or_measure("Tahoma", 16, 5, || panic!("cache hit")),
            Some(19)
        );
        assert_eq!(cache.get_or_measure("Tahoma", 16, 2, || Some(20)), Some(20));
        assert_eq!(
            cache.get_or_measure("Tahoma", 16, 1, || panic!("cached metric")),
            Some(19)
        );
        assert_eq!(
            cache.get_or_measure("invalid", 0, 0, || panic!("invalid size")),
            None
        );
        assert_eq!(cache.get_or_measure("retry", 16, 0, || None), None);
        assert_eq!(cache.get_or_measure("retry", 16, 0, || Some(22)), Some(22));
        for i in 1..=64 {
            cache.get_or_measure("other", i, 0, || Some(i));
        }
        assert_eq!(cache.rows.len(), 64);
        assert_eq!(cache.get_or_measure("Tahoma", 16, 1, || Some(19)), Some(19));
        assert_eq!(cache.rows.len(), 64);
    }
    #[test]
    fn failed_glyph_never_becomes_cached_zero_and_retries_without_partial_result() {
        let mut widths = GlyphWidths::default();
        assert_eq!(
            widths.measure(&["ab", "c"], |ch| (ch != 'c').then_some(3)),
            None
        );
        assert_eq!(widths.get('a'), Some(3));
        assert_eq!(widths.get('c'), None);
        assert_eq!(
            widths.measure(&["abc", "\u{ac00}", ""], |ch| match ch {
                'c' => Some(0),
                '\u{ac00}' => Some(9),
                _ => panic!("must use cache"),
            }),
            Some(vec![6, 9, 0])
        );
        assert_eq!(
            widths.measure(&["c"], |_| panic!("legitimate zero is cached")),
            Some(vec![0])
        );
        assert_eq!(widths.measure(&["dd"], |_| Some(i32::MAX)), None);
    }
    #[test]
    fn hot_ascii_gdi_widths_match_individual_unicode_glyphs() {
        let samples = [
            "abc123.txt",
            "A-a_0 123",
            "",
            "x\u{ac00}\u{1f9ea}y",
            "new#@!",
        ];
        for style in [0, 1, 2, 3] {
            let expected: Vec<i32> = samples
                .iter()
                .map(|s| {
                    let chars: Vec<String> = s.chars().map(|c| c.to_string()).collect();
                    gdi_text_widths("Tahoma", 17, style, &chars)
                        .unwrap()
                        .into_iter()
                        .sum()
                })
                .collect();
            assert_eq!(
                gdi_text_widths("Tahoma", 17, style, &samples).unwrap(),
                expected
            );
        }
        assert!(GdiFont::open("bad\0face", 16, 0).is_none());
        assert!(GdiFont::open("Tahoma", 0, 0).is_none());
    }
}
