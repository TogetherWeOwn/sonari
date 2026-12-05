use super::*;

const INPUT_FLAC: &[u8] = include_bytes!("testdata/input.flac");
const INPUT_MP3: &[u8] = include_bytes!("testdata/input.mp3");
const COVER: &[u8] = include_bytes!("testdata/cover.png");

fn tags() -> Tags {
    Tags {
        title: Some("Night Drive (Live)".into()),
        artists: vec!["Ana Ruiz".into(), "The Övertones".into()],
        album: Some("City Lights".into()),
        album_artists: vec!["Ana Ruiz".into()],
        composers: vec!["Ana Ruiz".into()],
        isrc: Some("USABC2600001".into()),
        upc: Some("0123456789012".into()),
        label: Some("Example Records".into()),
        copyright: Some("2026 Example Records".into()),
        genre: Some("Pop".into()),
        track_number: Some(3),
        track_total: Some(11),
        disc_number: Some(1),
        disc_total: Some(2),
        date: Some("2026-05-01".into()),
        work: Some("Suite No. 1".into()),
        replaygain_track_gain: Some(-5.934),
        replaygain_track_peak: Some(0.98765432),
        cover: Some(Picture {
            mime: "image/png".into(),
            data: COVER.to_vec(),
        }),
    }
}

/// Compares against `testdata/<name>`; `UPDATE_GOLDEN=1 cargo test` rewrites it.
fn golden(name: &str, actual: &[u8]) {
    let path = format!("{}/src/tagger/testdata/{name}", env!("CARGO_MANIFEST_DIR"));
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, actual).unwrap();
    }
    let expected = std::fs::read(&path).unwrap();
    assert!(expected == actual, "{name} differs from its golden file");
}

fn chunked(audio: &[u8], size: usize) -> Vec<u8> {
    let mut tagger = Tagger::new(tags());
    let mut out = Vec::new();
    for chunk in audio.chunks(size) {
        out.extend(tagger.push(chunk).unwrap());
    }
    out.extend(tagger.finish().unwrap());
    out
}

/// Offset of the first FLAC frame.
fn flac_audio_start(file: &[u8]) -> usize {
    let mut at = 4;
    loop {
        let header = &file[at..at + 4];
        let length = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        at += 4 + length;
        if header[0] & 0x80 != 0 {
            return at;
        }
    }
}

fn flac_blocks(file: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut blocks = Vec::new();
    let mut at = 4;
    loop {
        let header = &file[at..at + 4];
        let length = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        blocks.push((header[0] & 0x7F, file[at + 4..at + 4 + length].to_vec()));
        at += 4 + length;
        if header[0] & 0x80 != 0 {
            return blocks;
        }
    }
}

fn comments(block: &[u8]) -> (String, Vec<String>) {
    let mut at = 0;
    let mut read = || {
        let length = u32::from_le_bytes(block[at..at + 4].try_into().unwrap()) as usize;
        let value = String::from_utf8(block[at + 4..at + 4 + length].to_vec()).unwrap();
        at += 4 + length;
        value
    };
    let vendor = read();
    let count = u32::from_le_bytes(block[at..at + 4].try_into().unwrap());
    at += 4;
    let mut read = || {
        let length = u32::from_le_bytes(block[at..at + 4].try_into().unwrap()) as usize;
        let value = String::from_utf8(block[at + 4..at + 4 + length].to_vec()).unwrap();
        at += 4 + length;
        value
    };
    (vendor, (0..count).map(|_| read()).collect())
}

#[test]
fn flac_matches_golden_file() {
    let out = tag_bytes(tags(), INPUT_FLAC).unwrap();
    golden("tagged.flac", &out);
}

#[test]
fn mp3_matches_golden_file() {
    let out = tag_bytes(tags(), INPUT_MP3).unwrap();
    golden("tagged.mp3", &out);
}

#[test]
fn output_does_not_depend_on_chunk_sizes() {
    for input in [INPUT_FLAC, INPUT_MP3] {
        let whole = tag_bytes(tags(), input).unwrap();
        for size in [1, 2, 3, 7, 64, 4096] {
            assert!(chunked(input, size) == whole, "chunk size {size}");
        }
    }
}

