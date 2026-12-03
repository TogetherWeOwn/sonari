//! MP3: drop leading ID3v2 tags and a trailing ID3v1 tag, write one ID3v2.4 tag.

use super::{Field, TagError, Tags};

const ID3V1: usize = 128;

pub(super) struct Rewriter {
    tag: Option<Vec<u8>>,
    state: State,
    pending: Vec<u8>,
    /// The last bytes seen, held back in case they are an ID3v1 tag.
    tail: Vec<u8>,
}

enum State {
    /// Reading a possible ID3v2 header (10 bytes) at the start of the stream.
    Header,
    Skip(usize),
    Audio,
}

impl Rewriter {
    pub(super) fn new(tags: &Tags) -> Self {
        Self {
            tag: Some(tag(tags)),
            state: State::Header,
            pending: Vec::new(),
            tail: Vec::new(),
        }
    }

    /// True once the first MPEG audio frame header has been validated.
    pub(super) fn confirmed(&self) -> bool {
        matches!(self.state, State::Audio)
    }

    pub(super) fn push(&mut self, mut input: &[u8]) -> Result<Vec<u8>, TagError> {
        let mut out = Vec::new();
        while !input.is_empty() {
            match &mut self.state {
                State::Header => {
                    let want = if self.pending.len() < 3 || self.pending.starts_with(b"ID3") {
                        10
                    } else {
                        4
                    };
                    let step = (want - self.pending.len()).min(input.len());
                    self.pending.extend_from_slice(&input[..step]);
                    input = &input[step..];
                    let is_tag = b"ID3".starts_with(&self.pending[..self.pending.len().min(3)]);
                    if is_tag && self.pending.len() == 10 {
                        let length = id3v2_length(&self.pending).ok_or(TagError::UnknownFormat)?;
                        self.pending.clear();
                        self.state = State::Skip(length);
                    } else if !is_tag && self.pending.len() >= 4 {
                        if !is_layer3_frame(&self.pending) {
                            return Err(TagError::UnknownFormat);
                        }
                        self.start_audio(&mut out);
                    }
                }
                State::Skip(remaining) => {
                    let step = (*remaining).min(input.len());
                    *remaining -= step;
                    input = &input[step..];
                    if *remaining == 0 {
                        self.state = State::Header;
                    }
                }
                State::Audio => {
                    self.audio(input, &mut out);
                    input = &[];
                }
            }
        }
        Ok(out)
    }

    pub(super) fn finish(mut self) -> Result<Vec<u8>, TagError> {
        if !matches!(self.state, State::Audio) {
            return Err(TagError::Truncated);
        }
        let mut out = Vec::new();
        if !(self.tail.len() == ID3V1 && self.tail.starts_with(b"TAG")) {
            out.append(&mut self.tail);
        }
        Ok(out)
    }

    fn start_audio(&mut self, out: &mut Vec<u8>) {
        out.extend(self.tag.take().unwrap_or_default());
        self.state = State::Audio;
        let head = std::mem::take(&mut self.pending);
        self.audio(&head, out);
    }

    fn audio(&mut self, input: &[u8], out: &mut Vec<u8>) {
        self.tail.extend_from_slice(input);
        if self.tail.len() > ID3V1 {
            let emit = self.tail.len() - ID3V1;
            out.extend(self.tail.drain(..emit));
        }
    }
}

/// MPEG audio Layer III frame header: sync, a valid version, bitrate and sample rate.
pub(super) fn is_layer3_frame(header: &[u8]) -> bool {
    let [first, second, third, fourth, ..] = header else {
        return false;
    };
    *first == 0xFF
        && second & 0xE0 == 0xE0
        && second & 0x18 != 0x08
        && second & 0x06 == 0x02
        && third & 0xF0 != 0xF0
        && third & 0x0C != 0x0C
        && fourth & 0x03 != 0x02
}

/// Total length (header excluded) of the ID3v2 tag whose 10-byte header is `header`.
fn id3v2_length(header: &[u8]) -> Option<usize> {
    let size = &header[6..10];
    if header[3] == 0xFF || header[4] == 0xFF || size.iter().any(|byte| byte & 0x80 != 0) {
        return None;
    }
    let body = size
        .iter()
        .fold(0usize, |total, &byte| total << 7 | usize::from(byte));
    let footer = if header[3] >= 4 && header[5] & 0x10 != 0 {
        10
    } else {
        0
    };
    Some(body + footer)
}

fn syncsafe(value: usize) -> [u8; 4] {
    [
        (value >> 21 & 0x7F) as u8,
        (value >> 14 & 0x7F) as u8,
        (value >> 7 & 0x7F) as u8,
        (value & 0x7F) as u8,
    ]
}

fn frame(out: &mut Vec<u8>, id: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(id);
    out.extend(syncsafe(body.len()));
    out.extend([0, 0]);
    out.extend_from_slice(body);
}

/// UTF-8 text frame body.
fn text(value: &str) -> Vec<u8> {
    let mut body = vec![3];
    body.extend_from_slice(value.as_bytes());
    body
}

fn user_text(description: &str, values: &[&str]) -> Vec<u8> {
    let mut body = vec![3];
    body.extend_from_slice(description.as_bytes());
    for value in values {
        body.push(0);
        body.extend_from_slice(value.as_bytes());
    }
    body
}

fn tag(tags: &Tags) -> Vec<u8> {
    let fields = tags.fields();
    let value = |wanted: Field| {
        fields
            .iter()
            .find(|(field, _)| *field == wanted)
            .map(|(_, value)| value.as_str())
    };
    let pair = |number: Field, total: Field| match (value(number), value(total)) {
        (Some(number), Some(total)) => Some(format!("{number}/{total}")),
        (Some(number), None) => Some(number.to_owned()),
        _ => None,
    };
    let mut frames = Vec::new();
    for (id, field) in [
        (b"TIT2", Field::Title),
        (b"TPE1", Field::Artist),
        (b"TALB", Field::Album),
        (b"TPE2", Field::AlbumArtist),
        (b"TCOM", Field::Composer),
        (b"TSRC", Field::Isrc),
        (b"TPUB", Field::Label),
        (b"TCOP", Field::Copyright),
        (b"TCON", Field::Genre),
        (b"TDRC", Field::Date),
    ] {
        if let Some(value) = value(field) {
            frame(&mut frames, id, &text(value));
        }
    }
    if let Some(track) = pair(Field::TrackNumber, Field::TrackTotal) {
        frame(&mut frames, b"TRCK", &text(&track));
    }
    if let Some(disc) = pair(Field::DiscNumber, Field::DiscTotal) {
        frame(&mut frames, b"TPOS", &text(&disc));
    }
    if let Some(upc) = value(Field::Upc) {
        frame(&mut frames, b"TXXX", &user_text("BARCODE", &[upc]));
    }
    let artists = tags.artist_names();
    if !artists.is_empty() {
        frame(&mut frames, b"TXXX", &user_text("ARTISTS", &artists));
    }
    if let Some(cover) = &tags.cover {
        let mut body = vec![3];
        body.extend_from_slice(cover.mime.as_bytes());
        body.extend([0, 3, 0]);
        body.extend_from_slice(&cover.data);
        frame(&mut frames, b"APIC", &body);
    }
    let mut out = Vec::with_capacity(frames.len() + 10);
    out.extend_from_slice(b"ID3\x04\x00\x00");
    out.extend(syncsafe(frames.len()));
    out.extend(frames);
    out
}
