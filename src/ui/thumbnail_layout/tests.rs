use super::*;
use eframe::egui;
use std::time::Instant;

#[test]
fn ascii_priming_only_for_large_ascii_sample() {
    let mut rows = vec!["file.txt"; 100_000];
    assert!(!should_prime_ascii(&rows[..128], |s| s));
    assert!(should_prime_ascii(&rows, |s| s));
    rows[99_999] = "\u{ac00}.txt";
    assert!(!should_prime_ascii(&rows, |s| s));
    rows[99_999] = "file.txt";
    rows[50 * 99_999 / 127] = "\u{1f680}.txt";
    assert!(!should_prime_ascii(&rows, |s| s));
}

/// A fake font where each glyph is 10px and only '.' is 2px.
fn glyph(c: char) -> f32 {
    if c == '.' { 2.0 } else { 10.0 }
}

#[test]
fn thumbnail_caption_follows_drawthumbnailtext() {
    // Width 35: 3 characters per line. If it all fits within 4 lines, keep it as is.
    assert_eq!(
        thumbnail_lines("abcdefghij", 35.0, 4, &mut glyph),
        ["abc", "def", "ghi", "j"]
    );
    // If the remaining text overflows the fourth line, append "..." (6px here), shrinking from the fitting character count − 1.
    assert_eq!(
        thumbnail_lines("abcdefghijklmnop", 35.0, 4, &mut glyph),
        ["abc", "def", "ghi", "jk..."]
    );
    assert_eq!(thumbnail_lines("ab", 35.0, 4, &mut glyph), ["ab"]);
    assert!(thumbnail_lines("", 35.0, 4, &mut glyph).is_empty());
}

fn legacy_thumbnail_height(
    text: &str,
    width: f32,
    max_lines: usize,
    spacing: f32,
    line_height: f32,
    drive: bool,
    glyph: &mut dyn FnMut(char) -> f32,
) -> f32 {
    let chars: Vec<char> = text.chars().collect();
    let (mut lines, mut offset) = (0usize, 0usize);
    loop {
        lines += 1;
        let mut total = 0.0;
        let n = chars[offset.min(chars.len())..]
            .iter()
            .take_while(|&&c| {
                total += glyph(c);
                total <= width
            })
            .count()
            .max(1);
        if chars.len() <= offset + n || lines >= max_lines.max(1) {
            break;
        }
        offset += n;
    }
    lines as f32 * (line_height + spacing) + if drive { 8.0 } else { 0.0 }
}

#[test]
fn thumbnail_height_streaming_matches_legacy_all_widths() {
    let long = "very-long-file-name".repeat(500);
    for text in [
        "",
        "a",
        "abcdef",
        "a.b c d",
        "\u{ac00}\u{b098}\u{b2e4}\u{1f680}.png",
        "e\u{301}.txt",
        long.as_str(),
    ] {
        for width in [0.0, 1.0, 7.0, 12.5, 50.0, 120.0, 512.0] {
            for lines in 0..=5 {
                for drive in [false, true] {
                    assert_eq!(
                        thumbnail_text_height(text, width, lines, 2.0, 14.0, drive, &mut glyph),
                        legacy_thumbnail_height(text, width, lines, 2.0, 14.0, drive, &mut glyph)
                    );
                }
            }
        }
    }
}

#[test]
fn thumbnail_glyph_memo_preserves_zero_and_unicode_widths_and_bounds() {
    let mut memo = ThumbnailGlyphMemo::new();
    for (c, expected) in [
        ('a', 0.0),
        ('Z', 13.5),
        ('\u{ac00}', 22.0),
        ('\u{1f680}', 19.5),
    ] {
        assert_eq!(memo.width(c, |_| expected), expected);
        assert_eq!(memo.width(c, |_| panic!("already cached")), expected);
    }
    for code in 128..6000 {
        if let Some(c) = char::from_u32(code) {
            assert_eq!(memo.width(c, |_| code as f32), code as f32);
        }
    }
    assert!(memo.unicode.len() <= 4096 - 128);
    assert_eq!(memo.width('a', |_| panic!("already cached")), 0.0);
}