#[test]
fn flac_keeps_audio_and_structure_and_replaces_tags() {
    let out = tag_bytes(tags(), INPUT_FLAC).unwrap();
    assert_eq!(
        &out[flac_audio_start(&out)..],
        &INPUT_FLAC[flac_audio_start(INPUT_FLAC)..]
    );
    let before = flac_blocks(INPUT_FLAC);
    let after = flac_blocks(&out);
    assert_eq!(after[0], before[0], "STREAMINFO first and unchanged");
    let kinds: Vec<u8> = after.iter().map(|(kind, _)| *kind).collect();
    assert_eq!(
        kinds,
        [0, 3, 4, 6],
        "seektable kept, one comment, one picture, no padding"
    );
    assert!(before.iter().any(|(kind, _)| *kind == 1));

    let old_vendor = comments(&before.iter().find(|(kind, _)| *kind == 4).unwrap().1).0;
    let (vendor, fields) = comments(&after[2].1);
    assert_eq!(vendor, old_vendor, "encoder vendor string preserved");
    assert!(vendor.starts_with("reference libFLAC"));
    assert_eq!(
        fields,
        [
            "TITLE=Night Drive (Live)",
            "ARTIST=Ana Ruiz, The Övertones",
            "ARTISTS=Ana Ruiz",
            "ARTISTS=The Övertones",
            "ALBUM=City Lights",
            "ALBUMARTIST=Ana Ruiz",
            "ISRC=USABC2600001",
            "BARCODE=0123456789012",
            "UPC=0123456789012",
            "LABEL=Example Records",
            "COPYRIGHT=2026 Example Records",
            "GENRE=Pop",
            "DATE=2026-05-01",
            "TRACKNUMBER=3",
            "TRACKTOTAL=11",
            "DISCNUMBER=1",
            "DISCTOTAL=2",
            "WORK=Suite No. 1",
            "REPLAYGAIN_TRACK_GAIN=-5.93 dB",
            "REPLAYGAIN_TRACK_PEAK=0.987654",
            "COMPOSER=Ana Ruiz",
        ]
    );

    let picture = &after[3].1;
    assert_eq!(&picture[..4], &3u32.to_be_bytes(), "front cover");
    assert_eq!(&picture[8..17], b"image/png");
    assert_eq!(
        &picture[21..29],
        &[0, 0, 0, 2, 0, 0, 0, 3],
        "PNG width and height"
    );
    assert!(picture.ends_with(COVER));
}

#[test]
fn mp3_replaces_both_old_tags_and_keeps_frames() {
    let out = tag_bytes(tags(), INPUT_MP3).unwrap();
    let old_size = INPUT_MP3[6..10]
        .iter()
        .fold(0usize, |total, &byte| total << 7 | usize::from(byte));
    let frames = &INPUT_MP3[10 + old_size..INPUT_MP3.len() - 128];
    assert!(INPUT_MP3[INPUT_MP3.len() - 128..].starts_with(b"TAG"));

    assert_eq!(&out[..5], b"ID3\x04\x00");
    let size = out[6..10]
        .iter()
        .fold(0usize, |total, &byte| total << 7 | usize::from(byte));
    assert_eq!(&out[10 + size..], frames, "frames intact, ID3v1 dropped");

    let body = &out[10..10 + size];
    for needle in [
        &b"TIT2"[..],
        b"\x03Night Drive (Live)",
        b"TPE1",
        b"\x03Ana Ruiz, The \xc3\x96vertones",
        b"TSRC",
        b"\x03USABC2600001",
        b"TRCK",
        b"\x033/11",
        b"TPOS",
        b"\x031/2",
        b"\x03BARCODE\x000123456789012",
        b"TIT1",
        b"\x03Suite No. 1",
        b"\x03REPLAYGAIN_TRACK_GAIN\x00-5.93 dB",
        b"\x03REPLAYGAIN_TRACK_PEAK\x000.987654",
        b"APIC",
        b"\x03image/png\x00\x03\x00",
    ] {
        assert!(
            body.windows(needle.len()).any(|window| window == needle),
            "missing {:?}",
            String::from_utf8_lossy(needle)
        );
    }
    assert!(!body.windows(5).any(|window| window == b"Stale"));
}

