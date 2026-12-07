#!/usr/bin/env python3
"""Verify streamed FLAC and ID3v2.4 fixtures with independent readers."""

import json
import shutil
import struct
import subprocess
import tempfile
import zlib
from pathlib import Path

from mutagen.flac import FLAC
from mutagen.id3 import APIC, ID3

ROOT = Path(__file__).resolve().parents[2]
FIXTURES = ROOT / "crates/core/src/tagger/testdata"
FLAC_BLOCK_LIMIT = (1 << 24) - 1
COVER_LIMIT = FLAC_BLOCK_LIMIT - 1024
TITLE = "ليل — 夜の歌 🎵 (Live)"
ARTISTS = ["Björk", "אור"]
COMPOSERS = ["Zoë", "يوسف", "李"]
ISRC = "XYABC2600001"
UPC = "0123456789012"
WORK = "Fixture Suite No. 1"
REPLAYGAIN_GAIN = "-5.93 dB"
REPLAYGAIN_PEAK = "0.987654"


def run(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True, encoding="utf-8")


def png_with_size(png, size):
    # Pad using a valid ancillary PNG chunk before IEND, with its own length and CRC.
    assert png[-8:-4] == b"IEND"
    payload = b"raNd" + bytes(size - len(png) - 12)
    return png[:-12] + struct.pack(">I", len(payload) - 4) + payload + struct.pack(
        ">I", zlib.crc32(payload)
    ) + png[-12:]


def flac_blocks(data):
    assert data.startswith(b"fLaC")
    offset = 4
    blocks = []
    while True:
        flags = data[offset]
        size = int.from_bytes(data[offset + 1:offset + 4], "big")
        start = offset + 4
        offset = start + size
        blocks.append((flags & 127, memoryview(data)[start:offset]))
        if flags & 128:
            return blocks, offset


def probe(path, codec, has_cover):
    data = json.loads(run(
        "ffprobe", "-v", "error", "-show_entries",
        "stream=codec_name,codec_type,width,height:format_tags", "-of", "json", path,
    ))
    audio = [stream["codec_name"] for stream in data["streams"] if stream["codec_type"] == "audio"]
    pictures = [
        (stream["codec_name"], stream["width"], stream["height"])
        for stream in data["streams"] if stream["codec_type"] == "video"
    ]
    assert audio == [codec], (path, audio)
    assert pictures == ([("png", 2, 3)] if has_cover else []), (path, pictures)
    assert {key.lower(): value for key, value in data["format"]["tags"].items()}["title"] == TITLE


def check_flac(path, source, cover):
    original, old_offset = flac_blocks(source)
    data = path.read_bytes()
    blocks, offset = flac_blocks(data)
    assert [kind for kind, _ in original] == [0, 3, 4, 6, 1]
    assert [kind for kind, _ in blocks] == ([0, 3, 4, 6] if cover else [0, 3, 4]), path
    assert blocks[:2] == original[:2], "STREAMINFO and SEEKTABLE preserved"
    assert data[offset:] == source[old_offset:] and offset < len(data), path

    tags = FLAC(path)
    assert dict(tags) == {
        "title": [TITLE], "artist": [", ".join(ARTISTS)], "artists": ARTISTS,
        "album": ["Fixtüre Album"], "albumartist": ["Björk"], "composer": COMPOSERS,
        "isrc": [ISRC], "upc": [UPC], "barcode": [UPC], "label": ["Fixture Records"],
        "copyright": ["© 2026 Fixture Records"], "genre": ["Jazz"], "date": ["2026-01-02"],
        "tracknumber": ["2"], "tracktotal": ["2"], "discnumber": ["2"], "disctotal": ["2"],
        "work": [WORK], "replaygain_track_gain": [REPLAYGAIN_GAIN],
        "replaygain_track_peak": [REPLAYGAIN_PEAK],
    }, tags.tags
    if cover:
        picture, = tags.pictures
        assert (picture.type, picture.mime, picture.width, picture.height) == (3, "image/png", 2, 3)
        assert picture.data == cover
        assert len(blocks[-1][1]) == len(cover) + 32 + len("image/png") <= FLAC_BLOCK_LIMIT
    else:
        assert tags.pictures == []

    assert run("metaflac", "--no-utf8-convert", "--show-tag=TITLE", path).splitlines() == [
        f"TITLE={TITLE}"
    ]
    run("flac", "--silent", "--test", path)
    probe(path, "flac", cover is not None)


