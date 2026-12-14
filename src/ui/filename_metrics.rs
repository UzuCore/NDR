//! Font identity and exact or bounded filename width measurements.
use super::*;

/// The egui family name can stay identical when its underlying font data
/// or locale fallback changes. Include the actual installed font identity
/// and DPI, not just the family and nominal size.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct GlyphMetricsKey {
    font: egui::FontId,
    face: String,
    installed: Option<String>,
    style: u8,
    scale_bits: u32,
}

pub(super) type FilenameWidthCache = ((u64, GlyphMetricsKey), FilenameWidth);

/// A bounded probe can prove the grouped-Auto clamp is saturated without
/// knowing the true maximum. Never reuse such a lower bound as the exact
/// maximum for Names or for another, higher limit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct FilenameWidth {
    width: f32,
    exact: bool,
}

impl FilenameWidth {
    fn resolve(self, ceiling: f32) -> Option<f32> {
        (self.exact || self.width >= ceiling).then_some(self.width.min(ceiling))
    }
}

fn measure_filename_width<T>(
    rows: &[T],
    ceiling: f32,
    may_saturate: impl Fn(&T) -> bool,
    mut measure: impl FnMut(&T) -> f32,
) -> FilenameWidth {
    // A saturated clamp is an exact answer for the caller. The sample
    // is only a shortcut: an unsampled row can prove the same bound
    // during the fallback walk. Never measure the remaining names just
    // to obtain an exact maximum that this caller cannot use.
    if ceiling.is_finite() && rows.len() >= 16_384 {
        for index in super::row_sampling::probe_indices(rows.len()) {
            // Length is only a cheap probe filter, never a width estimate.
            // Short filenames need no additional font layouts.
            if !may_saturate(&rows[index]) {
                continue;
            }
            let width = measure(&rows[index]);
            if width >= ceiling {
                return FilenameWidth {
                    width,
                    exact: false,
                };
            }
        }
        let mut width = 0.0f32;
        for row in rows {
            width = width.max(measure(row));
            if width >= ceiling {
                return FilenameWidth {
                    width,
                    exact: false,
                };
            }
        }
        return FilenameWidth { width, exact: true };
    }
    FilenameWidth {
        width: rows.iter().map(measure).fold(0.0f32, f32::max),
        exact: true,
    }
}

pub(super) fn name_grid_columns(available: f32, widest: f32, icons: bool) -> usize {
    let item = widest + 14.0 + if icons { 16.0 } else { 0.0 };
    ((available.max(1.0) / item.max(1.0)) as usize).clamp(1, 19)
}

/// The Names view needs the exact column count, not the unbounded maximum.
/// Above this ceiling even a larger filename still means one column.
/// Validate with the original floating point formula at the boundary.
pub(super) fn name_grid_width_ceiling(available: f32, icons: bool) -> f32 {
    let cap = (available.max(1.0) * 0.5 + 1.0 - 14.0 - if icons { 16.0 } else { 0.0 }).max(0.0);
    if cap.is_finite() && name_grid_columns(available, cap, icons) == 1 {
        cap
    } else {
        f32::INFINITY
    }
}

impl GlyphMetricsKey {
    pub(super) fn capture(app: &App, ui: &egui::Ui, font: &egui::FontId) -> Self {
        Self {
            font: font.clone(),
            face: app.settings.text("ListFont", "Segoe UI"),
            installed: app.list_font_name.clone(),
            style: app.list_font_style,
            scale_bits: ui.ctx().pixels_per_point().to_bits(),
        }
    }
}

impl App {
    /// A long Names or grouped Auto list used to lay out every filename on
    /// every repaint just to determine its column width. The same listing and
    /// font have identical widths regardless of pointer movement or scrolling.
    /// Cache this expensive measurement for both views, but invalidate it
    /// after sorting/refreshing and when the actual configured font changes.
    #[cfg(test)]
    pub(super) fn widest_pane_filename(
        &self,
        ui: &egui::Ui,
        index: usize,
        font: &egui::FontId,
    ) -> f32 {
        self.pane_filename_width_at_most(ui, index, font, f32::INFINITY)
    }