#[test]
fn caption_measurement_and_paint_use_identical_volume_labels() {
    assert_eq!(thumbnail_caption("X:", None), "X:");
    assert_eq!(thumbnail_caption("X:\\", Some("")), " (X:)");
    assert_eq!(thumbnail_caption("Y:\\", Some("Volume")), "Volume (Y:)");
    assert!(matches!(
        thumbnail_caption("file.txt", None),
        Cow::Borrowed(_)
    ));
}

#[test]
fn primed_ascii_table_matches_lazy_for_mixed_unicode_and_every_ascii_byte() {
    let glyph = |c: char| {
        if c == ' ' {
            0.0
        } else {
            1.0 + (c as u32 % 13) as f32 * 0.3
        }
    };
    let table = ascii_width_table(glyph);
    let all_ascii: String = (0..=127).map(|b| b as u8 as char).collect();
    for text in [
        all_ascii.as_str(),
        "",
        "short.txt",
        "a\u{0301}b",
        "\u{ac00}\u{1f680}.txt",
        "long-long-long-file.txt",
    ] {
        for width in [0.0, 1.0, 8.5, 32.0, 120.0, 512.0, f32::NAN] {
            for max in [0, 1, 2, 4] {
                for drive in [false, true] {
                    let mut lazy = ThumbnailGlyphMemo::new();
                    let mut primed = ThumbnailGlyphMemo::new();
                    assert_eq!(
                        lazy.caption_height(text, width, max, 2.0, 14.0, drive, glyph),
                        primed.caption_height_with_table(
                            Some(&table),
                            text,
                            width,
                            max,
                            2.0,
                            14.0,
                            drive,
                            glyph
                        )
                    );
                }
            }
        }
    }
}

#[test]
#[ignore = "explicit A/B of actual egui glyph metrics in large thumbnail layouts"]
fn primed_ascii_thumbnail_geometry_ab() {
    let ctx = egui::Context::default();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        ctx.fonts_mut(|fonts| {
            let font = egui::FontId::proportional(13.0);
            for (kind, width) in [("short", 120.0), ("mixed", 120.0), ("long", 120.0), ("long", 32.0), ("unicode", 120.0)] {
                let names: Vec<_> = (0..200_000usize).map(|i| match kind {
                    "mixed" if i % 3 == 0 => format!("\u{ac00}\u{b098}\u{03a3}-{i:07}-\u{1f680}.png"),
                    "unicode" => format!("\u{ac00}\u{b098}\u{03a3}-{i:07}-\u{1f680}.png"),
                    "long" => format!("{}_file_{i:07}.txt", "abcdefGHIJK_".repeat(8)),
                    _ => format!("file{i:07}.txt"),
                }).collect();
                let mut samples = [Vec::new(), Vec::new()];
                for round in 0..7 {
                    let mut expected = None;
                    for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                        let mut memo = ThumbnailGlyphMemo::new();
                        let start = Instant::now();
                        let table = (mode == 1).then(|| ascii_width_table(|c| fonts.glyph_width(&font, c)));
                        let rows: Vec<_> = names.chunks(5).map(|row| row.iter().map(|name| memo.caption_height_with_table(table.as_ref(), name, width, 4, 2.0, 14.0, false, |c| fonts.glyph_width(&font, c))).fold(0.0f32, f32::max)).collect();
                        if round > 0 { samples[mode].push(start.elapsed().as_secs_f64()*1000.0); }
                        if let Some(ref old) = expected { assert_eq!(old, &rows); } else { expected = Some(rows); }
                    }
                }
                samples.iter_mut().for_each(|s| s.sort_by(f64::total_cmp));
                let (a, b) = (samples[0][3], samples[1][3]);
                println!("THUMB_REAL_AB kind={kind} width={width} old_ms={a:.3} new_ms={b:.3} improvement_pct={:.2}", 100.0 * (a - b) / a);
            }
        });
    });
}

