//! FLAC: keep STREAMINFO and structural blocks, replace VORBIS_COMMENT, PICTURE and PADDING.
//!
//! Kept blocks are streamed straight through (last-block bit cleared); only STREAMINFO
//! (34 bytes) and small pieces of the old comment block are held in memory.

use super::{picture_size, Field, TagError, Tags};

const STREAMINFO: u8 = 0;
const PADDING: u8 = 1;
const VORBIS_COMMENT: u8 = 4;
const PICTURE: u8 = 6;
const INVALID: u8 = 127;
const STREAMINFO_LENGTH: usize = 34;
/// Metadata block lengths are 24-bit.
const MAX_BLOCK: usize = (1 << 24) - 1;
/// Old vendor strings longer than this are dropped.
const MAX_VENDOR: usize = 8 * 1024;
/// Old comment fields kept across a retag (speaker assignment is part of the audio layout).
const KEPT_FIELDS: [&str; 1] = ["WAVEFORMATEXTENSIBLE_CHANNEL_MASK="];
const MAX_KEPT_FIELD: usize = 256;

pub(super) struct Rewriter {
    comment: Vec<u8>,
    picture: Option<Vec<u8>>,
    state: State,
    /// Bytes of the magic, STREAMINFO or a block header read so far.
    pending: Vec<u8>,
    old: OldComment,
    seen_comment: bool,
}

enum State {
    Magic,
    StreamInfo,
    Header,
    Copy {
        remaining: usize,
        last: bool,
    },
    Skip {
        remaining: usize,
        last: bool,
    },
    Comment {
        remaining: usize,
        last: bool,
    },
    /// Reading the first two audio bytes, which must be a frame sync code.
    FrameSync,
    Audio,
}

impl Rewriter {
    pub(super) fn new(tags: &Tags) -> Self {
        Self {
            comment: comment_fields(tags),
            picture: tags.cover.as_ref().and_then(|cover| {
                let (width, height) = picture_size(&cover.data);
                let mut block = Vec::with_capacity(cover.data.len() + 64);
                block.extend(3u32.to_be_bytes());
                put(&mut block, cover.mime.as_bytes());
                put(&mut block, b"");
                block.extend(width.to_be_bytes());
                block.extend(height.to_be_bytes());
                block.extend(0u32.to_be_bytes());
                block.extend(0u32.to_be_bytes());
                put(&mut block, &cover.data);
                (block.len() <= MAX_BLOCK).then_some(block)
            }),
            state: State::Magic,
            pending: Vec::new(),
            old: OldComment::default(),
            seen_comment: false,
        }
    }

    /// True once STREAMINFO and the first frame's sync code have been read.
    pub(super) fn confirmed(&self) -> bool {
        matches!(self.state, State::Audio)
    }

    /// Like [`push`](Self::push) for an owned chunk. Audio frames pass through unchanged, so
    /// the chunk itself is the output and nothing is copied.
    pub(super) fn push_owned(&mut self, input: Vec<u8>) -> Result<Vec<u8>, TagError> {
        if matches!(self.state, State::Audio) {
            return Ok(input);
        }
        self.push(&input)
    }

    pub(super) fn push(&mut self, mut input: &[u8]) -> Result<Vec<u8>, TagError> {
        let mut out = Vec::new();
        while !input.is_empty() {
            match &mut self.state {
                State::Magic => {
                    if take(&mut self.pending, &mut input, 4) {
                        if self.pending != b"fLaC" {
                            return Err(TagError::InvalidFlac);
                        }
                        self.pending.clear();
                        self.state = State::StreamInfo;
                    }
                }
                State::StreamInfo => {
                    if take(&mut self.pending, &mut input, 4 + STREAMINFO_LENGTH) {
                        let block = std::mem::take(&mut self.pending);
                        let last = block[0] & 0x80 != 0;
                        if !valid_streaminfo(&block) {
                            return Err(TagError::InvalidFlac);
                        }
                        out.extend_from_slice(b"fLaC");
                        out.push(STREAMINFO);
                        out.extend_from_slice(&block[1..]);
                        self.end_block(last, &mut out)?;
                    }
                }
                State::Header => {
                    if take(&mut self.pending, &mut input, 4) {
                        let header = std::mem::take(&mut self.pending);
                        let kind = header[0] & 0x7F;
                        let last = header[0] & 0x80 != 0;
                        let remaining = usize::from(header[1]) << 16
                            | usize::from(header[2]) << 8
                            | usize::from(header[3]);
                        self.state = match kind {
                            INVALID | STREAMINFO => return Err(TagError::InvalidFlac),
                            PADDING | PICTURE => State::Skip { remaining, last },
                            VORBIS_COMMENT if !self.seen_comment => {
                                self.seen_comment = true;
                                State::Comment { remaining, last }
                            }
                            VORBIS_COMMENT => State::Skip { remaining, last },
                            _ => {
                                out.push(kind);
                                out.extend_from_slice(&header[1..]);
                                State::Copy { remaining, last }
                            }
                        };
                        self.end_block_if_done(&mut out)?;
                    }
                }
                State::Copy { remaining, .. } => {
                    let step = (*remaining).min(input.len());
                    out.extend_from_slice(&input[..step]);
                    *remaining -= step;
                    input = &input[step..];
                    self.end_block_if_done(&mut out)?;
                }
                State::Skip { remaining, .. } => {
                    let step = (*remaining).min(input.len());
                    *remaining -= step;
                    input = &input[step..];
                    self.end_block_if_done(&mut out)?;
                }
                State::Comment { remaining, .. } => {
                    let step = (*remaining).min(input.len());
                    self.old.push(&input[..step]);
                    *remaining -= step;
                    input = &input[step..];
                    self.end_block_if_done(&mut out)?;
                }
                State::FrameSync => {
                    if take(&mut self.pending, &mut input, 2) {
                        let sync = std::mem::take(&mut self.pending);
                        if sync[0] != 0xFF || sync[1] & 0xFE != 0xF8 {
                            return Err(TagError::InvalidFlac);
                        }
                        out.extend(sync);
                        self.state = State::Audio;
                    }
                }
                State::Audio => {
                    out.extend_from_slice(input);
                    input = &[];
                }
            }
        }
        Ok(out)
    }

