//! Exact immutable tile coordinates with compact uniform-row storage.
//! Keep the original f32 accumulation, including rounding on large lists.

const COMPACT_ROWS: usize = 4096;
const BLOCK_ROWS: usize = 32;

enum Rows {
    Dense {
        heights: Vec<f32>,
        tops: Vec<f32>,
    },
    Uniform {
        height: f32,
        stride: f32,
        blocks: Vec<f32>,
    },
}

pub(super) struct TileGeometry {
    rows: Rows,
    len: usize,
    pub(super) content_height: f32,
}

impl TileGeometry {
    pub(super) fn from_heights(heights: Vec<f32>, spacing: f32) -> Self {
        if heights.len() >= COMPACT_ROWS
            && let Some(&height) = heights.first()
            && Self::can_compact(height, spacing)
            && heights.iter().all(|&h| h.to_bits() == height.to_bits())
        {
            let len = heights.len();
            drop(heights);
            return Self::uniform(len, height, spacing);
        }
        Self::dense(heights, spacing)
    }

    fn can_compact(height: f32, spacing: f32) -> bool {
        let stride = height + spacing;
        height.is_finite() && spacing.is_finite() && stride.is_finite() && stride >= 0.0
    }

    fn dense(heights: Vec<f32>, spacing: f32) -> Self {
        let len = heights.len();
        let mut tops = Vec::with_capacity(len);
        let mut next = 0.0;
        for height in &heights {
            tops.push(next);
            next += *height + spacing;
        }
        Self {
            rows: Rows::Dense { heights, tops },
            len,
            content_height: (next - spacing).max(0.0),
        }
    }