#[test]
fn capped_row_height_preserves_late_drive_and_all_geometry() {
    for mask in 0..32u32 {
        let row: Vec<_> = (0..5)
            .map(|n| {
                let drive = mask & (1 << n) != 0;
                let h = ((n + 2) % 4 + 1) as f32 * 16.0 + if drive { 8.0 } else { 0.0 };
                (drive, h)
            })
            .collect();
        let mut expected = |e: &(bool, f32)| e.1;
        let old = thumbnail_row_max(&row, None, |e| e.0, &mut expected);
        assert_eq!(
            thumbnail_row_max(&row, Some(64.0), |e| e.0, &mut expected),
            old
        );
    }
    let row = [(false, 64.0), (false, 16.0), (true, 72.0)];
    let mut measured = Vec::new();
    let result = thumbnail_row_max(&row, Some(64.0), |e| e.0, &mut |e| {
        measured.push(e.1);
        e.1
    });
    assert_eq!(result, 72.0);
    assert_eq!(measured, [64.0, 72.0]);
}

#[test]
#[ignore = "controlled A/B of exact thumbnail row maxima with actual font widths"]
fn capped_thumbnail_rows_actual_font_ab() {
    let ctx = egui::Context::default();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        ctx.fonts_mut(|fonts| {
            let font = egui::FontId::proportional(13.0);
            for (kind, width) in [("short",120.0),("long",120.0),("long",32.0),("mixed",120.0),("unicode",120.0)] {
                let rows: Vec<_> = (0..200_000usize).map(|i| {
                    let drive = i % 4093 == 0;
                    let name = if drive { format!("Drive volume {} {}", "W".repeat(120), i) } else { match kind {
                        "long" => format!("{}_file_{i:07}.txt", "abcdefGHIJK_".repeat(8)),
                        "unicode" => format!("{}-{i:07}.png", "\u{ac00}\u{b098}\u{03a3}\u{1f680}".repeat(20)),
                        "mixed" if i % 3 == 0 => format!("{}-{i:07}.png", "\u{ac00}\u{b098}\u{1f680}".repeat(20)),
                        _ => format!("file{i:07}.txt"),
                    }};
                    (name, drive)
                }).collect();
                let mut samples = [Vec::new(),Vec::new()];
                let mut gated = false;
                for round in 0..7 {
                    let mut expected = None;
                    for mode in if round % 2 == 0 { [0,1] } else { [1,0] } {
                        let mut memo = ThumbnailGlyphMemo::new();
                        let start = Instant::now();
                        let table = should_prime_ascii(&rows, |e| e.0.as_str()).then(|| ascii_width_table(|c| fonts.glyph_width(&font,c)));
                        let mut measure = |e: &(String,bool)| memo.caption_height_with_table(table.as_ref(), &e.0, width,4,2.0,14.0,e.1,|c| fonts.glyph_width(&font,c));
                        let cap = (mode == 1 && should_short_circuit_rows(&rows,5,64.0,|e| e.1,&mut measure)).then_some(64.0);
                        if mode == 1 { gated = cap.is_some(); }
                        let heights: Vec<_> = rows.chunks(5).map(|row| thumbnail_row_max(row,cap,|e|e.1,&mut measure)).collect();
                        if round > 0 { samples[mode].push(start.elapsed().as_secs_f64()*1000.0); }
                        if let Some(ref old) = expected { assert_eq!(old,&heights); } else { expected = Some(heights); }
                    }
                }
                samples.iter_mut().for_each(|s|s.sort_by(f64::total_cmp));
                let (a,b) = (samples[0][3],samples[1][3]);
                println!("THUMB_CAPPED_AB kind={kind} width={width} gated={gated} old_ms={a:.3} new_ms={b:.3} improvement_pct={:.2}",100.0*(a-b)/a);
            }
        });
    });
}

