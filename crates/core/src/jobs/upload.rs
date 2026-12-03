/// R2 multipart parts must all share one size except the last, and be at least 5 MiB.
/// Six MiB keeps four parallel transfers well inside one isolate's memory.
pub const PART_BYTES: usize = 6 * 1024 * 1024;

/// Regroups a byte stream of any chunk sizes into equal multipart parts.
pub struct PartBuffer {
    part: usize,
    pending: Vec<u8>,
}

impl PartBuffer {
    pub fn new(part: usize) -> Self {
        Self {
            part,
            pending: Vec::with_capacity(part),
        }
    }

    /// Append a chunk and return every part it completed.
    pub fn push(&mut self, mut chunk: &[u8]) -> Vec<Vec<u8>> {
        let mut full = Vec::new();
        while !chunk.is_empty() {
            let take = (self.part - self.pending.len()).min(chunk.len());
            self.pending.extend_from_slice(&chunk[..take]);
            chunk = &chunk[take..];
            if self.pending.len() == self.part {
                full.push(std::mem::replace(
                    &mut self.pending,
                    Vec::with_capacity(self.part),
                ));
            }
        }
        full
    }

    /// The final, possibly short or empty, part.
    pub fn finish(self) -> Vec<u8> {
        self.pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_regroup_into_equal_parts_and_a_tail() {
        let mut buffer = PartBuffer::new(4);
        assert!(buffer.push(b"ab").is_empty());
        assert_eq!(
            buffer.push(b"cdefghij"),
            vec![b"abcd".to_vec(), b"efgh".to_vec()]
        );
        assert_eq!(buffer.push(b"kl"), vec![b"ijkl".to_vec()]);
        assert!(buffer.push(b"").is_empty());
        assert_eq!(buffer.push(b"m"), Vec::<Vec<u8>>::new());
        assert_eq!(buffer.finish(), b"m".to_vec());
    }
}
