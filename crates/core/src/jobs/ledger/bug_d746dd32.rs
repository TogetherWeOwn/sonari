use crate::catalog::{tags::track_tags, upstream::Track, Resource};
use crate::jobs::{plan, CreateRequest, Job};
use crate::resolve::Kind;
use crate::tagger::tag_bytes;
use serde_json::json;

fn delivered_album(lookup_version: Option<&str>) -> String {
    let request = CreateRequest::parse(
        br#"{"type":"album","id":"820001","quality":6,"track_ids":["82011"]}"#,
    )
    .unwrap();
    let mut track = json!({
        "id": 82011, "title": "Coda", "isrc": "ZZSYN2604001",
        "media_number": 1, "track_number": 1
    });
    let mut album = json!({
        "id": "820001", "title": "Rooms", "upc": "0600123000118",
        "media_count": 1, "tracks_count": 1
    });
    let mut release = album.clone();
    release["version"] = json!("Deluxe");
    release["tracks"] = json!({"items": [track]});
    let metadata = Resource::Entity(Kind::Album)
        .normalize(&release.to_string())
        .unwrap()
        .unwrap();
    let plan = plan(
        request.kind,
        &request.id,
        &metadata,
        request.track_ids.as_ref(),
    )
    .unwrap();
    let job = Job::new("job".into(), "owner".into(), &request, plan, 0);

    if let Some(version) = lookup_version {
        album["version"] = json!(version);
    }
    track["album"] = album;
    let source: Track = serde_json::from_value(track).unwrap();
    // The worker only requests supplemental album metadata for multiple discs.
    let tags = job
        .delivery_tags(0, &source, track_tags(&source, None))
        .unwrap()
        .into_tags();
    let flac = tag_bytes(tags, include_bytes!("../../tagger/testdata/input.flac")).unwrap();

    // The Vorbis comment length includes the field name and equals sign.
    let key = b"ALBUM=";
    let start = flac.windows(key.len()).position(|w| w == key).unwrap();
    let len = u32::from_le_bytes(flac[start - 4..start].try_into().unwrap()) as usize;
    String::from_utf8(flac[start + key.len()..start + len].to_vec()).unwrap()
}

#[test]
fn album_tag_includes_the_edition_when_the_track_lookup_supplies_it() {
    assert_eq!(delivered_album(Some("Deluxe")), "Rooms (Deluxe)");
}

/// bug d746dd32: Keep the album edition when the track lookup omits it.
#[test]
fn bug_d746dd32_keep_the_album_edition_when_the_track_lookup_omits_it() {
    assert_eq!(delivered_album(None), "Rooms (Deluxe)", "bug d746dd32");
}
