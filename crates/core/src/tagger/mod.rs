mod flac;
mod id3;

use std::fmt;

use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tags {
    pub title: Option<String>,
    pub artists: Vec<String>,
    pub album: Option<String>,
    /// The lookup that supplied the album title also named its edition.
    pub album_has_version: bool,
    pub album_artists: Vec<String>,
    pub composers: Vec<String>,
    pub isrc: Option<String>,
    pub upc: Option<String>,
    pub label: Option<String>,
    pub copyright: Option<String>,
    pub genre: Option<String>,
    pub track_number: Option<u32>,
    pub track_total: Option<u32>,
    pub disc_number: Option<u32>,
    pub disc_total: Option<u32>,
    pub date: Option<String>,
    pub work: Option<String>,
    pub replaygain_track_gain: Option<f64>,
    pub replaygain_track_peak: Option<f64>,
    pub cover: Option<Picture>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Picture {
    pub mime: String,
    pub data: Vec<u8>,
}

impl Picture {
    fn is_writable(&self) -> bool {
        !self.data.is_empty() && self.data.len() <= MAX_PICTURE_BYTES
    }
}

impl fmt::Debug for Picture {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Picture({}, {} bytes)",
            self.mime,
            self.data.len()
        )
    }
}

pub const TAGGER_REVISION: u32 = 1;

/// Largest cover that fits a FLAC PICTURE block (24-bit length) with room for its header.
pub const MAX_PICTURE_BYTES: usize = (1 << 24) - 1 - 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Flac,
    Mp3,
}

impl Format {
    pub fn mime(self) -> &'static str {
        match self {
            Self::Flac => "audio/flac",
            Self::Mp3 => "audio/mpeg",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Mp3 => "mp3",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagError {
    UnknownFormat,
    InvalidFlac,
    Truncated,
    TagsTooLarge,
}

impl fmt::Display for TagError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::UnknownFormat => "unknown audio format",
            Self::InvalidFlac => "invalid FLAC metadata",
            Self::Truncated => "audio ended inside its header",
            Self::TagsTooLarge => "tags too large for the file",
        })
    }
}

impl std::error::Error for TagError {}

pub struct Tagger {
    tags: Tags,
    state: State,
}

enum State {
    Detect(Vec<u8>),
    Flac(flac::Rewriter),
    Mp3(id3::Rewriter),
    Done,
}

impl Tagger {
    pub fn new(mut tags: Tags) -> Self {
        if tags
            .cover
            .as_ref()
            .is_some_and(|cover| !cover.is_writable())
        {
            tags.cover = None;
        }
        Self {
            tags,
            state: State::Detect(Vec::new()),
        }
    }