#[test]
fn mp3_without_old_tags_gets_a_tag_and_keeps_every_byte() {
    let frames: Vec<u8> = [0xFF, 0xFB, 0x90, 0x64]
        .into_iter()
        .chain((0..300).map(|byte| byte as u8))
        .collect();
    let out = tag_bytes(tags(), &frames).unwrap();
    assert!(out.starts_with(b"ID3\x04"));
    assert!(out.ends_with(&frames));
}

#[test]
fn rejects_unknown_and_truncated_input() {
    assert_eq!(
        tag_bytes(tags(), b"RIFF....WAVE"),
        Err(TagError::UnknownFormat)
    );
    assert_eq!(tag_bytes(tags(), b""), Err(TagError::Truncated));
    assert_eq!(tag_bytes(tags(), b"fL"), Err(TagError::UnknownFormat));
    let header_only = &INPUT_FLAC[..40];
    assert_eq!(tag_bytes(tags(), header_only), Err(TagError::Truncated));
    let mut no_streaminfo = INPUT_FLAC.to_vec();
    no_streaminfo[4] = 0x04;
    assert_eq!(
        tag_bytes(tags(), &no_streaminfo),
        Err(TagError::InvalidFlac)
    );
    let id3_only = &INPUT_MP3[..20];
    assert_eq!(tag_bytes(tags(), id3_only), Err(TagError::Truncated));
}

#[test]
fn detects_the_format_from_the_first_bytes() {
    let mut tagger = Tagger::new(tags());
    assert_eq!(tagger.push(b"fL").unwrap(), b"");
    assert_eq!(tagger.format(), None);
    tagger.push(b"aC").unwrap();
    assert_eq!(tagger.format(), None, "not confirmed before STREAMINFO");
    let header = tagger.push(&INPUT_FLAC[4..42]).unwrap();
    assert_eq!(
        tagger.format(),
        None,
        "not confirmed before the first frame"
    );
    assert_eq!(
        &header[..5],
        b"fLaC\x00",
        "STREAMINFO emitted with the last bit cleared"
    );
    let audio = flac_audio_start(INPUT_FLAC);
    tagger.push(&INPUT_FLAC[42..audio + 1]).unwrap();
    assert_eq!(tagger.format(), None);
    tagger.push(&INPUT_FLAC[audio + 1..audio + 2]).unwrap();
    assert_eq!(tagger.format(), Some(Format::Flac));

    let mut no_frame = INPUT_FLAC[..audio].to_vec();
    no_frame.extend(b"junk");
    assert_eq!(tag_bytes(tags(), &no_frame), Err(TagError::InvalidFlac));
    assert_eq!(
        tag_bytes(tags(), &INPUT_FLAC[..audio]),
        Err(TagError::Truncated),
        "metadata without audio is not a file"
    );

    let mut mp3 = Tagger::new(tags());
    mp3.push(&INPUT_MP3[..10]).unwrap();
    assert_eq!(mp3.format(), None, "an ID3 tag alone is not audio");
    let old_size = INPUT_MP3[6..10]
        .iter()
        .fold(0usize, |total, &byte| total << 7 | usize::from(byte));
    mp3.push(&INPUT_MP3[10..10 + old_size + 4]).unwrap();
    assert_eq!(mp3.format(), None, "a frame header alone is not a frame");
    mp3.push(&INPUT_MP3[10 + old_size + 4..]).unwrap();
    assert_eq!(mp3.format(), Some(Format::Mp3));
    assert_eq!(Format::Flac.mime(), "audio/flac");
    assert_eq!(Format::Mp3.extension(), "mp3");
}

#[test]
fn drops_empty_or_oversized_covers_and_blank_fields() {
    let mut big = tags();
    big.cover = Some(Picture {
        mime: "image/jpeg".into(),
        data: vec![0; MAX_PICTURE_BYTES + 1],
    });
    let out = tag_bytes(big, INPUT_FLAC).unwrap();
    let kinds: Vec<u8> = flac_blocks(&out).iter().map(|(kind, _)| *kind).collect();
    assert_eq!(kinds, [0, 3, 4]);

    let sparse = Tags {
        title: Some("  ".into()),
        artists: vec![" ".into()],
        track_number: Some(0),
        isrc: Some("USABC2600001".into()),
        ..Tags::default()
    };
    let out = tag_bytes(sparse, INPUT_FLAC).unwrap();
    let blocks = flac_blocks(&out);
    assert_eq!(comments(&blocks[2].1).1, ["ISRC=USABC2600001"]);
}

