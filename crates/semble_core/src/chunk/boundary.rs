//! Byte boundaries used while partitioning source files into retrievable chunks.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChunkBoundary {
    pub start: usize,
    pub end: usize,
}

/// Merges neighbours while their summed `length` fits `desired`; gaps between boundaries do not
/// count, matching upstream semble.
pub(crate) fn merge_adjacent(
    boundaries: Vec<ChunkBoundary>,
    desired: usize,
    length: impl Fn(&ChunkBoundary) -> usize,
) -> Vec<ChunkBoundary> {
    let mut input = boundaries.into_iter();
    let Some(mut current) = input.next() else {
        return Vec::new();
    };
    let mut current_length = length(&current);
    let mut output = Vec::new();
    for next in input {
        let next_length = length(&next);
        if current_length + next_length > desired {
            output.push(current);
            current = next;
            current_length = next_length;
        } else {
            current.end = next.end;
            current_length += next_length;
        }
    }
    output.push(current);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merging_sums_lengths_and_ignores_gaps() {
        let boundary = |start, end| ChunkBoundary { start, end };
        let length = |b: &ChunkBoundary| b.end - b.start;
        let merged = merge_adjacent(vec![boundary(0, 400), boundary(500, 850)], 750, length);
        assert_eq!(merged, [boundary(0, 850)]);
        let split = merge_adjacent(vec![boundary(0, 400), boundary(400, 751)], 750, length);
        assert_eq!(split.len(), 2);
    }
}