    pub(super) fn finish(self) -> Result<Vec<u8>, TagError> {
        match self.state {
            State::Audio => Ok(Vec::new()),
            _ => Err(TagError::Truncated),
        }
    }

    fn end_block_if_done(&mut self, out: &mut Vec<u8>) -> Result<(), TagError> {
        match self.state {
            State::Copy { remaining: 0, last }
            | State::Skip { remaining: 0, last }
            | State::Comment { remaining: 0, last } => self.end_block(last, out),
            _ => Ok(()),
        }
    }

    fn end_block(&mut self, last: bool, out: &mut Vec<u8>) -> Result<(), TagError> {
        if last {
            self.write_tags(out)?;
            self.state = State::FrameSync;
        } else {
            self.state = State::Header;
        }
        Ok(())
    }

    fn write_tags(&mut self, out: &mut Vec<u8>) -> Result<(), TagError> {
        let old = std::mem::take(&mut self.old);
        let mut comment = Vec::new();
        put_le(&mut comment, old.vendor.as_deref().unwrap_or_default());
        let count = u32::from_le_bytes(self.comment[..4].try_into().unwrap_or_default())
            + old.kept.len() as u32;
        comment.extend(count.to_le_bytes());
        comment.extend_from_slice(&self.comment[4..]);
        for field in &old.kept {
            put_le(&mut comment, field);
        }
        if comment.len() > MAX_BLOCK {
            return Err(TagError::TagsTooLarge);
        }
        let mut blocks = vec![(VORBIS_COMMENT, comment)];
        if let Some(picture) = self.picture.take() {
            blocks.push((PICTURE, picture));
        }
        let count = blocks.len();
        for (index, (kind, body)) in blocks.into_iter().enumerate() {
            let last = if index + 1 == count { 0x80 } else { 0 };
            out.push(kind | last);
            out.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
            out.extend(body);
        }
        Ok(())
    }
}

/// STREAMINFO header (type 0, length 34) with a sane block size and sample rate.
fn valid_streaminfo(block: &[u8]) -> bool {
    let length = u32::from_be_bytes([0, block[1], block[2], block[3]]) as usize;
    let body = &block[4..];
    let min_block = u16::from_be_bytes([body[0], body[1]]);
    let max_block = u16::from_be_bytes([body[2], body[3]]);
    let sample_rate =
        u32::from(body[10]) << 12 | u32::from(body[11]) << 4 | u32::from(body[12]) >> 4;
    let bits_per_sample = ((body[12] & 0x01) << 4 | body[13] >> 4) + 1;
    block[0] & 0x7F == STREAMINFO
        && length == STREAMINFO_LENGTH
        && min_block >= 16
        && max_block >= min_block
        && sample_rate > 0
        && (4..=32).contains(&bits_per_sample)
}

