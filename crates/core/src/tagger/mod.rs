//! Streaming tag writer for FLAC and MP3.
//!
//! Feed the upstream audio bytes in any chunk sizes and forward whatever comes back:
//!
//! ```
//! use catalog_core::tagger::{Tagger, Tags};
//!
//! # fn run(chunks: Vec<Vec<u8>>) -> Result<Vec<u8>, catalog_core::tagger::TagError> {
//! let mut tagger = Tagger::new(Tags { title: Some("Song".into()), ..Tags::default() });
//! let mut out = Vec::new();
//! for chunk in chunks {
//!     out.extend(tagger.push(&chunk)?);
//! }
//! out.extend(tagger.finish()?);
//! # Ok(out) }
//! ```
//!
//! The format is detected from the first bytes. Old metadata is dropped and the new tags are
//! written before the first audio byte; the audio frames themselves are passed through
//! untouched. Only the metadata header is held in memory (plus 128 bytes at the end of an MP3,
//! to drop a trailing ID3v1 tag), so memory stays flat however large the file is.

mod flac;
mod id3;

use std::fmt;

use sha2::{Digest, Sha256};

/// Metadata written into the file. Empty or missing fields are skipped.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tags {
    pub title: Option<String>,
    /// Track artists, main first. Written as one joined display artist plus each name.
    pub artists: Vec<String>,
    pub album: Option<String>,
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
    /// Release date as `YYYY-MM-DD` (or any prefix of it).
    pub date: Option<String>,
    /// Classical work the track belongs to.
    pub work: Option<String>,
    /// ReplayGain track gain in dB. Written as `-5.93 dB`; non-finite values are skipped.
    pub replaygain_track_gain: Option<f64>,
    /// ReplayGain track peak as a linear sample value. Written with six decimals.
    pub replaygain_track_peak: Option<f64>,
    pub cover: Option<Picture>,
}

/// Front cover image bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct Picture {
    pub mime: String,
    pub data: Vec<u8>,
}

impl Picture {
    /// The writers skip a cover that is empty or too large for a FLAC picture block.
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

/// Version of the bytes the writers produce for a given tag set. Bump it with any change to
/// the golden tagged files so retained audio is rewritten once with the new output.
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
    /// The stream is neither FLAC nor MP3.
    UnknownFormat,
    /// The FLAC metadata header is malformed.
    InvalidFlac,
    /// The stream ended before the audio started.
    Truncated,
    /// The new tags do not fit a FLAC metadata block.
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

/// Push-based tag injector. See the module docs.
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

    /// The format, once the stream is confirmed as audio: a valid FLAC STREAMINFO block, or
    /// a valid MP3 frame header after any leading ID3v2 tags. Callers that must answer before
    /// streaming (e.g. an HTTP status) should push until this is `Some`.
    pub fn format(&self) -> Option<Format> {
        match &self.state {
            State::Flac(rewriter) if rewriter.confirmed() => Some(Format::Flac),
            State::Mp3(rewriter) if rewriter.confirmed() => Some(Format::Mp3),
            _ => None,
        }
    }

    /// Consumes the next chunk and returns the bytes to emit (possibly empty).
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

    /// [`push`](Self::push) for a chunk the caller owns. Once a FLAC stream reaches its audio
    /// frames, which are most of the file, the chunk is returned as is instead of being copied.
    pub fn push_owned(&mut self, chunk: Vec<u8>) -> Result<Vec<u8>, TagError> {
        match &mut self.state {
            State::Flac(rewriter) => rewriter.push_owned(chunk),
            _ => self.push(&chunk),
        }
    }

    /// Ends the stream and returns the last bytes to emit.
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

/// Tags a whole in-memory file. Convenience for tests and small files.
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

    /// `(key, value)` pairs in a fixed order, shared by both writers.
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

    /// Stable digest of everything the writers emit for these tags: the normalised text
    /// fields, each artist name, the cover and [`TAGGER_REVISION`]. Two tag sets with the same
    /// fingerprint produce identical bytes, so a stored file can be kept instead of rewritten.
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

/// Width and height of a JPEG or PNG, when the header says.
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