#[test]
fn reads_jpeg_and_png_dimensions() {
    assert_eq!(picture_size(COVER), (2, 3));
    let jpeg = [
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x02, 0x58,
        0x03, 0x20, 0x03,
    ];
    assert_eq!(picture_size(&jpeg), (800, 600));
    assert_eq!(picture_size(b"not an image"), (0, 0));
}

/// `fLaC` + STREAMINFO from the fixture, then `blocks`, then `audio`.
fn flac_with(blocks: &[(u8, Vec<u8>)], audio: &[u8]) -> Vec<u8> {
    let mut file = b"fLaC".to_vec();
    file.push(0);
    file.extend_from_slice(&INPUT_FLAC[5..42]);
    for (index, (kind, body)) in blocks.iter().enumerate() {
        let last = if index + 1 == blocks.len() { 0x80 } else { 0 };
        file.push(kind | last);
        file.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
        file.extend_from_slice(body);
    }
    file.extend_from_slice(audio);
    file
}

fn vorbis_comment(vendor: &[u8], fields: &[&[u8]]) -> Vec<u8> {
    let mut block = (vendor.len() as u32).to_le_bytes().to_vec();
    block.extend_from_slice(vendor);
    block.extend((fields.len() as u32).to_le_bytes());
    for field in fields {
        block.extend((field.len() as u32).to_le_bytes());
        block.extend_from_slice(field);
    }
    block
}

#[test]
fn streams_kept_flac_blocks_without_holding_them() {
    let application = vec![7u8; 3 << 20];
    let file = flac_with(
        &[(2, application.clone()), (1, vec![0; 100])],
        b"\xFF\xF8audio",
    );
    let mut tagger = Tagger::new(tags());
    let first = tagger.push(&file[..42 + 4 + 1000]).unwrap();
    assert_eq!(
        first.len(),
        42 + 4 + 1000,
        "block bytes come out as they arrive"
    );
    let mut out = first;
    for chunk in file[42 + 4 + 1000..].chunks(64 * 1024) {
        let emitted = tagger.push(chunk).unwrap();
        assert!(
            emitted.len() <= chunk.len() + 64 * 1024,
            "nothing accumulates"
        );
        out.extend(emitted);
    }
    out.extend(tagger.finish().unwrap());
    let blocks = flac_blocks(&out);
    let kinds: Vec<u8> = blocks.iter().map(|(kind, _)| *kind).collect();
    assert_eq!(kinds, [0, 2, 4, 6]);
    assert!(blocks[1].1 == application);
    assert!(out.ends_with(b"\xFF\xF8audio"));
}

#[test]
fn keeps_vendor_and_channel_mask_from_any_size_of_old_comment() {
    let big = vec![b'x'; 2 << 20];
    let mut huge_field = b"COMMENT=".to_vec();
    huge_field.extend_from_slice(&big);
    let old = vorbis_comment(
        b"encoder 1.0",
        &[
            b"TITLE=Old",
            &huge_field,
            b"WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x8",
            b"ARTIST=Stale",
        ],
    );
    let file = flac_with(&[(4, old)], b"\xFF\xF8audio");
    for size in [1, 5, 4096, file.len()] {
        let out = chunked_with(&file, size, tags());
        let blocks = flac_blocks(&out);
        let (vendor, fields) = comments(&blocks[1].1);
        assert_eq!(vendor, "encoder 1.0");
        assert_eq!(
            fields.last().map(String::as_str),
            Some("WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x8")
        );
        assert!(!fields
            .iter()
            .any(|field| field == "TITLE=Old" || field.starts_with("COMMENT=")));
    }
}

fn chunked_with(audio: &[u8], size: usize, tags: Tags) -> Vec<u8> {
    let mut tagger = Tagger::new(tags);
    let mut out = Vec::new();
    for chunk in audio.chunks(size) {
        out.extend(tagger.push(chunk).unwrap());
    }
    out.extend(tagger.finish().unwrap());
    out
}

