//! FLAC: keep STREAMINFO and structural blocks, replace VORBIS_COMMENT, PICTURE and PADDING.

use super::{picture_size, Field, TagError, Tags};

const STREAMINFO: u8 = 0;
const PADDING: u8 = 1;
const VORBIS_COMMENT: u8 = 4;
const PICTURE: u8 = 6;
const INVALID: u8 = 127;
/// Old comment blocks larger than this are skipped instead of read for their vendor string.
const MAX_OLD_COMMENT: usize = 1 << 20;

pub(super) struct Rewriter {
    comment: Vec<u8>,
    picture: Option<Vec<u8>>,
    state: State,
    /// Bytes of the magic or of a block header read so far.
    pending: Vec<u8>,
    kept: Vec<(u8, Vec<u8>)>,
    vendor: Option<Vec<u8>>,
}

enum State {
    Magic,
    Header,
    Body {
        kind: u8,
        last: bool,
        remaining: usize,
        body: Option<Vec<u8>>,
    },
    Audio,
}

impl Rewriter {
    pub(super) fn new(tags: &Tags) -> Self {
        Self {
            comment: comment_fields(tags),
            picture: tags.cover.as_ref().map(|cover| {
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
                block
            }),
            state: State::Magic,
            pending: Vec::new(),
            kept: Vec::new(),
            vendor: None,
        }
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
                        self.state = State::Header;
                    }
                }
                State::Header => {
                    if take(&mut self.pending, &mut input, 4) {
                        let header = std::mem::take(&mut self.pending);
                        let kind = header[0] & 0x7F;
                        let last = header[0] & 0x80 != 0;
                        let length = usize::from(header[1]) << 16
                            | usize::from(header[2]) << 8
                            | usize::from(header[3]);
                        let first = self.kept.is_empty();
                        if kind == INVALID
                            || first != (kind == STREAMINFO)
                            || (kind == STREAMINFO && length != 34)
                        {
                            return Err(TagError::InvalidFlac);
                        }
                        let keep = match kind {
                            PADDING | PICTURE => false,
                            VORBIS_COMMENT => length <= MAX_OLD_COMMENT,
                            _ => true,
                        };
                        self.state = State::Body {
                            kind,
                            last,
                            remaining: length,
                            body: keep.then(|| Vec::with_capacity(length)),
                        };
                        self.end_block_if_empty(&mut out);
                    }
                }
                State::Body {
                    remaining, body, ..
                } => {
                    let step = (*remaining).min(input.len());
                    if let Some(body) = body {
                        body.extend_from_slice(&input[..step]);
                    }
                    *remaining -= step;
                    input = &input[step..];
                    self.end_block_if_empty(&mut out);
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

    fn end_block_if_empty(&mut self, out: &mut Vec<u8>) {
        let State::Body {
            kind,
            last,
            remaining: 0,
            body,
        } = &mut self.state
        else {
            return;
        };
        let (kind, last, body) = (*kind, *last, body.take());
        match (kind, body) {
            (VORBIS_COMMENT, Some(body)) => self.vendor = vendor(&body),
            (_, Some(body)) => self.kept.push((kind, body)),
            (_, None) => {}
        }
        if last {
            self.write_header(out);
            self.state = State::Audio;
        } else {
            self.state = State::Header;
        }
    }

    fn write_header(&mut self, out: &mut Vec<u8>) {
        let mut comment = Vec::new();
        put_le(&mut comment, self.vendor.as_deref().unwrap_or_default());
        comment.extend_from_slice(&self.comment);
        let mut blocks: Vec<(u8, Vec<u8>)> = std::mem::take(&mut self.kept);
        blocks.push((VORBIS_COMMENT, comment));
        if let Some(picture) = self.picture.take() {
            blocks.push((PICTURE, picture));
        }
        out.extend_from_slice(b"fLaC");
        let count = blocks.len();
        for (index, (kind, body)) in blocks.into_iter().enumerate() {
            let last = if index + 1 == count { 0x80 } else { 0 };
            let length = body.len() as u32;
            out.push(kind | last);
            out.extend_from_slice(&length.to_be_bytes()[1..]);
            out.extend(body);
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

fn vendor(body: &[u8]) -> Option<Vec<u8>> {
    let length = u32::from_le_bytes(body.get(..4)?.try_into().ok()?) as usize;
    body.get(4..4 + length).map(<[u8]>::to_vec)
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
