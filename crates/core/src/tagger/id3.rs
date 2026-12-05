//! MP3: drop leading ID3v2 tags and a trailing ID3v1 tag, write one ID3v2.4 tag.

use super::{Field, TagError, Tags};

const ID3V1: usize = 128;

pub(super) struct Rewriter {
    tag: Option<Vec<u8>>,
    state: State,
    pending: Vec<u8>,
    /// The last bytes seen, held back in case they are an ID3v1 tag.
    tail: Vec<u8>,
    frames: Frames,
}

/// Follows MPEG frame lengths through the audio so a trailing `TAG` is only treated as ID3v1
/// when it starts exactly where the last frame ends.
#[derive(Default)]
struct Frames {
    /// Audio bytes seen so far.
    position: u64,
    /// Offset of the next frame header.
    next: u64,
    header: Vec<u8>,
    /// End of the first frame, once known.
    first_end: Option<u64>,
    walk: Walk,
}

#[derive(Default, PartialEq, Eq)]
enum Walk {
    #[default]
    Walking,
    /// An ID3v1 marker starts at this frame boundary.
    TagAt(u64),
    /// Lost track (free-format bitrate or junk between frames): leave the tail alone.
    Lost,
}

impl Frames {
    fn push(&mut self, input: &[u8]) {
        let start = self.position;
        self.position += input.len() as u64;
        while self.walk == Walk::Walking && self.next < self.position {
            let at = (self.next + self.header.len() as u64 - start) as usize;
            let want = 4 - self.header.len();
            let available = &input[at.min(input.len())..];
            let step = want.min(available.len());
            self.header.extend_from_slice(&available[..step]);
            if self.header.len() >= 3 && self.header.starts_with(b"TAG") {
                self.walk = Walk::TagAt(self.next);
                return;
            }
            if self.header.len() < 4 {
                return;
            }
            match frame_length(&self.header) {
                Some(length) => {
                    self.next += length;
                    self.first_end.get_or_insert(self.next);
                    self.header.clear();
                }
                None => {
                    self.walk = Walk::Lost;
                    self.first_end.get_or_insert(self.next);
                }
            }
        }
    }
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
            frames: Frames::default(),
        }
    }

    /// True once the first MPEG audio frame has fully arrived.
    pub(super) fn confirmed(&self) -> bool {
        matches!(self.state, State::Audio)
            && self
                .frames
                .first_end
                .is_some_and(|end| self.frames.position >= end)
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
        let tag_start = self.frames.position.checked_sub(ID3V1 as u64);
        let is_id3v1 = self.tail.len() == ID3V1
            && self.tail.starts_with(b"TAG")
            && tag_start.is_some_and(|start| self.frames.walk == Walk::TagAt(start));
        if !is_id3v1 {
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
        self.frames.push(input);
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

/// Bytes in the Layer III frame starting with `header`; `None` for free format or junk.
fn frame_length(header: &[u8]) -> Option<u64> {
    if !is_layer3_frame(header) {
        return None;
    }
    const MPEG1: [u64; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    const MPEG2: [u64; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    let version = header[1] >> 3 & 0x03;
    let bitrate = usize::from(header[2] >> 4);
    let rate = usize::from(header[2] >> 2 & 0x03);
    let padding = u64::from(header[2] >> 1 & 0x01);
    let (kbps, sample_rate, factor) = match version {
        3 => (MPEG1[bitrate], [44_100, 48_000, 32_000][rate], 144_000),
        2 => (MPEG2[bitrate], [22_050, 24_000, 16_000][rate], 72_000),
        _ => (MPEG2[bitrate], [11_025, 12_000, 8_000][rate], 72_000),
    };
    (kbps > 0).then(|| factor * kbps / sample_rate + padding)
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
        (b"TSRC", Field::Isrc),
        (b"TPUB", Field::Label),
        (b"TCOP", Field::Copyright),
        (b"TCON", Field::Genre),
        (b"TDRC", Field::Date),
        (b"TIT1", Field::Work),
    ] {
        if let Some(value) = value(field) {
            frame(&mut frames, id, &text(value));
        }
    }
    let composers: Vec<_> = fields
        .iter()
        .filter(|(field, _)| *field == Field::Composer)
        .map(|(_, name)| name.as_str())
        .collect();
    if !composers.is_empty() {
        frame(&mut frames, b"TCOM", &text(&composers.join("\0")));
    }
    if let Some(track) = pair(Field::TrackNumber, Field::TrackTotal) {
        frame(&mut frames, b"TRCK", &text(&track));
    }
    if let Some(disc) = pair(Field::DiscNumber, Field::DiscTotal) {
        frame(&mut frames, b"TPOS", &text(&disc));
    }
    for (field, description) in [
        (Field::Isrc, "ISRC"),
        (Field::Upc, "UPC"),
        (Field::Upc, "BARCODE"),
        (Field::ReplayGainTrackGain, "REPLAYGAIN_TRACK_GAIN"),
        (Field::ReplayGainTrackPeak, "REPLAYGAIN_TRACK_PEAK"),
    ] {
        if let Some(value) = value(field) {
            frame(&mut frames, b"TXXX", &user_text(description, &[value]));
        }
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
