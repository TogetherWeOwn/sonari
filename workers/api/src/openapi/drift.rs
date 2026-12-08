//! Feeds synthetic upstream bodies and job states through the real response builders and
//! checks each body against the strict spec, so a renamed, added, dropped or retyped field
//! fails here before a caller sees it.
//!
//! Scope: health, catalog entities and pages, search, match, batch match, jobs and file
//! links (job lists are checked in `jobs::list`). Meta, library, profile, key and ops
//! responses are not exercised here yet.

use catalog_core::catalog::matching::{rank, Identity, Match, Preferences};
use catalog_core::catalog::Resource;
use catalog_core::jobs::{
    plan, CallbackState, CreateRequest, Job, JobKind, JobStatus, Meta, SourceVersion, StoredFile,
    TaskState, TransferCheckpoint, UploadCheckpoint, PART_BYTES,
};
use catalog_core::resolve::Kind;
use serde_json::{json, Value};
use worker::Url;

use super::contract::assert_response;
use crate::ApiError;

/// The fewest fields every upstream entity needs; everything optional stays absent.
const SPARSE: &str = r#"{"id": 1, "title": "Sparse", "name": "Sparse"}"#;

const ALBUM: &str = r#"{
    "id": "alb1", "title": "Synthetic release", "version": "Deluxe",
    "artist": {"id": 5, "name": "Performer"},
    "artists": [
        {"id": 5, "name": "Performer", "roles": ["main-artist"]},
        {"id": 6, "name": "Guest", "roles": ["featured-artist"]},
        {"id": 7, "name": "Writer", "roles": ["composer"]}
    ],
    "composer": {"id": 7, "name": "Writer"},
    "performers": "Performer, MainArtist - Writer, Composer",
    "upc": "0035100000000", "copyright": "2021 Example",
    "label": {"id": 9, "name": "Label"}, "genre": {"id": 2, "name": "Jazz"},
    "maximum_bit_depth": 24, "maximum_sampling_rate": 96, "maximum_channel_count": 2,
    "hires": true, "hires_streamable": true, "streamable": true, "downloadable": true,
    "release_date_original": "2021-01-01", "release_date_download": "2021-01-02",
    "release_date_stream": "2021-01-03", "released_at": 1609459200,
    "duration": 312, "parental_warning": true, "tracks_count": 2, "media_count": 1,
    "image": {"small": "https://images.example/a_230.jpg", "thumbnail": "https://images.example/a_50.jpg", "large": "https://images.example/a_600.jpg", "back": "https://images.example/a_back.jpg"},
    "goodies": [{"name": "Booklet", "url": "https://images.example/booklet.pdf"}, {"name": "Empty", "url": ""}],
    "awards": [{"name": "Award", "awarded_at": 1609459200}, {"name": "Other", "awarded_at": "2021-02-01"}],
    "tracks": {"offset": 0, "limit": 50, "total": 2, "items": [
        {"id": 21, "title": "First", "isrc": "XYABC2100001", "media_number": 1, "track_number": 1,
         "duration": 200, "parental_warning": false, "work": "Suite",
         "performers": "Performer, MainArtist",
         "audio_info": {"replaygain_track_gain": -5.5, "replaygain_track_peak": 0.98},
         "maximum_bit_depth": 16, "maximum_sampling_rate": 44.1},
        {"id": 22, "title": "Second", "physical_support": {"media_number": 1, "track_number": 2}}
    ]}
}"#;

const TRACK: &str = r#"{
    "id": 21, "title": "First", "version": "Live", "isrc": "XYABC2100001",
    "performer": {"id": 5, "name": "Performer"},
    "performers": "Performer, MainArtist - Writer, Composer, Lyricist",
    "work": "Suite", "copyright": "2021 Example",
    "media_number": 1, "track_number": 1, "duration": 200, "parental_warning": false,
    "maximum_bit_depth": 24, "maximum_sampling_rate": 96, "hires": true,
    "audio_info": {"replaygain_track_gain": -5.5, "replaygain_track_peak": 1},
    "album": {"id": "alb1", "title": "Synthetic release", "upc": "0035100000000",
              "label": {"id": 9, "name": "Label"}, "genre": {"id": 2, "name": "Jazz"},
              "image": {"large": "https://images.example/a_600.jpg"},
              "release_date_original": "2021-01-01"}
}"#;

