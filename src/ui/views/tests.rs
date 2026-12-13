use super::*;

#[test]
fn pane_tree_selection_follows_the_captured_original() {
    let highlight = (0, 0x78, 0xD4);
    // Focused on black: fill 001C33 (24 %) and a 0078D4 border, text 0xFEFEFE (pixels measured in the running original).
    assert_eq!(
        tree_selection_colors(Color32::BLACK, Color32::from_gray(0xC0), highlight, true),
        (
            Some((
                Color32::from_rgb(0, 0x1D, 0x33),
                Color32::from_rgb(0, 0x78, 0xD4)
            )),
            Color32::from_gray(0xFE)
        )
    );
    // Not focused: no box, white text.
    assert_eq!(
        tree_selection_colors(Color32::BLACK, Color32::from_gray(0xC0), highlight, false),
        (None, Color32::WHITE)
    );
    // Other backgrounds keep the tree font color.
    assert_eq!(
        tree_selection_colors(Color32::WHITE, Color32::from_rgb(1, 2, 3), highlight, false).1,
        Color32::from_rgb(1, 2, 3)
    );
    // The old black-on-black open arrow is intentionally superseded.
    assert!(tree_glyph_color(Color32::BLACK, false).r() >= 200);
    assert!(tree_glyph_color(Color32::BLACK, true).r() >= 230);
}

#[test]
fn batch906_tree_scroll_and_both_chevrons_follow_actual_background() {
    let luminance = |c: Color32| {
        let linear = |v: u8| {
            let v = f32::from(v) / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(c.r()) + 0.7152 * linear(c.g()) + 0.0722 * linear(c.b())
    };
    for bg in (0..=255).map(Color32::from_gray).chain([
        Color32::from_rgb(22, 27, 34),
        Color32::from_rgb(240, 244, 245),
        Color32::from_rgb(20, 80, 120),
    ]) {
        let (track, thumb, edge) = tree_scroll_colors(bg);
        assert_ne!(track, thumb);
        assert_ne!(track, edge);
        if bg.r() < 60 && bg.g() < 60 && bg.b() < 60 {
            assert!(track.r() < 80 && track.g() < 80 && track.b() < 80);
        }
        for open in [false, true] {
            let a = luminance(bg);
            let b = luminance(tree_glyph_color(bg, open));
            assert!(
                (a.max(b) + 0.05) / (a.min(b) + 0.05) >= 3.0,
                "{bg:?} {open}"
            );
        }
    }
}

#[test]
fn batch907_tree_reveal_preserves_fractional_scroll_and_only_moves_at_edge() {
    assert_eq!(tree_reveal_axis(123.5, 100.0, 140.0, 18.0), 123.5);
    assert_eq!(tree_reveal_axis(123.5, 100.0, 120.0, 18.0), 120.0);
    assert_eq!(tree_reveal_axis(123.5, 100.0, 216.0, 18.0), 134.0);
    assert_eq!(tree_reveal_axis(31.0, 200.0, 60.0, 42.0), 31.0);
    assert_eq!(tree_reveal_axis(0.0, 30.0, 90.0, 42.0), 90.0);
}
