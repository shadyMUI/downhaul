//! Split a file size into byte ranges.
//!
//! The ranges are inclusive on both ends (`start ..= end`) because that is what
//! the HTTP `Range` header uses.

use crate::model::ChunkState;

/// Split `total` bytes into at most `parts` ranges.
///
/// Rules:
/// - a zero byte file gives no range at all;
/// - the number of ranges never exceeds the number of bytes;
/// - the remainder of a non divisible split goes to the first ranges, so the
///   ranges stay balanced and cover every byte exactly once.
pub fn split_chunks(total: u64, parts: usize) -> Vec<ChunkState> {
    if total == 0 {
        return Vec::new();
    }
    let parts = parts.max(1).min(total as usize);
    let base = total / parts as u64;
    let remainder = total % parts as u64;

    let mut out = Vec::with_capacity(parts);
    let mut start = 0u64;
    for i in 0..parts {
        let size = base + u64::from((i as u64) < remainder);
        out.push(ChunkState {
            index: i as u32,
            start,
            end: start + size - 1,
            downloaded: 0,
        });
        start += size;
    }
    debug_assert_eq!(start, total);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn as_tuples(chunks: &[ChunkState]) -> Vec<(u64, u64)> {
        chunks.iter().map(|c| (c.start, c.end)).collect()
    }

    #[test]
    fn even_split_covers_every_byte() {
        let chunks = split_chunks(800, 8);
        assert_eq!(chunks.len(), 8);
        for (i, c) in chunks.iter().enumerate() {
            assert_eq!(c.index, i as u32);
            assert_eq!(c.len(), 100);
            assert_eq!(c.downloaded, 0);
        }
        assert_eq!(as_tuples(&chunks).first().copied(), Some((0, 99)));
        assert_eq!(as_tuples(&chunks).last().copied(), Some((700, 799)));
        assert_eq!(chunks.iter().map(|c| c.len()).sum::<u64>(), 800);
    }

    #[test]
    fn non_divisible_size_puts_remainder_first() {
        let chunks = split_chunks(100, 8);
        assert_eq!(chunks.len(), 8);
        let sizes: Vec<u64> = chunks.iter().map(|c| c.len()).collect();
        assert_eq!(sizes, vec![13, 13, 13, 13, 12, 12, 12, 12]);
        assert_eq!(sizes.iter().sum::<u64>(), 100);
        // Every range starts right after the previous one.
        for pair in chunks.windows(2) {
            assert_eq!(pair[0].end + 1, pair[1].start);
        }
    }

    #[test]
    fn small_file_never_has_more_parts_than_bytes() {
        let chunks = split_chunks(3, 8);
        assert_eq!(chunks.len(), 3);
        assert_eq!(as_tuples(&chunks), vec![(0, 0), (1, 1), (2, 2)]);
    }

    #[test]
    fn single_byte_file() {
        let chunks = split_chunks(1, 8);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].start, 0);
        assert_eq!(chunks[0].end, 0);
        assert_eq!(chunks[0].len(), 1);
    }

    #[test]
    fn zero_byte_file_gives_no_range() {
        assert!(split_chunks(0, 8).is_empty());
    }

    #[test]
    fn zero_parts_is_treated_as_one() {
        let chunks = split_chunks(50, 0);
        assert_eq!(chunks.len(), 1);
        assert_eq!(as_tuples(&chunks), vec![(0, 49)]);
    }

    #[test]
    fn one_part_is_the_whole_file() {
        let chunks = split_chunks(1024, 1);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 1024);
        assert!(!chunks[0].is_complete());
    }

    #[test]
    fn huge_size_does_not_overflow_end() {
        let total = u64::MAX - 1;
        let chunks = split_chunks(total, 8);
        assert_eq!(chunks.len(), 8);
        assert_eq!(chunks.last().unwrap().end, total - 1);
        assert_eq!(chunks.iter().map(|c| c.len()).sum::<u64>(), total);
    }
}