const ARTIST: &str = r#"{
    "id": 5, "name": "Performer", "albums_count": 1,
    "image": {"small": "https://images.example/p_200.jpg", "large": "https://images.example/p_600.jpg"},
    "biography": {"summary": "Short", "content": "Long", "source": "Example", "language": "en"},
    "similar_artist_ids": [6, 7],
    "albums": {"offset": 0, "limit": 25, "total": 1, "items": [{"id": "alb1", "title": "Synthetic release"}]}
}"#;

const PLAYLIST: &str = r#"{
    "id": 42, "name": "Mix", "is_public": true, "description": "Picks",
    "owner": {"id": 3, "name": "Curator"}, "duration": 400, "tracks_count": 1,
    "images300": ["https://images.example/p1_300.jpg"],
    "tracks": {"offset": 0, "limit": 50, "total": 1, "items": [{"id": 21, "title": "First"}]}
}"#;

const LABEL: &str = r#"{
    "id": 9, "name": "Label", "description": "Independent", "albums_count": 1,
    "image": {"large": "https://images.example/l_600.jpg"},
    "albums": {"offset": 0, "limit": 25, "total": 1, "items": [{"id": "alb1", "title": "Synthetic release"}]}
}"#;

fn normalize(resource: Resource, body: &str) -> Value {
    resource.normalize(body).unwrap().unwrap()
}

#[test]
fn health_matches_the_spec() {
    for commit in [Some("0123abc"), None] {
        assert_response(
            "get",
            "/health",
            200,
            &crate::health_body("Example", commit),
        );
    }
}

#[test]
fn catalog_entities_match_the_spec() {
    for (path, kind, rich) in [
        ("/v1/albums/{id}", Kind::Album, ALBUM),
        ("/v1/tracks/{id}", Kind::Track, TRACK),
        ("/v1/artists/{id}", Kind::Artist, ARTIST),
        ("/v1/playlists/{id}", Kind::Playlist, PLAYLIST),
        ("/v1/labels/{id}", Kind::Label, LABEL),
    ] {
        for body in [rich, SPARSE] {
            assert_response("get", path, 200, &normalize(Resource::Entity(kind), body));
        }
    }
}

#[test]
fn catalog_pages_match_the_spec() {
    let albums =
        format!(r#"{{"offset": 0, "limit": 2, "total": 9, "items": [{ALBUM}, {SPARSE}]}}"#);
    let search = format!(
        r#"{{"albums": {albums},
            "tracks": {{"offset": 0, "limit": 2, "total": 1, "items": [{TRACK}]}},
            "artists": {{"offset": 0, "limit": 2, "total": 1, "items": [{ARTIST}]}},
            "playlists": {{"offset": 0, "limit": 2, "total": 2, "items": [{PLAYLIST}, {{"id": 43, "name": "Hidden", "is_public": false}}]}}}}"#
    );
    for kind in [Kind::Album, Kind::Track, Kind::Artist, Kind::Playlist] {
        assert_response(
            "get",
            "/v1/search",
            200,
            &normalize(Resource::Search(kind), &search),
        );
    }
    let releases = format!(r#"{{"releases": {albums}}}"#);
    assert_response(
        "get",
        "/v1/artists/{id}/albums",
        200,
        &normalize(Resource::ArtistReleases, &releases),
    );
    let featured = format!(r#"{{"albums": {albums}}}"#);
    assert_response(
        "get",
        "/v1/featured",
        200,
        &normalize(Resource::Featured, &featured),
    );
    let genres = r##"{"genres": {"offset": 0, "limit": 25, "total": 2, "items": [
        {"id": 2, "name": "Jazz", "color": "#123456", "image": {"large": "https://images.example/g.jpg"}},
        {"id": 3, "name": "Bebop", "parent_id": 2}
    ]}}"##;
    assert_response(
        "get",
        "/v1/genres",
        200,
        &normalize(Resource::Genres, genres),
    );
}

