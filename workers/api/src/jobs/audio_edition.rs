use catalog_core::catalog::{
    tags::track_tags,
    upstream::{Album, Track},
};
use catalog_core::jobs::{plan, CreateRequest, Job};
use catalog_core::tagger::tag_bytes;
use serde_json::json;

use super::tests::retained_store;

fn album(id: &str, title: &str, version: Option<&str>) -> (Job, Track) {
    let request = CreateRequest::parse(
        json!({"type": "album", "id": id, "quality": 6})
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    let mut track = json!({
        "id": 82011, "title": "Coda", "isrc": "ZZSYN2604001", "track_number": 1
    });
    let release = json!({
        "id": id, "title": title, "version": version, "upc": "0600123000118",
        "tracks": {"items": [track]}
    });
    let plan = plan(request.kind, id, &release, None).unwrap();
    track["album"] = json!({"id": id, "title": title, "upc": "0600123000118"});
    (
        Job::new(id.into(), "owner".into(), &request, plan, 0),
        serde_json::from_value(track).unwrap(),
    )
}

fn tagged(job: &Job, track: &Track, extra: Option<&Album>) -> Vec<u8> {
    let tags = job
        .delivery_tags(0, track, track_tags(track, extra))
        .unwrap();
    tag_bytes(
        tags.into_tags(),
        include_bytes!("../../../../crates/core/src/tagger/testdata/input.flac"),
    )
    .unwrap()
}

fn album_tag(flac: &[u8]) -> String {
    let key = b"ALBUM=";
    let start = flac.windows(key.len()).position(|w| w == key).unwrap();
    let len = u32::from_le_bytes(flac[start - 4..start].try_into().unwrap()) as usize;
    String::from_utf8(flac[start + key.len()..start + len].to_vec()).unwrap()
}

#[test]
fn retained_copies_keep_each_edition_in_either_order() {
    let (standard, track) = album("820002", "Rooms", None);
    let (deluxe, mut lookup) = album("820001", "Rooms", Some("Deluxe"));
    let plain = tagged(&standard, &track, None);
    for version in [None, Some("Deluxe")] {
        lookup.album.as_mut().unwrap().version = version.map(str::to_owned);
        let edition = tagged(&deluxe, &lookup, None);
        let first = retained_store();
        let second = retained_store();
        assert_eq!(
            [
                album_tag(first(&deluxe, &edition)),
                album_tag(first(&standard, &plain)),
                album_tag(second(&standard, &plain)),
                album_tag(second(&deluxe, &edition)),
            ],
            ["Rooms (Deluxe)", "Rooms", "Rooms", "Rooms (Deluxe)"],
            "lookup version {version:?}"
        );
    }
}

#[test]
fn plain_album_keeps_its_retained_file_name() {
    let (job, _) = album("820002", "Rooms", None);
    assert_eq!(
        job.audio_key(0).unwrap(),
        "audio/v3/82011/6/ZZSYN2604001/upc-600123000118/1/1"
    );
}

#[test]
fn an_explicit_version_wins_even_when_the_tag_matches_the_plain_title() {
    let (job, mut track) = album("820001", "Rooms (Live)", Some("Deluxe"));
    let live: Album = serde_json::from_value(json!({
        "id": "820001", "title": "Rooms", "version": "Live", "media_count": 2
    }))
    .unwrap();
    track.album.as_mut().unwrap().media_count = Some(2);
    assert_eq!(
        album_tag(&tagged(&job, &track, Some(&live))),
        "Rooms (Live)"
    );
    track.album = Some(Box::new(live));
    assert_eq!(album_tag(&tagged(&job, &track, None)), "Rooms (Live)");
}
