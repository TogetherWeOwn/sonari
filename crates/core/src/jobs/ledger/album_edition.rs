use crate::catalog::{tags::track_tags, upstream::Track, Resource};
use crate::jobs::{plan, CreateRequest, Job};
use crate::resolve::Kind;
use crate::tagger::tag_bytes;
use serde_json::json;

#[test]
fn lookup_edition_wins_even_when_the_tag_matches_the_planned_title() {
    let request = CreateRequest::parse(br#"{"type":"album","id":"820001","quality":6}"#).unwrap();
    let mut track = json!({"id": 82011, "title": "Coda", "track_number": 1});
    let release = json!({
        "id": "820001", "title": "Rooms (Live)", "version": "Deluxe",
        "media_count": 1, "tracks_count": 1, "tracks": {"items": [track]}
    });
    let metadata = Resource::Entity(Kind::Album)
        .normalize(&release.to_string())
        .unwrap()
        .unwrap();
    let plan = plan(request.kind, &request.id, &metadata, None).unwrap();
    let job = Job::new("job".into(), "owner".into(), &request, plan, 0);

    track["album"] = json!({"id": "820001", "title": "Rooms", "version": "Live"});
    let source: Track = serde_json::from_value(track).unwrap();
    let tags = job
        .delivery_tags(0, &source, track_tags(&source, None))
        .unwrap()
        .into_tags();
    let flac = tag_bytes(tags, include_bytes!("../../tagger/testdata/input.flac")).unwrap();
    let start = flac.windows(6).position(|w| w == b"ALBUM=").unwrap();
    let len = u32::from_le_bytes(flac[start - 4..start].try_into().unwrap()) as usize;
    assert_eq!(
        std::str::from_utf8(&flac[start..start + len]).unwrap(),
        "ALBUM=Rooms (Live)"
    );
}
