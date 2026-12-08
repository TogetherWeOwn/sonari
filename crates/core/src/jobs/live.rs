//! Live tracks: the raw upstream bytes of one transfer are cut into fixed pieces as they arrive,
//! so a player can read the track while it downloads. Pieces are indexed by absolute offset, so a
//! resumed transfer continues the same sequence.

use std::ops::Range;

use serde::{Deserialize, Serialize};

/// Size of every piece except the last. A divisor of the transfer part size, so a resumed
/// transfer always restarts on a piece boundary.
pub const PIECE_BYTES: u64 = 1024 * 1024;
/// A reader gives up when no new piece has appeared for this long.
pub const LIVE_STALL_MS: u64 = 25_000;
/// Open live jobs one key may hold at once.
pub const LIVE_JOBS_IN_FLIGHT_LIMIT: usize = 2;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Manifest {
    pub size: u64,
    pub content_type: String,
    pub piece_bytes: u64,
}

impl Manifest {
    pub fn new(size: u64, format_id: u8) -> Self {
        Self {
            size,
            content_type: if format_id == 5 {
                "audio/mpeg"
            } else {
                "audio/flac"
            }
            .to_owned(),
            piece_bytes: PIECE_BYTES,
        }
    }

    /// A manifest this build can serve: a nonempty track cut into pieces of the known size.
    pub fn parse(body: &[u8]) -> Option<Self> {
        let manifest: Self = serde_json::from_slice(body).ok()?;
        (manifest.size > 0 && manifest.piece_bytes == PIECE_BYTES).then_some(manifest)
    }

    pub fn pieces(&self) -> u64 {
        self.size.div_ceil(PIECE_BYTES)
    }
}

pub fn live_prefix(job: &str, track: usize) -> String {
    format!("tmp/live/{job}/{track}")
}

pub fn manifest_key(job: &str, track: usize) -> String {
    format!("{}/manifest", live_prefix(job, track))
}

pub fn piece_key(job: &str, track: usize, index: u64) -> String {
    format!("{}/{index:06}", live_prefix(job, track))
}

/// The part of one piece that a byte range covers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PieceSpan {
    pub index: u64,
    /// Offsets inside the piece. `None` means the whole piece.
    pub within: Option<Range<u64>>,
}

/// The pieces, in order, that cover `bytes` of a track of `size` bytes.
pub fn piece_spans(bytes: Range<u64>, size: u64) -> impl Iterator<Item = PieceSpan> {
    let end = bytes.end.min(size);
    let first = bytes.start / PIECE_BYTES;
    let last = if bytes.start < end {
        end.div_ceil(PIECE_BYTES)
    } else {
        first
    };
    (first..last).map(move |index| {
        let piece = index * PIECE_BYTES..((index + 1) * PIECE_BYTES).min(size);
        let wanted = bytes.start.max(piece.start)..end.min(piece.end);
        PieceSpan {
            index,
            within: (wanted != piece).then(|| wanted.start - piece.start..wanted.end - piece.start),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_cover_exactly_the_requested_bytes() {
        let size = 2 * PIECE_BYTES + 10;
        let spans: Vec<_> = piece_spans(PIECE_BYTES - 5..2 * PIECE_BYTES + 3, size).collect();
        assert_eq!(
            spans,
            [
                PieceSpan {
                    index: 0,
                    within: Some(PIECE_BYTES - 5..PIECE_BYTES)
                },
                PieceSpan {
                    index: 1,
                    within: None
                },
                PieceSpan {
                    index: 2,
                    within: Some(0..3)
                },
            ]
        );
        let whole: Vec<_> = piece_spans(0..size, size).collect();
        assert_eq!(whole.len(), 3);
        assert!(whole.iter().all(|span| span.within.is_none()));
        assert_eq!(piece_spans(size..size, size).count(), 0);
    }

    #[test]
    fn manifests_must_match_this_piece_size() {
        let manifest = Manifest::new(3 * PIECE_BYTES, 27);
        let json = serde_json::to_vec(&manifest).unwrap();
        assert_eq!(Manifest::parse(&json), Some(manifest));
        assert_eq!(Manifest::new(1, 5).content_type, "audio/mpeg");
        assert_eq!(
            Manifest::parse(br#"{"size":9,"content_type":"audio/flac","piece_bytes":7}"#),
            None
        );
        assert_eq!(Manifest::parse(b"nope"), None);
    }
}
