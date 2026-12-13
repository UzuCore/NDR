//! Small, evenly spaced probes of immutable list snapshots.

pub(super) fn probe_indices(len: usize) -> impl Iterator<Item = usize> {
    let count = len.min(128);
    let last = len.saturating_sub(1);
    let denominator = count.saturating_sub(1).max(1);
    (0..count).map(move |i| i * (last / denominator) + i * (last % denominator) / denominator)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_include_endpoints_and_are_unique_even_at_maximum_size() {
        assert_eq!(probe_indices(0).count(), 0);
        for len in [1, 2, 127, 128, 129, 16_384, 1_000_000, usize::MAX] {
            let indices: Vec<_> = probe_indices(len).collect();
            assert_eq!(indices.len(), len.min(128));
            assert_eq!(indices[0], 0);
            assert_eq!(*indices.last().unwrap(), len - 1);
            assert!(indices.windows(2).all(|pair| pair[0] < pair[1]));
            if len >= 128 && len <= 1_000_000 {
                assert_eq!(
                    indices,
                    (0..128).map(|i| i * (len - 1) / 127).collect::<Vec<_>>()
                );
            }
        }
    }
}