#[test]
fn direct_ascii_thumbnail_height_matches_existing_wrap() {
    for text in [
        "",
        "abc",
        "W W-WW.txt",
        "\0\t",
        "file-123456789.txt",
        "\u{ac00}a\u{1f680}.txt",
        "a\u{0301}b",
    ] {
        for width in [-1.0, 0.0, 3.0, 11.2, 32.0, 120.0, f32::NAN] {
            for max in [0, 1, 2, 4] {
                for drive in [false, true] {
                    let measure = |c: char| {
                        if c == ' ' {
                            0.0
                        } else {
                            1.0 + (c as u32 % 7) as f32 * 0.9
                        }
                    };
                    let mut old = ThumbnailGlyphMemo::new();
                    let mut new = ThumbnailGlyphMemo::new();
                    let expected =
                        thumbnail_text_height(text, width, max, 2.0, 14.0, drive, &mut |c| {
                            old.width(c, measure)
                        });
                    assert_eq!(
                        new.caption_height(text, width, max, 2.0, 14.0, drive, measure),
                        expected
                    );
                }
            }
        }
    }
}

#[test]
#[ignore = "explicit same-font thumbnail ASCII wrapping A/B"]
fn direct_ascii_thumbnail_height_ab() {
    let ctx = egui::Context::default();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        ctx.fonts_mut(|fonts| {
            let font = egui::FontId::proportional(13.0);
            for mixed in [false, true] {
                let names: Vec<_> = (0..100_000usize)
                    .map(|i| {
                        if mixed && i % 3 == 0 {
                            format!("\u{ac00}\u{b098}\u{03a3}-{i:07}-\u{1f680}.png")
                        } else {
                            format!("file{i:07}.txt")
                        }
                    })
                    .collect();
                let mut samples = [Vec::new(), Vec::new()];
                for round in 0..5 {
                    let mut expected = None;
                    for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                        let mut memo = ThumbnailGlyphMemo::new();
                        let t = Instant::now();
                        let heights: Vec<_> = names
                            .iter()
                            .map(|s| {
                                if mode == 1 {
                                    memo.caption_height(s, 120.0, 4, 2.0, 14.0, false, |c| {
                                        fonts.glyph_width(&font, c)
                                    })
                                } else {
                                    thumbnail_text_height(s, 120.0, 4, 2.0, 14.0, false, &mut |c| {
                                        memo.width(c, |c| fonts.glyph_width(&font, c))
                                    })
                                }
                            })
                            .collect();
                        samples[mode].push(t.elapsed().as_secs_f64() * 1000.0);
                        if let Some(previous) = expected.take() {
                            assert_eq!(heights, previous);
                        } else {
                            expected = Some(heights);
                        }
                    }
                }
                samples.iter_mut().for_each(|s| s.sort_by(f64::total_cmp));
                eprintln!(
                    "THUMB_ASCII_AB mixed={mixed} old_ms={:.3} new_ms={:.3} samples={samples:?}",
                    samples[0][2], samples[1][2]
                );
            }
        });
    });
}