def check_mp3(path, source, frames, cover):
    data = path.read_bytes()
    tags = ID3(path, translate=False, load_v1=False)
    assert tags.version == (2, 4, 0), tags.version
    assert frames and data[tags.size:] == frames, path
    expected = {
        "TIT2": [TITLE], "TPE1": [", ".join(ARTISTS)], "TXXX:ARTISTS": ARTISTS,
        "TALB": ["Fixtüre Album"], "TPE2": ["Björk"], "TCOM": COMPOSERS,
        "TSRC": [ISRC], "TXXX:ISRC": [ISRC], "TXXX:UPC": [UPC], "TXXX:BARCODE": [UPC],
        "TPUB": ["Fixture Records"], "TCOP": ["© 2026 Fixture Records"], "TCON": ["Jazz"],
        "TRCK": ["2/2"], "TPOS": ["2/2"], "TDRC": ["2026-01-02"], "TIT1": [WORK],
        "TXXX:REPLAYGAIN_TRACK_GAIN": [REPLAYGAIN_GAIN],
        "TXXX:REPLAYGAIN_TRACK_PEAK": [REPLAYGAIN_PEAK],
    }
    assert {key: list(map(str, frame.text)) for key, frame in tags.items()
            if frame.FrameID != "APIC"} == expected, tags.pprint()
    if cover:
        picture, = tags.getall("APIC")
        assert (picture.type, picture.mime) == (3, "image/png")
        assert picture.data == cover and picture.data != source.getall("APIC")[0].data
    else:
        assert tags.getall("APIC") == []
    probe(path, "mp3", cover is not None)


def main():
    with tempfile.TemporaryDirectory(prefix="tag-conformance-") as directory:
        directory = Path(directory)
        png = (FIXTURES / "cover.png").read_bytes()
        covers = {
            "normal": png_with_size(png, len(png) + 12),
            "at-limit": png_with_size(png, COVER_LIMIT),
            "oversized": png_with_size(png, COVER_LIMIT + 1),
        }
        for name, cover in covers.items():
            (directory / f"{name}.png").write_bytes(cover)

        old_flac = FIXTURES / "input.flac"
        assert FLAC(old_flac).pictures[0].data == png
        shutil.copyfile(old_flac, directory / "old.flac")
        old_mp3 = directory / "old.mp3"
        shutil.copyfile(FIXTURES / "input.mp3", old_mp3)
        old_tags = ID3(old_mp3)
        old_tags.add(APIC(mime="image/png", type=3, desc="Upstream cover", data=png))
        old_tags.save(old_mp3, v2_version=3)
        old_tags = ID3(old_mp3, translate=False, load_v1=False)
        mp3 = old_mp3.read_bytes()
        assert old_tags.version == (2, 3, 0) and mp3[-128:-125] == b"TAG"
        assert "Stale" in str(old_tags["TPE1"])

        subprocess.run(
            ["cargo", "+stable", "run", "--locked", "-p", "catalog-core",
             "--example", "tag_conformance", "--", directory],
            check=True, cwd=ROOT,
        )
        flac = old_flac.read_bytes()
        for name in ("normal", "missing", "at-limit", "oversized"):
            cover = None if name == "oversized" else covers.get(name)
            check_flac(directory / f"{name}.flac", flac, cover)
        for name in ("normal", "missing"):
            check_mp3(directory / f"{name}.mp3", old_tags, mp3[old_tags.size:-128], covers.get(name))
    print("Validated four FLAC and two MP3 streaming fixtures with unchanged audio frames")


if __name__ == "__main__":
    main()