#[test]
fn rejects_streams_that_are_not_flac_or_layer_3() {
    // AAC in ADTS shares the MPEG sync word but is layer 0.
    let adts = [0xFF, 0xF1, 0x50, 0x80, 0x02, 0x1F, 0xFC, 0, 0, 0];
    assert_eq!(tag_bytes(tags(), &adts), Err(TagError::UnknownFormat));
    let mut after_tag = INPUT_MP3[..10].to_vec();
    after_tag[6..10].copy_from_slice(&[0, 0, 0, 0]);
    after_tag.extend_from_slice(&adts);
    assert_eq!(tag_bytes(tags(), &after_tag), Err(TagError::UnknownFormat));
    assert_eq!(tag_bytes(tags(), b"ID3\x04"), Err(TagError::Truncated));

    let mut bad_streaminfo = INPUT_FLAC.to_vec();
    bad_streaminfo[18..21].copy_from_slice(&[0, 0, 0]);
    assert_eq!(
        tag_bytes(tags(), &bad_streaminfo),
        Err(TagError::InvalidFlac)
    );
    let mut short_streaminfo = INPUT_FLAC.to_vec();
    short_streaminfo[7] = 33;
    assert_eq!(
        tag_bytes(tags(), &short_streaminfo),
        Err(TagError::InvalidFlac)
    );
}

#[test]
fn keeps_one_channel_mask_and_refuses_oversized_tags() {
    let mask: &[u8] = b"WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x8";
    let old = vorbis_comment(b"v", &[mask, mask, mask]);
    let out = tag_bytes(tags(), &flac_with(&[(4, old)], b"\xFF\xF8audio")).unwrap();
    let fields = comments(&flac_blocks(&out)[1].1).1;
    assert_eq!(
        fields
            .iter()
            .filter(|field| field.as_bytes() == mask)
            .count(),
        1
    );

    let huge = Tags {
        title: Some("x".repeat(1 << 24)),
        ..Tags::default()
    };
    assert_eq!(tag_bytes(huge, INPUT_FLAC), Err(TagError::TagsTooLarge));
}

#[test]
fn rejects_invalid_sample_depth_and_reserved_mpeg_emphasis() {
    let mut one_bit = INPUT_FLAC.to_vec();
    // Bits per sample - 1 spans the last bit of byte 12 and the top nibble of byte 13.
    one_bit[8 + 12] &= 0xFE;
    one_bit[8 + 13] &= 0x0F;
    assert_eq!(tag_bytes(tags(), &one_bit), Err(TagError::InvalidFlac));

    let mut reserved = b"ID3\x04\x00\x00\x00\x00\x00\x00".to_vec();
    reserved.extend([0xFF, 0xFB, 0x90, 0x02]);
    reserved.extend([0; 400]);
    assert_eq!(tag_bytes(tags(), &reserved), Err(TagError::UnknownFormat));
}

#[test]
fn keeps_a_final_frame_that_happens_to_contain_tag_at_the_id3v1_offset() {
    // MPEG-1 Layer III, 32 kbps, 32 kHz, no padding: 144 bytes per frame.
    let frame = |fill: u8| {
        let mut frame = vec![0xFF, 0xFB, 0x18, 0x00];
        frame.resize(144, fill);
        frame
    };
    let mut audio = [frame(1), frame(2), frame(3)].concat();
    let mut last = frame(4);
    last[16..19].copy_from_slice(b"TAG");
    audio.extend(&last);
    assert_eq!(&audio[audio.len() - 128..audio.len() - 125], b"TAG");
    let out = tag_bytes(tags(), &audio).unwrap();
    assert!(out.ends_with(&audio), "no audio dropped");

    let mut tagged = audio.clone();
    let mut id3v1 = b"TAG".to_vec();
    id3v1.resize(128, b' ');
    tagged.extend(&id3v1);
    let out = tag_bytes(tags(), &tagged).unwrap();
    assert!(out.ends_with(&audio), "a real ID3v1 tag is still dropped");
}

#[test]
fn drops_a_cover_whose_picture_block_would_overflow() {
    let mut big = tags();
    big.cover = Some(Picture {
        mime: format!("image/jpeg;{}", "x".repeat(2048)),
        data: vec![0; MAX_PICTURE_BYTES],
    });
    let out = tag_bytes(big, INPUT_FLAC).unwrap();
    let kinds: Vec<u8> = flac_blocks(&out).iter().map(|(kind, _)| *kind).collect();
    assert_eq!(kinds, [0, 3, 4]);
}

