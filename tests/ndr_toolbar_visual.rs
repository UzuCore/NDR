//! Guard the two user-reported visual defects independently of egui layout.
use std::path::PathBuf;

fn tile(id: u8, index: usize) -> Vec<[u8; 4]> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Resources/Skins/toolbar-sets");
    let path = dir.join(format!("{id:02}.png"));
    let file = std::fs::File::open(&path).unwrap();
    let mut reader = png::Decoder::new(std::io::BufReader::new(file))
        .read_info()
        .unwrap();
    let mut bytes = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut bytes).unwrap();
    assert_eq!(
        (info.width, info.height, info.color_type),
        (352, 32, png::ColorType::Rgba)
    );
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
    let mut pixels = Vec::with_capacity(1024);
    for y in 0..32 {
        for x in 0..32 {
            let at = (y * 352 + index * 32 + x) * 4;
            pixels.push(bytes[at..at + 4].try_into().unwrap());
        }
    }
    pixels
}

fn visible_y(pixels: &[[u8; 4]]) -> (usize, usize) {
    let mut min = 32;
    let mut max = 0;
    for (i, p) in pixels.iter().enumerate() {
        if p[3] >= 160 {
            min = min.min(i / 32);
            max = max.max(i / 32 + 1);
        }
    }
    assert!(min < max);
    (min, max)
}

#[test]
fn blueprint_chevrons_share_the_visible_vertical_center() {
    let left = tile(28, 0);
    let right = tile(28, 1);
    let (a, b) = visible_y(&left);
    let (c, d) = visible_y(&right);
    assert_eq!(
        (a + b, c + d),
        (32, 32),
        "actual stroke centers, not faint edge noise"
    );
    for p in [&left, &right] {
        for (i, rgba) in p.iter().enumerate() {
            let (x, y) = (i % 32, i / 32);
            if !(3..29).contains(&x) || !(3..29).contains(&y) {
                assert_eq!(rgba[3], 0);
            }
        }
    }
}

fn accent_hue(pixels: &[[u8; 4]]) -> f64 {
    let mut hue_sum = 0.0;
    let mut weight = 0.0;
    for &[r, g, b, a] in pixels {
        if a < 128 {
            continue;
        }
        let (r, g, b) = (f64::from(r), f64::from(g), f64::from(b));
        let high = r.max(g).max(b);
        let low = r.min(g).min(b);
        let delta = high - low;
        if high == 0.0 || delta / high < 0.35 {
            continue;
        }
        let h = if high == r {
            (g - b) / delta
        } else if high == g {
            (b - r) / delta + 2.0
        } else {
            (r - g) / delta + 4.0
        };
        hue_sum += (h * 60.0).rem_euclid(360.0) * f64::from(a);
        weight += f64::from(a);
    }
    assert!(weight > 0.0);
    hue_sum / weight
}

#[test]
fn rounded_music_is_pink_and_video_is_blue() {
    let music = tile(5, 5);
    let video = tile(5, 6);
    let (m, v) = (accent_hue(&music), accent_hue(&video));
    assert!((300.0..=350.0).contains(&m), "music hue {m}");
    assert!((190.0..=240.0).contains(&v), "video hue {v}");
    let gap = (m - v).abs();
    assert!(
        gap.min(360.0 - gap) >= 45.0,
        "music and video are too similar: {m}/{v}"
    );
    let highlights = music
        .iter()
        .filter(|&&[r, g, b, a]| a >= 200 && r >= 220 && g >= 220 && b >= 220)
        .count();
    assert!(highlights > 20, "white musical note must remain visible");
}

#[test]
fn full_redraws_have_explicit_provenance_and_no_partial_corrections() {
    use sha2::{Digest, Sha256};
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Resources/Skins/toolbar-sets");
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    for (display, source) in [(5, 4), (28, 28)] {
        let r = &manifest["sets"][display - 1];
        assert_eq!(r["id"], display);
        assert_eq!(r["source_id"], source);
        assert_eq!(r["redraw_id"], display);
        assert_eq!(
            r["source_asset"],
            format!("redraw-05-28/{display:02}/{display:02}-dark.png")
        );
        assert!(r.get("corrections").is_none());
        assert_eq!(
            r["sha256"],
            format!(
                "{:x}",
                Sha256::digest(std::fs::read(dir.join(format!("{display:02}.png"))).unwrap())
            )
        );
        assert_eq!(r["icons"].as_array().unwrap().len(), 11);
    }
}
