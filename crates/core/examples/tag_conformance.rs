//! Emits conformance samples for the external readers in .github/scripts/tag_conformance.py.

use std::io::{BufReader, Read, Write};
use std::path::Path;
use std::{env, fs, io};

use catalog_core::catalog::{tags::track_tags, upstream::Album, upstream::Track};
use catalog_core::tagger::{Format, Picture, Tagger};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = env::args_os().nth(1).expect("fixture directory");
    let dir = Path::new(&dir);
    let track: Track = serde_json::from_str(include_str!("tag_conformance/track.json"))?;
    let album: Album = serde_json::from_str(include_str!("tag_conformance/album.json"))?;
    for (format, case) in [
        (Format::Flac, "normal"),
        (Format::Flac, "missing"),
        (Format::Flac, "at-limit"),
        (Format::Flac, "oversized"),
        (Format::Mp3, "normal"),
        (Format::Mp3, "missing"),
    ] {
        let extension = format.extension();
        let mut tags = track_tags(&track, Some(&album));
        if case != "missing" {
            tags.cover = Some(Picture {
                mime: "image/png".into(),
                data: fs::read(dir.join(format!("{case}.png")))?,
            });
        }
        let mut tagger = Tagger::new(tags);
        let mut input = BufReader::new(fs::File::open(dir.join(format!("old.{extension}")))?);
        let mut output = fs::File::create(dir.join(format!("{case}.{extension}")))?;
        let mut buffer = [0; 4096];
        for size in [1, 2, 7, 127, 4096].into_iter().cycle() {
            let count = input.read(&mut buffer[..size])?;
            if count == 0 {
                break;
            }
            output.write_all(&tagger.push(&buffer[..count])?)?;
        }
        if tagger.format() != Some(format) {
            return Err(
                io::Error::other(format!("format detection failed for {extension}")).into(),
            );
        }
        output.write_all(&tagger.finish()?)?;
    }
    Ok(())
}