    pub(super) fn pane_filename_width_at_most(
        &self,
        ui: &egui::Ui,
        index: usize,
        font: &egui::FontId,
        ceiling: f32,
    ) -> f32 {
        let pane = &self.panes[index];
        let key = (
            pane.thumb_content_revision,
            GlyphMetricsKey::capture(self, ui, font),
        );
        let cache_id = egui::Id::new(("ndr-widest-pane-filename", index));
        if let Some(width) = ui
            .data(|data| data.get_temp::<FilenameWidthCache>(cache_id))
            .filter(|(cached, _)| cached == &key)
            .and_then(|(_, width)| width.resolve(ceiling))
        {
            return width;
        }
        let width = ui.fonts_mut(|fonts| {
            measure_filename_width(
                &pane.entries,
                ceiling,
                |entry| entry.name.len() >= 32 || ceiling < 250.0,
                |entry| {
                    fonts
                        .layout_no_wrap(entry.name.clone(), font.clone(), Color32::WHITE)
                        .size()
                        .x
                },
            )
        });
        ui.data_mut(|data| data.insert_temp(cache_id, (key, width)));
        width.width.min(ceiling)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_width_never_poison_exact_measurement_or_higher_ceiling() {
        let mut rows = vec![100.0; 20_000];
        rows[0] = 300.0;
        rows[10] = 500.0;
        let mut calls = 0;
        let capped = measure_filename_width(
            &rows,
            250.0,
            |_| true,
            |w| {
                calls += 1;
                *w
            },
        );
        assert_eq!(calls, 1);
        assert_eq!(capped.resolve(250.0), Some(250.0));
        assert_eq!(capped.resolve(350.0), None);
        assert_eq!(capped.resolve(f32::INFINITY), None);
        let full = measure_filename_width(&rows, f32::INFINITY, |_| true, |w| *w);
        assert_eq!(full.resolve(f32::INFINITY), Some(500.0));
        assert_eq!(full.resolve(250.0), Some(250.0));
        rows[0] = 100.0;
        let unsampled = measure_filename_width(&rows, 250.0, |_| true, |w| *w);
        assert_eq!(unsampled.resolve(250.0), Some(250.0));
        assert_eq!(unsampled.resolve(f32::INFINITY), None);
        rows[10] = 100.0;
        assert_eq!(
            measure_filename_width(&rows, 250.0, |_| false, |w| *w).resolve(f32::INFINITY),
            Some(100.0)
        );
        assert_eq!(
            measure_filename_width::<f32>(&[], 250.0, |_| true, |w| *w).resolve(250.0),
            Some(0.0)
        );
    }

    #[test]
    fn unsampled_saturation_stops_the_fallback_walk_and_names_columns_stay_exact() {
        let mut rows = vec![80.0; 100_000];
        rows[10] = 500.0;
        rows[90_000] = 1200.0;
        let mut calls = 0;
        let cap = measure_filename_width(
            &rows,
            250.0,
            |_| false,
            |w| {
                calls += 1;
                *w
            },
        );
        assert_eq!(calls, 11);
        assert_eq!(cap.resolve(250.0), Some(250.0));
        assert_eq!(cap.resolve(700.0), None);
        assert_eq!(
            measure_filename_width(&rows, f32::INFINITY, |_| false, |w| *w).resolve(f32::INFINITY),
            Some(1200.0)
        );
        for icons in [false, true] {
            for available in (1..=4000).map(|i| i as f32 / 2.0) {
                let ceiling = name_grid_width_ceiling(available, icons);
                let edge = (available / 2.0 - 14.0 - if icons { 16.0 } else { 0.0 }).max(0.0);
                for width in [
                    0.0,
                    edge.next_down().max(0.0),
                    edge,
                    edge.next_up(),
                    ceiling,
                    ceiling.next_up(),
                    100_000.0,
                ] {
                    assert_eq!(
                        name_grid_columns(available, width, icons),
                        name_grid_columns(available, width.min(ceiling), icons)
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "controlled actual-font A/B against previous sampled Auto and exact Names widths"]
    fn saturated_filename_layout_actual_font_ab() {
        for kind in [
            "auto_unsampled",
            "names_short_narrow",
            "names_wide",
            "auto_no_hit",
        ] {
            let names: Vec<_> = (0..100_000)
                .map(|i| {
                    if kind == "auto_unsampled" && i == 10 {
                        format!("{}_{}.txt", "W".repeat(80), i)
                    } else {
                        format!("file{i:07}.txt")
                    }
                })
                .collect();
            let is_auto = kind.starts_with("auto");
            let available = if kind == "names_short_narrow" {
                220.0
            } else {
                960.0
            };
            let ceiling = if is_auto {
                250.0
            } else {
                name_grid_width_ceiling(available, true)
            };
            let mut times = [Vec::new(), Vec::new()];
            for round in 0..5 {
                let mut expected = None;
                for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let ctx = egui::Context::default();
                    let _ = ctx.run(egui::RawInput::default(), |ctx| {
                        ctx.fonts_mut(|fonts| {
                            let font = egui::FontId::proportional(14.0);
                            let mut measure = |name: &String| {
                                fonts
                                    .layout_no_wrap(name.clone(), font.clone(), Color32::WHITE)
                                    .size()
                                    .x
                            };
                            let _ = measure(&"warmup".to_owned());
                            let t = Instant::now();
                            let width = if mode == 0 {
                                // Previous Auto sample then full fallback.
                                // Names previously always measured all rows.
                                let sampled = is_auto
                                    && super::super::row_sampling::probe_indices(names.len()).any(
                                        |i| names[i].len() >= 32 && measure(&names[i]) >= ceiling,
                                    );
                                if sampled {
                                    ceiling
                                } else {
                                    names.iter().map(&mut measure).fold(0.0f32, f32::max)
                                }
                            } else {
                                measure_filename_width(
                                    &names,
                                    ceiling,
                                    |name| name.len() >= 32 || ceiling < 250.0,
                                    &mut measure,
                                )
                                .width
                            };
                            let result = if is_auto {
                                width.min(ceiling).to_bits() as usize
                            } else {
                                name_grid_columns(available, width, true)
                            };
                            if round > 0 {
                                times[mode].push(t.elapsed().as_secs_f64() * 1000.0);
                            }
                            if let Some(old) = expected {
                                assert_eq!(old, result);
                            } else {
                                expected = Some(result);
                            }
                        });
                    });
                }
            }
            times.iter_mut().for_each(|t| t.sort_by(f64::total_cmp));
            let (a, b) = (times[0][2], times[1][2]);
            println!(
                "SATURATED_WIDTH_AB kind={kind} old_ms={a:.3} new_ms={b:.3} improvement_pct={:.2}",
                100.0 * (a - b) / a
            );
        }
    }

    #[test]
    #[ignore = "explicit cold egui filename width A/B"]
    fn bounded_filename_width_actual_font_ab() {
        for kind in [
            "long_first",
            "long_last",
            "mixed",
            "short_only",
            "unsampled_long",
        ] {
            let names: Vec<_> = (0..100_000usize)
                .map(|i| {
                    let long = match kind {
                        "long_first" => i == 0,
                        "long_last" => i == 99_999,
                        "mixed" => i % 19 == 3,
                        "unsampled_long" => i == 10,
                        _ => false,
                    };
                    if long {
                        format!("{}_file_{i:07}.txt", "WWabc".repeat(12))
                    } else {
                        format!("file{i:07}.txt")
                    }
                })
                .collect();
            let mut times = [Vec::new(), Vec::new()];
            for round in 0..5 {
                let mut expected = None;
                for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let ctx = egui::Context::default();
                    let _ = ctx.run(egui::RawInput::default(), |ctx| {
                        ctx.fonts_mut(|fonts| {
                            let font = egui::FontId::proportional(14.0);
                            let mut measure = |name: &String| {
                                fonts
                                    .layout_no_wrap(name.clone(), font.clone(), Color32::WHITE)
                                    .size()
                                    .x
                            };
                            let _ = measure(&"font warmup".to_owned());
                            let t = Instant::now();
                            let result = if mode == 0 {
                                names
                                    .iter()
                                    .map(&mut measure)
                                    .fold(0.0f32, f32::max)
                                    .min(250.0)
                            } else {
                                measure_filename_width(
                                    &names,
                                    250.0,
                                    |name| name.len() >= 32,
                                    measure,
                                )
                                .resolve(250.0)
                                .unwrap()
                            };
                            if round > 0 {
                                times[mode].push(t.elapsed().as_secs_f64() * 1000.0);
                            }
                            if let Some(old) = expected {
                                assert_eq!(old, result);
                            } else {
                                expected = Some(result);
                            }
                        });
                    });
                }
            }
            times.iter_mut().for_each(|t| t.sort_by(f64::total_cmp));
            let (old, new) = (times[0][2], times[1][2]);
            println!(
                "FILENAME_WIDTH_AB {kind} old_ms={old:.3} new_ms={new:.3} improvement_pct={:.2}",
                100.0 * (old - new) / old
            );
        }
    }
}
