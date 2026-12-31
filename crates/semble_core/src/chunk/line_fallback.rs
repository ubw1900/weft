//! Language-agnostic chunking for unsupported or unparsable source files.

use super::{ChunkBoundary, boundary::merge_adjacent};

pub fn line_boundaries(source: &str, desired: usize) -> Vec<ChunkBoundary> {
    if source.trim().is_empty() {
        return Vec::new();
    }
    let mut offset = 0;
    let boundaries = source
        .split_inclusive('\n')
        .map(|line| {
            let start = offset;
            offset += line.len();
            ChunkBoundary { start, end: offset }
        })
        .collect();
    // Upstream measures line chunks in characters.
    merge_adjacent(boundaries, desired, |line| {
        source[line.start..line.end].chars().count()
    })
}