    pub fn format(&self) -> Option<Format> {
        match &self.state {
            State::Flac(rewriter) if rewriter.confirmed() => Some(Format::Flac),
            State::Mp3(rewriter) if rewriter.confirmed() => Some(Format::Mp3),
            _ => None,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<u8>, TagError> {
        match &mut self.state {
            State::Detect(head) => {
                head.extend_from_slice(chunk);
                let Some(format) = detect(head)? else {
                    return Ok(Vec::new());
                };
                let head = std::mem::take(head);
                self.state = match format {
                    Format::Flac => State::Flac(flac::Rewriter::new(&self.tags)),
                    Format::Mp3 => State::Mp3(id3::Rewriter::new(&self.tags)),
                };
                self.push(&head)
            }
            State::Flac(rewriter) => rewriter.push(chunk),
            State::Mp3(rewriter) => rewriter.push(chunk),
            State::Done => Ok(Vec::new()),
        }
    }

    pub fn push_owned(&mut self, chunk: Vec<u8>) -> Result<Vec<u8>, TagError> {
        match &mut self.state {
            State::Flac(rewriter) => rewriter.push_owned(chunk),
            _ => self.push(&chunk),
        }
    }

    pub fn finish(mut self) -> Result<Vec<u8>, TagError> {
        match std::mem::replace(&mut self.state, State::Done) {
            State::Detect(head) if head.is_empty() => Err(TagError::Truncated),
            State::Detect(_) => Err(TagError::UnknownFormat),
            State::Flac(rewriter) => rewriter.finish(),
            State::Mp3(rewriter) => rewriter.finish(),
            State::Done => Ok(Vec::new()),
        }
    }
}

pub fn tag_bytes(tags: Tags, audio: &[u8]) -> Result<Vec<u8>, TagError> {
    let mut tagger = Tagger::new(tags);
    let mut out = tagger.push(audio)?;
    out.extend(tagger.finish()?);
    Ok(out)
}

fn detect(head: &[u8]) -> Result<Option<Format>, TagError> {
    if head.len() < 4 {
        let possible = b"fLaC".starts_with(head)
            || b"ID3".starts_with(&head[..head.len().min(3)])
            || is_mpeg_sync(head);
        return if possible {
            Ok(None)
        } else {
            Err(TagError::UnknownFormat)
        };
    }
    if head.starts_with(b"fLaC") {
        Ok(Some(Format::Flac))
    } else if head.starts_with(b"ID3") || id3::is_layer3_frame(head) {
        Ok(Some(Format::Mp3))
    } else {
        Err(TagError::UnknownFormat)
    }
}

fn is_mpeg_sync(head: &[u8]) -> bool {
    match head {
        [] => true,
        [first] => *first == 0xFF,
        [first, second, ..] => *first == 0xFF && second & 0xE0 == 0xE0,
    }
}

impl Tags {
    fn display_artist(list: &[String]) -> Option<String> {
        let names: Vec<&str> = Self::names(list).collect();
        (!names.is_empty()).then(|| names.join(", "))
    }

    fn fields(&self) -> Vec<(Field, String)> {
        let mut fields = Vec::new();
        let mut text = |field, value: Option<&String>| {
            if let Some(value) = value
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
            {
                fields.push((field, value.to_owned()));
            }
        };
        text(Field::Title, self.title.as_ref());
        text(Field::Artist, Self::display_artist(&self.artists).as_ref());
        text(Field::Album, self.album.as_ref());
        text(
            Field::AlbumArtist,
            Self::display_artist(&self.album_artists).as_ref(),
        );
        text(Field::Isrc, self.isrc.as_ref());
        text(Field::Upc, self.upc.as_ref());
        text(Field::Label, self.label.as_ref());
        text(Field::Copyright, self.copyright.as_ref());
        text(Field::Genre, self.genre.as_ref());
        text(Field::Date, self.date.as_ref());
        let number = |value: Option<u32>| value.filter(|&value| value > 0).map(|v| v.to_string());
        text(Field::TrackNumber, number(self.track_number).as_ref());
        text(Field::TrackTotal, number(self.track_total).as_ref());
        text(Field::DiscNumber, number(self.disc_number).as_ref());
        text(Field::DiscTotal, number(self.disc_total).as_ref());
        text(Field::Work, self.work.as_ref());
        let finite = |value: Option<f64>| value.filter(|value| value.is_finite());
        text(
            Field::ReplayGainTrackGain,
            finite(self.replaygain_track_gain)
                .map(|gain| format!("{gain:.2} dB"))
                .as_ref(),
        );
        text(
            Field::ReplayGainTrackPeak,
            finite(self.replaygain_track_peak)
                .filter(|peak| *peak >= 0.0)
                .map(|peak| format!("{peak:.6}"))
                .as_ref(),
        );
        fields.extend(Self::names(&self.composers).map(|name| (Field::Composer, name.to_owned())));
        fields
    }

    pub fn fingerprint(&self) -> String {
        let mut hash = Sha256::new();
        let mut part = |bytes: &[u8]| {
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        };
        part(&TAGGER_REVISION.to_be_bytes());
        for (field, value) in self.fields() {
            part(format!("{field:?}").as_bytes());
            part(value.as_bytes());
        }
        part(b"artists");
        for name in self.artist_names() {
            part(name.as_bytes());
        }
        part(b"cover");
        if let Some(cover) = self.cover.as_ref().filter(|cover| cover.is_writable()) {
            part(cover.mime.as_bytes());
            part(&cover.data);
        }
        hash.finalize()[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn artist_names(&self) -> Vec<&str> {
        Self::names(&self.artists).collect()
    }

    fn names(list: &[String]) -> impl Iterator<Item = &str> {
        list.iter()
            .map(|name| name.trim())
            .filter(|name| !name.is_empty())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Title,
    Artist,
    Album,
    AlbumArtist,
    Composer,
    Isrc,
    Upc,
    Label,
    Copyright,
    Genre,
    Date,
    TrackNumber,
    TrackTotal,
    DiscNumber,
    DiscTotal,
    Work,
    ReplayGainTrackGain,
    ReplayGainTrackPeak,
}

pub fn picture_size(data: &[u8]) -> (u32, u32) {
    if data.len() >= 24 && data.starts_with(b"\x89PNG\r\n\x1a\n") && &data[12..16] == b"IHDR" {
        let read =
            |at: usize| u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
        return (read(16), read(20));
    }
    if data.starts_with(&[0xFF, 0xD8]) {
        let mut at = 2;
        while at + 9 <= data.len() {
            if data[at] != 0xFF {
                break;
            }
            let marker = data[at + 1];
            if marker == 0xFF {
                at += 1;
                continue;
            }
            let length = usize::from(u16::from_be_bytes([data[at + 2], data[at + 3]]));
            let is_frame = matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC);
            if is_frame {
                let height = u16::from_be_bytes([data[at + 5], data[at + 6]]);
                let width = u16::from_be_bytes([data[at + 7], data[at + 8]]);
                return (u32::from(width), u32::from(height));
            }
            at += 2 + length;
        }
    }
    (0, 0)
}

#[cfg(test)]
mod tests;
