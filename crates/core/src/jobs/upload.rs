/// R2 multipart parts must all share one size except the last, and be at least 5 MiB.
/// Six MiB keeps four parallel transfers well inside one isolate's memory.
pub const PART_BYTES: usize = 6 * 1024 * 1024;

/// R2 computes the multipart ETag from the concatenated binary checksums of the parts.
pub fn multipart_etag(parts: impl Iterator<Item = String>) -> Option<String> {
    let mut digest = md5::Context::new();
    let mut count = 0;
    for etag in parts {
        let hex = etag.as_bytes();
        if hex.len() != 32 || !hex.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        let mut part = [0; 16];
        for (byte, digits) in part.iter_mut().zip(hex.as_chunks::<2>().0) {
            let high = char::from(digits[0]).to_digit(16)?;
            let low = char::from(digits[1]).to_digit(16)?;
            *byte = ((high << 4) | low) as u8;
        }
        digest.consume(part);
        count += 1;
    }
    Some(format!("{:x}-{count}", digest.finalize()))
}

pub fn object_checksum(body: &[u8]) -> [u8; 16] {
    md5::compute(body).0
}

/// The content MD5 behind a single-part R2 ETag. Multipart ETags (`<hex>-<parts>`) have none.
pub fn single_part_md5(etag: &str) -> Option<[u8; 16]> {
    let hex = etag.trim_matches('"').as_bytes();
    if hex.len() != 32 || !hex.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut md5 = [0u8; 16];
    let (pairs, _) = hex.as_chunks::<2>();
    for (byte, pair) in md5.iter_mut().zip(pairs) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(md5)
}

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
    #[test]
    fn single_part_etags_yield_their_md5() {
        let md5 = super::object_checksum(b"audio");
        let etag: String = md5.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(super::single_part_md5(&etag), Some(md5));
        assert_eq!(super::single_part_md5(&format!("\"{etag}\"")), Some(md5));
        assert_eq!(super::single_part_md5(&format!("{etag}-5")), None);
        assert_eq!(
            super::single_part_md5("7044951843e40173e1c8dd61b91bb7f2-5"),
            None
        );
        assert_eq!(super::single_part_md5(&"z".repeat(32)), None);
        assert_eq!(super::single_part_md5(""), None);
        assert_eq!(super::single_part_md5(&"+a".repeat(16)), None);
    }

    use super::*;

    #[test]
    fn multipart_checksum_matches_r2_etag() {
        let parts = [
            "bce6bf66aeb76c7040fdd5f4eccb78e6",
            "8165449fc15bbf43d3b674595cbcc406",
        ];
        let etag = |parts: &[&str]| multipart_etag(parts.iter().map(|part| (*part).to_owned()));
        assert_eq!(
            etag(&parts).as_deref(),
            Some("f77dc0eecdebcd774a2a22cb393ad2ff-2")
        );
        assert_ne!(etag(&parts), etag(&[parts[1], parts[0]]));
        assert_eq!(etag(&["broken"]), None);
    }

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