fn ranked_match() -> Value {
    let search = format!(
        r#"{{"tracks": {{"offset": 0, "limit": 5, "total": 2, "items": [{TRACK}, {SPARSE}]}}}}"#
    );
    let mut tracks = normalize(Resource::Match(Match::Tracks), &search);
    let preferences = Preferences {
        duration: Some(201),
        explicit: Some(false),
    };
    rank(
        tracks["items"].as_array_mut().unwrap(),
        Identity::Isrc,
        preferences,
    );
    tracks
}

#[test]
fn match_and_batch_match_results_match_the_spec() {
    let tracks = ranked_match();
    assert_response("get", "/v1/match", 200, &tracks);

    let mut release = normalize(Resource::Match(Match::Album), ALBUM);
    rank(
        release["items"].as_array_mut().unwrap(),
        Identity::Upc,
        Preferences::default(),
    );
    assert_eq!(release["items"].as_array().unwrap().len(), 2);
    assert_response("get", "/v1/match", 200, &release);

    let spec = super::document("Example").unwrap();
    let codes = spec["components"]["schemas"]["MatchBatchItemError"]["properties"]["error"]
        ["properties"]["code"]["enum"]
        .as_array()
        .unwrap()
        .clone();
    let mut items = vec![tracks, release, json!({"items": []})];
    for error in ApiError::CATALOG {
        if codes.contains(&json!(error.code())) {
            items.push(crate::match_batch::item_error(
                error.clone(),
                "contract-request",
            ));
            items.push(crate::match_batch::item_error(
                error.clone().with_retry_after(17),
                "contract-request",
            ));
        }
    }
    assert_response("post", "/v1/match/batch", 200, &json!({ "items": items }));
}

fn job(callback: bool) -> Job {
    let request = CreateRequest {
        priority: catalog_core::jobs::Priority::Normal,
        kind: JobKind::Album,
        id: "alb1".to_owned(),
        quality: 27,
        callback_url: callback.then(|| "https://callback.example/done".to_owned()),
        max_retries: Some(3),
        track_ids: None,
    };
    let album: Value = serde_json::from_str(ALBUM).unwrap();
    Job::new(
        "00000000-0000-4000-8000-000000000001".to_owned(),
        "service".to_owned(),
        &request,
        plan(request.kind, &album, None).unwrap(),
        1_700_000_000_000,
    )
}

fn stored(name: &str, content_type: &str, format_id: Option<u8>) -> StoredFile {
    StoredFile {
        name: name.to_owned(),
        bytes: 1_024,
        content_type: content_type.to_owned(),
        format_id,
    }
}