#[test]
fn skips_unusable_replaygain_and_blank_work() {
    for (gain, peak) in [(f64::NAN, f64::INFINITY), (f64::NEG_INFINITY, -1.0)] {
        let mut sparse = tags();
        sparse.work = Some("  ".into());
        sparse.replaygain_track_gain = Some(gain);
        sparse.replaygain_track_peak = Some(peak);
        let flac = tag_bytes(sparse.clone(), INPUT_FLAC).unwrap();
        let (_, fields) = comments(&flac_blocks(&flac)[2].1);
        assert!(fields
            .iter()
            .all(|field| !field.starts_with("WORK=") && !field.starts_with("REPLAYGAIN_")));
        let mp3 = tag_bytes(sparse, INPUT_MP3).unwrap();
        for needle in [&b"TIT1"[..], b"REPLAYGAIN"] {
            assert!(!mp3.windows(needle.len()).any(|window| window == needle));
        }
    }
}

#[test]
fn owned_chunks_tag_like_borrowed_chunks_and_audio_is_not_copied() {
    for size in [1, 7, 4096, INPUT_FLAC.len()] {
        for audio in [INPUT_FLAC, INPUT_MP3] {
            let mut borrowed = Tagger::new(tags());
            let mut owned = Tagger::new(tags());
            let (mut expected, mut actual) = (Vec::new(), Vec::new());
            for chunk in audio.chunks(size) {
                expected.extend(borrowed.push(chunk).unwrap());
                actual.extend(owned.push_owned(chunk.to_vec()).unwrap());
                assert!(owned.push_owned(Vec::new()).unwrap().is_empty());
            }
            expected.extend(borrowed.finish().unwrap());
            actual.extend(owned.finish().unwrap());
            assert_eq!(actual, expected, "chunk size {size}");
        }
    }
    let mut tagger = Tagger::new(tags());
    tagger.push_owned(INPUT_FLAC.to_vec()).unwrap();
    let chunk = vec![0x5A; 4096];
    let address = chunk.as_ptr();
    let out = tagger.push_owned(chunk).unwrap();
    assert_eq!(out.as_ptr(), address);
    assert_eq!(out.len(), 4096);
}

#[test]
fn fingerprint_follows_what_the_writers_emit() {
    let base = tags();
    assert_eq!(base.fingerprint(), tags().fingerprint());
    assert_eq!(base.fingerprint().len(), 32);
    let changed = |edit: &dyn Fn(&mut Tags)| {
        let mut other = tags();
        edit(&mut other);
        assert_ne!(base.fingerprint(), other.fingerprint());
    };
    changed(&|t| t.title = Some("Other".into()));
    changed(&|t| t.artists = vec!["Ana Ruiz, The Övertones".into()]);
    changed(&|t| t.replaygain_track_gain = Some(-6.0));
    changed(&|t| t.work = None);
    changed(&|t| t.cover = None);
    changed(&|t| t.cover.as_mut().unwrap().data.push(0));
    // Input the writers drop does not change the file, so it does not change the digest.
    let mut same = tags();
    same.title = Some("  Night Drive (Live)  ".into());
    same.label = Some("Example Records".into());
    same.genre = Some(" Pop".into());
    same.copyright = Some("2026 Example Records".into());
    same.replaygain_track_gain = Some(-5.931);
    assert_eq!(base.fingerprint(), same.fingerprint());
    let mut oversized = tags();
    oversized.cover = Some(Picture {
        mime: "image/png".into(),
        data: vec![0; MAX_PICTURE_BYTES + 1],
    });
    let mut none = tags();
    none.cover = None;
    assert_eq!(oversized.fingerprint(), none.fingerprint());
}

#[test]
fn writer_output_changes_need_a_new_tagger_revision() {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(TAGGER_REVISION.to_be_bytes());
    for name in ["tagged.flac", "tagged.mp3"] {
        hash.update(
            std::fs::read(format!(
                "{}/src/tagger/testdata/{name}",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap(),
        );
    }
    let digest: String = hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(
        digest, "24175c8fdda3994bd3551f96fcdc373ef009fc14103c1771c07ade5efff732ad",
        "the golden tagged files changed: bump TAGGER_REVISION, then update this digest"
    );
}