#[test]
#[ignore = "explicit controlled thumbnail glyph-cache A/B using egui font widths"]
fn thumbnail_glyph_memo_ab() {
    let ctx = egui::Context::default();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
            ctx.fonts_mut(|fonts| {
                let font = egui::FontId::proportional(13.0);
                for mixed in [false, true] {
                    let names: Vec<_> = (0..100_000usize).map(|i| {
                        if mixed && i % 3 == 0 {
                            format!("\u{ac00}\u{b098}\u{03a3}-{i:07}-\u{1f680}.png")
                        } else { format!("file{i:07}.txt") }
                    }).collect();
                    let mut results = [Vec::new(), Vec::new()];
                    let mut samples = [Vec::new(), Vec::new()];
                    for round in 0..5 {
                        for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                            let mut old = HashMap::<char, f32>::new();
                            let mut new = ThumbnailGlyphMemo::new();
                            let t = Instant::now();
                            let mut glyph = |c| {
                                if mode == 1 { return new.width(c, |c| fonts.glyph_width(&font, c)); }
                                if let Some(&w) = old.get(&c) { return w; }
                                let w = fonts.glyph_width(&font, c);
                                if old.len() < 4096 { old.insert(c, w); }
                                w
                            };
                            let heights: Vec<_> = names.iter().map(|name| thumbnail_text_height(name, 120.0, 4, 2.0, 14.0, false, &mut glyph)).collect();
                            samples[mode].push(t.elapsed().as_secs_f64() * 1000.0);
                            results[mode] = heights;
                        }
                        assert_eq!(results[0], results[1]);
                    }
                    samples.iter_mut().for_each(|s| s.sort_by(f64::total_cmp));
                    eprintln!("THUMB_GLYPH_AB mixed={mixed} count={} old_ms={:.3} new_ms={:.3} samples={samples:?}", names.len(), samples[0][2], samples[1][2]);
                }
            });
        });
}

#[test]
#[ignore = "explicit thumbnail layout microbenchmark"]
fn batch560_thumbnail_layout_benchmark() {
    let names: Vec<_> = (0..40_000)
        .map(|i| {
            format!(
                "file-{i:06}-{}{}.png",
                "\u{ac00}\u{b098}".repeat(i % 8),
                "example".repeat(i % 5)
            )
        })
        .collect();
    let mut old = Vec::new();
    let mut new = Vec::new();
    for round in 0..5 {
        for optimized in [round % 2 == 0, round % 2 != 0] {
            let started = Instant::now();
            let mut sum = 0.0;
            for name in &names {
                sum += if optimized {
                    thumbnail_text_height(name, 120.0, 4, 2.0, 14.0, false, &mut glyph)
                } else {
                    legacy_thumbnail_height(name, 120.0, 4, 2.0, 14.0, false, &mut glyph)
                };
            }
            std::hint::black_box(sum);
            if optimized {
                new.push(started.elapsed().as_secs_f64() * 1000.0)
            } else {
                old.push(started.elapsed().as_secs_f64() * 1000.0)
            }
        }
    }
    old.sort_by(f64::total_cmp);
    new.sort_by(f64::total_cmp);
    eprintln!(
        "BATCH560_THUMB 40k legacy_ms={:.3} streaming_ms={:.3}",
        old[2], new[2]
    );
}

#[test]
fn thumbnail_height_follows_getthumbnailtextheight() {
    // Line count × (line height + 2), up to 4 lines, plus 8 for a drive item.
    assert_eq!(
        thumbnail_text_height("ab", 35.0, 4, 2.0, 15.0, false, &mut glyph),
        17.0
    );
    assert_eq!(
        thumbnail_text_height("abcdefg", 35.0, 4, 2.0, 15.0, false, &mut glyph),
        51.0
    );
    assert_eq!(
        thumbnail_text_height("abcdefghijklmnop", 35.0, 4, 2.0, 15.0, false, &mut glyph),
        68.0
    );
    assert_eq!(
        thumbnail_text_height("ab", 35.0, 4, 2.0, 15.0, true, &mut glyph),
        25.0
    );
}

#[test]
fn captions_narrower_than_one_glyph_still_end() {
    // The cell (8px) is narrower than a glyph (10px): previously the height calculation never terminated and the name appeared as blank lines.
    assert_eq!(
        thumbnail_text_height("abcdefg", 8.0, 4, 2.0, 15.0, false, &mut glyph),
        68.0
    );
    assert_eq!(
        thumbnail_lines("abcdefg", 8.0, 4, &mut glyph),
        ["a", "b", "c", "d"]
    );
    // If there is no room to append "..." on the fourth line, only the fitting characters remain (previously that line was dropped).
    assert_eq!(
        thumbnail_lines("abcdefghij", 12.0, 4, &mut glyph),
        ["a", "b", "c", "d"]
    );
}