/// Every job status, track and asset outcome, and callback state.
fn job_states() -> Vec<Job> {
    let queued = job(false);
    let mut running = job(true);
    running.tracks[0].state = TaskState::Running;
    running.tracks[0].attempts = 1;
    running.tracks[0].transfer = Some(TransferCheckpoint {
        generation: 1,
        upload_id: "upload".to_owned(),
        source: SourceVersion {
            bytes: PART_BYTES as u64 * 3,
            etag: "source".to_owned(),
            format_id: 27,
        },
        parts: vec!["one".to_owned()],
    });
    running.callback.state = CallbackState::Pending;
    running.callback.next_at = Some(1_700_000_060_000);

    let mut done = job(true);
    for (index, track) in done.tracks.iter_mut().enumerate() {
        track.state = TaskState::Done;
        track.attempts = 2;
        track.retry_count = 1;
        track.last_error_code = Some("upstream_unavailable".to_owned());
        track.file = Some(stored(
            &format!("{:02} - Track.flac", index + 1),
            "audio/flac",
            Some(27),
        ));
    }
    for asset in &mut done.assets {
        asset.state = TaskState::Done;
        asset.file = Some(stored(&asset.name, "image/jpeg", None));
    }
    done.finished_at = Some(1_700_000_100_000);
    done.callback.state = CallbackState::Delivered;
    done.callback.attempts = 1;
    done.callback.last_status = Some(204);

    let mut partial = done.clone();
    partial.tracks[1].state = TaskState::Failed;
    partial.tracks[1].file = None;
    partial.tracks[1].error = Some("track_unavailable".to_owned());
    if let Some(asset) = partial.assets.first_mut() {
        asset.state = TaskState::Failed;
        asset.file = None;
        asset.error = Some("asset_unavailable".to_owned());
    }
    partial.callback.state = CallbackState::Failed;
    partial.callback.attempts = 8;
    partial.callback.last_status = Some(500);

    let mut failed = job(true);
    for track in &mut failed.tracks {
        track.state = TaskState::Failed;
        track.attempts = 3;
        track.error = Some("track_unavailable".to_owned());
    }
    for asset in &mut failed.assets {
        asset.state = TaskState::Failed;
        asset.error = Some("asset_unavailable".to_owned());
    }
    failed.finished_at = Some(1_700_000_100_000);
    failed.callback.state = CallbackState::Failed;
    failed.callback.attempts = 1;
    failed.callback.last_status = Some(503);

    let mut cancelled = job(true);
    cancelled.tracks[0].state = TaskState::Done;
    cancelled.tracks[0].file = Some(stored("01 - Track.flac", "audio/flac", Some(27)));
    assert!(Meta::default().cancel(&mut cancelled, 1_700_000_100_000));
    // Every stage a running track reports, and a track still waiting for its first part.
    let mut stages = job(false);
    for (track, stage) in stages.tracks.iter_mut().zip(0..) {
        track.state = TaskState::Running;
        if stage > 0 {
            track.transfer = running.tracks[0].transfer.clone().map(|mut transfer| {
                transfer.parts = vec!["part".to_owned(); if stage == 1 { 3 } else { 1 }];
                transfer
            });
        }
        if stage > 1 {
            track.upload = Some(UploadCheckpoint {
                file: stored("01 - Track.flac", "audio/flac", Some(27)),
                etag: "retained".to_owned(),
                handoff: false,
            });
        }
    }
    vec![queued, running, done, partial, failed, cancelled, stages]
}

#[test]
fn jobs_and_file_links_match_the_spec() {
    let url = Url::parse("https://api.example/v1/jobs/x/files").unwrap();
    let states = job_states();
    let statuses: Vec<_> = states.iter().map(Job::status).collect();
    for status in [
        JobStatus::Queued,
        JobStatus::Running,
        JobStatus::Done,
        JobStatus::Partial,
        JobStatus::Failed,
        JobStatus::Cancelled,
    ] {
        assert!(statuses.contains(&status), "{status:?} has no fixture");
    }
    assert!(states[2].assets.iter().any(|asset| asset.file.is_some()));
    for job in &states {
        let detail = job.detail();
        assert_response("post", "/v1/jobs", 202, &detail);
        assert_response("get", "/v1/jobs/{id}", 200, &job.status_detail(3));
        assert_response("delete", "/v1/jobs/{id}", 200, &detail);
        assert_response("post", "/v1/jobs/{id}/retry", 202, &detail);
        let files = crate::jobs::file_links(job, &url, 1_700_000_900, |_| true, |_| "sig".into());
        assert_response("get", "/v1/jobs/{id}/files", 200, &files);
    }
    let files =
        crate::jobs::file_links(&states[2], &url, 1_700_000_900, |_| true, |_| "sig".into());
    assert_eq!(
        files["files"].as_array().unwrap().len(),
        states[2].files().count()
    );
}