    pub(super) fn uniform(len: usize, height: f32, spacing: f32) -> Self {
        if len < COMPACT_ROWS || !Self::can_compact(height, spacing) {
            return Self::dense(vec![height; len], spacing);
        }
        let stride = height + spacing;
        let mut blocks = Vec::with_capacity(len.div_ceil(BLOCK_ROWS));
        let mut next = 0.0;
        for start in (0..len).step_by(BLOCK_ROWS) {
            blocks.push(next);
            // Multiplication by the row number is not equivalent to
            // repeated f32 additions above the exact-integer range.
            for _ in 0..BLOCK_ROWS.min(len - start) {
                next += stride;
            }
        }
        Self {
            rows: Rows::Uniform {
                height,
                stride,
                blocks,
            },
            len,
            content_height: (next - spacing).max(0.0),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn row(&self, index: usize) -> Option<(f32, f32)> {
        if index >= self.len {
            return None;
        }
        Some(match &self.rows {
            Rows::Dense { heights, tops } => (tops[index], heights[index]),
            Rows::Uniform {
                height,
                stride,
                blocks,
            } => {
                let mut top = blocks[index / BLOCK_ROWS];
                for _ in 0..index % BLOCK_ROWS {
                    top += *stride;
                }
                (top, *height)
            }
        })
    }

    pub(super) fn partition_point(&self, pred: impl Fn(f32) -> bool) -> usize {
        match &self.rows {
            Rows::Dense { tops, .. } => tops.partition_point(|&t| pred(t)),
            Rows::Uniform { stride, blocks, .. } => {
                // The previous block is the only one that can contain
                // the boundary. This also preserves repeated equal tops.
                let block = blocks.partition_point(|&t| pred(t)).saturating_sub(1);
                let start = block * BLOCK_ROWS;
                let end = start.saturating_add(BLOCK_ROWS).min(self.len);
                let mut top = blocks[block];
                for row in start..end {
                    if !pred(top) {
                        return row;
                    }
                    top += *stride;
                }
                end
            }
        }
    }

    #[cfg(test)]
    fn allocated_bytes(&self) -> usize {
        match &self.rows {
            Rows::Dense { heights, tops } => (heights.capacity() + tops.capacity()) * 4,
            Rows::Uniform { blocks, .. } => blocks.capacity() * 4,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_tile_geometry_preserves_exact_float_coordinates_and_boundaries() {
        for (len, h, spacing) in [
            (0, 26.0, 2.0),
            (31, 26.0, 2.0),
            (4096, 0.0, 0.0),
            (100_003, 148.1, 0.7),
            (1_000_003, 157.25, 0.0),
            (1_000_001, 540.0, 2.0),
        ] {
            let old = TileGeometry::dense(vec![h; len], spacing);
            let new = TileGeometry::uniform(len, h, spacing);
            assert_eq!(new.content_height.to_bits(), old.content_height.to_bits());
            for i in (0..len).step_by(17).chain([len.saturating_sub(1), len]) {
                assert_eq!(new.row(i), old.row(i));
                if let Some((top, _)) = old.row(i) {
                    for offset in [top - 0.5, top, top + 0.5] {
                        assert_eq!(
                            new.partition_point(|x| x <= offset),
                            old.partition_point(|x| x <= offset)
                        );
                        assert_eq!(
                            new.partition_point(|x| x < offset),
                            old.partition_point(|x| x < offset)
                        );
                    }
                }
            }
            if len >= COMPACT_ROWS {
                assert!(new.allocated_bytes() < old.allocated_bytes() / 50);
            }
        }
        let mut heights = vec![120.0; 5000];
        heights[4999] = 156.0;
        let mixed = TileGeometry::from_heights(heights.clone(), 0.0);
        let old = TileGeometry::dense(heights, 0.0);
        assert_eq!(mixed.row(4999), old.row(4999));
        assert_eq!(mixed.content_height, old.content_height);
        assert!(matches!(mixed.rows, Rows::Dense { .. }));
    }

    #[test]
    fn compact_tile_page_keys_match_dense_at_large_offsets() {
        use super::super::list_keys::thumbnail_page_target;
        let count: usize = 1_000_003;
        for columns in [1, 3, 7] {
            let rows: usize = count.div_ceil(columns);
            let dense = TileGeometry::dense(vec![153.75; rows], 0.25);
            let compact = TileGeometry::uniform(rows, 153.75, 0.25);
            for cursor in [0, columns, columns + 1, 128_005, 502_007, count - 1] {
                let top = dense.row(cursor / columns).unwrap().0;
                for offset in [0.0, (top - 300.0).max(0.0), top, top + 12.0] {
                    for down in [false, true] {
                        assert_eq!(
                            thumbnail_page_target(
                                &compact, columns, offset, 550.0, cursor, count, down
                            ),
                            thumbnail_page_target(
                                &dense, columns, offset, 550.0, cursor, count, down
                            )
                        );
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "controlled uniform large tile layout construction and access A/B"]
    fn compact_tile_geometry_actual_ab() {
        use std::time::Instant;
        let n = 1_000_003;
        let mut samples = [Vec::new(), Vec::new()];
        for round in 0..7 {
            for mode in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let t = Instant::now();
                let geometry = if mode == 0 {
                    TileGeometry::dense(vec![157.25; n], 0.0)
                } else {
                    TileGeometry::uniform(n, 157.25, 0.0)
                };
                let build = t.elapsed().as_secs_f64() * 1000.0;
                let t = Instant::now();
                let mut sum = 0.0;
                for i in 0..2000 {
                    let row = (i * 499) % n;
                    let (top, height) = geometry.row(row).unwrap();
                    sum += top + height;
                    std::hint::black_box(geometry.partition_point(|v| v <= top));
                }
                std::hint::black_box(sum);
                let query = t.elapsed().as_secs_f64() * 1000.0;
                if round > 0 {
                    samples[mode].push((build, query));
                }
                println!(
                    "TILE_GEOMETRY_AB mode={mode} round={round} build_ms={build:.3} query_ms={query:.3} bytes={}",
                    geometry.allocated_bytes()
                );
            }
        }
        for (i, s) in samples.iter_mut().enumerate() {
            s.sort_by(|a, b| a.0.total_cmp(&b.0));
            let build = s[3].0;
            s.sort_by(|a, b| a.1.total_cmp(&b.1));
            println!(
                "TILE_GEOMETRY_MEDIAN mode={i} build_ms={build:.3} query_ms={:.3}",
                s[3].1
            );
        }
    }
}