/// Reads an old VORBIS_COMMENT block incrementally, keeping only the vendor string and the
/// fields in [`KEPT_FIELDS`]. Malformed lengths just stop the parse; the block length bounds it.
#[derive(Default)]
struct OldComment {
    vendor: Option<Vec<u8>>,
    kept: Vec<Vec<u8>>,
    step: CommentStep,
    number: Vec<u8>,
    /// Remaining bytes of the current vendor or field.
    remaining: usize,
    value: Vec<u8>,
    fields_left: u32,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum CommentStep {
    #[default]
    VendorLength,
    Vendor,
    Count,
    FieldLength,
    Field,
    Done,
}

impl OldComment {
    fn push(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            match self.step {
                CommentStep::VendorLength | CommentStep::Count | CommentStep::FieldLength => {
                    if !take(&mut self.number, &mut input, 4) {
                        continue;
                    }
                    let number = u32::from_le_bytes(
                        std::mem::take(&mut self.number)
                            .try_into()
                            .unwrap_or_default(),
                    );
                    self.step = match self.step {
                        CommentStep::VendorLength => {
                            self.remaining = number as usize;
                            CommentStep::Vendor
                        }
                        CommentStep::Count => {
                            self.fields_left = number;
                            CommentStep::FieldLength
                        }
                        _ => {
                            self.remaining = number as usize;
                            CommentStep::Field
                        }
                    };
                    self.finish_value();
                }
                CommentStep::Vendor | CommentStep::Field => {
                    let step = self.remaining.min(input.len());
                    let limit = if self.step == CommentStep::Vendor {
                        MAX_VENDOR
                    } else {
                        MAX_KEPT_FIELD
                    };
                    let room = (limit + 1).saturating_sub(self.value.len()).min(step);
                    self.value.extend_from_slice(&input[..room]);
                    self.remaining -= step;
                    input = &input[step..];
                    self.finish_value();
                }
                CommentStep::Done => return,
            }
        }
    }

    /// Moves on once the current vendor or field is fully read.
    fn finish_value(&mut self) {
        if self.remaining > 0 && matches!(self.step, CommentStep::Vendor | CommentStep::Field) {
            return;
        }
        let value = std::mem::take(&mut self.value);
        match self.step {
            CommentStep::Vendor => {
                self.vendor = (value.len() <= MAX_VENDOR).then_some(value);
                self.step = CommentStep::Count;
            }
            CommentStep::Field => {
                let keep = value.len() <= MAX_KEPT_FIELD
                    && KEPT_FIELDS.iter().any(|prefix| {
                        value.len() >= prefix.len()
                            && value[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
                    });
                if keep && self.kept.is_empty() {
                    self.kept.push(value);
                }
                self.fields_left -= 1;
                self.step = CommentStep::FieldLength;
            }
            _ => {}
        }
        if self.step == CommentStep::FieldLength && self.fields_left == 0 {
            self.step = CommentStep::Done;
        }
    }
}

/// Copies up to `want - pending.len()` bytes from `input`; true once `pending` is full.
fn take(pending: &mut Vec<u8>, input: &mut &[u8], want: usize) -> bool {
    let step = (want - pending.len()).min(input.len());
    pending.extend_from_slice(&input[..step]);
    *input = &input[step..];
    pending.len() == want
}

fn put(out: &mut Vec<u8>, data: &[u8]) {
    out.extend((data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
}

fn put_le(out: &mut Vec<u8>, data: &[u8]) {
    out.extend((data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
}

/// Comment list after the vendor string: count, then `KEY=value` entries.
fn comment_fields(tags: &Tags) -> Vec<u8> {
    let mut entries: Vec<String> = Vec::new();
    for (field, value) in tags.fields() {
        let keys: &[&str] = match field {
            Field::Title => &["TITLE"],
            Field::Artist => &["ARTIST"],
            Field::Album => &["ALBUM"],
            Field::AlbumArtist => &["ALBUMARTIST"],
            Field::Composer => &["COMPOSER"],
            Field::Isrc => &["ISRC"],
            Field::Upc => &["BARCODE", "UPC"],
            Field::Label => &["LABEL"],
            Field::Copyright => &["COPYRIGHT"],
            Field::Genre => &["GENRE"],
            Field::Date => &["DATE"],
            Field::TrackNumber => &["TRACKNUMBER"],
            Field::TrackTotal => &["TRACKTOTAL"],
            Field::DiscNumber => &["DISCNUMBER"],
            Field::DiscTotal => &["DISCTOTAL"],
            Field::Work => &["WORK"],
            Field::ReplayGainTrackGain => &["REPLAYGAIN_TRACK_GAIN"],
            Field::ReplayGainTrackPeak => &["REPLAYGAIN_TRACK_PEAK"],
        };
        for key in keys {
            entries.push(format!("{key}={value}"));
        }
        if field == Field::Artist {
            for name in tags.artist_names() {
                entries.push(format!("ARTISTS={name}"));
            }
        }
    }
    let mut out = Vec::new();
    out.extend((entries.len() as u32).to_le_bytes());
    for entry in entries {
        put_le(&mut out, entry.as_bytes());
    }
    out
}
