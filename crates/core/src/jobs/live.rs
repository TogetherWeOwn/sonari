use std::ops::Range;

use serde::{Deserialize, Serialize};

use super::Job;

pub const PIECE_BYTES: u64 = 1024 * 1024;
const _: () = assert!((super::PART_BYTES as u64).is_multiple_of(PIECE_BYTES));
pub const LIVE_STALL_MS: u64 = 25_000;
pub const LIVE_JOBS_IN_FLIGHT_LIMIT: usize = 4;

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

    pub fn parse(body: &[u8]) -> Option<Self> {
        let manifest: Self = serde_json::from_slice(body).ok()?;
        (manifest.size > 0 && manifest.piece_bytes == PIECE_BYTES).then_some(manifest)
    }
}

/// Each retry has its own pieces. It can copy stored audio instead of writing any, and those of the
/// run before it would then look like its own.
fn live_prefix(job: &Job, track: usize) -> String {
    match job.retry_started_at {
        None => format!("tmp/live/{}/{track}", job.id),
        Some(run) => format!("tmp/live/{}/{run}/{track}", job.id),
    }
}

pub fn manifest_key(job: &Job, track: usize) -> String {
    format!("{}/manifest", live_prefix(job, track))
}

pub fn piece_key(job: &Job, track: usize, index: u64) -> String {
    format!("{}/{index:06}", live_prefix(job, track))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PieceSpan {
    pub index: u64,
    pub within: Option<Range<u64>>,
}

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
